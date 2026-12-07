//! Reproducible comparison of physical SST bytes, not a throughput benchmark.
use forgedb::{Database, DatabaseId, Options, Result, TableCompression, WriteOptions};
use std::path::Path;

fn size(root: &Path, compression: TableCompression, random: bool) -> Result<u64> {
    let path = root.join(format!("{compression:?}-{random}"));
    let db = Database::open(path, Options::default())?.with_table_compression(compression)?;
    let mut state = 0x1234_5678_u32;
    for key in 0..1000u32 {
        let mut value = vec![b'x'; 2048];
        if random {
            for byte in &mut value {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                *byte = state as u8;
            }
        }
        db.put(key.to_be_bytes(), value, WriteOptions::no_sync())?;
    }
    db.flush()?;
    let size = db.maintenance_stats()?.live_sst_bytes;
    db.close()?;
    Ok(size)
}

fn main() -> Result<()> {
    let root = std::env::temp_dir().join(format!(
        "forgedb-compression-bench-{}",
        DatabaseId::random()
    ));
    let result = (|| {
        for random in [false, true] {
            let raw = size(&root, TableCompression::None, random)?;
            let compressed = size(&root, TableCompression::Rle, random)?;
            println!(
                "random={random} raw_bytes={raw} rle_bytes={compressed} ratio={:.4}",
                compressed as f64 / raw as f64
            );
        }
        Ok(())
    })();
    if root.exists() {
        std::fs::remove_dir_all(&root)
            .map_err(|e| forgedb::Error::io("bench_cleanup", Some(root), e))?;
    }
    result
}
