# Cache and Performance — ForgeDB 1.x

[Документация](README.md) · [ForgeDB](../README.md)

## Назначение

v0.6.0 ускоряет point reads и optimistic transaction conflict validation, не меняя WAL, SSTable и MANIFEST persisted layouts. Основной принцип: использовать проверенный индекс SSTable и Bloom filter вместо повторной материализации всех entries при каждом `get`.

## Путь чтения

Публичный `Database::get` ищет значение в mutable memtable, затем в pending immutable memtable и после этого в актуальном `VersionSet`. Проверяются L0-файлы от нового к старому и non-overlapping L1+.

Для каждого подходящего SSTable вызывается `TableReader::get_at_cached`:

1. Проверяются границы ключей из MANIFEST и Bloom filter, чтобы исключить заведомо неподходящие файлы.
2. По индексным separator keys находится первый data block, в котором может начаться искомый user key.
3. Block декодируется и проверяется, затем результаты могут попасть в LRU-кэш.
4. Если версии одного user key занимают несколько data blocks, чтение продолжается до первой версии, видимой на snapshot sequence, либо до ключа, следующего за искомым.
5. Tombstone скрывает предыдущие значения, в том числе при snapshot reads.

Внутри L1+ выбранный файл находится бинарным поиском по непересекающимся диапазонам. Отсутствующий ключ не требует сканирования всей таблицы.

Transaction validation использует `latest_sequence_after_cached`, сравнивает committed sequence с BEGIN snapshot и сохраняет write-write conflict guarantees v0.5.0, включая ABA. Прежний `read_entries` применялся для compaction до streaming merge; не используется на обычном point lookup.

## Bounded decoded-block cache

`Options::block_cache_size` задаёт верхний бюджет **учтённых декодированных SST data blocks**, в байтах. Значение `0` отключает хранение блоков в LRU. Кэш создаётся для каждого открытого `Database` и разделяется поколениями его `VersionSet`, включая snapshots и транзакции.

Ключ кэша — (`file_number`, `block_index`); номера файлов не переиспользуются. В кэш допускаются только успешно проверенные и декодированные данные. Данные с ошибкой checksum/decoder не помещаются в кэш. При заполнении бюджета вытесняется давно не использовавшийся block. Слишком большой block можно прочитать, но нельзя удерживать в кэше поверх бюджета.

Для мониторинга:

```rust
let database = forgedb::Database::open("./data", forgedb::Options::default())?;
let stats = database.cache_stats()?;
println!("hits={}, misses={}, evictions={}", stats.hits, stats.misses, stats.evictions);
```

`CacheStats` также содержит `bypasses`, `resident_blocks`, `resident_bytes`, `capacity_bytes`. Счётчики относятся только к данному открытому экземпляру. Они не являются метриками disk reads, throughput или общего RSS.

**Граница v0.6.2:** `TableReader::open` НЕ загружает физические bytes SSTable целиком. При открытии выполняются bounded random-access чтения header, footer, index, Bloom filter и properties; data blocks читаются по требованию и снова проверяются CRC32C. Память index/filter, временные блоки, concurrent reads, memtables и range iterators не входят в `CacheStats::resident_bytes`. `block_cache_size` по-прежнему ограничивает только декодированный кэш — **не общий RSS**. До v0.8.1 каждый живой `TableReader` удерживал file handle; актуальная FD политика описана ниже. Этот релиз не предоставляет полноценный total-RSS/FD budget.

## Bounded native SST file handle cache (v0.8.1)

`Options::table_cache_capacity` ограничивает resident OS handles для **point-read SST LRU pool** данного `Database`. Значение по умолчанию 512; ноль запрещён. Это независимый бюджет: `block_cache_size` учитывает decoded data blocks в RAM, `table_cache_capacity` — именно File handles. Потребление памяти индексов, Bloom filters, memtables и временных буферов не ограничено этой опцией.

При открытии базы каждый SST проверяется (header/footer/index/filter/properties), но начальный FD не удерживается. Когда требуется физически прочитать data block, pool выбирает resident handle либо выселяет старейший FD и заново открывает immutable файл по canonical SST path. Reopen проверяет file size, DB identity, SST number, sequence range и header checksum, затем обычный CRC32C блока. Shared `Arc<TableHandlePool>` используется всеми `VersionSet` поколениями.

