// Общий benchmark source для baseline и текущего движка.
// Cargo feature "background" существует только в локальном benchmark harness.
use forgedb::{Database, Error, Options, Result, VerifyOptions, WriteOptions};
use std::time::Instant;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or_else(|| Error::invalid_argument("path", "нужен каталог"))?;
    let writes: usize = args.next().ok_or_else(|| Error::invalid_argument("writes", "нужно число"))?
        .parse().map_err(|_| Error::invalid_argument("writes", "нужно целое число"))?;
    if writes == 0 {
        return Err(Error::invalid_argument("writes", "число должно быть положительным"));
    }
    let sync = args.next().as_deref() == Some("sync");
    let options = Options {
        memtable_size: 64 * 1024,
        wal_file_size: 48 * 1024,
        target_sst_size: 64 * 1024,
        data_block_size: 4096,
        l0_compaction_trigger: 3,
        l0_slowdown_trigger: 6,
        l0_stop_trigger: 8,
        max_compaction_bytes: 32 * 1024 * 1024,
        ..Options::default()
    };
    #[cfg(feature = "background")]
    let db = Database::open_background(&path, options, forgedb::BackgroundOptions::default())?;
    #[cfg(not(feature = "background"))]
    let db = Database::open(&path, options)?;
    let durability = if sync { WriteOptions::sync() } else { WriteOptions::no_sync() };
    let begin = Instant::now();
    let mut measurements = Vec::with_capacity(writes);
    for i in 0..writes {
        let key = format!("key-{:05}", i % 1024);
        let value = vec![(i % 251) as u8; 512];
        let start = Instant::now();
        db.put(key, value, durability)?;
        measurements.push(start.elapsed().as_nanos());
    }
    let admission = begin.elapsed();
    db.flush()?;
    let durable = begin.elapsed();
    db.verify(VerifyOptions::deep())?;
    for key in 0..writes.min(1024) {
        let last = key + ((writes - 1 - key) / 1024) * 1024;
        if db.get(format!("key-{key:05}"))? != Some(vec![(last % 251) as u8; 512]) {
            return Err(Error::corruption("background benchmark", "неверный итоговый ключ"));
        }
    }
    #[cfg(feature = "background")]
    let (flushes, compactions, stalls, peak) = db.background_stats()
        .map(|s| (s.completed_flushes,s.completed_compactions,s.write_stalls,s.peak_merge_bytes))
        .unwrap_or_default();
    #[cfg(not(feature = "background"))]
    let (flushes, compactions, stalls, peak) = (0_u64, 0_u64, 0_u64, 0_u64);
    db.close()?;
    measurements.sort_unstable();
    let pct = |p: usize| measurements[(writes - 1) * p / 100];
    println!("{{\"writes\":{writes},\"sync\":{sync},\"p50_ns\":{},\"p95_ns\":{},\"p99_ns\":{},\"write_ms\":{:.3},\"with_flush_ms\":{:.3},\"ops_per_sec\":{:.2},\"background_flushes\":{flushes},\"background_compactions\":{compactions},\"write_stalls\":{stalls},\"peak_merge_bytes\":{peak}}}",
        pct(50), pct(95), pct(99), admission.as_secs_f64()*1000., durable.as_secs_f64()*1000.,
        writes as f64 / admission.as_secs_f64().max(f64::EPSILON));
    Ok(())
}
