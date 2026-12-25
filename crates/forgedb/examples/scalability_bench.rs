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
            | "range"
            | "sst_range"
            | "write"
    );
    if rows == 0 || queries == 0 || !supported {
        return Err(Error::invalid_argument(
            "benchmark",
            "unsupported mode or zero rows/queries",
        ));
    }

    let root = args
        .get(5)
        .map_or_else(std::env::temp_dir, std::path::PathBuf::from);
    let path = root.join(format!("forgedb-scalability-{}", DatabaseId::random()));
    let verified_cold = args.get(6).is_some_and(|arg| arg == "verified-cold");
    if verified_cold && !matches!(mode, "sst_scan" | "sst_reverse") {
        return Err(Error::invalid_argument(
            "benchmark",
            "verified cold requires an SST full scan",
        ));
    }
    let governor = Arc::new(ResourceGovernor::new(ResourceLimits::default())?);
    let options = Options {
        data_block_size: 4096,
        memtable_size: 64 * 1024 * 1024,
        ..Options::default()
    };
    let mut db = Database::open_with_resources(&path, options.clone(), Arc::clone(&governor))?;
    let mut samples = Vec::new();
    let mut setup_samples = Vec::new();
    let mut warm_scan = None;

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
            if mode == "write" {
                let start = Instant::now();
                db.put(key.to_be_bytes(), VALUE, WriteOptions::no_sync())?;
                samples.push(start.elapsed().as_nanos());
            } else {
                db.put(key.to_be_bytes(), VALUE, WriteOptions::no_sync())?;
            }
        }

        let sst_mode = matches!(
            mode,
            "sst" | "sst_get" | "sst_multi" | "sst_scan" | "sst_reverse" | "sst_range"
        );
        if sst_mode {
            db.flush()?;
        }
        if verified_cold {
            db.close()?;
            drop(db);
            db = Database::open_with_resources(&path, options, Arc::clone(&governor))?;
            benchmark_handshake(&format!("COLD_READY={}", path.display()))?;
        }
        let snapshot = db.snapshot()?;
        let read_options = ReadOptions::from_snapshot(&snapshot);

        match mode {
            "write" => {
                // NoSync write timings; correctness verification is untimed.
                for key in 0..rows {
                    if !expected_value(
                        db.get_with_options(key.to_be_bytes(), read_options.clone())?,
                    ) {
                        return Err(Error::corruption(
                            "benchmark",
                            "write verification mismatch",
                        ));
                    }
                }
            }
            "range" | "sst_range" => {
                const WIDTH: u32 = 32;
                let width = WIDTH.min(rows);
                for i in 0..queries {
                    let lower = i.wrapping_mul(2654435761) % (rows - width + 1);
                    let upper = lower + width - 1;
                    let range = lower.to_be_bytes().to_vec()..=upper.to_be_bytes().to_vec();
                    let reverse = i % 2 != 0;
                    let start = Instant::now();
                    let iterator = if reverse {
                        db.scan_reverse(range, read_options.clone())?
                    } else {
                        db.scan(range, read_options.clone())?
                    };
                    setup_samples.push(start.elapsed().as_nanos());
                    let mut count = 0u32;
                    for row in iterator {
                        let (key, value) = row?;
                        let expected = if reverse {
                            upper.saturating_sub(count)
                        } else {
                            lower.saturating_add(count)
                        };
                        if count >= width
                            || key.as_slice() != expected.to_be_bytes()
                            || value != VALUE
                        {
                            return Err(Error::corruption(
                                "benchmark",
                                "bounded scan result mismatch",
                            ));
                        }
                        count += 1;
                    }
                    if count != width {
                        return Err(Error::corruption(
                            "benchmark",
                            "bounded scan count mismatch",
                        ));
                    }
                    samples.push(start.elapsed().as_nanos());
                }
            }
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
                for pass in 0..2 {
                    let start = Instant::now();
                    let iterator = if reverse {
                        db.scan_reverse(.., read_options.clone())?
                    } else {
                        db.scan(.., read_options.clone())?
                    };
                    let setup = start.elapsed().as_nanos();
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
                            expected.saturating_sub(1)
                        } else {
                            expected.saturating_add(1)
                        };
                    }
                    if count != rows {
                        return Err(Error::corruption(
                            "benchmark",
                            "full scan row count mismatch",
                        ));
                    }
                    let elapsed = start.elapsed().as_nanos();
                    if pass == 0 {
                        setup_samples.push(setup);
                        samples.push(elapsed);
                    } else {
                        warm_scan = Some((setup, elapsed));
                    }
                }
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
                    setup_samples.push(start.elapsed().as_nanos());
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
    if !setup_samples.is_empty() {
        setup_samples.sort_unstable();
        let setup_p = |p: usize| setup_samples[(setup_samples.len() - 1) * p / 100];
        println!(
            "setup_p50_ns={} setup_p95_ns={} setup_p99_ns={}",
            setup_p(50),
            setup_p(95),
            setup_p(99)
        );
    }
    if let Some((setup, elapsed)) = warm_scan {
        println!(
            "warm_setup_ns={setup} warm_scan_ns={elapsed} warm_iteration_ns={}",
            elapsed.saturating_sub(setup)
        );
    }
    if args.get(4).is_some_and(|arg| arg == "rss-handshake") {
        benchmark_handshake("RSS_READY")?;
    }
    db.close()?;
    drop(db);
    std::fs::remove_dir_all(&path).map_err(|e| Error::io("bench_cleanup", Some(path), e))?;
    Ok(())
}

fn benchmark_handshake(marker: &str) -> Result<()> {
    use std::io::Write;
    println!("{marker}");
    std::io::stdout()
        .flush()
        .map_err(|e| Error::io("bench_stdout", None, e))?;
    let mut reply = String::new();
    std::io::stdin()
        .read_line(&mut reply)
        .map_err(|e| Error::io("bench_stdin", None, e))?;
    if reply.trim() != "go" {
        return Err(Error::invalid_argument(
            "benchmark",
            "monitor handshake missing",
        ));
    }
    Ok(())
}
