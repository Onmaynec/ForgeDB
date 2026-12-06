# ForgeDB v1.5.0 — Consistent Backup & Transaction Engine II

Крупный стабильный выпуск: согласованное резервное копирование, расширенные
транзакции и исправления технического аудита.

## Согласованное резервное копирование

- `ColumnFamilies::snapshot_all`: один логический срез семейств при продолжающейся записи.
- `export_archive`, `export_snapshot`, `verify_archive`, `restore_archive`; CLI `archive-verify`.
- Подробный `ArchiveDetails`, сверка ожидаемого каталога и логических данных; readback восстановленной базы после закрытия.
- Лимиты архива/записей/семейств/стадии восстановления, общий Resource Governor, progress/cancel.
- Атомарный no-replace rename на Linux/Windows и sync родителя. Никакой перезаписи существующей цели.

## Transaction Engine II

- Opt-in Serializable isolation в одной семье, защита от write skew и phantom reads.
- Ограниченные forward/reverse/prefix scans с собственными puts/deletes.
- Savepoints, частичный rollback, FQL-команды и CLI flag.
- После close операции транзакции отклоняются; пустой commit больше не выдаёт ложный успех.

## Диагностика и надёжность

- `doctor --json` — версионированный машиночитаемый отчёт.
- Одноразовые CLI put/delete отклоняют `--disable-wal`; библиотечный режим сохранён.
- Регрессии каталога и архивов: write/sync/rename/disk-full, process crash, гонки назначения, отмена и ресурсные отказы.
- Эталонная MVCC-модель и воспроизводимые мутации WAL/MANIFEST/SST/CF/Archive.
- Совместимость с предыдущими стабильными релизами, включая v1.4.1.

Без новых внешних зависимостей и без изменений форматов хранения.
Поддерживаемые цели публикации — Linux и Windows x86-64, Rust 1.89+.
Атомарные межсемейные транзакции, PITR, шифрование и репликация не входят в выпуск.
Перед обновлением сохраните физическую копию закрытой базы и проверьте её.

[Руководство](docs/CONSISTENT_BACKUP.md) · [Транзакции](docs/TRANSACTION_ENGINE_II.md) · [Диагностика](docs/DIAGNOSTICS_JSON.md).
