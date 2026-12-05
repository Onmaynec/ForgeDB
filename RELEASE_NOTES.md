# ForgeDB v1.5.0 — Consistent Backup & Recovery

> В разработке. Это проект release notes, не опубликованный выпуск.

## Реализовано в develop (этапы 1–3)

- Согласованный `ColumnFamilies::snapshot_all` и snapshot-aware point/range reads.
- Фиксация состава каталога, MVCC leases, защита group close/drop.
- Регистрация обычного snapshot под state mutex.
- Регрессии cross-family visibility, catalog lifecycle, flush и compaction.

- Library API онлайн-экспорта, проверки и staged restore LOGICAL_ARCHIVE V1.
- `archive-verify`, статистика записей/байтов, единый валидатор и защита staging.
- Round-trip, corruption, лимиты, lifecycle regression и backup smoke.

## Этап 4 — приёмка

- Полная проверка Linux/Windows/MSRV и обратной совместимости v1.0–1.4.
- Никакой публикации до зелёного CI и финальной ревизии.

[Проект v1.5.0](docs/CONSISTENT_BACKUP.md) · [ADR 0026](docs/adr/0026-consistent-family-snapshots.md).
