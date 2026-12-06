use super::*;
use crate::fault::{Action, Faults, Op};
use std::io::Write;
use std::process::Command;

struct Directory(PathBuf);
impl Directory {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("forgedb-fault-{}", DatabaseId::random()));
        std::fs::create_dir(&path)
            .map_err(|source| Error::io("fault_test_directory", Some(path.clone()), source))?;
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
        l0_compaction_trigger: 32,
        l0_slowdown_trigger: 32,
        l0_stop_trigger: 64,
        ..Options::default()
    }
}
fn open(path: &Path, faults: Arc<Faults>) -> Result<StreamingDatabase> {
    Ok(StreamingDatabase::from_test_inner(
        StorageEngine::open_with_filesystem(path, options(), ManagedFs(None, Some(faults)))?,
    ))
}

fn batch() -> Result<WriteBatch> {
    let mut batch = WriteBatch::new();
    batch.put(b"atomic-a", b"one")?;
    batch.put(b"atomic-b", b"two")?;
    Ok(batch)
}

#[test]
fn interrupted_write_is_retried_and_partial_enospc_is_not_visible() -> Result<()> {
    let dir = Directory::new()?;
    let faults = Arc::new(Faults::default());
    let db = open(&dir.0, Arc::clone(&faults))?;
    faults.arm(Op::Write, "WAL-", 0, Action::Fail(ErrorKind::Interrupted));
    db.put(b"confirmed", b"yes", WriteOptions::sync())?;
    faults.arm(
        Op::Write,
        "WAL-",
        0,
        Action::PartialThenFail(9, ErrorKind::StorageFull),
    );
    assert!(matches!(
        db.write(batch()?, WriteOptions::sync()),
        Err(Error::Io { .. })
    ));
    assert_eq!(db.get(b"atomic-a")?, None);
    assert_eq!(db.get(b"atomic-b")?, None);
    assert!(matches!(
        db.put(b"after", b"no", WriteOptions::sync()),
        Err(Error::BackgroundFailure { .. })
    ));
    drop(db);
    let diag = crate::RecoveryPlan::inspect_diagnostics(&dir.0)?;
    assert!(diag.wals[0].truncated_tail);
    let db = open(&dir.0, Arc::clone(&faults))?;
    assert_eq!(db.get(b"confirmed")?, Some(b"yes".to_vec()));
    assert_eq!(db.get(b"atomic-a")?, None);
    assert_eq!(db.get(b"atomic-b")?, None);
    db.put(b"after", b"ok", WriteOptions::sync())?;
    db.close()
}

#[test]
fn wal_sync_failure_never_partially_publishes_batch() -> Result<()> {
    let dir = Directory::new()?;
    let faults = Arc::new(Faults::default());
    let db = open(&dir.0, Arc::clone(&faults))?;
    db.put(b"confirmed", b"yes", WriteOptions::sync())?;
    faults.arm(Op::Sync, "WAL-", 0, Action::Fail(ErrorKind::Other));
    assert!(matches!(
        db.write(batch()?, WriteOptions::sync()),
        Err(Error::Io { .. })
    ));
    assert_eq!(db.get(b"atomic-a")?, None);
    assert_eq!(db.get(b"atomic-b")?, None);
    drop(db);
    let db = open(&dir.0, faults)?;
    assert_eq!(db.get(b"confirmed")?, Some(b"yes".to_vec()));
    // Failed sync is an indeterminate durability result. Native replay may
    // contain the entire checksummed frame or neither record, never half.
    assert_eq!(
        db.get(b"atomic-a")?.is_some(),
        db.get(b"atomic-b")?.is_some()
    );
    db.close()
}

#[test]
fn bootstrap_partial_identity_and_wal_headers_are_never_published() -> Result<()> {
    for prefix in ["IDENTITY-", "WAL-"] {
        let dir = Directory::new()?;
        let faults = Arc::new(Faults::default());
        faults.arm(
            Op::Write,
            prefix,
            0,
            Action::PartialThenFail(3, ErrorKind::StorageFull),
        );
        assert!(matches!(
            open(&dir.0, Arc::clone(&faults)),
            Err(Error::Io { .. })
        ));
        assert!(!dir.0.join("CURRENT").exists());
        if prefix == "IDENTITY-" {
            assert!(!dir.0.join("IDENTITY").exists());
        } else {
            assert!(!dir.0.join("WAL-000001.log").exists());
        }
        let db = open(&dir.0, faults)?;
        db.put(b"retry", b"worked", WriteOptions::sync())?;
        db.close()?;
    }
    Ok(())
}

