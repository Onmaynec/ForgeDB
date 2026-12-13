use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use forgedb::{
    ColumnFamilies, Database, Error, Options, ReadOptions, ResourceGovernor, ResourceLimits,
    Result, TransactionState, VerifyOptions, WriteOptions,
};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Result<Self> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);
        loop {
            let id = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "forgedb-governor-{}-{stamp}-{id}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(source) => return Err(Error::io("test_directory", Some(path), source)),
            }
        }
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn limits() -> ResourceLimits {
    ResourceLimits {
        file_descriptors: 16,
        cached_sst_handles: 2,
        reserved_descriptors: 1,
        maintenance_bytes: 16 * 1024 * 1024,
        ..ResourceLimits::default()
    }
}

fn options() -> Options {
    Options {
        target_sst_size: 1024 * 1024,
        max_compaction_bytes: 8 * 1024 * 1024,
        data_block_size: 1024,
        ..Options::default()
    }
}

#[test]
fn caches_are_shared_without_file_number_collisions_and_released_on_close() -> Result<()> {
    let dir = Directory::new()?;
    let governor = Arc::new(ResourceGovernor::new(limits())?);
    let a = Database::open_with_resources(dir.0.join("a"), options(), Arc::clone(&governor))?;
    let b = Database::open_with_resources(dir.0.join("b"), options(), Arc::clone(&governor))?;
    assert_eq!(governor.stats()?.noncached_descriptors.used, 6);
    a.put(b"key", b"a", WriteOptions::sync())?;
    b.put(b"key", b"b", WriteOptions::sync())?;
    a.flush()?;
    b.flush()?;
    for _ in 0..3 {
        assert_eq!(a.get(b"key")?, Some(b"a".to_vec()));
        assert_eq!(b.get(b"key")?, Some(b"b".to_vec()));
    }
    let stats = governor.stats()?;
    assert_eq!(stats.cached_handles.open_handles, 2);
    assert_eq!(stats.block_cache.resident_blocks, 2);
    assert!(stats.block_cache.hits >= 4);
    assert!(stats.table_metadata.used > 0);
    assert_eq!(stats.memtables.used, 0);
    assert_eq!(stats.maintenance.used, 0);

    a.close()?;
    assert_eq!(governor.stats()?.cached_handles.open_handles, 1);
    assert_eq!(b.get(b"key")?, Some(b"b".to_vec()));
    b.close()?;
    let stats = governor.stats()?;
    assert_eq!(stats.noncached_descriptors.used, 0);
    assert_eq!(stats.cached_handles.open_handles, 0);
    assert_eq!(stats.block_cache.resident_bytes, 0);
    assert_eq!(stats.table_metadata.used, 0);
    fs::remove_dir_all(&dir.0)
        .map_err(|source| Error::io("remove_closed_databases", Some(dir.0.clone()), source))?;
    Ok(())
}

#[test]
fn memtable_exhaustion_is_atomic_and_recovery_releases_failed_charges() -> Result<()> {
    let dir = Directory::new()?;
    let governor = Arc::new(ResourceGovernor::new(ResourceLimits {
        memtable_bytes: 600,
        ..limits()
    })?);
    let a = Database::open_with_resources(dir.0.join("a"), options(), Arc::clone(&governor))?;
    let b = Database::open_with_resources(dir.0.join("b"), options(), Arc::clone(&governor))?;
    a.put(b"held", vec![7; 360], WriteOptions::sync())?;
    let before = governor.stats()?.memtables.used;
    let mut tx = b.begin_transaction()?;
    tx.put(b"key", vec![8; 240])?;
    assert!(matches!(
        tx.commit(WriteOptions::sync()),
        Err(Error::ResourceLimit {
            resource: "shared_memtable_bytes",
            ..
        })
    ));
    assert_eq!(tx.state(), TransactionState::Failed);
    assert_eq!(b.get(b"key")?, None);
    assert_eq!(governor.stats()?.memtables.used, before);
    a.flush()?;
    b.put(b"key", vec![8; 240], WriteOptions::sync())?;
    b.close()?;
    assert_eq!(governor.stats()?.memtables.used, 0);

    let small = Arc::new(ResourceGovernor::new(ResourceLimits {
        memtable_bytes: 16,
        ..limits()
    })?);
    assert!(matches!(
        Database::open_with_resources(dir.0.join("b"), options(), Arc::clone(&small)),
        Err(Error::ResourceLimit {
            resource: "shared_memtable_bytes",
            ..
        })
    ));
    assert_eq!(small.stats()?.noncached_descriptors.used, 0);
    assert_eq!(small.stats()?.memtables.used, 0);
    let b = Database::open_with_resources(dir.0.join("b"), options(), Arc::clone(&governor))?;
    assert_eq!(b.get(b"key")?, Some(vec![8; 240]));
    b.close()?;
    a.close()
}

