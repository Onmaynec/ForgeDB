# ADR 0030 — Координация Column Families и точные предикаты

**Статус:** принято в v1.7.0.

## Контекст
Отдельный WAL и sequence space каждой family обеспечивают backward compatibility,
но ранее resident children накапливались. Serializable v1.5 имел family-wide
fence, из-за которого непересекающиеся writes конфликтовали.

## Решение
`ColumnFamilies::open_coordinated` связывает shared ResourceGovernor с cap
named handles (default дополнительный). Registry mutex охватывает admission,
release и lifecycle; при заполнении слота выбирается idle child в порядке ID.
Arc wrapper, inner transaction handle, snapshot registry и process LOCK lease
защищают активные чтения. Eviction сначала flushes обе memtable generations,
включая DisableWal, затем sync/close; ошибка оставляет child resident.
Catalog snapshot и physical checkpoint требуют все slots сразу; заранее
отклоняют count выше cap. `maintain` обрабатывает ограниченное число families
по ID, с явным продолжением. Каждая операция является отдельной durable
границей; общее обслуживание не выдаётся за cross-family transaction.

Для Serializable track successful requested intervals (даже пустой результат
и limit, обрезающий строки; limit=0 не создаёт dependency). Bounds и count
ограничены batch limits; identical intervals deduplicated. Savepoint rollback
не забывает прочитанные зависимости. Commit под прежним writer gate проверяет
raw mutations newer than begin в memtables и relevant SST blocks, а не только
видимые latest values. Tombstone retention для active horizons уже сохраняет
нужные версии; version lease не даёт GC удалить input при validation.
Disjoint changes больше не forcing retry. No global predicate locks;
конфликт означает retry всего application transaction.

## Межсемейная атомарность: отдельный проект
Два независимых WAL нельзя безопасно сделать атомарными двумя fsync:
crash между ними публикует только одно семейство. Lock всех writers решает
видимость процесса, но не persisted crash atomicity. Возможны единый
catalog WAL (глобальный sequence + family ID в batch + replay all families)
или durable two-phase coordinator (prepare intents per family, root commit
decision, idempotent install, read barrier, coordinator GC после checkpoint).
Первый проще доказать, но меняет физический layout и migration; второй
сохраняет child storage по большей части, требует новых records, recovery
ordering, lock hierarchy, conflict and uncertain-commit semantics. Нельзя
реализовать через существующие V1 batch frames без reader feature fencing.
До отдельного ADR и fault matrix не обещаем mixed-family write atomicity.
