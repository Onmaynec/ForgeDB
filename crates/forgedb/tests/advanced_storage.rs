use std::fs;
use std::path::PathBuf;

use forgedb::{
    CheckpointLimits, ColumnFamilies, ColumnFamilyId, Database, DatabaseId, Error,
    FamilyMaintenance, Options, ReadOptions, Result, VerifyOptions, WriteOptions,
    create_physical_checkpoint,
};

fn test_directory() -> Result<PathBuf> {
    let path = std::env::temp_dir().join(format!("forgedb-advanced-{}", DatabaseId::random()));
    fs::create_dir(&path).map_err(|error| Error::io("test_dir", Some(path.clone()), error))?;
    Ok(path)
}

#[test]
fn checkpoint_preserves_identities_catalog_traces_and_live_files() -> Result<()> {
    let root = test_directory()?;
    let source = root.join("source");
    let target = root.join("copy");
    let families = ColumnFamilies::open(&source, Options::default())?;
    let id = families.create("binary")?;
    let removed = families.create("retired")?;
    families.drop_family(removed)?;
    families.put(id, [0, 255], b"child", WriteOptions::sync())?;
    families.flush(id)?;
    let db = families.default_database();
    let identity = db.identity();
    db.put(b"sst", b"value", WriteOptions::sync())?;
    db.flush()?;
    db.put(b"wal", b"unflushed", WriteOptions::sync())?;
    db.checkpoint_manifest()?;
    let snapshot = db.snapshot()?;
    let sequence = snapshot.sequence();
    drop(snapshot);
    assert!(matches!(
        create_physical_checkpoint(
            &source,
            &target,
            Options::default(),
            CheckpointLimits::default()
        ),
        Err(Error::Busy { .. })
    ));
    assert!(!target.exists());
    families.close()?;
    drop(families);
    fs::write(source.join("arbitrary-user-file"), b"not storage")
        .map_err(|error| Error::io("test_user_file", Some(source.clone()), error))?;
    let report = create_physical_checkpoint(
        &source,
        &target,
        Options::default(),
        CheckpointLimits::default(),
    )?;
    assert_eq!(report.families, 2);
    assert!(report.files >= 10);
    assert!(report.bytes > 0);
    assert!(!target.join("arbitrary-user-file").exists());
    let copy = ColumnFamilies::open(&target, Options::default())?;
    assert_eq!(copy.default_database().identity(), identity);
    assert_eq!(copy.default_database().snapshot()?.sequence(), sequence);
    assert_eq!(copy.get(id, [0, 255])?, Some(b"child".to_vec()));
    assert_eq!(
        copy.get(ColumnFamilyId::DEFAULT, b"sst")?,
        Some(b"value".to_vec())
    );
    assert_eq!(
        copy.get(ColumnFamilyId::DEFAULT, b"wal")?,
        Some(b"unflushed".to_vec())
    );
    assert!(copy.create("new")?.get() > removed.get());
    copy.verify(id, VerifyOptions::deep())?;
    copy.close()?;
    drop(copy);
    assert!(
        create_physical_checkpoint(
            &source,
            &target,
            Options::default(),
            CheckpointLimits::default()
        )
        .is_err()
    );
    assert!(
        create_physical_checkpoint(
            &source,
            source.join("nested"),
            Options::default(),
            CheckpointLimits::default()
        )
        .is_err()
    );
    let budget = root.join("budget");
    assert!(matches!(
        create_physical_checkpoint(
            &source,
            &budget,
            Options::default(),
            CheckpointLimits {
                max_bytes: 1,
                ..CheckpointLimits::default()
            }
        ),
        Err(Error::ResourceLimit { .. })
    ));
    assert!(!budget.exists());
    assert_eq!(
        fs::read_dir(&root)
            .map_err(|error| Error::io("test_list", Some(root.clone()), error))?
            .count(),
        2
    );
    fs::remove_dir_all(&root).map_err(|error| Error::io("test_cleanup", Some(root), error))?;
    Ok(())
}

