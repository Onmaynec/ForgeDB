use forgedb::{
    BackgroundOptions, Database, DatabaseId, Error, GroupCommitOptions, Options, ReadOptions,
    Result, VerifyOptions, WriteBatch, WriteOptions,
};
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::Duration;

struct Directory(PathBuf);
impl Directory {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("forgedb-perf-{}", DatabaseId::random()));
        std::fs::create_dir(&path)
            .map_err(|e| Error::io("test_directory", Some(path.clone()), e))?;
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
        data_block_size: 1024,
        memtable_size: 24 * 1024,
        target_sst_size: 16 * 1024,
        l0_compaction_trigger: 10,
        l0_slowdown_trigger: 12,
        l0_stop_trigger: 14,
        ..Options::default()
    }
}
fn join<T>(worker: std::thread::JoinHandle<T>) -> Result<T> {
    worker.join().map_err(|_| Error::InternalInvariant {
        invariant: "I-PERF-TEST",
        reason: "worker panic".into(),
    })
}

#[test]
fn grouped_sync_writers_preserve_batches_and_recover() -> Result<()> {
    let dir = Directory::new()?;
    let db = Arc::new(
        Database::open_background(&dir.0, options(), BackgroundOptions::default())?
            .with_group_commit(GroupCommitOptions {
                max_requests: 8,
                max_bytes: 8192,
                max_delay: Duration::from_millis(5),
            })?,
    );
    let barrier = Arc::new(Barrier::new(8));
    let mut workers = Vec::new();
    for worker in 0..8_u8 {
        let db = Arc::clone(&db);
        let barrier = Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || -> Result<()> {
            barrier.wait();
            for revision in 0..25_u8 {
                let mut batch = WriteBatch::new();
                batch.put([worker, revision, 0], vec![revision; 80])?;
                batch.put([worker, revision, 1], vec![revision; 80])?;
                db.write(batch, WriteOptions::sync())?;
            }
            Ok(())
        }));
    }
    for worker in workers {
        join(worker)??;
    }
    let stats = db.group_commit_stats().unwrap_or_default();
    assert!(stats.groups > 0);
    assert_eq!(stats.avoided_syncs, stats.grouped_requests - stats.groups);
    assert_eq!(stats.queued_bytes, 0);
    assert_eq!(stats.queued_requests, 0);
    db.close()?;
    drop(db);
    let db = Database::open(&dir.0, options())?;
    for worker in 0..8_u8 {
        for revision in 0..25_u8 {
            for suffix in 0..2_u8 {
                assert_eq!(
                    db.get([worker, revision, suffix])?,
                    Some(vec![revision; 80])
                );
            }
        }
    }
    db.verify(VerifyOptions::deep())?;
    db.close()
}

#[test]
fn aggregate_limit_fallback_and_non_sync_modes() -> Result<()> {
    let dir = Directory::new()?;
    let opts = Options {
        max_batch_operations: 1,
        memtable_size: 4096,
        ..options()
    };
    let db = Arc::new(
        Database::open(&dir.0, opts)?.with_group_commit(GroupCommitOptions {
            max_requests: 4,
            max_bytes: 1024,
            max_delay: Duration::from_millis(5),
        })?,
    );
    let barrier = Arc::new(Barrier::new(4));
    let mut workers = Vec::new();
    for id in 0..4_u8 {
        let db = Arc::clone(&db);
        let barrier = Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            db.put([id], [id], WriteOptions::sync())
        }));
    }
    for worker in workers {
        join(worker)??;
    }
    assert_eq!(db.group_commit_stats().unwrap_or_default().groups, 0);
    for id in 0..4_u8 {
        assert_eq!(db.get([id])?, Some(vec![id]));
    }
    db.put(b"nostore", b"value", WriteOptions::disable_wal())?;
    db.put(b"nosync", b"value", WriteOptions::no_sync())?;
    // An invalid batch doesn't enter the queue.
    assert!(matches!(
        db.write(WriteBatch::new(), WriteOptions::sync()),
        Err(Error::InvalidArgument { .. })
    ));
    db.close()
}

