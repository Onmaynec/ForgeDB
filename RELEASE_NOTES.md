# ForgeDB v1.1.0 — Resource Governor

Minor-релиз со совместимым opt-in API общих бюджетов ресурсов для нескольких открытых баз и Column Families.

- Общий FD budget: RAII permits для WAL, MANIFEST, LOCK, validation, SST outputs, deep verify, directory I/O и registry; отдельная bounded partition для SST handles и резерв для critical sync/truncate.
- Shared LRU SST handles и decoded blocks без коллизий одинаковых file numbers в разных базах.
- Общий учёт mutable/immutable memtable, index/filter, streaming iterator charges и admission синхронного maintenance.
- Fail-fast `Error::ResourceLimit` до WAL append при нехватке memtable budget; leases освобождаются после ошибок, flush, close и завершения pinned reads.
- Метрики used/peak/rejected, resident handles, hits/misses/evictions/reopens, active/waiting SST reads.
- Регрессии Linux/Windows/MSRV, 2048 SST stress в Linux CI с OS FD limit 32.

**Совместимость:** существующий API и persisted layouts сохранены. Общий governor применяется только к открытым с ним базам; `Database::open` остаётся независимым. Memory budgets не являются ограничением общего RSS.

Подробнее: [документация governor](docs/RESOURCE_GOVERNOR.md), [релиз](docs/releases/V1.1.0.md), [ADR 0022](docs/adr/0022-shared-resource-governor.md).
