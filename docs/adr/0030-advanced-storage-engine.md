# ADR 0030 — Расширенное обслуживание storage без миграции форматов

Статус: принято для v1.7.0. Форматы текущего выпуска не меняются.

## Реализованные решения

1. **Physical checkpoint:** offline exclusive LOCK всех families, frozen registry, копирование исключительно reachable persisted-файлов; не hard links. Stage на том же filesystem назначения, deep reopen и проверка каталога, sync и atomic no-replace publish. WAL остаётся в исходном виде, включая допустимый torn suffix; recovery применяет его по обычным правилам. Snapshot не делает изменяемые WAL/MANIFEST immutable, поэтому online file copying запрещён.
2. **Predicate validation:** отслеживаем bounded interval dependencies через internal entries, включая tombstones и sequence comparison. Под writer gate проверяем память и pinned VersionSet. При превышении tracking/I/O budget — безопасный конфликт вместо предположения об отсутствии изменений.
3. **Range delete:** ограниченная materialization обычных point tombstones и одна Serializable транзакция. Без persisted interval records.
4. **Maintenance:** orchestration через registry mutex, без общего WAL; ресурсы общего governor, transient opens и independent reports.

## Проект будущих форматов (#84)

- SST V2: новый magic/version, codec ID per block (raw обязательный, compression opt-in), compressed/uncompressed lengths, CRC хранённых bytes и строгий cap decompressed bytes до allocation. Index bounds остаются бинарными, restart positions относятся к decoded payload. Смешанные V1/V2 таблицы в MANIFEST требуют reader capability check. Неизвестный codec/version отклоняется. До формальной layout/fixtures и benchmark V2 writer выключен.
- Interval tombstones: новый WAL operation/version и SST interval metadata. Half-open binary bounds, assigned sequence; point lookup выбирает newest видимую point/range mutation. Scan обязан учитывать перекрывающиеся intervals до start; compaction фрагментирует intervals и сохраняет их до достижения bottommost и snapshot horizon. Для каждого overlap класса обязательны model/ABA/crash tests. Старый reader должен отвергать новые форматы, не игнорировать операции.
- Rollback после включения нового формата: offline logical export в V1-only базу; не downgrade in-place. До миграции обязательны backup, verify и documented compatibility matrix. В v1.7 все операции используют V1; физические копии открываются обычным движком.

## Проект incremental backup и PITR (#86)

- Immutable SST: content-addressed copy по криптографическому digest, а не только file number. Metadata/WAL каждый раз копируются в отдельный staged generation. Inventory MANIFEST связывает полный baseline и dependencies, checksum сверяется до publication. Restore материализует все необходимые файлы в новый каталог, никогда не изменяет baseline. Retention GC только после проверки reachability всех generations.
- Online checkpoint требует barrier, flush или sealed WAL и pinned version для каждой family, плюс coordinated registry lease; copy вне write mutex лишь immutable files. Ротация должна сохранить оба WAL при pending flush. Crash до публикации не открывает незавершённое поколение; после публикации directory sync обязателен.
- PITR требует сохранять ordered WAL frames и provenance (identity, generation, generation sequence boundaries); wall-clock не является commit order. Read-only validation должна обнаруживать missing segment, overlaps, corrupt frame, partial transaction. Точка восстановления не разрывает WriteBatch. Multi-family PITR требует отдельной глобальной commit ordering спецификации; локальные sequence не сравнимы.
- Матрица: текущий V1 offline checkpoint → V1 reader с поддержкой используемого MANIFEST; будущие incremental manifests/PITR logs → новый validator. Ни один старый reader не должен ошибочно интерпретировать новый backup container. Для каждой стадии: crash при copy/sync/rename, missing dependency, corruption и restore/reopen на тестовой копии.

## Межсемейная атомарность (#78, #85)

Два независимых WAL и несколько mutex не обеспечивают атомарное восстановление после crash. Будущий протокол должен иметь durable coordinator и prepare/commit records с глобальным transaction ID, replay/idempotence, durable participant list и recovery blocking до решения. Альтернатива — единый WAL с family IDs, но потребует миграции. Не реализуем частичный 2PC без recovery protocol; текущие API остаются single-family. Согласованный snapshot — срез видимости, не cross-family atomic write.

## Приёмка

Linux/Windows/MSRV, backward compatibility v1.0–1.6, checkpoint WAL/SST/registry round-trip с non-reused family ID, rejection при Busy/corruption/limits/existing destination, range ABA после compaction и ограничение predicate budget, атомарное удаление и legacy snapshot/reopen, per-family maintenance и CLI.
