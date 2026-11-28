# ForgeDB v1.2.0 — Durability & Recovery

Minor-релиз, повышающий надёжность восстановления без изменения существующих storage layouts.

- Strict bootstrap: потерянные CURRENT/IDENTITY не заменяются пустой базой; IDENTITY и WAL header публикуются через staging.
- Проверка глобального порядка WAL sequence относительно live SST и между previous/current поколениями.
- Restart-safe SST GC с durable retirement journal, проверкой UUID, CRC32C, live topology и reader leases; unknown и подменённые файлы сохраняются.
- Явный MANIFEST checkpoint с durable reservation и atomic CURRENT switch.
- CLI `doctor --deep`, `recovery-plan`, `stats`, `gc --dry-run/--apply`, `checkpoint`.
- Fault-injection I/O, аварийный выход subprocess на storage boundaries, модель потери WAL suffix, seeded recovery и parser mutation tests.

**Совместимость:** существующие API и основные persisted layouts сохранены; добавлен optional документированный sidecar `.forgedb-retired`. Проверки совместимости с v1.0.0, v1.0.1 и v1.1.0 входят в CI. Программные тесты не доказывают физическую устойчивость к произвольному power loss. Автоматических checkpoint, удаления старых MANIFEST и salvage нет.

Подробнее: [восстановление](docs/RECOVERY.md), [формат](docs/formats/RETIREMENT_JOURNAL_V1.md), [ADR 0023](docs/adr/0023-durable-retirement-and-checkpoints.md).
