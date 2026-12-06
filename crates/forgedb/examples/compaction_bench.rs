//! Identical bounded-compaction workload for baseline and current versions.
use forgedb::{Database, DatabaseId, Options, Result, VerifyOptions, WriteOptions};
use std::time::Instant;

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let budget = args
        .get(1)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(4096);
    let rounds = args
        .get(2)
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(80);
    let path =
        std::env::temp_dir().join(format!("forgedb-compaction-bench-{}", DatabaseId::random()));
    let options = Options {
        target_sst_size: 4096,
        max_compaction_bytes: budget,
        l0_compaction_trigger: 2,
        l0_slowdown_trigger: 2,
        l0_stop_trigger: 2,
        ..Options::default()
    };
    let db = Database::open(&path, options.clone())?;
    let mut samples = Vec::new();
    let mut error = None;
    for revision in 0..rounds {
        let start = Instant::now();
        if let Err(failure) = db
            .put(
                b"same",
                vec![(revision % 251) as u8; 3000],
                WriteOptions::no_sync(),
            )
            .and_then(|()| db.flush())
        {
            error = Some(failure);
            break;
        }
        samples.push(start.elapsed().as_nanos());
    }
    let progressed = samples.len();
    let expected = db.get(b"same")?;
    db.verify(VerifyOptions::deep())?;
    db.close()?;
    drop(db);
    let db = Database::open(&path, options)?;
    let start = Instant::now();
    assert_eq!(db.get(b"same")?, expected);
    let engine_cold_ns = start.elapsed().as_nanos();
    let start = Instant::now();
    assert_eq!(db.get(b"same")?, expected);
    let warm_ns = start.elapsed().as_nanos();
    db.close()?;
    drop(db);
    samples.sort_unstable();
    let p = |p: usize| {
        samples
            .get(samples.len().saturating_sub(1) * p / 100)
            .copied()
            .unwrap_or(0)
    };
    println!(
        "budget_bytes={budget} requested={rounds} completed={progressed} p95_ns={} p99_ns={} engine_cold_ns={engine_cold_ns} warm_ns={warm_ns}",
        p(95),
        p(99)
    );
    if let Some(error) = error {
        println!("maintenance_error={error}");
    }
    std::fs::remove_dir_all(&path)
        .map_err(|e| forgedb::Error::io("bench_cleanup", Some(path), e))?;
    Ok(())
}
