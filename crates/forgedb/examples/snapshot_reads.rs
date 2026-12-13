use std::fs;
use std::path::PathBuf;

use forgedb::{Database, DatabaseId, Options, ReadOptions, WriteOptions};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("forgedb-example-{}", DatabaseId::random()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new()?;
    let db = Database::open(root.0.join("db"), Options::default())?;
    db.put(b"order", b"pending", WriteOptions::sync())?;
    let snapshot = db.snapshot()?;
    db.put(b"order", b"paid", WriteOptions::sync())?;

    let old = db.get_with_options(b"order", ReadOptions::from_snapshot(&snapshot))?;
    let latest = db.get(b"order")?;
    assert_eq!(old.as_deref(), Some(b"pending".as_slice()));
    assert_eq!(latest.as_deref(), Some(b"paid".as_slice()));
    println!("snapshot: pending");
    println!("latest: paid");

    drop(snapshot);
    db.close()?;
    Ok(())
}