#[test]
fn descriptor_refusal_is_recoverable_and_named_families_share_budget() -> Result<()> {
    let dir = Directory::new()?;
    let governor = Arc::new(ResourceGovernor::new(ResourceLimits {
        file_descriptors: 7,
        cached_sst_handles: 1,
        reserved_descriptors: 1,
        ..limits()
    })?);
    let a = Database::open_with_resources(dir.0.join("a"), options(), Arc::clone(&governor))?;
    assert!(matches!(
        Database::open_with_resources(dir.0.join("b"), options(), Arc::clone(&governor)),
        Err(Error::ResourceLimit {
            resource: "shared_file_descriptors",
            ..
        })
    ));
    assert_eq!(governor.stats()?.noncached_descriptors.used, 3);
    assert!(governor.stats()?.noncached_descriptors.rejected > 0);
    a.flush()?;
    a.close()?;
    let b = Database::open_with_resources(dir.0.join("b"), options(), Arc::clone(&governor))?;
    b.put(b"ok", b"yes", WriteOptions::sync())?;
    b.close()?;
    assert_eq!(governor.stats()?.noncached_descriptors.used, 0);
    let governor = Arc::new(ResourceGovernor::new(limits())?);
    let cf =
        ColumnFamilies::open_with_resources(dir.0.join("cf"), options(), Arc::clone(&governor))?;
    let named = cf.create("named")?;
    cf.default_database()
        .put(b"same", b"default", WriteOptions::sync())?;
    cf.put(named, b"same", b"named", WriteOptions::sync())?;
    assert_eq!(cf.get(named, b"same")?, Some(b"named".to_vec()));
    assert_eq!(governor.stats()?.noncached_descriptors.used, 6);
    assert!(governor.stats()?.memtables.used > 0);
    cf.close()?;
    assert_eq!(governor.stats()?.noncached_descriptors.used, 0);
    assert_eq!(governor.stats()?.memtables.used, 0);
    Ok(())
}

#[test]
fn many_open_families_are_admitted_and_refused_by_the_same_descriptor_budget() -> Result<()> {
    let dir = Directory::new()?;
    let governor = Arc::new(ResourceGovernor::new(ResourceLimits {
        file_descriptors: 32,
        cached_sst_handles: 2,
        reserved_descriptors: 1,
        ..limits()
    })?);
    let cf = ColumnFamilies::open_with_resources(&dir.0, options(), Arc::clone(&governor))?;
    let mut ids = Vec::new();
    for i in 0..8_u8 {
        ids.push(cf.create(&format!("family-{i}"))?);
    }
    for id in &ids {
        cf.put(*id, b"key", id.get().to_be_bytes(), WriteOptions::sync())?;
        assert_eq!(cf.get(*id, b"key")?, Some(id.get().to_be_bytes().to_vec()));
    }
    assert_eq!(governor.stats()?.noncached_descriptors.used, 27);
    assert!(matches!(
        cf.create("over-budget"),
        Err(Error::ResourceLimit {
            resource: "shared_file_descriptors",
            ..
        })
    ));
    assert_eq!(governor.stats()?.noncached_descriptors.used, 27);
    cf.close()?;
    assert_eq!(governor.stats()?.noncached_descriptors.used, 0);
    let reopened = ColumnFamilies::open_with_resources(&dir.0, options(), Arc::clone(&governor))?;
    assert_eq!(reopened.list()?.len(), 9);
    reopened.close()?;
    fs::remove_dir_all(&dir.0)
        .map_err(|source| Error::io("remove_closed_families", Some(dir.0.clone()), source))?;
    Ok(())
}

