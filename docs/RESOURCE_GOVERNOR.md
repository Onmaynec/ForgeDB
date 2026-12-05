# Resource Governor (v1.1.0)

[Документация](README.md) · [ForgeDB](../README.md)

## Подключение

Один `Arc<ResourceGovernor>` передаётся всем `Database::open_with_resources` и `ColumnFamilies::open_with_resources` данного приложения. Фасад CF передаёт его default и всем создаваемым/lazy opened named families. `Database::resource_governor` возвращает тот же Arc. Для старого `Database::open` ничего менять не нужно.

`ResourceLimits::default()`: 1024 descriptor slots (512 cached SST, 16 reserved; остальные ordinary noncached), 256 MiB memtable, 256 MiB resident decoded block cache, 128 MiB SST metadata, 128 MiB scan residency, 512 MiB maintenance admission. Все memory budgets независимы; можно настроить каждый. Глобальные cache capacities замещают локальные `Options::table_cache_capacity` и `block_cache_size` при opt-in open; прочие Options (включая memtable_size/max_compaction_bytes) продолжают действовать.

## Контракт FD

- SST read pool: отдельная фиксированная partition, общая для participating DB, старых VersionSet и cursors. Canonical directory + SST filename изолируют одинаковые file numbers и копии баз. LRU выселяет FD до открытия следующего. Переоткрытие валидирует length/header/identity/sequence, data checksum — как раньше.
- Остальные native open получают RAII permit перед вызовом ОС. Покрыты LOCK, IDENTITY/CURRENT, WAL/MANIFEST, validation, cursor init, SST output, deep verify, CF registry и listing. Writer, reader и lock возвращают permit после закрытия handle. Отказ open/recovery освобождает ранее полученные permits.
- Directory sync и truncate сериализованы и могут использовать reserved slot, недоступный обычным opens. Это не резерв всей recovery: обычные recovery reads также могут получить ResourceLimit. Обычные opens не блокируются в ожидании budget; возвращают `shared_file_descriptors`. Disk I/O errors сохраняют прежнюю семантику. Reserve не подменяет fsync и не защищает от disk full.
- Сумма resident SST handles и noncached permits не превышает file_descriptors. Разделение static, неиспользованные cache slots не перераспределяются. Требуются минимум один cached slot, один reserved slot и пять ordinary slots. Открытая writable DB удерживает три обычных slots (LOCK/WAL/MANIFEST), read-only — один; оставьте headroom для временных opens/flush и concurrent writers.
- `close` освобождает writer/metadata/memtable charges. LOCK и pinned readers остаются до завершения активного read/iterator. Последний LOCK lease выселяет cache entries каталога до освобождения системной блокировки. При cleanup retired SST закрывается только конкретный путь до удаления.
- **Scope**: только операции участвующих DB. Не учитываются файлы произвольного приложения, прямое использование низкоуровневых crates/NativeFileSystem, CLI архивы вне Database, другие governors, ungoverned opens и внутренние дескрипторы ОС/библиотек. Для общей квоты в приложении все DB должны использовать один governor. Это не системный RLIMIT_NOFILE и не автоматический process-wide default.

## Контракт памяти

| Бюджет | Что учитывается |
|---|---|
| memtable_bytes | Та же оценка entry charge, что локальный memtable_size. Mutable, pending immutable и replay; batch lease приобретается до WAL append, move при rotation без двойного счёта. |
| block_cache_bytes | Shared LRU residency декодированных entries, включая key/value bytes. Bypass oversized blocks; активные Arc после eviction вне cache residency. |
| table_metadata_bytes | Оценка retained TableReader index/filter/reader. Lease прикреплён к TableHandle и разделяется поколениями VersionSet; новые readers проверяются до публикации версии. |
| iterator_bytes | Копии memtable sources, оценка cursor index и resident decoded blocks. Новый block charge принимается до замены старого, на переходе могут учитываться оба. |
| maintenance_bytes | Admission для flush (оценка объёма pending/mutable clone) и compaction/deep verify (резерв configured max_compaction_bytes на операцию). Не является измерением фактической peak working memory. |

Memory budgets не являются allocator/RSS limit. Не включают произвольные возвращённые values, caller batches/transaction write sets, metadata MANIFEST/CF registry, snapshot registry, служебные ключи LRU, transient decoder/encoder allocations до проверки charge, allocator overhead, полный process heap. С v1.3.0 compaction streaming; verify и transient builder/decoder allocations не являются точным memory limit. Резерв — admission, не доказательство точного RAM upper bound. Не обещаем улучшение latency или RSS.

## Давление и диагностика

`ResourceGovernor::stats()` возвращает `used`, `peak`, `capacity`, `rejected` per budget; shared cache hits/misses/evictions/reopens/bytes и active/waiting SST reads, critical I/O waiters. Снимки независимы, а не глобальный atomic snapshot. `Database::cache_stats` и `table_handle_stats` для opted-in DB показывают shared pool. Normal admission fail-fast, очереди и автоматического cross-DB flush нет.

При shared memtable pressure выполняется не больше одного локального flush/retry до WAL append (включая transaction commit). Если budget заняла другая база, отказ может сохраниться; вызывающий код может освободить/flush другой handle и повторить новую операцию. Ошибка transaction commit сохраняет прежний Failed state. ResourceLimit при scan init/advance освобождает ресурсы при завершении/drop iterator; отказ при flush до установки SST сохраняет pending WAL/immutable data. Отказ из compaction может последовать после успешного flush; проверяйте результат и не повторяйте уже подтверждённые записи без идемпотентности.

Пример и regression tests: `crates/forgedb/tests/resource_governor.rs`. Совместимость persisted formats не меняется; background worker можно opt-in подключить через `Database::open_background_with_resources`; один per-DB worker, не общий process-wide worker pool.

## v1.4.0

Pinned SST handles входят в cached_sst_handles; eviction не закрывает активный File. При всех pinned handles новых открытий нет, read ждёт Condvar. Cache shards суммарно не превышают общую byte capacity. При scan_prefetch один дополнительный encoded block резервирует iterator lease; при отказе выполняется обычное чтение. Подробнее: [Performance Engine II](PERFORMANCE_ENGINE_II.md).