#[test]
fn multi_get_prefix_reverse_and_prefetch_match_snapshot_reference() -> Result<()> {
    let dir = Directory::new()?;
    let db = Database::open(&dir.0, options())?;
    let keys = [
        vec![0],
        vec![0, 0xff],
        vec![0, 0xff, 0xff],
        vec![1],
        vec![0xff],
        vec![0xff, 0xff],
    ];
    for key in &keys {
        db.put(key, vec![1; 710], WriteOptions::sync())?;
    }
    let snapshot = db.snapshot()?;
    // Multiple versions per key spanning data blocks, L0 files and mutable.
    for revision in 2..9_u8 {
        for key in &keys {
            db.put(key, vec![revision; 710], WriteOptions::no_sync())?;
        }
        db.flush()?;
    }
    db.delete(&keys[1], WriteOptions::sync())?;
    db.put(&keys[3], b"mutable", WriteOptions::sync())?;
    for opts in [
        ReadOptions::default(),
        ReadOptions::from_snapshot(&snapshot),
    ] {
        let forward = db.scan(.., opts.clone())?.collect::<Result<Vec<_>>>()?;
        let mut expected = forward.clone();
        expected.reverse();
        assert_eq!(
            db.scan_reverse(.., opts.clone())?
                .collect::<Result<Vec<_>>>()?,
            expected
        );
        assert_eq!(
            db.scan_prefetch(.., opts.clone())?
                .collect::<Result<Vec<_>>>()?,
            forward
        );
        assert_eq!(
            db.scan_reverse(keys[1].clone()..keys[5].clone(), opts.clone().with_limit(2))?
                .collect::<Result<Vec<_>>>()?,
            expected
                .iter()
                .filter(|(k, _)| k >= &keys[1] && k < &keys[5])
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
        );
        for prefix in [vec![], vec![0, 0xff], vec![0xff], vec![0xff, 0xff], vec![2]] {
            assert_eq!(
                db.scan_prefix(&prefix, opts.clone())?
                    .collect::<Result<Vec<_>>>()?,
                forward
                    .iter()
                    .filter(|(key, _)| key.starts_with(&prefix))
                    .cloned()
                    .collect::<Vec<_>>()
            );
        }
        let request = [&keys[4], &keys[1], &keys[0], &keys[4], &keys[3]];
        let expected = request
            .iter()
            .map(|key| db.get_with_options(key, opts.clone()))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(db.multi_get(&request, opts)?, expected);
    }
    db.compact_range(None, None)?;
    db.verify(VerifyOptions::deep())?;
    db.close()
}

#[test]
fn multi_get_uses_one_sequence_for_concurrent_batch_updates() -> Result<()> {
    let dir = Directory::new()?;
    let db = Arc::new(Database::open_background(
        &dir.0,
        options(),
        BackgroundOptions::default(),
    )?);
    let mut batch = WriteBatch::new();
    batch.put(b"a", [0])?;
    batch.put(b"b", [0])?;
    db.write(batch, WriteOptions::sync())?;
    let writer = Arc::clone(&db);
    let worker = std::thread::spawn(move || -> Result<()> {
        for revision in 1..=100_u8 {
            let mut batch = WriteBatch::new();
            batch.put(b"a", [revision])?;
            batch.put(b"b", [revision])?;
            writer.write(batch, WriteOptions::no_sync())?;
        }
        Ok(())
    });
    for _ in 0..300 {
        let values = db.multi_get(&[b"b", b"a", b"b"], ReadOptions::default())?;
        assert!(values[0].is_some());
        assert_eq!(values[0], values[1]);
        assert_eq!(values[1], values[2]);
    }
    join(worker)??;
    db.close()
}

#[test]
fn bulk_load_obeys_batch_and_memtable_limits_and_cache_policy() -> Result<()> {
    let dir = Directory::new()?;
    let opts = Options {
        max_batch_operations: 5,
        memtable_size: 4096,
        block_cache_size: 4 * 1024 * 1024,
        ..options()
    };
    let db = Database::open(&dir.0, opts.clone())?;
    assert_eq!(
        db.bulk_load(
            (0..100_u16).map(|i| (i.to_be_bytes(), vec![i as u8; 500])),
            WriteOptions::sync()
        )?,
        100
    );
    db.flush()?;
    assert_eq!(db.cache_stats()?.resident_blocks, 0);
    let bypass = ReadOptions {
        fill_cache: false,
        ..ReadOptions::default()
    };
    for key in 0..100_u16 {
        assert_eq!(
            db.get_with_options(key.to_be_bytes(), bypass.clone())?,
            Some(vec![key as u8; 500])
        );
    }
    assert_eq!(db.cache_stats()?.resident_blocks, 0);
    assert!(db.cache_stats()?.bypasses > 0);
    for key in 0..100_u16 {
        assert_eq!(db.get(key.to_be_bytes())?, Some(vec![key as u8; 500]));
    }
    assert!(db.cache_stats()?.resident_blocks > 0);
    db.close()?;
    drop(db);
    let db = Database::open(&dir.0, opts)?;
    assert_eq!(
        db.scan_reverse(.., ReadOptions::default())?
            .collect::<Result<Vec<_>>>()?
            .len(),
        100
    );
    db.close()
}

#[test]
fn reverse_iterator_retains_lock_until_exhausted() -> Result<()> {
    let dir = Directory::new()?;
    let db = Database::open(&dir.0, options())?;
    db.put(b"a", b"one", WriteOptions::sync())?;
    db.put(b"b", b"two", WriteOptions::sync())?;
    db.flush()?;
    let mut iter = db.scan_reverse(.., ReadOptions::default())?;
    db.close()?;
    assert!(matches!(
        Database::open(&dir.0, options()),
        Err(Error::Busy { .. })
    ));
    assert_eq!(
        iter.next().transpose()?,
        Some((b"b".to_vec(), b"two".to_vec()))
    );
    assert_eq!(
        iter.next().transpose()?,
        Some((b"a".to_vec(), b"one".to_vec()))
    );
    assert!(iter.next().is_none());
    Database::open(&dir.0, options())?.close()
}