#[test]
fn iterator_limits_and_active_close_pin_resources_until_drop() -> Result<()> {
    let dir = Directory::new()?;
    let governor = Arc::new(ResourceGovernor::new(ResourceLimits {
        iterator_bytes: 1,
        ..limits()
    })?);
    let db = Database::open_with_resources(&dir.0, options(), Arc::clone(&governor))?;
    db.put(b"key", b"value", WriteOptions::sync())?;
    assert!(matches!(
        db.scan(.., ReadOptions::default()),
        Err(Error::ResourceLimit {
            resource: "shared_iterator_bytes",
            ..
        })
    ));
    assert_eq!(governor.stats()?.iterators.used, 0);
    db.flush()?;
    assert!(matches!(
        db.scan(.., ReadOptions::default()),
        Err(Error::ResourceLimit {
            resource: "shared_iterator_bytes",
            ..
        })
    ));
    assert_eq!(governor.stats()?.iterators.used, 0);
    db.close()?;

    let governor = Arc::new(ResourceGovernor::new(limits())?);
    let db = Database::open_with_resources(&dir.0, options(), Arc::clone(&governor))?;
    let mut iterator = db.scan(.., ReadOptions::default())?;
    assert!(governor.stats()?.iterators.used > 0);
    db.close()?;
    assert_eq!(governor.stats()?.noncached_descriptors.used, 1);
    assert!(governor.stats()?.table_metadata.used > 0);
    assert!(matches!(
        Database::open(&dir.0, options()),
        Err(Error::Busy { .. })
    ));
    assert_eq!(
        iterator.next().transpose()?,
        Some((b"key".to_vec(), b"value".to_vec()))
    );
    drop(iterator);
    assert_eq!(governor.stats()?.iterators.used, 0);
    assert_eq!(governor.stats()?.noncached_descriptors.used, 0);
    assert_eq!(governor.stats()?.table_metadata.used, 0);
    let reopened = Database::open(&dir.0, options())?;
    assert_eq!(reopened.get(b"key")?, Some(b"value".to_vec()));
    reopened.close()
}

#[test]
fn metadata_and_maintenance_pressure_leave_data_recoverable() -> Result<()> {
    let dir = Directory::new()?;
    let governor = Arc::new(ResourceGovernor::new(ResourceLimits {
        maintenance_bytes: 1,
        ..limits()
    })?);
    let db = Database::open_with_resources(&dir.0, options(), Arc::clone(&governor))?;
    db.put(b"key", b"value", WriteOptions::sync())?;
    assert!(matches!(
        db.flush(),
        Err(Error::ResourceLimit {
            resource: "shared_maintenance_bytes",
            ..
        })
    ));
    assert_eq!(db.get(b"key")?, Some(b"value".to_vec()));
    db.close()?;
    let db = Database::open(&dir.0, options())?;
    db.flush()?;
    db.close()?;
    let governor = Arc::new(ResourceGovernor::new(ResourceLimits {
        table_metadata_bytes: 1,
        ..limits()
    })?);
    assert!(matches!(
        Database::open_with_resources(&dir.0, options(), Arc::clone(&governor)),
        Err(Error::ResourceLimit {
            resource: "shared_table_metadata_bytes",
            ..
        })
    ));
    assert_eq!(governor.stats()?.noncached_descriptors.used, 0);
    assert_eq!(governor.stats()?.table_metadata.used, 0);
    let db = Database::open(&dir.0, options())?;
    assert_eq!(db.get(b"key")?, Some(b"value".to_vec()));
    db.close()
}

