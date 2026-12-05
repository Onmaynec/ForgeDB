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

Range scan не загружает все SSTables целиком, но memtable entries в v0.4.0 материализуются при создании iterator. `scan_reverse` с v1.4.0 использует обратный порядок блоков, `scan_prefix` строит binary bounds, `scan_prefetch` выполняет bounded adjacent read-ahead. MultiGet захватывает один MVCC snapshot/version. См. [Performance Engine II](PERFORMANCE_ENGINE_II.md).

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
