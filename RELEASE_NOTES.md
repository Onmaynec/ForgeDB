# ForgeDB v1.4.0 — Performance Engine II

- Opt-in GroupCommitOptions, bounded caller-led queue; Sync подтверждается после одного обычного persisted WAL V1 frame на группу.
- Pin-aware SST LRU: parallel distinct-file reads на всех поддерживаемых ОС, Unix positional same-file reads. Строгий FD cap.
- Segmented decoded-block cache, реальный fill_cache policy, B-tree memtable lookup, Bloom по уникальным user keys, binary seek внутри decoded block.
- MultiGet, binary prefix scans, streaming reverse iterator, bounded adjacent prefetch, chunked bulk_load.
- Тесты group sync failure, одновременных writers и MultiGet, snapshot/tombstones, pinned handles, cache policies и совместимости v1.0.0–v1.3.0.
- Независимый benchmark workspace для ForgeDB, RocksDB, redb, Fjall; сравнительные измерения Sync workloads.

Существующие APIs и persisted layouts сохраняются. Grouping только opt-in, транзакции/NoSync/DisableWal не группируются; Windows per-file cursor lock остаётся. Bulk load атомарен по chunk, не по целому input. Read-ahead bounded synchronous; сравнения performance зависят от машины/FS/workload.

[Детали](https://github.com/Onmaynec/ForgeDB/blob/v1.4.0/docs/PERFORMANCE_ENGINE_II.md) · [Benchmark](https://github.com/Onmaynec/ForgeDB/blob/v1.4.0/docs/BENCHMARK_ENGINES.md) · [ADR 0025](https://github.com/Onmaynec/ForgeDB/blob/v1.4.0/docs/adr/0025-performance-engine-ii.md)
