# Benchmark фонового движка v1.3.0

[Документация](README.md) · [ForgeDB](../README.md)

## Методика

`scripts/benchmark_background.py` компилирует один и тот же Rust source против реального тега v1.0.0, текущего synchronous open и текущего background open. Каждый case получает новый каталог. 6000 отдельных put, 1024 повторяемых ключа, 512-byte values; 64 KiB memtable, WAL soft 48 KiB, 64 KiB target SST, L0 triggers 3/6/8, 32 MiB compaction budget. У всех один durability mode. После put измеряется полный explicit flush; deep verify и reference check каждого итогового ключа проверяют корректность, но не входят в latency. Background stats включают только worker tasks, не ручную финальную compaction.

```bash
python scripts/benchmark_background.py --writes 6000
python scripts/benchmark_background.py --writes 6000 --sync
```

## Локальный контрольный прогон — 29.11.2026

Linux x86-64, Rust 1.89.0, release profile, финальный контрольный запуск каждого case для NoSync и Sync. Значения в микросекундах (P50/P95/P99).

### NoSync

| Движок | P50 | P95 | P99 | put ops/s | put + final flush, ms |
|---|---:|---:|---:|---:|---:|
| v1.0.0 sync | 3.195 | 3.996 | 152.239 | 36 535 | 166.653 |
| v1.3.0 sync | 3.285 | 3.946 | 103.506 | 29 814 | 203.986 |
| v1.3.0 background | 3.415 | 7.721 | 48.543 | 34 828 | 178.029 |

Background: 62 flush jobs, 43 installed compaction plans, 45 hard-pressure waits, 149 049 estimated peak merge bytes.

### Sync

| Движок | P50 | P95 | P99 | put ops/s | put + final flush, ms |
|---|---:|---:|---:|---:|---:|---:|
| v1.0.0 sync | 3.265 | 4.136 | 94.102 | 39 890 | 152.278 |
| v1.3.0 sync | 3.345 | 4.196 | 198.889 | 24 805 | 246.816 |
| v1.3.0 background | 3.515 | 7.531 | 61.483 | 33 742 | 183.188 |

Background: 62 flush jobs, 48 installed compaction plans, 46 hard-pressure waits, 149 049 estimated peak merge bytes.

В этих двух прогонах P99 background ниже обеих синхронных конфигураций, но P95 и throughput хуже v1.0.0. Предварительный NoSync запуск до финального рефакторинга immutable memtable дал P99 56.575 / 77.327 / 59.580 µs соответственно; снижение P99 относительно исходного baseline не универсально. На общей машине могли выполняться другие задачи, поэтому результат не является статистически устойчивой оценкой. v1.0.0 не выполнял durable restart-aware fingerprint journal, а WAL soft threshold использует только background режим. Сравнение показывает поведение продукта при одинаковых параметрах, не изолированную стоимость heap merge.

Измерения не SLA: нужны повторные trials, фиксированная машина/FS/mount options и разные workloads. CI запускает небольшой current-only smoke с метриками, без фиксированных latency thresholds.