#[test]
fn bounded_delete_range_is_atomic_keeps_snapshots_and_recovers() -> Result<()> {
    let root = test_directory()?;
    let db = Database::open(&root, Options::default())?;
    for key in [b"a", b"b", b"c", b"d"] {
        db.put(key, b"value", WriteOptions::sync())?;
    }
    let snap = db.snapshot()?;
    assert!(matches!(
        db.delete_range(b"b".to_vec()..b"d".to_vec(), 1, WriteOptions::sync()),
        Err(Error::ResourceLimit {
            resource: "range_delete_keys",
            ..
        })
    ));
    assert!(db.get(b"b")?.is_some());
    assert!(db.get(b"c")?.is_some());
    assert_eq!(
        db.delete_range(b"b".to_vec()..b"d".to_vec(), 2, WriteOptions::sync())?,
        2
    );
    assert!(db.get(b"b")?.is_none());
    assert!(db.get(b"c")?.is_none());
    assert!(db.get(b"d")?.is_some());
    assert!(
        db.get_with_options(b"b", ReadOptions::from_snapshot(&snap))?
            .is_some()
    );
    drop(snap);
    db.close()?;
    drop(db);
    let db = Database::open(&root, Options::default())?;
    assert!(db.get(b"b")?.is_none());
    assert!(db.get(b"c")?.is_none());
    assert!(db.get(b"a")?.is_some());
    assert!(db.get(b"d")?.is_some());
    db.close()?;
    drop(db);
    fs::remove_dir_all(&root).map_err(|error| Error::io("test_cleanup", Some(root), error))?;
    Ok(())
}

#[test]
fn catalog_maintenance_has_bounded_preflight_and_reports_each_family() -> Result<()> {
    let root = test_directory()?;
    let families = ColumnFamilies::open(&root, Options::default())?;
    let id = families.create("other")?;
    families.put(id, b"a", b"value", WriteOptions::sync())?;
    families
        .default_database()
        .put(b"default", b"value", WriteOptions::sync())?;
    assert!(matches!(
        families.maintain_all(FamilyMaintenance::Flush, 1),
        Err(Error::ResourceLimit { .. })
    ));
    for action in [
        FamilyMaintenance::Flush,
        FamilyMaintenance::CheckpointManifest,
        FamilyMaintenance::Compact,
    ] {
        let reports = families.maintain_all(action, 2)?;
        assert_eq!(reports.len(), 2);
        for report in reports {
            assert!(report.result.is_ok(), "{:?}", report.result);
        }
    }
    families.close()?;
    drop(families);
    let families = ColumnFamilies::open(&root, Options::default())?;
    assert_eq!(families.get(id, b"a")?, Some(b"value".to_vec()));
    families.close()?;
    drop(families);
    fs::remove_dir_all(&root).map_err(|error| Error::io("test_cleanup", Some(root), error))?;
    Ok(())
}

#[test]
fn corrupt_checkpoint_source_never_publishes_destination() -> Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let root = test_directory()?;
    let source = root.join("source");
    let destination = root.join("copy");
    let db = Database::open(&source, Options::default())?;
    db.put(b"key", b"value", WriteOptions::sync())?;
    db.flush()?;
    let inventory = db.file_inventory()?;
    let name = inventory
        .live_sst
        .first()
        .ok_or_else(|| Error::invalid_argument("test", "no SST"))?;
    db.close()?;
    drop(db);
    let path = source.join(name);
    let io_error = |error| Error::io("mutate_test_sst", Some(path.clone()), error);
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(io_error)?;
    let mut first = [0];
    file.read_exact(&mut first).map_err(io_error)?;
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    file.write_all(&[first[0] ^ 0x80]).map_err(io_error)?;
    file.sync_all().map_err(io_error)?;
    drop(file);
    assert!(
        create_physical_checkpoint(
            &source,
            &destination,
            Options::default(),
            CheckpointLimits::default()
        )
        .is_err()
    );
    assert!(!destination.exists());
    assert_eq!(
        fs::read_dir(&root)
            .map_err(|error| Error::io("test_list", Some(root.clone()), error))?
            .count(),
        1
    );
    fs::remove_dir_all(&root).map_err(|error| Error::io("test_cleanup", Some(root), error))?;
    Ok(())
}
