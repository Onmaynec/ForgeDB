//! Independent benchmark harness; external engines are not ForgeDB dependencies.
use std::error::Error;
use std::path::Path;
use std::sync::Barrier;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const VALUE_SIZE: usize = 256;
const CACHE: usize = 16 * 1024 * 1024;
const MEMTABLE: usize = 4 * 1024 * 1024;
const THREADS: usize = 4;

type Visitor<'a> = dyn FnMut(&[u8], &[u8]) -> Result<()> + 'a;

trait Engine: Send + Sync + Sized {
    fn open(path: &Path, create: bool) -> Result<Self>;
    fn put(&self, key: &[u8], value: &[u8]) -> Result<()>;
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;
    fn scan(&self, visit: &mut Visitor<'_>) -> Result<()>;
    fn maintain(&mut self) -> Result<()>;
    fn close(self) -> Result<()> {
        drop(self);
        Ok(())
    }
}

struct Forge<const GROUP: bool>(forgedb::Database);
impl<const GROUP: bool> Engine for Forge<GROUP> {
    fn open(path: &Path, create: bool) -> Result<Self> {
        let options = forgedb::Options {
            create_if_missing: create,
            memtable_size: MEMTABLE,
            wal_file_size: MEMTABLE as u64,
            block_cache_size: CACHE,
            target_sst_size: MEMTABLE as u64,
            ..Default::default()
        };
        let db = forgedb::Database::open_background(path, options, Default::default())?;
        #[cfg(feature = "v140")]
        let db = if GROUP {
            db.with_group_commit(forgedb::GroupCommitOptions {
                max_delay: Duration::from_micros(50),
                ..Default::default()
            })?
        } else {
            db
        };
        Ok(Self(db))
    }
    fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        Ok(self.0.put(key, value, forgedb::WriteOptions::sync())?)
    }
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.0.get(key)?)
    }
    fn scan(&self, visit: &mut Visitor<'_>) -> Result<()> {
        #[cfg(feature = "v140")]
        let scan = self.0.scan_prefetch(.., Default::default())?;
        #[cfg(not(feature = "v140"))]
        let scan = self.0.scan(.., Default::default())?;
        for row in scan {
            let (key, value) = row?;
            visit(&key, &value)?;
        }
        Ok(())
    }
    fn maintain(&mut self) -> Result<()> {
        self.0.flush()?;
        self.0.compact_range(None, None)?;
        Ok(())
    }
    fn close(self) -> Result<()> {
        self.0.close()?;
        Ok(())
    }
}

#[cfg(any(feature = "redb-fjall", feature = "rocks"))]
mod external {
    use super::*;
    #[cfg(feature = "redb-fjall")]
    use redb::{ReadableDatabase, ReadableTable};

