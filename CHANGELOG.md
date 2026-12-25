# История изменений

В этом файле перечисляются заметные изменения ForgeDB.

До v1.0 публичный API может меняться между minor-версиями. Persisted-форматы всё равно изменяются только через явную новую версию, ADR, compatibility tests и документированную migration policy.

## [1.12.0] — 2026-12-25

- #85: атомарные Sync-пакеты Column Families с durable coordinator, подготовленными WAL-записями, восстановлением до открытия и проверкой catalog snapshot.
- #93: нативные MVCC range tombstones, индекс покрытия, проверка конфликтов с point/range mutations, snapshot-safe compaction и version fences. Для downgrade — логический архив.
- #111: ограниченный read-ahead потоковых MVCC-итераторов, прямое владение декодированными SST entries, точный seek по snapshot; парные измерения Linux/Windows с сохранением неблагоприятных результатов.
- #80, #102: длительные профили нагрузки, полная гистограмма задержек, amplification, проверенное Linux SST cache eviction; взаимовоспроизводимые сравнения движков.
- #81, #83: проверки файловых handles и hard links, воспроизводимые сборки, SPDX SBOM, Sigstore provenance, SemVer и offline registry packaging. Выпуск crates.io — отдельная операция.
- #87, #103, #104: архитектурная оценка шифрования/репликации, регрессия PITR V2, проверка и перевод persisted-format спецификаций.
- Явные ограничения новых форматов и приёмка: [заметки выпуска](docs/releases/V1.12.0.md).

## [1.11.0] — 2026-12-13

- Для Windows добавлено позиционное чтение SST. Прямой и обратный
  проходы объединяют соседние блоки. Изменены CRC32C, кэш, Bloom,
  MultiGet и хранение версий в MemTable.
- Добавлены методы `with_value`, `with_write_pipeline`, `bulk_load_owned`
  и `import_sorted_sst`. Форматы сохранены.
- Снижено потребление временного места при длинной серии компакций.
- Обновлены отдельный benchmark workspace и CI. Добавлены сценарии
  A–F, сравнение шести движков, графики и парная проверка регрессий.

## [1.10.0] — 2026-12-13

- Опциональный формат PITR V2 с автоматической ротацией по числу пакетов.
  Прежние архивы V1 и форматы рабочей базы сохранены.
- Проверка сегментов и планирование очистки по количеству и времени.
  План связывает правила хранения с проверенным HEAD.
- Новый базовый срез проходит проверку до удаления старых файлов.
  Оставшиеся точки сохраняют исходные номера и метки времени.
- Rust API, CLI и примеры для PowerShell. Тесты ошибок записи и остановки
  процесса на этапах ротации и смены базовой копии.

## [1.9.0] — 2026-12-13

- Восстановление на момент времени по задаче #86. Отдельный архив PITR V1
  хранит физическую копию и цепочку полных кадров WAL для всех семейств.
- Явное подключение через `ColumnFamilies::open_with_pitr` и `--pitr` в CLI.
  Подтверждение записи требует синхронизации архива и локального журнала.
- Выбор по номеру, метке времени, последнему sequence пакета или HEAD.
  Проверка базы, всего подтверждённого журнала и восстановленных семейств
  до публикации в новый каталог. Форматы рабочей базы сохранены.
- Проверены сбои записи, остановки процесса, расхождения с локальным WAL,
  потеря источника и чтение восстановленной базы версиями v1.0.0–v1.8.0.

## [1.8.0] — 2026-12-13

- Инкрементальные физические копии закрытых баз и каталогов Column Families
  по задаче #86. Каждое поколение сохраняет собственный WAL и метаданные,
  совпадающие SST проверяются по SHA-256 и используются повторно.
- Новый отдельный формат INCREMENTAL_BACKUP V1. Описи связаны хешами,
  а структура записей исключает произвольные пути из входных данных.
- Rust API и команды `backup-create`, `backup-list`, `backup-verify` и
  `backup-restore`. При восстановлении сверяются состав файлов, UUID, ID
  и sequence всех семейств до публикации в новый путь.
- Общий выбор файлов и публикация каталогов для физических копий.
  Проверки с повреждениями, нехваткой места, прерыванием процесса,
  сжатыми SST и предыдущими версиями от v1.0.0 до v1.7.0.
- Форматы рабочей базы и семантика транзакций сохранены. Операция требует
  закрытого источника. Непрерывное архивирование WAL и PITR не реализованы.

## [1.7.0] — 2026-12-07

- #78: optional cap резидентных named families, release idle с durable flush, общее
  последовательное обслуживание и продолжение по ID, неизменный registry V1.
- #85: точная validation binary predicate ranges (включая tombstones/ABA), bounded
  predicate tracking и отсутствие ложных конфликтов disjoint ranges.
- #84: opt-in SSTable V2 RLE с bounded decode, raw fallback, единый checksum path.
  Атомарный bounded range deletion через WriteBatch V1; native range tombstones
  спроектированы, но не введены в persisted storage.
- #86: физический checkpoint с сохранением UUID/sequence/ID, no-replace
  publication, восстановление и deep verify в staging, CLI `physical-checkpoint`.
- #81: дополнительный bounded registry read; физическая копия не использует
  hard links и отклоняет не-регулярные исходные файлы.
- Default WAL/SST V1/MANIFEST/registry/archive сохраняют прежнюю совместимость;
  opt-in SST V2 требует reader 1.7+, downgrade через логический архив.
- Добавлена совместимость с v1.6.0 и регрессии новых путей. Mixed-family
  atomic write, incremental backup/PITR и production soak остаются отдельными задачами.

## [1.6.0] — 2026-12-06

