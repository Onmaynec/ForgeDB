use std::fs;
use std::ops::Bound;
use std::path::PathBuf;
use std::sync::Arc;

use forgedb::{
    ColumnFamilies, ColumnFamilyId, Database, DatabaseId, Error, FamilyMaintenance, Options,
    PhysicalCheckpointLimits, ReadOptions, ResourceGovernor, ResourceLimits, Result,
    TableCompression, TransactionIsolation, VerifyOptions, WriteOptions,
};

struct TestDir(PathBuf);
impl TestDir {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("forgedb-v170-{}", DatabaseId::random()));
        fs::create_dir(&path).map_err(|e| Error::io("test_create", Some(path.clone()), e))?;
        Ok(Self(path))
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn coordinated_families_evict_without_losing_unlogged_data_or_pins() -> Result<()> {
    let root = TestDir::new()?;
    let resources = Arc::new(ResourceGovernor::new(ResourceLimits::default())?);
    let group =
        ColumnFamilies::open_coordinated(&root.0, Options::default(), resources.clone(), 1)?;
    let first = group.create("first")?;
    let second = group.create("second")?;
    group.put(first, b"k", b"no-wal", WriteOptions::disable_wal())?;
    let snapshot = group.snapshot(first)?;
    assert!(matches!(
        group.get(second, b"k"),
        Err(Error::ResourceLimit {
            resource: "open_named_families",
            ..
        })
    ));
    assert!(group.release_idle(1)?.is_empty());
    assert_eq!(
        group.get_with_options(first, b"k", ReadOptions::from_snapshot(&snapshot))?,
        Some(b"no-wal".to_vec())
    );
    drop(snapshot);
    let mut transaction = group.begin_transaction(first)?;
    assert!(group.release_idle(1)?.is_empty());
    transaction.rollback()?;
    drop(transaction);
    let mut iterator = group.scan(first, .., ReadOptions::default())?;
    assert!(group.release_idle(1)?.is_empty());
    assert_eq!(
        iterator.next().transpose()?,
        Some((b"k".to_vec(), b"no-wal".to_vec()))
    );
    drop(iterator);
    assert_eq!(group.get(second, b"k")?, None);
    assert_eq!(group.residency()?.open_named, 1);
    assert_eq!(group.get(first, b"k")?, Some(b"no-wal".to_vec()));
    assert_eq!(group.release_idle(10)?, vec![first]);
    assert_eq!(group.residency()?.open_named, 0);
    assert!(matches!(
        group.snapshot_all(),
        Err(Error::ResourceLimit {
            resource: "open_named_families",
            ..
        })
    ));
    assert_eq!(group.residency()?.registered_named, 2);
    let before = resources.stats()?.noncached_descriptors.used;
    let a = group.maintain(FamilyMaintenance::Flush, None, 2)?;
    assert_eq!(a.completed, vec![ColumnFamilyId::DEFAULT, first]);
    assert_eq!(a.next_after, Some(first));
    let b = group.maintain(FamilyMaintenance::CheckpointManifest, a.next_after, 2)?;
    assert_eq!(b.completed, vec![second]);
    assert_eq!(b.next_after, None);
    group.release_idle(10)?;
    assert_eq!(resources.stats()?.noncached_descriptors.used, before);
    group.close()?;
    drop(group);
    let group = ColumnFamilies::open(&root.0, Options::default())?;
    assert_eq!(group.get(first, b"k")?, Some(b"no-wal".to_vec()));
    assert_eq!(group.list()?.len(), 3);
    group.close()?;
    Ok(())
}

#[test]
fn exact_predicates_include_tombstone_aba_in_sst_and_exclude_disjoint_keys() -> Result<()> {
    let root = TestDir::new()?;
    let db = Database::open(&root.0, Options::default())?;
    let mut tx = db.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
    assert!(tx.scan(b"a".to_vec()..b"m".to_vec(), 1)?.is_empty());
    db.put(b"m", b"outside", WriteOptions::sync())?;
    db.flush()?;
    db.compact_range(None, None)?;
    tx.commit(WriteOptions::sync())?;
    let mut tx = db.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
    assert!(
        tx.scan_reverse(
            (
                Bound::Excluded(b"a".to_vec()),
                Bound::Included(b"m".to_vec())
            ),
            1
        )?
        .len()
            == 1
    );
    db.put(b"k", b"temporary", WriteOptions::sync())?;
    db.flush()?;
    db.delete(b"k", WriteOptions::sync())?;
    db.flush()?;
    db.compact_range(None, None)?;
    assert!(
        matches!(tx.commit(WriteOptions::sync()), Err(Error::Conflict { keys }) if keys.is_empty())
    );
    let mut tx = db.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
    tx.scan_prefix(b"z:", 1)?;
    let mark = tx.savepoint()?;
    tx.put(b"other", b"discard")?;
    tx.rollback_to_savepoint(mark)?;
    db.put(b"z:phantom", b"new", WriteOptions::sync())?;
    assert!(matches!(
        tx.commit(WriteOptions::sync()),
        Err(Error::Conflict { .. })
    ));
    db.close()?;
    Ok(())
}

