# Архитектура ForgeDB 1.x

[Документация](README.md) · [ForgeDB](../README.md)

## Назначение

ForgeDB — встраиваемый key-value storage engine с LSM-структурой и собственными persisted-форматами. Порядок приоритетов: корректность записи и восстановления, проверяемые ограничения ресурсов, совместимость файлов и только затем производительность.

## Схема движка

```text
Приложение на Rust / CLI / FQL
               │
               ▼
     Database / ColumnFamilies
               │
               ├── WriteBatch → WAL → mutable / immutable memtable
               ├── Snapshot → MVCC / VersionSet → SSTable read pool
               └── Flush / compaction → SSTable → MANIFEST / CURRENT
                                     │
                                     ▼
                          FileSystem / LOCK / IDENTITY
```

Каждая именованная Column Family использует собственные WAL, LSM и
последовательность версий. Общий Resource Governor подключается явно.

## Состав workspace

| Crate | Ответственность |
|---|---|
| `forgedb-core` | ключи, sequence numbers, WriteBatch, Limits, ошибки |
| `forgedb-fs` | FileSystem, native I/O, LOCK, IDENTITY |
| `forgedb-wal` | WAL V1, numbered generations, CRC32C, replay |
| `forgedb-sstable` | SSTable V1, block index, Bloom filter, reader/builder |
| `forgedb-manifest` | CURRENT, MANIFEST V1/V2, VersionEdit, persisted file topology |
| `forgedb` | публичный Database API, memtables, snapshots, VersionSet, iterator, flush, compaction, inventory, verify |
| `forgedb-cli` | команды для разработчика поверх публичного API |

`forgedb-core` не зависит от подсистем хранения. WAL и SSTable не принимают решений об уровне LSM, а MANIFEST хранит authoritative topology. CLI не обходит публичный API.

## Runtime

Публичный `Database` экспортирует `StreamingDatabase`. С v1.0.1 runtime разделён на `database/mod.rs` (состояние, запись, recovery, flush), `database/streaming.rs` (публичный API, scan, транзакции) и `database/compaction.rs` (планирование и установка compaction). Обычные дочерние Rust-модули заменяют прежний `include!`, не меняя публичных типов или persisted-форматов.

Внутреннее состояние хранит:

- mutable MVCC memtable и необязательную pending immutable memtable;
- current WAL writer и writer MANIFEST;
- `ManifestState` и текущий `Arc<VersionSet>`;
- следующий и последний опубликованный sequence;
- признак fatal write failure и `flush_in_progress`;
- нативную эксклюзивную блокировку каталога.

`SnapshotRegistry` отслеживает живые snapshot handles и oldest active sequence. Закрытие удерживает mutex состояния, синхронизирует оба writer-а и только после успеха публикует `closed`. Ошибка sync не удаляет writer handles и не освобождает LOCK; после получения mutex выполняется дополнительная проверка `closed`. Read-side I/O и активные итераторы удерживают отдельную ссылку на LOCK, чтобы новый open не мог удалить используемые файлы. Ссылки освобождаются после чтения, окончания scan или drop iterator.

## Путь записи

Операции `put`, `delete` и `write` направляются в единый borrowed-batch write path. Под mutex выполняются validation, резервирование sequence range, preflight mutable memtable, WAL append и, для `Sync`, синхронизация. Только после успешной WAL boundary изменения публикуются в memtable. Если preflight отклоняет batch из-за `memtable_memory`, публичный wrapper (включая commit после conflict validation) делает один synchronous flush/retry либо ожидает background flush под write gate; oversized batch будет отклонён повторно без частичной публикации.

`DisableWal` допускает потерю неподтверждённого на диске состояния при аварийном завершении. Полный контракт: [WRITE_PATH.md](WRITE_PATH.md) и [DURABILITY.md](DURABILITY.md).

## Путь чтения

Чтение учитывает текущий sequence или зарегистрированный snapshot. Источники: mutable memtable, pending immutable memtable, затем файлы актуального immutable `VersionSet` — L0 в порядке от новых к старым и non-overlapping L1+.