- Bounded compaction fallback, metadata-only promotion, snapshot-safe single-key supersession и полный bottommost span.
- Range-aware memtables/SST, bounded MultiGet, transaction own-write index.
- Default memtable 66 MiB, batch preflight, validated LowMemory/ReadHeavy/WriteHeavy profiles.
- Unified CRC32C и SST codec, streaming deep verify, mandatory ordinary read CRC.
- StorageEngine decomposition, maintenance/amplification counters, focused performance gate, SHA-pinned Actions.
- Persisted-форматы без изменений; compatibility с v1.5.0 добавлена в CI.

## [1.5.0] — 2026-12-06

### Consistent Backup & Recovery

- Согласованный MVCC-снимок всех Column Families через `snapshot_all`.
- Защита snapshot registration и lifecycle; тесты конкурентных записей.
- Библиотечные `export_archive`, `export_snapshot`, `verify_archive`, `restore_archive` и `ArchiveReport`.
- CLI `archive-verify`, общий потоковый codec, сохранение прежних команд и формата V1.
- Тесты повреждений/ограничений/round-trip и smoke benchmark backup.
- Persisted-форматы без изменений.

### Transaction Engine II

- Opt-in Serializable isolation: point read/write validation, включая отсутствующие ключи и read-only commit.
- Transactional range/reverse/prefix scan с last-write-wins overlay, tombstones и bounded results.
- Консервативный family sequence fence для защиты от phantom reads.
- Savepoints, частичный rollback, освобождение точек; точный WAL batch byte accounting.
- FQL: BEGIN SERIALIZABLE, SCAN в транзакции, SAVEPOINT / ROLLBACK TO / RELEASE.
- Исправление compaction retention для пустого активного MVCC snapshot.

### Надёжность и приёмка

- Атомарное no-replace переименование архивов и восстановленных баз, sync каталога, явная диагностика ошибок после публикации.
- Отчёт по семействам, сверка после повторного открытия, ресурсные лимиты, прогресс и отмена.
- Единый контракт операций транзакции после close; запрет одноразового CLI DisableWal.
- JSON-диагностика, модель MVCC, детерминированные мутации форматов и fault/crash-тесты реестра и архивов.

## [1.4.1] — 2026-12-06

### Critical Reliability Patch

- #58: compaction различает отсутствие снимков и активную нулевую последовательность; сохраняет версии и tombstones для последующего чтения и выявления конфликтов транзакций.
- #59: абсолютный канонический путь при всех вариантах открытия базы.
- #60: группа Column Families удерживает корневой LOCK до своего закрытия; после независимого close default новые операции группы отклоняются.
- #61: отказ при отсутствии REGISTRY и наличии артефактов families; пустой реестр публикуется до первого дочернего хранилища. Ошибка публикации блокирует дальнейшие изменения до повторного открытия.
- #62: doctor проверяет default и все зарегистрированные families, указывает проблемную family и не выдаёт ложный статус OK.
- Регрессии на Rust 1.89, проверка совместимости v1.4.0; без изменения форматов хранения.

## [1.4.0] — 2026-11-29

### Performance Engine II

- Opt-in bounded WAL group commit для overlapping Sync writes; один V1 frame и sync, прежний fatal-on-I/O.
- Parallel SST I/O вне pool mutex, pin-aware FD eviction, Unix positional reads, Windows per-file locking.
- Segmented cache с точным суммарным byte limit, fill_cache, B-tree memtable seeks, unique-key Bloom.
- MultiGet, binary prefix, streaming reverse, bounded adjacent read-ahead, chunked bulk load.
- Regression/fault tests; isolated comparison harness ForgeDB/RocksDB/redb/Fjall и compatibility v1.0.0–v1.3.0.

Без изменений persisted formats и старых API. Group commit явно подключаемый, transaction validation не группируется, per-file Windows locking сохранён; bulk ingestion не является полной транзакцией.

## [1.3.0] — 2026-11-29

### Background Engine

- Additive opt-in background API: один worker на writable DB, два coalesced jobs, soft memtable/WAL rotation, L0 priority и hard-pressure backpressure.
- Streaming k-way compaction, snapshot-aware retention, bounded estimated residency и durable per-output reservations.
- Кооперативная отмена до MANIFEST installation, journal-proven GC hashing без DB state mutex, graceful join перед close/drop.
- Логический I/O pacing, метрики queue/running/stalls/failures/cancelled; recoverable retry, fatal ошибки не сбрасываются.
- Регрессии concurrent writes, snapshots, resource governor, fault injection; benchmark P95/P99 v1.0.0/current sync/background; CI compatibility v1.0.0–v1.2.0.

Форматы и существующие API не меняются. Прежние open остаются synchronous. Один maintenance slot, без parallel compaction и точного device bandwidth лимита.

## [1.2.0] — 2026-11-29

### Durability & Recovery

- Strict bootstrap и staged IDENTITY/WAL header publication; отсутствие CURRENT/IDENTITY в существующем хранилище не приводит к пустой базе.
- Strict WAL sequence validation между поколениями и live SST, расширенные read-only recovery diagnostics.
- Durable retirement journal (optional V1 sidecar), restart-safe GC с проверкой provenance, fingerprints и reader leases.
- Explicit MANIFEST V2 checkpoint с durable number reservation и atomic CURRENT publication; старые MANIFEST сохраняются.
- CLI recovery-plan, stats, gc --dry-run/--apply, checkpoint и расширенный doctor.
- Fault injection, семь subprocess crash boundaries, seeded recovery model, deterministic WAL/SST/MANIFEST/archive mutation tests и совместимость с предыдущими stable tags.

