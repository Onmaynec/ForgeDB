//! Bounded, deterministic churn workload. Dedicated scratch directory; never opens existing data.
use forgedb::{
    Database, DatabaseId, Error, Options, ReadOptions, Result, VerifyOptions, WriteBatch,
    WriteOptions,
};
use std::time::{Duration, Instant};

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let rows = args
        .get(1)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(4096);
    let value_bytes = args
        .get(2)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1024);
    let seconds = args.get(3).and_then(|v| v.parse::<u64>().ok()).unwrap_or(3);
    if rows == 0 || value_bytes == 0 || value_bytes > 1024 * 1024 || seconds == 0 {
        return Err(Error::invalid_argument(
            "churn benchmark",
            "positive rows, 1..=1048576 value bytes, positive duration",
        ));
    }
    let root = args
        .get(4)
        .map_or_else(std::env::temp_dir, std::path::PathBuf::from);
    let durability = args.get(5).map(String::as_str).unwrap_or("no-sync");
    let write_options = match durability {
        "sync" => WriteOptions::sync(),
        "no-sync" => WriteOptions::no_sync(),
        _ => {
            return Err(Error::invalid_argument(
                "durability",
                "expected sync or no-sync",
            ));
        }
    };
    let path = root.join(format!("forgedb-churn-{}", DatabaseId::random()));
    let options = Options {
        error_if_exists: true,
        memtable_size: 16 * 1024 * 1024,
        target_sst_size: 8 * 1024 * 1024,
        max_value_size: 1024 * 1024,
        max_batch_size: 16 * 1024 * 1024,
        ..Options::default()
    };
    let db = Database::open(&path, options.clone())?;
    // Bulk loader bounds intermediate batches; this is not one giant transaction.
    let initial = vec![0u8; value_bytes];
    db.bulk_load(
        (0..rows).map(|key| (key.to_be_bytes(), initial.as_slice())),
        write_options,
    )?;
    db.flush()?;
    let started = Instant::now();
    let mut revision = 0u64;
    let mut samples = Vec::with_capacity(4096);
    let mut live_rows = rows;
    let mut operations = 0u64;
    let mut deleted_previous = 0u64;
    while revision == 0 || started.elapsed() < Duration::from_secs(seconds) {
        let start = Instant::now();
        let mut batch = WriteBatch::new();
        // Non-overlapping deterministic windows. Each round overwrites every
        // key in its window; one tombstone at the start is checked immediately.
        let width = rows
            .min(64)
            .min((8 * 1024 * 1024 / value_bytes).max(1) as u64);
        let base = revision.wrapping_mul(width) % rows;
        let removed = base;
        let value = vec![(revision % 251) as u8; value_bytes];
        for i in 0..width {
            let key = base.wrapping_add(i) % rows;
            if key == removed {
                batch.delete(key.to_be_bytes())?;
            } else {
                batch.put(key.to_be_bytes(), &value)?;
            }
        }
        // Count logical live rows accurately by observing the previous state.
        let mut previously_present = 0;
        for i in 0..width {
            if db
                .get(base.wrapping_add(i).wrapping_rem(rows).to_be_bytes())?
                .is_some()
            {
                previously_present += 1;
            }
        }
        live_rows = live_rows - previously_present + width - 1;
        db.write(batch, write_options)?;
        if db.get(removed.to_be_bytes())?.is_some() {
            return Err(Error::corruption("benchmark", "deleted row visible"));
        }
        if width > 1 {
            let key = removed.wrapping_add(1) % rows;
            if db.get(key.to_be_bytes())? != Some(value) {
                return Err(Error::corruption("benchmark", "overwritten row mismatch"));
            }
        }
        operations = operations.saturating_add(width);
        let sample = start.elapsed().as_nanos();
        if samples.len() < 4096 {
            samples.push(sample);
        } else {
            samples[(revision % 4096) as usize] = sample;
        }
        if revision % 256 == 255 {
            db.flush()?;
        }
        revision = revision.saturating_add(1);
        deleted_previous = removed;
    }
    db.flush()?;
    db.verify(VerifyOptions::deep())?;
    let stats = db.maintenance_stats()?;
    db.close()?;
    drop(db);
    let read_options = Options {
        read_only: true,
        create_if_missing: false,
        error_if_exists: false,
        ..options
    };
    let db = Database::open(&path, read_options)?;
    let first = Instant::now();
    assert_eq!(db.get(deleted_previous.to_be_bytes())?, None);
    let engine_cold_ns = first.elapsed().as_nanos();
    let warm = Instant::now();
    assert_eq!(
        db.get_with_options(deleted_previous.to_be_bytes(), ReadOptions::default())?,
        None
    );
    let warm_ns = warm.elapsed().as_nanos();
    db.close()?;
    drop(db);
    samples.sort_unstable();
    let p = |p: usize| samples[(samples.len() - 1) * p / 100];
    let logical = live_rows.saturating_mul(8 + value_bytes as u64).max(1);
    let payload = stats.committed_payload_bytes.max(1);
    println!(
        "rows={rows} value_bytes={value_bytes} seconds={seconds} operations={operations} p95_batch_ns={} p99_batch_ns={} engine_cold_ns={engine_cold_ns} warm_ns={warm_ns}",
        p(95),
        p(99)
    );
    println!(
        "committed_payload_bytes={payload} flush_output_bytes={} compaction_input_bytes={} compaction_output_bytes={} promoted_bytes={} replacement_verify_bytes={} retirement_fingerprint_bytes={} live_sst_bytes={} sst_write_amp={:.4} merge_read_amp={:.4} live_sst_space_amp={:.4}",
        stats.flush_output_bytes,
        stats.compaction_input_bytes,
        stats.compaction_output_bytes,
        stats.promoted_bytes,
        stats.replacement_verify_bytes,
        stats.retirement_fingerprint_bytes,
        stats.live_sst_bytes,
        (stats
            .flush_output_bytes
            .saturating_add(stats.compaction_output_bytes)) as f64
            / payload as f64,
        (stats
            .compaction_input_bytes
            .saturating_add(stats.retirement_fingerprint_bytes)
            .saturating_add(stats.replacement_verify_bytes)) as f64
            / payload as f64,
        stats.live_sst_bytes as f64 / logical as f64
    );
    std::fs::remove_dir_all(&path).map_err(|e| Error::io("bench_cleanup", Some(path), e))?;
    Ok(())
}
