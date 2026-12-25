# WAL V1 Format

Status: current WAL frame format for ForgeDB 1.x; the historical layout was introduced in v0.1.0.

All integers are encoded in little-endian byte order. Sizes and counters are validated before memory allocation. A reader MUST reject unknown versions, non-zero reserved fields, mismatched database identity, an unexpected file number, length overflow, and checksum mismatches.

## File names and generations

WAL V1 uses canonical numbered filenames:

```text
WAL-{file_number:06}.log
```

`file_number` is a non-zero generation number. For example, `WAL-000001.log` is the first generation. The file header stores the same number that the reader expects.

ForgeDB v0.1.0 used only `WAL-000001.log`. The current engine may use multiple numbered WAL generations. The active and previous generations are selected through `log_number` and `previous_log_number` in the authoritative MANIFEST; a reader MUST NOT select them by simply scanning the directory. Creating a new generation and retiring an old one are storage-engine/MANIFEST operations, not new WAL V1 frame-layout variants.

## File header: 64 bytes

| Offset | Size | Field | Value |
|---:|---:|---|---|
| 0 | 8 | magic | ASCII `FORGEWAL` |
| 8 | 2 | format_version | `1` |
| 10 | 2 | header_length | `64` |
| 12 | 4 | flags | `0` |
| 16 | 16 | database_id | `DatabaseId` bytes |
| 32 | 8 | file_number | non-zero generation number; must match the expected number |
| 40 | 8 | created_unix_ms | creation time |
| 48 | 12 | reserved | all bytes are `0` |
| 60 | 4 | header_crc32c | CRC32C over range `[0, 60)` |

The CRC uses the Castagnoli polynomial. A corrupted or physically truncated header always prevents the database from opening.

## WriteBatch frame

Each batch is stored as one logical frame. Fragmentation and resynchronization are not supported.

### Frame header: 32 bytes

| Offset | Size | Field | Value |
|---:|---:|---|---|
| 0 | 4 | frame_magic | ASCII `FWF1` |
| 4 | 4 | total_frame_length | `32 + payload_length` |
| 8 | 4 | frame_crc32c | CRC32C over header bytes `[12, 32)` and the payload |
| 12 | 1 | record_type | `1` for WriteBatch |
| 13 | 1 | flags | `0` |
| 14 | 2 | reserved | `0` |
| 16 | 8 | sequence_start | first sequence number in the batch; must not be `0` |
| 24 | 4 | operation_count | number of operations; must be greater than `0` |
| 28 | 4 | payload_length | payload size |

`sequence_start + operation_count - 1` MUST fit in the supported `SequenceNumber` range.

## Payload

The payload contains exactly `operation_count` operations, concatenated without separators.

### Put

```text
operation_type = 1                 u8
column_family                     varint32
key_length                        varint32
value_length                      varint32
key                               key_length bytes
value                             value_length bytes
```

### Delete

```text
operation_type = 0                 u8
column_family                     varint32
key_length                        varint32
value_length = 0                  varint32
key                               key_length bytes
```

Trailing bytes after the final operation are not allowed. For Delete, `value_length` MUST be zero. The current WriteBatch decoder accepts only the local default column family (ID 0); a nonzero ID is rejected by the core batch API.

## Varint32

Unsigned LEB128 is used, with a maximum encoded length of five bytes. The fifth byte MUST NOT contain significant bits above `0x0f`. An overflowing, longer-than-five-byte, or truncated varint is corruption. Writers emit the shortest encoding; V1 readers accept non-minimal encodings that terminate within five bytes and fit in u32.

## Replay rules

1. The header of every selected generation is read and fully validated, including database identity and the expected file number.
2. Frames are read strictly in sequence; the reader MUST NOT search for the next magic value.
3. A complete frame is validated for structure, limits, and CRC32C before any operation is applied.
4. A batch is applied to the memtable only after the entire frame has been decoded successfully.
5. Increasing sequence numbers with gaps are allowed within a generation when gaps were produced by `DisableWal`. Ordering across generations is additionally controlled by MANIFEST state and the storage engine's replay coordinator.
6. Overlap with an already replayed sequence range or a sequence rollback is corruption.
7. Only the final physically incomplete header or payload in the selected tail generation may be discarded under the recovery policy. A complete frame with invalid contents is not an allowed truncation.
8. On read-write open, an allowed incomplete tail is truncated to the last validated boundary and synchronized.
9. A complete frame with a checksum mismatch, invalid signature, or structural error always prevents the database from opening.

## V1 format limits

- One WriteBatch per frame; fragment records are not supported.
- Compression and encryption are not supported.
- WAL format does not define rotation, active/previous generation selection, or retirement; those are defined by MANIFEST and the storage engine.
- Maximum payload size is limited by `Limits::max_batch_size`.
- Maximum operation count is limited by `Limits::max_batch_operations`.

Any change to the layout or semantics of a required record type requires a new `format_version` and a separate ADR.
