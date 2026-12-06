//! Reproducible focused benchmark; uses public API shared with v1.5.0.
use forgedb::{
    Database, DatabaseId, Error, Options, ReadOptions, ResourceGovernor, ResourceLimits, Result,
    WriteOptions,
};
use std::sync::Arc;
use std::time::Instant;

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let mode = args.get(1).map_or("mutable", String::as_str);
    let rows = args
        .get(2)
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(20_000);
    let queries = args
        .get(3)
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(200);
    if rows == 0 || queries == 0 || !matches!(mode, "mutable" | "sst" | "txn") {
        return Err(Error::invalid_argument(
            "benchmark",
            "mode=mutable|sst|txn; nonzero rows and queries",
        ));
    }
    let path = std::env::temp_dir().join(format!("forgedb-scalability-{}", DatabaseId::random()));
    let governor = Arc::new(ResourceGovernor::new(ResourceLimits::default())?);
    let db = Database::open_with_resources(
        &path,
        Options {
            data_block_size: 4096,
            memtable_size: 64 * 1024 * 1024,
            ..Options::default()
        },
        Arc::clone(&governor),
    )?;
    let mut samples = Vec::new();
    if mode == "txn" {
        let mut tx = db.begin_transaction()?;
        for key in 0..rows {
            tx.put(key.to_be_bytes(), key.to_be_bytes())?;
        }
        for i in 0..queries {
            let key = i.wrapping_mul(2654435761) % rows;
            let start = Instant::now();
            let value = tx.get(key.to_be_bytes())?;
            samples.push(start.elapsed().as_nanos());
            if value.as_deref() != Some(key.to_be_bytes().as_slice()) {
                return Err(Error::corruption(
                    "benchmark",
                    "transaction result mismatch",
                ));
            }
        }
        tx.rollback()?;
    } else {
        for key in 0..rows {
            db.put(key.to_be_bytes(), [7; 256], WriteOptions::no_sync())?;
        }
        if mode == "sst" {
            db.flush()?;
        }
        let snapshot = db.snapshot()?;
        for i in 0..queries {
            let key = rows - 1 - (i.wrapping_mul(2654435761) % rows);
            let start = Instant::now();
            let range = key.to_be_bytes().to_vec()..=key.to_be_bytes().to_vec();
            let opts = ReadOptions::from_snapshot(&snapshot);
            let mut iterator = if i % 2 == 0 {
                db.scan(range, opts)?
            } else {
                db.scan_reverse(range, opts)?
            };
            let first = iterator.next().transpose()?;
            if first != Some((key.to_be_bytes().to_vec(), vec![7; 256]))
                || iterator.next().is_some()
            {
                return Err(Error::corruption("benchmark", "range result mismatch"));
            }
            samples.push(start.elapsed().as_nanos());
        }
    }
    samples.sort_unstable();
    let percentile = |p: usize| samples[(samples.len() - 1) * p / 100];
    println!(
        "mode={mode} rows={rows} queries={queries} p50_ns={} p95_ns={} p99_ns={} iterator_peak_bytes={}",
        percentile(50),
        percentile(95),
        percentile(99),
        governor.stats()?.iterators.peak
    );
    db.close()?;
    drop(db);
    std::fs::remove_dir_all(&path).map_err(|e| Error::io("bench_cleanup", Some(path), e))?;
    Ok(())
}
