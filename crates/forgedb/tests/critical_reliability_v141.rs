//! Регрессии аудита сохранности данных v1.4.1.
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use forgedb::{
    ColumnFamilies, Database, DatabaseId, Error, Options, ReadOptions, ResourceGovernor,
    ResourceLimits, Result, WriteOptions,
};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("forgedb-v141-{}", DatabaseId::random()));
        fs::create_dir(&path)
            .map_err(|source| Error::io("create_test_directory", Some(path.clone()), source))?;
        Ok(Self(path))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn empty_snapshot_preserves_later_snapshot_through_compaction() -> Result<()> {
    let dir = Directory::new()?;
    let db = Database::open(&dir.0, Options::default())?;
    let empty = db.snapshot()?;
    db.put(b"key", b"old", WriteOptions::sync())?;
    let old = db.snapshot()?;
    db.flush()?;
    db.put(b"key", b"new", WriteOptions::sync())?;
    db.flush()?;
    db.compact_range(None, None)?;
    assert_eq!(
        db.get_with_options(b"key", ReadOptions::from_snapshot(&empty))?,
        None
    );
    assert_eq!(
        db.get_with_options(b"key", ReadOptions::from_snapshot(&old))?,
        Some(b"old".to_vec())
    );
    assert_eq!(
        db.scan(.., ReadOptions::from_snapshot(&old))?
            .collect::<Result<Vec<_>>>()?,
        vec![(b"key".to_vec(), b"old".to_vec())]
    );
    assert_eq!(db.get(b"key")?, Some(b"new".to_vec()));
    drop(empty);
    drop(old);
    db.close()
}

#[test]
fn transaction_at_sequence_zero_detects_put_delete_after_compaction() -> Result<()> {
    let dir = Directory::new()?;
    let db = Database::open(&dir.0, Options::default())?;
    let mut tx = db.begin_transaction()?;
    db.put(b"key", b"new", WriteOptions::sync())?;
    db.delete(b"key", WriteOptions::sync())?;
    db.compact_range(None, None)?;
    tx.put(b"key", b"stale")?;
    assert!(matches!(
        tx.commit(WriteOptions::sync()),
        Err(Error::Conflict { .. })
    ));
    assert_eq!(db.get(b"key")?, None);
    db.close()
}

#[test]
fn relative_path_is_stable_across_working_directory_change() -> Result<()> {
    const CHILD: &str = "FORGEDB_TEST_CWD_V141";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let db = Database::open("data", Options::default())?;
        assert!(db.path().is_absolute());
        db.put(b"key", b"durable", WriteOptions::sync())?;
        std::env::set_current_dir(root.join("other"))
            .map_err(|source| Error::io("test_change_cwd", None, source))?;
        db.flush()?;
        db.close()?;
        let reopened = Database::open(root.join("origin/data"), Options::default())?;
        assert_eq!(reopened.get(b"key")?, Some(b"durable".to_vec()));
        reopened.close()?;
        assert_eq!(
            fs::read_dir(root.join("other/data"))
                .map_err(|s| Error::io("test_read_dir", None, s))?
                .count(),
            0
        );
        return Ok(());
    }
    let dir = Directory::new()?;
    fs::create_dir_all(dir.0.join("origin")).map_err(|s| Error::io("test_create_dir", None, s))?;
    fs::create_dir_all(dir.0.join("other/data"))
        .map_err(|s| Error::io("test_create_dir", None, s))?;
    // Изменяем CWD только в отдельном процессе, не в тестовом runner.
    let output =
        Command::new(std::env::current_exe().map_err(|s| Error::io("test_current_exe", None, s))?)
            .args([
                "--exact",
                "relative_path_is_stable_across_working_directory_change",
                "--nocapture",
            ])
            .env(CHILD, &dir.0)
            .current_dir(dir.0.join("origin"))
            .output()
            .map_err(|s| Error::io("test_subprocess", None, s))?;
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn independently_closed_default_keeps_catalog_lock_until_group_close() -> Result<()> {
    for shared in [false, true] {
        let dir = Directory::new()?;
        let families = if shared {
            ColumnFamilies::open_with_resources(
                &dir.0,
                Options::default(),
                std::sync::Arc::new(ResourceGovernor::new(ResourceLimits::default())?),
            )?
        } else {
            ColumnFamilies::open(&dir.0, Options::default())?
        };
        let id = families.create("users")?;
        families.put(id, b"key", b"value", WriteOptions::sync())?;
        families.default_database().close()?;
        assert!(matches!(
            ColumnFamilies::open(&dir.0, Options::default()),
            Err(Error::Busy { .. })
        ));
        assert!(matches!(families.create("stale"), Err(Error::Closed)));
        assert!(matches!(families.list(), Err(Error::Closed)));
        assert!(matches!(families.get(id, b"key"), Err(Error::Closed)));
        families.close()?;
        let fresh = ColumnFamilies::open(&dir.0, Options::default())?;
        assert_eq!(fresh.get(id, b"key")?, Some(b"value".to_vec()));
        assert_eq!(fresh.list()?.len(), 2);
        fresh.close()?;
    }
    Ok(())
}

