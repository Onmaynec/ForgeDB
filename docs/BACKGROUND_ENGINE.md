# Фоновый движок ForgeDB v1.3.0

[Документация](README.md) · [ForgeDB](../README.md)

## Включение

Новый режим opt-in, чтобы не менять поведение существующих приложений и CLI. Обычные `Database::open` и `open_with_resources` остаются synchronous. `ColumnFamilies` по-прежнему открывает синхронные базы; общий scheduler между families — отдельная будущая задача.

```rust
use forgedb::{BackgroundOptions, Database, Options, WriteOptions};
use std::num::NonZeroU64;

fn main() -> forgedb::Result<()> {
    let db = Database::open_background(
        "./data",
        Options {
            memtable_size: 8 * 1024 * 1024,
            wal_file_size: 8 * 1024 * 1024,
            ..Options::default()
        },
        BackgroundOptions {
            io_bytes_per_second: NonZeroU64::new(64 * 1024 * 1024),
        },
    )?;
    db.put(b"key", b"value", WriteOptions::sync())?;
    db.request_background_flush()?;
    db.wait_for_background()?;
    if let Some(stats) = db.background_stats() {
        println!("{stats:?}");
    }
    db.close()
}
```

Для общего ResourceGovernor используйте `open_background_with_resources(path, options, governor, background)`. Один worker принадлежит одному writable open. Read-only не запускает worker. В v1.3.0 оба `max_background_flushes` и `max_background_compactions` обязаны быть равны 1 для фонового режима; значения выше отклоняются до открытия файлов. Для прежних синхронных open validation не меняется.

## Очередь и backpressure

- Очередь содержит максимум два coalesced запроса: flush и compaction. Повторный запрос устанавливает тот же бит, не выделяет новый job и не клонирует batch.
- Одновременно выполняется максимум одна maintenance задача (flush, compaction или относящийся к ней GC). Параллельная установка compaction результатов не допускается; persisted MANIFEST владеет только current/previous WAL.
- При 75% `memtable_size` либо достижении `wal_file_size` после успешной записи — запрос на flush. WAL-size — мягкий порог, не разрезает атомарный batch, не является жёстким disk quota. При восстановлении previous WAL он ставится в очередь первым.
- Worker синхронизирует старый WAL, публикует rotation edit, замораживает immutable и открывает новую mutable. Построение SST выполняется вне state mutex. Во время работы читаются обе memtable и текущая версия SST.
- После flush запрашивается leveled compaction. Один plan за раз, между plans переоценивается приоритет: pending previous WAL/flush прежде обычного compaction, при L0 stop — compaction раньше новых flush (кроме pending generation).
- При L0 slowdown сохраняется ограниченная задержка записи; при stop writer ждёт снижения L0. При memtable ResourceLimit — один запрос/ожидание flush и один retry до WAL append, без частичной публикации. Oversized batch и исчерпание общего бюджета по-прежнему могут вернуть ResourceLimit. Stop/cancel/failure пробуждают waiters.
- `put/delete/write` и transaction commit сохраняют один public write gate. Worker не захватывает его; compaction read/build/fingerprint I/O и pacing не держат state mutex. Короткие MANIFEST/WAL sync boundaries всё ещё могут задерживать запись.

Публичные `flush` и `compact_range` остаются синхронными: в background режиме берут write gate, затем maintenance gate, завершают pending и mutable поколения и выполняют соответствующий compaction. Checkpoint и GC координируются с тем же maintenance gate; `gc_plan` ждёт стабильную topology. Ручные maintenance операции могут блокировать writers и не throttled. `request_background_flush` асинхронен, `wait_for_background` ждёт принятые jobs, но не форсирует маленькую mutable memtable. Для явного durable flush всех записей используйте `flush()`.

## Streaming merge и I/O

Compaction heap содержит один internal key на source; каждый SST cursor держит индекс и один decoded block. MVCC retention проходит ключи в canonical порядке, сохраняет newest, версии новее oldest snapshot и первую версию не новее snapshot. Один user-key group никогда не разделяется между outputs. Номер каждого output durable reserve в MANIFEST **до** записи, готовый файл sync+rename+dir sync. Все outputs устанавливаются одним edit после записи retirement intent. Длительное чтение fingerprints journal и GC происходит вне DB state mutex при сохранении maintenance exclusion.

