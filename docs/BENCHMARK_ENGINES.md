# Benchmark Performance Engine II — v1.4.0

[Документация](README.md) · [ForgeDB](../README.md)

## Воспроизведение

Сравнение выполняется отдельным Cargo workspace `scripts/benchmarks/engines` с собственным Cargo.lock. External engine dependencies не входят в библиотеку, CLI, обычные workspace builds или published Rust packages.

```bash
# Linux: compiler C++, libclang + заголовки Clang для bindgen
python scripts/benchmark_engines.py --keys 6000 --trials 2 --baseline v1.3.0
# только ForgeDB, без сборки внешних движков
python scripts/benchmark_engines.py --engine forge --engine forge-group --keys 6000 --baseline v1.3.0
```

Можно передать `--data-root /path/on/test-filesystem`, `--target-dir`, `--exe` для уже собранного harness. Данные создаются только в новых временных каталогах. Baseline — настоящий tagged source v1.3.0, собранный с тем же harness без новых API. Отдельный manual GitHub workflow **Engine benchmark** сохраняет JSON отчёт как artifact.

## v1.12.0 reproduction

The release PR runs the existing 8-byte key / 256-byte value Sync protocol on both Linux and Windows, with three alternating/rotated trials and complete raw subprocess output. The current lockfile pins redb 5.0.1, Fjall 3.1.13 and the RocksDB Rust wrapper 0.25.0; the older results below used different dependency versions. The full comparison includes RocksDB, redb, Fjall, current ForgeDB with/without group commit, and the actual v1.3.0 tag. The separate portable job omits RocksDB and the old tag. On Windows, install a compatible LLVM/libclang and Visual Studio C++ toolchain before building RocksDB.

```sh
python scripts/benchmark_engines.py --keys 6000 --trials 3 --baseline v1.3.0 --data-root /path/to/scratch --metadata-output engine-environment.json > engine-benchmark.json
```

The metadata captures the source and baseline commits, harness/lockfile/binary hashes, dependency versions, command, dataset, compiler, host memory, filesystem and durability/cache policy. All process-exit readbacks must pass. OS cache state is uncontrolled; these are not cold-storage results. The separate [v1.11 six-engine matrix](BENCHMARK_MATRIX.md) is not interchangeable with this protocol. See [v1.12.0 evidence](releases/V1.12.0-PERFORMANCE-VALIDATION.md) for actual artifacts.

## Условия и методика

- Linux x86_64, kernel 6.18.57, ext4 workspace (/dev/vdb), Rust stable 1.100.1, GCC 14.2, release profile. Rocks C++ сборка с `-g0 -O2`, отключены compression features; использован bindgen с GCC system include при отсутствии resource headers Clang.
- ForgeDB v1.3.0, v1.4.0 background без grouping и background + group commit (collection delay 50 μs). RocksDB Rust wrapper **0.24.0** (librocksdb-sys 10.4.2); redb **2.6.3**, Fjall **2.11.2**. Версии зафиксированы lockfile, не сравниваются автоматически с latest.
- 6000 distinct 8-byte big-endian keys, 256-byte values, фиксированный PRNG. Sequential Sync put, random updates, random/sequential gets, mixed workload 50/50, 4 writers (disjoint keys), 4 readers, ordered full scans, explicit maintenance, post-maintenance point and parallel reads, clean reopen. Все reads проверяют reference values; после scan/reopen проверяются все данные. Отдельный fresh child записывает все Sync ACKs и завершается кодом 91 без destructors; другой процесс измеряет open/recovery и проверяет каждый ключ. Это **process exit**, не отключение питания.
- Каждый write получает durable ACK: ForgeDB Sync/WAL sync_all; RocksDB WriteOptions sync=true, WAL enabled (движок по умолчанию выбирает fsync/fdatasync); redb transaction Durability::Immediate; Fjall atomic batch с PersistMode::SyncAll. Не сравнивается NoSync с Sync. Библиотеки используют разные физические протоколы и разные гарантии помимо durable per-key writes.
- Приблизительно 16 MiB cache, LSM 4 MiB memtable (Fjall 8 MiB total write buffer, Rocks two buffers), compression off, два background jobs Rocks, один flush/compaction worker Fjall, один serialized maintenance task ForgeDB. redb использует B-tree и не имеет LSM memtable. Другие параметры остаются engine defaults.
- Каждый case в новом каталоге и отдельном процессе; два прогона с изменённым порядком движков. Отдельные latency percentiles сэмплируются на caller; throughput включает thread creation/barrier в parallel cases и readback проверки. Метрики scan/maintenance/recovery — throughput или wall time, не per-key latency. Peak RSS Linux VmHWM включает библиотеки/allocator и transient buffers; logical file sizes, не фактически аллоцированные FS blocks.
- Explicit maintenance различается: ForgeDB durable flush + compact_range; Rocks flush + full compaction; Fjall rotate/wait + major_compact; redb compact (может не иметь работы). Это сравнение публичного поведения, **не равнообъёмная compaction**. Нет очистки ОС page cache; warm lookup. Машина разделяемая, два trials не статистически устойчивое исследование.

