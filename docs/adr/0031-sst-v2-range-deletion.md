# ADR 0031 — SST V2 RLE и range deletion

**Статус:** принято для compression и bounded point deletion. Native range
tombstones реализованы отдельным версионированным интервальным WAL/SST в draft
v1.12.0; [точный протокол, ограничения и миграция](../releases/V1.12.0-STORAGE-INTEGRATION.md).
Ниже — историческое обоснование исходного дизайна, не описание текущего формата.

## Compression
V1 всегда raw. V2 explicit opt-in на уровне writer, читается совместно с V1;
header/footer/properties version fence. Первая реализация использует простой
детерминированный RLE с raw fallback, без новых зависимостей. Ограничение
decoded block в 64 KiB для RLE защищает от expansion bombs; CRC по stored bytes,
структурный parser по decoded bytes. Метрики физического размера не являются
гарантией RSS или общего ускорения. LZ4/Zstd рассматривать отдельно с учётом
dependency audit, allocator, dictionary/versioning и CPU. Для rollback требуется
логический экспорт. См. [SST V2](../formats/SSTABLE_V2.md).

## Range deletion
В v1.7 `delete_range_bounded` использует Serializable scan всей запрошенной
области с limit max_keys+1 и один point-tombstone WriteBatch. Все limits (rows,
payload, encoded batch, memtable, durability) применяются; при превышении или
phantom conflict нет частичного удаления. Старые snapshots читают свои версии,
старые V1 readers понимают новые WAL/SST. Стоимость пропорциональна видимым keys;
огромные диапазоны не подходят.

Native interval tombstone нужен отдельный V2 WAL op и SST interval block
(возможный SST V3); запрещено перегружать point deletion V1. Предлагаемый
контракт: half-open [start,end), nonempty ordered bounds, CF и sequence;
покрывающий range tombstone скрывает point versions не новее tombstone,
видим только на snapshot >= своей sequence. Overlapping intervals фрагментируются
в compaction с сохранением всех границ active snapshots; interval block имеет
separate index для covering-start queries (Bloom по point keys недостаточен).
GET/forward/reverse/transaction validation должны проверять point и range
events; range-vs-point conflict в обе стороны. Bottommost retirement требует
доказательства отсутствия older keys в полном underlying span и отсутствия
snapshot, которому они нужны. Metadata-only promotion/supersession должны
учитывать range spans. File header и WAL feature fence старого reader запрещают
частичную интерпретацию. Acceptance: overlap/nested/adjacent bounds,
delete+reinsert, empty horizon, forward/reverse, WAL crash before/after durable
commit, multi-level compaction и downgrade logical archive. В исходной версии реализация native
формата не была включена; v1.12.0 сохраняет безопасный bounded point path.
