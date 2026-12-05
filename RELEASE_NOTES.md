# ForgeDB v1.5.0 — Consistent Backup & Recovery

> В разработке. Это проект release notes, не опубликованный выпуск.

## Реализовано в develop (этап 1)

- Согласованный `ColumnFamilies::snapshot_all` и snapshot-aware point/range reads.
- Фиксация состава каталога, MVCC leases, защита group close/drop.
- Регистрация обычного snapshot под state mutex.
- Регрессии cross-family visibility, catalog lifecycle, flush и compaction.

## Планируемые этапы

- Library API онлайн-экспорта, проверка и staged restore LOGICAL_ARCHIVE V1.
- CLI-диагностика, совместимость с v1.4.0, проверки ошибок и бенчмарки.
- Полная приёмка Linux/Windows/MSRV до публикации.

[Проект v1.5.0](docs/CONSISTENT_BACKUP.md) · [ADR 0026](docs/adr/0026-consistent-family-snapshots.md).
