//! Opt-in SST V2 fixture for compatibility tests.
use forgedb::{Database, Error, Options, Result, TableCompression, VerifyOptions, WriteOptions};
fn main() -> Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or_else(|| Error::invalid_argument("path", "expected database path"))?;
    let db =
        Database::open(path, Options::default())?.with_table_compression(TableCompression::Rle)?;
    db.put(b"compressed", vec![b'x'; 4096], WriteOptions::sync())?;
    db.flush()?;
    db.verify(VerifyOptions::deep())?;
    db.close()
}
