use std::path::PathBuf;
use std::sync::{Arc, Barrier};

use forgedb::{
    ColumnFamilies, ColumnFamilyId, DatabaseId, Error, Limits, Options, Result, WriteOptions,
    export_archive, export_snapshot, restore_archive, verify_archive,
};

struct Directory(PathBuf);

impl Directory {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("forgedb-backup-{}", DatabaseId::random()));
        std::fs::create_dir(&path)
            .map_err(|source| Error::io("test_directory", Some(path.clone()), source))?;
        Ok(Self(path))
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn captured_catalog_and_values_survive_writes_flush_and_compaction() -> Result<()> {
    let dir = Directory::new()?;
    let families = ColumnFamilies::open(&dir.0, Options::default())?;
    let named = families.create("named")?;
    let empty = families.create("empty")?;
    let default = ColumnFamilyId::DEFAULT;
    for id in [default, named] {
        families.put(id, b"old", b"before", WriteOptions::sync())?;
        families.flush(id)?;
    }
    let snapshot = families.snapshot_all()?;
    assert_eq!(
        snapshot.families().map(|info| info.id).collect::<Vec<_>>(),
        vec![default, named, empty]
    );
    let second = families.snapshot_all()?;
    for id in [default, named, empty] {
        families.delete(id, b"old", WriteOptions::sync())?;
        families.put(id, b"new", b"after", WriteOptions::sync())?;
        families.flush(id)?;
        families.compact_range(id, None, None)?;
    }
    assert_eq!(snapshot.get(default, b"old")?, Some(b"before".to_vec()));
    assert_eq!(snapshot.get(named, b"old")?, Some(b"before".to_vec()));
    assert_eq!(snapshot.get(empty, b"new")?, None);
    assert_eq!(snapshot.get(default, b"new")?, None);
    assert_eq!(
        snapshot.scan(named, ..)?.collect::<Result<Vec<_>>>()?,
        vec![(b"old".to_vec(), b"before".to_vec())]
    );
    let added = families.create("after_capture")?;
    assert!(snapshot.get(added, b"new").is_err());
    assert_eq!(snapshot.families().len(), 3);
    assert!(matches!(
        families.drop_family(named),
        Err(Error::Busy { .. })
    ));
    assert!(matches!(families.close(), Err(Error::Busy { .. })));
    drop(snapshot);
    assert!(matches!(families.close(), Err(Error::Busy { .. })));
    drop(second);
    families.drop_family(named)?;
    families.close()?;
    assert!(matches!(families.snapshot_all(), Err(Error::Closed)));
    Ok(())
}

#[test]
fn concurrent_default_transaction_and_named_writes_have_one_visible_cut() -> Result<()> {
    let dir = Directory::new()?;
    let families = Arc::new(ColumnFamilies::open(&dir.0, Options::default())?);
    let default = ColumnFamilyId::DEFAULT;
    let named = families.create("named")?;
    families.put(default, b"epoch", [0], WriteOptions::no_sync())?;
    families.put(named, b"epoch", [0], WriteOptions::no_sync())?;
    let barrier = Arc::new(Barrier::new(2));
    let writer = {
        let families = Arc::clone(&families);
        let barrier = Arc::clone(&barrier);
        std::thread::spawn(move || -> Result<()> {
            barrier.wait();
            for epoch in 1..=64_u8 {
                let mut tx = families.default_database().begin_transaction()?;
                tx.put(b"epoch", [epoch])?;
                tx.commit(WriteOptions::no_sync())?;
                families.put(named, b"epoch", [epoch], WriteOptions::no_sync())?;
                std::thread::yield_now();
            }
            Ok(())
        })
    };
    barrier.wait();
    let result = (|| -> Result<()> {
        for _ in 0..128 {
            let view = families.snapshot_all()?;
            let a = view.get(default, b"epoch")?.unwrap_or_default();
            let b = view.get(named, b"epoch")?.unwrap_or_default();
            assert_eq!(a.len(), 1);
            assert_eq!(b.len(), 1);
            // The writer always advances default before named. A torn read
            // could see named ahead of default; a consistent cut cannot.
            assert!(a[0] >= b[0] && a[0] - b[0] <= 1);
            std::thread::yield_now();
        }
        Ok(())
    })();
    let joined = writer.join().map_err(|_| Error::InternalInvariant {
        invariant: "I-BACKUP-TEST",
        reason: "writer panic".to_owned(),
    })?;
    result?;
    joined?;
    let final_view = families.snapshot_all()?;
    assert_eq!(final_view.get(default, b"epoch")?, Some(vec![64]));
    assert_eq!(final_view.get(named, b"epoch")?, Some(vec![64]));
    drop(final_view);
    families.close()
}

