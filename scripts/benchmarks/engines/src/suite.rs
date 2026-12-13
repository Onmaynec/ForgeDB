//! Fixed-size workloads. Keep the stream and histogram in sync with native.cpp.
use super::*;
use forgedb::{ColumnFamilies, Database, Options, WriteOptions};
use std::io::{self, Write};

fn record(i: usize, rev: u64) -> [u8; 1016] {
    let mut v = [0x5a; 1016];
    v[..8].copy_from_slice(&key(i));
    v[8..16].copy_from_slice(&rev.to_be_bytes());
    v
}
fn validate(i: usize, k: &[u8], v: &[u8]) -> Result<u64> {
    if k != key(i) || v.len() != 1016 || v[..8] != k[..] || v[16..].iter().any(|b| *b != 0x5a) {
        return Err(format!("invalid row {i}").into());
    }
    Ok(u64::from_be_bytes(v[8..16].try_into()?))
}
trait Lab: Sync {
    fn load(&self, first: usize, n: usize) -> Result<()>;
    fn read(&self, i: usize) -> Result<u64>;
    fn borrowed(&self, _: usize) -> Result<u64> {
        Err("borrowed requires ForgeDB 1.11".into())
    }
    fn update(&self, i: usize, rev: u64) -> Result<()>;
    fn range(&self, start: usize, n: usize, mode: &str) -> Result<()>;
    fn multi(&self, start: usize, n: usize) -> Result<()> {
        for i in start..start + n {
            self.read(i)?;
        }
        Ok(())
    }
}
impl Lab for Database {
    fn load(&self, first: usize, n: usize) -> Result<()> {
        self.bulk_load(
            (first..first + n).map(|i| (key(i), record(i, 0))),
            WriteOptions::sync(),
        )?;
        Ok(())
    }
    #[cfg(feature = "v1110")]
    fn borrowed(&self, i: usize) -> Result<u64> {
        self.with_value(key(i), Default::default(), |v| validate(i, &key(i), v))?
            .ok_or("missing value")?
    }
    fn read(&self, i: usize) -> Result<u64> {
        validate(i, &key(i), &self.get(key(i))?.ok_or("missing key")?)
    }
    fn update(&self, i: usize, rev: u64) -> Result<()> {
        Ok(self.put(key(i), record(i, rev), WriteOptions::sync())?)
    }
    fn range(&self, start: usize, n: usize, mode: &str) -> Result<()> {
        let keys = key(start).to_vec()..key(start + n).to_vec();
        let it = match mode {
            "reverse" => self.scan_reverse(keys, Default::default())?,
            "prefetch" => self.scan_prefetch(keys, Default::default())?,
            _ => self.scan(keys, Default::default())?,
        };
        let mut count = 0;
        for pair in it {
            let (k, v) = pair?;
            let i = if mode == "reverse" {
                start + n - 1 - count
            } else {
                start + count
            };
            validate(i, &k, &v)?;
            count += 1;
        }
        if count != n {
            return Err("short scan".into());
        }
        Ok(())
    }
    fn multi(&self, start: usize, n: usize) -> Result<()> {
        let keys: Vec<_> = (start..start + n).map(key).collect();
        for (j, v) in self
            .multi_get(&keys, Default::default())?
            .iter()
            .enumerate()
        {
            validate(start + j, &keys[j], v.as_deref().ok_or("multi_get miss")?)?;
        }
        Ok(())
    }
}

