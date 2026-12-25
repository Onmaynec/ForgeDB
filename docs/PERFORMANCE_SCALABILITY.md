# Performance & Scalability — v1.6.0

[Документация](README.md) · [Релиз](releases/V1.6.0.md)

## API и миграция

Формат данных не меняется. При открытии прежние пользовательские `Options`
остаются допустимыми. Новая default memtable — 66 MiB; `max_value_size` прежний
64 MiB. `Options::effective_max_value_size(key_size)` сообщает консервативный
размер одного значения с учётом ключа, encoded batch и memtable overhead.
Batch, не помещающийся даже в пустую memtable, отклоняется до WAL/flush.
Shared governor может отклонить допустимый local batch независимо.

`Database::multi_get` возвращает упорядоченные результаты в одном MVCC view.
Сумма длин всех возвращаемых values ограничена `Options::max_batch_size`;
`multi_get_bounded(keys, read_options, max_result_bytes)` устанавливает
дополнительный меньший лимит. Отказ `ResourceLimit { resource:
"multi_get_result_bytes", ... }` означает отсутствие частичного результата.
Пустые/отсутствующие значения не потребляют payload budget; дубликаты
учитываются отдельно. Число keys ограничено max_batch_operations. В этот
payload budget не входят Vec headers, ключи caller, cache и один временный
disk lookup; это не process RSS quota.

`Transaction::get` ищет последнюю mutation в B-tree (log distinct keys).
Индекс удерживает один дополнительный key и index на distinct key,
ограниченные max_batch_size и max_batch_operations; значения не копируются
в индекс. Rollback-to-savepoint восстанавливает индекс из оставшегося batch.
Порядок mutations в WAL не изменён.

Для scan читаются только записи выбранного диапазона, видимые на горизонте
snapshot, и соответствующие SST blocks. Reverse scan включает блок,
пересекающий верхнюю границу, в том числе версии одного ключа через несколько
blocks. Частичный scan не заменяет полную проверку SST. Обычные point/range
reads и compaction всегда проверяют CRC; legacy `verify_checksums` fields
сохраняются для source compatibility. Только `VerifyOptions::verify_checksums=false`
отключает CRC data blocks для диагностики, но metadata CRC и структурные
проверки всегда обязательны. Deep verify повторно валидирует metadata и
потоково декодирует все data blocks без материализации целого файла.

## Tuning profiles

```rust
use forgedb::{Database, ResourceGovernor, TuningProfile};
use std::sync::Arc;

let (options, limits) = TuningProfile::LowMemory.configuration()?;
let resources = Arc::new(ResourceGovernor::new(limits)?);
let database = Database::open_with_resources("example-db", options, resources)?;
# Ok::<(), forgedb::Error>(())
```

| Profile | Memtable, MiB | Value max, MiB | Cache, MiB | SST handles | Compaction, MiB |
|---|---:|---:|---:|---:|---:|
| LowMemory | 8 | 4 | 16 | 32 | 64 |
| ReadHeavy | 32 | 16 | 512 | 512 | 256 |
| WriteHeavy | 128 | 64 | 64 | 128 | 512 |

`Options::validate_with_resources` проверяет согласованность максимальной
записи, двух memtable generations, maintenance, iterator и metadata budget.
Это starting configurations, не динамическое tuning. Существующие open API
не требуют строгого paired validation, чтобы не ломать opt-in маленькие
бюджеты. Для нескольких открытых DB/CF ресурсные квоты суммируются.

## Compaction и метрики

Full closure остаётся первым выбором. При превышении input budget допустим
старейший файл компонента и все пересечения target level. Если этот план не
помещается, picker пытается опустить препятствующие lower-level files.
Metadata-only promotion сохраняет file number, bytes, TableReader lease и
все версии. Если новый и старый SST содержат ровно один и тот же user key,
старый sequence range строго предшествует новому, а каждый active snapshot
уже видит новый SST, target может быть retired без merge. Новый файл
проходит full data verification; fingerprint старого записывается в durable
retirement journal до MANIFEST edit. Старый iterator продолжает удерживать
reader lease. Bottommost проверяется по полному span входов.

При отсутствии безопасного выполнимого плана (например, indivisible group
версий одного ключа с активным старым snapshot) сохраняется явный
ResourceLimit; не следует бесконечно повторять запись с тем же лимитом.
Увеличьте budget или освободите ненужные snapshots после проверки приложения.
Не гарантируется успешное слияние любого layout при сколь угодно малом cap.