#[test]
fn online_archive_preserves_captured_catalog_and_binary_values() -> Result<()> {
    let dir = Directory::new()?;
    let source = dir.0.join("source");
    let archive = dir.0.join("archive.fdbk");
    let restored = dir.0.join("restored");
    let families = ColumnFamilies::open(&source, Options::default())?;
    let named = families.create("named")?;
    families.create("empty")?;
    let default = ColumnFamilyId::DEFAULT;
    let key = b"\x00\xff";
    let value = vec![3; 128 * 1024];
    families.put(default, key, &value, WriteOptions::sync())?;
    families.put(named, b"record", b"", WriteOptions::sync())?;
    families.put(named, b"removed", b"gone", WriteOptions::sync())?;
    families.delete(named, b"removed", WriteOptions::sync())?;
    let snapshot = families.snapshot_all()?;
    families.put(default, key, b"later", WriteOptions::sync())?;
    families.create("newer")?;
    let report = export_snapshot(&snapshot, &archive)?;
    assert_eq!(report.families, 3);
    assert_eq!(report.entries, 2);
    assert_eq!(report.key_bytes, 8);
    assert_eq!(report.value_bytes, 128 * 1024);
    assert_eq!(verify_archive(&archive, Limits::default())?, report);
    assert_eq!(
        restore_archive(&archive, &restored, Options::default())?,
        report
    );
    let copy = ColumnFamilies::open(&restored, Options::default())?;
    assert_eq!(copy.list()?.len(), 3);
    assert_eq!(copy.get(default, key)?, Some(value));
    assert_eq!(copy.get(named, b"record")?, Some(Vec::new()));
    assert_eq!(copy.get(named, b"removed")?, None);
    copy.close()?;
    drop(copy);
    assert!(export_archive(&families, &archive).is_err());
    assert!(restore_archive(&archive, &restored, Options::default()).is_err());
    drop(snapshot);
    let latest = dir.0.join("latest.fdbk");
    assert_eq!(export_archive(&families, &latest)?.families, 4);
    families.close()
}

