use std::path::PathBuf;
use std::sync::{Arc, Barrier};

use forgedb::{ColumnFamilies, ColumnFamilyId, DatabaseId, Error, Options, Result, WriteOptions};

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
    assert!(matches!(families.drop_family(named), Err(Error::Busy { .. })));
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
