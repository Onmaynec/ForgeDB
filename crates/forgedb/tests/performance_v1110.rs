use forgedb::{
    Database, DatabaseId, Error, GroupCommitOptions, Limits, Options, ReadOptions, Result,
    SequenceNumber, WriteOptions, WritePipelineOptions,
};
use forgedb_fs::NativeFileSystem;
use forgedb_sstable::{TableBuildOptions, TableBuildRequest, TableEntry, build_table};
use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};

struct Dir(PathBuf);
impl Dir {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("forge-v111-{}", DatabaseId::random()));
        std::fs::create_dir(&path).map_err(|e| Error::io("test_dir", Some(path.clone()), e))?;
        Ok(Self(path))
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn options() -> Options {
    Options {
        memtable_size: 24 * 1024,
        data_block_size: 1024,
        ..Default::default()
    }
}

#[test]
fn pipeline_layers_snapshot_conflict_and_recovery() -> Result<()> {
    let dir = Dir::new()?;
    let db = Database::open(&dir.0, options())?.with_write_pipeline(Default::default())?;
    db.put(b"a", b"old", WriteOptions::sync())?;
    let before = db.snapshot()?;
    let mut tx = db.begin_transaction()?;
    tx.put(b"a", b"stale")?;
    for i in 0..18u8 {
        db.put([b'b', i], vec![i; 1000], WriteOptions::sync())?;
        if i == 9 {
            db.put(b"a", b"middle", WriteOptions::sync())?;
        }
    }
    assert_eq!(db.immutable_memtable_count()?, 2);
    db.delete(b"a", WriteOptions::sync())?;
    assert!(matches!(
        tx.commit(WriteOptions::sync()),
        Err(Error::Conflict { .. })
    ));
    assert_eq!(db.get(b"a")?, None);
    assert_eq!(
        db.get_with_options(b"a", ReadOptions::from_snapshot(&before))?,
        Some(b"old".to_vec())
    );
    assert_eq!(
        db.scan_reverse(.., Default::default())?
            .collect::<Result<Vec<_>>>()?
            .len(),
        18
    );
    db.flush()?;
    assert_eq!(db.immutable_memtable_count()?, 0);
    assert_eq!(
        db.with_value(b"a", ReadOptions::from_snapshot(&before), |v| v.len())?,
        Some(3)
    );
    drop(before);
    drop(tx);
    db.bulk_load_owned(
        (0..40u8).map(|i| (vec![b'c', i], vec![i; 600])),
        WriteOptions::sync(),
    )?;
    db.close()?;
    drop(db);
    let reopened = Database::open(&dir.0, options())?;
    assert_eq!(reopened.get(b"a")?, None);
    assert_eq!(
        reopened
            .scan(.., Default::default())?
            .collect::<Result<Vec<_>>>()?
            .len(),
        58
    );
    reopened.close()
}

#[test]
fn pipeline_rejects_before_wal_and_does_not_poison_next_writer() -> Result<()> {
    let dir = Dir::new()?;
    let db = Database::open(&dir.0, options())?.with_write_pipeline(WritePipelineOptions {
        group: GroupCommitOptions {
            max_bytes: 64,
            ..Default::default()
        },
        ..Default::default()
    })?;
    assert!(matches!(
        db.put(b"large", [1; 80], WriteOptions::sync()),
        Err(Error::ResourceLimit {
            resource: "group_commit_bytes",
            ..
        })
    ));
    db.put(b"ok", b"yes", WriteOptions::sync())?;
    db.close()?;
    drop(db);
    let db = Database::open(&dir.0, options())?;
    assert!(db.get(b"large")?.is_none());
    assert_eq!(db.get(b"ok")?, Some(b"yes".to_vec()));
    db.close()
}

