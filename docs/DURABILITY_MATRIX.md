# Матрица durability

[Документация](README.md) · [ForgeDB](../README.md)

Эта таблица дополняет нормативный документ [`DURABILITY.md`](DURABILITY.md).

| Операция | Linux | Windows | Process crash | OS crash / power loss |
|---|---|---|---|---|
| Жизненный цикл `LOCK` | advisory exclusive lock, release после close/drop и последнего read lease | exclusive lock, release после close/drop и последнего read lease | освобождается ОС | не относится к сохранности данных |
| Установка нового `IDENTITY` | staging, file `sync_all`, rename, directory sync | staging, file `sync_all`, rename, directory handle sync | завершённый identity должен сохраниться | зависит от ФС и оборудования |
| Создание заголовка WAL | staging header, file `sync_all`, close, rename, directory sync | то же с Windows directory handle | полный header должен сохраниться | зависит от ФС и оборудования |
| `Sync` WriteBatch | `write_all` + `sync_all` до memtable visibility | то же | должен replay после успешного возврата | зависит от честности sync stack |
| `NoSync` WriteBatch | append без обязательного sync | append без обязательного sync | не гарантируется | не гарантируется |
| `DisableWal` WriteBatch | только memtable | только memtable | не гарантируется до durable flush | не гарантируется до durable flush |
| Последний partial WAL frame | игнорируется; read-write open выполняет truncate + sync | то же | предыдущие полные frames replay | применимо при следующем open |
| Полный frame с неверной CRC | open/replay завершается ошибкой | open/replay завершается ошибкой | более поздние frames не применяются | обнаруживается при чтении |
| `Database::close` | sync WAL/MANIFEST, затем close writers и release lock | то же | writers освобождены; LOCK удерживают активные read leases | предыдущие Sync гарантии не усиливаются |
| `rename_atomic` abstraction | `std::fs::rename` | `std::fs::rename` | публикация SST/WAL/IDENTITY/CURRENT/journal | platform-dependent |
| Flush/compaction installation | file + dir sync перед synced MANIFEST edit | то же | до edit authoritative inputs/WAL, после edit outputs | зависит от sync stack |
| MANIFEST checkpoint | durable reservation, snapshot sync, CURRENT rename + dir sync | то же | старый или новый authoritative snapshot | зависит от sync stack |
| SST retirement GC | synced intent до install, unlink + dir sync до prune | то же; закрытые cached handles | retry после restart | зависит от sync stack |

## Термины

- **Process crash** — аварийное завершение процесса при продолжающей работать ОС.
- **OS crash** — kernel panic, reset или остановка ОС без штатного shutdown.
- **Power loss** — потеря питания, включая поведение write cache накопителя и контроллера.

## Важная граница

Успешный системный `sync_all` — граница ответственности ForgeDB v1.2.0. Проект не может доказать выполнение обещаний
накопителем или контроллером. Для критичных данных необходимо проверять mount options, write-cache policy, power-loss
protection и реальные crash-тесты на целевой инфраструктуре.
