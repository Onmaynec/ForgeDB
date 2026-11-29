//! Запись совместимой fixture через реальный background worker.
//! Используется scripts/check_compatibility.py.
use forgedb::{BackgroundOptions, Database, Error, Options, Result, WriteOptions};

fn main() -> Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or_else(|| Error::invalid_argument("path", "нужен каталог базы"))?;
    let database = Database::open_background(
        path,
        Options {
            create_if_missing: false,
            ..Options::default()
        },
        BackgroundOptions::default(),
    )?;
    database.put(b"after", b"new", WriteOptions::sync())?;
    database.request_background_flush()?;
    database.wait_for_background()?;
    database.put(b"background-wal", b"wal-value", WriteOptions::sync())?;
    database.close()
}