До v1.4.0 чтения и LRU eviction сериализовались одним mutex. С v1.4.0 callback читает вне pool mutex с pin-aware eviction. До сравнительных benchmark нельзя утверждать универсальное ускорение.

Метрики можно получить через `Database::table_handle_stats()` или `ColumnFamilies::table_handle_stats(id)`:

```rust
let handles = database.table_handle_stats()?;
println!("open={}/{} hits={} misses={} evictions={} reopens={}",
    handles.open_handles, handles.capacity, handles.hits, handles.misses,
    handles.evictions, handles.reopens);
```

**Историческая граница v0.8.1:** streaming и compaction inputs подключены к pool в v0.8.2; WAL/MANIFEST/LOCK, outputs, временные validation files и другие families не покрываются и сейчас. File-references retired SST продолжают защищаться `Weak<TableReader>`; при cleanup его pooled FD закрывается перед Windows remove_file. Полная общая политика — Issue #31.

## Streaming scan и compaction inputs: общий LRU (v0.8.2)

Ранее `SstEntryCursor` удерживал свой `File` на весь срок `DbIterator`. Начиная с v0.8.2 constructor `open_pooled` закрывает initial File после проверки header/footer/index/filter/properties и первого data block. Последующие блоки читаются через native `TableHandlePool` (до v1.4.0 под общим mutex); проверка CRC32C и повторная проверка identity/header/size при reopen остаются.

Compaction input reader тоже использует этот pool, поэтому обычные GET, streaming scan и compaction input не держат отдельные долгоживущие SST handles. Это историческая граница v0.8.2: с v1.3.0 compaction использует streaming merge; меньший RSS не гарантируется.

`table_cache_capacity` — resident limit **только одного SST read pool**; начальный cursor metadata validation кратковременно открывает File вне pool. Поэтому `open_handles <= capacity` не означает, что число всех OS FD не может превышать capacity. Отдельные handles: WAL/MANIFEST, SST outputs, deep verify и именованные child databases. Метрика `Database::table_handle_stats()` измеряет именно pool. Benchmark latency/throughput нужно сравнивать отдельно, поскольку shared mutex может усиливать contention.

## Hot-path оптимизации v0.9.0

**Native FD LRU:** `TableHandlePool` хранит `BTreeMap<file_number, File>` с metadata и отдельный упорядоченный `BTreeSet<(access_clock, file_number)>`. Выбор oldest handle при miss больше не сканирует N открытых файлов, а занимает O(log N); обновление индекса на hit/miss тоже O(log N) и добавляет O(N) служебной памяти. Исторически pooled callback был под общим mutex; с v1.4.0 чтения выполняются вне него.

**Snapshot merge:** `DbIterator` на каждой позиции не копирует полный value для проверки порядка. Ветви невидимых MVCC версий и уже подавленных older versions не клонируют values. Это особенно важно для больших записей и истории перезаписей; data block decode и проверки checksum остаются обязательными.

**Optimistic conflicts:** L0 сохраняет перебор с sequence cutoff, L1+ использует бинарный range lookup по строго непересекающимся SST. Максимальная committed sequence для ключа не пропускается по одним лишь global statistics: таблица пропускается только при `largest_sequence <= max(threshold, newest_found)`.

**Streaming SCAN setup:** `VersionSet::files_for_scan` обходит L0 newest-first и L1+ через borrowed iterator, не выделяя массив копий `TableHandle` для всех live SST. При узком range курсоры открываются только для пересечённых таблиц. Проверка overlap по всем SST остаётся линейной и не объявляется binary range seek.

Для отдельных измерений есть `performance_bench`; вводимые параметры, вывод (p50/p95/p99/ops/sec) и сравнение описаны в [PERFORMANCE_BENCHMARK.md](PERFORMANCE_BENCHMARK.md). CI smoke подтверждает работоспособность, но не является latency SLA и не доказывает ускорения при всех workloads.

## Binary SST range planning (v1.0.0)

При `SCAN` диапазонные границы теперь используются **до** открытия readers. На L0 файл может перекрываться с соседними, поэтому L0 по-прежнему проверяется в newest-first порядке. На отсортированных непересекающихся уровнях L1+ `partition_point` находит первый кандидат с `largest_user_key >= lower`, затем итератор заканчивается, когда `smallest_user_key > upper`. Это O(log N + K) вместо O(N) candidate selection для L1+, без массива копий всех SST.