Публичный `scan` использует merge iterator и block-at-a-time SST cursors. Reader удерживает ссылку на выбранную версию LSM на время работы. Подробности: [READ_PATH.md](READ_PATH.md).

## Cache and indexed point lookup

`VersionSet` использует проверенный SSTable index/Bloom filter для snapshot-aware point reads и optimistic conflict validation. `BlockCache` держит bounded декодированные data blocks; физический `TableReader` хранит проверенные header/footer/index/filter/properties, не загружая весь SST; native handles выдаются из общего read pool. Data blocks читаются по offsets с проверкой CRC32C. File identity и lifetime reader защищены отдельно от resident handle, поэтому GC ждёт всех readers (в том числе старых snapshot iterators). Публичный `cache_stats()` показывает hits/misses/evictions для декодированных blocks. Range scan использует block-at-a-time cursor через общий SST handle pool.

Подробности: [CACHE_AND_PERFORMANCE.md](CACHE_AND_PERFORMANCE.md).

## Flush и compaction

Flush синхронизирует current WAL перед rotation, фиксирует новые номера файлов, создаёт immutable SSTable и публикует новую L0-топологию через synced MANIFEST edit. Recovery различает current и previous WAL поколения.

Leveled compaction выбирает L0→L1 или Ln→Ln+1, строит outputs и публикует их единым MANIFEST edit. До installation authoritative остаются inputs, после durable installation — outputs. В opt-in режиме один worker выполняет compaction/flush вне write gate; её входные SST могут быть удалены best-effort после synced MANIFEST edit только при отсутствии reader references. Ошибки unlink не меняют успешность durable compaction, повторная попытка доступна через явный cleanup. Правила: [COMPACTION.md](COMPACTION.md).

## Persisted-файлы

```text
LOCK                  эксклюзивная системная блокировка
IDENTITY              UUID базы, формат V1
CURRENT               имя актуального MANIFEST, формат V1
MANIFEST-*.log        authoritative edits/snapshot, reader V1/V2, writer V2
WAL-*.log             current/previous WAL V1
SST-*.sst             immutable SSTable V1
TEMP/                 временные файлы сборки
```

Reader отклоняет неизвестные future versions. Writable open старого MANIFEST V1 публикует новый V2 через crash-safe замену CURRENT, без изменения V1 in-place. Подробности: [COMPATIBILITY.md](COMPATIBILITY.md).

## Текущие границы 1.x

- один public write gate и эксклюзивный process lock; shared read-only opens не поддерживаются;
- optimistic transactions предоставляют snapshot isolation, но не serializable isolation;
- compaction streaming k-way merge, one opt-in maintenance worker;
- automatic soft-pressure flush в opt-in; ручные операции synchronous;
- range tombstones отсутствуют (reverse iterator доступен с v1.4.0);
- best-effort retired SST cleanup после compaction и restart-aware GC через durable retirement journal; unproven orphan SST не удаляются;
- `table_cache_capacity` ограничивает resident SST read pool; opt-in ResourceGovernor охватывает participating opens; один background slot на writable DB;
- backup, unknown и user files normal recovery не удаляет.

Подробности фонового режима: [BACKGROUND_ENGINE.md](BACKGROUND_ENGINE.md).

## История реализации

Эти разделы описывают решения отдельных выпусков; применимые текущие
ограничения приведены выше и в специализированных руководствах.

### Performance Engine II (v1.4.0)

Caller-led opt-in group commit использует общий writer gate и один стандартный WAL V1 frame на concurrent Sync group. SST pool admission/LRU держит shared mutex только до pin; Unix readers независимы по offset, Windows file mutex локален одному SST. 1–16 cache shards разделяют точный суммарный byte budget. MultiGet captures one sequence/version; reverse merge и bounded read-ahead используют существующие cursor/lease contracts. Подробности: [PERFORMANCE_ENGINE_II.md](PERFORMANCE_ENGINE_II.md).

### Column Families v0.7.0

`ColumnFamilies` управляет одним legacy default database root и зарегистрированными named child database roots. Каждая family — независимая LSM/WAL топология с собственными snapshots, read/write gates, MVCC sequence numbers и process lock. Это **не** multiple column families внутри одного физического WAL/SST/MANIFEST.

