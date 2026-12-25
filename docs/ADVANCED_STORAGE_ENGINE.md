# Advanced Storage Engine — v1.7.0

[Документация](README.md) · [Релиз](releases/V1.7.0.md)

## Координированные Column Families

```rust
use forgedb::{ColumnFamilies, FamilyMaintenance, Options, ResourceGovernor, ResourceLimits};
use std::sync::Arc;
let resources = Arc::new(ResourceGovernor::new(ResourceLimits::default())?);
let families = ColumnFamilies::open_coordinated("data", Options::default(), resources, 8)?;
let report = families.maintain(FamilyMaintenance::Flush, None, 4)?;
let next = report.next_after;
families.release_idle(4)?;
families.close()?;
# Ok::<(), forgedb::Error>(())
```

Limit считает только named handles (default отдельно), а не OS FD. Все
ResourceGovernor budgets остаются общими. При нехватке слотов автоматически
освобождается idle child в порядке ID, не LRU. Snapshot, active/retained
transaction, in-flight Arc и iterator LOCK lease препятствуют eviction;
если все заняты, явный ResourceLimit. Failed flush/close оставляет handle
resident. Освобождение не удаляет registry, каталоги и не теряет DisableWal.
`maintain` последовательно обрабатывает до max_families, порядок ID,
`next_after` передаётся следующему вызову. Не atomic для всех families;
при ошибке ранее завершённые операции сохраняются. Snapshot_all и
full physical checkpoint требуют достаточных slots для всех active families.
Прежние open/open_with_resources сохраняют поведение.

## Транзакции и диапазоны

Serializable теперь проверяет точно запрошенные boundaries, включая
excluded/included, binary prefix/empty and reverse. Успешный scan с limit>0
запоминает весь range, а не количество прочитанных строк. Это предотвращает
phantoms, write skew, delete/reinsert/absent ABA. Disjoint mutations не
конфликтуют сами по себе. Limit числа predicates и sum bound bytes —
max_batch_operations/max_batch_size; duplicate intervals бесплатны.
При конфликте повторяется вся транзакция. Read sets/predicates после
savepoint rollback остаются. В v1.12.0 доступны координированные Sync-пакеты через `ColumnFamilies::write_atomic` и `write_atomic_if_snapshot`; [протокол и ограничения](releases/V1.12.0-STORAGE-INTEGRATION.md).

`Database::delete_range_bounded(range, max_keys, WriteOptions::sync())` и
одноимённый метод ColumnFamilies удаляют все видимые keys в интервале
атомарным batch. Limit max_keys+1 позволяет проверить overflow без частичного
удаления; требуется max_keys < max_batch_operations. Scan payload и encoded
batch ограничены; при конкурентной вставке/изменении внутри диапазона
возвращается Conflict. Не native interval tombstone; не используйте для
неограниченных массовых удалений.

```sh
forgedb delete-range ./data a z 1000
```

CLI принимает half-open UTF-8 start/end; binary API допускает любые bounds.

## Compression

```rust
use forgedb::{Database, Options, TableCompression, WriteOptions};
let db = Database::open("example", Options::default())?
    .with_table_compression(TableCompression::Rle)?;
db.put(b"key", vec![b'x'; 4096], WriteOptions::sync())?;
db.flush()?;
db.close()?;
# Ok::<(), forgedb::Error>(())
```

Опционально создаёт V2 SST при flush/compaction; обычный writer остаётся
V1. Оба формата читаются одним reader, включая point, scan, cache, compaction
и deep verify. V2 не читается до 1.7; logical export/restore V1 для downgrade.
Raw fallback при incompressible/oversized block; RLE decoded ceiling 64 KiB.
Подробнее [SST V2](formats/SSTABLE_V2.md). Нативные range tombstones доступны в v1.12.0 через отдельную плоскость WAL/SST; [протокол и миграция](releases/V1.12.0-STORAGE-INTEGRATION.md).

## Физические checkpoints

```rust
use forgedb::{ColumnFamilies, Options, PhysicalCheckpointLimits};
let group = ColumnFamilies::open("data", Options::default())?;
let report = group.physical_checkpoint("checkpoint", PhysicalCheckpointLimits {
    max_bytes: 10 * 1024 * 1024 * 1024,
    max_files: 100_000,
})?;
println!("families={}, bytes={}", report.families.len(), report.bytes);
group.close()?;
# Ok::<(), forgedb::Error>(())
```

`Database::physical_checkpoint` — отдельная база (не catalog root);
`ColumnFamilies::physical_checkpoint` — полный active catalog. Readback keeps
original UUID, sequences, family IDs; независимые физические файлы. Writer
pause включает flush и copy authoritative files, а catalog lifecycle
блокируется до publication. Это consistency-first, не online low-latency
backup. Bytes/files не включают filesystem overhead/LOCK. Reader
verification может потребовать дополнительные shared resources. Повторный
захват того же target отклоняется. Destination parent должен существовать;
source subtree запрещён. После failed parent sync target может быть
опубликован, но durability uncertain (не удаляем). Не копируем user files,
orphan/obsolete files, retired journal, active in-memory snapshots.
\nCLI opens source read-only (обычная восстановленная видимость WAL) и
создаёт новый проверенный каталог:

```sh
forgedb physical-checkpoint ./data ./backup 10737418240
forgedb doctor ./backup --deep
forgedb get ./backup key
```

Checkpoint — напрямую открываемый каталог, не архив .fdbk. Для переноса
между форматами используйте logical export. Incremental/PITR protocol:
[ADR 0032](adr/0032-physical-checkpoints.md), будущая реализация.

## Проверки

```sh
cargo test --locked -p forgedb --test advanced_storage_v170
cargo run --locked --release -p forgedb --example compression_bench
python scripts/check_compatibility.py --baseline v1.6.0
```

SST bytes сравниваются на двух детерминированных наборах (1000 keys,
2048 B repeated либо xorshift values). Это не latency, RSS или production SLO.

Локальный прогон Linux / Rust 1.89.0, release build:

| Values | V1, SST bytes | V2, SST bytes | V2/V1 |
|---|---:|---:|---:|
| Repeated bytes | 2 075 785 | 49 333 | 0.0238 |
| Xorshift | 2 075 785 | 2 075 785 | 1.0000 |

Второй сценарий показывает отсутствие expansion stored bytes для этого набора.
Не заявляем универсальный коэффициент или улучшение CPU latency.

### Дополнительные интерфейсы

Для обслуживания всего каталога за один вызов предоставляется
`ColumnFamilies::maintain_all(action, max_families)`: предварительно проверяет
число семейств, продолжает независимые задания после ошибки и возвращает
отдельный результат для каждой family. CLI: `forgedb maintenance-all DB flush`
(также `compact` и `checkpoint-manifest`). Пошаговое обслуживание `maintain`
удобнее для ограниченного числа заданий за вызов.

Для закрытой базы доступен `create_physical_checkpoint(source, target, options, limits)`
с дополнительным пределом количества семейств; он использует тот же проверяемый
механизм копирования. `delete_range` — псевдоним `delete_range_bounded`.
