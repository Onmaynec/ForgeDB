# Security Policy

ForgeDB 1.x is a stable local embedded KV engine for trusted Windows/Linux environments. It is not designed for an untrusted filesystem, malicious administrator, or critical infrastructure without independent backups, monitoring and application-level recovery tests. Stable status does not imply encryption, ACLs or a fault-tolerant cluster.

## Reporting vulnerabilities

Use private GitHub vulnerability reporting for this repository. Do not publish exploit details in public issues before maintainers can investigate and prepare a fix.

Include the affected version and commit, OS and filesystem, minimal reproducer, confidentiality/integrity/availability impact, whether malformed persisted files or local access are required, and potential recovery/durability impact.

## Current threat model

ForgeDB treats paths and configuration; keys, values and batch contents; IDENTITY, internal keys and WAL bytes; lengths, counters, sequence numbers and version fields; and physically truncated or intentionally corrupted files as untrusted.

Parsers use checked arithmetic, exact layout boundaries and configured allocation limits. Unknown versions, nonzero reserved fields and checksum mismatches are rejected.

## Corruption and lifecycle controls (including v1.0.0)

- Exclusive process-level lock and database identity in the WAL.
- CRC32C for headers and full frames; bounded varint and length fields.
- Consistent sequence ranges and full batch decoding before application.
- No resynchronization after mid-file corruption; trailing partial frames are safe only at EOF.
- SSTable V1 checksum, structural and boundary checks.
- MANIFEST V1/V2 and safe version installation through CURRENT.
- Snapshot-aware recovery after WAL rotation, flush and compaction.
- Protection against partial WriteBatch recovery.
- WAL/MANIFEST synchronization before close() succeeds, with retry on failure.
- Reference-aware removal of proven obsolete SSTables only, without deleting unverified orphan files.

## Non-goals

ForgeDB does not currently provide encryption at rest, authentication or authorization, tamper-proof storage, secure deletion, protection from administrators or processes with write access to database files, cryptographic WAL integrity, protection from rolling back an old directory copy, or a network security boundary.

CRC32C detects accidental corruption; it does not protect against an active attacker.

## Stable v1.0.0: export, verification and supply chain

LOGICAL_ARCHIVE V1 uses CRC32C, strict version/length/EOF checks, increasing-key validation and staged restore into a new directory. CRC32C is not a signature or encryption. Store and transfer archives over trusted channels and encrypt externally if necessary. At v1.0.0, named families were exported through independent MVCC snapshots without a common atomic time boundary; see [consistent backup](docs/CONSISTENT_BACKUP.md) for subsequent changes.

doctor --deep and CLI get/scan must not modify the database; corrupted or unknown versions return errors. The stable v1.0.0 release builds from an annotated tag on Windows/Linux, runs end-to-end smoke checks and verifies SHA-256 assets before stable publication. SHA-256 detects accidental modification of downloaded files but does not replace a trusted release provenance chain.

See [GA readiness](docs/GA_READINESS.md), issues #31 and #35 for unsupported boundaries.

[Durability](docs/DURABILITY.md) · [Recovery](docs/RECOVERY.md) · [Documentation](docs/README.md)

## v1.6.0

External Actions are pinned to full commit SHAs; CI checks pinning. The common SST codec checks restart boundaries and varint overflow; index counts are checked before allocation. SHA-256 sidecars detect accidental modification, but do not by themselves prove artifact origin.

## Release supply-chain controls (prepared for v1.12.0)

The prepared release workflow is designed to:

- It uses a fixed Rust 1.89.0 toolchain, locked dependencies, disabled incremental compilation, a commit-derived `SOURCE_DATE_EPOCH` and path remapping.
- It performs two clean release builds on each OS and requires byte-for-byte identical CLI binaries within that runner.
- It creates normalized TAR.GZ and ZIP archives with fixed ownership, permissions and timestamps.
- It generates an SPDX 2.3 SBOM from the locked Cargo graph and validates that all seven workspace crates match the release version.
- It publishes Sigstore-backed SLSA provenance for release files and an SPDX SBOM attestation for both binary archives.
- It verifies provenance against this repository, the release workflow identity and the triggering commit before uploading release assets.

The reproducibility check compares two builds on the same hosted runner. It is not a claim that different operating systems, runner images or independent third-party builders produce byte-identical binaries. Compare those environments separately before making that stronger claim.

After a signed release is available, verify a downloaded archive with:

```sh
gh attestation verify forgedb-vX.Y.Z-linux-x86_64.tar.gz \
  --repo Onmaynec/ForgeDB \
  --signer-workflow Onmaynec/ForgeDB/.github/workflows/release.yml
```

The maintainer accepted the additional filesystem race and allocation-pressure checks for v1.12.0. Actual stable release provenance is verified by the release workflow, not by draft attestations. See the [acceptance record](docs/releases/V1.12.0-ACCEPTANCE.md).


### Mutable leaf-file checks

Native exclusive creation, create/truncate, append and lock opens check that the leaf is a
regular file both before open and on the returned file handle before any
explicit truncation or append. Unix rejects files with more than one hard
link and compares the opened device/inode with the named leaf; Linux x86-64
uses no-follow and nonblocking open (to avoid hanging on a substituted FIFO).
Windows uses open-reparse-point, attribute checks, single-link-count checks and
handle-versus-named-file identity comparison. Deterministic check/open tests
exercise replacement of a leaf and a hard link created after exclusive create.
This is defense in depth for the trusted-directory threat model, not protection
against malicious substitution of ancestor directories or changes after
validation. Directory traversal, publication and cleanup boundaries remain subject to the trusted-directory threat model.
