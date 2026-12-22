use super::*;
use crate::fault::{Action, Faults, Op};
use crate::{Database, WriteBatch};
use forgedb_wal::WalCodec;
use std::fs;
use std::io::ErrorKind;
use std::process::Command;
use std::sync::Arc;

type Test<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const ROOT: ColumnFamilyId = ColumnFamilyId::DEFAULT;
const SYNC: WriteOptions = WriteOptions::sync();

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Fixture {
    fn init() -> Test<Self> {
        Self::with_rotation(None)
    }

    fn with_rotation(points: Option<u64>) -> Test<Self> {
        let case = Self(std::env::temp_dir().join(format!("fpt-{}", DatabaseId::random())));
        let source = case.0.join("db");
        {
            let group = ColumnFamilies::open(&source, Options::default())?;
            group.create("docs")?;
            group.close()?;
        }
        init(
            &source,
            &case.0.join("history"),
            Options::default(),
            PitrLimits::default(),
            points,
        )?;
        Ok(case)
    }

    fn info(&self) -> Result<PitrReport> {
        inspect_pitr(
            self.0.join("history"),
            Options::default(),
            PitrLimits::default(),
        )
    }

    fn check(&self, before: u64, after: u64) -> Test {
        assert_eq!(self.info()?.point, before);
        let history = self.0.join("history");
        {
            let group = ColumnFamilies::open_with_pitr(
                self.0.join("db"),
                &history,
                Options::default(),
                PitrLimits::default(),
            )?;
            assert_eq!(group.get(ROOT, b"a")?.is_some(), after == 1);
            assert_eq!(group.get(ROOT, b"b")?.is_some(), after == 1);
            group.close()?;
        }
        let info = self.info()?;
        assert_eq!((info.point, info.unsealed_bytes), (after, 0));
        let copy = self.0.join("copy");
        assert_eq!(
            restore_pitr(
                history,
                &copy,
                PitrTarget::Latest,
                Options::default(),
                PitrLimits::default()
            )?,
            info
        );
        let group = ColumnFamilies::open(copy, Options::default())?;
        for key in [b"a", b"b"] {
            assert_eq!(group.get(ROOT, key)?, (after == 1).then(|| b"ok".to_vec()));
        }
        group.close()?;
        Ok(())
    }
}

fn batch() -> Result<WriteBatch> {
    let mut batch = WriteBatch::new();
    batch.put(b"a", b"ok")?;
    batch.put(b"b", b"ok")?;
    Ok(batch)
}

fn inject(path: &Path, op: Op, name: &str, action: Action) -> Test {
    let faults = Arc::new(Faults::default());
    let io = ManagedFs(None, Some(faults.clone()));
    let group = writer::open(
        io,
        &path.join("db"),
        &path.join("history"),
        Options::default(),
        PitrLimits::default(),
    )?;
    faults.arm(op, name, 0, action);
    assert!(group.write(ROOT, batch()?, SYNC).is_err());
    // An ambiguous outcome must stop the other family too.
    assert!(
        group
            .put(ColumnFamilyId::new(1), b"x", b"lost", SYNC)
            .is_err()
    );
    Ok(())
}

#[test]
fn failed_io_blocks_all_writers_and_reconciles_one_whole_batch() -> Test {
    let partial = Action::PartialThenFail(3, ErrorKind::StorageFull);
    let fail = Action::Fail(ErrorKind::Other);
    for (op, name, action, before, after) in [
        (Op::Write, "STREAM", partial, 0, 0),
        (Op::Sync, "STREAM", fail, 0, 0),
        (Op::Write, "WAL-", partial, 0, 0),
        (Op::Sync, "WAL-", fail, 0, 1),
        (Op::Write, "HEAD-", partial, 0, 1),
        (Op::Sync, "HEAD-", fail, 0, 1),
        (Op::Rename, "HEAD", fail, 0, 1),
        (Op::DirectorySync, "history", fail, 1, 1),
    ] {
        let case = Fixture::init()?;
        inject(&case.0, op, name, action)?;
        case.check(before, after)?;
    }
    Ok(())
}

