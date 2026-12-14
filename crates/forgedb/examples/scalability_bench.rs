//! Reproducible read-path benchmark for mutable, SSTable and transaction paths.
use forgedb::{
    Database, DatabaseId, Error, Options, ReadOptions, ResourceGovernor, ResourceLimits, Result,
    WriteOptions,
};
use std::sync::Arc;
use std::time::Instant;

const MULTI_GET_BATCH: u32 = 64;
const VALUE: [u8; 256] = [7; 256];

fn expected_value(value: Option<Vec<u8>>) -> bool {
    value.as_deref() == Some(VALUE.as_slice())
}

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
    let supported = matches!(
        mode,
        "mutable"
            | "sst"
            | "txn"
            | "get"
            | "sst_get"
            | "multi"
            | "sst_multi"
            | "scan"
            | "reverse"
            | "sst_scan"
            | "sst_reverse"
    );
    if rows == 0 || queries == 0 || !supported {
        return Err(Error::invalid_argument(
            "benchmark",
            "unsupported mode or zero rows/queries",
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
            db.put(key.to_be_bytes(), VALUE, WriteOptions::no_sync())?;
        }

        let sst_mode = matches!(
            mode,
            "sst" | "sst_get" | "sst_multi" | "sst_scan" | "sst_reverse"
        );
        if sst_mode {
            db.flush()?;
        }
        let snapshot = db.snapshot()?;
        let read_options = ReadOptions::from_snapshot(&snapshot);

        match mode {
            "get" | "sst_get" => {
                for i in 0..queries {
                    let key = rows - 1 - (i.wrapping_mul(2654435761) % rows);
                    let start = Instant::now();
                    let value = db.get_with_options(key.to_be_bytes(), read_options.clone())?;
                    samples.push(start.elapsed().as_nanos());
                    if !expected_value(value) {
                        return Err(Error::corruption("benchmark", "point GET mismatch"));
                    }
                }
            }
            "multi" | "sst_multi" => {
                for i in 0..queries {
                    let keys: Vec<[u8; 4]> = (0..MULTI_GET_BATCH)
                        .map(|offset| {
                            (i.wrapping_mul(MULTI_GET_BATCH)
                                .wrapping_add(offset)
                                .wrapping_mul(2654435761)
                                % rows)
                                .to_be_bytes()
                        })
                        .collect();
                    let start = Instant::now();
                    let values = db.multi_get(&keys, read_options.clone())?;
                    samples.push(start.elapsed().as_nanos());
                    if values.len() != keys.len()
                        || values.into_iter().any(|value| !expected_value(value))
                    {
                        return Err(Error::corruption("benchmark", "MultiGet result mismatch"));
                    }
                }
            }
            "scan" | "reverse" | "sst_scan" | "sst_reverse" => {
                let reverse = matches!(mode, "reverse" | "sst_reverse");
                let start = Instant::now();
                let iterator = if reverse {
                    db.scan_reverse(.., read_options)?
                } else {
                    db.scan(.., read_options)?
                };
                let mut expected = if reverse { rows - 1 } else { 0 };
                let mut count = 0u32;
                for item in iterator {
                    let (key, value) = item?;
                    if key.as_slice() != expected.to_be_bytes().as_slice() || value != VALUE {
                        return Err(Error::corruption(
                            "benchmark",
                            "full scan ordering or value mismatch",
                        ));
                    }
                    count += 1;
                    expected = if reverse {
                        expected.checked_sub(1).unwrap_or(u32::MAX)
                    } else {
                        expected.checked_add(1).unwrap_or(u32::MAX)
                    };
                }
                if count != rows {
                    return Err(Error::corruption(
                        "benchmark",
                        "full scan row count mismatch",
                    ));
                }
                samples.push(start.elapsed().as_nanos());
            }
            _ => {
                // Keep the original point-range scan microbenchmark as a baseline.
                for i in 0..queries {
                    let key = rows - 1 - (i.wrapping_mul(2654435761) % rows);
                    let start = Instant::now();
                    let range = key.to_be_bytes().to_vec()..=key.to_be_bytes().to_vec();
                    let opts = read_options.clone();
                    let mut iterator = if i % 2 == 0 {
                        db.scan(range, opts)?
                    } else {
                        db.scan_reverse(range, opts)?
                    };
                    let first = iterator.next().transpose()?;
                    if first != Some((key.to_be_bytes().to_vec(), VALUE.to_vec()))
                        || iterator.next().is_some()
                    {
                        return Err(Error::corruption("benchmark", "point-range scan mismatch"));
                    }
                    samples.push(start.elapsed().as_nanos());
                }
            }
        }
    }

    if samples.is_empty() {
        return Err(Error::corruption(
            "benchmark",
            "no timing samples were recorded",
        ));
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