`max_compaction_bytes` ограничивает сумму physical input sizes и оценку удерживаемых cursor/index/chunk entries; output builder удерживает текущий chunk, а metadata завершённых outputs — до installation. Большая группа одного ключа может превысить target SST size, но не проходит за budget. Это оценка отдельных структур, не точный лимит heap/RSS: transient decoder/builder allocations, metadata, allocator и caller memory отдельно. Shared ResourceGovernor продолжает учитывать admission/FD/cache/iterator/memtable leases.

`BackgroundOptions::io_bytes_per_second` задаёт pacing оценок байтов: immutable memory charge для flush, physical input bytes перед compaction cursor и fingerprint, retained output entry bytes перед построением SST, recorded retired size перед GC fingerprint. Пауза прерывается cancel/shutdown. Это логический rate limit допуска работы; не точный device bandwidth/IOPS, metadata/WAL fsync, kernel buffers и повторные reads могут отличаться. По умолчанию pacing отключён. Транзакции и ручное обслуживание не ограничиваются этим rate.

## Ошибки, отмена и завершение

- Ошибка фонового job публикуется в `background_stats().last_error`; новые writes получают `BackgroundFailure`, ранее подтверждённые writes не превращаются в ошибку. Чтения остаются доступны. Recoverable ошибка (например SST rename) допускает `retry_background`; fatal WAL/MANIFEST error не сбрасывается, нужен reopen. GC failure после installation остаётся best-effort и видна отдельно.
- `cancel_background()` снимает queued jobs, кооперативно отменяет до установки результата и ждёт безопасной границы. Уже начатая durable publication завершается. Если flush уже rotated, pending immutable и previous WAL остаются authoritative. Если compaction успела создать выходные файлы/retirement intent, inputs всё ещё live, outputs остаются unproven orphan; reserved numbers не переиспользуются; небезопасной автоматической очистки нет.
- `close()` сначала останавливает приём задач и будит stalled writes, отменяет queued work, прерывает pacing, join-ит worker **до** синхронизации writers и закрытия core. Текущий короткий I/O/syscall нельзя прервать программно, так что это не жёсткий deadline. Последний public/transaction handle при drop также join-ит worker. Активный iterator по-прежнему удерживает LOCK.
- Close не обещает flush любой RAM: `DisableWal` до durable SST может быть потерян; `Sync` сохраняет прежнюю WAL durability. Для полного drain сначала `flush()` или запрос+ожидание. При неудачном close worker остаётся остановленным; writers и LOCK сохраняются для retry close, новые записи не допускаются.
- Очередь и метрики in-memory, не новый persisted формат. После restart scheduler заново оценивает pending WAL/L0 debt.

## Диагностика и тестирование

`background_stats()`: queued bits, running task, completed jobs/plans, cancellations, hard-pressure stalls, estimated I/O bytes, peak merge bytes, failures и GC failures. Снимок один на open handle; счётчики не сохраняются. Offline CLI doctor/stats не показывает живой worker другого процесса.

CI проверяет конкурентный write/read/scan/transaction, shutdown при hard pressure, cancellation после создания SST и retirement intent до installation, fault injection, повторное открытие, shared ResourceGovernor, snapshots, прошлые persisted formats. Benchmark:

```bash
python scripts/benchmark_background.py --writes 6000
python scripts/benchmark_background.py --writes 6000 --sync
```

Один source компилируется против тега v1.0.0, текущего synchronous API и background API. Одинаковые 512-byte values, 1024 keys, параметры LSM, режим durability и Rust toolchain. Публикуются P50/P95/P99 latency put, admission throughput и время с финальным flush. Замеры зависят от ФС и машины; нет SLA или обещания ускорения каждого workload. См. [BENCHMARK_BACKGROUND.md](BENCHMARK_BACKGROUND.md).
