# Consistent Backup & Recovery — ForgeDB v1.5.0

[Документация](README.md) · [ForgeDB](../README.md) · [ADR 0026](adr/0026-consistent-family-snapshots.md)

> В разработке в ветке `develop`. Последний опубликованный stable — v1.4.0.
> Все этапы должны пройти приёмку до выпуска v1.5.0.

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
| 4. Release gate | Linux/Windows stable и MSRV 1.89; обратная совместимость v1.0–1.4; crash/corruption/fault тесты; smoke и документация | Зелёный CI на точном финальном commit, проверенные release-артефакты и только затем слияние в main |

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

## Условия публикации

- Не публиковать tag/Release, пока остаются невыполненные проверки.
- Проверить отсутствие новых persisted форматов и внешних зависимостей.
- Проверить round-trip в обе стороны с архивом v1.4.0, читаемость старых баз.
- Проверить ошибки записи/чтения/ресурсные лимиты, конфликты путей,
  отсутствие непрошеного удаления чужих файлов.
- Измерить задержки захвата и экспорта на воспроизводимом workload;
  не заявлять ускорение без результата измерения.
