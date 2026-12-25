<img src="docs/assets/forgedb-logo.png" width="720" alt="ForgeDB">

**v1.12.0 — Координированные транзакции и нативные range tombstones** · встраиваемый движок хранения данных на Rust.

[Сайт ForgeDB](https://onmaynec.github.io/ForgeDB/) · [Быстрый старт](https://onmaynec.github.io/ForgeDB/#start) · [English](https://onmaynec.github.io/ForgeDB/en/)

ForgeDB — локальное key-value хранилище с собственной LSM-структурой,
журналом записи и многоверсионным чтением (MVCC). Библиотека не использует
готовые storage backends; основной Cargo workspace не имеет сторонних
зависимостей. Приоритеты проекта — корректность, восстановление после сбоя,
явные ресурсные ограничения и совместимость форматов данных.

> ForgeDB не является сетевым SQL-сервером. Шифрование и репликация не реализованы.
> Атомарные Sync-пакеты между семействами доступны через координированный API; совместимость новых возможностей с PITR ограничена.

## Новое в v1.12.0

- Координированные атомарные Sync-пакеты с durable recovery.
- Нативные MVCC-интервальные удаления, version fences и миграция через логический архив.
- Ограниченные потоковые итераторы, усиление файловых проверок и воспроизводимые подписанные сборки.

[Изменения](docs/releases/V1.12.0.md) · [Протокол и миграция](docs/releases/V1.12.0-STORAGE-INTEGRATION.md) · [Измерения и ограничения](docs/releases/V1.12.0-PERFORMANCE-VALIDATION.md)

## Новое в v1.11.0

В семи парных прогонах на одной базе 100 МБ прямой прогретый проход
занял 101 мс вместо 249 мс. Это измерение на Linux с конкретным набором
SST. [Таблицы, сырые результаты и ограничения](docs/benchmarks/v1.11.0/README.md)
показывают также разницу с RocksDB, redb, Fjall, LevelDB и LMDB.

- [Чтение](docs/READ_PATH.md) с адаптивным предварительным чтением и
  обработкой значений без копирования из декодированного блока.
- [Запись](docs/WRITE_PATH.md) с адаптивной группировкой, ограниченной очередью,
  несколькими неизменяемыми MemTable и проверкой импортируемых SST.
- [Матрица измерений](docs/BENCHMARK_MATRIX.md) для Linux с HTML-графиками
  и автоматическим сравнением с тегом v1.10.0.

## Новое в v1.10.0

Включите автоматическую ротацию архивного журнала. Здесь каждые 1000
пакетов начинают новый сегмент. План очистки сохраняет как минимум семь
последних сегментов, если в архиве уже столько есть.

```sh
forgedb put ./shop order pending --sync
forgedb pitr-init ./shop ./rotated --segment-points 1000
forgedb put ./shop order paid --pitr ./rotated
forgedb pitr-segments ./rotated
forgedb pitr-prune ./rotated --keep-segments 7
```

Удаление требует `--apply`. Перед ним ForgeDB собирает и проверяет новый
базовый срез. Номера оставшихся точек сохраняются. Обычный `pitr-init`
без параметров по-прежнему создаёт PITR V1.

[Политики хранения и пример для PowerShell](docs/PITR_RETENTION.md) · [Что изменилось](docs/releases/V1.10.0.md).

## Новое в v1.9.0

Восстановите базу на момент перед ошибочным удалением. В примере для пустого
каталога точка 1 сохраняет значение `paid`, точка 2 — удаление ключа.

```sh
forgedb put ./shop order pending --sync
forgedb pitr-init ./shop ./history
forgedb put ./shop order paid --pitr ./history
forgedb delete ./shop order --pitr ./history
forgedb pitr-log ./history
forgedb pitr-restore ./history ./before-delete --point 1
forgedb get ./before-delete order
```

Указывайте `--pitr` при каждой записи. В Rust используйте
`ColumnFamilies::open_with_pitr`. Доступен выбор по номеру, времени Unix
в миллисекундах или концу пакета семейства. Все операции одной транзакции
попадут в копию целиком. Архивирование требует Sync и фиксированного состава
семейств.

[Руководство и Rust API](docs/POINT_IN_TIME_RECOVERY.md) · [Что изменилось](docs/releases/V1.9.0.md).

## Новое в v1.8.0

Храните несколько точек восстановления закрытой базы. Первое поколение
содержит полную копию, последующие повторно используют неизменившиеся SST
после сверки SHA-256. Каждая точка сохраняет журналы, метаданные, UUID
и числовые ID всех действующих семейств.

```sh
forgedb backup-create ./data ./copies 1
forgedb put ./data status updated --sync
forgedb backup-create ./data ./copies 2
forgedb backup-list ./copies
forgedb backup-verify ./copies 2
forgedb backup-restore ./copies 2 ./restored
```

Пример предполагает существующую закрытую базу `./data` и новые пути
`./copies` и `./restored`. Сохраняйте всю цепочку. Восстановление доступно
для выбранного поколения. Для записи изменений между копиями используйте PITR с v1.9.0.

[Руководство и Rust API](docs/INCREMENTAL_BACKUP.md) · [Что изменилось](docs/releases/V1.8.0.md).

## Новое в v1.7.0

- Координированное обслуживание Column Families с ограничением резидентных
  handles, общей ресурсной квотой и безопасным освобождением idle families.
- Точная проверка predicate reads в Serializable (включая фантомы и tombstone ABA).
- Атомарное ограниченное удаление диапазона через обычные point tombstones.
- Опциональный SSTable V2 с bounded RLE; V1 остаётся форматом по умолчанию.
- Физические checkpoints отдельных баз и каталога families с проверкой
  восстановления до публикации; новый CLI `physical-checkpoint`.

[Advanced Storage Engine](docs/ADVANCED_STORAGE_ENGINE.md) · [Что изменилось](docs/releases/V1.7.0.md).

## Новое в v1.6.0

- Ограниченные планы compaction и безопасное продвижение SST без перезаписи.
- Range-aware memtable/SST seek, bounded MultiGet и индекс own writes транзакций.
- Единый CRC32C/SST codec, потоковый deep verify.
- Валидированные tuning profiles, maintenance stats и performance regression gate.

[Performance & Scalability](docs/PERFORMANCE_SCALABILITY.md) · [Что изменилось](docs/releases/V1.6.0.md).

## Новое в v1.5.0

- Согласованный MVCC-срез всех семейств, онлайн-экспорт из Rust API и проверка архива без открытия БД.
- Атомарная публикация архива и восстановленной базы без перезаписи; сверка логических данных после повторного открытия.
- Отчёты по семействам, ограничения ресурсов и отмена длительных операций.
- Serializable isolation, транзакционные диапазоны/префиксы, savepoints и расширение FQL.
- `doctor --json`, согласованный жизненный цикл транзакций и запрет опасного режима `--disable-wal` в одноразовых CLI-командах.

[Резервное копирование](docs/CONSISTENT_BACKUP.md) · [Transaction Engine II](docs/TRANSACTION_ENGINE_II.md) · [Что изменилось](docs/releases/V1.5.0.md).

## Что работает

- Бинарные ключи и значения, `get`, `put`, `delete`, атомарный `WriteBatch`.
- WAL V1 с CRC32C и режимами `Sync`, `NoSync`, `DisableWal`; восстановление
  current/previous WAL после аварийного завершения процесса.
- SSTable V1 (по умолчанию), опциональный V2 RLE, блочный индекс, Bloom-фильтр, ленивое чтение и ограниченные
  кэши блоков и файловых дескрипторов.
- Mutable/immutable MVCC memtables, snapshots, потоковые прямые и обратные
  итераторы, диапазоны, префиксы и MultiGet.
- Оптимистичные транзакции с snapshot isolation, видимостью своих записей,
  проверкой конфликтов записи и откатом.
- Leveled compaction, ограничение L0, сохранение видимых snapshot-версий
  и безопасная очистка подтверждённых устаревших SSTable.
- Именованные Column Families с отдельными журналами и LSM-хранилищами.
- FQL V1, интерактивная консоль и исполнение файлов команд.
- Диагностика, глубокая проверка данных, MANIFEST checkpoint, логический
  экспорт и восстановление в новый каталог.
- Добровольное подключение общего Resource Governor, фонового обслуживания
  и групповой фиксации WAL.

## Performance Engine II — v1.4.0

Новый режим групповой фиксации объединяет перекрывающиеся `Sync`-записи
в один обычный WAL V1 frame. Каждый участник получает подтверждение только
после синхронизации и публикации общего batch. Транзакции и режимы
`NoSync` / `DisableWal` по-прежнему идут отдельным путём.

```rust
use forgedb::{Database, GroupCommitOptions, Options, ReadOptions, WriteOptions};

fn main() -> forgedb::Result<()> {
    let db = Database::open("./data", Options::default())?
        .with_group_commit(GroupCommitOptions::default())?;
    db.bulk_load([(b"p/a", b"1"), (b"p/b", b"2")], WriteOptions::sync())?;
    println!("{:?}", db.multi_get(&[b"p/a", b"p/b"], ReadOptions::default())?);
    for row in db.scan_reverse(.., ReadOptions::default().with_limit(10))? {
        println!("{:?}", row?);
    }
    db.close()
}
```

Параллельное чтение SST, сегментированный блочный кэш, B-tree seek,
сборка Bloom по уникальным ключам, `scan_prefix` и ограниченный
`scan_prefetch` ускоряют чтение без изменения форматов хранения.
`bulk_load` атомарен по порциям, не по всему входу. На Windows чтения
одного SST используют локальную блокировку позиции файла.

[Контракт API](docs/PERFORMANCE_ENGINE_II.md) · [Сравнительный бенчмарк](docs/BENCHMARK_ENGINES.md) · [Релиз v1.4.0](docs/releases/V1.4.0.md).

## Быстрый запуск на Windows

Rust устанавливать не требуется. Скачайте архив
`forgedb-v1.12.0-windows-x86_64.zip` и соответствующий `.sha256`
со [страницы релизов](https://github.com/Onmaynec/ForgeDB/releases) после публикации v1.12.0.
До публикации используйте [сборку из исходников](#сборка-и-тестирование).
После [проверки контрольной суммы](docs/QUICKSTART.md) откройте PowerShell
в каталоге с архивом:

```powershell
Expand-Archive .\forgedb-v1.12.0-windows-x86_64.zip -DestinationPath .\forgedb-cli
Set-Location .\forgedb-cli
.\forgedb.exe put .\data hello world --sync
.\forgedb.exe get .\data hello
.\forgedb.exe doctor .\data --deep
```

## Linux

Скачайте архив `forgedb-v1.12.0-linux-x86_64.tar.gz` и его `.sha256`
из того же релиза. Выполните в каталоге загрузок:

```sh
sha256sum -c forgedb-v1.12.0-linux-x86_64.tar.gz.sha256
tar -xzf forgedb-v1.12.0-linux-x86_64.tar.gz
./forgedb put ./data hello world --sync
./forgedb get ./data hello
./forgedb doctor ./data --deep
```

Команды создают локальную базу, записывают `hello=world` и проверяют её.
`get`, `scan` и `doctor` открывают существующую базу в режиме чтения;
ошибка в пути не приводит к созданию нового хранилища.

[Полная инструкция для Windows и Linux](docs/QUICKSTART.md).

## Подключение в Rust

Минимальная поддерживаемая версия — Rust **1.89**. Добавьте Git-зависимость
с закреплённым тегом после публикации соответствующего релиза.

```toml
[dependencies]
forgedb = { git = "https://github.com/Onmaynec/ForgeDB.git", tag = "v1.12.0" }
```

```rust
use forgedb::{Database, Options, Result, WriteOptions};

fn main() -> Result<()> {
    let db = Database::open("./data", Options::default())?;
    db.put(b"balance:42", b"100", WriteOptions::sync())?;

    let mut tx = db.begin_transaction()?;
    assert_eq!(tx.get(b"balance:42")?, Some(b"100".to_vec()));
    tx.put(b"balance:42", b"150")?;
    tx.delete(b"pending:42")?;
    tx.commit(WriteOptions::sync())?;

    assert_eq!(db.get(b"balance:42")?, Some(b"150".to_vec()));
    db.close()
}
```

Имя `forgedb` в crates.io занято независимым проектом; этот движок
в registry не опубликован. [Порядок подготовки Rust-пакетов](docs/REGISTRY.md).

## CLI и FQL

CLI рассчитан на работу с локальной базой. В следующих примерах команда
`forgedb` доступна в `PATH`; из каталога распакованного архива используйте
`./forgedb` или `.\forgedb.exe` в Windows PowerShell. Именованные семьи
можно создать, перечислить и использовать отдельно от default-хранилища:

```sh
forgedb cf create ./data users
forgedb cf list ./data
forgedb cf put ./data 1 user42 Alice --sync
forgedb cf get ./data 1 user42
forgedb scan ./data
forgedb fql ./data "GET hello" --read-only
forgedb shell ./data
```

Числовой ID берите из `cf list`: значение `1` в примере условно.
В FQL одна команда на строку. `BEGIN`, `COMMIT` и `ROLLBACK` относятся
к выбранной семье; весь файл скрипта не является одной транзакцией.
Для бинарных данных используйте Rust API, FQL binary literals или
логический архив.

[Синтаксис FQL](docs/FQL.md) · [Транзакции](docs/TRANSACTIONS.md) · [Column Families](docs/adr/0015-column-family-isolation.md).

## Восстановление и резервные копии

```sh
forgedb doctor ./data --deep
forgedb recovery-plan ./data
forgedb stats ./data
forgedb export ./data ./backup.fdbk
forgedb restore ./backup.fdbk ./restored-data
forgedb doctor ./restored-data --deep
```

Экспорт сохраняет видимые бинарные ключи и значения действующих семей,
с контрольной суммой CRC32C. Восстановление разрешено только в новый
каталог. Имена семей сохраняются, числовые ID могут измениться.
`export_archive` использует согласованный MVCC-срез из открытой группы Rust;
`forgedb archive-verify ./backup.fdbk` проверяет файл без БД. CLI требует
доступную блокировку исходной базы; для онлайн-экспорта используйте Rust API.
Для физической копии сначала закройте базу.

`doctor` и `recovery-plan` не ремонтируют данные. GC удаляет лишь SSTable
с доказанным retirement intent, не занятые читателями и не входящие
в активную топологию. Неизвестные файлы автоматически не удаляются.

[Руководство по восстановлению](docs/RECOVERY.md) · [Формат архива](docs/formats/LOGICAL_ARCHIVE_V1.md).

## Развитие движка

| Версия | Направление |
|---|---|
| [v1.12.0](docs/releases/V1.12.0.md) | Координированные транзакции и нативные диапазоны |
| [v1.11.0](docs/releases/V1.11.0.md) | Ускорение чтения и групповая запись |
| [v1.10.0](docs/releases/V1.10.0.md) | Ротация журналов PITR и политики хранения |
| [v1.9.0](docs/releases/V1.9.0.md) | Архивирование WAL и восстановление на момент времени |
| [v1.8.0](docs/releases/V1.8.0.md) | Инкрементальные физические копии и восстановление по поколениям |
| [v1.7.0](docs/releases/V1.7.0.md) | Advanced Storage Engine |
| [v1.6.0](docs/releases/V1.6.0.md) | Performance & Scalability |
| [v1.5.0](docs/releases/V1.5.0.md) | Consistent Backup & Transaction Engine II |
| [v1.4.1](docs/releases/V1.4.1.md) | Critical Reliability Patch — MVCC, каталог и диагностика |
| [v1.4.0](docs/releases/V1.4.0.md) | Performance Engine II — group commit, MultiGet, параллельное чтение |
| [v1.3.0](docs/releases/V1.3.0.md) | Background Engine — ограниченная фоновая очередь и потоковая compaction |
| [v1.2.0](docs/releases/V1.2.0.md) | Durability & Recovery — retirement journal, checkpoint и проверки WAL |
| [v1.1.0](docs/releases/V1.1.0.md) | Resource Governor — общий добровольный бюджет ресурсов |
| [v1.0.1](docs/releases/V1.0.1.md) | Maintenance & Reliability — жизненный цикл чтений, flush/retry |
| [v1.0.0](docs/releases/V1.0.0.md) | Stable GA — первый стабильный API, логические архивы и CLI |

Обычный `Database::open` сохраняет синхронное поведение. Фоновый режим
подключается через `open_background`, общий бюджет — через
`open_with_resources`. Подробности и примеры: [Background Engine](docs/BACKGROUND_ENGINE.md)
и [Resource Governor](docs/RESOURCE_GOVERNOR.md).

## Совместимость и ограничения

ForgeDB 1.x по умолчанию сохраняет прежние форматы WAL V1, SSTable V1, CURRENT/IDENTITY V1
и CF_REGISTRY V1. MANIFEST V1 читается, а при writable open мигрируется
в V2 через безопасную публикацию `CURRENT`. Неизвестные будущие версии
отклоняются. Перед обновлением сохраните копию закрытой базы.

- Внутри одного семейства по умолчанию действует snapshot isolation.
  Для проверки чтений и диапазонов доступен [Serializable](docs/TRANSACTION_ENGINE_II.md).
  Поддерживаются точки сохранения.
- У Column Families отдельные sequence timelines: mixed-family batch,
  транзакции отсутствуют. `snapshot_all` даёт согласованный логический срез,
  но не единый sequence number.
- Range tombstones отсутствуют.
- Один maintenance worker на writable open; общая очередь для всех семей
  и параллельная установка compaction не поддерживаются.
- Лимиты кэшей и Resource Governor охватывают учтённые структуры
  и участвующие базы, а не весь RSS или все дескрипторы процесса.
- Проверка CRC32C обнаруживает повреждения, но не заменяет шифрование,
  аутентификацию и независимые резервные копии. Process-crash тесты
  не доказывают устойчивость к отключению питания.

[Совместимость форматов](docs/COMPATIBILITY.md) · [Гарантии записи](docs/DURABILITY.md) · [Модель угроз](SECURITY.md).

## Производительность

В контрольном сравнении v1.4.0 от 29.11.2026 пропускная способность
четырёх параллельных `Sync`-writers с group commit выросла примерно в
2,51 раза, а четырёх readers после compaction без grouping — в 4,61 раза
относительно v1.3.0. Это результаты двух прогонов на конкретной
Linux-системе, не универсальная гарантия: одиночная запись, задержки,
compaction и расход памяти имеют собственные компромиссы.

[Методика, таблицы и ограничения сравнения](docs/BENCHMARK_ENGINES.md)
· [Исходные измерения JSON](docs/benchmarks/V1.4.0-linux-x86_64.json).

## Сборка и тестирование

```sh
git clone https://github.com/Onmaynec/ForgeDB.git
cd ForgeDB
cargo build --locked --release -p forgedb-cli
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
cargo test --locked --workspace --doc
cargo doc --locked --workspace --no-deps
```

CI проверяет Linux, Windows и Rust 1.89, включая восстановление после
сбоев, совместимость стабильных версий, транзакции и ограничения ресурсов.
[Политика проверки](docs/VALIDATION.md) · [Участие в разработке](CONTRIBUTING.md).

## Документация

- [Оглавление документации](docs/README.md)
- [Архитектура и модули](docs/ARCHITECTURE.md)
- [Параметры движка](docs/OPTIONS.md)
- [Форматы хранения](docs/README.md#форматы-хранения)
- [Решения по архитектуре (ADR)](docs/README.md#архитектурные-решения)
- [История выпусков](docs/README.md#история-выпусков) · [CHANGELOG](CHANGELOG.md)
- [Политика безопасности](SECURITY.md)

## Техническая основа

Rust 2024, семь crates: `forgedb`, `forgedb-cli`, `forgedb-core`,
`forgedb-fs`, `forgedb-wal`, `forgedb-sstable` и `forgedb-manifest`.
Основной workspace использует собственные форматы и стандартную библиотеку;
сравнение с внешними движками вынесено в отдельный benchmark workspace.

Лицензия — [MIT](LICENSE).

**Важно:** включение `TableCompression::Rle` создаёт SSTable V2, который не читается версиями до 1.7.0. Для downgrade экспортируйте LOGICAL_ARCHIVE V1 и восстановите в новый каталог старой версией. См. [совместимость](docs/COMPATIBILITY.md).
