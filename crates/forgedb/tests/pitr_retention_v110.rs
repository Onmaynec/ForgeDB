use forgedb::{
    ColumnFamilies, ColumnFamilyId, DatabaseId, Error, Options, PitrLimits, PitrPrunePlan,
    PitrReport, PitrRetention, PitrTarget, WriteOptions, apply_pitr_prune, create_pitr_archive,
    create_segmented_pitr_archive, inspect_pitr, list_pitr_points, list_pitr_segments,
    plan_pitr_prune, restore_pitr,
};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

const DEFAULT: ColumnFamilyId = ColumnFamilyId::DEFAULT;
const SYNC: WriteOptions = WriteOptions::sync();
type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Case {
    root: PathBuf,
    db: PathBuf,
    repo: PathBuf,
    named: ColumnFamilyId,
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Case {
    fn new(n: u64) -> Test<Self> {
        let root = std::env::temp_dir().join(format!("fdb-v2-{}", DatabaseId::random()));
        let db = root.join("db");
        let repo = root.join("history");
        let named = {
            let group = ColumnFamilies::open(&db, Options::default())?;
            group.put(DEFAULT, b"start", b"value", SYNC)?;
            let id = group.create("docs")?;
            group.close()?;
            id
        };
        create_segmented_pitr_archive(&db, &repo, n, Options::default(), PitrLimits::default())?;
        Ok(Self {
            root,
            db,
            repo,
            named,
        })
    }

    fn open(&self) -> forgedb::Result<ColumnFamilies> {
        ColumnFamilies::open_with_pitr(
            &self.db,
            &self.repo,
            Options::default(),
            PitrLimits::default(),
        )
    }

    fn plan(
        &self,
        keep_segments: usize,
        before_unix_ms: Option<u64>,
    ) -> forgedb::Result<PitrPrunePlan> {
        plan_pitr_prune(
            &self.repo,
            PitrRetention {
                keep_segments,
                before_unix_ms,
            },
            Options::default(),
            PitrLimits::default(),
        )
    }

    fn apply(&self, plan: &PitrPrunePlan) -> forgedb::Result<PitrReport> {
        apply_pitr_prune(&self.repo, plan, Options::default(), PitrLimits::default())
    }

    fn restore(&self, dest: &str, target: PitrTarget) -> forgedb::Result<PitrReport> {
        restore_pitr(
            &self.repo,
            self.root.join(dest),
            target,
            Options::default(),
            PitrLimits::default(),
        )
    }

    fn fill(&self, n: u8) -> Test {
        let db = self.open()?;
        for i in 1..=n {
            db.put(DEFAULT, b"key", [i], SYNC)?;
        }
        db.close()?;
        Ok(())
    }

    fn segment(&self, id: u64) -> PathBuf {
        self.repo.join(format!("STREAM-{id:020}"))
    }
}

#[test]
fn rotation_rebase_reopen_and_loss_of_source_preserve_every_retained_prefix() -> Test {
    let c = Case::new(2)?;
    let opts = Options::default();
    let limits = PitrLimits::default();
    let empty = list_pitr_segments(&c.repo, opts.clone(), limits)?;
    assert_eq!((empty.segment_points, empty.segments.len()), (2, 0));
    assert_eq!(c.apply(&c.plan(1, None)?)?.point, 0);
    {
        let db = c.open()?;
        db.delete(DEFAULT, b"start", SYNC)?;
        let mut tx = db.begin_transaction(c.named)?;
        tx.put(b"name", b"old")?;
        tx.put(b"flag", [0, 255])?;
        tx.commit(SYNC)?;
        db.flush(c.named)?;
        db.put(DEFAULT, b"status", b"paid", SYNC)?;
        db.put(c.named, b"name", b"new", SYNC)?;
        db.delete(DEFAULT, b"status", SYNC)?;
        db.close()?;
    }
    let old = list_pitr_segments(&c.repo, opts.clone(), limits)?;
    assert_eq!(
        old.segments
            .iter()
            .map(|s| (s.first_point, s.last_point))
            .collect::<Vec<_>>(),
        [(1, 2), (3, 4), (5, 5)]
    );
    let preserved = fs::read(c.segment(1))?;
    let header = fs::read(c.repo.join("HEAD"))?;
    let plan = c.plan(2, None)?;
    assert_eq!(
        (
            plan.remove_segments,
            plan.new_base_point,
            plan.keep_segments
        ),
        (1, 2, 2)
    );
    assert_eq!(fs::read(c.repo.join("HEAD"))?, header);
    let after = c.apply(&plan)?;
    assert_eq!(after.families, old.report.families);
    assert_eq!(
        after.committed_bytes + plan.remove_log_bytes,
        old.report.committed_bytes
    );
    assert!(!c.segment(0).exists());
    assert_eq!(fs::read(c.segment(1))?, preserved);
    assert!(c.restore("too-early", PitrTarget::Point(1)).is_err());
    assert!(
        c.restore("split", PitrTarget::Sequence(c.named, 1))
            .is_err()
    );
    assert_eq!(
        c.restore("base", PitrTarget::Sequence(c.named, 2))?.point,
        2
    );
    assert_eq!(
        c.restore("time", PitrTarget::UnixMillis(after.unix_ms))?
            .point,
        5
    );
    {
        let db = c.open()?;
        db.put(DEFAULT, b"status", b"again", SYNC)?;
        db.close()?;
    }
    assert_eq!(
        list_pitr_points(&c.repo, 0, 50, opts.clone(), limits)?
            .iter()
            .map(|p| p.number)
            .collect::<Vec<_>>(),
        [3, 4, 5, 6]
    );
    fs::remove_dir_all(&c.db)?;
    for point in 2..=6 {
        let name = format!("at-{point}");
        assert_eq!(c.restore(&name, PitrTarget::Point(point))?.point, point);
        let db = ColumnFamilies::open(c.root.join(name), opts.clone())?;
        assert_eq!(db.get(DEFAULT, b"start")?, None);
        assert_eq!(db.get(c.named, b"flag")?, Some(vec![0, 255]));
        assert_eq!(
            db.get(c.named, b"name")?,
            Some(if point < 4 { b"old" } else { b"new" }.to_vec())
        );
        let status = match point {
            3 | 4 => Some(b"paid".to_vec()),
            6 => Some(b"again".to_vec()),
            _ => None,
        };
        assert_eq!(db.get(DEFAULT, b"status")?, status);
        db.close()?;
    }
    let next = c.plan(1, None)?;
    assert_eq!(next.new_base_point, 4);
    assert_eq!(c.apply(&next)?.point, 6);
    assert_eq!(c.restore("end", PitrTarget::Latest)?.point, 6);
    assert_eq!(c.plan(1, None)?.remove_segments, 0);
    Ok(())
}

#[test]
fn stale_modified_or_concurrent_plan_cannot_delete_data() -> Test {
    let c = Case::new(1)?;
    c.fill(3)?;
    let plan = c.plan(1, None)?;
    let db = c.open()?;
    assert!(matches!(c.apply(&plan), Err(Error::Busy { .. })));
    db.put(DEFAULT, b"key", [4], SYNC)?;
    db.close()?;
    assert!(c.apply(&plan).is_err());
    let mut modified = c.plan(1, None)?;
    modified.remove_segments = 4;
    assert!(c.apply(&modified).is_err());
    assert!(c.plan(0, None).is_err());
    assert_eq!(c.restore("intact", PitrTarget::Point(0))?.point, 0);
    assert!(c.segment(0).exists());
    Ok(())
}

#[test]
fn time_cutoff_is_strict_and_count_protection_wins() -> Test {
    let c = Case::new(2)?;
    c.fill(6)?;
    let segments = list_pitr_segments(&c.repo, Options::default(), PitrLimits::default())?.segments;
    assert_eq!(
        c.plan(1, Some(segments[0].last_unix_ms))?.remove_segments,
        0
    );
    assert_eq!(c.plan(2, Some(u64::MAX))?.remove_segments, 1);
    assert_eq!(c.plan(100, None)?.remove_segments, 0);
    let p = c.plan(1, Some(u64::MAX))?;
    assert_eq!(p.remove_segments, 2);
    c.apply(&p)?;
    assert_eq!(c.restore("new-base", PitrTarget::Point(4))?.point, 4);
    Ok(())
}

#[test]
fn corrupt_or_missing_segment_and_orphan_tail_block_cleanup() -> Test {
    let c = Case::new(2)?;
    c.fill(5)?;
    let plan = c.plan(1, None)?;
    let path = c.segment(1);
    let data = fs::read(&path)?;
    fs::remove_file(&path)?;
    assert!(c.plan(1, None).is_err());
    assert!(c.open().is_err());
    for pos in [0, 8, 16, 48, data.len() - 1] {
        let mut bad = data.clone();
        bad[pos] ^= 1;
        fs::write(&path, bad)?;
        assert!(c.apply(&plan).is_err());
        assert!(c.restore("bad", PitrTarget::Point(1)).is_err());
        assert!(c.segment(0).exists());
    }
    fs::write(&path, data)?;
    let active = c.segment(2);
    let bytes = fs::read(&active)?;
    fs::write(&active, [bytes.as_slice(), b"FPT"].concat())?;
    assert!(c.plan(1, None).is_err());
    assert_eq!(c.restore("complete", PitrTarget::Latest)?.unsealed_bytes, 3);
    c.open()?.close()?;
    assert_eq!(fs::read(active)?, bytes);
    c.apply(&plan)?;
    Ok(())
}

#[test]
fn unknown_files_and_non_archive_data_never_get_truncated_or_removed() -> Test {
    let c = Case::new(1)?;
    c.fill(2)?;
    fs::write(c.segment(2), b"foreign")?;
    assert!(c.open().is_err());
    assert_eq!(fs::read(c.segment(2))?, b"foreign");
    fs::remove_file(c.segment(2))?;
    let parent = fs::read_dir(&c.repo)?
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("BASE-"))
        .ok_or("no base")?
        .path();
    let path = parent.join("GEN-000001").join("important");
    fs::write(&path, b"preserve")?;
    fs::write(c.segment(100), b"unrelated")?;
    c.apply(&c.plan(1, None)?)?;
    assert_eq!(fs::read(path)?, b"preserve");
    assert_eq!(fs::read(c.segment(100))?, b"unrelated");
    Ok(())
}

