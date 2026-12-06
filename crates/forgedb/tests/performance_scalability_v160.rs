use forgedb::{
    BackgroundOptions, Database, DatabaseId, Error, Options, ReadOptions, ResourceGovernor,
    ResourceLimits, Result, TuningProfile, VerifyOptions, WriteOptions,
};
use std::ops::Bound;
use std::path::PathBuf;
use std::sync::Arc;

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("forgedb-v160-{}", DatabaseId::random())))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn multiget_checks_duplicate_values_before_copying_in_memtable_and_disk() -> Result<()> {
    let dir = Directory::new();
    let options = Options {
        max_value_size: 4096,
        max_batch_size: 8192,
        ..Options::default()
    };
    let db = Database::open(&dir.0, options)?;
    db.put(b"large", vec![7; 4096], WriteOptions::sync())?;
    db.put(b"small", b"x", WriteOptions::sync())?;
    let snapshot = db.snapshot()?;
    for flushed in [false, true] {
        if flushed {
            db.flush()?;
        }
        let keys = [b"large".as_slice(), b"missing", b"large"];
        assert_eq!(
            db.multi_get(&keys, ReadOptions::default())?,
            vec![Some(vec![7; 4096]), None, Some(vec![7; 4096])]
        );
        assert!(matches!(
            db.multi_get(&[b"large"; 3], ReadOptions::default()),
            Err(Error::ResourceLimit {
                resource: "multi_get_result_bytes",
                ..
            })
        ));
        assert!(matches!(
            db.multi_get_bounded(&keys, ReadOptions::default(), 8191),
            Err(Error::ResourceLimit {
                resource: "multi_get_result_bytes",
                ..
            })
        ));
        assert_eq!(
            db.multi_get_bounded(&[b"missing"], ReadOptions::default(), 0)?,
            vec![None]
        );
    }
    db.delete(b"large", WriteOptions::sync())?;
    assert_eq!(
        db.multi_get(&[b"large"; 3], ReadOptions::default())?,
        vec![None; 3]
    );
    assert!(
        db.multi_get(&[b"large"; 3], ReadOptions::from_snapshot(&snapshot))
            .is_err()
    );
    Ok(())
}

#[test]
fn narrow_scan_does_not_charge_entire_memtable_and_preserves_binary_bounds() -> Result<()> {
    let dir = Directory::new();
    let governor = Arc::new(ResourceGovernor::new(ResourceLimits {
        iterator_bytes: 4096,
        ..ResourceLimits::default()
    })?);
    let options = Options {
        data_block_size: 1024,
        ..Options::default()
    };
    let db = Database::open_with_resources(&dir.0, options, Arc::clone(&governor))?;
    for n in 0..200u16 {
        db.put(n.to_be_bytes(), vec![1; 256], WriteOptions::no_sync())?;
    }
    let snapshot = db.snapshot()?;
    db.put(199u16.to_be_bytes(), vec![2; 256], WriteOptions::sync())?;
    let range = (
        Bound::Excluded(197u16.to_be_bytes().to_vec()),
        Bound::Included(199u16.to_be_bytes().to_vec()),
    );
    for flushed in [false, true] {
        if flushed {
            db.flush()?;
        }
        let opts = ReadOptions::from_snapshot(&snapshot);
        let rows = db
            .scan(range.clone(), opts.clone())?
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(
            rows,
            vec![
                (198u16.to_be_bytes().to_vec(), vec![1; 256]),
                (199u16.to_be_bytes().to_vec(), vec![1; 256])
            ]
        );
        let rev = db
            .scan_reverse(range.clone(), opts)?
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(rev, rows.into_iter().rev().collect::<Vec<_>>());
    }
    assert!(governor.stats()?.iterators.peak <= 4096);
    assert_eq!(governor.stats()?.iterators.used, 0);
    Ok(())
}