#[test]
fn range_delete_is_bounded_atomic_and_snapshot_safe() -> Result<()> {
    let root = TestDir::new()?;
    let db = Database::open(&root.0, Options::default())?;
    for key in [b"a", b"b", b"c", b"d"] {
        db.put(key, b"value", WriteOptions::sync())?;
    }
    db.flush()?;
    let before = db.snapshot()?;
    assert!(matches!(
        db.delete_range_bounded(b"b".to_vec()..=b"c".to_vec(), 1, WriteOptions::sync()),
        Err(Error::ResourceLimit { .. })
    ));
    assert_eq!(db.get(b"b")?, Some(b"value".to_vec()));
    assert_eq!(
        db.delete_range_bounded(b"b".to_vec()..=b"c".to_vec(), 2, WriteOptions::sync())?,
        2
    );
    assert_eq!(db.get(b"b")?, None);
    assert_eq!(db.get(b"c")?, None);
    assert_eq!(
        db.get_with_options(b"b", ReadOptions::from_snapshot(&before))?,
        Some(b"value".to_vec())
    );
    assert_eq!(db.get(b"a")?, Some(b"value".to_vec()));
    assert_eq!(db.get(b"d")?, Some(b"value".to_vec()));
    db.flush()?;
    db.compact_range(None, None)?;
    assert_eq!(
        db.get_with_options(b"c", ReadOptions::from_snapshot(&before))?,
        Some(b"value".to_vec())
    );
    drop(before);
    db.close()?;
    drop(db);
    let db = Database::open(&root.0, Options::default())?;
    assert_eq!(db.get(b"b")?, None);
    assert_eq!(db.get(b"c")?, None);
    db.close()
}

#[test]
fn compressed_tables_read_through_all_paths_and_reopen_with_raw_writer() -> Result<()> {
    let root = TestDir::new()?;
    let raw = root.0.join("raw");
    let compressed = root.0.join("compressed");
    let payload = vec![b'x'; 2048];
    let load = |db: &Database| -> Result<()> {
        for idx in 0..100u32 {
            db.put(idx.to_be_bytes(), &payload, WriteOptions::no_sync())?;
        }
        db.flush()
    };
    let raw = Database::open(raw, Options::default())?;
    load(&raw)?;
    let raw_size = raw.maintenance_stats()?.live_sst_bytes;
    raw.close()?;
    let db = Database::open(&compressed, Options::default())?
        .with_table_compression(TableCompression::Rle)?;
    load(&db)?;
    let compressed_size = db.maintenance_stats()?.live_sst_bytes;
    assert!(
        compressed_size < raw_size / 5,
        "{compressed_size} vs {raw_size}"
    );
    let snapshot = db.snapshot()?;
    db.put(50u32.to_be_bytes(), b"new", WriteOptions::sync())?;
    db.delete(51u32.to_be_bytes(), WriteOptions::sync())?;
    db.flush()?;
    db.compact_range(None, None)?;
    assert_eq!(db.get(50u32.to_be_bytes())?, Some(b"new".to_vec()));
    assert_eq!(db.get(51u32.to_be_bytes())?, None);
    assert_eq!(
        db.get_with_options(51u32.to_be_bytes(), ReadOptions::from_snapshot(&snapshot))?,
        Some(payload.clone())
    );
    let rows = db
        .scan_reverse(
            49u32.to_be_bytes().to_vec()..=51u32.to_be_bytes().to_vec(),
            ReadOptions::from_snapshot(&snapshot),
        )?
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].0, 51u32.to_be_bytes());
    assert!(rows.iter().all(|row| row.1 == payload));
    let latest = db
        .scan_prefetch(.., ReadOptions::default())?
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(latest.len(), 99);
    assert!(db.verify(VerifyOptions::deep())?.entries_checked >= 100);
    drop(snapshot);
    db.close()?;
    drop(db);
    let db = Database::open(&compressed, Options::default())?;
    assert_eq!(db.get(0u32.to_be_bytes())?, Some(payload));
    db.put(b"raw-new", b"v1", WriteOptions::sync())?;
    db.flush()?;
    assert_eq!(db.get(b"raw-new")?, Some(b"v1".to_vec()));
    db.verify(VerifyOptions::deep())?;
    db.close()
}