`Database::maintenance_stats()`: counters с момента open, только успешные
installations; не persisted и не атомарны с внешними OS metrics. SST write
amplification = (flush + compaction output bytes) / acknowledged batch payload;
merge/retirement read estimate = (input + retirement fingerprints + replacement
verification bytes) / payload. Space estimate = live SST bytes / logical
live key+value bytes; отдельно существуют WAL, MANIFEST, obsolete files,
transient outputs и filesystem overhead. Не включены point reads, failed jobs,
физический device I/O, WAL headers/fsync.

## Воспроизводимые бенчмарки

Linux, Rust 1.89.0, release build, фиксированные binary keys, 256 B values,
20 000 rows, 200 узких чтений forward/reverse, 2 000 transaction gets,
идентичный исходник примера для обоих тегов. Engine cache warm для повторных
запросов; OS cache намеренно не сбрасывается. Сравнение latency измеряет
один запрос, RSS — maximum RSS всего процесса, включая setup, governor
iterator peak — оценку удерживаемых структур.

```sh
python3 scripts/benchmark_scalability.py --baseline v1.5.0 --rows 20000 --trials 3 --gate
cargo run --locked --release -p forgedb --example churn_bench -- 4096 1024 3
```

CI сравнивает median per-run P95/P99, RSS и iterator peak с v1.5.0;
пороги 1.15x / 1.25x / 1.30x / 1.0x. Это точечный regression gate,
а не production SLO. Пример churn использует ограниченные batches,
проверяет mutations, делает deep verify и reopen. Engine-cold последующее
чтение в новом handle не является cold OS storage.

For v1.12.0 dedicated-host runs, use the [Dedicated release soak](../.github/workflows/dedicated-soak.yml) workflow or the following equivalent command for each row count. The logical value payload is exactly 1, 10 or 100 GiB; the database's physical footprint will differ. Use a private scratch filesystem with at least four times the dataset size free (this is a preflight check, not a reservation).

```sh
# ROWS: 8192 / 81920 / 819200; DURATION: 43200 / 86400.
# Set all six limits to approved positive workload-specific values first.
python scripts/benchmark_soak.py --rows "$ROWS" --value-bytes 131072 \
  --seconds "$DURATION" --data-root "$SCRATCH" --setup-grace-seconds 14400 \
  --durability sync --require-cold-cache \
  --max-rss-mb "$MAX_RSS_MB" --max-p95-batch-ms "$MAX_P95_BATCH_MS" \
  --max-p99-batch-ms "$MAX_P99_BATCH_MS" --max-sst-write-amp "$MAX_SST_WRITE_AMP" \
  --max-merge-read-amp "$MAX_MERGE_READ_AMP" --max-live-space-amp "$MAX_LIVE_SPACE_AMP" \
  --output "target/soak-$ROWS.json"
```

The measured duration is the churn phase (including periodic flushes). A fixed-size logarithmic histogram covers **all** batches and reports conservative nearest-rank upper bounds; initial loading and final deep verification are not timed as individual batches. Churn-only amplification excludes the initial load and includes final flush; lifetime counters remain in the report. Three separate post-churn live-key reads are made after fresh opens. On Linux, before each read the child pauses, the parent evicts only its own SST file pages with `posix_fadvise`, and `mincore` must confirm zero remaining resident pages; disk/controller caches are not controlled. Failure to verify cache state, incomplete duration, an invalid read or exceeded gate fails the run. No global cache drops; tmpfs is not a suitable cold-storage filesystem. The commands describe acceptance profiles, not completed long runs.

## Зафиксированный локальный результат

Медиана трёх независимых запусков focused gate в Linux sandbox, Rust 1.89.0.
20 000 rows; время в микросекундах, RSS в KiB.

| Workload | P95 v1.5.0 → v1.6.0 | P99 v1.5.0 → v1.6.0 | RSS v1.5.0 → v1.6.0 | Iterator peak |
|---|---:|---:|---:|---:|
| Narrow mutable scan | 1969.514 → 2.103 | 2724.245 → 2.654 | 17408 → 10268 | 7440000 → 372 B |
| Narrow SST scan | 23070.040 → 22.274 | 30304.683 → 43.935 | 18032 → 18076 | 85280 → 10840 B |
| Own-write transaction get | 32.649 → 0.260 | 50.946 → 0.341 | 8448 → 8448 | n/a |

