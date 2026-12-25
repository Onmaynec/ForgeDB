use forgedb::{
    ColumnFamilies, ColumnFamilyId, Database, DatabaseId, Error, Options, PhysicalCheckpointLimits,
    ReadOptions, Result, TransactionIsolation, VerifyOptions, WriteBatch, WriteOptions,
    export_archive, restore_archive,
};

fn temp(label: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("forgedb-range-{label}-{}", DatabaseId::random()))
}

fn cleanup(path: std::path::PathBuf) -> Result<()> {
    std::fs::remove_dir_all(&path).map_err(|source| Error::io("test_cleanup", Some(path), source))
}

#[test]
fn native_ranges_share_point_mvcc_and_survive_compaction() -> Result<()> {
    let path = temp("mvcc");
    let db = Database::open(&path, Options::default())?;
    for key in [b"a", b"b", b"c", b"d", b"e"] {
        db.put(key, key, WriteOptions::sync())?;
    }
    db.flush()?;
    db.put(b"bb", b"bb", WriteOptions::sync())?;
    let old = db.snapshot()?;
    let mut before = db.scan(.., ReadOptions::default())?;
    db.delete_range_native(b"b", b"d", WriteOptions::sync())?;
    let first = db.snapshot()?;
    db.delete_range_native(b"bb", b"c", WriteOptions::sync())?;
    db.delete_range_native(b"d", b"e", WriteOptions::sync())?;
    db.put(b"c", b"new", WriteOptions::sync())?;
    assert_eq!(db.get(b"b")?, None);
    assert_eq!(db.get(b"bb")?, None);
    assert_eq!(db.get(b"c")?, Some(b"new".to_vec()));
    assert_eq!(db.get(b"d")?, None);
    assert_eq!(db.get(b"e")?, Some(b"e".to_vec()));
    assert_eq!(
        db.get_with_options(b"c", ReadOptions::from_snapshot(&first))?,
        None
    );
    assert_eq!(
        db.get_with_options(b"c", ReadOptions::from_snapshot(&old))?,
        Some(b"c".to_vec())
    );
    assert_eq!(
        db.with_value(b"bb", ReadOptions::default(), |v| v.to_vec())?,
        None
    );
    assert_eq!(
        db.with_value(b"c", ReadOptions::default(), |v| v.to_vec())?,
        Some(b"new".to_vec())
    );
    assert_eq!(
        db.multi_get(&[b"b", b"c", b"c", b"e"], ReadOptions::default())?,
        vec![
            None,
            Some(b"new".to_vec()),
            Some(b"new".to_vec()),
            Some(b"e".to_vec())
        ]
    );
    assert!(matches!(
        db.multi_get_bounded(&[b"c", b"c"], ReadOptions::default(), 5),
        Err(Error::ResourceLimit { .. })
    ));
    let keys = |iter: forgedb::DbIterator| -> Result<Vec<Vec<u8>>> {
        iter.map(|row| row.map(|(key, _)| key)).collect()
    };
    assert_eq!(
        keys(db.scan(.., ReadOptions::default())?)?,
        vec![b"a".to_vec(), b"c".to_vec(), b"e".to_vec()]
    );
    assert_eq!(
        keys(db.scan_reverse(.., ReadOptions::default().with_limit(2))?)?,
        vec![b"e".to_vec(), b"c".to_vec()]
    );
    assert_eq!(
        keys(db.scan_prefix(b"b", ReadOptions::default())?)?,
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(before.by_ref().collect::<Result<Vec<_>>>()?.len(), 6);
    db.compact_range(None, None)?;
    assert_eq!(db.compact_native_ranges()?, 0);
    assert_eq!(
        keys(db.scan(.., ReadOptions::from_snapshot(&old))?)?.len(),
        6
    );
    assert_eq!(
        db.get_with_options(b"d", ReadOptions::from_snapshot(&first))?,
        Some(b"d".to_vec())
    );
    drop(old);
    drop(first);
    assert_eq!(db.compact_native_ranges()?, 3);
    assert_eq!(db.get(b"b")?, None);
    assert_eq!(db.get(b"c")?, Some(b"new".to_vec()));
    db.verify(VerifyOptions::default())?;
    assert!(forgedb_fs::read_identity(&forgedb_fs::NativeFileSystem, &path).is_err());
    db.close()?;
    drop(db);
    let db = Database::open(&path, Options::default())?;
    assert_eq!(
        keys(db.scan(.., ReadOptions::default())?)?,
        vec![b"a".to_vec(), b"c".to_vec(), b"e".to_vec()]
    );
    db.put(b"b", b"reinsert", WriteOptions::sync())?;
    assert_eq!(db.get(b"b")?, Some(b"reinsert".to_vec()));
    db.close()?;
    drop(db);
    cleanup(path)?;
    Ok(())
}

#[test]
fn range_conflicts_include_absent_keys_and_predicates() -> Result<()> {
    let path = temp("conflicts");
    let db = Database::open(&path, Options::default())?;
    let mut point = db.begin_transaction()?;
    point.put(b"b", b"w")?;
    let mut predicate = db.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
    assert_eq!(predicate.scan(b"b".to_vec()..b"d".to_vec(), 10)?.len(), 0);
    predicate.put(b"x", b"x")?;
    db.delete_range_native(b"a", b"c", WriteOptions::sync())?;
    assert!(matches!(
        point.commit(WriteOptions::sync()),
        Err(Error::Conflict { .. })
    ));
    assert!(matches!(
        predicate.commit(WriteOptions::sync()),
        Err(Error::Conflict { .. })
    ));
    assert!(
        db.delete_range_native(b"z", b"a", WriteOptions::sync())
            .is_err()
    );
    assert!(
        db.delete_range_native(b"a", b"z", WriteOptions::no_sync())
            .is_err()
    );
    let snapshot = db.snapshot()?;
    db.put(b"b", b"new", WriteOptions::sync())?;
    assert!(matches!(
        db.delete_range_native_if_snapshot(b"a", b"c", &snapshot, WriteOptions::sync()),
        Err(Error::Conflict { .. })
    ));
    db.delete_range_native_if_snapshot(b"d", b"e", &snapshot, WriteOptions::sync())?;
    drop(snapshot);
    drop(point);
    drop(predicate);
    db.close()?;
    drop(db);
    cleanup(path)?;
    Ok(())
}

#[test]
fn range_catalog_atomic_checkpoint_and_logical_downgrade() -> Result<()> {
    let root = temp("catalog");
    let checkpoint = temp("checkpoint");
    let archive = temp("archive");
    let restored = temp("restored");
    let group = ColumnFamilies::open(&root, Options::default())?;
    let a = ColumnFamilyId::DEFAULT;
    let b = group.create("named")?;
    for id in [a, b] {
        group.put(id, b"key", b"old", WriteOptions::sync())?;
        group.delete_range_native(id, b"k", b"l", WriteOptions::sync())?;
    }
    let old = group.snapshot_all()?;
    let mut batch = WriteBatch::new();
    batch.put(b"key", b"new")?;
    let transaction = group.write_atomic(vec![(a, batch.clone()), (b, batch)])?;
    assert_eq!(
        group.catalog_transaction_outcome(transaction)?,
        Some(forgedb::CatalogTransactionOutcome::Committed)
    );
    for id in [a, b] {
        assert_eq!(group.get(id, b"key")?, Some(b"new".to_vec()));
        assert_eq!(old.get(id, b"key")?, None);
        group.put(id, b"lost", b"old", WriteOptions::sync())?;
        group.delete_range_native(id, b"l", b"m", WriteOptions::sync())?;
    }
    drop(old);
    group.physical_checkpoint(&checkpoint, PhysicalCheckpointLimits::default())?;
    export_archive(&group, &archive)?;
    group.close()?;
    drop(group);
    for path in [&root, &checkpoint] {
        let group = ColumnFamilies::open(path, Options::default())?;
        if *path == root {
            assert_eq!(
                group.catalog_transaction_outcome(transaction)?,
                Some(forgedb::CatalogTransactionOutcome::Committed)
            );
        }
        for id in [a, b] {
            assert_eq!(group.get(id, b"key")?, Some(b"new".to_vec()));
            assert_eq!(group.get(id, b"lost")?, None);
        }
        group.close()?;
    }
    restore_archive(&archive, &restored, Options::default())?;
    assert!(forgedb_fs::read_identity(&forgedb_fs::NativeFileSystem, &restored).is_ok());
    let group = ColumnFamilies::open(&restored, Options::default())?;
    assert_eq!(group.get(a, b"key")?, Some(b"new".to_vec()));
    assert_eq!(group.get(a, b"lost")?, None);
    group.close()?;
    drop(group);
    for path in [root, checkpoint, restored] {
        cleanup(path)?;
    }
    std::fs::remove_file(&archive)
        .map_err(|source| Error::io("test_cleanup_archive", Some(archive), source))?;
    Ok(())
}

#[test]
fn native_range_matches_deterministic_point_model() -> Result<()> {
    use std::collections::BTreeMap;
    let path = temp("model");
    let mut db = Database::open(&path, Options::default())?;
    let mut model = BTreeMap::<Vec<u8>, Vec<u8>>::new();
    let mut rng = 0x92d6c823u32;
    for step in 0..180 {
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        let key = (rng >> 16) as u8 % 24 + 1;
        match rng % 4 {
            0 | 1 => {
                let value = step.to_string().into_bytes();
                db.put([key], &value, WriteOptions::sync())?;
                model.insert(vec![key], value);
            }
            2 => {
                let end = (key + 1 + (rng >> 8) as u8 % 8).min(32);
                db.delete_range_native([key], [end], WriteOptions::sync())?;
                model.retain(|k, _| k[0] < key || k[0] >= end);
            }
            _ => {
                db.delete([key], WriteOptions::sync())?;
                model.remove(&vec![key]);
            }
        }
        if step % 13 == 0 {
            db.flush()?;
        }
        if step % 29 == 0 {
            db.compact_native_ranges()?;
        }
        if step % 37 == 0 {
            db.close()?;
            drop(db);
            db = Database::open(&path, Options::default())?;
        }
        let actual = db
            .scan(.., ReadOptions::default())?
            .collect::<Result<BTreeMap<_, _>>>()?;
        assert_eq!(actual, model, "step {step}");
        let mut expected = model
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>();
        expected.reverse();
        assert_eq!(
            db.scan_reverse(.., ReadOptions::default())?
                .collect::<Result<Vec<_>>>()?,
            expected,
            "step {step}"
        );
        for key in 1u8..=24 {
            assert_eq!(
                db.get([key])?,
                model.get(&vec![key]).cloned(),
                "step {step} key {key}"
            );
        }
    }
    db.close()?;
    drop(db);
    cleanup(path)?;
    Ok(())
}

#[test]
fn native_long_range_amplification() -> Result<()> {
    let path = temp("amplification");
    let db = Database::open(&path, Options::default())?;
    let mut batch = WriteBatch::new();
    for key in 0u32..10_000 {
        batch.put(key.to_be_bytes(), b"value")?;
    }
    db.write(batch, WriteOptions::sync())?;
    db.flush()?;
    let old = db.snapshot()?;
    let before = db.maintenance_stats()?;
    let begin = std::time::Instant::now();
    db.delete_range_native(
        0u32.to_be_bytes(),
        10_000u32.to_be_bytes(),
        WriteOptions::sync(),
    )?;
    let elapsed = begin.elapsed();
    let after = db.maintenance_stats()?;
    let wal_bytes = after.committed_payload_bytes - before.committed_payload_bytes;
    let mut range_sst_bytes = 0u64;
    for entry in std::fs::read_dir(&path)
        .map_err(|source| Error::io("test_read_dir", Some(path.clone()), source))?
    {
        let entry =
            entry.map_err(|source| Error::io("test_read_dir_entry", Some(path.clone()), source))?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("RANGE-SST-")
        {
            range_sst_bytes += entry
                .metadata()
                .map_err(|source| Error::io("test_file_metadata", Some(entry.path()), source))?
                .len();
        }
    }
    assert!(wal_bytes <= 128);
    assert!(range_sst_bytes <= 128);
    assert_eq!(after.flush_output_bytes, before.flush_output_bytes);
    let pool_before = db.table_handle_stats()?;
    let cache_before = db.cache_stats()?;
    for key in 0u32..10_000 {
        assert_eq!(db.get(key.to_be_bytes())?, None);
    }
    assert_eq!(db.scan(.., ReadOptions::default())?.count(), 0);
    let pool_after = db.table_handle_stats()?;
    let cache_after = db.cache_stats()?;
    assert_eq!(
        pool_after.hits + pool_after.misses,
        pool_before.hits + pool_before.misses
    );
    assert_eq!(
        cache_after.hits + cache_after.misses,
        cache_before.hits + cache_before.misses
    );
    assert_eq!(
        db.scan(.., ReadOptions::from_snapshot(&old))?
            .collect::<Result<Vec<_>>>()?
            .len(),
        10_000
    );
    println!(
        "10000 keys: interval WAL={wal_bytes} bytes, live range SST={range_sst_bytes} bytes; 10000 covered GETs + full latest scan: zero point SST handle/cache accesses; sync elapsed={elapsed:?}"
    );
    drop(old);
    db.close()?;
    drop(db);
    cleanup(path)?;
    Ok(())
}

#[test]
fn range_limits_and_corrupt_sst_fail_closed() -> Result<()> {
    let path = temp("limits");
    let options = Options {
        max_batch_operations: 2,
        ..Options::default()
    };
    let db = Database::open(&path, options.clone())?;
    db.delete_range_native(b"a", b"b", WriteOptions::sync())?;
    db.delete_range_native(b"c", b"d", WriteOptions::sync())?;
    assert!(matches!(
        db.delete_range_native(b"e", b"f", WriteOptions::sync()),
        Err(Error::ResourceLimit { .. })
    ));
    db.put(b"e", b"untouched", WriteOptions::sync())?;
    assert_eq!(db.get(b"e")?, Some(b"untouched".to_vec()));
    db.close()?;
    drop(db);
    let fs = forgedb_fs::NativeFileSystem;
    let identity = forgedb_fs::read_storage_identity(&fs, &path)?;
    let generation = identity
        .range_generation
        .ok_or_else(|| Error::corruption("test", "missing range generation"))?;
    let file = path.join(format!("RANGE-SST-{generation}.bin"));
    let mut bytes = std::fs::read(&file)
        .map_err(|source| Error::io("test_read_range", Some(file.clone()), source))?;
    bytes[56] ^= 0x80;
    std::fs::write(&file, bytes)
        .map_err(|source| Error::io("test_corrupt_range", Some(file), source))?;
    assert!(matches!(
        Database::open(&path, options),
        Err(Error::Corruption { .. })
    ));
    cleanup(path)
}
