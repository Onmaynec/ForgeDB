//! Воспроизводимая проверка и измерение capture/export/verify/restore.

use std::path::PathBuf;
use std::time::Instant;

use forgedb::{
    ColumnFamilies, ColumnFamilyId, DatabaseId, Error, Limits, Options, Result, WriteOptions,
    export_snapshot, restore_archive, verify_archive,
};

struct Directory(PathBuf);

impl Directory {
    fn new() -> Result<Self> {
        let path =
            std::env::temp_dir().join(format!("forgedb-backup-bench-{}", DatabaseId::random()));
        std::fs::create_dir(&path).map_err(|source| {
            Error::io("create_benchmark_directory", Some(path.clone()), source)
        })?;
        Ok(Self(path))
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn main() -> Result<()> {
    let count = std::env::args()
        .nth(1)
        .map_or(Ok(1024_u32), |raw| raw.parse::<u32>())
        .map_err(|_| Error::invalid_argument("keys", "ожидается целое число"))?;
    if !(1..=100_000).contains(&count) {
        return Err(Error::invalid_argument("keys", "допустимо 1..=100000"));
    }
    let dir = Directory::new()?;
    let families = ColumnFamilies::open(dir.0.join("source"), Options::default())?;
    let named = families.create("named")?;
    for id in [ColumnFamilyId::DEFAULT, named] {
        for key in 0..count {
            families.put(id, key.to_be_bytes(), [7; 256], WriteOptions::no_sync())?;
        }
        families.flush(id)?;
    }
    let start = Instant::now();
    let snapshot = families.snapshot_all()?;
    let capture = start.elapsed();
    let start = Instant::now();
    let archive = dir.0.join("backup.fdbk");
    let report = export_snapshot(&snapshot, &archive)?;
    let export = start.elapsed();
    drop(snapshot);
    let start = Instant::now();
    let checked = verify_archive(&archive, Limits::default())?;
    let verify = start.elapsed();
    let start = Instant::now();
    let restored = restore_archive(&archive, dir.0.join("restored"), Options::default())?;
    let restore = start.elapsed();
    if report != checked || report != restored || report.entries != u64::from(count) * 2 {
        return Err(Error::corruption("benchmark", "отчёты не совпадают"));
    }
    println!(
        "families={} entries={} value_bytes={} capture_us={} export_ms={} verify_ms={} restore_ms={}",
        report.families,
        report.entries,
        report.value_bytes,
        capture.as_micros(),
        export.as_millis(),
        verify.as_millis(),
        restore.as_millis()
    );
    families.close()
}
