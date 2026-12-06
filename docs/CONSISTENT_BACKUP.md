# Consistent Backup & Recovery — ForgeDB v1.5.0

[Документация](README.md) · [ForgeDB](../README.md) · [ADR 0026](adr/0026-consistent-family-snapshots.md)

> Стабильный API v1.5.0. [Transaction Engine II](TRANSACTION_ENGINE_II.md) — второй блок этого выпуска.

## Цель и границы

Перевести логический архив из вспомогательной CLI-операции в надёжный
инструмент встраиваемого приложения: согласованный срез нескольких keyspaces,
резервирование при продолжающейся записи, проверка и воспроизводимое
восстановление. Это не физический checkpoint, репликация, PITR по времени,
шифрование или атомарная транзакция между families. Нет обещания SLA.

Форматы WAL V1, SSTable V1, MANIFEST V1/V2, CF_REGISTRY V1,
RETIREMENT_JOURNAL V1 и LOGICAL_ARCHIVE V1 остаются прежними.
Rust 1.89, Windows/Linux x86-64, отсутствие внешних зависимостей.

## Этапы

| Этап | Результат | Критерии |
|---|---|---|
| 1. Coordinated MVCC | `ColumnFamilies::snapshot_all`, point/range read, защита жизненного цикла | Снимок соответствует одной точке видимости, сохраняет старые версии, учитывает прямой default API и транзакции |
| 2. Online logical archive | Экспорт из открытого Rust handle, общий потоковый codec, `ArchiveReport`, CLI-адаптер | Не держать блокировки записи на время обхода; bounded память, бинарные ключи, tombstones, пустые families, no-overwrite |
| 3. Verification & restore | Проверка архива без БД, staged restore, единый валидатор и диагностика | CRC, длины, порядок, имена, EOF и future version проверяются; сбой не публикует неполный результат |
| 4. Backup acceptance gate | Linux/Windows stable и MSRV 1.89; обратная совместимость v1.0–1.4; crash/corruption/fault тесты; smoke и документация | Зелёная CI-матрица и приёмка перед выпуском |

## Согласованный MVCC-снимок

`snapshot_all()` удерживает mutex реестра, открывает зарегистрированные
families, затем захватывает mutex состояния в порядке возрастающего ID.
Точка видимости наступает после захвата последней блокировки: в этот
момент все sequence numbers стабильны. Snapshot leases регистрируются до
отпускания блокировок. Чтения и записи продолжаются после захвата,
а длительное сканирование не держит эти mutex.

```rust
use forgedb::{ColumnFamilies, ColumnFamilyId, Options, WriteOptions};

fn main() -> forgedb::Result<()> {
    let families = ColumnFamilies::open("./data", Options::default())?;
    let id = families.create("orders")?;
    families.put(id, b"order/1", b"paid", WriteOptions::sync())?;
    let view = families.snapshot_all()?;
    families.put(id, b"order/1", b"shipped", WriteOptions::sync())?;
    assert_eq!(view.get(id, b"order/1")?, Some(b"paid".to_vec()));
    for info in view.families() {
        for row in view.scan(info.id, ..)? {
            println!("{}: {:?}", info.name, row?);
        }
    }
    assert_eq!(view.get(ColumnFamilyId::DEFAULT, b"missing")?, None);
    drop(view);
    families.close()
}
```

- Снимок фиксирует имена и состав; созданные позже families не видны.
- Пока жив хотя бы один согласованный снимок, `drop_family` и `close`
  группы возвращают `Error::Busy`. Длительный снимок задерживает удаление
  старых MVCC-версий. Не закрывайте default DB независимо от группы.
- Допускается ресурсный отказ при открытии всех families (Resource Governor
  учитывает их реальные затраты). Частичный снимок не возвращается.
- Не обещается атомарность последовательных отдельных записей в разных
  families; снимок может корректно попасть между такими записями.
- Снимок отражает видимые данные независимо от durability mode. Он не
  усиливает гарантию WAL и не означает, что исходная запись переживёт сбой.

## Онлайн-архив и проверка

```rust
use forgedb::{ColumnFamilies, Limits, Options, export_archive, restore_archive, verify_archive};

fn main() -> forgedb::Result<()> {
    let families = ColumnFamilies::open("./data", Options::default())?;
    let report = export_archive(&families, "./backup.fdbk")?;
    assert_eq!(verify_archive("./backup.fdbk", Limits::default())?, report);
    restore_archive("./backup.fdbk", "./restored", Options::default())?;
    families.close()
}
```

`export_snapshot` экспортирует конкретный ранее захваченный снимок.
`ArchiveReport`: число families, видимых пар и суммарный размер
ключей/значений; не размер файла. Метаданные сохраняют имена, но не
numeric ID, sequences или историю версий.