#[test]
fn process_crash_at_sync_and_publish_boundaries() -> Test {
    let steps = [
        (Op::Sync, "STREAM", 0, 0),
        (Op::Sync, "WAL-", 0, 1),
        (Op::Sync, "HEAD-", 0, 1),
        (Op::Rename, "HEAD", 1, 1),
    ];
    if let Some(path) = std::env::var_os("FORGEDB_TEST_PITR_CHILD") {
        let n = std::env::var("FORGEDB_TEST_PITR_STEP")?.parse::<usize>()?;
        let (op, name, _, _) = steps[n];
        return inject(Path::new(&path), op, name, Action::ExitAfter);
    }
    for (n, (_, _, before, after)) in steps.into_iter().enumerate() {
        let case = Fixture::init()?;
        let status = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "incremental::pitr::tests::process_crash_at_sync_and_publish_boundaries",
            ])
            .env("FORGEDB_TEST_PITR_CHILD", &case.0)
            .env("FORGEDB_TEST_PITR_STEP", n.to_string())
            .status()?;
        assert_eq!(status.code(), Some(91));
        case.check(before, after)?;
    }
    Ok(())
}

#[test]
fn pending_frame_requires_identical_local_operations() -> Test {
    let case = Fixture::init()?;
    inject(&case.0, Op::Sync, "STREAM", Action::Fail(ErrorKind::Other))?;
    let before = case.info()?;
    assert!(before.unsealed_bytes > 0);
    let source = case.0.join("db");
    {
        let db = Database::open(&source, Options::default())?;
        let mut other = WriteBatch::new();
        other.put(b"a", b"ok")?;
        other.put(b"b", b"other")?;
        db.write(other, SYNC)?;
        db.close()?;
    }
    assert!(
        ColumnFamilies::open_with_pitr(
            &source,
            case.0.join("history"),
            Options::default(),
            PitrLimits::default()
        )
        .is_err()
    );
    assert_eq!(case.info()?, before);
    Ok(())
}

#[test]
fn valid_hashes_do_not_excuse_wrong_uuid_or_sequence_and_clock_is_clamped() -> Test {
    let case = Fixture::init()?;
    let history = case.0.join("history");
    let io = ManagedFs::default();
    let limits = PitrLimits::default();
    let head = Head::load(&io, &history, limits)?;
    let id = case.info()?.families[0].database_id;
    for (uuid, seq, valid) in [
        (DatabaseId::random(), 1, false),
        (id, 2, false),
        (id, 1, true),
    ] {
        let frame = WalCodec::encode_frame(
            SequenceNumber::new(seq)?,
            &batch()?,
            &Options::default().limits()?,
        )?;
        let (next, mut record) = head.prepare(0, ROOT, uuid, &frame, limits)?;
        assert_eq!(next.time, head.start);
        record.extend(frame);
        record.extend(next.digest);
        fs::write(history.join("STREAM"), record)?;
        next.publish(&io, &history)?;
        assert_eq!(case.info().is_ok(), valid);
    }
    let report = restore_pitr(
        history,
        case.0.join("copy"),
        PitrTarget::UnixMillis(head.start),
        Options::default(),
        limits,
    )?;
    assert_eq!(report.point, 1);
    Ok(())
}

#[test]
fn segmented_pending_frames_survive_header_faults_and_local_wal_reconciliation() -> Test {
    for (op, name, action, after) in [
        (
            Op::Write,
            ".forgedb-segment-",
            Action::PartialThenFail(3, ErrorKind::StorageFull),
            0,
        ),
        (Op::Rename, "STREAM-", Action::Fail(ErrorKind::Other), 0),
        (
            Op::Write,
            "STREAM-",
            Action::PartialThenFail(7, ErrorKind::StorageFull),
            0,
        ),
        (Op::Sync, "STREAM-", Action::Fail(ErrorKind::Other), 0),
        (Op::Sync, "WAL-", Action::Fail(ErrorKind::Other), 1),
        (Op::Rename, "HEAD", Action::Fail(ErrorKind::Other), 1),
    ] {
        let case = Fixture::with_rotation(Some(1))?;
        inject(&case.0, op, name, action)?;
        case.check(0, after)?;
        let db = ColumnFamilies::open_with_pitr(
            case.0.join("db"),
            case.0.join("history"),
            Options::default(),
            PitrLimits::default(),
        )?;
        db.put(ROOT, b"after", b"success", SYNC)?;
        db.close()?;
        assert_eq!(case.info()?.point, after + 1);
    }
    Ok(())
}