#[test]
fn concurrent_pipeline_and_reentrant_visitor() -> Result<()> {
    let dir = Dir::new()?;
    let db = Arc::new(
        Database::open_background(&dir.0, options(), Default::default())?
            .with_write_pipeline(Default::default())?,
    );
    let barrier = Arc::new(Barrier::new(8));
    let mut workers = Vec::new();
    for tid in 0..8u8 {
        let db = db.clone();
        let barrier = barrier.clone();
        workers.push(std::thread::spawn(move || -> Result<()> {
            barrier.wait();
            for i in 0..32u8 {
                db.put([tid, i], [i; 256], WriteOptions::sync())?;
            }
            Ok(())
        }));
    }
    for worker in workers {
        worker
            .join()
            .map_err(|_| Error::invalid_argument("worker", "failed"))??;
    }
    db.flush()?;
    for tid in 0..8u8 {
        for i in 0..32u8 {
            assert_eq!(
                db.with_value([tid, i], Default::default(), |v| v == [i; 256])?,
                Some(true)
            );
        }
    }
    db.put(b"mutable", b"memory", WriteOptions::sync())?;
    for k in [&[0u8, 0][..], b"mutable"] {
        db.with_value(k, Default::default(), |v| {
            db.put(b"copy", v, WriteOptions::sync())
        })?
        .transpose()?;
        assert_eq!(db.get(k)?, db.get(b"copy")?);
    }
    db.close()
}

#[test]
fn sorted_import_checks_whole_source_before_first_write() -> Result<()> {
    let src = Dir::new()?;
    let dst = Dir::new()?;
    let id = DatabaseId::random();
    let limits = Limits::default();
    let mut rows: Vec<_> = (0..1080u32)
        .map(|i| TableEntry::value(i.to_be_bytes(), SequenceNumber::FIRST, [42; 160], &limits))
        .collect::<Result<_>>()?;
    let build = |number, entries: &[TableEntry]| {
        build_table(
            &NativeFileSystem,
            TableBuildRequest::new(
                &src.0,
                &src.0.join("TEMP"),
                id,
                number,
                entries,
                &limits,
                TableBuildOptions {
                    data_block_size: 1024,
                    restart_interval: 4,
                    bloom_bits_per_key: 10,
                },
            ),
        )
    };
    let db = Database::open(&dst.0, options())?;
    let meta = build(1, &rows)?;
    rows.push(TableEntry::tombstone(
        1080u32.to_be_bytes(),
        SequenceNumber::FIRST,
        &limits,
    )?);
    let invalid = build(2, &rows)?;
    assert!(
        db.import_sorted_sst(&src.0, id, &invalid, WriteOptions::sync())
            .is_err()
    );
    assert!(
        db.import_sorted_sst(&src.0, DatabaseId::random(), &meta, WriteOptions::sync())
            .is_err()
    );
    assert!(db.scan(.., Default::default())?.next().is_none());
    assert_eq!(
        db.import_sorted_sst(&src.0, id, &meta, WriteOptions::sync())?,
        1080
    );
    db.flush()?;
    for (i, pair) in db.scan_reverse(.., Default::default())?.enumerate() {
        let (key, value) = pair?;
        assert_eq!(key, (1079 - i as u32).to_be_bytes());
        assert_eq!(value, [42; 160]);
    }
    db.close()
}

#[test]
fn promotion_reuses_disjoint_tables_and_preserves_a_pinned_scan() -> Result<()> {
    let dir = Dir::new()?;
    let opts = Options {
        level1_target_size: 2048,
        l0_compaction_trigger: 2,
        level_count: 5,
        ..options()
    };
    let db = Database::open(&dir.0, opts.clone())?;
    db.put([0], [0; 3000], WriteOptions::sync())?;
    db.flush()?;
    let pinned = db.scan(.., Default::default())?;
    for i in 1..24u8 {
        db.put([i], [i; 3000], WriteOptions::sync())?;
        db.flush()?;
    }
    assert!(db.maintenance_stats()?.promoted_bytes > 0);
    db.compact_range(None, None)?;
    let first = pinned.collect::<Result<Vec<_>>>()?;
    assert_eq!(first, vec![(vec![0], vec![0; 3000])]);
    db.cleanup_obsolete_sstables()?;
    db.close()?;
    drop(db);
    let reopened = Database::open(&dir.0, opts)?;
    for i in 0..24u8 {
        assert_eq!(reopened.get([i])?, Some(vec![i; 3000]));
    }
    reopened.close()
}