```sh
forgedb export ./data ./backup.fdbk
forgedb archive-verify ./backup.fdbk
forgedb restore ./backup.fdbk ./restored
forgedb doctor ./restored --deep
```

CLI открывает отдельную группу только для чтения и требует доступную
блокировку процесса. Для онлайн-экспорта используйте библиотеку из
того же процесса. Одновременно захватывается каталог; запись после
захвата может продолжаться. Сканирование не заполняет кэш блоков.

### Ограничения, прогресс и отмена

```rust
use forgedb::{ArchiveControl, ArchiveLimits, ArchiveProgress, ColumnFamilies,
    Limits, Options, export_archive_controlled, verify_archive_against,
    restore_archive_controlled};

fn backup() -> forgedb::Result<()> {
    let source = ColumnFamilies::open("./data", Options::default())?;
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let mut progress = |p: ArchiveProgress| {
        eprintln!("{:?}: {} записей", p.phase, p.entries);
        !cancelled.load(std::sync::atomic::Ordering::Relaxed)
    };
    let mut control = ArchiveControl {
        limits: ArchiveLimits {
            max_file_bytes: 4 * 1024 * 1024 * 1024,
            max_entries: 1_000_000,
            max_families: 32,
            max_restore_bytes: 8 * 1024 * 1024 * 1024,
        },
        progress: Some(&mut progress),
        ..ArchiveControl::default()
    };
    let report = export_archive_controlled(&source, "./backup.fdbk", &mut control)?;
    source.close()?;
    verify_archive_against("./backup.fdbk", Limits::default(), &report)?;
    restore_archive_controlled("./backup.fdbk", "./restored", Options::default(), &mut control)?;
    Ok(())
}
```

`ArchiveDetails` содержит имена, число записей, размеры ключей/значений и
логический CRC32C по каждому семейству, включая пустые, плюс размер файла.
Сохраните ожидаемый отчёт отдельно: `verify_archive_against` проверяет
совпадение каталога и логического содержимого. CRC32C не доказывает
подлинность или полноту без независимо известного ожидаемого отчёта.

`max_file_bytes` учитывает весь V1-поток, `max_entries` и `max_families`
ограничивают общий объём работы. Предел staging измеряет сумму длин
файлов после каждой записи и закрытия; отдельная операция LSM может
временно его превысить. Для строгого физического disk quota используйте
квоту ОС. По умолчанию прежние API не вводят новых числовых лимитов.
`ResourceGovernor` ограничивает FD и память: открывайте исходную группу
с ним, архив использует этот же бюджет автоматически. Для restore
укажите `ArchiveControl::resources`. Сканирование по-прежнему требует
открытых семейств; отдельные буферы parser ограничены размером записи.
При отмене callback возвращает false, а временный путь удаляется.
Отмена проверяется между записями, семействами и до публикации;
блокирующую I/O операцию мгновенно прервать нельзя.

### Публикация и восстановление

Архив и база создаются исключительно в уникальном соседнем временном
пути, синхронизируются, затем публикуются одним атомарным no-replace
переименованием Linux/Windows. Родитель синхронизируется до и после
публикации. Restore дополнительно закрывает БД, повторно открывает
только для чтения и сравнивает логический отчёт перед публикацией.
Файловая система без поддержки атомарного no-replace получает ошибку;
небезопасного fallback нет. Требуется доверенный родительский каталог.

Если очистка staging не удалась, ошибка `archive_stage_cleanup`
указывает сохранённый путь и исходную причину. Если сбой произошёл при
sync родителя после rename, ошибка `sync_published_archive_parent`
означает, что цель уже опубликована, но её долговечность не подтверждена.
Не удаляйте её автоматически: проверьте `archive-verify` или `doctor`.
Гарантии power loss зависят от файловой системы и оборудования.

## Измерения

```sh
cargo run --locked --release -p forgedb --example backup_bench -- 8192
```

Две families, указанное число бинарных ключей в каждой, 256-байтные
значения, flush, capture/export/verify/restore. Сверяются отчёты;
выводятся capture_us, export_ms, verify_ms и restore_ms.
CI запускает smoke на 128 ключах на family; это не SLA.

## Условия публикации

- Не публиковать tag/Release, пока остаются невыполненные проверки.
- Проверить отсутствие новых persisted форматов и внешних зависимостей.
- Проверить round-trip в обе стороны с архивами v1.0–v1.4.1, читаемость старых баз.
- Проверить ошибки записи/чтения/ресурсные лимиты, конфликты путей,
  отсутствие непрошеного удаления чужих файлов.
- Измерить задержки захвата и экспорта на воспроизводимом workload;
  не заявлять ускорение без результата измерения.
