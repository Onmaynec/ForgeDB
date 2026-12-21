# SSTable V1 Format

## Status

SSTable V1 is the first versioned immutable storage format in ForgeDB. Version `0.2.x` writers create V1 only. A reader MUST reject unknown future versions.

## File names

An installed table uses the canonical name `SST-{file_number:06}.sst`. A temporary file is created as `TEMP/SST-{file_number:06}.tmp`. File number `0` is reserved, and reusing a file number is forbidden.

## Header

The header is 64 bytes:

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | magic `FORGESST` |
| 8 | 2 | format version = 1, LE |
| 10 | 2 | header length = 64, LE |
| 12 | 4 | flags = 0 |
| 16 | 16 | database UUID |
| 32 | 8 | file number, LE |
| 40 | 8 | smallest sequence number, LE |
| 48 | 8 | largest sequence number, LE |
| 56 | 4 | reserved = 0 |
| 60 | 4 | CRC32C over bytes `[0..60)` |

The UUID and file number MUST match `IDENTITY` and the MANIFEST metadata.

## Data blocks

Entries are sorted by the logical internal-key comparator. Prefix compression is used:

```text
shared_prefix_length: canonical varint32
unshared_key_length: canonical varint32
value_length: canonical varint32
unshared_key_bytes
value_bytes
```

At the end of the payload is an array of restart offsets (`u32 LE`), followed by `restart_count: u32 LE`. The first restart MUST be zero. Offsets MUST be increasing and point inside the entry area. The default restart interval is 16.

Each physical block ends with an 8-byte trailer:

```text
compression_id: u8
checksum_type: u8
reserved: u16 = 0
checksum: u32 LE
```

V1 supports only `compression_id = 0` and `checksum_type = 1` (CRC32C Castagnoli). The checksum is calculated over the stored payload and the first four bytes of the trailer.

## Index block

The V1 index contains a separator internal key and a `BlockHandle { offset: u64, length: u64 }` for each data block. Handles are validated using checked arithmetic and MUST NOT overlap the footer or extend beyond the physical file size.

## Bloom filter

V1 uses one versioned Bloom filter for the entire SSTable. The hash layout and number of hashes are deterministic. False positives are possible; false negatives are forbidden. A corrupted filter is corruption, not a reason to silently disable filtering.

## Properties block

Properties use a bounded TLV contract. They include the file number; entry, value, and tombstone counts; internal-key and user-key boundaries; sequence range; raw key/value byte counts; data-block count; index/filter sizes; and creation timestamp. The reader cross-checks properties against the header and MANIFEST metadata.

## Footer

The footer occupies the final 64 bytes:

| Offset within footer | Size | Field |
|---:|---:|---|
| 0 | 16 | filter block handle |
| 16 | 16 | index block handle |
| 32 | 16 | properties block handle |
| 48 | 2 | format version = 1 |
| 50 | 2 | flags = 0 |
| 52 | 4 | CRC32C over bytes `[0..52)` |
| 56 | 8 | magic `FGSSTEND` |

## Installation

1. Allocate a unique file number through MANIFEST.
2. Write the complete SSTable to a temporary file.
3. Synchronize the file.
4. Close the handle.
5. Atomically rename the file to its canonical name.
6. Synchronize the database directory.
7. Append a VersionEdit containing `added_files`.
8. Synchronize MANIFEST.
9. Only after that may the reader be added to the current Version and the file considered live.

A file left after rename but before MANIFEST installation is an orphan and MUST NOT be included in the state automatically.

## V1 limitations

- Only the default column family is supported.
- Only `compression = none` is supported.
- ForgeDB `0.2.x` readers load one SSTable into memory using bounded allocation.
- Only L0 point lookups are supported.
- Compaction and range iteration are outside this milestone.
