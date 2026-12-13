# ForgeDB v1.11.0 — Read Acceleration and Grouped Writes

In seven paired tests on a 100 MB database on a Linux test system, the median full warm scan decreased from 249 ms to 101 ms compared with v1.10.0. Results may differ on other hardware or with a different SST layout.

## Reads

- Positional reads on shared SST handles on Windows, independent offsets and tests for concurrent reads of the same file.
- Adaptive adjacent-block reads in both directions, eight-byte CRC32C processing, fewer copies in iterators and MultiGet, and faster repeated LRU hits.
- The new Rust method `Database::with_value` processes a value directly in a decoded SST block. Values in MemTable use a copy.

## Writes

- Optional `with_write_pipeline` extends Group Commit. Configure queue bounds, overload behavior and the number of frozen MemTables within a single WAL budget.
- WAL encoding reuses a buffer. Transactions do less work under the lock. Added `bulk_load_owned` and `import_sorted_sst`. Imports assign local sequence numbers and acknowledge individual batches.
- Long compaction sequences periodically retire obsolete files. Non-overlapping tables promoted automatically between intermediate levels may retain their physical SST.

## Compatibility and measurements

Live database, WAL, SST and PITR V1/V2 formats are unchanged. No migration is required. Synchronous writes are acknowledged only after successful WAL synchronization. The new grouping and freezing modes remain disabled for ordinary opens.

- [Methodology, commands and GitHub Actions profiles](docs/BENCHMARK_MATRIX.md)
- [Measured results, limitations and raw data](docs/benchmarks/v1.11.0/README.md)
- [Write and import configuration](docs/WRITE_PATH.md)
