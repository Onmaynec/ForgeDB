# Совместимость ForgeDB

[Документация](README.md) · [ForgeDB](../README.md)

## Версия библиотеки

`v1.0.0` — первый стабильный контракт локального Rust API и CLI. Все persisted WAL/SSTable/MANIFEST/CURRENT/IDENTITY/CF_REGISTRY форматы v0.9.0 остаются совместимы; физическая миграция не требуется. Новый LOGICAL_ARCHIVE V1 — отдельный пользовательский формат логического переноса, его не следует считать WAL или MANIFEST. Incompatible API/storage changes после 1.0 требуют явного SemVer major либо отдельно документированного compatibility/migration path.

## Сегментированные архивы v1.10.0

[PITR V2](formats/PITR_V2.md) требует v1.10.0. При отсутствии
`--segment-points` создаётся V1. Для [перехода](PITR_RETENTION.md)
создайте V2 в новом каталоге из закрытой базы. Исходный архив сохраняет
свою нумерацию и остаётся доступен отдельно. Обратная совместимость
результата `pitr-restore` определяется версией SST, как и для V1.

## Архивы PITR v1.9.0

| Объект | Минимальная версия для чтения |
|---|---|
| [PITR V1](formats/PITR_V1.md) с BASE, HEAD и STREAM | v1.9.0 |
| Результат `pitr-restore` с SST V1 и совместимыми настройками | v1.0.0 в серии 1.x |
| Результат `pitr-restore` с SST V2 | v1.7.0 |

Форматы рабочей базы сохранены. Для перехода на старую версию закройте
сеанс и открывайте совместимую восстановленную копию. Записи старым
движком не архивируются. Для такой ветви начинайте [новую историю](POINT_IN_TIME_RECOVERY.md).

## Резервные копии v1.8.0

Новый [INCREMENTAL_BACKUP V1](formats/INCREMENTAL_BACKUP_V1.md) существует
вне рабочей базы. Изменения Rust API и CLI аддитивны. Миграция не требуется.

| Объект | Минимальная версия для чтения |
|---|---|
| Цепочка INDEX и файлов поколений | v1.8.0 |
| Восстановленная БД с SST V1 на совместимых настройках | v1.0.0 в серии 1.x |
| Восстановленная БД с SST V2 | v1.7.0 |

Прежним версиям передавайте только результат `backup-restore`. Для перехода
с SST V2 на ранние 1.x экспортируйте восстановленную базу в LOGICAL_ARCHIVE V1
и импортируйте в новый каталог. Числовые ID при логическом переносе могут
измениться. [Инструкция](INCREMENTAL_BACKUP.md).

## Поддерживаемый Rust

Минимальная поддерживаемая версия: Rust 1.89. CI также проверяет текущий stable на Ubuntu и Windows.

## Patch v1.0.1

Физические и логические форматы v1.0.0 не меняются. `scripts/check_compatibility.py` собирает старый CLI из аннотированных тегов v1.0.0, v1.0.1, v1.1.0, v1.2.0, v1.3.0, v1.4.0, v1.4.1, v1.5.0, v1.6.0, v1.7.0, создаёт тестовую базу с WAL, SST, tombstone и named CF, читает/обновляет её текущим CLI и проверяет обратное открытие и перенос архивов в обе стороны. Для реальных данных сохраняйте offline backup перед обновлением. API сигнатуры сохраняются; завершите или удалите активный iterator перед повторным открытием закрытой базы, иначе вернётся Busy.

## Persisted-форматы ForgeDB 1.x

| Компонент | Writer | Reader | Неизвестная будущая версия |
|---|---|---|---|
| `IDENTITY V1` | V1 | V1 | Отклоняется |
| `Internal Key V1` | V1 | V1 | Отклоняется |
| `WAL V1` | V1 | V1 | Отклоняется |
| `SSTable` | V1 (default), V2 opt-in | V1, V2 | Отклоняется |
| `MANIFEST` | V2 | V1, V2 | Отклоняется |
| `CURRENT V1` | V1 | V1 | Отклоняется |

Reader не пытается интерпретировать future version как текущий layout.

LOGICAL_ARCHIVE V1 — отдельный переносимый формат: magic FGDBBK01, u32 version=1, framed family names и бинарные key/value, итоговая CRC32C. Restore отклоняет future version, повреждения, truncation, duplicate/unsorted keys. Он переносит только видимые логические данные; исходные numeric family IDs, file numbers, MVCC history не сохраняются, в v1.5.0 библиотечный экспорт использует согласованный cross-family snapshot без изменения архивного формата. Подробности: [LOGICAL_ARCHIVE_V1.md](formats/LOGICAL_ARCHIVE_V1.md).

Оптимизации v0.9.0 затрагивают только runtime: два согласованных LRU индекса, объём копируемых данных при MVCC iterator merge и стратегию поиска SST кандидата для optimistic transaction validation. WAL V1, SSTable V1, MANIFEST V2, CURRENT/IDENTITY V1 и CF_REGISTRY V1 не меняются; существующие базы открываются без миграции. См. [ADR 0019](adr/0019-performance-engine.md).

Streaming pool v0.8.2 не изменяет physical SST header/footer/index/filter/properties или CRC codec: только способ чтения очередного data block через переоткрываемый FD. Обратная совместимость WAL/SST/MANIFEST/CF_REGISTRY сохраняется, миграции не нужны. Детали: [ADR 0018](adr/0018-streaming-sst-handle-leases.md).

