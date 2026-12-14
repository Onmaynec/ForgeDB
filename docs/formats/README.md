# Persisted Format Specifications

This directory contains the byte-level contracts for ForgeDB's durable files and
portable archives. These documents describe reader and writer behavior; they do
not authorize a format change by themselves. Any incompatible layout or semantic
change requires a version fence, an Architecture Decision Record (ADR), migration
guidance and compatibility tests.

## Storage formats

| Format | Current version | Specification | Implementation |
|---|---:|---|---|
| IDENTITY | V1 | [CURRENT_V1.md](CURRENT_V1.md) for catalog bootstrap and identity references | forgedb-fs |
| CURRENT | V1 | [CURRENT_V1.md](CURRENT_V1.md) | forgedb-manifest |
| Internal key | V1 | [INTERNAL_KEY_V1.md](INTERNAL_KEY_V1.md) | forgedb-core/src/internal_key.rs |
| Write-ahead log | V1 | [WAL_V1.md](WAL_V1.md) | forgedb-wal/src/codec.rs |
| SSTable | V1, V2 (opt-in RLE) | [SSTABLE_V1.md](SSTABLE_V1.md), [SSTABLE_V2.md](SSTABLE_V2.md) | forgedb-sstable/src/lib.rs |
| MANIFEST | V1 reader, V2 writer | [MANIFEST_V1.md](MANIFEST_V1.md), [MANIFEST_V2.md](MANIFEST_V2.md) | forgedb-manifest/src/codec.rs and log.rs |
| Column-family registry | V1 | [CF_REGISTRY_V1.md](CF_REGISTRY_V1.md) | forgedb/src/column_families.rs |
| Retired-file journal | V1 | [RETIREMENT_JOURNAL_V1.md](RETIREMENT_JOURNAL_V1.md) | forgedb/src/retirement_journal.rs |

## Backup and recovery formats

| Format | Current version | Specification | Implementation |
|---|---:|---|---|
| Logical archive (.fdbk) | V1 | [LOGICAL_ARCHIVE_V1.md](LOGICAL_ARCHIVE_V1.md) | forgedb/src/archive.rs |
| Incremental backup index and generations | V1 | [INCREMENTAL_BACKUP_V1.md](INCREMENTAL_BACKUP_V1.md) | forgedb/src/incremental/ |
| Point-in-time recovery stream | V1 and V2 segmented HEAD | [PITR_V1.md](PITR_V1.md), [PITR_V2.md](PITR_V2.md) | forgedb/src/incremental/pitr/ |

## Compatibility rules

- Readers must reject unknown required versions, malformed lengths, invalid
  reserved fields, checksum failures and unsupported feature flags. They must
  not silently reinterpret a newer format as an older one.
- Little-endian encoding, checksum coverage, canonical names, length limits,
  sequence ordering and crash-publication boundaries are part of each format's
  contract. A documentation edit must be checked against the encoder, decoder
  and compatibility tests.
- CURRENT selects the authoritative MANIFEST. A directory listing is not a
  substitute for replaying and validating the selected MANIFEST.
- MANIFEST V2 does not imply WAL V2 or SSTable V2. Each component has its own
  version fence.
- SSTable V2 is an explicit RLE writer option; the default writer remains V1.
  A database can therefore contain files written with different supported
  SSTable versions.
- PITR V2 changes the external recovery archive layout, not the underlying WAL
  frame format. The archived records continue to carry WAL V1 frames.

## Not implemented by the current formats

Native interval/range tombstones are **not** implemented by WAL V1 or SSTable
V1/V2. The current bounded range-delete API writes ordinary point tombstones.
The proposed native interval representation requires a future, explicitly
versioned WAL/SSTable format and a compatibility boundary; see
[ADR 0031](../adr/0031-sst-v2-range-deletion.md) and
[issue #93](https://github.com/Onmaynec/ForgeDB/issues/93).

Cross-Column-Family atomic commit is also not a property of the independent
per-family WALs or the logical archive format. See
[issue #85](https://github.com/Onmaynec/ForgeDB/issues/85).

## Review checklist

When changing one of these specifications, reviewers should verify:

1. Exact field offsets, widths, signedness, endianness and canonical encodings.
2. Header, frame and payload version agreement, including rejection of future
   versions and unknown required fields.
3. Checksum algorithm and the exact byte ranges it covers.
4. Pre-allocation length validation, arithmetic overflow handling and resource
   limits.
5. Truncation, trailing-byte and corruption behavior.
6. Publication ordering, sync boundaries and recovery behavior after a crash.
7. Compatibility fixtures and tests for every supported reader/writer pair.

The implementation and tests are authoritative for current behavior. If a
specification and implementation disagree, do not guess which one is intended:
record the discrepancy and resolve it before changing persisted bytes.