#[test]
fn missing_registry_is_corruption_and_orphan_is_preserved() -> Result<()> {
    let dir = Directory::new()?;
    let families = ColumnFamilies::open(&dir.0, Options::default())?;
    let id = families.create("users")?;
    families.put(id, b"key", b"confirmed", WriteOptions::sync())?;
    families.close()?;
    drop(families);
    let registry = dir.0.join(".forgedb-column-families/REGISTRY");
    let bytes = fs::read(&registry).map_err(|s| Error::io("test_read_registry", None, s))?;
    fs::remove_file(&registry).map_err(|s| Error::io("test_remove_registry", None, s))?;
    for read_only in [false, true] {
        assert!(matches!(
            ColumnFamilies::open(
                &dir.0,
                Options {
                    read_only,
                    ..Options::default()
                }
            ),
            Err(Error::Corruption { .. })
        ));
        assert!(!registry.exists());
        assert!(
            dir.0
                .join(".forgedb-column-families/CF-0000000001")
                .is_dir()
        );
    }
    fs::write(&registry, bytes).map_err(|s| Error::io("test_restore_registry", None, s))?;
    let fresh = ColumnFamilies::open(&dir.0, Options::default())?;
    assert_eq!(fresh.get(id, b"key")?, Some(b"confirmed".to_vec()));
    fresh.close()
}

#[test]
fn doctor_verification_does_not_accumulate_unopened_child_handles() -> Result<()> {
    let dir = Directory::new()?;
    let families = ColumnFamilies::open(&dir.0, Options::default())?;
    for index in 0..12 {
        families.create(&format!("family-{index}"))?;
    }
    families.close()?;
    drop(families);
    let governor = std::sync::Arc::new(ResourceGovernor::new(ResourceLimits {
        file_descriptors: 8,
        cached_sst_handles: 1,
        reserved_descriptors: 1,
        ..ResourceLimits::default()
    })?);
    let families = ColumnFamilies::open_with_resources(
        &dir.0,
        Options {
            read_only: true,
            ..Options::default()
        },
        std::sync::Arc::clone(&governor),
    )?;
    let initial = governor.stats()?.noncached_descriptors.used;
    for info in families.list()? {
        families.verify(info.id, forgedb::VerifyOptions::deep())?;
        assert_eq!(governor.stats()?.noncached_descriptors.used, initial);
    }
    families.close()
}

#[test]
fn intact_registry_allows_preserving_unregistered_orphan_after_reopen() -> Result<()> {
    let dir = Directory::new()?;
    let families = ColumnFamilies::open(&dir.0, Options::default())?;
    families.create("first")?;
    families.close()?;
    drop(families);
    let orphan = dir.0.join(".forgedb-column-families/CF-0000000002");
    fs::create_dir(&orphan).map_err(|s| Error::io("test_create_orphan", None, s))?;
    let fresh = ColumnFamilies::open(&dir.0, Options::default())?;
    assert_eq!(fresh.create("second")?.get(), 3);
    assert!(orphan.is_dir());
    fresh.close()
}