#[test]
fn failed_sst_rename_preserves_both_wal_generations() -> Result<()> {
    let dir = Directory::new()?;
    let faults = Arc::new(Faults::default());
    let db = open(&dir.0, Arc::clone(&faults))?;
    db.put(b"previous", b"durable", WriteOptions::sync())?;
    faults.arm(
        Op::Rename,
        "SST-",
        0,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    assert!(db.flush().is_err());
    db.put(b"current", b"durable", WriteOptions::sync())?;
    drop(db);
    let diag = crate::RecoveryPlan::inspect_diagnostics(&dir.0)?;
    assert_eq!(diag.wals.len(), 2);
    let db = open(&dir.0, faults)?;
    assert_eq!(db.get(b"previous")?, Some(b"durable".to_vec()));
    assert_eq!(db.get(b"current")?, Some(b"durable".to_vec()));
    db.flush()?;
    db.flush()?;
    db.close()
}

#[test]
fn checkpoint_sync_failure_stops_writer_and_recovery_still_works() -> Result<()> {
    let dir = Directory::new()?;
    let faults = Arc::new(Faults::default());
    let db = open(&dir.0, Arc::clone(&faults))?;
    db.put(b"confirmed", b"yes", WriteOptions::sync())?;
    // Failure after reservation but before snapshot publication.
    faults.arm(Op::Sync, "MANIFEST-", 1, Action::Fail(ErrorKind::Other));
    assert!(db.checkpoint_manifest().is_err());
    assert!(matches!(
        db.put(b"lost", b"no", WriteOptions::sync()),
        Err(Error::BackgroundFailure { .. })
    ));
    drop(db);
    let db = open(&dir.0, faults)?;
    assert_eq!(db.get(b"confirmed")?, Some(b"yes".to_vec()));
    assert_eq!(db.get(b"lost")?, None);
    db.checkpoint_manifest()?;
    db.close()
}

#[test]
fn gc_unlink_failure_keeps_provenance_until_restart() -> Result<()> {
    let dir = Directory::new()?;
    let faults = Arc::new(Faults::default());
    let db = open(&dir.0, Arc::clone(&faults))?;
    db.put(b"key", b"old", WriteOptions::sync())?;
    db.flush()?;
    db.put(b"key", b"new", WriteOptions::sync())?;
    db.flush()?;
    faults.arm(
        Op::Remove,
        "SST-",
        0,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    db.compact_range(None, None)?;
    assert!(!db.gc_plan()?.eligible.is_empty());
    db.close()?;
    drop(db);
    let db = open(&dir.0, faults)?;
    let plan = db.gc_plan()?;
    assert!(!plan.eligible.is_empty());
    let report = db.cleanup_obsolete_sstables()?;
    assert_eq!(report.removed, plan.eligible);
    assert_eq!(db.get(b"key")?, Some(b"new".to_vec()));
    db.close()
}

#[test]
fn loss_model_discards_unsynced_suffix_only() -> Result<()> {
    let dir = Directory::new()?;
    let faults = Arc::new(Faults::default());
    let db = open(&dir.0, faults)?;
    db.put(b"confirmed", b"yes", WriteOptions::sync())?;
    let wal = dir.0.join("WAL-000001.log");
    let durable_len = std::fs::metadata(&wal)
        .map_err(|source| Error::io("test_stat", Some(wal.clone()), source))?
        .len();
    db.write(batch()?, WriteOptions::no_sync())?;
    drop(db);
    // Deterministic model: the storage device retains only the last
    // confirmed prefix, plus several bytes of the next frame.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&wal)
        .and_then(|file| file.set_len(durable_len + 7))
        .map_err(|source| Error::io("modeled_power_cut", Some(wal), source))?;
    let db = StorageEngine::open(&dir.0, options())?;
    assert_eq!(db.get(b"confirmed")?, Some(b"yes".to_vec()));
    assert_eq!(db.get(b"atomic-a")?, None);
    assert_eq!(db.get(b"atomic-b")?, None);
    db.close()
}

#[test]
fn abrupt_exit_at_storage_boundaries() -> Result<()> {
    const STAGE: &str = "FORGEDB_FAULT_TEST_STAGE";
    const PATH: &str = "FORGEDB_FAULT_TEST_PATH";
    if let Ok(stage) = std::env::var(STAGE) {
        let directory = PathBuf::from(
            std::env::var_os(PATH)
                .ok_or_else(|| Error::invalid_argument(PATH, "test path missing"))?,
        );
        let faults = Arc::new(Faults::default());
        let db = open(&directory, Arc::clone(&faults))?;
        match stage.as_str() {
            "wal-sync" => {
                faults.arm(Op::Sync, "WAL-", 0, Action::ExitAfter);
                db.write(batch()?, WriteOptions::sync())?;
            }
            "rotation" => {
                faults.arm(Op::Sync, "MANIFEST-", 0, Action::ExitAfter);
                db.flush()?;
            }
            "sst-rename" => {
                faults.arm(Op::Rename, "SST-", 0, Action::ExitAfter);
                db.flush()?;
            }
            "flush-install" => {
                faults.arm(Op::Sync, "MANIFEST-", 1, Action::ExitAfter);
                db.flush()?;
            }
            "checkpoint-current" => {
                faults.arm(Op::Rename, "CURRENT", 0, Action::ExitAfter);
                db.checkpoint_manifest()?;
            }
            "journal-intent" => {
                faults.arm(Op::Rename, ".forgedb-retired", 0, Action::ExitAfter);
                db.compact_range(None, None)?;
            }
            "compaction-install" => {
                faults.arm(Op::Sync, "MANIFEST-", 1, Action::ExitAfter);
                db.compact_range(None, None)?;
            }
            _ => return Err(Error::invalid_argument(STAGE, stage)),
        }
        return Err(Error::corruption(
            "fault test",
            "configured boundary was not reached",
        ));
    }

    for stage in [
        "wal-sync",
        "rotation",
        "sst-rename",
        "flush-install",
        "checkpoint-current",
        "journal-intent",
        "compaction-install",
    ] {
        let dir = Directory::new()?;
        let db = StreamingDatabase::open(&dir.0, options())?;
        db.put(b"confirmed", b"yes", WriteOptions::sync())?;
        if stage.starts_with("journal") || stage.starts_with("compaction") {
            db.flush()?;
            db.put(b"other", b"value", WriteOptions::sync())?;
            db.flush()?;
        }
        db.close()?;
        drop(db);
        let executable =
            std::env::current_exe().map_err(|source| Error::io("fault_test_exe", None, source))?;
        let status = Command::new(executable)
            .arg("--exact")
            .arg("database::fault_tests::abrupt_exit_at_storage_boundaries")
            .env(STAGE, stage)
            .env(PATH, &dir.0)
            .status()
            .map_err(|source| Error::io("fault_test_child", None, source))?;
        assert_eq!(status.code(), Some(91), "stage {stage}");
        let db = StreamingDatabase::open(&dir.0, options())?;
        assert_eq!(
            db.get(b"confirmed")?,
            Some(b"yes".to_vec()),
            "stage {stage}"
        );
        if stage == "wal-sync" {
            assert_eq!(db.get(b"atomic-a")?, Some(b"one".to_vec()));
            assert_eq!(db.get(b"atomic-b")?, Some(b"two".to_vec()));
        }
        if stage == "journal-intent" {
            assert!(!db.gc_plan()?.still_live.is_empty());
            assert!(db.gc_plan()?.eligible.is_empty());
        }
        if stage == "compaction-install" {
            assert!(!db.gc_plan()?.eligible.is_empty());
            assert!(!db.cleanup_obsolete_sstables()?.removed.is_empty());
        }
        db.verify(VerifyOptions::deep())?;
        db.flush()?;
        db.close()?;
    }
    Ok(())
}

#[test]
fn failed_tail_truncate_keeps_original_bytes_and_can_retry() -> Result<()> {
    let dir = Directory::new()?;
    let db = StreamingDatabase::open(&dir.0, options())?;
    db.put(b"safe", b"yes", WriteOptions::sync())?;
    db.close()?;
    let wal = dir.0.join("WAL-000001.log");
    std::fs::OpenOptions::new()
        .append(true)
        .open(&wal)
        .and_then(|mut file| file.write_all(b"partial"))
        .map_err(|source| Error::io("test_append_tail", Some(wal.clone()), source))?;
    let before =
        std::fs::read(&wal).map_err(|source| Error::io("test_read", Some(wal.clone()), source))?;
    let faults = Arc::new(Faults::default());
    faults.arm(Op::Truncate, "WAL-", 0, Action::Fail(ErrorKind::Other));
    assert!(open(&dir.0, Arc::clone(&faults)).is_err());
    assert_eq!(
        std::fs::read(&wal).map_err(|source| Error::io("test_read", Some(wal), source))?,
        before
    );
    let db = open(&dir.0, faults)?;
    assert_eq!(db.get(b"safe")?, Some(b"yes".to_vec()));
    db.close()
}

#[test]
fn directory_sync_failure_after_unlink_retains_journal_until_retry() -> Result<()> {
    let dir = Directory::new()?;
    let faults = Arc::new(Faults::default());
    let db = open(&dir.0, Arc::clone(&faults))?;
    db.put(b"key", b"old", WriteOptions::sync())?;
    db.flush()?;
    db.put(b"key", b"new", WriteOptions::sync())?;
    db.flush()?;
    faults.arm(
        Op::Remove,
        "SST-",
        0,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    db.compact_range(None, None)?;
    let candidates = db.gc_plan()?.eligible;
    assert!(!candidates.is_empty());
    faults.arm(Op::DirectorySync, "", 0, Action::Fail(ErrorKind::Other));
    assert!(db.cleanup_obsolete_sstables().is_err());
    assert_eq!(db.gc_plan()?.absent, candidates);
    db.close()?;
    drop(db);
    let db = open(&dir.0, faults)?;
    assert_eq!(db.gc_plan()?.absent, candidates);
    db.cleanup_obsolete_sstables()?;
    assert!(db.gc_plan()?.absent.is_empty());
    assert_eq!(db.get(b"key")?, Some(b"new".to_vec()));
    db.close()
}

#[test]
fn background_flush_failure_is_reported_and_retry_preserves_previous_wal() -> Result<()> {
    let dir = Directory::new()?;
    let faults = Arc::new(Faults::default());
    let db = StreamingDatabase::with_background(
        StorageEngine::open_with_filesystem(
            &dir.0,
            options(),
            ManagedFs(None, Some(Arc::clone(&faults))),
        )?,
        BackgroundOptions::default(),
    )?;
    db.wait_for_background()?;
    db.put(b"confirmed", b"yes", WriteOptions::sync())?;
    faults.arm(
        Op::Rename,
        "SST-",
        0,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    db.request_background_flush()?;
    assert!(matches!(
        db.wait_for_background(),
        Err(Error::BackgroundFailure { .. })
    ));
    let stats = db.background_stats().unwrap_or_default();
    assert_eq!(stats.failures, 1);
    assert!(stats.last_error.is_some());
    assert_eq!(db.get(b"confirmed")?, Some(b"yes".to_vec()));
    assert!(matches!(
        db.put(b"refused", b"no", WriteOptions::sync()),
        Err(Error::BackgroundFailure { .. })
    ));
    db.retry_background()?;
    db.wait_for_background()?;
    assert!(
        db.background_stats()
            .unwrap_or_default()
            .last_error
            .is_none()
    );
    db.put(b"after", b"yes", WriteOptions::sync())?;
    db.close()?;
    drop(db);
    let db = StreamingDatabase::open(&dir.0, options())?;
    assert_eq!(db.get(b"confirmed")?, Some(b"yes".to_vec()));
    assert_eq!(db.get(b"refused")?, None);
    assert_eq!(db.get(b"after")?, Some(b"yes".to_vec()));
    db.close()
}

#[test]
fn background_fatal_manifest_sync_cannot_be_cleared_by_retry() -> Result<()> {
    let dir = Directory::new()?;
    let faults = Arc::new(Faults::default());
    let db = StreamingDatabase::with_background(
        StorageEngine::open_with_filesystem(
            &dir.0,
            options(),
            ManagedFs(None, Some(Arc::clone(&faults))),
        )?,
        BackgroundOptions::default(),
    )?;
    db.wait_for_background()?;
    db.put(b"confirmed", b"yes", WriteOptions::sync())?;
    faults.arm(Op::Sync, "MANIFEST-", 0, Action::Fail(ErrorKind::Other));
    db.request_background_flush()?;
    assert!(matches!(
        db.wait_for_background(),
        Err(Error::BackgroundFailure { .. })
    ));
    assert!(matches!(
        db.retry_background(),
        Err(Error::BackgroundFailure { .. })
    ));
    assert_eq!(db.get(b"confirmed")?, Some(b"yes".to_vec()));
    db.close()?;
    drop(db);
    let db = StreamingDatabase::open(&dir.0, options())?;
    assert_eq!(db.get(b"confirmed")?, Some(b"yes".to_vec()));
    db.close()
}

#[test]
fn background_cancellation_after_output_and_retirement_intent_preserves_live_inputs() -> Result<()>
{
    let dir = Directory::new()?;
    let opts = Options {
        l0_compaction_trigger: 3,
        ..options()
    };
    let db =
        StreamingDatabase::open_background(&dir.0, opts.clone(), BackgroundOptions::default())?;
    db.wait_for_background()?;
    for revision in 0..2_u8 {
        db.put(b"key", vec![revision; 256], WriteOptions::sync())?;
        db.request_background_flush()?;
        db.wait_for_background()?;
    }
    let owner = db
        .background
        .as_ref()
        .ok_or_else(|| Error::invalid_argument("background", "worker missing"))?;
    owner.control.test_pause_before_install();
    db.put(b"key", vec![2; 256], WriteOptions::sync())?;
    db.request_background_flush()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !owner.control.test_install_reached() {
        assert!(
            std::time::Instant::now() < deadline,
            "compaction did not reach installation hook"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let before = db.file_inventory()?;
    assert_eq!(before.live_sst.len(), 3);
    assert!(!before.orphan_sst.is_empty());
    db.put(b"foreground", b"yes", WriteOptions::sync())?;
    db.cancel_background()?;
    let after = db.file_inventory()?;
    assert_eq!(after.live_sst, before.live_sst);
    assert_eq!(after.orphan_sst, before.orphan_sst);
    let plan = db.gc_plan()?;
    assert_eq!(plan.still_live.len(), 3);
    assert!(plan.eligible.is_empty());
    assert_eq!(db.get(b"key")?, Some(vec![2; 256]));
    assert_eq!(db.get(b"foreground")?, Some(b"yes".to_vec()));
    db.close()?;
    drop(db);
    let reopened = StreamingDatabase::open_background(&dir.0, opts, BackgroundOptions::default())?;
    reopened.wait_for_background()?;
    assert_eq!(reopened.get(b"key")?, Some(vec![2; 256]));
    assert_eq!(reopened.get(b"foreground")?, Some(b"yes".to_vec()));
    assert!(
        reopened
            .file_inventory()?
            .orphan_sst
            .iter()
            .any(|name| before.orphan_sst.contains(name))
    );
    reopened.verify(VerifyOptions::deep())?;
    reopened.close()
}

#[test]
fn background_worker_abrupt_process_exit_at_durable_boundaries() -> Result<()> {
    const STAGE: &str = "FORGEDB_BG_FAULT_STAGE";
    const PATH: &str = "FORGEDB_BG_FAULT_PATH";
    let opts = Options {
        l0_compaction_trigger: 3,
        ..options()
    };
    if let Ok(stage) = std::env::var(STAGE) {
        let path = PathBuf::from(
            std::env::var_os(PATH)
                .ok_or_else(|| Error::invalid_argument(PATH, "test path missing"))?,
        );
        let faults = Arc::new(Faults::default());
        let inner = StorageEngine::open_with_filesystem(
            &path,
            opts,
            ManagedFs(None, Some(Arc::clone(&faults))),
        )?;
        match stage.as_str() {
            "rotation" => faults.arm(Op::Sync, "MANIFEST-", 0, Action::ExitAfter),
            "output" => faults.arm(Op::Rename, "SST-", 0, Action::ExitAfter),
            "install" => faults.arm(Op::Sync, "MANIFEST-", 1, Action::ExitAfter),
            _ => return Err(Error::invalid_argument(STAGE, stage)),
        }
        let db = StreamingDatabase::with_background(inner, BackgroundOptions::default())?;
        if stage == "rotation" {
            db.request_background_flush()?;
        }
        db.wait_for_background()?;
        return Err(Error::corruption(
            "background fault test",
            "worker did not reach fault boundary",
        ));
    }
    for stage in ["rotation", "output", "install"] {
        let directory = Directory::new()?;
        let db = StreamingDatabase::open(&directory.0, options())?;
        db.put(b"confirmed", b"yes", WriteOptions::sync())?;
        if stage != "rotation" {
            db.flush()?;
            for version in 1..3_u8 {
                db.put(b"confirmed", vec![version], WriteOptions::sync())?;
                db.flush()?;
            }
        }
        db.close()?;
        drop(db);
        let executable =
            std::env::current_exe().map_err(|e| Error::io("background_test_exe", None, e))?;
        let status = Command::new(executable)
            .arg("--exact")
            .arg("database::fault_tests::background_worker_abrupt_process_exit_at_durable_boundaries")
            .env(STAGE, stage).env(PATH, &directory.0).status()
            .map_err(|e| Error::io("background_test_child", None, e))?;
        assert_eq!(status.code(), Some(91), "stage {stage}");
        let db = StreamingDatabase::open(&directory.0, opts.clone())?;
        assert_eq!(
            db.get(b"confirmed")?,
            Some(if stage == "rotation" {
                b"yes".to_vec()
            } else {
                vec![2]
            })
        );
        if stage == "output" {
            assert_eq!(db.file_inventory()?.live_sst.len(), 3);
            assert!(!db.file_inventory()?.orphan_sst.is_empty());
        }
        if stage == "install" {
            assert!(!db.gc_plan()?.eligible.is_empty());
        }
        db.verify(VerifyOptions::deep())?;
        db.flush()?;
        db.close()?;
    }
    Ok(())
}

#[test]
fn failed_supersession_journal_leaves_both_inputs_live() -> Result<()> {
    let dir = Directory::new()?;
    let faults = Arc::new(Faults::default());
    let opts = Options {
        target_sst_size: 4096,
        max_compaction_bytes: 4096,
        l0_compaction_trigger: 2,
        l0_slowdown_trigger: 2,
        l0_stop_trigger: 2,
        ..Options::default()
    };
    let engine = StorageEngine::open_with_filesystem(
        &dir.0,
        opts.clone(),
        ManagedFs(None, Some(Arc::clone(&faults))),
    )?;
    engine.put(b"same", vec![1; 3000], WriteOptions::sync())?;
    engine.flush()?;
    engine.put(b"same", vec![2; 3000], WriteOptions::sync())?;
    engine.flush()?;
    assert!(engine.compact_once_controlled(None, None, false, None)?);
    let live_before = engine.verify(VerifyOptions::deep())?.live_sstables;
    assert_eq!(live_before, 2);
    faults.arm(
        Op::Rename,
        ".forgedb-retired",
        0,
        Action::Fail(ErrorKind::Other),
    );
    assert!(
        engine
            .compact_once_controlled(None, None, true, None)
            .is_err()
    );
    assert_eq!(
        engine.verify(VerifyOptions::deep())?.live_sstables,
        live_before
    );
    assert_eq!(engine.get(b"same")?, Some(vec![2; 3000]));
    engine.close()?;
    drop(engine);
    let engine = StorageEngine::open_with_filesystem(&dir.0, opts, ManagedFs(None, Some(faults)))?;
    assert_eq!(engine.get(b"same")?, Some(vec![2; 3000]));
    assert!(engine.compact_once_controlled(None, None, true, None)?);
    assert_eq!(engine.verify(VerifyOptions::deep())?.live_sstables, 1);
    Ok(())
}
