# Transaction Engine II — ForgeDB v1.5.0

[Документация](README.md) · [ForgeDB](../README.md) · [ADR 0027](adr/0027-transaction-engine-ii.md)

> Исторический контракт v1.5.0. В v1.7.0 family fence заменён точной validation диапазонов; см. [Advanced Storage Engine](ADVANCED_STORAGE_ENGINE.md).

| Этап | Результат | Критерии |
|---|---|---|
| 5. Serializable MVCC | Opt-in validation read/write sets, empty snapshot horizon | Write skew, ABA, missing keys, read-only validation |
| 6. Range reads & savepoints | Forward/reverse/prefix overlay, частичный rollback | Binary ordering, tombstones, last-write-wins, limits, stale token rejection |
| 7. FQL & acceptance | Новые команды, документация и тесты | Linux/Windows/MSRV, backward compatibility, корректность WAL recovery |

## Rust API

```rust
use forgedb::{Database, Options, TransactionIsolation, WriteOptions};

fn main() -> forgedb::Result<()> {
    let db = Database::open("./data", Options::default())?;
    let mut tx = db.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
    let mark = tx.savepoint()?;
    tx.put(b"session:temp", b"draft")?;
    let rows = tx.scan_prefix(b"session:", 100)?;
    assert!(!rows.is_empty());
    tx.rollback_to_savepoint(mark)?;
    tx.release_savepoint(mark)?;
    tx.put(b"session:final", b"ready")?;
    tx.commit(WriteOptions::sync())?;
    db.close()
}
```

`ColumnFamilies::begin_transaction_with_isolation(id, level)` выбирает отдельную family. Старый `begin_transaction()` продолжает использовать Snapshot.

## Serializable

Commit point dependencies: объединение read и write sets; любое committed изменение после BEGIN конфликтует, включая delete, повторную запись тех же bytes и absent-key ABA. Валидация и WAL write выполняются под одним public write gate. Read-only commit также валидируется, но не создаёт WAL record. Собственные writes покрываются write set. После rollback к savepoint ранее прочитанные зависимости остаются.

Любой успешный scan с limit > 0 фиксирует family-wide predicate dependency. Если visible sequence family изменился после BEGIN, commit возвращает `Error::Conflict { keys: vec![] }`. Даже изменение за пределами диапазона приводит к retry; это намеренный correctness-first tradeoff, не точное predicate locking. При конфликте повторяется вся прикладная операция в новой транзакции.

## Range reads

`scan(range, limit)`, `scan_reverse(range, limit)`, `scan_prefix(prefix, limit)` возвращают owned key/value rows. Сортировка бинарная; последний buffered put/delete имеет приоритет над snapshot, delete скрывает ключ. Предел применяется к видимым строкам, не к сырым mutations. Нулевой limit не читает данные и не создаёт predicate dependency. Пустой prefix означает весь keyspace, all-FF prefix не имеет верхней границы.

Результат ограничен `max_batch_operations` строками и суммой payload bytes `max_batch_size`; overlay ссылается на bounded write batch, а snapshot iterator пользуется существующим resource governor. Превышение даёт ResourceLimit без частичного результата.

## Savepoints

Токены принадлежат конкретной Active transaction; их нельзя переносить между транзакциями или использовать после удаления. `rollback_to_savepoint` отбрасывает suffix записей и последующие точки, сохраняя целевую точку. `release_savepoint` удаляет целевую и последующие точки без изменения записей. Число точек ограничено max_batch_operations. Savepoints не фиксируют WAL и не являются вложенными транзакциями.

## Совместимость и ограничения

Нет новых persisted formats, зависимостей, межсемейной атомарности, автоматического retry или изменений default isolation. DisableWal по-прежнему запрещён. Snapshot leases до terminal state сохраняют конфликтные tombstones, включая horizon 0 для пустой базы.

## Закрытие базы

После `Database::close` чтение (включая собственные буферизованные записи), запись, скан и savepoint возвращают `Error::Closed`. Commit, включая пустой, завершается `Closed` и переводит транзакцию в Failed; публикации нет. Обычный rollback активной транзакции остаётся возможным для освобождения ресурсов.
