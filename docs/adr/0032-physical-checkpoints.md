# ADR 0032 — Физические checkpoints, incremental backup и PITR

Физический checkpoint принят. Последующие решения для инкрементальных
копий и PITR зафиксированы в [ADR 0033](0033-incremental-backup.md) и
[ADR 0034](0034-point-in-time-recovery.md). Ниже сохранён исходный проект.

## Full checkpoint
Каталог назначения отсутствует, находится вне source root и имеет существующий
parent. Stage sibling unique; publication no-replace rename + parent sync.
Для группы каталог блокируется, writer gates берутся по ascending family ID,
maintenance gates — в том же порядке. Flush writable families (включая
DisableWal), затем все state locks одновременно; наличие in-progress
maintenance приводит к Busy. Read-only source копирует live WAL в том числе
previous (если есть), без flush. Копируются IDENTITY, CURRENT, active MANIFEST,
точно named WAL и live SST, registry data с next_id; не LOCK, orphan, obsolete,
retirement journal и user files. Источник принадлежит caller, trusted local
filesystem. Файлы regular, отдельные copies, никакого hard-link по умолчанию.
Sync каждого файла/каталога; ограничение bytes/files до копирования файла.
Новая копия read-only opens, проверяет identity/sequence (дополнительно CF IDs)
и все live SST (deep CRC), WAL/MANIFEST валидируются replay. Только после
проверки no-replace publication; failed pre-publication stage удаляется,
post-rename sync failure явно сообщает uncertain durability без удаления target.
Откат = открытие копии в новом каталоге; не перезаписывать живую базу.

## Incremental протокол (не реализован)
1. Неизменяемый checkpoint manifest V1: catalog UUID/namespace, parent digest,
   generation, CF ID+identity, per-CF captured sequence, inventory (relative
   canonical path, length, cryptographic content digest); полный набор
   current mutable metadata/WAL всегда заново. Base/delta content store uses
   digest-addressed blobs; SST reuse только при совпадении полного digest и
   identity/number, не по mtime или имени. Explicit sealed generation.
2. Acquire same barriers; serialize inventory, write missing blobs with
   no-replace + sync; validate sealed parent and chain; publish manifest last.
   Prune только reference-proven unreachable blobs после durable publication.
3. Restore checks chain/digests, rejects traversal/duplicate ids/missing base,
   reconstructs full authoritative tree in sibling stage, deep opens all
   families, compares horizon, publishes no-replace. No hard links to mutable
   files; separate copies/reflinks with independent writes. Limit chain depth,
   files, bytes and allocation before parsing.

## PITR (не реализован)
Full checkpoint is base. Retain immutable archived WAL generations and
append-only captured live segments ending at complete checksum-verified batch
boundaries. Archive every needed segment before allowing local WAL GC.
Catalog records per-family epoch/sequence and root commit boundary; no wall
clock cutoff alone (non-monotonic clocks), no splitting atomic batch. Recovery
selects a validated base and contiguous segments through explicit target
sequence per family (global timestamp needs global commit protocol from ADR
0030). Reject gaps, overlapping sequence ranges, wrong UUID and incomplete
frames; no extrapolation of DisableWal. Restore into stage, replay without
touching source and verify expected sequence + model oracle; publish after
sync. Retention and journal garbage collection require durable manifest.

## Матрица
| Источник | Full physical copy | Incremental/PITR |
|---|---|---|
| V1 SST, старые 1.x | v1.7 reader; старый reader сохраняет V1 совместимость | будущее, новый backup protocol |
| Opt-in V2 SST | reader >=1.7; logical archive для downgrade | future protocol должен сохранять V2 |
| Named families | registry IDs/UUID/sequence, active catalog only | per-family vector, не global atomic |
| Незавершённый flush | writable flush barrier либо read-only previous/current WAL | archive continuity и crash matrix обязательны |

Acceptance full copy: WAL-only, SST V1/V2, DisableWal flush, registry next_id,
unknown file exclusion, no-replace, disk and sync/rename faults, old reader.
Для incremental/PITR ещё нужны реализованный codec, chain corruption и crash
matrix, WAL retention, boundary model и восстановление на реальных тестовых
копиях. Не заявляем поддержку или production готовность.