#[test]
fn indexed_own_writes_preserve_repeated_operations_and_savepoints() -> Result<()> {
    let dir = Directory::new();
    let db = Database::open(&dir.0, Options::default())?;
    let mut tx = db.begin_transaction()?;
    for n in 0..4096u32 {
        tx.put(n.to_be_bytes(), n.to_be_bytes())?;
    }
    let mark = tx.savepoint()?;
    for n in 0..4096u32 {
        tx.delete(n.to_be_bytes())?;
    }
    tx.put(0u32.to_be_bytes(), b"restored")?;
    assert_eq!(tx.get(0u32.to_be_bytes())?, Some(b"restored".to_vec()));
    assert_eq!(tx.get(1u32.to_be_bytes())?, None);
    tx.rollback_to_savepoint(mark)?;
    for n in 0..4096u32 {
        assert_eq!(tx.get(n.to_be_bytes())?, Some(n.to_be_bytes().to_vec()));
    }
    tx.delete(1u32.to_be_bytes())?;
    tx.commit(WriteOptions::sync())?;
    assert_eq!(
        db.get(0u32.to_be_bytes())?,
        Some(0u32.to_be_bytes().to_vec())
    );
    assert_eq!(db.get(1u32.to_be_bytes())?, None);
    db.flush()?;
    db.verify(VerifyOptions::deep())?;
    Ok(())
}

#[test]
fn smallest_budget_repeated_overwrites_progress_and_reopen() -> Result<()> {
    for background in [false, true] {
        let dir = Directory::new();
        let options = Options {
            target_sst_size: 4096,
            max_compaction_bytes: 4096,
            l0_compaction_trigger: 2,
            l0_slowdown_trigger: 2,
            l0_stop_trigger: 2,
            ..Options::default()
        };
        let db = if background {
            Database::open_background(&dir.0, options.clone(), BackgroundOptions::default())?
        } else {
            Database::open(&dir.0, options.clone())?
        };
        for revision in 0..40u8 {
            db.put(b"same", vec![revision; 3000], WriteOptions::sync())?;
            db.flush()?;
            assert_eq!(db.get(b"same")?, Some(vec![revision; 3000]));
        }
        let stats = db.maintenance_stats()?;
        assert!(stats.promoted_bytes > 0);
        assert!(stats.retirement_fingerprint_bytes > 0);
        assert!(stats.compactions > 0);
        assert_eq!(stats.compaction_output_bytes, 0);
        db.compact_range(None, None)?;
        db.verify(VerifyOptions::deep())?;
        db.close()?;
        drop(db);
        let db = Database::open(&dir.0, options)?;
        assert_eq!(db.get(b"same")?, Some(vec![39; 3000]));
        db.verify(VerifyOptions::deep())?;
    }
    Ok(())
}

#[test]
fn pressure_fallback_preserves_snapshot_and_tombstone() -> Result<()> {
    let dir = Directory::new();
    let options = Options {
        target_sst_size: 8 * 1024,
        max_compaction_bytes: 32 * 1024,
        data_block_size: 1024,
        l0_compaction_trigger: 4,
        l0_slowdown_trigger: 4,
        l0_stop_trigger: 5,
        ..Options::default()
    };
    let db = Database::open(&dir.0, options)?;
    for n in 0..8u8 {
        db.put([n], vec![0; 800], WriteOptions::no_sync())?;
    }
    db.flush()?;
    let snapshot = db.snapshot()?;
    for revision in 1..=5u8 {
        for n in 0..8u8 {
            if n == 7 {
                db.delete([n], WriteOptions::no_sync())?;
            } else {
                db.put([n], vec![revision; 800], WriteOptions::no_sync())?;
            }
        }
        db.flush()?;
    }
    for n in 0..8u8 {
        assert_eq!(
            db.get_with_options([n], ReadOptions::from_snapshot(&snapshot))?,
            Some(vec![0; 800])
        );
        assert_eq!(db.get([n])?, if n == 7 { None } else { Some(vec![5; 800]) });
    }
    db.verify(VerifyOptions::deep())?;
    drop(snapshot);
    db.compact_range(None, None)?;
    assert_eq!(db.get([7])?, None);
    Ok(())
}

