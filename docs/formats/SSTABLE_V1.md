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
shared_prefix_length: varint32
unshared_key_length: varint32
value_length: varint32
unshared_key_bytes
value_bytes
```

At the end of the payload is an array of restart offsets (`u32 LE`), followed by `restart_count: u32 LE`. The first restart MUST be zero. Offsets MUST be increasing and point inside the entry area. The default restart interval is 16. Writers emit minimal unsigned LEB128 varints; readers accept non-minimal representations within the five-byte u32 limit and reject overflow or truncation.

Each physical block ends with an 8-byte trailer:

```text
compression_id: u8
checksum_type: u8
reserved: u16 = 0
checksum: u32 LE
```

V1 supports only `compression_id = 0` and `checksum_type = 1` (CRC32C Castagnoli). The checksum is calculated over the stored payload and the first four bytes of the trailer.

## Index block

The index payload begins with `FIDX` (4 bytes), index version (u16 LE = 1), reserved flags (u16 LE = 0), and entry count (u32 LE). Each entry is a key length (u32 LE), an encoded separator internal key, then a block handle (offset and length, both u64 LE). The reader bounds the entry count and key length before allocation, requires strictly increasing separator keys and validates physical block handles with checked arithmetic. The payload must end exactly after the last entry.

## Bloom filter

V1 uses one versioned Bloom filter for the entire SSTable. The hash layout and number of hashes are deterministic. False positives are possible; false negatives are forbidden. A corrupted filter is corruption, not a reason to silently disable filtering.

## Properties block

Properties start with `FPRP`, a u16 LE properties schema version (1) and a u16 LE field count. Each field has a u16 LE tag, u32 LE length, and exactly that number of bytes. Counts and lengths are bounded; duplicate tags and trailing bytes are rejected. They include the file number; entry, value, and tombstone counts; internal-key and user-key boundaries; sequence range; raw key/value byte counts; data-block count; index/filter sizes; and creation timestamp. The reader cross-checks properties against the header and MANIFEST metadata. Required tags must be present with their expected widths and semantics; unknown additional property tags are not interpreted. Key format, comparator, local family ID, compression and checksum type are also validated.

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

## Historical v0.2.x implementation limitations

- The physical format encodes the local default column family; named families use separate storage directories.
- Only `compression = none` is supported.
- ForgeDB `0.2.x` readers load one SSTable into memory using bounded allocation.
- The original v0.2.x engine supported only L0 point lookups, without compaction or range iteration. These were engine limitations, not restrictions on use of V1 tables by current readers.