    #[cfg(feature = "rocks")]
    pub struct Rock(rocksdb::DB);
    #[cfg(feature = "rocks")]
    impl Engine for Rock {
        fn open(path: &Path, create: bool) -> Result<Self> {
            let mut options = rocksdb::Options::default();
            options.create_if_missing(create);
            options.set_compression_type(rocksdb::DBCompressionType::None);
            options.set_write_buffer_size(MEMTABLE);
            options.set_max_write_buffer_number(2);
            options.set_max_background_jobs(2);
            let mut table = rocksdb::BlockBasedOptions::default();
            let cache = rocksdb::Cache::new_lru_cache(CACHE);
            table.set_block_cache(&cache);
            table.set_bloom_filter(10.0, false);
            options.set_block_based_table_factory(&table);
            Ok(Self(rocksdb::DB::open(&options, path)?))
        }
        fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
            let mut options = rocksdb::WriteOptions::default();
            options.set_sync(true);
            Ok(self.0.put_opt(key, value, &options)?)
        }
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
            Ok(self.0.get(key)?)
        }
        fn scan(&self, visit: &mut Visitor<'_>) -> Result<()> {
            for row in self.0.iterator(rocksdb::IteratorMode::Start) {
                let (key, value) = row?;
                visit(&key, &value)?;
            }
            Ok(())
        }
        fn maintain(&mut self) -> Result<()> {
            self.0.flush()?;
            self.0.compact_range(None::<&[u8]>, None::<&[u8]>);
            Ok(())
        }
    }
    #[cfg(feature = "redb-fjall")]
    pub(super) const TABLE: redb::TableDefinition<&[u8], &[u8]> =
        redb::TableDefinition::new("entries");
    #[cfg(feature = "redb-fjall")]
    pub struct Red(pub(super) redb::Database);
    #[cfg(feature = "redb-fjall")]
    impl Engine for Red {
        fn open(path: &Path, create: bool) -> Result<Self> {
            let mut builder = redb::Database::builder();
            builder.set_cache_size(CACHE);
            let db = if create {
                builder.create(path.join("redb.db"))?
            } else {
                builder.open(path.join("redb.db"))?
            };
            if create {
                let txn = db.begin_write()?;
                {
                    let _table = txn.open_table(TABLE)?;
                }
                txn.commit()?;
            }
            Ok(Self(db))
        }
        fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
            let mut txn = self.0.begin_write()?;
            txn.set_durability(redb::Durability::Immediate)?;
            {
                txn.open_table(TABLE)?.insert(key, value)?;
            }
            txn.commit()?;
            Ok(())
        }
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
            let txn = self.0.begin_read()?;
            let table = txn.open_table(TABLE)?;
            Ok(table.get(key)?.map(|entry| entry.value().to_vec()))
        }
        fn scan(&self, visit: &mut Visitor<'_>) -> Result<()> {
            use redb::ReadableTable;
            let txn = self.0.begin_read()?;
            let table = txn.open_table(TABLE)?;
            for row in table.iter()? {
                let (key, value) = row?;
                visit(key.value(), value.value())?;
            }
            Ok(())
        }
        fn maintain(&mut self) -> Result<()> {
            let _ = self.0.compact(redb::CompactionMode::Balanced)?;
            Ok(())
        }
    }

    #[cfg(feature = "redb-fjall")]
    pub struct Fjall {
        pub(super) keyspace: fjall::Database,
        pub(super) partition: fjall::Keyspace,
    }
    #[cfg(feature = "redb-fjall")]
    impl Engine for Fjall {
        fn open(path: &Path, create: bool) -> Result<Self> {
            if !create && !path.exists() {
                return Err("missing Fjall directory".into());
            }
            let keyspace = fjall::Database::builder(path)
                .cache_size(CACHE as u64)
                .worker_threads(2)
                .manual_journal_persist(true)
                .open()?;
            let partition = keyspace.keyspace("entries", || {
                fjall::KeyspaceCreateOptions::default().max_memtable_size(MEMTABLE as u64)
            })?;
            Ok(Self {
                keyspace,
                partition,
            })
        }
        fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
            let mut batch = self
                .keyspace
                .batch()
                .durability(Some(fjall::PersistMode::SyncAll));
            batch.insert(&self.partition, key, value);
            batch.commit()?;
            Ok(())
        }
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
            Ok(self.partition.get(key)?.map(|value| value.to_vec()))
        }
        fn scan(&self, visit: &mut Visitor<'_>) -> Result<()> {
            for row in self.partition.iter() {
                let (key, value) = row.into_inner()?;
                visit(&key, &value)?;
            }
            Ok(())
        }
        fn maintain(&mut self) -> Result<()> {
            self.keyspace.persist(fjall::PersistMode::SyncAll)?;
            self.partition.rotate_memtable_and_wait()?;
            self.partition.major_compact()?;
            Ok(())
        }
    }
}

