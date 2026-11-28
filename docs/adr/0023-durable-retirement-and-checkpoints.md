# ADR 0023 — Durable retirement и MANIFEST checkpoint

**Статус:** принято в v1.2.0.

## Контекст

Process-local retirement queue не доказывает после restart, что orphan SST был удалён из authoritative topology. Потеря CURRENT не должна приводить к созданию пустой базы. Длинный MANIFEST усложняет recovery.

## Решение

- Durable checksummed retirement intent перед MANIFEST installation. GC перепроверяет authoritative topology, reader lifetime и fingerprint; после unlink синхронизирует каталог до удаления intent.
- Явный checkpoint резервирует номер durable edit и публикует обычный V2 snapshot через CURRENT; неопределённый результат I/O переводит writer в fatal state.
- Strict bootstrap, sequence validation между WAL generations и live SST, read-only diagnostics.
- Test-only fault injection в реальных I/O paths и subprocess exit на storage boundaries; bounded seeded mutations без заявления о физическом power loss.

## Последствия

Новый optional sidecar описан в [RETIREMENT_JOURNAL_V1](../formats/RETIREMENT_JOURNAL_V1.md), основные форматы неизменны. Fingerprint требует чтения retired SST и журнал ограничен по размеру; GC не угадывает происхождение файлов. Старые MANIFEST остаются, автоматической ротации и continuous coverage-guided fuzzing нет.
