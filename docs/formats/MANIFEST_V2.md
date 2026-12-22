# MANIFEST V2

## Status

MANIFEST V2 was introduced in ForgeDB v0.4.0 to persist authoritative SSTable placement in L1 and higher levels.

At introduction, WAL and SSTable formats remained V1. Current readers also support optional SSTable V2 compression; MANIFEST V1 continues to be supported for reading.

## Compatibility

| Reader | MANIFEST V1 | MANIFEST V2 |
|---|---|---|
| ForgeDB v0.3.x | yes | no; future-version rejection |
| ForgeDB v0.4.x | yes | yes |

A new read-write database creates MANIFEST V2.

Opening an existing V1 database in read-only mode does not modify its directory.

Opening an existing V1 database in read-write mode performs a crash-safe rotation to V2:

1. Replay and validate V1.
2. Allocate a new unique `manifest_number` from `next_file_number`.
3. Advance `next_file_number`.
4. Write a complete V2 snapshot to a temporary MANIFEST.
5. Synchronize MANIFEST.
6. Atomically rename the file.
7. Synchronize the database directory.
8. Write and synchronize `CURRENT.tmp`.
9. Atomically rename it to `CURRENT`.
10. Synchronize the database directory.

V1 remains authoritative until step 9. After the replacement of `CURRENT` is durable, the new V2 MANIFEST becomes authoritative.

## Header

The header remains 64 bytes and retains the MANIFEST V1 layout. Only `format_version` changes:

```text
offset  size  field
0       8     magic = "FORGEMAN"
8       2     format_version = 2
10      2     header_length = 64
12      4     flags/reserved = 0
16      16    database_uuid
32      8     manifest_number
40      8     created_unix_ms
48      4     minimum_reader_version
52      8     reserved = 0
60      4     CRC32C bytes [0..60)
```

ForgeDB v0.4 readers accept format versions `1..=2` and reject future versions.

## Frame

The frame header remains 32 bytes. V2 uses magic `FMV2`; V1 uses `FMV1`.

The frame format version and payload version MUST match the header version of the active MANIFEST.

## VersionEdit fields

V1 tags 1–9 retain their existing semantics.

V2 adds:

```text
10  ADD_LEVEL_FILE
11  DELETE_LEVEL_FILE
```

An unknown tag is an unsupported format, not a field that may be silently ignored.

### ADD_LEVEL_FILE

Payload:

```text
level: u32 little-endian
legacy_table_meta: bytes
```

`level` MUST be in the range `1..=63`.

`legacy_table_meta` uses the same bounded TableMeta record as V1 `ADD_FILE`. Its embedded legacy level field remains `0` to preserve the nested layout. The actual target level is specified by the outer V2 `level` field.

### DELETE_LEVEL_FILE

The payload is exactly 12 bytes:

```text
level: u32 little-endian
file_number: u64 little-endian
```

Both values MUST be non-zero; `level` MUST be in the range `1..=63`.

## State invariants

After every complete edit, the state is validated:

- File numbers are unique across all levels.
- L0 is sorted by file number.
- L1 and higher levels are sorted by smallest user key.
- Key ranges in L1 and higher MUST NOT overlap within the same level.
- `next_file_number` is greater than every storage file number already used.
- The comparator matches `forgedb.internal-key.bytewise.v1`.
- Unknown feature flags are rejected.
- `last_sequence` MUST NOT decrease.

## Compaction edit

An atomic compaction installation may contain all of the following in one edit:

- V1 `DELETE_FILE` for L0 inputs;
- V2 `DELETE_LEVEL_FILE` for L1+ inputs;
- V2 `ADD_LEVEL_FILE` for target outputs;
- `LAST_SEQUENCE`.

The reader MUST NOT observe a partially applied compaction. The frame is read and validated in full (including CRC and lengths), then applied in full to a cloned `ManifestState`; only after validation does the clone become the new state.

## Unknown future versions

A MANIFEST format version greater than 2, a frame version inconsistent with the file header, a mismatched payload version, or an unknown required field tag is rejected. The reader validates frame magic before the frame version field: an unknown frame magic is corruption, while unsupported version fields or required tags return `UnsupportedFormat`. No unknown frame is applied.
