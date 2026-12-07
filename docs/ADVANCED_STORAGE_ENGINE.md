# Advanced Storage Engine — ForgeDB v1.7.0

[Документация](README.md) · [ADR 0030](adr/0030-advanced-storage-engine.md) · [Релиз](releases/V1.7.0.md)

## Физическое резервное копирование

```bash
forgedb physical-checkpoint ./data ./backup
forgedb doctor ./backup --deep
forgedb get ./backup key
```

Команда работает с закрытой базой. Она получает эксклюзивный LOCK default и всех зарегистрированных семейств, открывая их read-only; запущенный writer или independently opened child приведёт к отказу. Источник не модифицируется (может появиться обычный LOCK при его отсутствии), не копируются пользовательские файлы, orphan/retired SST, временные файлы и служебные LOCK.

Копируются IDENTITY, CURRENT, активный MANIFEST, live SST, current/previous WAL и REGISTRY. Сохраняются identity, идентификаторы семейств, следующий family ID, последовательности и уже существующие внутренние версии; явно исключается история, ранее удалённая compaction. Каждая family проверяется deep; staged копия повторно открывается read-only, сверяется каталог и проверяются все families. Файлы и каталоги синхронизируются, затем staging публикуется без перезаписи. При ошибке до публикации staging удаляется; если sync после rename завершился ошибкой, путь может существовать и его долговечность не подтверждена.

`create_physical_checkpoint(source, destination, Options, CheckpointLimits)` возвращает `CheckpointReport`: семьи, файлы и bytes перенесённых данных. Лимиты по умолчанию: 1 TiB, 1 млн файлов, 1025 семей. Перед копированием очередного файла проверяются бюджеты; память ограничена streaming copy и существующими лимитами engine. Назначение не может находиться внутри источника. Поддержка локальных доверенных каталогов, не adversarial filesystem; неподконтрольные сторонние мутации файлов не защищены DB LOCK.

Копия представляет собой самостоятельную базу; восстановление выполняется открытием копии или созданием другой копии в новом каталоге. В отличие от логического архива, физическая копия сохраняет исходный storage identity. Не является PITR или online checkpoint; DisableWal-данные, потерянные при завершении процесса, не восстанавливаются.

## Serializable predicates

Каждый успешный scan с ненулевым limit регистрирует запрошенный диапазон, включая пустой результат и область после последней возвращённой строки. На commit под public write gate проверяются mutable/pending memtable и pinned VersionSet. SST отбираются по key range и largest sequence; внутренние entries проверяются потоково, включая tombstones. Любой write после snapshot внутри диапазона — Conflict. За пределами диапазона при достаточном бюджете конфликта нет.

Максимум 128 уникальных диапазонов (и не больше max_batch_operations), payload границ не превышает max_batch_size. При исчерпании лимита отслеживания переключаемся на семейный sequence fence. Суммарная оценка SST work не превышает max_compaction_bytes, иначе commit получает Conflict для безопасного retry. Общий ResourceGovernor продолжает ограничивать maintenance memory. Ошибки I/O или повреждение не скрываются.

## Ограниченное удаление диапазона

```rust
use forgedb::{Database, Options, WriteOptions};

fn main() -> forgedb::Result<()> {
    let db = Database::open("./data", Options::default())?;
    let deleted = db.delete_range(b"job:".to_vec()..b"job;".to_vec(), 100, WriteOptions::sync())?;
    println!("{deleted}");
    db.close()
}
```

API и `ColumnFamilies::delete_range` выполняют Serializable scan и создают обычные point tombstones в одном atomic WriteBatch. `max_keys` строго меньше max_batch_operations: дополнительная строка проверяет переполнение. Если видимых ключей больше лимита, превышены лимиты результата/batch или возник конфликт, никакой части удаления не публикуется. Scan ограничен payload budget, включая values. Старые snapshots читают прежние версии. Граница end в CLI исключается. Команда `forgedb delete-range ./data a z 100` применяет Sync. Это не физический interval tombstone и не замена compaction.

## Обслуживание семейств

```bash
forgedb maintenance-all ./data flush
forgedb maintenance-all ./data compact
forgedb maintenance-all ./data checkpoint-manifest
```

`ColumnFamilies::maintain_all(action, max_families)` проверяет лимит до начала работ, фиксирует каталог registry mutex и последовательно обрабатывает ID, включая default. Существующий общий ResourceGovernor продолжает применяться. Неоткрытые семьи открываются временно и закрываются после операции. Возвращаются независимые отчёты; сбой одной семьи не отменяет предыдущие и не блокирует обработку остальных. CLI завершится ошибкой, если хотя бы одна операция не удалась. Нет глобальной атомарности.

## Совместимость и дальнейшая работа

WAL V1, SST V1, MANIFEST V1/V2, registry V1, logical archive V1 без изменений. Старый `checkpoint` по-прежнему обслуживает MANIFEST. См. ADR 0030 для проекта versioned compression, interval tombstones, incremental backup/PITR и mixed-family commit. Эти механизмы пока не реализованы.
