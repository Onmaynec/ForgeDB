# Путь чтения ForgeDB 1.x

[Документация](README.md) · [ForgeDB](../README.md)

## Источники

`Database::get` и `get_with_options` ищут последнюю видимую версию ключа. Внутренние ключи упорядочены по column family, user key, sequence по убыванию и value type.

Порядок поиска:

1. mutable MVCC memtable;
2. pending immutable memtable во время или после WAL rotation;
3. L0 SSTables, от новых к старым;
4. L1+ SSTables из `VersionSet`, с non-overlapping key ranges внутри каждого уровня.

Tombstone возвращает отсутствие значения и скрывает все более старые версии. Отсутствие ключа отличается от tombstone только внутри движка.

## Snapshots

`Database::snapshot()` фиксирует последний опубликованный sequence и регистрирует lease в `SnapshotRegistry`. При чтении с `ReadOptions::from_snapshot` версии с большим sequence невидимы. Snapshot из другого open handle или другой базы не принимается.

Привязка snapshot к активному registry необходима для retention при compaction; детали: [SNAPSHOTS_AND_MVCC.md](SNAPSHOTS_AND_MVCC.md).

## Range scan

Публичный `Database::scan(range, read_options)` создаёт forward merge iterator с границами и limit:

- memtable entries подготавливаются как in-memory cursors;
- SSTable `SstEntryCursor` удерживает индекс и один текущий data block;
- iterator объединяет источники по internal-key ordering, учитывает snapshot, tombstones и bounds;
- `Arc<VersionSet>` удерживает выбранное поколение файлов на протяжении чтения.

Range scan не загружает все SSTables целиком. В v1.12.0 memtable cursors удерживают только одну запись при создании; для сканов без limit дальше допускается ограниченное окно до 16 записей и 8 KiB учётной памяти для ограниченных диапазонов, до 32 записей и 16 KiB для полных сканов. При недостатке общего бюджета курсор продолжает чтение по одной записи. An exact inclusive single-key range seeks directly to the snapshot-visible mutation in each memtable without retaining layer pins; one charged owned entry (including a tombstone) is kept per memtable. SST cursor moves owned entries directly from its decoded block when it is the only merge source; CRC, ordering and block leases are unchanged. Блокировки слоя не удерживаются между вызовами iterator; snapshot visibility сохраняется. `scan_reverse` с v1.4.0 использует обратный порядок блоков, `scan_prefix` строит binary bounds, `scan_prefetch` выполняет bounded adjacent read-ahead. MultiGet захватывает один MVCC snapshot/version. См. [Performance Engine II](PERFORMANCE_ENGINE_II.md).

## Индексный поиск и кэш

В v0.6.0 обычный point read проверяет Bloom filter и SSTable index, затем декодирует только data blocks, которые могут содержать искомый user key. Поиск продолжается между блоками, если версии ключа занимают несколько физических blocks. Непересекающиеся L1+ ranges выбираются бинарным поиском.

Декодированный block может сохраняться в bounded LRU-кэше; предел задаёт `block_cache_size` (0 отключает кэш). `cache_stats()` возвращает hits/misses/evictions, bypasses и учтённые resident bytes. С v0.6.2 физический `TableReader` удерживает random-access handle, но не буферизует весь SSTable: header/footer/index/filter/properties проверяются при открытии, данные — по запросу с CRC32C. Range scan использует отдельный streaming cursor и удерживает поколение VersionSet. Счётчик cached bytes не ограничивает память index/filter, временные buffers или число открытых файлов.

Подробно: [CACHE_AND_PERFORMANCE.md](CACHE_AND_PERFORMANCE.md).

## Проверка и ошибки

Перед возвратом данных проверяются ограничения ключей, принадлежность snapshot и применимые persisted-форматы. Проверка checksums управляется `ReadOptions`. Повреждённый live SSTable не маскируется чтением других файлов.

Read-only open получает эксклюзивный LOCK, выполняет recovery без изменения файлов и отклоняет write/flush/compaction. Несколько процессов не открывают один каталог одновременно.

Подробности физического размещения: [COMPACTION.md](COMPACTION.md) и [FILE_INVENTORY_AND_VERIFY.md](FILE_INVENTORY_AND_VERIFY.md).

## Жизненный цикл чтения (v1.0.1)

Чтение SST за пределами state mutex удерживает ссылку на native LOCK. Scan владеет VersionSet и LOCK до исчерпания результата, достижения limit, ошибки или drop. Успешный `Database::close()` закрывает API для новых операций и синхронизирует writers, но повторное открытие того же каталога вернёт Busy, если активный читатель ещё не завершён. Такой reader может закончить работу со своим исходным snapshot.

## Чтение в 1.11

`Database::with_value(key, options, |value| ...)` возвращает
`Result<Option<R>>`. Для отсутствующего ключа или видимого tombstone
возвращается `None`. Для SST на время вызова удерживается ссылка на блок
вместе с версией. Callback получает `&[u8]` без копирования значения из блока.
Промах кэша всё ещё требует I/O, проверки CRC и декодирования. Для MemTable
берётся копия до освобождения mutex. Callback можно использовать повторно
для обращения к той же базе. Долгий callback откладывает освобождение блока.

```rust
let length = db.with_value(b"photo", Default::default(), |v| v.len())?;
```

Обычные неограниченные проходы без общего governor постепенно расширяют
окно чтения от одного блока до восьми. Суммарный размер объединённого чтения
не превосходит 128 КиБ. Крупный одиночный блок читается отдельно.
Обратный проход читает непрерывный диапазон одним запросом, после чего
проверяет блоки в обратном порядке. В памяти декодирован один текущий
блок на курсор. При явном `scan_prefetch` с governor под дополнительные
закодированные байты запрашивается резерв. При отказе читается один блок.
Для короткого прохода передавайте `ReadOptions::limit`.

В Windows `seek_read` может менять позицию системного дескриптора. Каждый
запрос задаёт собственное смещение, а операции с общим курсором File
остаются под эксклюзивной блокировкой. Попадания в самый свежий блок
или дескриптор не перестраивают дерево LRU.
