# CLI troubleshooting

[Documentation](README.md) · [Quickstart](QUICKSTART.md)

This guide describes ForgeDB 1.10 CLI behavior. Diagnostic text may be in
Russian; the exit code identifies the error category. Commands assume
`forgedb` is on PATH. Use `./forgedb` or `.\forgedb.exe` for a local binary.

## Inspect the error

```sh
forgedb version
forgedb doctor "./data" --deep
forgedb doctor "./data" --deep --json
```

`doctor` is read-only and does not repair or clean up database files. It
requires the database lock. Record the command, version, exit code and stderr.
In Windows CMD use `echo %ERRORLEVEL%` immediately after the command;
in PowerShell use `$LASTEXITCODE`; in a POSIX shell use `echo $?`.
JSON doctor may also report structured diagnostics on stdout.

| Exit code | Error category | Typical message fragment in v1.10.0 |
|---:|---|---|
| 0 | Success | A missing key produces empty stdout, not an error. |
| 1 | Closed | `база закрыта` |
| 2 | Invalid argument, resource limit, read-only | `неверный аргумент`, `превышен resource limit`, `база открыта только для чтения` |
| 4 | Unsupported format | `неподдерживаемая версия формата` |
| 5 | Busy | `ресурс занят` |
| 6 | I/O error | `ошибка I/O во время` |
| 7 | Corruption | `повреждение данных` |
| 9 | Transaction conflict | `конфликт transaction` |
| 12 | Background failure or internal invariant | `фатальная ошибка компонента`, `нарушен внутренний инвариант` |

## Database is busy (5)

Close the application, interactive CLI session or other process using the
same database normally. Retry only after it releases the lock. A lock file
being present is not evidence that it is stale; do not delete it to bypass
locking. Read-only commands also require access to the database lock.

## Wrong path or I/O error (6, or another category)

Quote paths containing spaces. Check the directory, permissions, available
space and OS error shown in stderr. `get`, `scan` and `doctor` do not create a
missing database. Do not use `put` to diagnose a missing path: it can create a
new database. A missing or invalid required storage file can instead be a
corruption error. Check the path before retrying.

## Invalid arguments or resource limits (2)

Verify the command arguments and write mode. One-shot `put` and `delete`
accept `--sync` and `--no-sync`; `--disable-wal` is rejected. For example, on
a disposable database:

```sh
forgedb put "./test-data" hello world --sync
forgedb get "./test-data" hello
```

For resource errors, read the resource name, observed size and limit in the
message. Reduce the input or batch size; for library applications, review
[Options](OPTIONS.md) and [Resource Governor](RESOURCE_GOVERNOR.md). Do not
assume the CLI can override every library limit. For a read-only session,
confirm that a write is intended before opening a writable session.

## Unsupported format (4) or corrupted data (7)

Stop writers, preserve the original database and check the version that
created it. Do not edit or delete WAL, MANIFEST, CURRENT or SST files to force
opening. Run read-only diagnostics on a suitable copy with a compatible
ForgeDB version. If a valid logical backup exists, verify it and restore to a
new, nonexistent directory:

```sh
forgedb archive-verify "./backup.fdbk"
forgedb restore "./backup.fdbk" "./restored-data"
forgedb doctor "./restored-data" --deep
```

Do not treat an unverified restore as a replacement for the source. For other
backup types follow [Recovery](RECOVERY.md), [Incremental backup](INCREMENTAL_BACKUP.md)
and [Point-in-time recovery](POINT_IN_TIME_RECOVERY.md).

## Conflicts and internal failures

On transaction conflict (9), re-read the current state and retry the entire
transaction only if the application can safely do so. On code 12, stop
writes, preserve diagnostics and report the failure. Do not repeatedly retry
an operation with an uncertain durability outcome.

When reporting a problem, include the ForgeDB version, OS, exact command
(with private data removed), exit code, relevant stderr and minimal reproduction.
Do not publish database files, secrets or raw user keys without permission.

Source references: [CLI exit codes and argument parsing](../crates/forgedb-cli/src/main.rs),
[error messages](../crates/forgedb-core/src/error.rs), and
[CLI regression tests](../crates/forgedb-cli/tests/stable_ga_cli.rs).