#[test]
fn physical_checkpoint_preserves_original_identity_and_does_not_replace_target() -> Result<()> {
    let root = TestDir::new()?;
    let source = root.0.join("db");
    let target = root.0.join("copy");
    let db = Database::open(&source, Options::default())?
        .with_table_compression(TableCompression::Rle)?;
    db.put(b"sst", vec![3; 4096], WriteOptions::sync())?;
    db.flush()?;
    db.put(b"volatile", b"captured", WriteOptions::disable_wal())?;
    fs::write(source.join("unrelated-user-file"), b"not storage")
        .map_err(|e| Error::io("test_write", None, e))?;
    let id = db.identity();
    let seq = db.snapshot()?.sequence();
    assert!(matches!(
        db.physical_checkpoint(
            &target,
            PhysicalCheckpointLimits {
                max_bytes: 1,
                max_files: 100
            }
        ),
        Err(Error::ResourceLimit { .. })
    ));
    assert!(!target.exists());
    assert!(
        !fs::read_dir(&root.0)
            .map_err(|e| Error::io("test_list", None, e))?
            .any(|entry| entry.is_ok_and(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".forgedb-physical-checkpoint-")
            }))
    );
    assert!(
        db.physical_checkpoint(source.join("nested"), PhysicalCheckpointLimits::default())
            .is_err()
    );
    let report = db.physical_checkpoint(&target, PhysicalCheckpointLimits::default())?;
    assert_eq!(report.families[0].database_id, id);
    assert_eq!(report.families[0].sequence, seq);
    assert!(report.files >= 5);
    assert!(!target.join("unrelated-user-file").exists());
    db.put(b"volatile", b"later", WriteOptions::sync())?;
    assert!(
        db.physical_checkpoint(&target, PhysicalCheckpointLimits::default())
            .is_err()
    );
    let copy = Database::open(&target, Options::default())?;
    assert_eq!(copy.identity(), id);
    assert_eq!(copy.snapshot()?.sequence(), seq);
    assert_eq!(copy.get(b"volatile")?, Some(b"captured".to_vec()));
    assert_eq!(copy.get(b"sst")?, Some(vec![3; 4096]));
    // Physically independent copies can evolve separately.
    copy.put(b"copy-only", b"yes", WriteOptions::sync())?;
    assert_eq!(db.get(b"copy-only")?, None);
    copy.close()?;
    db.close()
}

#[test]
fn catalog_checkpoint_keeps_ids_and_frontier_without_retired_catalogs() -> Result<()> {
    let root = TestDir::new()?;
    let source = root.0.join("db");
    let target = root.0.join("checkpoint");
    let group = ColumnFamilies::open(&source, Options::default())?;
    let obsolete = group.create("old")?;
    let live = group.create("live")?;
    group.drop_family(obsolete)?;
    let retired_high = group.create("high")?;
    group.drop_family(retired_high)?;
    group.put(
        ColumnFamilyId::DEFAULT,
        b"k",
        b"default",
        WriteOptions::no_sync(),
    )?;
    group.put(live, b"k", b"named", WriteOptions::disable_wal())?;
    let identity = group.snapshot(live)?.database_id();
    assert!(
        group
            .default_database()
            .physical_checkpoint(&target, PhysicalCheckpointLimits::default())
            .is_err()
    );
    let report = group.physical_checkpoint(&target, PhysicalCheckpointLimits::default())?;
    assert_eq!(report.families.len(), 2);
    assert_eq!(report.families[1].id, live);
    assert_eq!(report.families[1].database_id, identity);
    assert!(
        !target
            .join(".forgedb-column-families")
            .join(format!("CF-{:010}", obsolete.get()))
            .exists()
    );
    group.put(live, b"k", b"changed", WriteOptions::sync())?;
    group.close()?;
    let restored = ColumnFamilies::open(&target, Options::default())?;
    assert_eq!(
        restored.get(ColumnFamilyId::DEFAULT, b"k")?,
        Some(b"default".to_vec())
    );
    assert_eq!(restored.get(live, b"k")?, Some(b"named".to_vec()));
    assert_eq!(restored.snapshot(live)?.database_id(), identity);
    assert!(restored.create("next")?.get() > retired_high.get());
    restored.close()
}

#[test]
fn compression_checksum_damage_fails_point_scan_and_deep_verify() -> Result<()> {
    let root = TestDir::new()?;
    let db = Database::open(&root.0, Options::default())?
        .with_table_compression(TableCompression::Rle)?;
    db.put(b"key", vec![7; 4096], WriteOptions::sync())?;
    db.flush()?;
    let inventory = db.file_inventory()?;
    assert_eq!(inventory.live_sst.len(), 1);
    let path = root.0.join(&inventory.live_sst[0]);
    let mut bytes = fs::read(&path).map_err(|e| Error::io("test_read", Some(path.clone()), e))?;
    assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), 2);
    // First data payload starts at 64; mutate after the compressed length.
    bytes[70] ^= 0x80;
    fs::write(&path, bytes).map_err(|e| Error::io("test_write", Some(path), e))?;
    assert!(matches!(db.get(b"key"), Err(Error::Corruption { .. })));
    assert!(db.scan(.., ReadOptions::default()).is_err());
    assert!(db.verify(VerifyOptions::deep()).is_err());
    db.close()
}

#[test]
fn serializable_predicate_charge_is_bounded_and_deduplicated() -> Result<()> {
    let root = TestDir::new()?;
    let db = Database::open(
        &root.0,
        Options {
            max_batch_operations: 2,
            ..Options::default()
        },
    )?;
    let mut tx = db.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
    for _ in 0..10 {
        tx.scan_prefix(b"first", 1)?;
    }
    tx.scan_prefix(b"second", 1)?;
    assert!(matches!(
        tx.scan_prefix(b"third", 1),
        Err(Error::ResourceLimit {
            resource: "transaction_predicates",
            ..
        })
    ));
    db.put(b"third", b"untracked", WriteOptions::sync())?;
    tx.commit(WriteOptions::sync())?;
    db.close()
}