Для excluded bounds индексный pruning консервативен: может взять лишнюю пограничную SST, но не пропускает нужную. Точная `OwnedRange::overlaps` проверка и merge snapshot/tombstone logic остаются обязательными. Улучшенная сложность не означает доказанное снижение p99 на любом workload.

## Range scan

Публичный `scan` использует прежние block-at-a-time SST cursors и merge iterator с range bounds. Он не использует кэш декодированных point-lookup blocks. Iterator удерживает выбранный `Arc<VersionSet>`, чтобы файлы оставались доступны до завершения чтения.

## Безопасная очистка retired SSTables

После successful leveled compaction MANIFEST V2 определяет новую live topology; только тогда input SSTable ставятся в локальную очередь retirement. Для каждого input хранится weak reference на соответствующий `TableReader`.

`Database::cleanup_obsolete_sstables()`:

- проверяет writable/open состояние базы и отсутствие concurrent flush/compaction;
- не удаляет SST, если его file number ещё присутствует в current VersionSet;
- откладывает удаление, пока остаётся хотя бы один reader указанного SSTable, включая reader из старой версии/итератора;
- удаляет только canonical SST names из списка, выведенного доказанным synced compaction edit текущего процесса;
- освобождает cached blocks удалённого файла, синхронизирует каталог после успешных удалений;
- возвращает `CleanupReport` с `removed`, `deferred`, `absent`, `failed`; неудачное физическое удаление можно повторить, не меняя логическую топологию.

В v0.6.1 после завершения leveled compaction запускается best-effort cleanup. Ошибка unlink не превращает уже установленную compaction в неуспешную операцию; явный `Database::cleanup_obsolete_sstables()` по-прежнему возвращает отчёт и позволяет повторять удаление после освобождения readers. Cleanup не запускается при каждом чтении или при открытии базы. После restart неопознанные orphan-файлы сохраняются.

**Важная граница:** reader lifetime остаётся process-local, но с v1.2.0 durable retirement journal позволяет безопасно повторять GC после restart. Произвольные orphan SST без journal evidence, backups, unknown и user files сохраняются. Подробности: [RECOVERY.md](RECOVERY.md).

## Воспроизводимые измерения

Benchmark без сторонних зависимостей:

```bash
cargo run --locked --release -p forgedb --example point_lookup_bench -- 8192 50000
```

Аргументы: число ключей и число point reads за проход. Временная база создаётся с согласованным набором ключей. Программа выполняет подготовку, cold и warm проходы, проверяет наличие каждого прочитанного ключа и выводит длительности и cache counters.

Сравнение проводят на одинаковом железе, Rust toolchain, объёме данных, cache budget и наборе запросов. Числа из одного запуска не являются гарантированным ускорением, а кэш ОС может влиять на cold/warm сравнение. Необходимые профили: cache disabled, small cache с eviction, warm-cache, read-after-flush, transaction conflict after SST flush. С v0.6.2 benchmark также выводит read throughput (ops/s) и p50/p95/p99 в наносекундах для каждого прохода. Измеряется время вызовов `get`, а не чистая задержка диска; на результаты влияют scheduler, OS page cache, allocator и размер выборки. CI выполняет короткий smoke-run без числового порога производительности.

## Протоколы и диагностика

Persisted-format impact: **нет**. WAL V1, SSTable V1, MANIFEST V2 (reader также V1), CURRENT V1. Data blocks не переписываются при cache fill или cleanup. `verify(VerifyOptions::deep())` проверяет содержимое исходных live SST независимым полным reader path; кэш не скрывает persisted corruption.

См. [READ_PATH.md](READ_PATH.md), [COMPACTION.md](COMPACTION.md), [RECOVERY.md](RECOVERY.md), [INVARIANTS.md](INVARIANTS.md) и ADR 0012/0013.

## v1.4.0

Pin-aware SST handles, segmented cache (1–16 shards с фиксированными квотами), B-tree memtable seeks, binary seek внутри blocks и Bloom по distinct user keys. Детали, исключения и воспроизводимые сравнения: [Performance Engine II](PERFORMANCE_ENGINE_II.md), [benchmark](BENCHMARK_ENGINES.md).
