# ForgeDB v1.7.0 — Advanced Storage Engine

Обратно совместимое развитие локального LSM engine: физическая копия базы,
более точная Serializable validation, атомарное удаление ограниченных диапазонов
и централизованный lifecycle обслуживания Column Families.

## Реализовано

- #86: офлайн physical checkpoint, сохранение IDENTITY, CURRENT, active MANIFEST,
  WAL/SST, registry, sequence и family IDs. Deep verify источника и копии,
  bounded staging, no-replace publication, отказ при существующем назначении.
- #85: проверка диапазонов под writer gate по internal MVCC entries, включая
  phantom/ABA/tombstones. Disjoint writes разрешены при достаточном бюджете;
  bounds tracking и I/O ограничены, fallback безопасен.
- #84: bounded range delete одним атомарным WriteBatch из point tombstones.
- #78: последовательные flush/compact/manifest checkpoint для всех families;
  independent results, ограничение числа семей, transient opens.

Команды: `physical-checkpoint`, `delete-range`, `maintenance-all`.
Существующие команды и persisted formats сохранены.

## Ограничения

Не реализованы online physical backup, incremental/PITR, compressed SST,
persisted interval tombstones, mixed-family transactions. Проект их реализации
зафиксирован в [ADR 0030](docs/adr/0030-advanced-storage-engine.md).
#84, #85 и #86 закрываются только после выполнения оставшихся критериев.
#80 и #81 не объявляются завершёнными.

[Контракт API и команды](docs/ADVANCED_STORAGE_ENGINE.md).
