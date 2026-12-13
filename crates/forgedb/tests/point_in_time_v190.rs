use forgedb::{
    ColumnFamilies, ColumnFamilyId, Database, DatabaseId, Error, Options, PitrLimits, PitrReport,
    PitrTarget, TableCompression, VerifyOptions, WriteBatch, WriteOptions, create_pitr_archive,
    inspect_pitr, list_pitr_points, restore_pitr,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;
const ROOT: ColumnFamilyId = ColumnFamilyId::DEFAULT;
const SYNC: WriteOptions = WriteOptions::sync();

struct Case {
    dir: PathBuf,
    db: PathBuf,
    archive: PathBuf,
    named: ColumnFamilyId,
}

impl Case {
    fn new() -> Test<Self> {
        let dir = std::env::temp_dir().join(format!("fdb-pitr-{}", DatabaseId::random()));
        let db = dir.join("db");
        let archive = dir.join("archive");
        let named = {
            let group = ColumnFamilies::open(&db, Options::default())?;
            group.put(ROOT, b"key", b"base", SYNC)?;
            let id = group.create("docs")?;
            group.close()?;
            id
        };
        let report = create_pitr_archive(&db, &archive, Options::default(), PitrLimits::default())?;
        assert_eq!(
            (report.point, report.families.len(), report.committed_bytes),
            (0, 2, 0)
        );
        Ok(Self {
            dir,
            db,
            archive,
            named,
        })
    }

    fn open(&self) -> forgedb::Result<ColumnFamilies> {
        ColumnFamilies::open_with_pitr(
            &self.db,
            &self.archive,
            Options::default(),
            PitrLimits::default(),
        )
    }
    fn info(&self) -> forgedb::Result<PitrReport> {
        inspect_pitr(&self.archive, Options::default(), PitrLimits::default())
    }
    fn restore(&self, dest: &str, target: PitrTarget) -> forgedb::Result<PitrReport> {
        restore_pitr(
            &self.archive,
            self.dir.join(dest),
            target,
            Options::default(),
            PitrLimits::default(),
        )
    }
    fn read(&self, name: &str) -> forgedb::Result<ColumnFamilies> {
        ColumnFamilies::open(
            self.dir.join(name),
            Options {
                read_only: true,
                create_if_missing: false,
                ..Options::default()
            },
        )
    }
}
impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn restores_exact_atomic_prefix_after_wal_rotation_compaction_and_source_loss() -> Test {
    let c = Case::new()?;
    let initial = c.info()?;
    {
        let group = c.open()?;
        group.put(c.named, [0, 255], b"alpha", SYNC)?;
        let mut tx = group.begin_transaction(ROOT)?;
        tx.put(b"key", b"updated")?;
        tx.put(b"other", b"committed")?;
        tx.commit(SYNC)?;
        group.flush(ROOT)?;
        group.flush(c.named)?;
        group.compact_range(ROOT, None, None)?;
        group.delete(c.named, [0, 255], SYNC)?;
        group.close()?;
    }
    {
        let group = c.open()?;
        group.default_database().delete(b"key", SYNC)?;
        assert_eq!(c.info()?.point, 4);
        group.close()?;
    }
    fs::remove_dir_all(&c.db)?;
    let log = list_pitr_points(&c.archive, 1, 2, Options::default(), PitrLimits::default())?;
    assert_eq!(log.len(), 2);
    assert_eq!(
        (log[0].number, log[0].first_sequence, log[0].last_sequence),
        (2, 2, 3)
    );
    assert_eq!(log[1].family, c.named);
    assert!(
        list_pitr_points(
            &c.archive,
            0,
            4097,
            Options::default(),
            PitrLimits::default()
        )
        .is_err()
    );
    assert_eq!(c.restore("base", PitrTarget::Point(0))?, initial);
    for n in 0..=4 {
        let dest = format!("at-{n}");
        let report = c.restore(&dest, PitrTarget::Point(n))?;
        assert_eq!(report.point, n);
        let db = c.read(&dest)?;
        assert_eq!(
            db.get(ROOT, b"key")?,
            match n {
                0 | 1 => Some(b"base".to_vec()),
                2 | 3 => Some(b"updated".to_vec()),
                _ => None,
            }
        );
        assert_eq!(
            db.get(ROOT, b"other")?,
            (n >= 2).then(|| b"committed".to_vec())
        );
        assert_eq!(
            db.get(c.named, [0, 255])?,
            (1..=2).contains(&n).then(|| b"alpha".to_vec())
        );
        for family in &report.families {
            let view = db.snapshot(family.id)?;
            assert_eq!(view.database_id(), family.database_id);
            assert_eq!(view.sequence(), family.sequence);
            db.verify(family.id, VerifyOptions::deep())?;
        }
        db.close()?;
    }
    assert_eq!(c.restore("seq", PitrTarget::Sequence(ROOT, 3))?.point, 2);
    assert_eq!(c.restore("cf", PitrTarget::Sequence(c.named, 1))?.point, 1);
    assert_eq!(c.restore("last", PitrTarget::Latest)?, c.info()?);
    for target in [
        PitrTarget::Point(5),
        PitrTarget::Sequence(ROOT, 2),
        PitrTarget::Sequence(ROOT, 0),
        PitrTarget::Sequence(ColumnFamilyId::new(99), 0),
        PitrTarget::UnixMillis(u64::MAX),
        PitrTarget::UnixMillis(0),
    ] {
        assert!(matches!(
            c.restore("bad", target),
            Err(Error::InvalidArgument { .. })
        ));
        assert!(!c.dir.join("bad").exists());
    }
    Ok(())
}

#[test]
fn timestamps_choose_last_complete_batch_and_bound_the_interval() -> Test {
    let c = Case::new()?;
    let group = c.open()?;
    group.put(ROOT, b"key", b"first", SYNC)?;
    let before = c.info()?;
    // Use real recorded times, including ties on a coarse platform clock.
    std::thread::sleep(std::time::Duration::from_millis(20));
    group.put(ROOT, b"key", b"next", SYNC)?;
    let last = c.info()?;
    let expected = if before.unix_ms == last.unix_ms { 2 } else { 1 };
    assert_eq!(
        c.restore("before", PitrTarget::UnixMillis(before.unix_ms))?
            .point,
        expected
    );
    assert_eq!(
        c.restore("end", PitrTarget::UnixMillis(last.unix_ms))?
            .point,
        2
    );
    group.close()?;
    Ok(())
}

#[test]
fn refusals_leave_no_point_and_all_families_stay_attached() -> Test {
    let c = Case::new()?;
    let group = c.open()?;
    assert!(matches!(c.open(), Err(Error::Busy { .. })));
    assert!(group.create("another").is_err());
    assert!(group.drop_family(c.named).is_err());
    assert!(group.release_idle(10)?.is_empty());
    assert!(
        group
            .put(c.named, b"k", b"v", WriteOptions::disable_wal())
            .is_err()
    );
    assert!(group.delete(ROOT, b"key", WriteOptions::no_sync()).is_err());
    let mut tx = group.begin_transaction(c.named)?;
    tx.put(b"rollback", b"value")?;
    tx.rollback()?;
    assert_eq!(c.info()?.point, 0);
    group.put(c.named, b"k", b"v", SYNC)?;
    assert_eq!(c.info()?.point, 1);
    group.close()?;
    let reopened = c.open()?;
    reopened.close()?;
    Ok(())
}

#[test]
fn fail_closed_on_untracked_writes_changed_catalog_and_wrong_database() -> Test {
    let c = Case::new()?;
    let other = Case::new()?;
    assert!(
        ColumnFamilies::open_with_pitr(
            &other.db,
            &c.archive,
            Options::default(),
            PitrLimits::default()
        )
        .is_err()
    );
    let outside = ColumnFamilies::open(&c.db, Options::default())?;
    outside.put(c.named, b"untracked", b"v", SYNC)?;
    outside.close()?;
    drop(outside);
    assert!(matches!(c.open(), Err(Error::Corruption { .. })));
    let catalog = ColumnFamilies::open(&other.db, Options::default())?;
    catalog.create("new")?;
    catalog.close()?;
    drop(catalog);
    assert!(other.open().is_err());
    assert_eq!(c.info()?.point, 0);
    Ok(())
}

#[test]
fn preflight_limits_and_no_replace() -> Test {
    let c = Case::new()?;
    for limits in [
        PitrLimits {
            max_points: 0,
            ..Default::default()
        },
        PitrLimits {
            max_log_bytes: 10,
            ..Default::default()
        },
    ] {
        let g = ColumnFamilies::open_with_pitr(&c.db, &c.archive, Options::default(), limits)?;
        assert!(matches!(
            g.put(ROOT, b"key", b"uncommitted", SYNC),
            Err(Error::ResourceLimit { .. })
        ));
        assert_eq!(g.get(ROOT, b"key")?, Some(b"base".to_vec()));
        assert_eq!(c.info()?.unsealed_bytes, 0);
        g.flush(ROOT)?;
        g.close()?;
    }
    let g = c.open()?;
    g.put(ROOT, b"key", b"ok", SYNC)?;
    g.close()?;
    assert!(
        create_pitr_archive(&c.db, &c.archive, Options::default(), PitrLimits::default()).is_err()
    );
    assert!(c.restore("db", PitrTarget::Latest).is_err());
    assert!(c.restore("archive/copy", PitrTarget::Latest).is_err());
    let limits = PitrLimits {
        max_points: 0,
        ..Default::default()
    };
    assert!(matches!(
        restore_pitr(
            &c.archive,
            c.dir.join("bad"),
            PitrTarget::Latest,
            Options::default(),
            limits
        ),
        Err(Error::ResourceLimit { .. })
    ));
    assert!(!c.dir.join("bad").exists());
    Ok(())
}

#[test]
fn corruption_future_version_and_unsealed_tail_never_publish_partial_frames() -> Test {
    let c = Case::new()?;
    let g = c.open()?;
    g.put(ROOT, b"key", b"first", SYNC)?;
    g.put(c.named, b"key", b"second", SYNC)?;
    g.close()?;
    let head = c.archive.join("HEAD");
    let stream = c.archive.join("STREAM");
    let original = fs::read(&stream)?;
    let header = fs::read(&head)?;
    let mut future = header.clone();
    future[8] = 3;
    fs::write(&head, &future)?;
    assert!(matches!(
        c.info(),
        Err(Error::UnsupportedFormat { found: 3, .. })
    ));
    fs::write(&head, &header)?;
    for index in [0, 5, 16, 23, 41, 70, original.len() - 1] {
        let mut damaged = original.clone();
        damaged[index] ^= 1;
        fs::write(&stream, damaged)?;
        assert!(c.info().is_err());
        assert!(c.restore("partial", PitrTarget::Point(1)).is_err());
        assert!(!c.dir.join("partial").exists());
    }
    fs::write(&stream, &original[..original.len() - 1])?;
    assert!(c.open().is_err());
    fs::write(&stream, [original.as_slice(), b"FPT"].concat())?;
    assert_eq!(c.info()?.unsealed_bytes, 3);
    assert_eq!(c.restore("valid", PitrTarget::Latest)?.point, 2);
    c.open()?.close()?;
    assert_eq!(fs::read(stream)?, original);
    Ok(())
}

#[test]
fn concurrent_families_have_one_replayable_order() -> Test {
    let c = Case::new()?;
    let db = Arc::new(c.open()?);
    let mut workers = Vec::new();
    for family in [ROOT, c.named] {
        let db = Arc::clone(&db);
        workers.push(std::thread::spawn(move || -> forgedb::Result<()> {
            for i in 1..=12u8 {
                let mut batch = WriteBatch::new();
                batch.put(b"latest", [i])?;
                batch.put([i], [i])?;
                db.write(family, batch, SYNC)?;
                if i % 4 == 0 {
                    db.flush(family)?;
                }
            }
            Ok(())
        }));
    }
    for w in workers {
        w.join().map_err(|_| "thread failed")??;
    }
    db.close()?;
    let log = list_pitr_points(&c.archive, 0, 30, Options::default(), PitrLimits::default())?;
    assert_eq!(log.len(), 24);
    let mut model = [0u8; 2];
    for (i, point) in log.iter().enumerate() {
        assert_eq!(point.number as usize, i + 1);
        model[point.family.get() as usize] += 1;
        if i % 5 == 0 || i == 23 {
            let dest = format!("model-{i}");
            c.restore(&dest, PitrTarget::Point(point.number))?;
            let copy = c.read(&dest)?;
            for id in [ROOT, c.named] {
                let last = model[id.get() as usize];
                assert_eq!(copy.get(id, b"latest")?, (last != 0).then(|| vec![last]));
                for key in 1..=12u8 {
                    assert_eq!(copy.get(id, [key])?, (key <= last).then(|| vec![key]));
                }
            }
            copy.close()?;
        }
    }
    Ok(())
}

#[test]
fn compressed_base_and_new_wal_survive_without_original() -> Test {
    let c = Case::new()?;
    let source = c.dir.join("compressed");
    let archive = c.dir.join("compressed-repo");
    {
        let db = Database::open(&source, Options::default())?
            .with_table_compression(TableCompression::Rle)?;
        db.put(b"rle", vec![42; 65536], SYNC)?;
        db.flush()?;
        db.close()?;
    }
    create_pitr_archive(&source, &archive, Options::default(), PitrLimits::default())?;
    let db = ColumnFamilies::open_with_pitr(
        &source,
        &archive,
        Options::default(),
        PitrLimits::default(),
    )?;
    db.put(ROOT, b"wal", b"fresh", SYNC)?;
    db.close()?;
    drop(db);
    fs::remove_dir_all(source)?;
    let target = c.dir.join("rle-restored");
    restore_pitr(
        &archive,
        &target,
        PitrTarget::Latest,
        Options::default(),
        PitrLimits::default(),
    )?;
    let copy = Database::open(Path::new(&target), Options::default())?;
    assert_eq!(copy.get(b"rle")?, Some(vec![42; 65536]));
    assert_eq!(copy.get(b"wal")?, Some(b"fresh".to_vec()));
    copy.close()?;
    Ok(())
}