## Фактический контрольный прогон — 29.11.2026

Медиана двух runs (среднее двух значений), ops/s, больше — лучше. Raw per-run P50/P95/P99 и все измерения: [V1.4.0-linux-x86_64.json](benchmarks/V1.4.0-linux-x86_64.json).

| Engine | Seq Sync put | Random Sync update | Mixed 50/50 | Post-maintenance GET | 4-thread Sync put | 4-thread GET after maintenance | Full scan after maintenance |
|---|---:|---:|---:|---:|---:|---:|---:|
| ForgeDB 1.3.0 bg | 2175 | 2290 | 3874 | 324677 | 2295 | 403763 | 585780 |
| ForgeDB 1.4.0 bg | 2104 | 2067 | 4693 | 387550 | 2304 | 1861255 | 611239 |
| ForgeDB 1.4.0 bg + group | 1643 | 1992 | 3963 | 364166 | 5755 | 1438248 | 553574 |
| RocksDB 0.24.0 wrapper | 2582 | 2414 | 4868 | 721212 | 5892 | 2322530 | 2903345 |
| redb 2.6.3 | 4056 | 4733 | 9844 | 1280128 | 4671 | 1978673 | 9624650 |
| Fjall 2.11.2 | 5900 | 5497 | 9284 | 1817259 | 3960 | 4495058 | 1141762 |

| Engine | 4-thread put P95 μs | P99 μs | Maintenance ms | Crash reopen ms | Peak RSS MiB | Disk logical MiB |
|---|---:|---:|---:|---:|---:|---:|
| ForgeDB 1.3.0 bg | 723.2 | 2194.2 | 258.39 | 13.57 | 14.42 | 1.57 |
| ForgeDB 1.4.0 bg | 1299.4 | 3241.5 | 393.06 | 15.92 | 21.86 | 1.57 |
| ForgeDB 1.4.0 bg + group | 1014.6 | 2386.3 | 289.40 | 16.49 | 21.32 | 1.57 |
| RocksDB 0.24.0 wrapper | 1066.9 | 2056.1 | 26.87 | 20.18 | 18.85 | 1.65 |
| redb 2.6.3 | 339.9 | 536.7 | 4.35 | 6.98 | 21.00 | 7.30 |
| Fjall 2.11.2 | 784.1 | 4555.0 | 24.14 | 6.96 | 16.96 | 1.57 |

## Интерпретация

- ForgeDB group commit в данном двухпрогонном workload повысил median 4-writer throughput примерно **2.51×** относительно 1.3.0, но одиночный writer медленнее, а P95/P99 группы **выше baseline**. Bounded delay — компромисс, не SLA. Опция выключена по умолчанию.
- ForgeDB 1.4.0 без grouping: median post-maintenance 4-reader throughput **4.61×** относительно v1.3.0 на этом небольшом dataset. Single-reader throughput вырос, но сканы значительно медленнее зрелых движков; compaction и RSS хуже baseline. Сегментация, parallel pool и prefetch изменяют memory/performance tradeoffs.
- Все 12 run/recovery pairs прошли readback. Это показывает correctness конкретного теста, не универсальную надежность каждого движка.
- Нет основания утверждать превосходство над RocksDB/redb/Fjall. Нужны datasets больше RAM, cold scans, churn/deletion, длительная compaction, дополнительные durability/storage среды и repetitions с статистикой. Эти результаты — наблюдения, не рекламная оценка.

CI запускает небольшой Forge-only smoke (без thresholds). Full comparison выполняется отдельно; фактические цифры сохранены вместе с версионированным harness.