Существующие layouts и API сохранены; новая optional metadata документирована отдельно. Реальные power-loss guarantees не выводятся из программных тестов.

## [1.1.0] — 2026-11-29

### Resource Governor

- Новый совместимый API `ResourceGovernor`, `ResourceLimits`, `ResourceStats`, `Database::open_with_resources` и `ColumnFamilies::open_with_resources`.
- Общий FD budget с отдельным SST LRU и резервом для directory sync/truncate; RAII leases охватывают WAL/MANIFEST/LOCK, SST validation/read/write, deep verify и CF registry.
- Безопасные общие LRU с path isolation и очисткой перед освобождением LOCK, в том числе при завершении pinned iterator. Отдельные gauges active/waiting и счётчики отказов.
- Shared memtable charge до append WAL; recovery, flush и close освобождают leases. Memory budgets для index/filter, resident scan state и admission maintenance.
- Регрессии конкурентного доступа, отказов и release ресурсов; 2048 SST stress с двумя resident handles и OS FD limit 32 в Linux CI.
- Persisted layouts и существующие сигнатуры без изменения. Общий бюджет opt-in; не ограничивает RSS или сторонние дескрипторы.

## [1.0.1] — 2026-11-29

### Обслуживание и надёжность

- Runtime перенесён в обычные Rust-модули `database/mod.rs`, `database/streaming.rs`, `database/compaction.rs`, без изменения public API и persisted layout.
- Transaction commit после write-write validation делает один ограниченный flush/retry при переполнении memtable под тем же write gate. Oversized batch и конфликт остаются атомарным отказом.
- Concurrent close синхронизирован с public writes. Активный scan, point-read и verify сохраняют native LOCK до окончания чтения; новый open не может удалить файлы старого iterator. Исчерпание, limit, ошибка или drop освобождают lease.
- Универсальный stable workflow проверяет Cargo/lockfile/CLI/tag, все платформы и скачанные архивы перед публикацией. Ранее выпущенные теги не перемещаются.
- Проверка совместимости реальных баз и архивов v1.0.0; исправления документации table-cache, FQL, flush/retry.
- Подготовлен отдельный namespace `onmaynec-forgedb*` для crates.io; имена Git packages и Rust imports сохранены. Публикация registry не выполнялась.

## [1.0.0] — 2026-11-14

### Stable General Availability

- Первый публичный stable (не Pre-release) контракт локального LSM key-value Rust API и CLI для Windows/Linux x86-64; MSRV Rust 1.89. Persisted WAL V1, SSTable V1, MANIFEST V1+V2, CURRENT/IDENTITY V1, CF_REGISTRY V1 остаются прежними.
- Добавлен переносимый LOGICAL_ARCHIVE V1 с CRC32C Castagnoli, строгими длинами, кодированием binary key/value, отдельными snapshots default/named Column Families. Команды `forgedb export` и `forgedb restore`; staging и восстановление только в новый каталог, no overwrite, checksum/future-version/truncation/corruption rejection. Numeric family IDs могут измениться; общий cross-family snapshot не гарантируется.
- CLI `version` и `doctor [--deep]`: read-only recovery plan и quick/deep verify, ненулевые exit codes при ошибках, без cleanup. CLI `get` и `scan` на отсутствующем пути больше не создают пустую базу.
- L1+ streaming SCAN использует binary `partition_point` по disjoint SST ranges и upper-bound cutoff, сохраняя L0 newest-first, Included/Excluded bounds, snapshots и tombstones. Candidate planning O(log N + K) на непересекающемся уровне.
- CI дополнен `cargo doc --locked --workspace --no-deps` на Linux/Windows; release workflow собирает оба CLI, выполняет e2e put/doctor/export/restore/get, сверяет SHA-256, публикует GitHub Release как **Stable** только после готовности обоих архивов.
- Новые регрессии `stable_ga_cli`, `stable_range` и CRC32C known vector; предыдущие suites recovery/crash/transactions/FQL/Windows обязательны.

### Поддерживаемый scope и ограничения