#[test]
fn validated_profiles_and_maximum_value_preflight() -> Result<()> {
    let defaults = Options::default();
    assert_eq!(
        defaults.effective_max_value_size(defaults.max_key_size)?,
        defaults.max_value_size
    );
    for profile in [
        TuningProfile::LowMemory,
        TuningProfile::ReadHeavy,
        TuningProfile::WriteHeavy,
    ] {
        let (options, resource_limits) = profile.configuration()?;
        options.validate_with_resources(&resource_limits)?;
        let dir = Directory::new();
        let db = Database::open_with_resources(
            &dir.0,
            options,
            Arc::new(ResourceGovernor::new(resource_limits)?),
        )?;
        db.put(b"key", b"value", WriteOptions::sync())?;
        db.flush()?;
        assert_eq!(db.get(b"key")?, Some(b"value".to_vec()));
    }
    let dir = Directory::new();
    let options = Options {
        memtable_size: 512,
        ..Options::default()
    };
    let max = options.effective_max_value_size(1)?;
    let db = Database::open(&dir.0, options)?;
    db.put(b"a", vec![5; max], WriteOptions::sync())?;
    assert!(matches!(
        db.put(b"b", vec![6; max + 1], WriteOptions::sync()),
        Err(Error::ResourceLimit {
            resource: "memtable_memory",
            ..
        })
    ));
    assert_eq!(db.get(b"a")?, Some(vec![5; max]));
    assert_eq!(db.get(b"b")?, None);
    Ok(())
}

#[test]
fn compaction_bottommost_checks_full_target_span() -> Result<()> {
    let dir = Directory::new();
    let options = Options {
        l0_compaction_trigger: 1,
        l0_slowdown_trigger: 2,
        l0_stop_trigger: 3,
        ..Options::default()
    };
    let db = Database::open(&dir.0, options)?;
    db.put(b"z", b"old", WriteOptions::sync())?;
    db.compact_range(None, None)?;
    db.put(b"a", b"first", WriteOptions::sync())?;
    db.delete(b"z", WriteOptions::sync())?;
    db.flush()?;
    assert_eq!(db.get(b"z")?, None);
    db.put(b"a", b"second", WriteOptions::sync())?;
    db.flush()?;
    assert_eq!(db.get(b"z")?, None);
    db.verify(VerifyOptions::deep())?;
    Ok(())
}

#[test]
fn data_corruption_rejected_by_point_range_and_deep_verify() -> Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let dir = Directory::new();
    let db = Database::open(&dir.0, Options::default())?;
    db.put(b"key", b"value", WriteOptions::sync())?;
    db.flush()?;
    db.close()?;
    drop(db);
    let path = std::fs::read_dir(&dir.0)
        .map_err(|e| Error::io("test_dir", None, e))?
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "sst"))
        .ok_or_else(|| Error::corruption("test", "expected SST"))?;
    let io = |e| Error::io("test_mutate", Some(path.clone()), e);
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(io)?;
    file.seek(SeekFrom::Start(forgedb_sstable::SST_HEADER_SIZE as u64 + 8))
        .map_err(io)?;
    let mut byte = [0];
    file.read_exact(&mut byte).map_err(io)?;
    file.seek(SeekFrom::Current(-1)).map_err(io)?;
    byte[0] ^= 0x80;
    file.write_all(&byte).map_err(io)?;
    file.sync_all().map_err(io)?;
    drop(file);
    let db = Database::open(&dir.0, Options::default())?;
    assert!(db.get(b"key").is_err());
    assert!(
        db.scan(.., ReadOptions::default())
            .and_then(|it| it.collect::<Result<Vec<_>>>())
            .is_err()
    );
    assert!(
        db.scan(
            ..,
            ReadOptions {
                verify_checksums: false,
                ..ReadOptions::default()
            }
        )
        .is_err()
    );
    assert!(db.verify(VerifyOptions::deep()).is_err());
    Ok(())
}

#[test]
fn default_maximum_key_and_value_fit_fresh_memtable() -> Result<()> {
    let dir = Directory::new();
    let options = Options::default();
    let key = vec![b'k'; options.max_key_size];
    let value = vec![5; options.max_value_size];
    let db = Database::open(&dir.0, options)?;
    db.put(&key, &value, WriteOptions::sync())?;
    assert_eq!(db.get(&key)?.as_deref(), Some(value.as_slice()));
    db.close()?;
    Ok(())
}