#[test]
fn concurrent_databases_read_scan_flush_and_compact_within_shared_budget() -> Result<()> {
    let dir = Directory::new()?;
    let governor = Arc::new(ResourceGovernor::new(limits())?);
    let barrier = Arc::new(Barrier::new(2));
    let mut workers = Vec::new();
    for id in 0..2_u8 {
        let db = Database::open_with_resources(
            dir.0.join(id.to_string()),
            options(),
            Arc::clone(&governor),
        )?;
        let barrier = Arc::clone(&barrier);
        let governor = Arc::clone(&governor);
        workers.push(thread::spawn(move || -> Result<()> {
            barrier.wait();
            for i in 0..24_u8 {
                db.put([i], [id, i], WriteOptions::sync())?;
                db.flush()?;
                assert_eq!(db.get([i])?, Some(vec![id, i]));
                let rows = db
                    .scan(.., ReadOptions::default())?
                    .collect::<Result<Vec<_>>>()?;
                assert_eq!(rows.len(), usize::from(i) + 1);
                let stats = governor.stats()?;
                assert!(
                    stats.noncached_descriptors.used + stats.cached_handles.open_handles
                        <= limits().file_descriptors
                );
                assert!(stats.block_cache.resident_bytes <= limits().block_cache_bytes);
            }
            db.verify(VerifyOptions::deep())?;
            db.close()
        }));
    }
    for worker in workers {
        worker.join().map_err(|_| Error::InternalInvariant {
            invariant: "I-GOVERNOR-THREAD",
            reason: "worker failed".into(),
        })??;
    }
    let stats = governor.stats()?;
    assert_eq!(stats.noncached_descriptors.used, 0);
    assert_eq!(stats.cached_handles.open_handles, 0);
    assert_eq!(stats.memtables.used, 0);
    assert_eq!(stats.iterators.used, 0);
    assert_eq!(stats.maintenance.used, 0);
    assert_eq!(stats.table_metadata.used, 0);
    Ok(())
}

#[test]
#[ignore = "explicit multi-database 2048 SST stress"]
fn thousands_of_tables_with_two_shared_cached_handles() -> Result<()> {
    let dir = Directory::new()?;
    let governor = Arc::new(ResourceGovernor::new(limits())?);
    let options = Options {
        l0_compaction_trigger: 4096,
        l0_slowdown_trigger: 4096,
        l0_stop_trigger: 8192,
        ..options()
    };
    let a = Database::open_with_resources(dir.0.join("a"), options.clone(), Arc::clone(&governor))?;
    let b = Database::open_with_resources(dir.0.join("b"), options, Arc::clone(&governor))?;
    for i in 0..1024_u32 {
        let key = i.to_be_bytes();
        a.put(key, b"a", WriteOptions::no_sync())?;
        a.flush()?;
        b.put(key, b"b", WriteOptions::no_sync())?;
        b.flush()?;
    }
    for i in 0..1024_u32 {
        assert_eq!(a.get(i.to_be_bytes())?, Some(b"a".to_vec()));
        assert_eq!(b.get(i.to_be_bytes())?, Some(b"b".to_vec()));
    }
    assert_eq!(
        a.scan(.., ReadOptions::default())?
            .collect::<Result<Vec<_>>>()?
            .len(),
        1024
    );
    assert_eq!(
        b.scan(.., ReadOptions::default())?
            .collect::<Result<Vec<_>>>()?
            .len(),
        1024
    );
    let stats = governor.stats()?;
    assert!(stats.cached_handles.open_handles <= 2);
    assert!(stats.cached_handles.evictions > 0);
    assert!(
        stats.noncached_descriptors.peak <= limits().file_descriptors - limits().cached_sst_handles
    );
    a.close()?;
    b.close()?;
    assert_eq!(governor.stats()?.cached_handles.open_handles, 0);
    Ok(())
}