- Архив **не** шифруется, не подписывается и не является cross-family atomic physical backup. CRC32C защищает от случайного повреждения, не злонамеренного вмешательства.
- Глобальная FD quota процесса отсутствует (#31); mixed-family atomic WriteBatch/transactions отсутствуют (#35); имя `forgedb` в crates.io занято, данный crate не объявлен опубликованным в registry (#27).
- Нет SQL/server, HA/replication, encryption-at-rest, authorization, SLA или защиты от hostile local filesystem. Поддержка Windows/Linux x86-64 и Rust 1.89 подтверждается CI.

## [0.9.0] — 2026-11-14

### Performance Engine

- SST read handle LRU дополнен `BTreeSet<(last_access, file_number)>`; выбор File для eviction O(log N) вместо O(N) прохода по resident map. Hit/miss/retirement синхронно обновляют оба индекса. Сам hit получает дополнительные O(log N) действия по LRU и O(N) дополнительную память индекса.
- `DbIterator::advance_source` копирует только `InternalKey`, а не `TableEntry` с value. `consume_item` не клонирует value у старых/невидимых MVCC версий, сохраняя проверку source ordering, snapshot visibility и tombstone.
- `VersionSet::latest_sequence_after` выполняет newest-first L0 с sequence cutoff, binary search L1+ по дискретным key ranges вместо линейного перебора файлов каждого уровня.
- Публичный streaming `scan` использует `VersionSet::files_for_scan()` с borrowed handles вместо O(N) выделения `Vec<TableHandle>` и клонирования ссылок на все SST. Пересечения range проверяются до открытия cursor; сам overlap-check пока O(N).
- Добавлен `examples/performance_bench.rs` для cold/warm GET, streaming SCAN, p50/p95/p99, ops/sec и SST FD metrics, новый benchmark smoke включён в Ubuntu/Windows CI, а расширенный Linux workload с 8192 ключами и capacity=8 проверяет, что реальное eviction произошло.
- Регрессии: LRU 2/3 SST с точными counters, leveled compaction+transaction conflicts, 128-KiB values и исторические snapshot версии.

### Ограничения и совместимость

- Big-O улучшения **не равны** доказанному ускорению для всех workloads. Ordered LRU добавляет O(N) памяти и O(log N) операции на hit; общий mutex не убран.
- Persisted WAL/SSTable/MANIFEST/CF_REGISTRY и MVCC контракт не менялись. Общая FD квота процесса (#31) и атомарные mixed-family transactions (#35) пока отсутствуют.
- CI benchmark smoke не заменяет воспроизводимые A/B прогоны; методика описана в `docs/PERFORMANCE_BENCHMARK.md`.

## [0.8.2] — 2026-11-14

### Streaming SST Handle Pool

- Потоковый `SstEntryCursor` после проверки SST header/footer/index/filter/properties и первого блока закрывает свой File; следующие data blocks читает через shared `TableHandlePool`.
- `Database::scan` и compaction inputs используют один per-Database SST read pool с обычными GET. Reader pool проверяет размер, database identity/file number/sequence/header при reopen, CRC32C блоков не меняется.
- Compaction input больше не выполняет full-file `fs::read` каждого SST: доступен bounded `read_entries_pooled` через iterator. Алгоритм материализации entries для merge и `max_compaction_bytes` сохранены.
- После удаления retired SST его file number удаляется из bookkeeping `seen`, не накапливая IDs после compaction.
- Тесты: 48 SST/480 ключей при capacity=1, concurrent GET и streaming scan, compaction с pinned old iterator и Windows cleanup; отдельный `#[ignore]` stress на 1024 SST.

### Ограничения

- `table_cache_capacity` — только resident FD в одном SST read pool. При initial cursor metadata validation дополнительно и кратковременно открывается File вне pool; SST output writers, WAL/MANIFEST/LOCK, deep verify и другие named CF не покрыты.
- Никакого process-wide FD cap, latency speedup/RSS claims или новых persisted-форматов. Issue #31 остаётся открытой.
- Compaction по-прежнему материализует bounded entries перед merge. Не менялись MVCC, FQL, WAL V1, SST V1, MANIFEST V2 и CF_REGISTRY V1.

## [0.8.1] — 2026-11-14

### SST Handle Cache & Reliability

- Реализован native SST file handle LRU с отдельным `Options::table_cache_capacity` (по умолчанию 512) для point-read пути одного Database.
- `TableReader::open` по-прежнему полностью проверяет header/footer/index/filter/properties, затем закрывает initial file handle при подключении shared pool. Data blocks открываются lazy; после eviction reopen валидирует размер/DB identity/SST number/sequence/header, а block CRC32C остаётся обязательным.
- Pool разделяется поколениями `VersionSet` и SST outputs flush/compaction. Единый mutex сериализует LRU eviction и seek/read для strict capacity без переполнения внутри pool.
- Удаление retired SST на Windows теперь сначала выселяет cached file handle, затем вызывает remove_file; не нарушены weak-reader lifetime и запрет speculative orphan deletion.
- Добавлены `Database::table_handle_stats()` и `ColumnFamilies::table_handle_stats(id)`: capacity/open_handles/hits/misses/evictions/reopens.
- Регрессионные тесты: budget 1, reopen и checksum/header corruption, compaction + pinned scan + cleanup, snapshot transaction conflicts, restart.

### Ограничения

- `table_cache_capacity` НЕ является process-wide FD budget: streaming cursors, compaction, WAL/MANIFEST/LOCK и другие named families вне scope. Общая задача #31 остаётся открытой.
- Общий point-read mutex может ограничить параллелизм. Ускорение или уменьшение RSS не заявляется без baseline.
- Persisted WAL/SSTable/MANIFEST/CURRENT/CF_REGISTRY форматы не менялись.

## [0.8.0] — 2026-11-14

### FQL V1 / CLI shell

- Добавлен FQL V1 с bounded lexer/parser/AST и поддержкой `SHOW FAMILIES`, `CREATE/DROP FAMILY`, `USE`, `PUT/GET/DELETE`, `SCAN FROM/TO/LIMIT`, `BEGIN/COMMIT/ROLLBACK`, `HELP/EXIT`.
- Добавлены команды `forgedb fql <db> "<statement>" [--read-only]` и `forgedb shell <db> [--read-only] [--file <script.fql>]`, а также shell с stdin.
- Поддержаны quoted binary literals (включая `\\xHH` и `X'HEX'`), обратимый текстовый вывод GET/SCAN.
- Parser проверяет весь statement до выполнения: ≤64 KiB и ≤512 токенов, максимум 10 000 результатов SCAN (100 по умолчанию).
- Shell после ошибки продолжает работу; script останавливается на первой ошибке. При EXIT/EOF/error незавершённый BEGIN откатывается. Existing optimistic transaction commit использует WAL Sync.
- Добавлены CLI integration tests на reopen, CF isolation, binary values, invalid commands, read-only, scan bounds, rollback и REPL.

### Границы

- FQL — не SQL; нет SELECT/JOIN или сетевого интерфейса.
- Скрипт целиком не является одной транзакцией; committed statements до ошибки остаются durable.
- Нет межсемейного атомарного COMMIT, нет транзакционного SCAN до реализации own-writes range merge.
- Persisted WAL V1/SSTable V1/MANIFEST V2/CURRENT V1/CF_REGISTRY V1 остаются без изменений.

## [0.7.0] — 2026-11-14

### Column Families

- Добавлен `ColumnFamilies` facade с API create/list/drop и `ColumnFamilyId`-scoped get/put/delete/write/scan/snapshot/flush/compaction/optimistic transactions.
- Каждая именованная family хранится в отдельном подкаталоге и использует существующие WAL, SSTable, MANIFEST и MVCC state. Default database в корне остаётся совместимым со старым API.
- Новый `CF_REGISTRY V1` сохраняет ID↔name с CRC32C и проверками длины/версии; snapshot registry публикуется через sync/atomic rename и directory sync.
- Ошибка registry/missing registered family приводит к явной ошибке. Directory от незавершённого создания и drop сохраняются как orphan; ID никогда не переиспользуется.
- Добавлены интеграционные тесты на изоляцию данных, reopen/recovery, transactions, read-only, corruption и drop/re-create.
- CLI поддерживает `cf list/create/drop/put/get/delete/scan` с изолированными database roots; добавлены многопроцессные CLI integration tests.
- Проверка зарезервированных CF-путей отклоняет symlink и защищает от повторного использования dangling orphan path; create/drop не допускаются после close.

### Границы

- `WriteBatch` и `Transaction` атомарны только внутри одной family. Общего multi-family WAL, mixed-family atomic batch, глобального snapshot и unified MANIFEST нет.
- `WriteBatch::put_cf` с ненулевым ID остаётся отклонённым для legacy engine; named family получает обычный batch через `ColumnFamilies::write(id, batch)`.
- Drop не удаляет физические данные. Resource budgets для child DB не суммируются в одну общую квоту.
- Persisted-форматы прежних default баз не меняются; добавлен отдельный `CF_REGISTRY V1`.

## [0.6.2] — 2026-11-14

### Изменено

- `TableReader::open` использует `FileSystem::open_random_access` и проверяет fixed header/footer, index, Bloom filter, properties без загрузки всего SSTable в RAM.
- Data blocks читаются по проверенным BlockHandle offsets только по запросу, с CRC32C/trailer validation; существующие `get`, snapshot-aware indexed reads и transaction conflict detection сохраняются.
- Reader удерживает открытый file handle на время жизни `TableReader`, включая reader references старых `VersionSet`. Это необходимо для безопасной отложенной очистки SST при работе итераторов на Windows.
- `point_lookup_bench` дополнен throughput (ops/sec) и latencies p50/p95/p99 для cold/warm проходов без claims об ускорении.

### Тесты и ограничения

- Добавлен instrumented FileSystem тест на отсутствие full-file read при open и повторное cached чтение без disk I/O.
- Persisted WAL V1, SSTable V1, MANIFEST writer V2/reader V1-V2 и CURRENT V1 неизменны.
- `block_cache_size` ограничивает только decoded cache, а не index/filter, concurrent reads и весь RSS.
- Открытые file handles пока не ограничиваются `table_cache_capacity`; cross-restart garbage collection и background compaction остаются дальнейшей работой.

## [0.6.1] — 2026-11-10

### Исправлено

- `close()` больше не устанавливает `closed` и не извлекает WAL/MANIFEST writers до успешного sync обоих файлов. Неудачная синхронизация позволяет повторить закрытие и сохраняет process LOCK.
- `lock_state()` повторно проверяет состояние закрытия после захвата mutex, исключая окно между первичной проверкой и завершением параллельного close.
- Публичные `put/delete/write` при переполнении mutable memtable выполняют один synchronous flush и повторно проверяют batch без его копирования. Oversized batch не записывается частично.
- После leveled compaction выполняется безопасная best-effort очистка доказанно retired SST. Удерживаемые readers файлы не удаляются; ошибки unlink не отменяют уже установленную compaction.

### Проверка и документация

- Добавлены fault-injection и integration regression tests для close, automatic flush, atomic batch rejection и SST retirement.
- Исправлены устаревшие описания в ARCHITECTURE, SECURITY и публичных комментариях исходников.
- Отдельно обозначены пока зарезервированные `table_cache_capacity` и background-job settings.
- Persisted-форматы WAL V1, SSTable V1, MANIFEST V2 (reader V1/V2) не изменены.
- Полноценные background workers, restart-aware garbage collection и eager SST reader memory budget не входят в patch.

## [0.6.0] — 2026-11-10

### Добавлено

- Indexed snapshot-aware SST point lookup с Bloom filter и декодированием только запрошенных блоков.
- Lookup корректно проходит через границы data blocks, когда несколько MVCC-версий одного ключа записаны в разных блоках.
- Bounded LRU decoded-block cache по `Options::block_cache_size` с режимом `0` (disabled).
- Публичный `Database::cache_stats()` с hits/misses/evictions/bypasses и текущим учтённым объёмом блоков.
- Optimistic transaction conflict lookup по SST index вместо materialized full-table lookup.
- Binary search для выбора SSTable в non-overlapping L1+.
- Консервативный `Database::cleanup_obsolete_sstables()` и `CleanupReport`. Retired inputs ставятся в очередь только после synced MANIFEST installation и удаляются после освобождения конкретных TableReader.
- CLI `compact` запускает manual reference-aware cleanup после успешной compaction.
- Benchmark `point_lookup_bench` для холодного/тёплого проходов и короткий smoke-test в Linux/Windows CI.
- Regression tests: cache hit/eviction/disabled, split-key snapshots/tombstones, transactions after flush, scan pins и orphan files после рестарта.
- ADR 0012/0013, нормативный документ `docs/CACHE_AND_PERFORMANCE.md`.

### Совместимость и ограничения

- Persisted WAL V1, SSTable V1 и MANIFEST V2 не изменены.
- `TableReader::open` по-прежнему eagerly держит физические SST bytes в памяти. Decoded-block cache budget не ограничивает эту память; полноценный lazy table cache пока не реализован.
- Retired SST cleanup process-local; orphan files после restart автоматически не удаляются.
- Snapshot isolation сохраняет границы v0.5.0, serializable isolation не заявляется.
- Performance results зависят от окружения; в релизе не приводятся неподтверждённые проценты ускорения.

## [0.5.0] — 2026-11-10

### Добавлено

- Public `Database::begin_transaction()`, `Transaction` и `TransactionState`.
- Optimistic snapshot isolation: snapshot фиксируется при BEGIN и удерживается до terminal state.
- Own-write visibility: transaction читает последнюю buffered mutation раньше snapshot database state.
- Buffered `put`/`delete` и explicit rollback без WAL mutation.
- Write-write conflict detection по committed sequence numbers во всех live sources: mutable memtable, pending immutable memtable, L0 и L1+ SSTables.
- Единый public write gate, сериализующий conflict validation и последующий WAL append относительно обычных public writes.
- Atomic transaction commit одним существующим `WriteBatch` через WAL V1 path.
- Bounded transaction read set: лимит уникальных ключей и суммарного размера key bytes, validation до allocation.
- Проверка сохранения transaction snapshot при leveled compaction и конкурентного commit в нескольких потоках.
- CLI `forgedb transaction` / `forgedb tx` с `--put`, `--delete`, `--get`, `--rollback`, `--sync` и `--no-sync`.
- Stable CLI exit code `9` для transaction conflict.
- Deterministic transaction state-machine/reference-model test.
- CLI integration tests для commit, rollback и запрета `--disable-wal`.
- Документы `docs/TRANSACTIONS.md`, ADR 0011 и `docs/releases/V0.5.0.md`.

### Изменено

- Workspace version повышена до `0.5.0`.
- `StreamingDatabase` использует shared public write gate между clone handles.
- MVCC memtable предоставляет newest sequence lookup для conflict validation.
- `VersionSet` предоставляет correctness-first latest-sequence lookup по live SSTables с checksum validation.
- Compatibility documentation обновлена для v0.5.0.

### Гарантии transactions

- Transaction read snapshot не видит committed sequence выше sequence на BEGIN.
- Own buffered writes видимы самой transaction до commit и не видимы другим readers.
- Если written key изменился после BEGIN, commit отклоняется целиком, даже если value bytes затем вернулись к прежнему значению.
- После successful validation весь write set передаётся одним atomic WAL batch; partial transaction recovery не вводится.
- `DisableWal` для transaction commit запрещён.
- Active transaction участвует в existing SnapshotRegistry и тем самым в compaction retention oldest active snapshot.

### Persisted-форматы

v0.5.0 не меняет persisted layout.

| Формат | Read support | Write support |
|---|---|---|
| IDENTITY | 1 | 1 |
| Internal Key | 1 | 1 |
| WAL | 1 | 1 |
| SSTable | 1 | 1 |
| MANIFEST | 1, 2 | 2 |
| CURRENT | 1 | 1 |

### Ограничения

- Isolation — snapshot isolation, не serializable.
- Обязательна write-write conflict detection; full read-write validation пока отсутствует.
- Write skew, predicate/range locks и phantom protection не предотвращаются.
- Nested transactions, savepoints и automatic retry отсутствуют.
- Full FQL parser/shell остаётся milestone v0.8.0.
- SSTable conflict lookup correctness-first и может быть оптимизирован в v0.6 только после benchmark.

## [0.4.0] — 2026-11-10

### Добавлено

- Physical leveled compaction L0 → L1 и Ln → Ln+1.
- L0 overlap-closure picker и size-based picker для L1+.
- MVCC retention на основе `oldest_active_snapshot_sequence`.
- Conservative bottommost tombstone dropping.
- Output splitting без разрыва versions одного user key.
- Durable reservation output file numbers перед созданием compaction SSTables.
- Atomic MANIFEST installation: delete inputs + add outputs одним VersionEdit.
- Persisted L1+ metadata.
- MANIFEST V2 с `ADD_LEVEL_FILE` и `DELETE_LEVEL_FILE`.
- Чтение MANIFEST V1 и V2.
- Crash-safe V1 → V2 rotation при writable open; read-only V1 open не мигрирует данные.
- L0 slowdown/stop backpressure перед public writes.
- Automatic synchronous compaction после `flush()`.
- Public `Database::compact_range`.
- CLI `compact <database> [start] [end-exclusive]`.
- MANIFEST V1/V2 compatibility tests.
- Reopen regression test после L0 → L1 compaction.
- Unit tests snapshot boundary retention, bottommost tombstone и output splitting.
- Документы `docs/COMPACTION.md`, `docs/formats/MANIFEST_V2.md`, ADR 0010 и `docs/releases/V0.4.0.md`.

### Изменено

- Workspace version повышена до `0.4.0`.
- `VersionSet::open` восстанавливает physical L1+ из MANIFEST.
- `ManifestState` валидирует unique file numbers между всеми уровнями и non-overlap L1+.
- New databases записывают MANIFEST V2; writer v0.4 больше не создаёт новый V1 MANIFEST.
- WAL и SSTable persisted formats остаются V1.
- `flush()` после installation проверяет compaction pressure и может синхронно выполнить compaction.

### Crash consistency

- File numbers compaction outputs резервируются synced MANIFEST edit до создания файлов и не переиспользуются после crash.
- Output SSTables полностью проходят temp/write/sync/rename/directory-sync до installation edit.
- До synced installation authoritative остаются input files.
- После synced installation authoritative являются output files в target level.
- Unreferenced SST после crash не включается normal recovery автоматически.

### Persisted-форматы

| Формат | Текущая версия | Read support | Write support |
|---|---:|---|---|
| IDENTITY | 1 | 1 | 1 |
| Internal Key | 1 | 1 | 1 |
| WAL | 1 | 1 | 1 |
| SSTable | 1 | 1 | 1 |
| MANIFEST | 2 | 1, 2 | 2 |
| CURRENT | 1 | 1 | 1 |

### Ограничения

- Compaction остаётся synchronous; background worker pool ещё не реализован.
- Compaction job bounded `max_compaction_bytes`, но materialize-ит выбранные entries в пределах этого budget.
- Physical input SST после compaction пока не удаляются автоматически: reference-aware Windows-safe obsolete reaper ещё не реализован.
- Reverse iterator и transactions отсутствуют.
- Compaction metrics и range tombstones отсутствуют.

## [0.3.0] — 2026-08-05

### Добавлено

- MVCC memtable, сохраняющая версии internal keys.
- Cheap snapshots с registry активных sequence и проверкой принадлежности open handle.
- `ReadOptions` и snapshot-aware point reads.
- Immutable `VersionSet` с L0 newest-first lookup.
- Validated модель L1+ с sorted/non-overlap invariant.
- Forward merge iterator на binary heap.
- Block-at-a-time SSTable cursors и bounded resident memory.
- Public range scan с bounds и limit.
- File inventory с live/obsolete/orphan/temp/backup/user/unknown категориями.
- Неразрушающий `RecoveryPlan::inspect`.
- Quick/deep verify reports.
- CLI `scan`, `inventory`, `verify`, `verify --deep` и `inspect recovery-plan`.
- Model, snapshot, cursor, level-invariant, recovery-plan и deep-verify tests.
- Русские документы Full LSM read path, snapshots/MVCC и inventory/recovery/verify.

### Исправлено

- Read-write open больше не может пересоздать отсутствующий MANIFEST-owned current или previous WAL пустым файлом.
- Все MANIFEST-owned WAL проверяются до replay и append-open; отсутствие классифицируется как corruption.
- Range scan больше не materialize-ит SSTable целиком и удерживает только текущий data block каждого cursor.
- Чистая история v0.3 пересобрана поверх выпущенного `v0.2.0` без старых stacked commits.

### Изменено

- Workspace version повышена до `0.3.0`.
- Read path объединяет mutable, immutable и все файлы текущего VersionSet.
- Persisted-форматы остаются V1; новая версия формата не добавлена.
- L1+ пока представлены validated in-memory model и будут физически заполняться compaction milestone v0.4.0.

### Проверка

- Feature gate на head `620a90e9bd697c63efe92b4fee6c65f8636bf571` прошёл GitHub Actions run `31009363168`.
- Ubuntu stable и Windows stable прошли canonical rustfmt, strict Clippy `-D warnings`, workspace tests, doctests и release build.
- Ubuntu Rust 1.89 прошёл strict Clippy и workspace tests.

### Persisted-форматы

| Формат | Текущая версия | Чтение | Запись |
|---|---:|---:|---:|
| IDENTITY | 1 | 1 | 1 |
| Internal Key | 1 | 1 | 1 |
| WAL | 1 | 1 | 1 |
| SSTable | 1 | 1 | 1 |
| MANIFEST | 1 | 1 | 1 |
| CURRENT | 1 | 1 | 1 |

### Ограничения

- Физические L1+ files и leveled compaction ещё отсутствуют.
- Reverse iterator и transactions ещё отсутствуют.
- Flush синхронный; background compaction и write stalls появятся позже.
- Произвольные orphan/unknown-файлы не удаляются автоматически.

## [0.2.0] — 2026-08-05

### Добавлено

- Crate `forgedb-sstable` с версионируемым форматом SSTable V1.
- Фиксированные header/footer, checksummed data/index/filter/properties blocks.
- Prefix compression с restart points и строгим bounded decoder.
- Versioned Bloom filter без false negatives для добавленных ключей.
- Полная проверка database UUID, file number, sequence range, offsets, lengths и CRC32C.
- Crate `forgedb-manifest` с MANIFEST V1, VersionEdit и crash-safe CURRENT.
- Единая монотонная нумерация WAL, SSTable и MANIFEST metadata.
- Mutable/immutable memtable lifecycle для синхронного flush.
- Двухфазный WAL rotation и SSTable installation protocol.
- `Database::flush()` и point reads в порядке mutable → immutable → L0 от новых к старым.
- Recovery current и previous WAL в разных memtable generations.
- WAL-first bootstrap: initial WAL синхронизируется до публикации MANIFEST/CURRENT.
- Strict idempotent creation для header-only orphan WAL после crash до rotation edit.
- Fail-safe отказ от повторного использования WAL с complete frame или partial tail.
- Deterministic cleanup только reserved bootstrap artifacts при отсутствии CURRENT.
- Безопасное игнорирование unreferenced SSTable: orphan не включается в live state автоматически.
- Удаление obsolete WAL только после успешного sync MANIFEST installation edit.
- `flush_in_progress` и `Busy` для concurrent flush/close.
- Fatal writer state после MANIFEST append/sync error.
- `TableBuildRequest` для типизированного SSTable builder API без длинного позиционного списка аргументов.
- Integration tests reopen-after-flush, deterministic SST checksum corruption, orphan SST, missing live WAL, WAL bootstrap/rotation retry и deterministic model.
- Crash recovery matrix `docs/CRASH_RECOVERY_MATRIX_V0.2.md`.
- Release notes `docs/releases/V0.2.0.md`.
- Русские нормативные документы SSTable V1, MANIFEST V1 и CURRENT V1.

### Исправлено

- Previous и current WAL больше не смешиваются в одну mutable memtable после crash между rotation и installation.
- Повторный crash не может исключить previous WAL из MANIFEST до установки соответствующего SSTable.
- Отсутствующий MANIFEST-owned WAL больше не пересоздаётся пустым и блокирует open как corruption.
- Header-only WAL, оставшийся до публикации CURRENT или rotation edit, может быть безопасно повторно использован.
- Non-empty orphan WAL сохраняется и блокирует flush вместо удаления или truncate.
- Windows bootstrap retry не зависит от replacement semantics `std::fs::rename`: reserved destination очищается до установки нового MANIFEST.
- `Database::close()` публикует closed state только после успешного WAL/MANIFEST sync.
- Старый небезопасный `database.rs` удалён; активна generation-safe state machine.
- Рассинхронизированный `Cargo.lock` обновлён до полного workspace `0.2.0`.
- Flaky corruption-тесты теперь гарантированно изменяют сохранённый CRC через XOR.
- Удалены локальные `clone_on_copy` и `too_many_arguments` lint-исключения из `forgedb-sstable`.

### Изменено

- Workspace version повышена до `0.2.0`.
- WAL получил canonical numbered generations.
- Public `create_wal` идемпотентен только для строго проверенного header-only generation.
- Public `create_manifest` гарантирует WAL-before-CURRENT bootstrap и запрещает reinitialize при существующем CURRENT.
- Memtable различает `Missing`, `Value` и `Tombstone`.
- Открытие базы проверяет все SSTables и WAL, на которые ссылается MANIFEST.
- CI использует `actions/checkout@v6`, зафиксированный `Cargo.lock` и `--locked` для Clippy/tests/release build.
- Все crates наследуют единый strict workspace lint policy.
- Release gate подтверждён на Ubuntu stable, Windows stable и Rust 1.89.

### Persisted-форматы

| Формат | Текущая версия | Чтение | Запись |
|---|---:|---:|---:|
| IDENTITY | 1 | 1 | 1 |
| Internal Key | 1 | 1 | 1 |
| WAL | 1 | 1 | 1 |
| SSTable | 1 | 1 | 1 |
| MANIFEST | 1 | 1 | 1 |
| CURRENT | 1 | 1 | 1 |

### Ограничения

- Только L0; leveled compaction ещё отсутствует.
- Range scan, snapshots и transactions ещё отсутствуют.
- Flush синхронный; background worker и write stalls появятся позже.
- SSTable reader версии 0.2 bounded-загружает файл в память.
- Произвольные orphan/unknown-файлы не удаляются автоматически и пока не имеют отдельного CLI inventory report.

## [0.1.0] — 2026-08-03

### Добавлено

- Новый crate `forgedb-wal` с форматом WAL V1.
- Фиксированный versioned-заголовок WAL и один атомарный кадр на `WriteBatch`.
- CRC32C Castagnoli для заголовка файла и каждого полного кадра.
- Bounded decoder с проверкой длин, operation count, varint, reserved fields и sequence range до allocation.
- Строгий replay без resynchronization после corruption.
- Безопасная обработка и синхронизированное усечение только последнего физически неполного кадра.
- Mutable memtable на `BTreeMap` с preflight memory accounting.
- `Database::open`, `put`, `get`, `delete`, `write` и `close`.
- Режимы `Sync`, `NoSync` и `DisableWal`.
- Атомарное применение batch после требуемой durability boundary.
- Read-only открытие с replay и запретом записи.
- CLI-команды `put`, `get` и `delete`.
- Process-abort test для подтверждённой `Sync`-записи.
- Deterministic model test, corruption tests и тест sequence-gap после `DisableWal`.
- Русская нормативная документация WAL, write/read path, recovery, durability и compatibility.

### Изменено

- Workspace version повышена до `0.1.0`.
- `Database::close` синхронизирует WAL и освобождает системную блокировку.
- Файловая абстракция получила синхронизированный `truncate_file`.
- Replay разрешает возрастающие sequence gaps, но запрещает пересечения и откат.

### Гарантии

- Успешный `Sync` выполняет WAL `sync_all` до видимости batch в memtable.
- Полный batch либо целиком replayed, либо не применяется.
- Checksum mismatch полного кадра блокирует открытие.
- Неизвестные будущие версии persisted-форматов отклоняются.

### Ограничения

- Нет SSTable, MANIFEST, flush, compaction, snapshots и transactions.
- Используется один фиксированный WAL без rotation.
- Данные находятся только в mutable memtable и восстанавливаются из WAL при каждом открытии.

## [0.0.1] — 2026-08-03

### Добавлено

- Cargo workspace с crates `forgedb`, `forgedb-core` и `forgedb-fs`.
- Rust Edition 2024 и минимальная поддерживаемая версия Rust 1.89.
- Единая модель ошибок и проверяемые `Options`.
- Примитивы `DatabaseId`, `SequenceNumber`, `ColumnFamilyId` и `ValueType`.
- Логический comparator internal keys и bounded codec Internal Key V1.
- `WriteBatch` с атомарным изменением, лимитами и checked size accounting.
- Файловая абстракция и native-реализация.
- Системная эксклюзивная блокировка базы.
- Версионируемый и синхронизируемый файл `IDENTITY`.
- Unit tests, deterministic property tests, Linux/Windows CI, документация и ADR.

### Не входило в версию

- WAL, memtable, SSTable, MANIFEST, read/write API и гарантии пользовательских данных отсутствовали.