fn key(index: usize) -> [u8; 8] {
    (index as u64).to_be_bytes()
}
fn value(index: usize, generation: u8) -> [u8; VALUE_SIZE] {
    let mut value = [generation; VALUE_SIZE];
    value[..8].copy_from_slice(&key(index));
    value
}
fn check<E: Engine>(db: &E, index: usize, generation: u8) -> Result<()> {
    let actual = db.get(&key(index))?;
    if actual.as_deref() != Some(value(index, generation).as_slice()) {
        return Err(format!("unexpected value at key {index}").into());
    }
    Ok(())
}
fn random_index(seed: &mut u64, count: usize) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    (*seed % count as u64) as usize
}
fn metric(name: &str, elapsed: Duration, operations: usize, mut latencies: Vec<u64>) {
    latencies.sort_unstable();
    let percentile = |p: usize| {
        if latencies.is_empty() {
            0
        } else {
            latencies[(latencies.len() * p).div_ceil(1000) - 1]
        }
    };
    println!(
        "{{\"case\":\"{name}\",\"operations\":{operations},\"ms\":{:.3},\"ops_per_sec\":{:.2},\"p50_ns\":{},\"p95_ns\":{},\"p99_ns\":{},\"p999_ns\":{}}}",
        elapsed.as_secs_f64() * 1000.0,
        operations as f64 / elapsed.as_secs_f64().max(0.000000001),
        percentile(500),
        percentile(950),
        percentile(990),
        percentile(999)
    );
}
fn phase(name: &str, n: usize, mut operation: impl FnMut(usize) -> Result<()>) -> Result<()> {
    let start = Instant::now();
    let mut latencies = Vec::with_capacity(n);
    for index in 0..n {
        let one = Instant::now();
        operation(index)?;
        latencies.push(one.elapsed().as_nanos() as u64);
    }
    metric(name, start.elapsed(), n, latencies);
    Ok(())
}
fn parallel<E: Engine>(name: &str, db: &E, n: usize, write: bool) -> Result<()> {
    let start = Instant::now();
    let barrier = Barrier::new(THREADS);
    let latencies = std::thread::scope(|scope| -> Result<Vec<u64>> {
        let mut handles = Vec::new();
        for worker in 0..THREADS {
            let barrier = &barrier;
            handles.push(scope.spawn(move || -> Result<Vec<u64>> {
                let mut latencies = Vec::new();
                barrier.wait();
                for index in (worker..n).step_by(THREADS) {
                    let one = Instant::now();
                    if write {
                        db.put(&key(index), &value(index, 4))?;
                    } else {
                        check(db, index, 4)?;
                    }
                    latencies.push(one.elapsed().as_nanos() as u64);
                }
                Ok(latencies)
            }));
        }
        let mut all = Vec::new();
        for handle in handles {
            all.extend(handle.join().map_err(|_| "benchmark worker panic")??);
        }
        Ok(all)
    })?;
    metric(name, start.elapsed(), n, latencies);
    Ok(())
}
fn disk_bytes(path: &Path) -> std::io::Result<u64> {
    let mut bytes = 0;
    for file in std::fs::read_dir(path)? {
        let file = file?;
        let meta = file.metadata()?;
        bytes += if meta.is_dir() {
            disk_bytes(&file.path())?
        } else {
            meta.len()
        };
    }
    Ok(bytes)
}
fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|line| line.starts_with("VmHWM:"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}
fn scan_check<E: Engine>(label: &str, db: &E, n: usize, marker: u8) -> Result<()> {
    let start = Instant::now();
    let mut seen = 0;
    db.scan(&mut |k, v| {
        if k != key(seen) || v != value(seen, marker) {
            return Err(format!("scan mismatch at {seen}").into());
        }
        seen += 1;
        Ok(())
    })?;
    if seen != n {
        return Err("scan missed keys".into());
    }
    metric(label, start.elapsed(), n, Vec::new());
    Ok(())
}
fn run<E: Engine>(args: &[String], path: &Path, n: usize) -> Result<()> {
    match args[1].as_str() {
        "crash-writer" => {
            std::fs::create_dir_all(path)?;
            let db = E::open(path, true)?;
            for index in 0..n {
                db.put(&key(index), &value(index, 1))?;
            }
            // deliberately skip destructors after all synchronous ACKs
            std::process::exit(91);
        }
        "recover" => {
            let start = Instant::now();
            let db = E::open(path, false)?;
            metric("crash_reopen", start.elapsed(), 1, Vec::new());
            for index in 0..n {
                check(&db, index, 1)?;
            }
            println!(
                "{{\"case\":\"recovery_verified\",\"keys\":{n},\"peak_rss_kib\":{}}}",
                peak_rss_kib()
            );
        }
        "run" => {
            std::fs::create_dir_all(path)?;
            let mut db = E::open(path, true)?;
            let mut versions = vec![1_u8; n];
            let mut seed = 0x123456789abcdef_u64;
            phase("sequential_sync_put", n, |i| db.put(&key(i), &value(i, 1)))?;
            phase("random_sync_update", n, |_| {
                let i = random_index(&mut seed, n);
                db.put(&key(i), &value(i, 2))?;
                versions[i] = 2;
                Ok(())
            })?;
            phase("random_get", n, |_| {
                let i = random_index(&mut seed, n);
                check(&db, i, versions[i])
            })?;
            phase("sequential_get", n, |i| check(&db, i, versions[i]))?;
            phase("mixed_50_50", n, |i| {
                let k = random_index(&mut seed, n);
                if i % 2 == 0 {
                    db.put(&key(k), &value(k, 3))?;
                    versions[k] = 3;
                    Ok(())
                } else {
                    check(&db, k, versions[k])
                }
            })?;
            parallel("four_thread_sync_put", &db, n, true)?;
            parallel("four_thread_get", &db, n, false)?;
            scan_check("scan_before_maintenance", &db, n, 4)?;
            let start = Instant::now();
            db.maintain()?;
            metric("explicit_maintenance", start.elapsed(), 1, Vec::new());
            scan_check("scan_after_maintenance", &db, n, 4)?;
            phase("post_maintenance_random_get", n, |_| {
                check(&db, random_index(&mut seed, n), 4)
            })?;
            parallel("post_maintenance_four_thread_get", &db, n, false)?;
            let start = Instant::now();
            db.close()?;
            let db = E::open(path, false)?;
            metric(
                "clean_reopen_including_close",
                start.elapsed(),
                1,
                Vec::new(),
            );
            for i in 0..n {
                check(&db, i, 4)?;
            }
            println!(
                "{{\"case\":\"verified\",\"keys\":{n},\"disk_bytes\":{},\"peak_rss_kib\":{}}}",
                disk_bytes(path)?,
                peak_rss_kib()
            );
        }
        _ => return Err("expected run, crash-writer or recover".into()),
    }
    Ok(())
}
#[cfg(feature = "v140")]
mod suite;
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    #[cfg(feature = "v140")]
    if args.get(1).is_some_and(|s| s == "suite") {
        return suite::run(&args);
    }
    if args.len() != 5 {
        return Err(
            "usage: <run|crash-writer|recover> <forge|rocks|redb|fjall> <fresh-directory> <keys>"
                .into(),
        );
    }
    let n = args[4].parse::<usize>()?;
    if !(4..=1_000_000).contains(&n) {
        return Err("keys must be 4..=1000000".into());
    }
    let path = Path::new(&args[3]);
    match args[2].as_str() {
        "forge" => run::<Forge<false>>(&args, path, n),
        #[cfg(feature = "v140")]
        "forge-group" => run::<Forge<true>>(&args, path, n),
        #[cfg(feature = "rocks")]
        "rocks" => run::<external::Rock>(&args, path, n),
        #[cfg(feature = "redb-fjall")]
        "redb" => run::<external::Red>(&args, path, n),
        #[cfg(feature = "redb-fjall")]
        "fjall" => run::<external::Fjall>(&args, path, n),
        _ => Err("unknown/disabled engine (external requires --features external)".into()),
    }
}
