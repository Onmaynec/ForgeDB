# Документация ForgeDB

<img src="assets/forgedb-logo.png" width="720" alt="ForgeDB">

**v1.12.0 — Координированные транзакции и нативные диапазоны** · справочник по библиотеке и CLI.

[README проекта](../README.md) · [GitHub Releases](https://github.com/Onmaynec/ForgeDB/releases) · [История изменений](../CHANGELOG.md)

Начните с первого запуска, затем выберите раздел по задаче. Документы
отдельных выпусков и ADR фиксируют решения своей версии; актуальные
руководства описывают контракт ForgeDB 1.x. Закрытая как отложенная задача
не означает, что соответствующая возможность реализована.

## Начало работы

- [Первый запуск на Windows и Linux](QUICKSTART.md)
- [CLI troubleshooting (English)](CLI_TROUBLESHOOTING.md)
- [Сайт ForgeDB на GitHub Pages](../site/README.md)
- [FQL V1: команды, скрипты и консоль](FQL.md)
- [Настройка движка и лимитов](OPTIONS.md)
- [Миграция к стабильному API](MIGRATION_TO_V1.md)
- [Подготовка Rust-пакетов к публикации](REGISTRY.md)

## Архитектура и API

- [Advanced Storage Engine: управление families, транзакции и checkpoints](ADVANCED_STORAGE_ENGINE.md)

- [Схема движка, модули и жизненный цикл](ARCHITECTURE.md)
- [Атомарная запись и фиксация WAL](WRITE_PATH.md)
- [Путь чтения и последовательности версий](READ_PATH.md)
- [Исторический обзор LSM read path](LSM_READ_PATH_V1.md)
- [Снимки и многоверсионность](SNAPSHOTS_AND_MVCC.md)
- [Оптимистичные транзакции](TRANSACTIONS.md)
- [Transaction Engine II: Serializable, scans, savepoints](TRANSACTION_ENGINE_II.md)
- [Leveled compaction и сохранение версий](COMPACTION.md)
- [Блочный и дескрипторный кэш](CACHE_AND_PERFORMANCE.md)

## Производительность и ресурсы

- [Матрица нагрузок и обнаружение регрессий](BENCHMARK_MATRIX.md)
- [Результаты измерений v1.12.0](releases/V1.12.0-PERFORMANCE-VALIDATION.md)
- [Результаты измерений v1.11.0](benchmarks/v1.11.0/README.md)
- [Resource Governor: FD и память](RESOURCE_GOVERNOR.md)
- [Background Engine: очередь, backpressure и остановка](BACKGROUND_ENGINE.md)
- [Performance Engine II: группировка WAL и чтение](PERFORMANCE_ENGINE_II.md)
- [Исторический benchmark v0.9.0](PERFORMANCE_BENCHMARK.md)
- [Benchmark фонового режима v1.3.0](BENCHMARK_BACKGROUND.md)
- [Сравнение с RocksDB, redb и Fjall](BENCHMARK_ENGINES.md)

## Надёжность и обслуживание

- [Ротация и очистка архивов PITR](PITR_RETENTION.md)
- [Восстановление на момент времени и архивирование WAL](POINT_IN_TIME_RECOVERY.md)
- [Инкрементальные копии и восстановление по поколениям](INCREMENTAL_BACKUP.md)
- [Consistent Backup & Recovery: руководство v1.5.0](CONSISTENT_BACKUP.md)

- [Гарантии записи и режимы durability](DURABILITY.md)
- [Матрица гарантий](DURABILITY_MATRIX.md)
- [Восстановление, журнал retirement и GC](RECOVERY.md)
- [Инвентаризация, recovery plan и verify](FILE_INVENTORY_AND_VERIFY.md)
- [Совместимость файлов и API](COMPATIBILITY.md)
- [Инварианты и автоматические проверки](INVARIANTS.md)
- [CI, тестирование и приёмка](VALIDATION.md)
- [Политика выпусков](RELEASE_POLICY.md)
- [Исторический критерий первого стабильного выпуска](GA_READINESS.md)
- [Аудит обслуживания v1.0.1](MAINTENANCE_AUDIT.md)
- [Историческая crash matrix v0.2.0](CRASH_RECOVERY_MATRIX_V0.2.md)

## Форматы хранения

Спецификации задают поля, версионирование, контрольные суммы и правила чтения.

- [Persisted Format Specifications — registry, compatibility rules and review checklist](formats/README.md)

- [CF_REGISTRY V1 — реестр именованных семей](formats/CF_REGISTRY_V1.md)
- [CURRENT V1 — ссылка на MANIFEST](formats/CURRENT_V1.md)
- [Internal Key V1 — внутренний ключ](formats/INTERNAL_KEY_V1.md)
- [WAL V1 — журнал записи](formats/WAL_V1.md)
- [SSTable V2 — опциональный RLE](formats/SSTABLE_V2.md)
- [SSTable V1 — блоки, индекс и фильтр](formats/SSTABLE_V1.md)
- [MANIFEST V1 — прежний формат](formats/MANIFEST_V1.md)
- [MANIFEST V2 — топология уровней](formats/MANIFEST_V2.md)
- [Retirement Journal V1 — доказательство устаревания](formats/RETIREMENT_JOURNAL_V1.md)
- [PITR V2 — сегменты и сдвиг базовой точки](formats/PITR_V2.md)
- [PITR V1 — базовая копия, HEAD и STREAM](formats/PITR_V1.md)
- [INCREMENTAL_BACKUP V1 — описи поколений](formats/INCREMENTAL_BACKUP_V1.md)
- [Logical Archive V1 — перенос данных](formats/LOGICAL_ARCHIVE_V1.md)

## Архитектурные решения

ADR описывают контекст, решение и последствия для конкретной версии.

- [ADR 0001: собственный LSM storage engine](adr/0001-lsm-engine.md)
- [ADR 0002: один логический writer](adr/0002-single-writer.md)
- [ADR 0003: глобальные ненулевые sequence numbers](adr/0003-sequence-numbers.md)
- [ADR 0004: один проверяемый кадр на WriteBatch в WAL V1](adr/0004-wal-v1.md)
- [ADR 0005: durability step предшествует видимости в memtable](adr/0005-sync-before-memtable-visibility.md)
- [ADR 0009: persisted I/O проходит через FileSystem](adr/0009-filesystem-abstraction.md)
- [ADR 0010: MANIFEST V2 для persisted L1+ placement](adr/0010-manifest-v2-leveled-files.md)
- [ADR 0011: Optimistic snapshot isolation в v0.5.0](adr/0011-optimistic-snapshot-isolation.md)
- [ADR 0012: Indexed SSTable point reads и ограниченный decoded-block cache](adr/0012-indexed-sst-lookup-and-cache.md)
- [ADR 0013: Консервативное удаление retired SSTables](adr/0013-reference-aware-sst-retirement.md)
- [ADR 0014: Lazy random-access SSTable readers](adr/0014-lazy-sst-readers.md)
- [ADR 0015: Изолированные Column Families без смены SSTable/MANIFEST](adr/0015-column-family-isolation.md)
- [ADR 0016 — FQL V1 поверх CLI](adr/0016-fql-cli.md)
- [ADR 0017 — LRU-кэш дескрипторов для point-read SST](adr/0017-bounded-sst-handle-cache.md)
- [ADR 0018 — Общий SST handle pool для потоковых читателей](adr/0018-streaming-sst-handle-leases.md)
- [ADR 0019 — Performance Engine: индекс LRU и снижение копирований MVCC](adr/0019-performance-engine.md)
- [ADR 0020 — Stable GA, переносимый архив и диагностический CLI](adr/0020-stable-ga-portable-archive.md)
- [ADR 0021 — жизненный цикл чтения и patch-обслуживание](adr/0021-read-leases-and-patch-maintenance.md)
- [ADR 0022 — общий opt-in Resource Governor](adr/0022-shared-resource-governor.md)
- [ADR 0023 — Durable retirement и MANIFEST checkpoint](adr/0023-durable-retirement-and-checkpoints.md)
- [ADR 0024 — Один ограниченный фоновый maintenance worker](adr/0024-bounded-background-worker.md)
- [ADR 0025 — Bounded group commit и parallel SST reads](adr/0025-performance-engine-ii.md)

- [ADR 0026 — Согласованный снимок всех Column Families](adr/0026-consistent-family-snapshots.md)

- [ADR 0029 — Bounded compaction и общий SST codec](adr/0029-bounded-scalability.md)

- [ADR 0030 — Координация families и точные предикаты](adr/0030-coordinated-families-predicates.md)
- [ADR 0031 — SST V2 и range deletion](adr/0031-sst-v2-range-deletion.md)
- [ADR 0032 — Physical checkpoint, incremental и PITR](adr/0032-physical-checkpoints.md)

- [ADR 0033 — Неизменяемые поколения физических копий](adr/0033-incremental-backup.md)
- [ADR 0034 — Архивирование пакетов WAL и восстановление по времени](adr/0034-point-in-time-recovery.md)
- [ADR 0035 — Ротация и сокращение истории PITR](adr/0035-pitr-retention.md)
- [ADR 0036 — Atomic transactions across Column Families](adr/0036-atomic-cross-family-transactions.md)

- [ADR 0037 — Encryption at rest and replication evaluation](adr/0037-encryption-at-rest-and-replication.md)

## История выпусков

Исторические заметки сохранены в исходном виде.

- [JSON-диагностика doctor](DIAGNOSTICS_JSON.md)
- [Performance & Scalability — руководство](PERFORMANCE_SCALABILITY.md)
- [ForgeDB v1.12.0 — Координированные транзакции и нативные диапазоны](releases/V1.12.0.md)
- [ForgeDB v1.11.0 — Ускорение чтения и групповая запись](releases/V1.11.0.md)
- [ForgeDB v1.10.0 — Ротация журналов и хранение резервных копий](releases/V1.10.0.md)
- [ForgeDB v1.9.0 — Восстановление на момент времени](releases/V1.9.0.md)
- [ForgeDB v1.8.0 — Инкрементальные резервные копии](releases/V1.8.0.md)
- [ForgeDB v1.7.0 — Advanced Storage Engine](releases/V1.7.0.md)
- [ForgeDB v1.6.0 — Performance & Scalability](releases/V1.6.0.md)
- [ForgeDB v1.5.0 — Consistent Backup & Transaction Engine II](releases/V1.5.0.md)
- [ForgeDB v1.4.1 — Critical Reliability Patch](releases/V1.4.1.md)
- [ForgeDB v1.4.0 — Performance Engine II](releases/V1.4.0.md)
- [ForgeDB v1.3.0 — Background Engine](releases/V1.3.0.md)
- [ForgeDB v1.2.0 — Durability & Recovery](releases/V1.2.0.md)
- [ForgeDB v1.1.0 — Resource Governor](releases/V1.1.0.md)
- [ForgeDB v1.0.1 — обслуживание и надёжность](releases/V1.0.1.md)
- [ForgeDB v1.0.0 — Stable General Availability](releases/V1.0.0.md)
- [ForgeDB v0.9.0 — Performance Engine](releases/V0.9.0.md)
- [ForgeDB v0.8.2 — Streaming SST Handle Pool](releases/V0.8.2.md)
- [ForgeDB v0.8.1 — SST Handle Cache & Reliability](releases/V0.8.1.md)
- [ForgeDB v0.8.0 — FQL & Interactive Shell](releases/V0.8.0.md)
- [ForgeDB v0.7.0 — Column Families](releases/V0.7.0.md)
- [ForgeDB v0.6.2 — Memory & Reliability](releases/V0.6.2.md)
- [ForgeDB v0.6.1 — Stability and Recovery](releases/V0.6.1.md)
- [ForgeDB v0.6.0 — Cache and Performance](releases/V0.6.0.md)
- [ForgeDB v0.5.0 — MVCC Transactions](releases/V0.5.0.md)
- [ForgeDB v0.4.0 — Leveled Compaction](releases/V0.4.0.md)
- [ForgeDB v0.3.0 — Full LSM Read Path](releases/V0.3.0.md)
- [ForgeDB v0.2.0 — SSTable and Flush](releases/V0.2.0.md)
- [Выпуск ForgeDB v0.1.0](releases/v0.1.0.md)

## Разработка

- [Участие в разработке](../CONTRIBUTING.md)
- [Модель угроз и сообщения об уязвимостях](../SECURITY.md)
- [Правила поведения](../CODE_OF_CONDUCT.md)
- [Лицензия MIT](../LICENSE)
- [История изменений](../CHANGELOG.md)
