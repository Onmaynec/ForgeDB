//! Запись совместимой fixture через реальный background worker.
//! Используется scripts/check_compatibility.py.
use forgedb::{
    BackgroundOptions, Database, Error, GroupCommitOptions, Options, Result, WriteOptions,
};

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
    )?
    .with_group_commit(GroupCommitOptions {
        max_delay: std::time::Duration::from_millis(5),
        ..GroupCommitOptions::default()
    })?;
    database.put(b"after", b"new", WriteOptions::sync())?;
    database.request_background_flush()?;
    database.wait_for_background()?;
    database.put(b"background-wal", b"wal-value", WriteOptions::sync())?;
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| -> Result<()> {
        let (a, b) = (&database, &database);
        let gate = &barrier;
        let first = scope.spawn(move || {
            gate.wait();
            a.put(b"group-a", b"one", WriteOptions::sync())
        });
        let second = scope.spawn(move || {
            gate.wait();
            b.put(b"group-b", b"two", WriteOptions::sync())
        });
        first.join().map_err(|_| Error::Closed)??;
        second.join().map_err(|_| Error::Closed)??;
        Ok(())
    })?;
    database.close()
}
