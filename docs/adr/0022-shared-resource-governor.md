# ADR 0022 — общий opt-in Resource Governor

**Статус:** принято для v1.1.0.

## Контекст

Per-database handle pool (#31) не ограничивает количество файлов нескольких баз/CF и transient validation/write handles. Per-DB memtable/block cache также не ограничивают суммарное давление.

## Решение

- Не ломать публичный struct Options и старый open. Новый Arc governor передаётся явно; CF наследуют его. Нет global singleton с неожиданными лимитами для старого кода.
- Разделить FD cap на shared resident SST LRU и RAII noncached permits. Critical directory sync/truncate сериализованы и имеют reserved headroom. Отказ обычного admission — ResourceLimit без ожидания под state mutex.
- Ключи общего LRU используют путь в canonical database directory; LOCK lease выселяет записи перед unlock. Дубликаты identity на разных путях не смешиваются; cleanup конкретного SST не выселяет файлы других DB.
- Separate memory categories: memtables charge до append/replay, shared decoded cache, retained metadata leases, scan leases, conservative maintenance admission.
- Во время compaction verified output reader переходит в pooled mode сразу, не удерживает по File на каждый output до установки MANIFEST. Старые VersionSet и scan сохраняют существующие reference-aware retention semantics.
- Persisted formats без изменений. Не добавлять фоновые workers и не менять CF storage layout.

## Последствия

Static partitions могут не использовать весь физический budget; fail-fast требует headroom и политики retry приложения. Mutex shared SST pool сериализует native reads. Memory metrics — estimates/admission, не RSS. Автоматическое объединение неуправляемых открытий не входит в этот minor; границы перечислены в [контракте](../RESOURCE_GOVERNOR.md).

## Проверки

Regression: two stores, identical file numbers, named CF, pressure & rollback, failed reopen, active scan after close, concurrent GET/SCAN/flush/compaction, Windows-safe directory removal. CI явным запуском проверяет 2048 SST с cached capacity 2 и RLIMIT_NOFILE 32; Ubuntu/Windows stable и Rust 1.89 проверяют обычный suite.
