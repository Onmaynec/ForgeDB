# ADR 0027 — Serializable optimistic transactions and bounded overlay reads

- Статус: принято для develop v1.5.0.
- Зависит от ADR 0026 (coordinated snapshots).

## Контекст

Snapshot isolation допускает write skew, а существующий point-only API ограничивает прикладные сценарии. Необходимо расширить транзакции, не меняя WAL/SST/MANIFEST и не ослабляя совместимость.

## Решение

1. Сохранить default Snapshot. Serializable — явный opt-in одной family.
2. Валидировать union point read/write keys в mutable, pending и pinned SST version под public write gate. Read-only commit проходит validation без WAL.
3. Для успешного range read фиксировать family sequence fence; при любом intervening commit отклонять transaction, включая ограниченные/пустые диапазоны при limit > 0.
4. Merge отсортированного MVCC iterator и последней buffered mutation на ключ. Лимиты результатов и savepoints привязать к существующим batch limits.
5. Savepoint — scoped token и позиция batch. Rollback удаляет suffix и descendants, но сохраняет read dependencies. Release не изменяет writes.
6. Внутренний compaction horizon 0 отличает активный empty snapshot от отсутствия snapshots. Новые tombstones нельзя убрать до окончания такого snapshot.

## Альтернативы и последствия

Точные predicate locks и interval validation снизят ложные конфликты, но требуют отдельного индекса изменений, менеджера диапазонов и анализа памяти. Выбрана консервативная проверка, простая для аудита. Цена — retries при disjoint writes после scan и удержание дополнительной истории активными snapshots. Межсемейные транзакции, retry scheduler и persisted metadata отложены.

## Проверка

Regression: write skew, disjoint points, read-only conflict, absent-key ABA after compaction, range phantom, bounded overlay, nested savepoints, FQL script. Existing WAL atomicity и compatibility tests остаются обязательными.
