# Параметры ForgeDB 1.x

[Документация](README.md) · [ForgeDB](../README.md)

Значение по умолчанию — не доказательство того, что параметр управляет указанным ресурсом. При обычном открытии `ColumnFamilies` каждый child DB получает собственные ресурсы и кэш: это не общий лимит RAM/FD. При `open_with_resources` участвующие базы разделяют явно переданный [Resource Governor](RESOURCE_GOVERNOR.md). Ниже приведена текущая граница реализации.

| Параметр | Состояние | Фактическое действие |
|---|---|---|
| `memtable_size` | используется | Ограничивает projected mutable memtable; публичные записи и transaction commit при его достижении делают один synchronous flush/retry либо ожидание фонового flush и retry |
| `block_cache_size` | используется | Лимит decoded-block LRU point-read cache, `0` отключает хранение |
| `table_cache_capacity` | используется частично | LRU лимит resident SST File handles для GET, последующих data blocks streaming scan и compaction inputs одного Database (default 512). Initial metadata validation, SST writers, WAL/MANIFEST/LOCK и sibling Column Families — вне pool |
| `max_background_flushes` | используется в opt-in | Только значение 1 (одна pending immutable generation); выше отклоняется |
| `max_background_compactions` | используется в opt-in | Только значение 1 (одна установка, без parallel compaction) |
| `wal_file_size` | используется в opt-in | Мягкий триггер async flush/rotation после успешного batch |
| `max_compaction_bytes` | используется | Ограничивает physical input bytes и оценку resident cursor/chunk одного compaction job |
| `l0_compaction_trigger` / slowdown / stop | используется | Определяет поведение leveled compaction и write stall; в opt-in work планируется worker-ом |
| `verify_checksums` | используется | Legacy compatibility flag; CRC обычных reads/compaction обязательна |
| `paranoid_checks` | частично зарезервирован | Не заменяет обязательные проверки форматов и инвариантов; не стоит считать его новым strict recovery mode |

После v0.8.2 `Database::table_handle_stats()` и `ColumnFamilies::table_handle_stats(id)` показывают capacity/open_handles, hits/misses, evictions/reopens общего resident SST read pool. Потоковый cursor после инициализации не удерживает собственный File. При initial validation отдельный File может кратковременно сосуществовать с содержимым LRU, а SST writes, WAL/MANIFEST, deep verify и другие базы также не входят в pool. Метрики не являются показателем process-wide FD consumption.

Все параметры сохраняются в публичном `Options` для совместимости API. Не следует заявлять worker concurrency, table-cache residency или bounded total RSS только по наличию соответствующего поля.

Подробнее о cache: [CACHE_AND_PERFORMANCE.md](CACHE_AND_PERFORMANCE.md). Об условиях записи: [WRITE_PATH.md](WRITE_PATH.md). Политика проверок: [VALIDATION.md](VALIDATION.md).

Фоновый режим и отдельный логический I/O rate limit: [BACKGROUND_ENGINE.md](BACKGROUND_ENGINE.md).

## v1.4.0

`GroupCommitOptions` (opt-in через Database::with_group_commit) задаёт max_requests, max_bytes и bounded collection delay. `block_cache_size` теперь делится на 1–16 независимых сегментов, суммарная квота не увеличивается. `ReadOptions::fill_cache=false` запрещает insertion при point/MultiGet miss. Подробно: [Performance Engine II](PERFORMANCE_ENGINE_II.md).

## v1.6.0

Default memtable — 66 MiB; max value 64 MiB. Preflight и профили: [Performance & Scalability](PERFORMANCE_SCALABILITY.md).
