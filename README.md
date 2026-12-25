<img src="docs/assets/forgedb-logo.png" width="720" alt="ForgeDB">

# ForgeDB

**Forged for reliability. Built in Rust.**

An open-source embedded key-value storage engine built from scratch in Rust. ForgeDB uses its own LSM-tree, write-ahead log and multiversion concurrency control (MVCC), without an existing storage backend or third-party dependencies in the core Cargo workspace.

[![MIT license](https://img.shields.io/badge/license-MIT-blue)](LICENSE) [![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-orange)](rust-toolchain.toml) [![Release](https://img.shields.io/github/v/release/Onmaynec/ForgeDB)](https://github.com/Onmaynec/ForgeDB/releases)

[Quickstart](#quickstart) · [Rust API](#rust-api) · [Architecture](docs/ARCHITECTURE.md) · [Contributing](CONTRIBUTING.md) · [Русская версия](README.ru.md)

**v1.12.0 — Coordinated Transactions and Native Range Tombstones** · [Latest published release](https://github.com/Onmaynec/ForgeDB/releases/latest)

[Project website](https://onmaynec.github.io/ForgeDB/) · [Quickstart on the website](https://onmaynec.github.io/ForgeDB/en/#start)

## Why ForgeDB?

ForgeDB prioritizes correctness, crash recovery, explicit resource limits and documented on-disk compatibility over premature optimization. It is intended for local applications, embedded storage and developers interested in database internals. It is not a networked SQL server.

## What's new in v1.12.0

- Durable atomic Sync batches across named/default Column Families, with snapshot validation and recovery before exposing partial state.
- Opt-in native MVCC range tombstones, with version fences and logical-archive downgrade.
- Bounded scan read-ahead, owned SST entries and exact-key snapshot seeks.
- Filesystem hardening, reproducible releases, signed provenance, and API/packaging verification.

[Release notes](docs/releases/V1.12.0.md) · [Storage protocol and migration](docs/releases/V1.12.0-STORAGE-INTEGRATION.md) · [Performance evidence and limitations](docs/releases/V1.12.0-PERFORMANCE-VALIDATION.md)

## Capabilities

- Binary keys and values, get/put/delete and atomic WriteBatch.
- WAL V1 with CRC32C, Sync/NoSync/DisableWal durability modes and current/previous WAL recovery after process crashes.
- SSTable V1 and optional V2 bounded RLE compression; block indexes, Bloom filters, lazy reads and bounded block/file handle caches.
- Mutable and immutable MVCC memtables, snapshots, forward/reverse streaming iterators, ranges, prefixes and MultiGet.
- Optimistic transactions with snapshot isolation, read-your-writes, conflict detection and rollback; optional Serializable isolation within a family, savepoints and predicate validation.
- Leveled compaction, L0 bounds, snapshot-aware version retention and safe obsolete SST retirement.
- Named column families with independent logs and LSM stores.
- FQL V1, interactive shell, command files, diagnostics and deep verification.
- Logical archives, physical checkpoints, incremental backups and point-in-time recovery.
- Opt-in shared Resource Governor, bounded background maintenance and group commit.

## Quickstart

For v1.12.0, once published, download the appropriate binary and matching SHA-256 file from [GitHub Releases](https://github.com/Onmaynec/ForgeDB/releases/tag/v1.12.0). Rust is not required for prebuilt binaries. Use new directories for these examples.

### Windows (PowerShell)

Verify the downloaded checksum as described in [Quickstart](docs/QUICKSTART.md).

```powershell
Expand-Archive .\forgedb-v1.12.0-windows-x86_64.zip -DestinationPath .\forgedb-cli
Set-Location .\forgedb-cli
.\forgedb.exe put .\data hello world --sync
.\forgedb.exe get .\data hello
.\forgedb.exe doctor .\data --deep
```

### Linux

```sh
sha256sum -c forgedb-v1.12.0-linux-x86_64.tar.gz.sha256
tar -xzf forgedb-v1.12.0-linux-x86_64.tar.gz
./forgedb put ./data hello world --sync
./forgedb get ./data hello
./forgedb doctor ./data --deep
```

These commands create a database, write hello=world and verify it. get, scan and doctor open an existing database read-only; a mistyped path does not create a new store.

## Rust API

Minimum supported Rust: **1.89** (edition 2024). Pin a published Git tag (v1.12.0 shown; check GitHub Releases for newer published versions):

```toml
[dependencies]
forgedb = { git = "https://github.com/Onmaynec/ForgeDB.git", tag = "v1.12.0" }
```

```rust
use forgedb::{Database, Options, Result, WriteOptions};

fn main() -> Result<()> {
    let db = Database::open("./data", Options::default())?;
    db.put(b"balance:42", b"100", WriteOptions::sync())?;

    let mut tx = db.begin_transaction()?;
    assert_eq!(tx.get(b"balance:42")?, Some(b"100".to_vec()));
    tx.put(b"balance:42", b"150")?;
    tx.delete(b"pending:42")?;
    tx.commit(WriteOptions::sync())?;

    assert_eq!(db.get(b"balance:42")?, Some(b"150".to_vec()));
    db.close()
}
```

The crates.io name forgedb belongs to an unrelated project. This engine is not yet published on the registry. See the [registry publication plan](docs/REGISTRY.md).

## CLI and FQL

The examples below assume forgedb is on PATH. Use ./forgedb or .\\forgedb.exe when running from an extracted archive.

```sh
forgedb cf create ./data users
forgedb cf list ./data
forgedb cf put ./data 1 user42 Alice --sync
forgedb cf get ./data 1 user42
forgedb scan ./data
forgedb fql ./data "GET hello" --read-only
forgedb shell ./data
```

Use the actual numeric family ID from cf list; 1 is illustrative. FQL accepts one command per line. BEGIN, COMMIT and ROLLBACK apply to the selected family; a whole script is not one transaction. For binary values, use the Rust API, FQL binary literals or logical archives.

[FQL](docs/FQL.md) · [Transactions](docs/TRANSACTIONS.md) · [Column families](docs/adr/0015-column-family-isolation.md)

## Backup and recovery

```sh
forgedb doctor ./data --deep
forgedb recovery-plan ./data
forgedb stats ./data
forgedb export ./data ./backup.fdbk
forgedb restore ./backup.fdbk ./restored-data
forgedb doctor ./restored-data --deep
```

Logical export preserves visible binary keys and values with CRC32C. Restore requires a new directory. Family names survive; numeric IDs may change. The Rust export_archive API captures a consistent MVCC snapshot of an open group; archive-verify validates an archive without opening a database. CLI export requires the source lock to be available. doctor and recovery-plan do not repair data. GC only removes proven retired SSTs that are no longer in use or active; unknown files are not automatically deleted.

[Recovery](docs/RECOVERY.md) · [Logical archive format](docs/formats/LOGICAL_ARCHIVE_V1.md)

### Incremental backups (v1.8.0)

```sh
forgedb backup-create ./data ./copies 1
forgedb put ./data status updated --sync
forgedb backup-create ./data ./copies 2
forgedb backup-list ./copies
forgedb backup-verify ./copies 2
forgedb backup-restore ./copies 2 ./restored
```

Start with an existing closed database and new copies/restored paths. The first generation is a full copy; later generations reuse unchanged SSTs after SHA-256 verification. Each generation preserves journals, metadata, UUIDs and numeric IDs of active families. Keep the whole chain. [Guide](docs/INCREMENTAL_BACKUP.md)

### Point-in-time recovery (v1.9.0)

```sh
forgedb put ./shop order pending --sync
forgedb pitr-init ./shop ./history
forgedb put ./shop order paid --pitr ./history
forgedb delete ./shop order --pitr ./history
forgedb pitr-log ./history
forgedb pitr-restore ./history ./before-delete --point 1
forgedb get ./before-delete order
```

For a new database, point 1 restores paid before the deletion. Supply --pitr on each write, or use ColumnFamilies::open_with_pitr in Rust. Select a point by number, Unix milliseconds or family batch end. A transaction is restored as a whole. Archiving requires Sync and a fixed set of families. [Guide](docs/POINT_IN_TIME_RECOVERY.md)

### Journal rotation and retention (v1.10.0)

In a separate fresh directory, enable PITR V2 with an explicit segment size:

```sh
forgedb put ./shop-rotated order pending --sync
forgedb pitr-init ./shop-rotated ./rotated --segment-points 1000
forgedb put ./shop-rotated order paid --pitr ./rotated
forgedb pitr-segments ./rotated
forgedb pitr-prune ./rotated --keep-segments 7
```

Pruning keeps at least seven recent segments if available. Deletion requires --apply. ForgeDB creates and verifies a new base snapshot before pruning; retained point numbers remain stable. Ordinary pitr-init still creates PITR V1. [Retention guide](docs/PITR_RETENTION.md) · [Release notes](docs/releases/V1.10.0.md)

## Performance and compatibility

Group commit combines overlapping Sync writes into one WAL V1 frame; each participant is acknowledged only after sync and publication. Transactions and NoSync/DisableWal use separate paths. Parallel SST reads, segmented cache, B-tree seek, unique-key Bloom construction and bounded prefetch improve reads without altering disk formats. Bulk load is atomic per chunk, not across the whole input. In v1.4.0, Windows reads from the same SST serialized on a file-position lock; v1.11.0 introduces positional reads.

In the recorded v1.4.0 benchmark on one Linux system (two trials, 2026-11-29), four concurrent Sync writers with group commit achieved about 2.51× throughput and four readers after compaction without grouping about 4.61× versus v1.3.0. These are limited measurements, not universal guarantees or evidence of superiority over other engines.

[Benchmark methodology](docs/BENCHMARK_ENGINES.md) · [Raw JSON](docs/benchmarks/V1.4.0-linux-x86_64.json) · [Performance Engine II](docs/PERFORMANCE_ENGINE_II.md)

ForgeDB 1.x defaults to WAL V1, SSTable V1, CURRENT/IDENTITY V1 and CF_REGISTRY V1. MANIFEST V1 is readable and migrates to V2 on writable open through safe CURRENT publication. Unknown future versions are rejected. Back up the closed database before upgrading. SSTable V2 RLE is unreadable by versions before 1.7.0; use logical export and restore into a new directory for downgrade.

### Current limitations

- No network SQL server, encryption at rest or replication. Families retain independent sequence timelines. The coordinated batch API provides atomic Sync writes; PITR-bound catalogs reject coordinated commits.
- Native ranges are opt-in and require a compatible reader; legacy incremental/PITR paths reject them. Bounded range deletion continues to use point tombstones. See [migration and recovery](docs/releases/V1.12.0-STORAGE-INTEGRATION.md).
- One maintenance worker per writable open; no shared queue across all families or parallel compaction installation.
- Resource limits cover accounted structures and participating databases, not all process RSS or file descriptors.
- CRC32C detects corruption but is not encryption or authentication. Process-crash tests do not establish power-loss safety.
- Background maintenance and shared budgets are opt-in via open_background and open_with_resources.

[Compatibility](docs/COMPATIBILITY.md) · [Durability](docs/DURABILITY.md) · [Security](SECURITY.md)

## Build and test

```sh
git clone https://github.com/Onmaynec/ForgeDB.git
cd ForgeDB
cargo build --locked --release -p forgedb-cli
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
cargo test --locked --workspace --doc
cargo doc --locked --workspace --no-deps
```

CI covers Linux, Windows and Rust 1.89, including crash recovery, compatibility, transactions and resource limits.

## Contribute

We welcome developers interested in database internals, Rust, systems programming, testing, documentation and reproducible benchmarking.

- [Good first issues](https://github.com/Onmaynec/ForgeDB/labels/good%20first%20issue)
- [Help wanted](https://github.com/Onmaynec/ForgeDB/labels/help%20wanted)
- [Contribution guide](CONTRIBUTING.md) and [code of conduct](CODE_OF_CONDUCT.md)
- [Report bugs or propose improvements](https://github.com/Onmaynec/ForgeDB/issues)

Start with a small issue, describe your approach and submit a focused pull request. Correctness and recovery guarantees come first.

## Documentation and releases

English is the primary language for new contributions. Existing technical documents are being migrated; untranslated specifications remain authoritative until reviewed.

[Documentation index](docs/README.md) · [Architecture](docs/ARCHITECTURE.md) · [Options](docs/OPTIONS.md) · [Validation](docs/VALIDATION.md) · [Changelog](CHANGELOG.md) · [Latest release notes](RELEASE_NOTES.md)

| Version | Focus |
|---|---|
| [1.12.0](docs/releases/V1.12.0.md) | Coordinated transactions and native range tombstones |
| [1.11.0](docs/releases/V1.11.0.md) | Read acceleration and grouped writes |
| [1.10.0](docs/releases/V1.10.0.md) | PITR rotation and retention |
| [1.9.0](docs/releases/V1.9.0.md) | Point-in-time recovery |
| [1.8.0](docs/releases/V1.8.0.md) | Incremental physical backups |
| [1.7.0](docs/releases/V1.7.0.md) | Advanced Storage Engine |
| [1.6.0](docs/releases/V1.6.0.md) | Performance & Scalability |
| [1.5.0](docs/releases/V1.5.0.md) | Consistent Backup & Transaction Engine II |
| [1.4.1](docs/releases/V1.4.1.md) | Critical Reliability Patch |
| [1.4.0](docs/releases/V1.4.0.md) | Performance Engine II |
| [1.3.0](docs/releases/V1.3.0.md) | Background Engine |
| [1.2.0](docs/releases/V1.2.0.md) | Durability & Recovery |
| [1.1.0](docs/releases/V1.1.0.md) | Resource Governor |
| [1.0.1](docs/releases/V1.0.1.md) | Maintenance & Reliability |
| [1.0.0](docs/releases/V1.0.0.md) | Stable GA |

The workspace contains seven crates: forgedb, forgedb-cli, forgedb-core, forgedb-fs, forgedb-wal, forgedb-sstable and forgedb-manifest. External engine comparisons live in a separate benchmark workspace.

## License

[MIT](LICENSE).
