//! Bounded, deterministic churn workload. Dedicated scratch directory; never opens existing data.
use forgedb::{
    Database, DatabaseId, Error, Options, ReadOptions, Result, VerifyOptions, WriteBatch,
    WriteOptions,
};
use std::io::Write;
use std::time::{Duration, Instant};

// Fixed-size logarithmic histogram. Upper bucket bounds conservatively
// approximate nearest-rank percentiles across *every* batch (<= 6.25% error).
struct Histogram {
    bins: [u64; 1024],
    total: u64,
}

impl Histogram {
    fn new() -> Self {
        Self {
            bins: [0; 1024],
            total: 0,
        }
    }

    fn record(&mut self, ns: u128) {
        let value = u64::try_from(ns).unwrap_or(u64::MAX).max(1);
        let exp = 63 - value.leading_zeros();
        let shift = exp.saturating_sub(4);
        let sub = (value >> shift) - (1 << exp.min(4));
        self.bins[(exp as usize) * 16 + sub as usize] += 1;
        self.total += 1;
    }

    fn percentile(&self, p: u64) -> u64 {
        let rank = self.total.saturating_mul(p).div_ceil(100).max(1);
        let mut count = 0;
        for (i, n) in self.bins.iter().enumerate() {
            count += n;
            if count >= rank {
                let exp = (i / 16) as u32;
                let shift = exp.saturating_sub(4);
                return ((1u64 << exp.min(4)) + (i % 16) as u64) << shift | ((1u64 << shift) - 1);
            }
        }
        0
    }
}

fn handshake(marker: &str) -> Result<()> {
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
    let initial_stats = db.maintenance_stats()?;
    let monitored = args
        .get(6)
        .is_some_and(|v| v == "monitored" || v == "verified-cold");
    let verified_cold = args.get(6).is_some_and(|v| v == "verified-cold");
    let started = Instant::now();
    let mut revision = 0u64;
    let mut samples = Histogram::new();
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
        let base = revision
            .wrapping_mul(width)
            .wrapping_add(revision / rows.div_ceil(width))
            % rows;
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
        if revision % 256 == 255 {
            db.flush()?;
        }
        samples.record(start.elapsed().as_nanos());
        revision = revision.saturating_add(1);
        deleted_previous = removed;
    }
    let churn_elapsed_ms = started.elapsed().as_millis();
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
    let width = rows
        .min(64)
        .min((8 * 1024 * 1024 / value_bytes).max(1) as u64);
    if verified_cold && width < 2 {
        return Err(Error::invalid_argument(
            "benchmark",
            "verified cold needs a live key",
        ));
    }
    let probe_count = if width > 1 { (width - 1).min(3) } else { 1 };
    let mut cold_samples = Vec::new();
    let mut warm_samples = Vec::new();
    for index in 0..probe_count {
        let db = Database::open(&path, read_options.clone())?;
        let key = if width > 1 {
            deleted_previous.wrapping_add(index + 1) % rows
        } else {
            deleted_previous
        };
        let expected = if width > 1 {
            Some(vec![((revision - 1) % 251) as u8; value_bytes])
        } else {
            None
        };
        if verified_cold {
            handshake(&format!("COLD_READY={}", path.display()))?;
        }
        let first = Instant::now();
        let actual = db.get(key.to_be_bytes())?;
        let cold_ns = first.elapsed().as_nanos();
        if actual != expected {
            return Err(Error::corruption(
                "benchmark",
                "cold live-key read mismatch",
            ));
        }
        let warm = Instant::now();
        let actual = db.get_with_options(key.to_be_bytes(), ReadOptions::default())?;
        let warm_ns = warm.elapsed().as_nanos();
        if actual != expected || db.get(deleted_previous.to_be_bytes())?.is_some() {
            return Err(Error::corruption(
                "benchmark",
                "warm read or tombstone mismatch",
            ));
        }
        println!("probe={index} cold_probe_ns={cold_ns} warm_probe_ns={warm_ns}");
        cold_samples.push(cold_ns);
        warm_samples.push(warm_ns);
        db.close()?;
        drop(db);
    }
    cold_samples.sort_unstable();
    warm_samples.sort_unstable();
    let engine_cold_ns = cold_samples[cold_samples.len() / 2];
    let warm_ns = warm_samples[warm_samples.len() / 2];
    let logical = live_rows.saturating_mul(8 + value_bytes as u64).max(1);
    let payload = stats
        .committed_payload_bytes
        .saturating_sub(initial_stats.committed_payload_bytes)
        .max(1);
    let flush = stats
        .flush_output_bytes
        .saturating_sub(initial_stats.flush_output_bytes);
    let merge_in = stats
        .compaction_input_bytes
        .saturating_sub(initial_stats.compaction_input_bytes);
    let merge_out = stats
        .compaction_output_bytes
        .saturating_sub(initial_stats.compaction_output_bytes);
    let verify = stats
        .replacement_verify_bytes
        .saturating_sub(initial_stats.replacement_verify_bytes);
    let fingerprint = stats
        .retirement_fingerprint_bytes
        .saturating_sub(initial_stats.retirement_fingerprint_bytes);
    println!(
        "rows={rows} value_bytes={value_bytes} seconds={seconds} operations={operations} churn_elapsed_ms={churn_elapsed_ms} batch_samples={} cold_probes={probe_count} p95_batch_ns={} p99_batch_ns={} engine_cold_ns={engine_cold_ns} warm_ns={warm_ns}",
        samples.total,
        samples.percentile(95),
        samples.percentile(99)
    );
    println!(
        "churn_payload_bytes={payload} churn_flush_output_bytes={flush} churn_compaction_input_bytes={merge_in} churn_compaction_output_bytes={merge_out} churn_replacement_verify_bytes={verify} churn_retirement_fingerprint_bytes={fingerprint} committed_payload_bytes={} flush_output_bytes={} compaction_input_bytes={} compaction_output_bytes={} promoted_bytes={} replacement_verify_bytes={} retirement_fingerprint_bytes={} live_sst_bytes={} sst_write_amp={:.4} merge_read_amp={:.4} live_sst_space_amp={:.4}",
        stats.committed_payload_bytes,
        stats.flush_output_bytes,
        stats.compaction_input_bytes,
        stats.compaction_output_bytes,
        stats.promoted_bytes,
        stats.replacement_verify_bytes,
        stats.retirement_fingerprint_bytes,
        stats.live_sst_bytes,
        flush.saturating_add(merge_out) as f64 / payload as f64,
        merge_in.saturating_add(fingerprint).saturating_add(verify) as f64 / payload as f64,
        stats.live_sst_bytes as f64 / logical as f64
    );
    if monitored {
        handshake("RSS_READY")?;
    }
    std::fs::remove_dir_all(&path).map_err(|e| Error::io("bench_cleanup", Some(path), e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn histogram_tracks_all_samples_with_conservative_percentiles() {
        let mut h = Histogram::new();
        for n in 1..=10_000 {
            h.record(n);
        }
        assert_eq!(h.total, 10_000);
        assert!((9500..=10094).contains(&h.percentile(95)));
        assert!((9900..=10519).contains(&h.percentile(99)));
        h.record(u128::MAX);
        assert_eq!(h.percentile(100), u64::MAX);
    }
}
