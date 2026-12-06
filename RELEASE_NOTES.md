# ForgeDB v1.5.0 — Consistent Backup & Transaction Engine II

> В разработке. Это проект release notes, не опубликованный выпуск.

## Реализовано в develop (этапы 1–3)

- Согласованный `ColumnFamilies::snapshot_all` и snapshot-aware point/range reads.
- Фиксация состава каталога, MVCC leases, защита group close/drop.
- Регистрация обычного snapshot под state mutex.
- Регрессии cross-family visibility, catalog lifecycle, flush и compaction.

- Library API онлайн-экспорта, проверки и staged restore LOGICAL_ARCHIVE V1.
- `archive-verify`, статистика записей/байтов, единый валидатор и защита staging.
- Round-trip, corruption, лимиты, lifecycle regression и backup smoke.

## Этап 4 — приёмка backup

- Первый блок прошёл полный CI; финального релиза не было.

## Этапы 5–7 — Transaction Engine II

- Serializable isolation в пределах одной family, point read-write validation и защита от write skew.
- Bounded transaction scans: forward, reverse, binary prefix; собственные puts/deletes имеют приоритет.
- Защита от phantom reads через консервативный family sequence fence; при изменении даже другого ключа требуется retry.
- Savepoints и частичный rollback без WAL до COMMIT; FQL-команды и CLI flag.
- Регрессии empty snapshot, ABA, compaction, resource limits и script execution.

## Финальная приёмка (после завершения разработки)

- Linux/Windows/MSRV, совместимость v1.0–1.4, повторная ревизия release scope.
- Не публиковать v1.5.0 до отдельного решения о выпуске.

[Проект v1.5.0](docs/CONSISTENT_BACKUP.md) · [ADR 0026](docs/adr/0026-consistent-family-snapshots.md).

[Transaction Engine II](docs/TRANSACTION_ENGINE_II.md) · [ADR 0027](docs/adr/0027-transaction-engine-ii.md).
