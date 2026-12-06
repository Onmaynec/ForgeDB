use forgedb::{
    ArchiveControl, ArchiveLimits, ArchivePhase, ColumnFamilies, ColumnFamilyId, Database,
    DatabaseId, Error, Limits, Options, ReadOptions, ResourceGovernor, ResourceLimits, Result,
    Snapshot, TransactionIsolation, TransactionState, WriteOptions, export_archive_controlled,
    restore_archive_controlled, verify_archive_against, verify_archive_controlled,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct Directory(PathBuf);
impl Directory {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("forgedb-v150-{}", DatabaseId::random()));
        std::fs::create_dir(&path).map_err(|e| Error::io("test_dir", Some(path.clone()), e))?;
        Ok(Self(path))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn transaction_operations_after_close_are_consistent() -> Result<()> {
    for isolation in [
        TransactionIsolation::Snapshot,
        TransactionIsolation::Serializable,
    ] {
        let dir = Directory::new()?;
        let db = Database::open(&dir.0, Options::default())?;
        let mut tx = db.begin_transaction_with_isolation(isolation)?;
        let mut empty = db.begin_transaction_with_isolation(isolation)?;
        let mut rollback = db.begin_transaction_with_isolation(isolation)?;
        tx.put(b"own", b"never")?;
        let mark = rollback.savepoint()?;
        rollback.put(b"another", b"never")?;
        db.close()?;
        assert!(matches!(tx.get(b"own"), Err(Error::Closed)));
        assert!(matches!(tx.put(b"key", b"value"), Err(Error::Closed)));
        assert!(matches!(tx.delete(b"own"), Err(Error::Closed)));
        assert!(matches!(tx.scan(.., 0), Err(Error::Closed)));
        assert!(matches!(tx.savepoint(), Err(Error::Closed)));
        assert!(matches!(
            rollback.rollback_to_savepoint(mark),
            Err(Error::Closed)
        ));
        assert!(matches!(
            empty.commit(WriteOptions::sync()),
            Err(Error::Closed)
        ));
        assert!(matches!(
            tx.commit(WriteOptions::sync()),
            Err(Error::Closed)
        ));
        assert_eq!(tx.state(), TransactionState::Failed);
        rollback.rollback()?;
        assert_eq!(rollback.state(), TransactionState::RolledBack);
        drop(tx);
        drop(empty);
        drop(rollback);
        drop(db);
        let reopened = Database::open(&dir.0, Options::default())?;
        assert_eq!(reopened.get(b"own")?, None);
        assert_eq!(reopened.get(b"another")?, None);
        reopened.close()?;
    }
    Ok(())
}

fn make_source(path: &Path) -> Result<ColumnFamilies> {
    let group = ColumnFamilies::open(path, Options::default())?;
    let named = group.create("named")?;
    group.create("empty")?;
    group.put(ColumnFamilyId::DEFAULT, b"a", b"one", WriteOptions::sync())?;
    group.put(named, [0xff], b"two", WriteOptions::sync())?;
    Ok(group)
}

fn assert_no_stage(dir: &Path) -> Result<()> {
    for entry in
        std::fs::read_dir(dir).map_err(|e| Error::io("read_dir", Some(dir.to_owned()), e))?
    {
        let entry = entry.map_err(|e| Error::io("read_dir", None, e))?;
        let name = entry.file_name();
        assert!(!name.to_string_lossy().starts_with(".forgedb-"), "{name:?}");
    }
    Ok(())
}

#[test]
fn archive_reports_limits_cancellation_and_readback() -> Result<()> {
    let dir = Directory::new()?;
    let group = make_source(&dir.0.join("source"))?;
    let archive = dir.0.join("good.fdbk");
    let report = export_archive_controlled(&group, &archive, &mut ArchiveControl::default())?;
    assert_eq!(report.families.len(), 3);
    assert_eq!(
        report
            .families
            .iter()
            .map(|f| f.entries)
            .collect::<Vec<_>>(),
        vec![1, 1, 0]
    );
    assert_eq!(
        report.file_bytes,
        std::fs::metadata(&archive)
            .map_err(|e| Error::io("metadata", None, e))?
            .len()
    );
    assert_eq!(
        verify_archive_against(&archive, Limits::default(), &report)?,
        report
    );
    let mut wrong = report.clone();
    wrong.families[1].logical_crc32c ^= 1;
    assert!(verify_archive_against(&archive, Limits::default(), &wrong).is_err());
    let restored = dir.0.join("restored");
    assert_eq!(
        restore_archive_controlled(
            &archive,
            &restored,
            Options::default(),
            &mut ArchiveControl::default()
        )?,
        report
    );
    let copy = ColumnFamilies::open(&restored, Options::default())?;
    assert_eq!(
        copy.get(ColumnFamilyId::new(1), [0xff])?,
        Some(b"two".to_vec())
    );
    copy.close()?;
    group.close()?;

    for limits in [
        ArchiveLimits {
            max_families: 2,
            ..ArchiveLimits::default()
        },
        ArchiveLimits {
            max_entries: 1,
            ..ArchiveLimits::default()
        },
        ArchiveLimits {
            max_file_bytes: report.file_bytes - 1,
            ..ArchiveLimits::default()
        },
        ArchiveLimits {
            max_restore_bytes: 1,
            ..ArchiveLimits::default()
        },
    ] {
        let target = dir.0.join("limited");
        let result = restore_archive_controlled(
            &archive,
            &target,
            Options::default(),
            &mut ArchiveControl {
                limits,
                ..ArchiveControl::default()
            },
        );
        assert!(
            matches!(result, Err(Error::ResourceLimit { .. })),
            "{result:?}"
        );
        assert!(!target.exists());
        assert_no_stage(&dir.0)?;
    }
    for phase in [
        ArchivePhase::Restore,
        ArchivePhase::Readback,
        ArchivePhase::Publish,
    ] {
        let target = dir.0.join("cancelled");
        let mut callback = |progress: forgedb::ArchiveProgress| progress.phase != phase;
        assert!(
            restore_archive_controlled(
                &archive,
                &target,
                Options::default(),
                &mut ArchiveControl {
                    progress: Some(&mut callback),
                    ..ArchiveControl::default()
                }
            )
            .is_err()
        );
        assert!(!target.exists());
        assert_no_stage(&dir.0)?;
    }
    let mut progress = |p: forgedb::ArchiveProgress| p.entries < 1;
    assert!(
        verify_archive_controlled(
            &archive,
            Limits::default(),
            &mut ArchiveControl {
                progress: Some(&mut progress),
                ..ArchiveControl::default()
            }
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn publication_never_replaces_racing_file_or_empty_directory() -> Result<()> {
    let dir = Directory::new()?;
    let group = make_source(&dir.0.join("source"))?;
    let archive = dir.0.join("race.fdbk");
    let mut race = |progress: forgedb::ArchiveProgress| {
        if progress.phase == ArchivePhase::Publish {
            // Simulate an unrelated writer arriving after complete staging.
            assert!(std::fs::write(&archive, b"do not replace").is_ok());
        }
        true
    };
    assert!(
        export_archive_controlled(
            &group,
            &archive,
            &mut ArchiveControl {
                progress: Some(&mut race),
                ..ArchiveControl::default()
            }
        )
        .is_err()
    );
    assert_eq!(
        std::fs::read(&archive).map_err(|e| Error::io("read", None, e))?,
        b"do not replace"
    );
    assert_no_stage(&dir.0)?;
    let good = dir.0.join("good.fdbk");
    export_archive_controlled(&group, &good, &mut ArchiveControl::default())?;
    let target = dir.0.join("target");
    let mut race = |progress: forgedb::ArchiveProgress| {
        if progress.phase == ArchivePhase::Publish {
            assert!(std::fs::create_dir(&target).is_ok());
        }
        true
    };
    assert!(
        restore_archive_controlled(
            &good,
            &target,
            Options::default(),
            &mut ArchiveControl {
                progress: Some(&mut race),
                ..ArchiveControl::default()
            }
        )
        .is_err()
    );
    assert_eq!(
        std::fs::read_dir(&target)
            .map_err(|e| Error::io("read_dir", None, e))?
            .count(),
        0
    );
    assert_no_stage(&dir.0)?;
    group.close()
}

#[test]
fn export_limits_and_low_descriptor_budget_leave_no_partial_archive() -> Result<()> {
    let dir = Directory::new()?;
    let group = make_source(&dir.0.join("source"))?;
    for limits in [
        ArchiveLimits {
            max_families: 2,
            ..ArchiveLimits::default()
        },
        ArchiveLimits {
            max_entries: 1,
            ..ArchiveLimits::default()
        },
        ArchiveLimits {
            max_file_bytes: 20,
            ..ArchiveLimits::default()
        },
    ] {
        let target = dir.0.join("limited.fdbk");
        assert!(matches!(
            export_archive_controlled(
                &group,
                &target,
                &mut ArchiveControl {
                    limits,
                    ..ArchiveControl::default()
                }
            ),
            Err(Error::ResourceLimit { .. })
        ));
        assert!(!target.exists());
        assert_no_stage(&dir.0)?;
    }
    let mut callback = |p: forgedb::ArchiveProgress| p.entries == 0;
    let cancelled = dir.0.join("cancelled.fdbk");
    assert!(
        export_archive_controlled(
            &group,
            &cancelled,
            &mut ArchiveControl {
                progress: Some(&mut callback),
                ..ArchiveControl::default()
            }
        )
        .is_err()
    );
    assert!(!cancelled.exists());
    let good = dir.0.join("good.fdbk");
    export_archive_controlled(&group, &good, &mut ArchiveControl::default())?;
    group.close()?;
    let resources = Arc::new(ResourceGovernor::new(ResourceLimits {
        file_descriptors: 8,
        cached_sst_handles: 1,
        reserved_descriptors: 2,
        ..ResourceLimits::default()
    })?);
    let target = dir.0.join("descriptor-limit");
    let result = restore_archive_controlled(
        &good,
        &target,
        Options::default(),
        &mut ArchiveControl {
            resources: Some(resources.clone()),
            ..ArchiveControl::default()
        },
    );
    assert!(result.is_err(), "{result:?}");
    assert!(!target.exists());
    assert_no_stage(&dir.0)?;
    assert_eq!(resources.stats()?.noncached_descriptors.used, 0);
    Ok(())
}

fn next(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

fn check_model(db: &Database, options: ReadOptions, model: &Model) -> Result<()> {
    let rows = db.scan(.., options)?.collect::<Result<Vec<_>>>()?;
    assert_eq!(rows, model.clone().into_iter().collect::<Vec<_>>());
    Ok(())
}

#[test]
fn deterministic_mvcc_model_with_flush_compaction_and_reopen() -> Result<()> {
    for mut seed in [0x1234_5678, 0xFEED_CAFE, 0x0102_0304] {
        let dir = Directory::new()?;
        let db = Database::open(&dir.0, Options::default())?;
        let mut model = Model::new();
        let mut snapshots: Vec<(Snapshot, Model)> = Vec::new();
        for step in 0..180_u32 {
            let key = vec![(next(&mut seed) % 12) as u8, 0xff];
            match next(&mut seed) % 9 {
                0 => {
                    db.delete(&key, WriteOptions::sync())?;
                    model.remove(&key);
                }
                1 => {
                    db.flush()?;
                }
                2 => {
                    db.compact_range(None, None)?;
                }
                3 if snapshots.len() < 4 => snapshots.push((db.snapshot()?, model.clone())),
                4 if !snapshots.is_empty() => {
                    snapshots.remove(0);
                }
                _ => {
                    let value = step.to_string().into_bytes();
                    db.put(&key, &value, WriteOptions::sync())?;
                    model.insert(key, value);
                }
            }
            check_model(&db, ReadOptions::default(), &model)?;
            for (snapshot, expected) in &snapshots {
                check_model(&db, ReadOptions::from_snapshot(snapshot), expected)?;
            }
        }
        drop(snapshots);
        db.close()?;
        drop(db);
        let reopened = Database::open(&dir.0, Options::default())?;
        check_model(&reopened, ReadOptions::default(), &model)?;
        reopened.close()?;
    }
    Ok(())
}

fn io_result<T>(value: std::io::Result<T>) -> Result<T> {
    value.map_err(|e| Error::io("mutation corpus", None, e))
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    io_result(std::fs::create_dir(to))?;
    for entry in io_result(std::fs::read_dir(from))? {
        let entry = io_result(entry)?;
        let dest = to.join(entry.file_name());
        if io_result(entry.file_type())?.is_dir() {
            copy_tree(&entry.path(), &dest)?;
        } else {
            io_result(std::fs::copy(entry.path(), dest))?;
        }
    }
    Ok(())
}

#[test]
fn seeded_mutations_of_real_wal_manifest_sst_cf_and_archive_are_bounded() -> Result<()> {
    use forgedb::{RecoveryPlan, VerifyOptions};
    let root = Directory::new()?;
    let source = root.0.join("source");
    let group = make_source(&source)?;
    group.flush(ColumnFamilyId::DEFAULT)?;
    group.put(
        ColumnFamilyId::DEFAULT,
        b"wal",
        b"tail",
        WriteOptions::sync(),
    )?;
    let archive_path = root.0.join("base.fdbk");
    export_archive_controlled(&group, &archive_path, &mut ArchiveControl::default())?;
    group.close()?;
    drop(group);
    let diagnostics = RecoveryPlan::inspect(&source)?;
    let names = [
        diagnostics.replay_wals[0].clone(),
        diagnostics.selected_manifest,
        diagnostics.live_sstables[0].clone(),
        ".forgedb-column-families/REGISTRY".to_owned(),
    ];
    let mut seed = 0x0D00_D150;
    let readonly = Options {
        read_only: true,
        create_if_missing: false,
        ..Options::default()
    };
    for name in names {
        let original = io_result(std::fs::read(source.join(&name)))?;
        for round in 0..24 {
            let dir = root.0.join("mutated");
            copy_tree(&source, &dir)?;
            let mut mutated = original.clone();
            let index = (next(&mut seed) % mutated.len() as u64) as usize;
            if round % 3 == 0 {
                mutated.truncate(index);
            } else {
                mutated[index] ^= 1 << (next(&mut seed) % 8);
            }
            let file = dir.join(&name);
            io_result(std::fs::write(&file, &mutated))?;
            // A legal partial WAL tail can be accepted; any parser error is
            // allowed, panic/unbounded allocation or mutation is not.
            if let Ok(group) = ColumnFamilies::open(&dir, readonly.clone()) {
                if let Ok(infos) = group.list() {
                    for info in infos {
                        let _ = group.verify(info.id, VerifyOptions::deep());
                    }
                }
                group.close()?;
            }
            assert_eq!(
                io_result(std::fs::read(&file))?,
                mutated,
                "{name} round {round}"
            );
            io_result(std::fs::remove_dir_all(&dir))?;
        }
    }
    let bytes = io_result(std::fs::read(&archive_path))?;
    for round in 0..48 {
        let mut mutated = bytes.clone();
        let index = (next(&mut seed) % mutated.len() as u64) as usize;
        if round % 2 == 0 {
            mutated.truncate(index);
        } else {
            mutated[index] ^= 1 << (next(&mut seed) % 8);
        }
        let path = root.0.join("mutation.fdbk");
        io_result(std::fs::write(&path, &mutated))?;
        let limits = Limits {
            max_key_size: 1024,
            max_value_size: 1024,
            ..Limits::default()
        };
        assert!(
            verify_archive_controlled(
                &path,
                limits,
                &mut ArchiveControl {
                    limits: ArchiveLimits {
                        max_file_bytes: 4096,
                        max_entries: 64,
                        ..ArchiveLimits::default()
                    },
                    ..ArchiveControl::default()
                }
            )
            .is_err()
        );
    }
    Ok(())
}
