# ForgeDB v1.3.0 — Background Engine

Совместимый minor-релиз с явно подключаемым фоновым обслуживанием.

- `Database::open_background` и `open_background_with_resources`: один maintenance worker, два coalesced requests без бесконтрольного роста очереди.
- Мягкие пороги mutable memtable и размера WAL; L0 slowdown/stop, приоритет pending flush и compaction, ограниченный retry до WAL append.
- Streaming k-way merge: один decoded block на source, один output chunk, retention MVCC и durable per-output reservation.
- Кооперативная отмена до MANIFEST installation; durable retired SST GC вне state mutex; graceful shutdown с join и пробуждением stalled writers.
- `BackgroundOptions` с логическим I/O pacing, `background_stats`, asynchronous flush request, wait/cancel/retry; sticky фоновые ошибки.
- Регрессии concurrent writers/snapshots, shared governor, fault injection, отмена после output/retirement intent; benchmark P95/P99 против v1.0.0.

**Совместимость:** существующие Rust API, WAL/SST/MANIFEST/retirement journal/CF/archive layouts неизменны. Прежние open и CLI остаются синхронными. В background mode поддерживается ровно один maintenance slot, max_background_* = 1; process-wide worker pool и parallel compaction не заявляются. I/O pacing и memory accounting оценочные; benchmark не SLA.

Подробнее: [фоновый движок](docs/BACKGROUND_ENGINE.md), [benchmark](docs/BENCHMARK_BACKGROUND.md), [ADR 0024](docs/adr/0024-bounded-background-worker.md).
