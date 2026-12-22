# MANIFEST V1 Format

## Purpose

MANIFEST V1 is the authoritative append-only journal of ForgeDB's LSM structure. Directory contents alone do not determine which files are live: live WAL and SSTable files are selected only from the recovered MANIFEST state.

## File name and header

The canonical name is `MANIFEST-{file_number:06}`. The header is 64 bytes and contains the `FORGEMAN` magic, version `1`, header length, database UUID, file number, timestamp, reserved bytes, and CRC32C.

The exact 64-byte header is:

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | magic `FORGEMAN` |
| 8 | 2 | version = 1, LE |
| 10 | 2 | header length = 64, LE |
| 12 | 4 | flags = 0 |
| 16 | 16 | database UUID |
| 32 | 8 | manifest number, LE |
| 40 | 8 | creation Unix milliseconds, LE |
| 48 | 4 | minimum reader version (current writer = 1), LE |
| 52 | 8 | reserved = 0 |
| 60 | 4 | CRC32C over bytes [0..60), LE |

Before replaying edits, the reader validates the magic, version, header length, UUID, file number, reserved fields, checksum and rejects a minimum reader version above the supported value.

## VersionEdit frame

Each edit is stored in one frame with a fixed 32-byte header:

```text
magic: 4 bytes = FMV1
total_length: u32 LE
crc32c: u32 LE
record_type: u8 = 1
flags: u8 = 0
format_version: u16 LE = 1
field_count: u32 LE
payload_length: u32 LE
reserved: u64 = 0
payload
```

The checksum is calculated over frame bytes starting at `record_type`, including the payload. The `magic`, `total_length`, and stored CRC are excluded from the checksum.

## Payload

The payload begins with `edit_version: u8 = 1` and three zero-valued reserved bytes. Bounded TLV fields follow:

```text
tag: u8
reserved: 3 bytes = 0
length: u32 LE
value: length bytes
```

V1 defines fields for the comparator, current log number, previous log number, next file number, last sequence, SSTable addition, SSTable deletion, minimum reader version, and feature flags. An unknown required tag, duplicate singleton field, oversized length, or trailing bytes is an error.

## State invariants

- The comparator MUST match the identity of the current internal-key comparator.
- `log_number`, `manifest_number`, and `next_file_number` MUST be non-zero.
- `next_file_number` MUST be greater than every file number already used.
- A file number MUST NOT occur more than once.
- L0 metadata is sorted by file number.
- `last_sequence` MUST NOT decrease.
- Minimum reader versions above the supported version and unsupported feature flags are rejected.
- An SSTable being added is fully validated before the state is published.

## Initial MANIFEST bootstrap

The initial MANIFEST MUST NOT be published before the WAL it references:

1. Create and synchronize the header-only initial WAL.
2. Create and synchronize `MANIFEST-000001`.
3. Write and synchronize `CURRENT.tmp`.
4. Atomically install `CURRENT`.
5. Synchronize the database directory.

If a crash occurs before the authoritative `CURRENT` appears, a retry of initialization may remove only these reserved bootstrap artifacts:

- `MANIFEST-000001`;
- `MANIFEST-000001.tmp`;
- `CURRENT.tmp`.

The header-only initial WAL may be reused only after validating its UUID and file number and confirming that it contains no complete frame or partial tail. Unknown and user-created files MUST NOT be removed.

An existing `CURRENT` prevents initial MANIFEST initialization from running again.

## Edit atomicity

The writer first preflights the edit against a clone of the current state. It then encodes and appends the frame, calls `sync_all()` on MANIFEST, and replaces the in-memory state only after synchronization succeeds. An append or sync failure MUST NOT publish a new VersionSet.

## Recovery

Replay proceeds strictly from the beginning after the header. Only a physically incomplete final frame is allowed. A complete frame with an invalid CRC, unknown version, invalid fields, or a violated invariant prevents the database from opening. Normal recovery MUST NOT search for the next magic value.

On read-write open, a proven incomplete tail is truncated to `valid_bytes`, and the new file length is synchronized. Read-only open does not modify the file.

After `CURRENT` has been installed, a missing current or previous WAL referenced by the recovered MANIFEST is corruption. Recovery MUST NOT create an empty replacement WAL.

## Flush edits

ForgeDB v0.2.0 flush uses two edits:

1. A rotation edit publishes a new current WAL and records the old WAL as `previous_log_number`.
2. An installation edit adds the fully synchronized SSTable and clears `previous_log_number`.

Before the rotation edit, the old current WAL is synchronized. The new WAL generation is created before the edit is appended. If an unreferenced WAL remains after a crash, it may be reused only if it is a strictly validated header-only file; a WAL containing a frame or partial tail is preserved and blocks the flush.

If replay finds `previous_log_number`, the previous WAL is recovered into a separate immutable pending memtable, while the current WAL is recovered into the mutable memtable. Mixing generations is forbidden.

The old WAL is deleted only after the installation edit has synchronized successfully. An SSTable becomes live only through the `added_files` field of that edit.
