# SSTable V2 — Optional Data-Block Compression

[SSTable V1 format](SSTABLE_V1.md) · [ADR 0031](../adr/0031-sst-v2-range-deletion.md)

V2 retains the V1 magic values, header/footer sizes, internal keys, index separators, Bloom filter, properties, and CRC32C behavior. Header offset 8 (u16 LE) and footer offset 48 (u16 LE) contain the value 2. Property tag 1 = 2; property tag 17 = 1 (RLE policy). Header, footer, and properties versions MUST match. Unknown versions are rejected; V1 MUST NOT contain RLE. Metadata blocks (filter, index, and properties) always use raw tag 0.

The data-block trailer remains 8 bytes: compression (u8), CRC type (u8 = 1), reserved (u16 = 0), and CRC32C (u32 LE). The CRC covers the **encoded payload plus the first four trailer bytes**. Tag 0 means the original V1 payload. Tag 1 contains:
- the original (decoded) data-payload length as u32 LE, in the range 1..=65536;
- a sequence of `(run_length: u8, byte: u8)` pairs, with each run length in 1..=255;
- run lengths whose sum MUST exactly equal the declared decoded length;
- an encoded payload that MUST be strictly shorter than the raw payload.

Before allocation, the decoder validates the CRC, length, pair alignment, non-zero counts, and exact run-length sum. After expansion, it reuses the existing data codec checks (restart points, key ordering, and limits). CRC validation does not replace structural validation.

The low-level data-block decoder accepts a checksum-verification flag for diagnostics. Ordinary database reads always verify CRC32C; legacy ReadOptions and Options flags do not disable validation of persisted data. Raw fallback is used for incompressible payloads or payloads larger than 64 KiB: large values remain allowed, but they do not increase the RLE-bomb ceiling. The same rule applies to flush and compaction. The index stores physical offsets and lengths; MANIFEST stores the physical table size, while the SSTable header identifies the format version.

This is not a general-purpose high-ratio codec for arbitrary data. Opting into V2 requires ForgeDB 1.7 or later. Switching the writer back to `None` does not guarantee a physical downgrade: metadata-only promotion preserves existing SSTables. Use logical export/restore into a new V1 directory instead.
