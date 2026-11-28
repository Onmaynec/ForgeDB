use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use forgedb::{Database, Error, Options, ReadOptions, Result, TransactionState, WriteOptions};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(name: &str) -> Result<Self> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "forgedb-v101-{name}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&path)
            .map_err(|source| Error::io("create_test_directory", Some(path.clone()), source))?;
        Ok(Self(path))
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn small_memtable() -> Options {
    Options {
        memtable_size: 512,
        ..Options::default()
    }
}

#[test]
fn transaction_flushes_once_and_preserves_snapshot_and_durability() -> Result<()> {
    let directory = TestDirectory::new("transaction-retry")?;
    let options = small_memtable();
    let db = Database::open(&directory.0, options.clone())?;
    db.put(b"before", vec![7; 180], WriteOptions::sync())?;
    let snapshot = db.snapshot()?;
    let mut tx = db.begin_transaction()?;
    tx.put(b"after", vec![8; 180])?;
    tx.put(b"second", b"ok")?;
    assert_eq!(tx.get(b"after")?, Some(vec![8; 180]));
    assert_eq!(db.get(b"after")?, None);
    tx.commit(WriteOptions::sync())?;
    assert_eq!(tx.state(), TransactionState::Committed);
    assert!(!db.file_inventory()?.live_sst.is_empty());
    assert_eq!(db.get(b"before")?, Some(vec![7; 180]));
    assert_eq!(
        db.get_with_options(b"after", ReadOptions::from_snapshot(&snapshot))?,
        None
    );
    assert_eq!(db.get(b"after")?, Some(vec![8; 180]));
    db.close()?;
    drop(db);
    let reopened = Database::open(&directory.0, options)?;
    assert_eq!(reopened.get(b"before")?, Some(vec![7; 180]));
    assert_eq!(reopened.get(b"after")?, Some(vec![8; 180]));
    assert_eq!(reopened.get(b"second")?, Some(b"ok".to_vec()));
    reopened.close()
}

#[test]
fn oversized_or_conflicting_transaction_never_partially_applies() -> Result<()> {
    let directory = TestDirectory::new("transaction-failure")?;
    let options = small_memtable();
    let db = Database::open(&directory.0, options.clone())?;
    db.put(b"before", b"old", WriteOptions::sync())?;
    let mut tx = db.begin_transaction()?;
    tx.put(b"oversized", vec![1; 1024])?;
    tx.put(b"absent", b"never")?;
    assert!(matches!(
        tx.commit(WriteOptions::sync()),
        Err(Error::ResourceLimit {
            resource: "memtable_memory",
            ..
        })
    ));
    assert_eq!(tx.state(), TransactionState::Failed);
    assert_eq!(db.get(b"oversized")?, None);
    assert_eq!(db.get(b"absent")?, None);

    let mut conflict = db.begin_transaction()?;
    conflict.put(b"before", b"stale")?;
    conflict.put(b"absent", vec![2; 220])?;
    db.put(b"before", b"new", WriteOptions::sync())?;
    db.flush()?;
    assert!(matches!(
        conflict.commit(WriteOptions::sync()),
        Err(Error::Conflict { .. })
    ));
    assert_eq!(conflict.state(), TransactionState::Conflicted);
    assert_eq!(db.get(b"before")?, Some(b"new".to_vec()));
    assert_eq!(db.get(b"absent")?, None);
    db.close()?;
    drop(db);
    let reopened = Database::open(&directory.0, options)?;
    assert_eq!(reopened.get(b"before")?, Some(b"new".to_vec()));
    assert_eq!(reopened.get(b"absent")?, None);
    assert_eq!(reopened.get(b"oversized")?, None);
    reopened.close()
}

#[test]
fn concurrent_close_preserves_active_scan_and_excludes_reopen() -> Result<()> {
    let directory = TestDirectory::new("close-scan")?;
    let options = Options {
        data_block_size: 1024,
        table_cache_capacity: 1,
        ..Options::default()
    };
    let db = Arc::new(Database::open(&directory.0, options.clone())?);
    for i in 0..32_u8 {
        db.put([i], vec![i; 256], WriteOptions::sync())?;
    }
    db.flush()?;
    let mut iterator = db.scan(.., ReadOptions::default())?;
    assert_eq!(iterator.next().transpose()?, Some((vec![0], vec![0; 256])));

    let barrier = Arc::new(Barrier::new(3));
    let mut workers = Vec::new();
    for _ in 0..2 {
        let (db, barrier) = (Arc::clone(&db), Arc::clone(&barrier));
        workers.push(thread::spawn(move || {
            barrier.wait();
            db.close()
        }));
    }
    barrier.wait();
    for worker in workers {
        worker.join().map_err(|_| Error::InternalInvariant {
            invariant: "I-TEST-CLOSE",
            reason: "поток close завершился аварийно".to_owned(),
        })??;
    }
    assert!(matches!(db.get([0]), Err(Error::Closed)));
    assert!(matches!(
        db.put(b"new", b"value", WriteOptions::sync()),
        Err(Error::Closed)
    ));
    assert!(matches!(
        Database::open(&directory.0, options.clone()),
        Err(Error::Busy { .. })
    ));
    drop(db);
    for i in 1..32_u8 {
        assert_eq!(iterator.next().transpose()?, Some((vec![i], vec![i; 256])));
    }
    assert!(iterator.next().is_none());
    let reopened = Database::open(&directory.0, options)?;
    assert_eq!(reopened.get([31])?, Some(vec![31; 256]));
    reopened.close()
}

#[test]
fn abandoned_iterator_holds_lock_until_drop() -> Result<()> {
    let directory = TestDirectory::new("drop-scan")?;
    let db = Database::open(&directory.0, Options::default())?;
    db.put(b"key", b"value", WriteOptions::sync())?;
    db.flush()?;
    let iterator = db.scan(.., ReadOptions::default())?;
    drop(db);
    assert!(matches!(
        Database::open(&directory.0, Options::default()),
        Err(Error::Busy { .. })
    ));
    drop(iterator);
    let reopened = Database::open(&directory.0, Options::default())?;
    assert_eq!(reopened.get(b"key")?, Some(b"value".to_vec()));
    reopened.close()
}
