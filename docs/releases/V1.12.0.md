# ForgeDB v1.12.0 — Coordinated Transactions and Native Range Tombstones

ForgeDB 1.12.0 adds cross-family atomic writes and native MVCC range deletion, improves streamed scans, and strengthens storage and release validation.

## Storage and transactions

- `ColumnFamilies::write_atomic` and `write_atomic_if_snapshot` commit coordinated batches with Sync durability, staged participant WAL records, a durable coordinator decision and recovery before exposure. Existing single-family transactions remain unchanged.
- `delete_range_native` and `delete_range_native_if_snapshot` persist half-open range tombstones without enumerating point keys; reads, snapshots, conflict checks and compaction respect interval visibility.
- New formats are explicitly fenced. Older binaries reject unresolved coordinated transactions and native-range identities. Finish catalog recovery before downgrade; use verified logical export/restore for native ranges.
- PITR-bound catalogs reject cross-family commits; legacy incremental/PITR paths reject native range features. Physical checkpoints and logical archives remain supported. Consult the storage integration record before enabling these features.

## Performance and reliability

- Bounded MVCC scan read-ahead, direct ownership of decoded SST entries, and exact-key snapshot seeks reduce copying and full-scan memory.
- Linux/Windows paired benchmarks and Sync engine comparisons passed; the Linux native 100 MB matrix also completed. Observed warm mutable full-scan times improved, with individual point/write tail latency deviations retained in the report. These results are workload-specific, not a production SLA.
- Dedicated 1/10/100 GiB, 12/24-hour soak profiles, full-interval latency histograms, amplification and verified private Linux SST cache eviction.
- Unix/Windows mutable leaf-file and hard-link checks, PITR stale-plan recovery regression, English persisted-format review, offline registry packaging and API-compatibility gates.
- Encryption at rest and replication were evaluated in ADR 0037; neither is implemented. Crates.io publication remains separate.

## Validation and release

- The maintainer confirmed completion and acceptance of the outstanding long-run, performance, security, registry-readiness and issue-review gates on 2026-12-25. Detailed external results were not supplied to this repository; prior measured diagnostics and their limitations remain available without inventing additional measurements.
- The stable release workflow repeats full CI and verifies deterministic Windows/Linux archives, SHA-256, SPDX SBOM and Sigstore provenance before publishing.
- [Storage protocol, recovery and migration](https://github.com/Onmaynec/ForgeDB/blob/v1.12.0/docs/releases/V1.12.0-STORAGE-INTEGRATION.md)
- [Performance evidence and limitations](https://github.com/Onmaynec/ForgeDB/blob/v1.12.0/docs/releases/V1.12.0-PERFORMANCE-VALIDATION.md)
- [Release acceptance record](https://github.com/Onmaynec/ForgeDB/blob/v1.12.0/docs/releases/V1.12.0-ACCEPTANCE.md)

## Кратко на русском

Атомарные Sync-пакеты между семействами, нативные интервальные удаления с MVCC, оптимизированные ограниченные итераторы, усиление проверки файлов и сборок. Старые форматы сохраняются; новые возможности используют явные version fences. Для отката нативных диапазонов — проверенный логический экспорт и восстановление. Шифрование, репликация и публикация в crates.io не входят в этот выпуск.