Пороговая проверка прошла. Это не сравнение общей пропускной способности.
На отдельном 3-second churn (4096 исходных rows, 1024 B) выполнено 195136
mutations, SST write amp 1.1306, merge/retirement read estimate 2.2191,
live SST space estimate 1.0291.

Пример `compaction_bench` допускает запуск идентичного исходника на v1.5.0
и v1.6.0 (скопировать файл примера в detached worktree тега, build --release).
Параметры — budget bytes и число повторов overwrite+flush.

```sh
cargo run --locked --release -p forgedb --example compaction_bench -- 4096 80
cargo run --locked --release -p forgedb --example compaction_bench -- 32768 80
```

| Budget | v1.5.0 completed / 80 | v1.6.0 completed / 80 | P95 (v1.5 → v1.6), µs |
|---|---:|---:|---:|
| 4 KiB | 1 | 80 | n/a (baseline failed) → 144.544 |
| 32 KiB | 80 | 80 | 250.091 → 260.697 |

Один локальный сравнительный прогон. При 32 KiB engine-cold read
13.971 → 8.342 µs, warm 2.924 → 1.913 µs; обычная compaction P95
в этом прогоне немного выросла, поэтому общего ускорения maintenance не
заявляем. При 4 KiB baseline возвращал `compaction_input_bytes` 7252 > 4096;
новый тест подтверждает zero rewritten compaction output для этого
одноключевого workload без активных snapshots. Fingerprint I/O сохраняется.

## Independent read-path benchmark (v1.12.0)

The independent runner records raw trial output and host/toolchain metadata for
mutable and SST-backed point-range scans, point GET, MultiGet, full forward and
reverse scans, plus transaction GET. P50/P95/P99 latency and iterator peak
bytes are emitted per workload.

Run it locally from the repository root:

```sh
python scripts/benchmark_independent.py --rows 20000 --queries 500 --trials 5 --output target/independent-benchmarks.json
```

The same command works in PowerShell. The runner builds the release benchmark
example with `cargo build --locked` and writes a JSON report containing raw
trials and environment metadata.

The companion
[`independent-benchmarks.yml`](../.github/workflows/independent-benchmarks.yml)
defines equivalent Windows and Linux jobs. GitHub only exposes
`workflow_dispatch` after the workflow file is present on the repository's
default branch. Until this workflow is intentionally promoted from
`develop` to `main`, use the local command above; this work does not update
`main`.

A report is a measurement artifact unless the caller supplies an approved paired `--gate-ratio`. The latter requires at least three paired trials and also checks governor and RSS metrics; missing values fail closed. For identical candidate and baseline harnesses, Linux `--verified-cold --mode sst_scan --mode sst_reverse --data-root /path/to/scratch` measures first scans after verified private SST eviction and a second warm pass. Full-scan p95/p99 fields each describe the single first pass, not population tail estimates. Compare trials only
under equivalent workload and host conditions; do not infer cross-platform
performance from shared hosted-runner timings alone.

## Extended churn soak (manual)

The regular pull-request workload remains a short smoke test. For longer
resource and amplification observations, dispatch the
[Extended churn soak](../.github/workflows/extended-soak.yml) workflow.

The workflow runs the same deterministic churn workload on Windows and Linux.
It records the requested and actual duration, host/toolchain metadata, P95/P99
batch latency, committed payload, flush and compaction byte counters,
SST write amplification, merge/retirement read estimate, live-SST space
amplification and peak RSS. Each OS uploads its raw JSON report.

Default workload: 65,536 keys, 512-byte values and 60 minutes. The duration may
be set from 1 second to 4 hours. Optional P95/P99 batch-latency, RSS,
write-amplification, merge-read-amplification and live-space limits are
caller-supplied; a value of zero disables that gate.

Run the same workload locally from the repository root:

```sh
python scripts/benchmark_soak.py --rows 65536 --value-bytes 512 --seconds 3600 --output target/soak-report.json
```

Add caller-selected limits as needed, for example
`--max-p95-batch-ms 5 --max-p99-batch-ms 20 --max-rss-mb 2048`. A report is a
workload-specific measurement, not an SLA. Compare runs only when OS image,
hardware class, toolchain, key count, value size, duration and gate settings are
equivalent.

GitHub only exposes `workflow_dispatch` after the workflow file is present on
the repository's default branch. Until this workflow is intentionally
promoted from `develop` to `main`, use the local command above; this work does
not update `main`.

See [v1.12.0 performance evidence](releases/V1.12.0-PERFORMANCE-VALIDATION.md) for verified measurements and outstanding release gates.
