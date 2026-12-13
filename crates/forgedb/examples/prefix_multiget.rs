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
    db.put(b"\xff\x00", b"first", WriteOptions::sync())?;
    db.put(b"\xff\x01", b"second", WriteOptions::sync())?;
    db.put(b"\x01", b"outside", WriteOptions::sync())?;

    // An all-FF binary prefix has no finite lexicographic upper bound.
    let rows = db
        .scan_prefix(b"\xff", ReadOptions::default())?
        .collect::<forgedb::Result<Vec<_>>>()?;
    assert_eq!(
        rows,
        vec![
            (b"\xff\x00".to_vec(), b"first".to_vec()),
            (b"\xff\x01".to_vec(), b"second".to_vec()),
        ]
    );
    for (key, value) in rows {
        println!("prefix: {key:02x?} = {}", String::from_utf8_lossy(&value));
    }

    // Request order, duplicates and missing keys are preserved.
    let keys: [&[u8]; 4] = [b"\xff\x01", b"missing", b"\xff\x00", b"\xff\x01"];
    let values = db.multi_get(&keys, ReadOptions::default())?;
    assert_eq!(
        values,
        vec![
            Some(b"second".to_vec()),
            None,
            Some(b"first".to_vec()),
            Some(b"second".to_vec()),
        ]
    );
    for value in values {
        match value {
            Some(bytes) => println!("multi_get: {}", String::from_utf8_lossy(&bytes)),
            None => println!("multi_get: <missing>"),
        }
    }
    db.close()?;
    Ok(())
}
