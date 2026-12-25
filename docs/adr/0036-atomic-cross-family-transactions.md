# ADR 0036 — Atomic transactions across Column Families

**Status:** Initial design implemented with modifications in the v1.12.0 draft.
See the [production protocol and compatibility policy](../releases/V1.12.0-STORAGE-INTEGRATION.md).
The sections below preserve the original design rationale; the linked implementation
record is authoritative for separate staged WALs, temporary IDENTITY fences,
bounded outcome receipts and the snapshot-validated batch API.
**Related:** [issue #85](https://github.com/Onmaynec/ForgeDB/issues/85), [ADR 0030](0030-coordinated-families-predicates.md).

## Context

Each Column Family currently owns an independent WAL, sequence space, MANIFEST
and LSM directory. This is a deliberate isolation boundary. A process mutex can
prevent concurrent writes while a transaction is running, but it cannot make
several independent durable WAL appends atomic across a process crash.

The existing V1 WAL frame contains one WriteBatch for one family and has no
prepare/commit decision record. Reusing that frame for a cross-family operation
would allow recovery to replay only a subset of the participating families.

## Decision proposed

Use a catalog-level durable coordinator together with prepared participant
records. Keep the existing per-family LSM trees and sequence spaces, but add an
explicit format fence:

- WAL V2 introduces a prepared participant record. A prepared batch is never
  visible to ordinary WAL replay by itself.
- Coordinator V1 is an append-only, checksummed journal in the catalog
  directory. It records the transaction membership and the durable commit
  decision.
- The coordinator binds every participant to its ColumnFamilyId, database UUID,
  WAL generation, frame location, reserved sequence interval and payload digest.
- A coordinator decision is authoritative only after its complete record and
  containing file have been synchronized. CRC and digest checks are required;
  they do not replace the identity, ordering and membership checks.

Existing WAL V1 databases remain readable. A V1 reader must reject a V2
participant frame or coordinator-required catalog instead of partially
interpreting it. No in-place downgrade is allowed. Downgrade requires a
verified logical export/restore after all coordinated transactions have been
resolved.

## Commit protocol

The catalog transaction gate is exclusive for the duration of a coordinated
commit. Family writer gates are acquired in ascending ColumnFamilyId order.
All validation, resource reservations and per-family sequence allocations are
completed before the first durable participant write.

1. Validate every participating family, the full set of operations, identity,
   sequence capacity, per-family write limits, aggregate payload limits and
   resource-governor reservations. No WAL bytes are written on preflight failure.
2. Append one WAL V2 PREPARED_BATCH record to each participant WAL. The record
   contains the transaction ID, family identity, reserved local sequence range,
   bounded WriteBatch payload and checksum. Synchronize every participant WAL.
3. Append a coordinator PREPARE record containing the complete ordered
   participant manifest and each prepared frame's identity, location, length
   and digest. Synchronize the coordinator journal.
4. Append a coordinator COMMIT record referencing the exact PREPARE digest.
   Synchronize the coordinator journal. This is the transaction's durable
   commit point.
5. Under the still-exclusive catalog gate, install every participant batch into
   its family memtable and publish each family's last sequence. Only then
   release the family and catalog gates.

The implementation must not return success before step 4 is durable and step 5
has completed in the running process. No reader using a coordinated catalog
handle may observe a partially installed transaction.

## Recovery

Recovery opens and validates the catalog coordinator before exposing any
participating family handle.

- A PREPARED_BATCH without a valid coordinator PREPARE and COMMIT is not
  committed and must never be applied by ordinary per-family WAL replay.
- A valid PREPARE without a matching valid COMMIT is an aborted/incomplete
  transaction. Its participant records are ignored; reserved sequence numbers
  may remain burned, but visible sequence state must not move backwards.
- A valid COMMIT requires every listed participant to exist with matching
  database UUID, WAL generation, frame bounds, sequence interval and digest.
  Missing or mismatched participants are corruption. Recovery must fail closed;
  it must not expose only the surviving families.
- A committed transaction not yet reflected in a family memtable or checkpoint
  is replayed idempotently into every participant before the catalog becomes
  available.
- Duplicate decisions, duplicate participants, overlapping sequence intervals,
  inconsistent family identities, truncated committed records and unknown
  required versions are rejected.
- After recovery has applied a commit, replaying it again must produce the same
  visible family state.

A failed synchronization of the coordinator COMMIT has an ambiguous outcome.
The API must return an explicit commit-outcome-unknown error (or equivalent
state), require close/reopen reconciliation and prohibit blind retries with a
new transaction ID. The caller can query the transaction ID after recovery.

## Visibility and snapshots

A catalog-level read/write barrier complements the durable protocol:

- Coordinated commits take the exclusive side.
- A cross-family snapshot takes the shared side while it captures all family
  sequence numbers and snapshot leases.
- A multi-family read through that snapshot uses those pinned per-family
  snapshots and therefore observes one catalog visibility point.
- The barrier must cover every public read/write entry point reachable through
  the coordinated catalog handle. Returning a raw child handle that bypasses
  the barrier is forbidden while coordinated transactions are enabled.

Single-family operations remain available, but their interaction with the
catalog gate must be explicit. They may not write to a participant between
sequence reservation and durable transaction publication.

## Checkpointing and garbage collection

Coordinator history cannot be pruned merely because an individual family has
flushed. A coordinator checkpoint may advance only when every family named by
the retired prefix has durably checkpointed the corresponding committed
sequence and all readers/snapshots that can require the prefix have expired.

The checkpoint protocol must itself be crash-safe and idempotent:

1. Build a catalog checkpoint describing the last fully installed transaction
   and the per-family durable sequence frontier.
2. Sync and publish the checkpoint before deleting coordinator records.
3. Retain the old journal prefix until the checkpoint is authoritative and
   recovery has verified it.
4. Reclaim participant PREPARED_BATCH records only after each family has a
   durable local checkpoint that makes them unnecessary.

## Lock ordering

The required order is:

1. catalog gate;
2. family writer gates in ascending ColumnFamilyId;
3. participant WAL handles in the same family order;
4. coordinator journal lock.

Recovery and checkpointing must use the same order. No participant callback may
re-enter another family while holding a family state lock. The protocol must
include bounded lock acquisition and deterministic error propagation.

## Required validation before implementation acceptance

- Model tests for two or more families, arbitrary participant counts and
  repeated keys within one batch.
- Fault injection before/after each participant append, each participant sync,
  PREPARE append/sync, COMMIT append/sync and each in-memory installation.
- Process-crash tests at every durable boundary; after reopen all participants
  must show either the entire transaction or none of it.
- Corrupt/missing participant, wrong UUID, wrong WAL generation, digest
  mismatch, duplicate participant, stale coordinator and unknown-version tests.
- Concurrent local writes, coordinated commits, point reads, scans, snapshots,
  close/reopen and maintenance/compaction tests.
- Resource limits for participant count, aggregate payload, coordinator record
  size, pending transactions and recovery work.
- V1 read compatibility, V1 reader rejection of V2, and logical-export downgrade
  tests on Linux and Windows.

## Consequences

This preserves independent family LSM layouts but adds a catalog-wide durable
coordination subsystem, a new WAL record version, catalog read barriers and
cross-family recovery/checkpointing. It is not a small extension of the current
single-family Transaction API.

Until the protocol, compatibility fence and crash matrix are implemented and
verified, ForgeDB must continue to document cross-family transaction atomicity
as unsupported. This ADR does not close issue #85 or claim the feature exists.