Слой `column_families.rs` хранит реестр `CF_REGISTRY V1` (`FGCFREG1`, CRC32C, next_id, ID↔name) в `.forgedb-column-families/REGISTRY`. Создание: инициализация child DB → close/sync → полная запись временного registry → sync → atomic rename → sync directories → publication in-memory. Drop удаляет запись из registry только после close child, каталог оставляет orphan. Snapshot и transaction относятся к одному child DB; cross-family atomic batch не поддерживается.

Default API `Database::open` по-прежнему читает/пишет только прежние файлы корневой базы. Миграции WAL V1/SSTable V1/MANIFEST V2 нет. Новый интерфейс и CF registry документированы в [ADR 0015](adr/0015-column-family-isolation.md) и [CF_REGISTRY V1](formats/CF_REGISTRY_V1.md).

### FQL V1 / CLI query layer (v0.8.0)

Модуль `crates/forgedb-cli/src/fql.rs` содержит отдельный bounded lexer/parser и FQL session. Любая операция сначала полностью преобразуется в AST, затем исполняется через `ColumnFamilies`. One-shot `fql`, shell из stdin и file script используют один executor. FQL не знает внутреннего layout SSTable/MANIFEST и не вводит новые persisted-файлы.

`BEGIN/COMMIT` переиспользует optimistic `Transaction` текущей named family; `USE/CREATE/DROP` и `SCAN` до COMMIT запрещены. В интерактивной сессии неправильный statement не прерывает работу; в скрипте fail-fast с номером строки. Незавершённый BEGIN откатывается при выходе; уже committed прежние строки скрипта не откатываются.

Парсер ограничивает statement 64 KiB, число токенов 512, `SCAN` — 100 строк по умолчанию, максимум 10 000. Binary literal поддерживает quoted escapes и `X'HEX'`, вывод GET/SCAN обратимо экранируется. Формат FQL описан в [FQL.md](FQL.md), проектные решения — в [ADR 0016](adr/0016-fql-cli.md).

### Native SST handle pool (v0.8.1)

`TableHandlePool` находится в `forgedb-sstable`. В `VersionSet::open` каждый SST metadata/header/index/filter/properties проверяется синхронно, после чего initial FD закрывается, а `TableReader` получает общий `Arc<TableHandlePool>`. Shared pool переживает публикацию новых поколений `VersionSet` и используется добавленными через flush/compaction readers.

После cache miss на data block общий pool mutex обеспечивает atomic LRU decision и exclusive seek/read. При reopen проверяются физический размер файла, DatabaseId/SST number, header checksum и sequence range; data block CRC32C не изменяется. Дескриптор выселяется до открытия следующего, поэтому pool residency не превышает `table_cache_capacity`. Это исторический контракт до v1.4.0: теперь pool mutex защищает admission, а не callback I/O. См. [Performance Engine II](PERFORMANCE_ENGINE_II.md).

Reference-aware deletion использует `Weak<TableReader>` для старых поколений, а не OS handles. Когда reader больше не жив, перед `remove_file` cached FD закрывается; это необходимая последовательность для Windows. Неизвестные orphan SST после restart не удаляются.

**Историческая граница v0.8.1:** до v0.8.2 потоковые cursor и compaction inputs не входили в point pool; актуальный контракт ниже. См. [ADR 0017](adr/0017-bounded-sst-handle-cache.md) и Issue #31.

### Streaming cursor и compaction input FD pooling (v0.8.2)

Публичный `Database::scan` создаёт `SstEntryCursor::open_pooled`. При инициализации файл всё ещё полностью проходит проверку SST V1 header/footer/index/filter/properties и первого блока, но сразу после этого исходный FD закрывается. Cursor сохраняет index и один текущий data block, а следующие блоки читает через shared `TableHandlePool::with_reader` (с v1.4.0).

Пул уже используется всеми поколениями `VersionSet`. Старые iterators удерживают `Arc<VersionSet>` (и `Arc<TableReader>`), а LRU eviction не освобождает право владения SST. Поэтому reference-aware cleanup по-прежнему защищает Windows-путь удаления retired SST.

