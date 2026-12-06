# ADR 0029 — Bounded compaction и общий SST codec

**Статус:** принято в v1.6.0.

## Контекст

Full overlap closure мог превышать допустимый compaction input budget.
Range scans материализовали целую mutable memtable и читали SST от края
файла. Несколько реализаций SST V1 декодирования и CRC создавали риск
расхождения при corruption. При одинаковом 64 MiB лимите значение и его
служебные поля не помещались в default memtable.

## Решение

Сохраняем persisted layouts и API. Fallback допускает только старейший
L0 file компонента, включая все target overlap. Metadata-only promotion
не меняет идентичность файла или reader lease. Доказуемо superseded
single-key target удаляется только после проверки нового SST и durable
retirement journal; условие snapshot horizon обязательно. Невыполнимый
merge остаётся явным error. Полный input span определяет bottommost.

SST metadata/data decode в forgedb-sstable; CRC32C в forgedb-core.
Metadata validation обязательна, ordinary read/compaction CRC обязательна
(legacy flags сохранены); diagnostic deep verify может отдельно отключить
CRC data blocks. Range cursor переиспользует validated immutable index и
общий pool с первого блока. Deep verify переоткрывает metadata.

Batch preflight и MultiGet payload cap не претендуют на hard process RSS
limit. Transaction index хранит ключ и позицию по distinct key, без
копии value; rollback восстанавливает индекс. StorageEngine внутренний
владелец состояния, публичный Database wrapper отвечает за write gate,
background и group commit.

## Последствия

Не нужна migration persisted data. Default memtable вырос до 66 MiB,
а MultiGet теперь может вернуть ResourceLimit для чрезмерного результата.
Сохранение legacy checksum flags не позволяет обходить CRC ordinary reads.
Metadata-only promotion может сохранять больше старых versions, чем merge;
длительный churn при irreducible snapshot pressure требует большего budget.
Проверки совместимости с v1.0.0–v1.5.0 и регрессионные тесты обязательны.
