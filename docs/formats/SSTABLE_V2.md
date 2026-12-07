# SSTable V2 — опциональное сжатие data blocks

[Формат V1](SSTABLE_V1.md) · [ADR 0031](../adr/0031-sst-v2-range-deletion.md)

V2 использует прежние magic, размеры header/footer, internal keys, index
separators, Bloom, свойства и CRC32C. Header offset 8 (u16 LE) и footer offset
48 (u16 LE) содержат 2. Property tag 1 = 2, tag 17 = 1 (RLE policy).
Версии header/footer/properties должны совпадать. Неизвестные версии
отклоняются; V1 не может содержать RLE. Metadata filter/index/properties
всегда используют raw tag 0.

Data block trailer остаётся 8 bytes: compression u8, CRC type u8=1,
reserved u16=0, CRC32C u32 LE. CRC покрывает **encoded payload + первые 4
байта trailer**. Tag 0 = исходный V1 payload; tag 1:
- u32 LE длина исходного (decoded) data payload, 1..=65536;
- последовательность пар `(run_length:u8, byte:u8)`, 1..=255;
- сумма run lengths должна точно совпадать с объявленной длиной;
- encoded payload должен быть строго короче raw payload.

До allocation decoder проверяет CRC, длину, чётность пар, ненулевые counts
и точную сумму; после expansion повторно используется прежний data codec
(restarts, key order, limits). CRC не заменяет структурные проверки.
Diagnostic CRC-off допускается только для data, как в V1. Raw fallback
используется для incompressible или >64 KiB payload: больших values не
запрещаем, но не расширяем ими RLE bomb ceiling. То же правило действует
на flush и compaction. Индекс указывает физические offset/length;
MANIFEST сохраняет физический размер таблицы, версию читает SST header.

Не является универсальным high-ratio codec для произвольных данных.
Для opt-in V2 требуется ForgeDB 1.7+. Переключение writer обратно на None
не гарантирует физического downgrade: metadata-only promotion сохраняет
старые SST. Используйте logical export/restore в новый каталог V1.
