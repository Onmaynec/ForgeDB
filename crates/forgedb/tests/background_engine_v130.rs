use forgedb::{
    BackgroundOptions, BackgroundTask, Database, DatabaseId, Error, Options, ReadOptions, Result,
    SequenceNumber, VerifyOptions, WriteBatch, WriteOptions,
};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Result<Self> {
        let path =
            std::env::temp_dir().join(format!("forgedb-background-{}", DatabaseId::random()));
        std::fs::create_dir(&path)
            .map_err(|error| Error::io("background_test_dir", Some(path.clone()), error))?;
        Ok(Self(path))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn options() -> Options {
    Options {
        memtable_size: 16 * 1024,
        wal_file_size: 4096,
        data_block_size: 1024,
        target_sst_size: 8 * 1024,
        max_compaction_bytes: 8 * 1024 * 1024,
        l0_compaction_trigger: 3,
        l0_slowdown_trigger: 5,
        l0_stop_trigger: 7,
        ..Options::default()
    }
}

fn wait_until(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !predicate() {
        assert!(Instant::now() < deadline, "background condition timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn stats(db: &Database) -> forgedb::BackgroundStats {
    let result = db.background_stats();
    assert!(result.is_some());
    result.unwrap_or_default()
}

fn test_failure(reason: impl Into<String>) -> Error {
    Error::InternalInvariant {
        invariant: "I-BACKGROUND-TEST",
        reason: reason.into(),
    }
}
fn joined<T>(thread: std::thread::JoinHandle<T>) -> Result<T> {
    thread.join().map_err(|_| test_failure("test worker panic"))
}
fn recv<T>(rx: &mpsc::Receiver<T>, reason: &str) -> Result<T> {
    rx.recv_timeout(Duration::from_secs(5))
        .map_err(|e| test_failure(format!("{reason}: {e}")))
}

fn throttled() -> BackgroundOptions {
    BackgroundOptions {
        io_bytes_per_second: NonZeroU64::new(1),
    }
}

#[test]
fn background_is_opt_in_and_validates_single_install_slot() -> Result<()> {
    let directory = Directory::new()?;
    let legacy = Database::open(&directory.0, options())?;
    assert_eq!(legacy.background_stats(), None);
    legacy.close()?;
    let invalid = Options {
        max_background_compactions: 2,
        ..options()
    };
    assert!(matches!(
        Database::open_background(&directory.0, invalid, BackgroundOptions::default()),
        Err(Error::InvalidArgument { .. })
    ));
    assert!(matches!(
        Database::open_background(
            &directory.0,
            Options {
                read_only: true,
                ..options()
            },
            BackgroundOptions::default()
        ),
        Err(Error::ReadOnly)
    ));
    Ok(())
}

#[test]
fn wal_threshold_and_memtable_pressure_schedule_durable_flush() -> Result<()> {
    let directory = Directory::new()?;
    let opts = Options {
        wal_file_size: 1024,
        l0_compaction_trigger: 20,
        l0_slowdown_trigger: 21,
        l0_stop_trigger: 22,
        ..options()
    };
    let db = Database::open_background(&directory.0, opts.clone(), BackgroundOptions::default())?;
    db.put(b"wal", vec![1; 2048], WriteOptions::sync())?;
    db.wait_for_background()?;
    assert_eq!(db.file_inventory()?.live_sst.len(), 1);
    assert_eq!(db.file_inventory()?.live_wal.len(), 1);
    assert!(stats(&db).completed_flushes >= 1);
    db.put(b"memory", vec![2; 13 * 1024], WriteOptions::disable_wal())?;
    db.wait_for_background()?;
    assert_eq!(db.file_inventory()?.live_sst.len(), 2);
    db.close()?;
    assert!(stats(&db).stopped);
    let db = Database::open(&directory.0, opts)?;
    assert_eq!(db.get(b"wal")?, Some(vec![1; 2048]));
    assert_eq!(db.get(b"memory")?, Some(vec![2; 13 * 1024]));
    db.close()
}

#[test]
fn compaction_does_not_hold_foreground_write_gate_and_cancel_is_safe() -> Result<()> {
    let directory = Directory::new()?;
    let initial = Options {
        l0_compaction_trigger: 20,
        l0_slowdown_trigger: 21,
        l0_stop_trigger: 22,
        ..options()
    };
    let legacy = Database::open(&directory.0, initial)?;
    for version in 0..3_u8 {
        legacy.put(b"key", vec![version; 2048], WriteOptions::sync())?;
        legacy.flush()?;
    }
    let before = legacy.file_inventory()?.live_sst;
    legacy.close()?;
    drop(legacy);
    let db = Arc::new(Database::open_background(
        &directory.0,
        options(),
        throttled(),
    )?);
    wait_until(|| stats(&db).running == Some(BackgroundTask::Compaction));
    let snapshot = db.snapshot()?;
    let mut transaction = db.begin_transaction()?;
    transaction.put(b"key", b"conflict")?;
    let writer = Arc::clone(&db);
    let (tx, rx) = mpsc::channel();
    let join =
        std::thread::spawn(move || tx.send(writer.put(b"key", b"new", WriteOptions::sync())));
    recv(&rx, "foreground waits on compaction")??;
    joined(join)?.map_err(|_| test_failure("writer send failed"))?;
    assert!(matches!(
        transaction.commit(WriteOptions::sync()),
        Err(Error::Conflict { .. })
    ));
    assert_eq!(
        db.get_with_options(b"key", ReadOptions::from_snapshot(&snapshot))?,
        Some(vec![2; 2048])
    );
    assert_eq!(db.get(b"key")?, Some(b"new".to_vec()));
    assert_eq!(stats(&db).running, Some(BackgroundTask::Compaction));
    for _ in 0..100 {
        db.request_background_flush()?;
    }
    let queued = stats(&db);
    assert!(queued.queued_flush && queued.queued_compaction);
    db.cancel_background()?;
    let stats = stats(&db);
    assert!(stats.running.is_none() && !stats.queued_flush && !stats.queued_compaction);
    assert!(stats.cancelled_tasks >= 2);
    assert_eq!(db.file_inventory()?.live_sst, before);
    db.close()?;
    drop(transaction);
    drop(db);
    let reopened =
        Database::open_background(&directory.0, options(), BackgroundOptions::default())?;
    reopened.wait_for_background()?;
    assert_eq!(reopened.get(b"key")?, Some(b"new".to_vec()));
    reopened.verify(VerifyOptions::deep())?;
    reopened.close()
}

#[test]
fn close_interrupts_throttled_flush_and_wakes_hard_pressure_writer() -> Result<()> {
    let directory = Directory::new()?;
    let opts = Options {
        memtable_size: 1800,
        wal_file_size: 512,
        ..options()
    };
    let db = Arc::new(Database::open_background(
        &directory.0,
        opts.clone(),
        throttled(),
    )?);
    db.put(b"first", vec![7; 1000], WriteOptions::sync())?;
    wait_until(|| stats(&db).running == Some(BackgroundTask::Flush));
    // The immutable generation is frozen before pacing. A fresh mutable
    // write can proceed; the next oversized admission waits for maintenance.
    wait_until(|| {
        db.file_inventory()
            .is_ok_and(|inventory| inventory.live_wal.len() == 2)
    });
    db.put(b"second", vec![8; 1000], WriteOptions::sync())?;
    let writer = Arc::clone(&db);
    let (tx, rx) = mpsc::channel();
    let join = std::thread::spawn(move || {
        tx.send(writer.put(b"third", vec![9; 1000], WriteOptions::sync()))
    });
    wait_until(|| stats(&db).write_stalls > 0);
    let closer = Arc::clone(&db);
    let (closed_tx, closed_rx) = mpsc::channel();
    let close_thread = std::thread::spawn(move || closed_tx.send(closer.close()));
    recv(&closed_rx, "close did not wake pressure waiter")??;
    assert!(matches!(
        recv(&rx, "writer did not wake")?,
        Err(Error::Closed)
    ));
    joined(join)?.map_err(|_| test_failure("writer send failed"))?;
    joined(close_thread)?.map_err(|_| test_failure("close send failed"))?;
    let reopened = Database::open(&directory.0, opts)?;
    assert_eq!(reopened.get(b"first")?, Some(vec![7; 1000]));
    assert_eq!(reopened.get(b"second")?, Some(vec![8; 1000]));
    assert_eq!(reopened.get(b"third")?, None);
    reopened.close()
}

#[test]
fn concurrent_writers_scans_and_maintenance_preserve_confirmed_state() -> Result<()> {
    let directory = Directory::new()?;
    let db = Arc::new(Database::open_background(
        &directory.0,
        options(),
        BackgroundOptions::default(),
    )?);
    db.put(b"snapshot", b"old", WriteOptions::sync())?;
    db.flush()?;
    let snapshot = db.snapshot()?;
    let iterator = db.scan(.., ReadOptions::from_snapshot(&snapshot))?;
    let mut workers = Vec::new();
    for thread in 0..4_u8 {
        let db = Arc::clone(&db);
        workers.push(std::thread::spawn(move || -> Result<()> {
            for i in 0..90_u32 {
                let key = format!("{thread}-{i:03}");
                let value = vec![thread; 400];
                db.put(key.as_bytes(), &value, WriteOptions::sync())?;
                assert_eq!(db.get(key.as_bytes())?, Some(value));
            }
            Ok(())
        }));
    }
    for worker in workers {
        joined(worker)??;
    }
    db.put(b"snapshot", b"new", WriteOptions::sync())?;
    db.wait_for_background()?;
    db.flush()?;
    db.checkpoint_manifest()?;
    let stats = stats(&db);
    assert!(stats.completed_flushes > 0 && stats.completed_compactions > 0);
    assert_eq!(
        db.get_with_options(b"snapshot", ReadOptions::from_snapshot(&snapshot))?,
        Some(b"old".to_vec())
    );
    assert_eq!(db.scan(.., ReadOptions::default())?.count(), 361);
    db.verify(VerifyOptions::deep())?;
    db.close()?;
    assert!(matches!(
        Database::open(&directory.0, options()),
        Err(Error::Busy { .. })
    ));
    assert_eq!(
        iterator.collect::<Result<Vec<_>>>()?,
        vec![(b"snapshot".to_vec(), b"old".to_vec())]
    );
    let db = Database::open(&directory.0, options())?;
    for thread in 0..4_u8 {
        for i in 0..90_u32 {
            assert_eq!(db.get(format!("{thread}-{i:03}"))?, Some(vec![thread; 400]));
        }
    }
    assert_eq!(db.get(b"snapshot")?, Some(b"new".to_vec()));
    db.close()
}

#[test]
fn streaming_compaction_preserves_snapshot_versions_and_bounded_residency() -> Result<()> {
    let directory = Directory::new()?;
    let opts = Options {
        memtable_size: 256 * 1024,
        wal_file_size: 256 * 1024,
        target_sst_size: 8 * 1024,
        ..options()
    };
    let db = Database::open_background(&directory.0, opts.clone(), BackgroundOptions::default())?;
    let mut initial = WriteBatch::new();
    for key in 0..200_u32 {
        initial.put(format!("key-{key:03}"), vec![0; 256])?;
    }
    db.write(initial, WriteOptions::sync())?;
    db.request_background_flush()?;
    db.wait_for_background()?;
    let snapshot = db.snapshot()?;
    assert_eq!(snapshot.sequence(), Some(SequenceNumber::new(200)?));
    for generation in 1..=2_u8 {
        let mut batch = WriteBatch::new();
        for key in 0..200_u32 {
            batch.put(format!("key-{key:03}"), vec![generation; 256])?;
        }
        db.write(batch, WriteOptions::sync())?;
        db.request_background_flush()?;
        db.wait_for_background()?;
    }
    let stats = stats(&db);
    assert!(stats.completed_compactions > 0);
    // Decoded input entries alone exceed 150 KiB. The heap merge keeps a block
    // per input and one output chunk + one user group, not all input entries.
    assert!(
        stats.peak_merge_bytes > 0 && stats.peak_merge_bytes < 90 * 1024,
        "{stats:?}"
    );
    for key in 0..200_u32 {
        let key = format!("key-{key:03}");
        assert_eq!(
            db.get_with_options(&key, ReadOptions::from_snapshot(&snapshot))?,
            Some(vec![0; 256])
        );
        assert_eq!(db.get(&key)?, Some(vec![2; 256]));
    }
    db.verify(VerifyOptions::deep())?;
    db.close()
}

#[test]
fn last_transaction_handle_drop_joins_worker_and_releases_lock() -> Result<()> {
    let directory = Directory::new()?;
    let opts = Options {
        wal_file_size: 512,
        ..options()
    };
    let db = Database::open_background(&directory.0, opts.clone(), throttled())?;
    let mut transaction = db.begin_transaction()?;
    drop(db);
    transaction.put(b"owned", vec![1; 2048])?;
    transaction.commit(WriteOptions::sync())?;
    drop(transaction);
    let db = Database::open(&directory.0, opts)?;
    assert_eq!(db.get(b"owned")?, Some(vec![1; 2048]));
    db.close()
}

#[test]
fn background_shares_resource_governor_and_releases_all_leases() -> Result<()> {
    let directory = Directory::new()?;
    let resources = Arc::new(forgedb::ResourceGovernor::new(forgedb::ResourceLimits {
        file_descriptors: 24,
        cached_sst_handles: 2,
        reserved_descriptors: 1,
        maintenance_bytes: 16 * 1024 * 1024,
        ..forgedb::ResourceLimits::default()
    })?);
    let mut workers = Vec::new();
    for id in 0..2_u8 {
        let db = Database::open_background_with_resources(
            directory.0.join(format!("db-{id}")),
            options(),
            Arc::clone(&resources),
            BackgroundOptions::default(),
        )?;
        workers.push(std::thread::spawn(move || -> Result<()> {
            for n in 0..100_u32 {
                db.put(format!("key-{n}"), vec![id; 500], WriteOptions::no_sync())?;
            }
            db.wait_for_background()?;
            db.flush()?;
            assert_eq!(db.get(b"key-10")?, Some(vec![id; 500]));
            db.close()
        }));
    }
    for worker in workers {
        joined(worker)??;
    }
    let stats = resources.stats()?;
    assert_eq!(stats.noncached_descriptors.used, 0);
    assert_eq!(stats.cached_handles.open_handles, 0);
    assert_eq!(stats.maintenance.used, 0);
    assert_eq!(stats.memtables.used, 0);
    assert_eq!(stats.iterators.used, 0);
    assert_eq!(stats.table_metadata.used, 0);
    Ok(())
}

#[test]
fn cancel_wakes_l0_stop_waiter_without_appending_rejected_batch() -> Result<()> {
    let directory = Directory::new()?;
    let loose = Options {
        l0_compaction_trigger: 20,
        l0_slowdown_trigger: 21,
        l0_stop_trigger: 22,
        ..options()
    };
    let db = Database::open(&directory.0, loose)?;
    for generation in 0..3_u8 {
        db.put(b"existing", vec![generation; 1024], WriteOptions::sync())?;
        db.flush()?;
    }
    db.close()?;
    drop(db);
    let tight = Options {
        l0_compaction_trigger: 2,
        l0_slowdown_trigger: 2,
        l0_stop_trigger: 3,
        ..options()
    };
    let db = Arc::new(Database::open_background(
        &directory.0,
        tight.clone(),
        throttled(),
    )?);
    wait_until(|| stats(&db).running == Some(BackgroundTask::Compaction));
    let writer = Arc::clone(&db);
    let (tx, rx) = mpsc::channel();
    let thread =
        std::thread::spawn(move || tx.send(writer.put(b"refused", b"no", WriteOptions::sync())));
    wait_until(|| stats(&db).write_stalls > 0);
    let canceller = Arc::clone(&db);
    let (cancel_tx, cancel_rx) = mpsc::channel();
    let cancel_thread = std::thread::spawn(move || cancel_tx.send(canceller.cancel_background()));
    recv(&cancel_rx, "cancel did not wake L0 stop waiter")??;
    assert!(matches!(
        recv(&rx, "L0 waiter did not wake")?,
        Err(Error::Busy { .. })
    ));
    joined(thread)?.map_err(|_| test_failure("writer send failed"))?;
    joined(cancel_thread)?.map_err(|_| test_failure("cancel send failed"))?;
    assert_eq!(db.get(b"refused")?, None);
    assert_eq!(db.file_inventory()?.live_sst.len(), 3);
    db.close()?;
    let db = Database::open_background(&directory.0, tight, BackgroundOptions::default())?;
    db.wait_for_background()?;
    db.put(b"refused", b"now accepted", WriteOptions::sync())?;
    assert_eq!(db.get(b"refused")?, Some(b"now accepted".to_vec()));
    db.close()
}
