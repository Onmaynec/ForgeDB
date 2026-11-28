# ADR 0021 — жизненный цикл чтения и patch-обслуживание

Статус: принято для v1.0.1.

## Контекст

SST-пул повторно открывает файлы по пути. Старый scan удерживал VersionSet, но не native LOCK. После close новое открытие базы могло выполнить compaction и cleanup, не зная о старых читателях. Transaction commit при memtable limit не имел ограниченного retry обычных записей. Release workflow был привязан к номеру v1.0.0.

## Решение

- Native LOCK принадлежит `Arc<NativeLockGuard>`; state владеет основной ссылкой. Методы, читающие файловые данные после выхода из state mutex, захватывают lease под тем же mutex. Scan владеет lease вместе с VersionSet; сначала освобождаются cursor/VersionSet, затем LOCK. Закрытие синхронизирует writers, закрывает API и освобождает основную ссылку. Новая база не открывается до окончания всех leases. Ошибка sync не удаляет writer/LOCK.
- Public close использует тот же write gate, что commit. Commit валидирует конфликты и продолжает под одним gate, повторяя только preflight-отказ `memtable_memory` один раз после синхронного flush. WAL failure не повторяется.
- Runtime разбит на дочерние модули; persisted layouts и public signatures не меняются.
- Исходные Git package names остаются прежними. Для registry используется отдельный генерируемый workspace с alias dependencies и namespaced packages; исходные manifests запрещают случайную публикацию.

## Последствия

Успешный close больше не гарантирует мгновенное освобождение LOCK при активном чтении. Уже начатый scan остаётся валидным, а новые методы возвращают Closed. Для немедленного reopen следует завершить или удалить все активные iterators. Это не блокировка вызывающего close и не глобальная FD quota.

Прежние файлы читаются без миграции. Нет новых persisted полей, cross-family atomicity или background workers.
