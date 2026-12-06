# Аудит обслуживания v1.0.1

[Документация](README.md) · [ForgeDB](../README.md)

## Зависимости

Cargo.lock содержит только семь собственных workspace crates. Внешние registry/git зависимости отсутствуют (проверяемая область — Rust dependency graph, не ОС, компилятор, Python или GitHub runner). Это не доказательство отсутствия всех уязвимостей. С v1.5.0 единственное исключение из запрета `unsafe_code` — малый платформенный модуль атомарного no-replace rename (см. [ADR 0028](adr/0028-archive-publication.md)). В остальном рабочем исходнике запрещены `unsafe_code`, `unwrap_used`, `expect_used`, `panic`, `todo` и `unimplemented` через workspace lint policy. CI проверяет Clippy с `-D warnings`.

## Проверка ошибок и lifetime

- Memtable preflight происходит до append WAL; retry ограничен одним flush, не выполняется после I/O ошибки. При ошибке WAL writer маркируется fatal, неподтверждённая запись не выдаётся за success.
- Close сохраняет writers и LOCK при ошибке sync (старые deterministic fault tests). Public close и commit используют один gate. Активные I/O и scan сохраняют native lease. Повторный open до окончания чтения отклоняется.
- Восстановление, checksum validation и запрет удаления неизвестных orphan SST не изменены. Опасные операции остаются явными.
- Исключён конфликт имени rustdoc: CLI target не генерирует страницу с именем публичной библиотеки.
- Release notes и assets проверяются на соответствие workspace, tag и CLI. Существующие теги не перезаписываются, partial draft не публикуется при несовпадении.

## Остаточные риски

- No process-global FD or RSS limit (#31); общий SST I/O mutex.
- No mixed-family atomicity (#35), отсутствуют background workers.
- Registry packages не опубликованы (#27), даже если proposed names ещё свободны.
- Fault injection для полного disk-full/rename/sync crash matrix, power-loss claims и системный аудит остаются последующими задачами.
- Workflow использует официальные GitHub Actions и Rust toolchain action; pinned major tags не являются immutable SHA. Не утверждается полный supply-chain audit.

Проверки в CI: Linux/Windows stable, MSRV 1.89, rustfmt, Clippy, workspace tests, Rustdoc, release build, benchmarks, реальный roundtrip с v1.0.0. Результаты публикуются в GitHub Actions; документ не объявляет успех неисполненных проверок.
