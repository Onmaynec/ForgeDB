use super::*;
use crate::fault::{Action, Faults, Op};
use crate::{Database, DatabaseId, WriteOptions};
use std::io::ErrorKind;
use std::sync::Arc;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

struct TestDir(PathBuf);
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn setup() -> std::result::Result<TestDir, Box<dyn std::error::Error>> {
    let root = TestDir(std::env::temp_dir().join(format!("forgedb-incr-{}", DatabaseId::random())));
    let source = root.0.join("source");
    {
        let database = Database::open(&source, Options::default())?;
        database.put(b"sst", b"value", WriteOptions::sync())?;
        database.flush()?;
        database.close()?;
    }
    create_incremental_backup(
        &source,
        root.0.join("repo"),
        1,
        Options::default(),
        CheckpointLimits::default(),
    )?;
    let database = Database::open(&source, Options::default())?;
    database.put(b"wal", b"value2", WriteOptions::sync())?;
    database.close()?;
    Ok(root)
}

fn append(io: &ManagedFs, root: &Path) -> Result<IncrementalBackupReport> {
    create(
        io,
        &root.join("source"),
        &root.join("repo"),
        2,
        Options::default(),
        CheckpointLimits::default(),
    )
}

fn recover(io: &ManagedFs, root: &Path) -> Result<IncrementalBackupReport> {
    restore(
        io,
        &root.join("repo"),
        2,
        &root.join("target"),
        Options::default(),
        CheckpointLimits::default(),
    )
}

#[test]
fn generation_and_restore_failures_leave_old_generation_intact() -> TestResult {
    let root = setup()?;
    let repo = root.0.join("repo");
    let faults = Arc::new(Faults::default());
    let io = ManagedFs(None, Some(faults.clone()));
    let old = verify_incremental_backup(&repo, 1, CheckpointLimits::default())?;
    for (op, name, action) in [
        (
            Op::Write,
            "0000000000-WAL",
            Action::PartialThenFail(3, ErrorKind::StorageFull),
        ),
        (
            Op::Sync,
            "0000000000-IDENTITY",
            Action::Fail(ErrorKind::Other),
        ),
        (
            Op::Write,
            "INDEX",
            Action::PartialThenFail(5, ErrorKind::StorageFull),
        ),
        (Op::Sync, "INDEX", Action::Fail(ErrorKind::Other)),
        (Op::Rename, "GEN-000002", Action::Fail(ErrorKind::Other)),
        (Op::DirectorySync, "repo", Action::Fail(ErrorKind::Other)),
    ] {
        faults.arm(op, name, 0, action);
        assert!(append(&io, &root.0).is_err());
        assert_eq!(fs::read_dir(&repo)?.count(), 1);
        assert_eq!(
            verify_incremental_backup(&repo, 1, CheckpointLimits::default())?,
            old
        );
    }
    faults.arm(Op::DirectorySync, "repo", 1, Action::Fail(ErrorKind::Other));
    assert!(matches!(
        append(&io, &root.0),
        Err(Error::Io {
            operation: "sync_published_archive_parent",
            ..
        })
    ));
    verify_incremental_backup(&repo, 2, CheckpointLimits::default())?;
    for (op, name) in [(Op::Sync, "SST-"), (Op::Rename, "target")] {
        faults.arm(op, name, 0, Action::Fail(ErrorKind::Other));
        assert!(recover(&io, &root.0).is_err());
        assert_eq!(fs::read_dir(&root.0)?.count(), 2);
    }
    recover(&io, &root.0)?;
    Ok(())
}

#[test]
fn deep_reopen_rejects_a_resealed_false_horizon() -> TestResult {
    let root = setup()?;
    let repo = root.0.join("repo");
    let io = ManagedFs::default();
    append(&io, &root.0)?;
    let base = load_chain(&io, &repo, 1, CheckpointLimits::default())?;
    let mut index = load_chain(&io, &repo, 2, CheckpointLimits::default())?;
    index.families[0].sequence = Some(crate::SequenceNumber::new(999)?);
    fs::write(repo.join("GEN-000002/INDEX"), index.encode(Some(&base)))?;
    // Integrity alone is insufficient: compare with real WAL replay before rename.
    verify_incremental_backup(&repo, 2, CheckpointLimits::default())?;
    assert!(matches!(
        recover(&io, &root.0),
        Err(Error::Corruption { .. })
    ));
    assert!(!root.0.join("target").exists());
    Ok(())
}

#[test]
fn process_crash_at_index_and_publication_boundaries() -> TestResult {
    const ROOT: &str = "FORGEDB_TEST_INCREMENTAL_CRASH_ROOT";
    const MODE: &str = "FORGEDB_TEST_INCREMENTAL_CRASH_MODE";
    if let Some(path) = std::env::var_os(ROOT) {
        let mode = std::env::var(MODE)?;
        let faults = Arc::new(Faults::default());
        let io = ManagedFs(None, Some(faults.clone()));
        let (op, prefix) = match mode.as_str() {
            "index" => (Op::Sync, "INDEX"),
            "published" => (Op::Rename, "GEN-000002"),
            "restore" => (Op::Sync, "SST-"),
            "restored" => (Op::Rename, "target"),
            _ => return Err("unknown test mode".into()),
        };
        faults.arm(op, prefix, 0, Action::ExitAfter);
        if mode.starts_with("restore") {
            recover(&io, Path::new(&path))?;
        } else {
            append(&io, Path::new(&path))?;
        }
        return Err("fault not reached".into());
    }
    let root = setup()?;
    let repo = root.0.join("repo");
    for mode in ["index", "published", "restore", "restored"] {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "incremental::tests::process_crash_at_index_and_publication_boundaries",
            ])
            .env(ROOT, &root.0)
            .env(MODE, mode)
            .status()?;
        assert_eq!(status.code(), Some(91));
        verify_incremental_backup(&repo, 1, CheckpointLimits::default())?;
        if mode == "index" {
            assert!(!generation_dir(&repo, 2).exists());
        } else {
            verify_incremental_backup(&repo, 2, CheckpointLimits::default())?;
        }
        assert_eq!(root.0.join("target").exists(), mode == "restored");
    }
    let db = Database::open(root.0.join("target"), readonly(Options::default()))?;
    assert_eq!(db.get(b"sst")?, Some(b"value".to_vec()));
    assert_eq!(db.get(b"wal")?, Some(b"value2".to_vec()));
    db.close()?;
    Ok(())
}
