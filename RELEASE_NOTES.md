# ForgeDB v1.7.0 — Advanced Storage Engine

Стабильный выпуск: координация ресурсов Column Families, более точная
изоляция, ограниченное сжатие SST и проверяемые физические checkpoints.

## Новое
- #78: `open_coordinated`, `residency`, `release_idle`, `maintain` — cap
  named handles, общий governor и последовательное обслуживание с continuation.
  Активные leases защищены, eviction сохраняет даже DisableWal через flush.
- #85: Serializable проверяет запрошенный binary range, включая phantom и
  tombstone ABA, без family-wide false conflicts на disjoint writes.
- #84: opt-in `TableCompression::Rle` создаёт SST V2 (bounded 64 KiB decoded
  payload, raw fallback, CRC и единый parser); `delete_range_bounded` удаляет
  keys атомарным WriteBatch через point tombstones.
- #86: физическая копия базы/каталога в новый путь, сохранение UUID/sequence/CF
  IDs, copy-only live files, readback и deep verify до no-replace publication.
- CLI: `physical-checkpoint`, `delete-range`. Регрессии новой версии и
  compatibility baseline v1.6.0; без новых зависимостей.

## Совместимость
По умолчанию SST V1, WAL V1, MANIFEST V1/V2, CURRENT/IDENTITY,
registry и LOGICAL_ARCHIVE V1 остаются совместимы. SST V2 только по
явному opt-in и требует reader >=1.7.0; downgrade через логический архив
в новый каталог. Физическая копия V2 тоже требует reader >=1.7.

Native range tombstones, межсемейная write atomicity, incremental/PITR
спроектированы, но не реализованы. #85 и #86 остаются частично выполненными,
#80/#81 — открыты до полной целевой приёмки. Не заявляем длительные production
soak, SBOM, подпись, воспроизводимость или универсальное ускорение.

[Руководство](docs/ADVANCED_STORAGE_ENGINE.md) · [Совместимость](docs/COMPATIBILITY.md).
