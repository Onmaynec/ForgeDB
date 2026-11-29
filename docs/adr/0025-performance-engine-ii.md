# ADR 0025 — Bounded group commit и parallel SST reads

Статус: принято для v1.4.0.

## Контекст

v1.3.0 вынес maintenance в фоновый worker, но каждый Sync writer отдельно выполнял WAL sync, memtable seek шёл линейно, общий SST pool mutex удерживался при I/O. Нужны параллельность чтения и amortization fsync без ослабления crash recovery и ресурсных квот.

## Решение

1. Additive opt-in group commit: caller-leader, bounded queue, FIFO внутри drain, один V1 frame на согласованную группу. Не объединять transactions (write-write conflict validation), NoSync/DisableWal; сохранять preflight и fatal-on-I/O.
2. Arc pin FD leases. Pool mutex для LRU/reopen/admission, Unix read_at; Windows fallback на локальный cursor lock. Condvar ждёт освобождения pin; ни временного oversubscription, ни premature eviction. Сохранять старые VersionSet/LOCK leases.
3. Fixed-byte segmented cache с 1–16 shards, без глобального admission lock. Суммарный budget прежний; imbalance и bypass большого блока приняты как компромисс.
4. B-tree memtable seeks, dedup Bloom keys, binary point block positions, MultiGet на единой visible sequence, reverse merge с проверкой порядка/visibility, bounded adjacent read-ahead и chunked bulk load.
5. Persisted WAL/SST/MANIFEST/CF/archive layouts без изменений. External engine benchmark отдельный Cargo workspace с pinned dependencies; основной workspace dependency-free.

## Последствия

Группировка может ухудшить single-writer latency; включается явно. Grouped requests получают общий результат и journal frame; uncertain write не повторять. Одновременная видимость нескольких overlapping writers допустима. Windows same-file cursor остаётся последовательным. Неизвестные orphan файлы и existing GC policy не меняются. Сравнительные результаты публикуются без hard SLA и без заявления полной функциональной эквивалентности движков.
