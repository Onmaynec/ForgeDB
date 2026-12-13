use std::fs;
use std::path::{Path, PathBuf};

use forgedb::{
    CheckpointLimits, ColumnFamilies, ColumnFamilyId, Database, DatabaseId, Error,
    IncrementalBackupReport, Options, TableCompression, WriteOptions, create_incremental_backup,
    restore_incremental_backup, verify_incremental_backup,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const DEFAULT: ColumnFamilyId = ColumnFamilyId::DEFAULT;

struct Temp(PathBuf);
impl Temp {
    fn new() -> TestResult<Self> {
        let dir = std::env::temp_dir().join(format!("forgedb-v180-{}", DatabaseId::random()));
        fs::create_dir(&dir)?;
        Ok(Self(dir))
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn backup(db: &Path, repo: &Path, n: u32) -> forgedb::Result<IncrementalBackupReport> {
    create_incremental_backup(db, repo, n, Options::default(), CheckpointLimits::default())
}

fn restore(repo: &Path, n: u32, db: &Path) -> forgedb::Result<IncrementalBackupReport> {
    restore_incremental_backup(repo, n, db, Options::default(), CheckpointLimits::default())
}

fn verify(repo: &Path, n: u32) -> forgedb::Result<IncrementalBackupReport> {
    verify_incremental_backup(repo, n, CheckpointLimits::default())
}

fn sst(dir: &Path) -> TestResult<PathBuf> {
    fs::read_dir(dir)?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .find(|p| p.extension().is_some_and(|ext| ext == "sst"))
        .ok_or_else(|| "expected SST".into())
}

fn seed(path: &Path) -> TestResult {
    let db = Database::open(path, Options::default())?;
    db.put(b"key", b"base", WriteOptions::sync())?;
    db.flush()?;
    db.close()?;
    Ok(())
}

#[test]
fn three_generations_preserve_views_registry_frontier_and_wal() -> TestResult {
    let root = Temp::new()?;
    let db = root.0.join("db");
    let repo = root.0.join("backup");
    let payload = vec![0xf2; 160_000];
    let (id, old, child_id) = {
        let group = ColumnFamilies::open(&db, Options::default())?;
        let old = group.create("users")?;
        group.put(old, b"user", b"alice", WriteOptions::sync())?;
        group.flush(old)?;
        group.put(DEFAULT, [0, 255], &payload, WriteOptions::sync())?;
        group.flush(DEFAULT)?;
        let ids = (
            group.default_database().identity(),
            old,
            group.snapshot(old)?.database_id(),
        );
        assert!(backup(&db, &repo, 1).is_err());
        assert!(!repo.exists());
        group.close()?;
        ids
    };
    fs::write(db.join("USER-secret"), b"not included")?;
    fs::write(db.join("SST-999999.sst"), b"orphan")?;
    let first = backup(&db, &repo, 1)?;
    assert_eq!((first.families, first.reused_files), (2, 0));
    assert_eq!(first, verify(&repo, 1)?);
    let next = {
        let group = ColumnFamilies::open(&db, Options::default())?;
        group.delete(DEFAULT, [0, 255], WriteOptions::sync())?;
        group.put(old, b"user", b"bob", WriteOptions::sync())?;
        let id = group.create("new")?;
        group.put(id, b"new", b"data", WriteOptions::sync())?;
        group.close()?;
        id
    };
    let second = backup(&db, &repo, 2)?;
    assert_eq!((second.families, second.reused_files), (3, 2));
    assert!(second.reused_bytes >= payload.len() as u64);
    assert!(sst(&repo.join("GEN-000002")).is_err());
    {
        let group = ColumnFamilies::open(&db, Options::default())?;
        group.drop_family(old)?;
        group.drop_family(next)?;
        group.put(DEFAULT, [0, 255], b"third", WriteOptions::sync())?;
        group.close()?;
    }
    let third = backup(&db, &repo, 3)?;
    assert_eq!((third.families, third.reused_files), (1, 1));
    fs::remove_dir_all(&db)?;
    for (i, report) in [first, second, third].into_iter().enumerate() {
        let n = i as u32 + 1;
        let target = root.0.join(format!("restored-{n}"));
        assert_eq!(restore(&repo, n, &target)?, report);
        assert!(!target.join("USER-secret").exists());
        assert!(!target.join("SST-999999.sst").exists());
        let group = ColumnFamilies::open(&target, Options::default())?;
        assert_eq!(group.default_database().identity(), id);
        assert_eq!(group.list()?.len(), report.families);
        assert_eq!(
            group.snapshot(DEFAULT)?.sequence().map(|s| s.get()),
            Some(n.into())
        );
        let expected = [Some(payload.clone()), None, Some(b"third".to_vec())];
        assert_eq!(group.get(DEFAULT, [0, 255])?, expected[i]);
        if n < 3 {
            assert_eq!(group.snapshot(old)?.database_id(), child_id);
            let user = if n == 1 {
                b"alice".as_slice()
            } else {
                b"bob".as_slice()
            };
            assert_eq!(group.get(old, b"user")?, Some(user.to_vec()));
            if n == 2 {
                assert_eq!(group.get(next, b"new")?, Some(b"data".to_vec()));
            }
        } else {
            assert!(group.create("after")? > next);
        }
        group.put(DEFAULT, b"independent", b"ok", WriteOptions::sync())?;
        group.close()?;
        assert_eq!(verify(&repo, n)?, report);
    }
    Ok(())
}

#[test]
fn rle_reuse_and_compaction_do_not_resurrect_obsolete_tables() -> TestResult {
    let root = Temp::new()?;
    let db = root.0.join("db");
    let repo = root.0.join("backup");
    {
        let engine = Database::open(&db, Options::default())?
            .with_table_compression(TableCompression::Rle)?;
        engine.put(b"one", vec![42; 8192], WriteOptions::sync())?;
        engine.flush()?;
        engine.close()?;
    }
    backup(&db, &repo, 1)?;
    assert_eq!(backup(&db, &repo, 2)?.reused_files, 1);
    {
        let engine = Database::open(&db, Options::default())?;
        engine.delete(b"one", WriteOptions::sync())?;
        engine.put(b"two", b"new", WriteOptions::sync())?;
        engine.flush()?;
        engine.compact_range(None, None)?;
        engine.close()?;
    }
    let third = backup(&db, &repo, 3)?;
    assert_eq!(third.reused_files, 0);
    for n in [2, 3] {
        let dest = root.0.join(format!("restore-{n}"));
        restore(&repo, n, &dest)?;
        let engine = Database::open(&dest, Options::default())?;
        assert_eq!(engine.get(b"one")?, (n == 2).then(|| vec![42; 8192]));
        assert_eq!(engine.get(b"two")?, (n == 3).then(|| b"new".to_vec()));
        engine.close()?;
    }
    Ok(())
}

#[test]
fn reject_gaps_existing_paths_foreign_database_and_regressed_sequence() -> TestResult {
    let root = Temp::new()?;
    let db = root.0.join("db");
    let repo = root.0.join("repo");
    let other = root.0.join("other");
    let stale = root.0.join("old");
    seed(&db)?;
    seed(&other)?;
    assert!(backup(&db, &db.join("nested"), 1).is_err());
    assert!(backup(&db, &repo, 0).is_err());
    assert!(backup(&db, &repo, 129).is_err());
    assert!(backup(&db, &repo, 2).is_err());
    let first = backup(&db, &repo, 1)?;
    assert!(backup(&other, &repo, 2).is_err());
    assert!(backup(&db, &repo, 1).is_err());
    assert!(backup(&db, &repo, 3).is_err());
    assert!(restore(&repo, 1, &other).is_err());
    assert!(restore(&repo, 1, &repo.join("nested")).is_err());
    restore(&repo, 1, &stale)?;
    {
        let database = Database::open(&db, Options::default())?;
        database.put(b"key", b"changed", WriteOptions::sync())?;
        database.close()?;
    }
    let second = backup(&db, &repo, 2)?;
    assert!(backup(&db, &repo, 2).is_err());
    assert!(backup(&stale, &repo, 3).is_err());
    assert!(!repo.join("GEN-000003").exists());
    assert_eq!(verify(&repo, 1)?, first);
    assert_eq!(verify(&repo, 2)?, second);
    assert_eq!(fs::read_dir(&repo)?.count(), 2);
    Ok(())
}

#[test]
fn limits_charge_reused_data_before_publication() -> TestResult {
    let root = Temp::new()?;
    let db = root.0.join("db");
    let repo = root.0.join("repo");
    let dest = root.0.join("restore");
    seed(&db)?;
    let base = backup(&db, &repo, 1)?;
    for limits in [
        CheckpointLimits {
            max_bytes: base.bytes - 1,
            ..Default::default()
        },
        CheckpointLimits {
            max_files: base.files as u64 - 1,
            ..Default::default()
        },
        CheckpointLimits {
            max_families: 0,
            ..Default::default()
        },
    ] {
        assert!(matches!(
            create_incremental_backup(&db, &repo, 2, Options::default(), limits),
            Err(Error::ResourceLimit { .. })
        ));
        assert!(matches!(
            restore_incremental_backup(&repo, 1, &dest, Options::default(), limits),
            Err(Error::ResourceLimit { .. })
        ));
        assert!(!dest.exists());
        assert_eq!(fs::read_dir(&repo)?.count(), 1);
    }
    let exact = CheckpointLimits {
        max_bytes: base.bytes,
        max_families: 1,
        max_files: base.files as u64,
    };
    assert_eq!(
        create_incremental_backup(&db, &repo, 2, Options::default(), exact)?.reused_files,
        1
    );
    restore_incremental_backup(&repo, 2, &dest, Options::default(), exact)?;
    Ok(())
}

#[test]
fn reject_missing_index_corrupt_inherited_bytes_and_wrong_parent() -> TestResult {
    let root = Temp::new()?;
    let db = root.0.join("db");
    let repo = root.0.join("repo");
    let dest = root.0.join("restore");
    seed(&db)?;
    backup(&db, &repo, 1)?;
    backup(&db, &repo, 2)?;
    let path = repo.join("GEN-000001/INDEX");
    let index = fs::read(&path)?;
    fs::remove_file(&path)?;
    assert!(verify(&repo, 2).is_err());
    assert!(restore(&repo, 2, &dest).is_err());
    let second = repo.join("GEN-000002/INDEX");
    fs::copy(&second, &path)?;
    assert!(verify(&repo, 2).is_err());
    fs::write(&path, index)?;
    let table = sst(&repo.join("GEN-000001"))?;
    let mut bytes = fs::read(&table)?;
    bytes[0] ^= 1;
    fs::write(&table, bytes)?;
    assert!(matches!(verify(&repo, 2), Err(Error::Corruption { .. })));
    assert!(restore(&repo, 2, &dest).is_err());
    assert!(!dest.exists());
    assert!(backup(&db, &repo, 3).is_err());
    assert_eq!(fs::read_dir(&repo)?.count(), 2);
    fs::remove_file(&table)?;
    assert!(verify(&repo, 2).is_err());
    assert_eq!(fs::read_dir(&root.0)?.count(), 2);
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlinked_blob_or_generation_is_rejected() -> TestResult {
    use std::os::unix::fs::symlink;
    let root = Temp::new()?;
    let db = root.0.join("db");
    let repo = root.0.join("repo");
    seed(&db)?;
    backup(&db, &repo, 1)?;
    let gen_dir = repo.join("GEN-000001");
    let table = sst(&gen_dir)?;
    let saved = root.0.join("saved.sst");
    fs::rename(&table, &saved)?;
    symlink(&saved, &table)?;
    assert!(verify(&repo, 1).is_err());
    fs::remove_file(&table)?;
    fs::rename(&saved, &table)?;
    let saved_dir = root.0.join("saved");
    fs::rename(&gen_dir, &saved_dir)?;
    symlink(&saved_dir, &gen_dir)?;
    assert!(verify(&repo, 1).is_err());
    assert!(backup(&db, &repo, 2).is_err());
    Ok(())
}
