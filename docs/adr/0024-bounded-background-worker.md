# ADR 0024 — Один ограниченный фоновый maintenance worker

**Статус:** принято в v1.3.0.

## Контекст

Синхронный auto-flush/compaction увеличивает tail latency, а текущий MANIFEST V2 содержит только current/previous WAL. Параллельные compaction installations требуют независимой проверки конфликтов диапазонов и отдельной политики ресурсов.

## Решение

- Additive opt-in `Database::open_background` и вариант с ResourceGovernor; прежние opens остаются совместимыми.
- Один worker на writable DB, два coalesced request bits, одна pending immutable memtable. Flush получает приоритет до L0 stop; hard-pressure backpressure через Condvar; cancellation и shutdown будят waiters до попытки взять write gate.
- Worker не владеет public write gate. Ручное обслуживание использует порядок write gate → maintenance gate → state; queue mutex не удерживается при входе в storage state. Worker выполняет maintenance gate → state, обновляет очередь после выхода из storage state. Shutdown join до освобождения LOCK.
- Streaming heap merge с сохранением MVCC и output groups; durable per-output number reservation, synced retirement intent и один installation edit. Cancellation проверяется до этого edit. GC hashing вне state mutex.
- Логический I/O pacing, metering и sticky errors с explicit retry только recoverable состояния.

## Последствия

Persisted форматы неизменны. Существующие API и синхронное поведение сохраняются. В background режиме max_background_* должны равняться 1; process-wide worker pool, parallel compaction, точный device IOPS limit, автоматический salvage не заявляются. Cancelled outputs являются conservative orphans. Тесты моделируют аварии процесса и I/O failures, не обещают физическую устойчивость к произвольному power loss.