С v0.8.2 compaction inputs использовали `read_entries_pooled` на основе cursor; с v1.3.0 непосредственно используют streaming cursors, а не `fs::read` всего SST: физические handles читают блоки через общий pool. До v1.3.0 compaction merge материализовал записи; теперь merge потоковый; `max_compaction_bytes` контролирует объём. Read-only deep verify и output SST builder живут отдельно.

**Ресурсный контракт:** `table_cache_capacity` ограничивает resident File внутри одного SST read pool, но не кратковременные validation opens, SST writers, WAL/MANIFEST/LOCK или отдельные named child bases. См. [ADR 0018](adr/0018-streaming-sst-handle-leases.md). Ограничение относится к обычному open; общий добровольный бюджет доступен с v1.1.0. См. [Resource Governor](RESOURCE_GOVERNOR.md).

### Performance Engine v0.9.0

Пул native SST File handles теперь содержит два согласованных индекса: `BTreeMap<file_number, CachedHandle>` и `BTreeSet<(access, file_number)>`. `with_file` обновляет обе структуры под общим mutex; eviction берёт `lru.iter().next()` вместо линейного обхода. Стоимость выбора victim O(log N), hit требует обновления индексного ключа O(log N). TTL отсутствует, физические readers всё ещё закрываются до Windows remove_file.

В merge iterator `advance_source` проверяет строго возрастающий `InternalKey` без клонирования value. `consume_item` клонирует `TableEntry` только если запись первая видимая MVCC-версия данного user key; остальные записи валидируются и продвигаются без копирования value. Semantics tombstones и snapshot сохранены.

Transaction conflict detection `VersionSet::latest_sequence_after` использует L0 newest-first с sequence pruning; на непересекающихся L1+ выполняет `partition_point` по `largest_user_key`, выбирая один кандидат. Предварительно `VersionSet::validate` подтверждает disjoint ranges L1+, поэтому переход корректен.

При streaming scan `VersionSet::files_for_scan()` выдаёт borrowed iterator, а не `files_in_read_order()` с клонированным `Vec<TableHandle>`. Фильтрация SST range выполняется перед созданием `SstEntryCursor`; `DbIterator` удерживает VersionSet lease как и прежде. Это снижает transient allocations, не превращая O(N) проверку диапазона в binary seek.

Контракты/границы: [ADR 0019](adr/0019-performance-engine.md), [performance benchmark](PERFORMANCE_BENCHMARK.md). Нет изменений persisted WAL/SST/MANIFEST/CF_REGISTRY или глобальной FD-квоты.

### Stable GA v1.0.0: binary-pruned SCAN и переносимые архивы

Начиная с v1.0.0 `OwnedRange::pruning_bounds` отдаёт консервативные lower/upper user-key bounds. `VersionSet::files_for_scan` для L0 продолжает newest-first обход пересекающихся SST; для каждого непересекающегося L1+ использует `partition_point` по largest_user_key и `take_while` по smallest_user_key. Точные Included/Excluded semantics проверяет `OwnedRange::overlaps` до открытия cursor. Это O(log N + K) candidate planning для каждого L1+ уровня, без изменения владельца `VersionSet` или формата SSTable.

Логический экспорт — часть CLI, а не физического storage engine. `archive.rs` последовательно читает видимые `ColumnFamilies` на отдельных MVCC snapshots, формирует LOGICAL_ARCHIVE V1, CRC32C checksummed поток записей, публикует временный файл через sync+hard_link. `restore` читает строго ограниченные records, проверяет ключи в возрастающем порядке и trailing checksum, записывает данные в **отдельный staging database directory**, закрывает WAL до публикации через rename. Независимость WAL разных families сохраняется — глобального mixed-family checkpoint нет.

`doctor` — read-only пара `RecoveryPlan::inspect` и `verify`; поэтому не подменяет recovery plan автоматическим удалением неизвестных файлов.

См. [ADR 0020](adr/0020-stable-ga-portable-archive.md), [archive format](formats/LOGICAL_ARCHIVE_V1.md), [GA readiness](GA_READINESS.md).