#[test]
fn pinned_streaming_scans_match_model_across_flush_and_compaction() -> Result<()> {
    let dir = Dir::new()?;
    let db = Database::open(&dir.0, options())?.with_write_pipeline(Default::default())?;
    let mut model = BTreeMap::new();
    for index in 0..12u8 {
        let key = vec![b'p', index];
        let value = vec![index; 1000];
        db.put(&key, &value, WriteOptions::sync())?;
        model.insert(key, value);
    }
    db.flush()?;
    let before = db.snapshot()?;
    let old_model = model.clone();

    for index in 0..18u8 {
        let key = vec![b'p', index % 12];
        if index.is_multiple_of(5) {
            db.delete(&key, WriteOptions::sync())?;
            model.remove(&key);
        } else {
            let value = vec![index + 32; 1000];
            db.put(&key, &value, WriteOptions::sync())?;
            model.insert(key, value);
        }
    }
    db.put(b"q", b"outside prefix", WriteOptions::sync())?;
    assert!(db.immutable_memtable_count()? > 0);

    let forward = db.scan_prefix(b"p", ReadOptions::default().with_limit(4))?;
    let bounds = (
        Bound::Excluded(vec![b'p', 2]),
        Bound::Included(vec![b'p', 10]),
    );
    let reverse = db.scan_reverse(bounds.clone(), ReadOptions::default())?;
    let historical = db.scan_prefix(b"p", ReadOptions::from_snapshot(&before))?;

    // These iterators must retain their original sequence and file/layer
    // leases even when the active version changes before iteration starts.
    db.put([b'p', 1], b"after scan", WriteOptions::sync())?;
    db.delete([b'p', 10], WriteOptions::sync())?;
    db.flush()?;
    db.compact_range(None, None)?;
    db.cleanup_obsolete_sstables()?;

    let expected_forward: Vec<_> = model
        .iter()
        .take(4)
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let expected_reverse: Vec<_> = model
        .range(bounds)
        .rev()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    assert_eq!(forward.collect::<Result<Vec<_>>>()?, expected_forward);
    assert_eq!(reverse.collect::<Result<Vec<_>>>()?, expected_reverse);
    assert_eq!(
        historical.collect::<Result<Vec<_>>>()?,
        old_model.into_iter().collect::<Vec<_>>()
    );

    drop(before);
    db.close()
}

#[test]
fn exact_point_scan_pins_snapshot_and_tombstone_across_flush() -> Result<()> {
    let dir = Dir::new()?;
    let db = Database::open(&dir.0, options())?.with_write_pipeline(Default::default())?;
    db.put(b"a", b"old", WriteOptions::sync())?;
    let historical = db.snapshot()?;
    db.flush()?;
    for index in 0..18u8 {
        db.put([b'b', index], vec![index; 1000], WriteOptions::sync())?;
        if index == 9 {
            db.put(b"a", b"new", WriteOptions::sync())?;
        }
    }
    let key = b"a".to_vec();
    let latest = db.scan(key.clone()..=key.clone(), ReadOptions::default())?;
    let old = db.scan_reverse(
        key.clone()..=key.clone(),
        ReadOptions::from_snapshot(&historical),
    )?;
    db.delete(b"a", WriteOptions::sync())?;
    let absent = db.scan_reverse(key.clone()..=key.clone(), ReadOptions::default())?;
    db.flush()?;
    db.compact_range(None, None)?;
    db.cleanup_obsolete_sstables()?;
    assert_eq!(
        latest.collect::<Result<Vec<_>>>()?,
        vec![(key.clone(), b"new".to_vec())]
    );
    assert_eq!(
        old.collect::<Result<Vec<_>>>()?,
        vec![(key.clone(), b"old".to_vec())]
    );
    assert!(absent.collect::<Result<Vec<_>>>()?.is_empty());
    assert!(
        db.scan(key.clone()..=key, ReadOptions::default())?
            .collect::<Result<Vec<_>>>()?
            .is_empty()
    );
    drop(historical);
    db.close()
}