#[cfg(feature = "redb-fjall")]
mod rust_engines {
    use super::*;
    use redb::{ReadableDatabase, ReadableTable};
    macro_rules! points {
        () => {
            fn read(&self, i: usize) -> Result<u64> {
                validate(i, &key(i), &self.get(&key(i))?.ok_or("missing key")?)
            }
            fn update(&self, i: usize, rev: u64) -> Result<()> {
                self.put(&key(i), &record(i, rev))
            }
        };
    }
    impl Lab for external::Red {
        points!();
        fn load(&self, first: usize, n: usize) -> Result<()> {
            let mut txn = self.0.begin_write()?;
            txn.set_durability(redb::Durability::Immediate)?;
            {
                let mut table = txn.open_table(external::TABLE)?;
                for i in first..first + n {
                    table.insert(key(i).as_slice(), record(i, 0).as_slice())?;
                }
            }
            Ok(txn.commit()?)
        }
        fn range(&self, start: usize, n: usize, _: &str) -> Result<()> {
            let txn = self.0.begin_read()?;
            let table = txn.open_table(external::TABLE)?;
            let mut rows = table.range(key(start).as_slice()..)?;
            for i in start..start + n {
                let (k, v) = rows.next().ok_or("short redb scan")??;
                validate(i, k.value(), v.value())?;
            }
            Ok(())
        }
    }
    impl Lab for external::Fjall {
        points!();
        fn load(&self, first: usize, n: usize) -> Result<()> {
            let mut batch = self
                .keyspace
                .batch()
                .durability(Some(fjall::PersistMode::SyncAll));
            for i in first..first + n {
                batch.insert(&self.partition, key(i).as_slice(), record(i, 0).as_slice());
            }
            Ok(batch.commit()?)
        }
        fn range(&self, start: usize, n: usize, _: &str) -> Result<()> {
            let mut rows = self.partition.range(key(start)..);
            for i in start..start + n {
                let (k, v) = rows.next().ok_or("short fjall scan")?.into_inner()?;
                validate(i, &k, &v)?;
            }
            Ok(())
        }
    }
}
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}
struct Stats {
    bins: [u64; 4096],
    ops: u64,
    reads: u64,
    writes: u64,
}
impl Stats {
    fn new() -> Self {
        Self {
            bins: [0; 4096],
            ops: 0,
            reads: 0,
            writes: 0,
        }
    }
    fn add(&mut self, ns: u64) {
        let shift = ns.max(1).ilog2().saturating_sub(6);
        self.bins[shift as usize * 64 + (ns >> shift) as usize] += 1;
        self.ops += 1;
    }
    fn percentile(&self, p: u64) -> u64 {
        let mut rank = (self.ops * p).div_ceil(1000);
        for (i, &n) in self.bins.iter().enumerate() {
            if n >= rank {
                if i < 128 {
                    return i as u64;
                }
                return (((i % 64 + 65) as u64) << (i / 64 - 1)) - 1;
            }
            rank -= n;
        }
        0
    }
    fn report(&self, elapsed: Duration) {
        println!(
            r#"{{"ops":{},"ns":{},"p50_ns":{},"p95_ns":{},"p99_ns":{},"p999_ns":{},"read_rows":{},"write_rows":{}}}"#,
            self.ops,
            elapsed.as_nanos(),
            self.percentile(500),
            self.percentile(950),
            self.percentile(990),
            self.percentile(999),
            self.reads,
            self.writes
        );
    }
}
fn handshake() -> Result<()> {
    io::stdout().flush()?;
    let mut input = String::new();
    if io::stdin().read_line(&mut input)? == 0 {
        return Err("controller disconnected".into());
    }
    Ok(())
}
struct Case<'a> {
    rows: usize,
    kind: &'a str,
    threads: usize,
    ops: usize,
    seconds: u64,
    warm: bool,
}
impl Case<'_> {
    fn work(&self, db: &dyn Lab, tid: usize, start: Instant) -> Result<Stats> {
        let mut stats = Stats::new();
        let mut j = tid;
        let size = self.rows;
        while if self.seconds == 0 {
            j < self.ops
        } else {
            start.elapsed().as_secs() < self.seconds
        } {
            let coin = mix(2 * j as u64) % 100;
            let h = mix(2 * j as u64 + 1) as usize;
            let i = if self.kind == "D" {
                size - 1 - h % (size / 20).max(1)
            } else {
                h % size
            };
            let t = Instant::now();
            match self.kind {
                "load" => {
                    let n = 512.min(size - j * 512);
                    db.load(j * 512, n)?;
                    stats.writes += n as u64;
                }
                "scan" | "prefetch" | "reverse" => {
                    db.range(0, size, self.kind)?;
                    stats.reads += size as u64;
                }
                "borrowed" => {
                    db.borrowed(i)?;
                    stats.reads += 1;
                }
                "multi" => {
                    let n = 16.min(size - i);
                    db.multi(i, n)?;
                    stats.reads += n as u64;
                }
                "E" if coin >= 5 => {
                    let n = 16.min(size - i);
                    db.range(i, n, "E")?;
                    stats.reads += n as u64;
                }
                "F" if coin < 50 => {
                    let rev = db.read(i)?;
                    db.update(i, rev + 1)?;
                    stats.reads += 1;
                    stats.writes += 1;
                }
                "A" if coin < 50 => {
                    db.update(i, j as u64 + 1)?;
                    stats.writes += 1;
                }
                "B" | "D" | "E" if coin < 5 => {
                    db.update(i, j as u64 + 1)?;
                    stats.writes += 1;
                }
                "write" => {
                    db.update(i, j as u64 + 1)?;
                    stats.writes += 1;
                }
                "A" | "B" | "C" | "D" | "F" => {
                    db.read(i)?;
                    stats.reads += 1;
                }
                _ => return Err("unknown case".into()),
            }
            stats.add(t.elapsed().as_nanos() as u64);
            j += self.threads;
        }
        Ok(stats)
    }
    fn measure(&self, db: &dyn Lab) -> Result<()> {
        if self.warm {
            db.range(0, self.rows, "scan")?;
            for j in 0..self.rows.min(2048) {
                db.read(mix(2 * j as u64 + 1) as usize % self.rows)?;
            }
        }
        println!("READY");
        handshake()?;
        let barrier = Barrier::new(self.threads);
        let mut total = Stats::new();
        let start = Instant::now();
        std::thread::scope(|s| -> Result<()> {
            let mut workers = Vec::new();
            for tid in 0..self.threads {
                let barrier = &barrier;
                workers.push(s.spawn(move || {
                    barrier.wait();
                    self.work(db, tid, start)
                }));
            }
            for w in workers {
                let result = w.join().map_err(|_| "worker failed")??;
                for (a, b) in total.bins.iter_mut().zip(result.bins) {
                    *a += b;
                }
                total.ops += result.ops;
                total.reads += result.reads;
                total.writes += result.writes;
            }
            Ok(())
        })?;
        total.report(start.elapsed());
        handshake()
    }
}
pub(super) fn run(args: &[String]) -> Result<()> {
    if args.len() != 10 {
        return Err("suite engine dir rows kind threads ops seconds cache".into());
    }
    let path = Path::new(&args[3]);
    let c = Case {
        rows: args[4].parse()?,
        kind: &args[5],
        threads: args[6].parse()?,
        ops: args[7].parse()?,
        seconds: args[8].parse()?,
        warm: args[9] == "warm",
    };
    let create = c.kind == "load";
    if c.rows == 0
        || !(1..=256).contains(&c.threads)
        || c.ops == 0
        || create && (c.ops != c.rows.div_ceil(512) || c.seconds != 0 || c.threads != 1)
    {
        return Err("invalid size or concurrency".into());
    }
    let engine = args[2].as_str();
    if !engine.starts_with("forge") && matches!(c.kind, "reverse" | "prefetch" | "multi") {
        return Err("Forge only".into());
    }
    match engine {
        "forge" | "forge-group" | "forge-pipeline" => {
            let db = if matches!(
                c.kind,
                "borrowed" | "C" | "scan" | "multi" | "reverse" | "prefetch"
            ) {
                Database::open(
                    path,
                    Options {
                        read_only: true,
                        create_if_missing: false,
                        memtable_size: MEMTABLE,
                        wal_file_size: MEMTABLE as u64,
                        block_cache_size: CACHE,
                        target_sst_size: MEMTABLE as u64,
                        ..Default::default()
                    },
                )?
            } else if engine == "forge-pipeline" {
                #[cfg(feature = "v1110")]
                {
                    Forge::<false>::open(path, create)?.0.with_write_pipeline(
                        forgedb::WritePipelineOptions {
                            group: forgedb::GroupCommitOptions {
                                max_requests: 256,
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                    )?
                }
                #[cfg(not(feature = "v1110"))]
                return Err("pipeline requires ForgeDB 1.11".into());
            } else if engine == "forge" {
                Forge::<false>::open(path, create)?.0
            } else {
                Forge::<true>::open(path, create)?.0
            };
            c.measure(&db)?;
            if create {
                db.flush()?;
            }
            db.close()?;
        }
        "pitr-v1" | "pitr-v2" => {
            let archive = path.with_file_name("history");
            let options = Options {
                create_if_missing: create,
                memtable_size: MEMTABLE,
                wal_file_size: MEMTABLE as u64,
                block_cache_size: CACHE,
                target_sst_size: MEMTABLE as u64,
                ..Default::default()
            };
            if create {
                let db = ColumnFamilies::open(path, options.clone())?;
                c.measure(db.default_database())?;
                db.close()?;
                drop(db);
                if engine == "pitr-v1" {
                    forgedb::create_pitr_archive(path, archive, options, Default::default())?;
                } else {
                    forgedb::create_segmented_pitr_archive(
                        path,
                        archive,
                        128,
                        options,
                        Default::default(),
                    )?;
                }
            } else if c.kind == "restore" {
                let dest = path.with_file_name("restore");
                println!("READY");
                handshake()?;
                let start = Instant::now();
                forgedb::restore_pitr(
                    &archive,
                    &dest,
                    forgedb::PitrTarget::Latest,
                    options.clone(),
                    Default::default(),
                )?;
                let elapsed = start.elapsed();
                let mut stats = Stats::new();
                stats.add(elapsed.as_nanos() as u64);
                stats.report(elapsed);
                handshake()?;
                let restored = ColumnFamilies::open(&dest, options.clone())?;
                let original =
                    ColumnFamilies::open_with_pitr(path, archive, options, Default::default())?;
                let mut rows = restored.default_database().scan(.., Default::default())?;
                let mut count = 0;
                for pair in original.default_database().scan(.., Default::default())? {
                    if Some(pair?) != rows.next().transpose()? {
                        return Err("restored row mismatch".into());
                    }
                    count += 1;
                }
                if count != c.rows || rows.next().is_some() {
                    return Err("restored row count mismatch".into());
                }
                restored.close()?;
                original.close()?;
                drop(restored);
                std::fs::remove_dir_all(dest)?;
            } else {
                let db =
                    ColumnFamilies::open_with_pitr(path, archive, options, Default::default())?;
                c.measure(db.default_database())?;
                db.close()?;
            }
        }
        #[cfg(feature = "redb-fjall")]
        "redb" => c.measure(&external::Red::open(path, create)?)?,
        #[cfg(feature = "redb-fjall")]
        "fjall" => c.measure(&external::Fjall::open(path, create)?)?,
        _ => return Err("unsupported suite engine".into()),
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn percentile_upper_bounds() {
        let mut s = Stats::new();
        for n in 1..=1000 {
            s.add(n);
        }
        for p in [50, 127, 128, 500, 950, 990, 999] {
            let v = s.percentile(p);
            assert!(v >= p && v <= p + p / 64);
        }
    }
}