fn ready_for_prune() -> Test<Fixture> {
    let case = Fixture::with_rotation(Some(1))?;
    let db = ColumnFamilies::open_with_pitr(
        case.0.join("db"),
        case.0.join("history"),
        Options::default(),
        PitrLimits::default(),
    )?;
    for n in 1..=3 {
        db.put(ROOT, b"k", [n], SYNC)?;
    }
    db.close()?;
    Ok(case)
}

fn prune_with_fault(root: &Path, op: Op, name: &str, action: Action) -> Test {
    let history = root.join("history");
    let policy = crate::PitrRetention {
        keep_segments: 1,
        before_unix_ms: None,
    };
    let plan = crate::plan_pitr_prune(&history, policy, Options::default(), PitrLimits::default())?;
    let faults = Arc::new(Faults::default());
    let io = ManagedFs(None, Some(faults.clone()));
    faults.arm(op, name, 0, action);
    assert!(
        retention::prune(
            &io,
            &history,
            &plan,
            Options::default(),
            PitrLimits::default()
        )
        .is_err()
    );
    Ok(())
}

fn verify_prune(case: &Fixture, base: u64) -> Test {
    let history = case.0.join("history");
    let info = crate::list_pitr_segments(&history, Options::default(), PitrLimits::default())?;
    assert_eq!((info.base_point, info.report.point), (base, 3));
    for n in base..=3 {
        let copy = case.0.join(format!("copy-{n}"));
        restore_pitr(
            &history,
            &copy,
            PitrTarget::Point(n),
            Options::default(),
            PitrLimits::default(),
        )?;
        let db = ColumnFamilies::open(copy, Options::default())?;
        assert_eq!(db.get(ROOT, b"k")?, (n != 0).then(|| vec![n as u8]));
        db.close()?;
    }
    Ok(())
}

#[test]
fn rebase_failures_before_and_after_publication_leave_a_valid_archive() -> Test {
    for (op, name, base) in [
        (Op::Sync, "INDEX", 0),
        (Op::Rename, "BASE-", 0),
        (Op::Sync, "HEAD-", 0),
        (Op::Rename, "HEAD", 0),
        (Op::Remove, "STREAM-", 2),
    ] {
        let case = ready_for_prune()?;
        prune_with_fault(&case.0, op, name, Action::Fail(ErrorKind::Other))?;
        verify_prune(&case, base)?;
    }
    Ok(())
}

#[test]
fn process_exit_between_rebase_steps_preserves_the_published_prefix() -> Test {
    let steps = [
        (Op::Rename, "BASE-", 0),
        (Op::Rename, "HEAD", 2),
        (Op::Remove, "STREAM-", 2),
    ];
    if let Some(root) = std::env::var_os("FORGEDB_REBASE_CHILD") {
        let step = std::env::var("FORGEDB_REBASE_STEP")?.parse::<usize>()?;
        let (op, name, _) = steps[step];
        return prune_with_fault(Path::new(&root), op, name, Action::ExitAfter);
    }
    for (n, (_, _, base)) in steps.into_iter().enumerate() {
        let case = ready_for_prune()?;
        let status=Command::new(std::env::current_exe()?)
            .args(["--exact","incremental::pitr::tests::process_exit_between_rebase_steps_preserves_the_published_prefix"])
            .env("FORGEDB_REBASE_CHILD",&case.0)
            .env("FORGEDB_REBASE_STEP",n.to_string())
            .status()?;
        assert_eq!(status.code(), Some(91));
        verify_prune(&case, base)?;
    }
    Ok(())
}