#[test]
fn legacy_archive_requires_explicit_new_path_and_limits_reset_on_prune() -> Test {
    let c = Case::new(1)?;
    let v1 = c.root.join("v1");
    let opts = Options::default();
    let limits = PitrLimits {
        max_points: 2,
        ..PitrLimits::default()
    };
    create_pitr_archive(&c.db, &v1, opts.clone(), limits)?;
    assert!(list_pitr_segments(&v1, opts.clone(), limits).is_err());
    assert!(create_segmented_pitr_archive(&c.db, &v1, 1, opts.clone(), limits).is_err());
    assert_eq!(inspect_pitr(&v1, opts.clone(), limits)?.point, 0);
    for n in [0, 3] {
        let bad = c.root.join("bad");
        assert!(create_segmented_pitr_archive(&c.db, &bad, n, opts.clone(), limits).is_err());
        assert!(!bad.exists());
    }
    c.fill(2)?;
    {
        let db = ColumnFamilies::open_with_pitr(&c.db, &c.repo, opts.clone(), limits)?;
        assert!(matches!(
            db.put(DEFAULT, b"k", b"no", SYNC),
            Err(Error::ResourceLimit { .. })
        ));
        db.close()?;
    }
    c.apply(&c.plan(1, None)?)?;
    let db = ColumnFamilies::open_with_pitr(&c.db, &c.repo, opts.clone(), limits)?;
    db.put(DEFAULT, b"k", b"yes", SYNC)?;
    db.close()?;
    assert_eq!(inspect_pitr(&c.repo, opts, limits)?.point, 3);
    Ok(())
}

#[test]
fn concurrent_families_roll_at_one_shared_boundary() -> Test {
    let c = Case::new(3)?;
    let group = Arc::new(c.open()?);
    let mut joins = Vec::new();
    for family in [DEFAULT, c.named] {
        let group = group.clone();
        joins.push(std::thread::spawn(move || -> forgedb::Result<()> {
            for i in 0..10 {
                group.put(family, [i], [i], SYNC)?;
            }
            Ok(())
        }));
    }
    for job in joins {
        job.join().map_err(|_| "writer failed")??;
    }
    group.close()?;
    let plan = c.plan(2, None)?;
    assert_eq!(plan.new_base_point, 15);
    c.apply(&plan)?;
    c.restore("copy", PitrTarget::Latest)?;
    let db = ColumnFamilies::open(c.root.join("copy"), Options::default())?;
    for family in [DEFAULT, c.named] {
        for i in 0..10 {
            assert_eq!(db.get(family, [i])?, Some(vec![i]));
        }
    }
    db.close()?;
    Ok(())
}
