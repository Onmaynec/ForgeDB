# Гарантии durability v1.2.0

[Документация](README.md) · [ForgeDB](../README.md)

Этот документ является нормативным описанием того, что означает успешный возврат операции записи.

## Sync

Порядок выполнения:

```text
полная проверка batch
→ preflight memtable
→ encode одного WAL-кадра
→ write_all кадра
→ sync_all WAL-файла
→ атомарное применение batch к memtable
→ возврат успеха
```

После успешного `Sync` запись должна восстанавливаться после аварийного завершения процесса при условии, что ОС
и файловая система честно выполнили успешный `sync_all`. Это проверяется отдельным process-abort тестом.

`Sync` не может абсолютным образом гарантировать сохранность при отключении питания на любом оборудовании. Реальный
результат зависит от файловой системы, mount options, накопителя, firmware, контроллера и наличия защищённого write cache.

## NoSync

Порядок выполнения:

```text
полная проверка batch
→ preflight memtable
→ encode одного WAL-кадра
→ write_all кадра
→ атомарное применение batch к memtable
→ возврат успеха
```

Перед возвратом не выполняется обязательный `sync_all`. Операция может пережить process crash благодаря page cache,
но ForgeDB этого не гарантирует. При падении ОС или потере питания подтверждённая запись может быть потеряна.

## DisableWal

Порядок выполнения:

```text
полная проверка batch
→ preflight memtable
→ атомарное применение batch к memtable
→ возврат успеха
```

WAL не изменяется. До successful durable flush запись существует только в памяти процесса и не гарантируется после повторного открытия.
Этот режим предназначен для данных, которые caller способен полностью пересоздать.

## Database::close

`close()`:

1. под state mutex проверяет отсутствие активного flush;
2. синхронизирует WAL и MANIFEST writers; при ошибке оставляет их и LOCK для retry;
3. только после успеха помечает объект закрытым и закрывает writers;
4. освобождает системную блокировку `LOCK` после завершения последнего read lease.

Повторный `close()` идемпотентен. После закрытия новые методы чтения и записи возвращают `Closed`. Активные read leases сохраняют LOCK и исходную VersionSet; новый open вернёт Busy до завершения чтения или drop iterator.

## Создание новой базы

Создание `IDENTITY` и нового WAL использует:

```text
create unique staging file
→ write complete contents
→ file sync
→ close handle
→ atomic rename
→ directory sync
```

Directory sync реализован отдельно для Unix и Windows. Успех операции всё равно ограничен гарантиями платформы.

## Trailing partial frame

Если crash произошёл во время append, последний кадр может быть физически неполным. Recovery игнорирует только такой
последний кадр. При read-write открытии хвост усекается до последней полностью проверенной границы и синхронизируется.

Checksum mismatch полного кадра не считается допустимым хвостом и блокирует открытие.

## Таблица гарантий

| Режим | Видимость после успеха | Process crash | OS crash / power loss |
|---|---|---|---|
| `Sync` | Да | Должен восстановиться после успешного sync | Зависит от ОС, ФС и оборудования |
| `NoSync` | Да | Не гарантируется | Не гарантируется |
| `DisableWal` | Да | Не гарантируется до durable flush | Не гарантируется до durable flush |

## Flush, compaction и checkpoint

WAL rotation, flush SST installation, compaction MANIFEST installation и checkpoint описаны в [RECOVERY.md](RECOVERY.md). При ошибке write или sync после WAL append результат durability может быть неопределённым: после повторного открытия допустим весь валидный frame или отсутствие batch, но не часть batch. Продолжение записи через writer с неопределённым состоянием запрещено.

Sync SST и directory sync предшествуют MANIFEST installation. GC требует persisted retirement intent, отсутствие live reference/pinned reader и совпадение fingerprint; directory sync предшествует удалению intent.

## Что пока не гарантируется

- реальный power loss на произвольном оборудовании; программные fault/exit tests не равнозначны физическому отключению питания;
- group commit, cross-family atomic commit, автоматический salvage;
- криптографическая защита от подмены данных;
- единый атомарный snapshot всех families в logical archive.

С v1.5.0 одноразовые CLI put/delete (включая cf) отклоняют `--disable-wal`, чтобы не подтверждать исчезающую после close запись. Rust API сохраняет явный режим `WriteOptions::disable_wal()`.
