# ForgeDB v1.6.0 — Performance & Scalability

Стабильный выпуск: ограниченные планы compaction, снижение стоимости узких чтений,
масштабирование транзакций и проверяемые конфигурации ресурсов. Persisted WAL V1,
SSTable V1, MANIFEST V1/V2, registry V1 и LOGICAL_ARCHIVE V1 остаются совместимыми.

## Исправления и ускорения

- #63: fallback от полного overlap closure к старейшему L0 input, последовательная
  разгрузка нижних уровней, metadata-only promotion без повторной записи SST.
  Для доказуемо вытесненной одно-ключевой таблицы — проверка нового SST и
  durable retirement старого; сохраняются версии, нужные active snapshots.
  Неразрешимый budget всё ещё возвращает явный ResourceLimit.
- #64: default mutable memtable 66 MiB вмещает ранее заявленные 64 MiB значения,
  максимальный ключ и служебные расходы; предварительная проверка размера.
- #71: range-aware B-tree seek, заряд только видимых memtable entries диапазона,
  binary SST index seek в обоих направлениях; повторное использование validated index.
- #72: MultiGet ограничивает сумму всех возвращаемых value bytes (включая дубликаты);
  `multi_get_bounded` позволяет уменьшить лимит для запроса.
- #73: индекс последней собственной mutation без повторного копирования values;
  WAL order и savepoints сохраняются.
- #75: единый SST V1 codec и CRC32C; deep verify читает блоки потоково.
  Обычные reads и compaction больше не отключают checksum по legacy flag.
- #76: внутренний StorageEngine разделён на bootstrap, write_path, flush,
  maintenance и compaction; публичный Database API прежний.
- #77: LowMemory, ReadHeavy, WriteHeavy и проверка парного ResourceLimits.

## Наблюдаемость и проверка

`Database::maintenance_stats` предоставляет накопленные file-size counters;
добавлены focused performance regression gate, churn/amplification smoke,
SHA-pinning внешних Actions, тесты 4 KiB compaction, MVCC и corruption.
#74: метрики и сравнительные churn/cold/warm тесты; при 4 KiB 80/80
successful flushes против 1/80 в v1.5.0, без перезаписи compaction outputs.
См. [методику и ограничения](docs/PERFORMANCE_SCALABILITY.md).

## Границы выпуска

Абсолютная скорость зависит от workload и железа. Метрики не являются полным
учётом OS I/O, RSS или дискового пространства. #80 и #81 продвинуты,
но остаются открыты до сравнительных длительных production-нагрузок,
испытаний на 1/10/100 GiB, расширенного security corpus, SBOM, подписи
и воспроизводимости. Архитектура named families не меняется.