SST handle-cache v0.8.1 меняет только lifetime OS read handles, не SSTable V1 и не его codec. При каждом reopen проверяется header/size/identity/sequence, а для data blocks сохраняется CRC32C. Старые файлы остаются совместимы. Точный охват и ограничения — [ADR 0017](adr/0017-bounded-sst-handle-cache.md).

FQL V1 добавлен **только в CLI**: это не новая версия on-disk WAL/SST/MANIFEST/CF_REGISTRY и не сетевой протокол. Старые базы v0.7.0 и более ранние default databases открываются прежними storage readers, без миграции. Дополнительная синтаксическая грамматика и scope транзакций описаны в [FQL.md](FQL.md).

С v0.7.0 появился отдельный `CF_REGISTRY V1` для ID↔name под `.forgedb-column-families`. Он имеет CRC32C, strict version/length validation и атомарную публикацию. Старые single-family базы без файла registry остаются valid default-only. Каждая named CF хранит собственные legacy WAL V1/SST V1/MANIFEST V2/CURRENT V1. `ColumnFamilies` не имеет общей WAL atomicity. В v1.5.0 `snapshot_all` фиксирует согласованный срез нескольких families, не смешивая их sequence numbers. Подробности: [CF_REGISTRY_V1.md](formats/CF_REGISTRY_V1.md).

## Transaction compatibility v0.5.0–v0.6.0

v0.5.0 не вводит отдельный persisted transaction format.

Successful transaction commit после conflict validation передаёт полный write set существующему `Database::write` одним `WriteBatch`. WAL V1 сохраняет этот batch одним logical frame, поэтому transaction atomicity использует уже существующий WAL contract.

Следовательно:

- WAL V1 layout не меняется;
- SSTable V1 layout не меняется;
- MANIFEST V2 layout не меняется;
- база v0.4.0 не получает новый неизвестный file type только из-за transactional writes;
- isolation semantics являются library/API contract v0.5.0, а не новым persisted encoding.

`DisableWal` для transaction commit запрещён и не создаёт отдельный compatibility mode.

## MANIFEST V1 → V2

MANIFEST V2 введён в v0.4.0 для persisted L1+ placement.

- read-only open V1 базы не изменяет каталог;
- read-write open V1 сначала полностью replay/validate старый MANIFEST;
- затем создаётся новый V2 snapshot под новым unique file number;
- V2 sync/rename выполняются до replacement `CURRENT`;
- V1 MANIFEST не перезаписывается in-place;
- после durable publication V2 старая ForgeDB v0.3.x должна отказать с future-format error, а не угадывать layout.

Подробный контракт: `docs/formats/MANIFEST_V2.md` и ADR 0010.

## WAL V1

WAL V1 привязан к database identity, canonical numbered generation, little-endian layout, CRC32C Castagnoli и operation payload V1. Изменение обязательного layout требует WAL V2 или отдельного совместимого extension protocol.

Transaction commit v0.5.0/v0.6.0 не добавляет новый WAL record type: используется тот же atomic WriteBatch frame.

## SSTable V1

Compaction, transaction support, индексный point lookup v0.6.0 и lazy random-access reader v0.6.2 не меняют SSTable layout. Input и output tables используют один и тот же SSTable V1 contract; level placement является MANIFEST metadata, а transaction conflict validation читает MVCC sequence numbers из прежних internal keys. Изменились только чтение блоков в памяти и lifetime открытых handle. Process-local retired SST cleanup удаляет физические inputs без изменения логического MANIFEST состояния.

## Операционные системы

Поддерживаемый CI:

- Ubuntu latest;
- Windows latest;
- Ubuntu с Rust 1.89 как MSRV gate.

Native lock, directory sync, atomic rename и truncation имеют platform-specific implementations. Другие платформы не считаются поддерживаемыми без отдельного CI/crash coverage.

## Endianness и размер указателя

Persisted integers имеют фиксированную ширину и little-endian порядок. `usize` не записывается напрямую. Все преобразования persisted `u32/u64` ↔ `usize` проверяются.

## Обратная совместимость API

Начиная с v1.0.0, breaking public API требует SemVer major и migration notes. Релизы minor/patch сохраняют документированные stable API guarantees. Для использования crate через Git tag, а не crates.io, см. [QUICKSTART.md](QUICKSTART.md) и Issue #27.

В v1.4.0 совместимый grouped WAL frame и SST после background flush проверяются старым CLI; Bloom V1 encoding сохраняется при построении по distinct user keys.

В v1.5.0 byte encoding архива V1 не изменён. Отчёт и лимиты вычисляются во время обхода; CLI DisableWal больше не принимается для одноразовых команд.

## Advanced Storage Engine v1.7.0

По умолчанию все физические форматы прежние, включая SST V1. Явное включение
`TableCompression::Rle` создаёт SST V2. Старые reader v1.0–v1.6 не могут читать
V2; это не автоматическая миграция. Смена writer mode на None не преобразует
существующие V2-файлы. Откат выполняется через LOGICAL_ARCHIVE V1 и restore в
новый каталог (история MVCC, file/CF IDs и UUID логическим переносом не сохраняются).
Физический checkpoint сохраняет оригинальные UUID, sequence и CF registry;
его читаемость определяется форматом исходных SST. CI проверяет двунаправленное
открытие default-V1 и физической копии с девятью stable baseline, а также
отказ v1.6 на V2 и успешный logical downgrade.
[Спецификация SST V2](formats/SSTABLE_V2.md) · [политика](ADVANCED_STORAGE_ENGINE.md).