#[test]
fn prune_rejects_stale_plan_after_new_committed_point() -> Test {
    let case = ready_for_prune()?;
    let history = case.0.join("history");
    let policy = crate::PitrRetention {
        keep_segments: 1,
        before_unix_ms: None,
    };
    let stale =
        crate::plan_pitr_prune(&history, policy, Options::default(), PitrLimits::default())?;
    assert_eq!(stale.latest_point, 3);

    // Advance the committed PITR head after planning. Applying the old plan
    // must fail closed instead of pruning a segment from a newer history.
    let db = ColumnFamilies::open_with_pitr(
        case.0.join("db"),
        &history,
        Options::default(),
        PitrLimits::default(),
    )?;
    db.put(ROOT, b"k", [4], SYNC)?;
    db.close()?;
    assert_eq!(case.info()?.point, 4);
    assert!(
        crate::apply_pitr_prune(&history, &stale, Options::default(), PitrLimits::default(),)
            .is_err()
    );

    // The failed stale-plan attempt must leave every published restore point
    // available and preserve the latest committed value.
    assert_eq!(case.info()?.point, 4);
    for point in 1..=4 {
        let copy = case.0.join(format!("stale-plan-point-{point}"));
        restore_pitr(
            &history,
            &copy,
            PitrTarget::Point(point),
            Options::default(),
            PitrLimits::default(),
        )?;
        let restored = ColumnFamilies::open(copy, Options::default())?;
        assert_eq!(restored.get(ROOT, b"k")?, Some(vec![point as u8]));
        restored.close()?;
    }

    let fresh =
        crate::plan_pitr_prune(&history, policy, Options::default(), PitrLimits::default())?;
    assert_eq!(fresh.latest_point, 4);
    Ok(())
}

#[test]
fn rebase_head_directory_sync_failure_keeps_both_recovery_generations() -> Test {
    let case = ready_for_prune()?;
    let history = case.0.join("history");
    let old_head = fs::read(history.join("HEAD"))?;
    let policy = crate::PitrRetention {
        keep_segments: 1,
        before_unix_ms: None,
    };
    let plan = crate::plan_pitr_prune(&history, policy, Options::default(), PitrLimits::default())?;
    let faults = Arc::new(Faults::default());
    let io = ManagedFs(None, Some(faults.clone()));
    // The new BASE publication syncs the parent before and after rename.
    // The third sync of history is the HEAD publication boundary.
    faults.arm(
        Op::DirectorySync,
        "history",
        2,
        Action::Fail(ErrorKind::Other),
    );
    assert!(
        retention::prune(
            &io,
            &history,
            &plan,
            Options::default(),
            PitrLimits::default(),
        )
        .is_err()
    );
    let published_head = fs::read(history.join("HEAD"))?;
    assert_ne!(published_head, old_head);
    // Reclamation must not start until HEAD's directory sync succeeds.
    // Both the previous and newly published histories must be readable.
    verify_prune(&case, 2)?;
    fs::write(history.join("HEAD"), &old_head)?;
    // Use a fresh destination for every prior restore, since the first check
    // created copy-2 and copy-3 already.
    for point in 0..=3 {
        let copy = case.0.join(format!("old-head-{point}"));
        restore_pitr(
            &history,
            &copy,
            PitrTarget::Point(point),
            Options::default(),
            PitrLimits::default(),
        )?;
        let restored = ColumnFamilies::open(copy, Options::default())?;
        assert_eq!(
            restored.get(ROOT, b"k")?,
            (point != 0).then(|| vec![point as u8])
        );
        restored.close()?;
    }
    fs::write(history.join("HEAD"), published_head)?;
    assert!(
        crate::apply_pitr_prune(&history, &plan, Options::default(), PitrLimits::default())
            .is_err()
    );
    assert_eq!(case.info()?.point, 3);
    Ok(())
}
