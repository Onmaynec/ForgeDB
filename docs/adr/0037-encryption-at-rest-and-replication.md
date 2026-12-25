# ADR 0037 — Encryption at rest and replication architecture evaluation

**Status:** Evaluation accepted for v1.12.0; production encryption and replication remain future architectural work.
**Related:** [issue #87](https://github.com/Onmaynec/ForgeDB/issues/87), [GA readiness](../GA_READINESS.md), [WAL V1](../formats/WAL_V1.md), [PITR V2](../formats/PITR_V2.md), [logical archive](../formats/LOGICAL_ARCHIVE_V1.md).

## 1. Scope and non-goals

This ADR evaluates two independent capabilities:

1. Confidentiality of database files and backups when storage media or copied files are exposed.
2. Replication of committed database state to one or more independent nodes.

They must not be coupled into one feature or one release gate. Encryption does not provide replication consistency; replication does not provide confidentiality.

This ADR does not add cryptographic code, change persisted formats, introduce a network protocol, or claim protection against a hostile process running with the database owner's privileges. It records the threat model, viable designs, operational costs and a recommended direction for future implementation.

## 2. Current security boundary

The current engine provides checksums, bounded decoding, database identity checks, process locking and recovery validation. These mechanisms are intended to detect accidental corruption, malformed input and certain unsafe concurrent-access conditions.

They are not cryptographic authentication. In particular:

- CRC32C detects many accidental changes but an attacker can recompute it.
- Database UUIDs and file identities are consistency checks, not secrets.
- Filesystem permissions and process locks do not protect copied files or storage snapshots.
- WAL, SSTable, MANIFEST, registry, backup and PITR data are not encrypted by ForgeDB.
- A local administrator or a process able to read the database owner's files can generally obtain plaintext while the database is open.
- Existing backups and exported archives inherit the confidentiality of their destination storage.

No current guarantee should be described as encryption, tamper-proof storage, secure deletion or authenticated replication.

## 3. Threat model

### In scope

- Offline exposure of a disk, removable medium, VM image or cloud volume.
- Accidental publication or theft of copied database directories and backup archives.
- Exposure of WAL, SSTable, MANIFEST, registry, incremental backup and PITR files.
- Unauthorized modification of stored ciphertext or authenticated metadata, if a future authenticated format is adopted.
- Replication links crossing an untrusted network.
- Compromised or unavailable replicas, delayed messages, duplicate delivery and interrupted failover.
- Key loss, key rotation mistakes, stale credentials and backup/restore across key generations.

### Out of scope for the initial design

- Protection from a malicious database process, kernel, hypervisor or administrator that can inspect plaintext or process memory.
- Protection from application-level disclosure after an authorized read.
- Secure erasure guarantees on SSDs, copy-on-write filesystems, snapshots or remote object stores.
- Byzantine consensus or malicious replica tolerance.
- Automatic multi-primary conflict resolution.
- A claim that encryption alone prevents deletion, rollback or denial of service.

## 4. Encryption architecture options

### Option A — Storage-volume encryption only

Rely on operating-system or cloud-volume encryption (for example, BitLocker, LUKS or provider-managed volume encryption).

**Advantages:** no ForgeDB format changes; mature operational tooling; transparent to existing readers and backups while they remain on the protected volume.

**Limitations:** copied files, exported archives and backups can leave the protected boundary; a mounted volume is transparently readable by authorized processes; ForgeDB cannot enforce per-database key rotation or authenticate individual records.

**Assessment:** recommended as an immediate deployment control, but it does not satisfy an engine-level encryption-at-rest feature.

### Option B — Whole-file authenticated encryption

Encrypt each storage file as an opaque object, with a versioned header and authenticated metadata. Use a vetted AEAD construction through a maintained cryptographic library; never design a cipher, nonce scheme or key derivation primitive in ForgeDB.

**Advantages:** keeps the existing internal WAL/SST/MANIFEST payload codecs largely separate from cryptography; can cover backups and archives as well as live files; supports fail-closed authentication before decoding plaintext.

**Limitations:** random reads and partial updates become more complex; whole-file rewrites can be expensive; nonce uniqueness and crash-safe rewrite publication are critical; file-level authentication does not by itself support efficient authenticated range reads.

**Assessment:** viable for archives and immutable backup objects, but not the preferred universal format for live LSM files without a clear random-access design.

### Option C — Authenticated chunked encryption with envelope keys

Use independently authenticated fixed-size or bounded chunks. A database data-encryption key (DEK) encrypts chunks; a key-encryption key (KEK) managed outside the database wraps the DEK. The file header stores only versioned, non-secret key metadata and the wrapped DEK.

Each chunk must bind its database identity, file identity, format version, chunk index and relevant header fields as authenticated associated data. Nonces must be unique for each key and encryption operation. Rewriting a chunk must not reuse its nonce.

**Advantages:** supports bounded random reads; allows key rotation by rewrapping a DEK without rewriting all data; provides authenticated integrity before plaintext is exposed; can be applied consistently to WAL and SST files.

**Limitations:** adds format, cache and I/O complexity; requires careful nonce allocation across crashes, concurrent writers and file replacement; metadata and access patterns may still leak; key-provider availability becomes part of open/recovery behavior.

**Assessment:** preferred candidate for a future live-storage design, subject to a prototype and independent cryptographic review. It is not approved for implementation by this ADR alone.

## 5. Key management requirements

- Keys must never be stored in plaintext beside the database or embedded in source, logs, diagnostics, crash reports or release artifacts.
- The engine should accept a key-provider interface; concrete KMS, OS keystore and HSM integrations belong in separate adapters.
- A database DEK should be distinct from the KEK that wraps it.
- Key identifiers and generations are metadata, not key material.
- Rotation should first rewrap the DEK, then optionally support background data-key rotation as a separate operation.
- Opening a database with a missing, revoked or incorrect key must fail before exposing partially decoded state.
- Backup and PITR restore must preserve the key-generation references needed to decrypt retained history.
- Recovery documentation must distinguish key unavailability from corruption.
- There must be an explicit recovery procedure for key loss. No hidden escrow or implicit plaintext fallback is acceptable.

## 6. Replication architecture options

### Option A — Asynchronous WAL shipping

A leader ships committed, ordered log records to followers. Followers validate identity, sequence continuity and checksums before applying records. Replication lag is observable; acknowledged local commits are not necessarily present on a follower.

**Advantages:** lowest initial latency and simplest availability model; naturally supports read replicas and disaster-recovery copies.

**Limitations:** non-zero recovery-point objective; failover can lose acknowledged writes unless promotion is fenced against the old leader; WAL format evolution becomes a replication compatibility concern.

**Assessment:** recommended first replication milestone after the WAL record contract and retention model are stable.

### Option B — Synchronous quorum replication

A write is acknowledged only after a configured quorum has durably accepted the commit.

**Advantages:** can provide a bounded or zero acknowledged-write-loss objective under a clearly defined failure model.

**Limitations:** write latency depends on network and quorum; loss of quorum affects availability; membership changes and fencing require a consensus protocol; simple acknowledgement fan-out is not sufficient to prevent split brain.

**Assessment:** future milestone. Do not advertise strong consistency or automatic failover without a proven consensus and membership protocol.

### Option C — Multi-primary replication

Multiple nodes accept writes and reconcile concurrent histories.

**Advantages:** potentially supports geographically distributed writes.

**Limitations:** requires conflict semantics, transaction ordering, causal metadata, schema for concurrent deletes/ranges, and a clear application contract. It is substantially more complex than leader/follower replication.

**Assessment:** not recommended for the initial replication roadmap.

## 7. Recommended direction

1. Treat encryption and replication as separate optional subsystems.
2. For encryption, prototype authenticated chunked storage with envelope key management; keep volume encryption as the immediate operational recommendation.
3. For replication, start with single-leader asynchronous WAL shipping, explicit follower durability and observable lag. Define a separate later ADR for synchronous quorum and failover.
4. Reuse neither CRC32C nor database UUIDs as substitutes for cryptographic authentication.
5. Keep network transport security (TLS with peer identity) distinct from at-rest encryption and log authentication.
6. Preserve the current local-only behavior when the optional capabilities are disabled.

## 8. Compatibility and migration constraints

- Existing WAL V1, SSTable V1/V2, MANIFEST V1/V2, registry and backup formats remain readable without keys.
- Encrypted storage must use an explicit format/version fence. An older binary must reject encrypted data before interpreting its contents; it must never silently treat ciphertext as ordinary records.
- Enabling encryption must be an explicit, recoverable migration. Never rewrite a live database in place without a journaled transition and verified rollback/recovery path.
- Logical export/import is the baseline downgrade route when encrypted or replicated formats cannot be read by older binaries.
- Replication must bind records to database identity, stream identity, source generation and sequence frontier. A follower must reject gaps, duplicate/conflicting generations and records from another database.
- PITR retention and backup pruning must not delete log segments still required by an active replica or a retained restore point.
- Restore and replica bootstrap must define whether the target is encrypted with the same DEK, a rewrapped DEK or a new independent DEK.

## 9. Required follow-up evidence

Before implementation approval:

- A reviewed threat model and explicit security claims.
- A written key-provider API and lifecycle (provision, open, rotate, revoke, recover).
- A prototype proving nonce uniqueness under crash/reopen and concurrent file operations.
- Authenticated corruption/tampering tests for headers, chunk indexes, payloads and truncation.
- Resource limits for chunk sizes, metadata, key-provider calls and caches.
- Backup/PITR/restore and logical export migration tests across key generations.
- A replication log contract covering ordering, identity, replay, duplicate delivery, gaps, retention and bootstrap.
- Network authentication and transport-encryption requirements.
- Fault-injection tests for disconnect, delayed follower, disk-full, leader crash, stale leader and interrupted promotion.
- An independently reviewed implementation and dependency audit before production claims.

## 10. Consequences

This evaluation recommends a direction but deliberately does not claim either feature is implemented. Encryption and replication require separate design reviews, compatibility fences, migration tooling and operational documentation. Issue #87 may be considered addressed only when this ADR is reviewed and accepted as the requested architecture evaluation; it must not be represented as delivery of production encryption or replication.