#[test]
fn archive_verify_and_restore_reject_damage_without_writing_target() -> Result<()> {
    let dir = Directory::new()?;
    let source = dir.0.join("source");
    let archive = dir.0.join("archive.fdbk");
    let corrupted = dir.0.join("bad.fdbk");
    let families = ColumnFamilies::open(&source, Options::default())?;
    families.put(
        ColumnFamilyId::DEFAULT,
        b"key",
        b"value",
        WriteOptions::sync(),
    )?;
    export_archive(&families, &archive)?;
    families.close()?;
    let valid = std::fs::read(&archive)
        .map_err(|source| Error::io("read_archive", Some(archive.clone()), source))?;
    let mut invalid_crc = valid.clone();
    if let Some(last) = invalid_crc.last_mut() {
        *last ^= 1;
    }
    let mut future = valid.clone();
    future[8..12].copy_from_slice(&2_u32.to_le_bytes());
    let mut trailing = valid.clone();
    trailing.push(0);
    for bytes in [
        invalid_crc,
        future,
        trailing,
        valid[..valid.len() - 3].to_vec(),
    ] {
        std::fs::write(&corrupted, bytes)
            .map_err(|source| Error::io("write_archive", Some(corrupted.clone()), source))?;
        let target = dir.0.join("target");
        assert!(verify_archive(&corrupted, Limits::default()).is_err());
        assert!(restore_archive(&corrupted, &target, Options::default()).is_err());
        assert!(!target.exists());
    }
    let small = Limits {
        max_key_size: 2,
        ..Limits::default()
    };
    assert!(verify_archive(&archive, small).is_err());
    let small_options = Options {
        max_key_size: 2,
        ..Options::default()
    };
    let target = dir.0.join("target");
    assert!(restore_archive(&archive, &target, small_options).is_err());
    assert!(!target.exists());
    for entry in std::fs::read_dir(&dir.0)
        .map_err(|source| Error::io("test_read_dir", Some(dir.0.clone()), source))?
    {
        let entry = entry.map_err(|source| Error::io("test_read_dir_entry", None, source))?;
        assert!(!entry.file_name().to_string_lossy().starts_with(".forgedb-"));
    }
    Ok(())
}

#[test]
fn concurrent_export_never_overwrites_a_published_archive() -> Result<()> {
    let dir = Directory::new()?;
    let families = Arc::new(ColumnFamilies::open(
        dir.0.join("source"),
        Options::default(),
    )?);
    families.put(
        ColumnFamilyId::DEFAULT,
        b"key",
        b"value",
        WriteOptions::sync(),
    )?;
    let archive = dir.0.join("shared.fdbk");
    let barrier = Arc::new(Barrier::new(2));
    let mut workers = Vec::new();
    for _ in 0..2 {
        let families = Arc::clone(&families);
        let archive = archive.clone();
        let barrier = Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            export_archive(&families, archive)
        }));
    }
    let mut successes = 0;
    for worker in workers {
        let result = worker.join().map_err(|_| Error::InternalInvariant {
            invariant: "I-BACKUP-TEST",
            reason: "export worker panic".to_owned(),
        })?;
        if result.is_ok() {
            successes += 1;
        }
    }
    assert_eq!(successes, 1);
    assert_eq!(verify_archive(&archive, Limits::default())?.entries, 1);
    families.close()
}

#[test]
fn older_empty_snapshot_does_not_invalidate_later_archive_after_compaction() -> Result<()> {
    let dir = Directory::new()?;
    let families = ColumnFamilies::open(dir.0.join("source"), Options::default())?;
    let named = families.create("named")?;
    let default = ColumnFamilyId::DEFAULT;
    let empty = families.snapshot_all()?;
    for id in [default, named] {
        families.put(id, b"record", b"before", WriteOptions::sync())?;
        families.flush(id)?;
    }
    let snapshot = families.snapshot_all()?;
    for id in [default, named] {
        families.put(id, b"record", b"after", WriteOptions::sync())?;
        families.flush(id)?;
        families.compact_range(id, None, None)?;
        assert_eq!(empty.get(id, b"record")?, None);
        assert_eq!(snapshot.get(id, b"record")?, Some(b"before".to_vec()));
    }
    let archive = dir.0.join("snapshot.fdbk");
    let restored = dir.0.join("restored");
    let report = export_snapshot(&snapshot, &archive)?;
    assert_eq!(report.entries, 2);
    assert_eq!(verify_archive(&archive, Limits::default())?, report);
    assert_eq!(
        restore_archive(&archive, &restored, Options::default())?,
        report
    );
    let copy = ColumnFamilies::open(&restored, Options::default())?;
    for id in [default, named] {
        assert_eq!(copy.get(id, b"record")?, Some(b"before".to_vec()));
    }
    copy.close()?;
    drop(snapshot);
    drop(empty);
    families.close()
}
