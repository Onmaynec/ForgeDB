# RETIREMENT_JOURNAL V1

Optional sidecar `.forgedb-retired` в каталоге каждой отдельной базы. Отсутствие файла означает отсутствие доказанных кандидатов. Не является источником live topology: единственный авторитет — выбранный через CURRENT MANIFEST.

Все числа unsigned little-endian.

| Offset | Поле | Размер |
|---|---|---|
| 0 | magic ASCII FGRET001 | 8 |
| 8 | database UUID (IDENTITY) | 16 |
| 24 | record count | 4 |
| 28 | records (file number u64, file size u64, CRC32C u32) | 20 × count |
| 28 + 20 × count | CRC32C всех предыдущих байтов | 4 |

Размер строго 32 + 20 × count; максимум 1 000 000 записей и 20 000 032 байта. Zero file number/size, duplicate record, неверные UUID/magic/length/checksum и номер за allocation frontier отклоняются. Writer сериализует по возрастанию file number. SST fingerprint — размер и CRC32C Castagnoli всех байтов файла, включая metadata. CRC не является криптографической аутентификацией.

## Publication

1. Под LOCK и maintenance exclusion читаются fingerprints доказанно live compaction inputs.
2. Journal записывается в уникальный staging file, file sync, atomic rename, directory sync.
3. Один synced MANIFEST edit заменяет inputs на outputs; journal без этого edit не разрешает удаление live input.
4. При GC исключаются live files, pinned readers; проверяются canonical name, regular non-symlink file, size и CRC.
5. После unlink или подтверждённого отсутствия файла — directory sync, затем atomic publication journal без этих entries.

Ошибка после rename может оставить старое или новое состояние; оба варианта консервативны. Unknown files и несовпадающие fingerprints остаются. Временные файлы самостоятельно не удаляются. Внешние изменения каталога при открытой базе не поддерживаются.

## Совместимость

WAL, SSTable, MANIFEST, CURRENT, IDENTITY, CF_REGISTRY и LOGICAL_ARCHIVE не меняются. Sidecar — новый явно версионированный optional формат. ForgeDB 1.0.x/1.1.x его не используют (в inventory возможен warning unknown); чтение и запись основных данных совместимы, но при downgrade старые версии не создают новые retirement intents. Старые неразмеченные orphan SST автоматически не очищаются.
