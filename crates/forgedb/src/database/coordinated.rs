//! One catalog transaction, staged independently of the ordinary WAL namespace.
//! Root IDENTITY is fenced before participants, and restored last. Normal WAL
//! installation is idempotent by the exact preflight sequence interval.
use super::*;
use crate::ColumnFamilyId;
use forgedb_core::{Sha256, crc32c};
use forgedb_fs::WritableFile;
use forgedb_fs::{read_catalog_identity, replace_catalog_fence};
use forgedb_wal::{
    CoordinatorJournal, CoordinatorOutcome, CoordinatorParticipant, CoordinatorPayload,
    CoordinatorRecord, PreparedWalIdentity, create_coordinator_journal, create_prepared_wal,
};
use std::io::{Read, Write};

pub(crate) const CATALOG_MAX_PARTICIPANTS: usize = 1024;
pub(crate) const CATALOG_JOURNAL_BYTES: usize = 1024 * 1024;
pub(crate) const CATALOG_JOURNAL: &str = "COORDINATOR";

const RECEIPT: &str = ".forgedb-last-transaction";
const RECEIPT_MAGIC: &[u8; 8] = b"FGCRCP01";

/// The terminal decision of the most recently resolved catalog transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogTransactionOutcome {
    Committed,
    Aborted,
}

fn publish_receipt(
    fs: &ManagedFs,
    root: &Path,
    catalog: DatabaseId,
    transaction: DatabaseId,
    outcome: CatalogTransactionOutcome,
) -> Result<()> {
    let path = root.join(format!(".forgedb-receipt-{}.tmp", DatabaseId::random()));
    let mut bytes = Vec::with_capacity(45);
    bytes.extend(RECEIPT_MAGIC);
    bytes.extend(catalog.as_bytes());
    bytes.extend(transaction.as_bytes());
    bytes.push(match outcome {
        CatalogTransactionOutcome::Committed => 1,
        CatalogTransactionOutcome::Aborted => 2,
    });
    bytes.extend(crc32c(&bytes).to_le_bytes());
    let mut file = fs.create_new_writable(&path)?;
    file.write_all(&bytes)
        .map_err(|source| Error::io("write_catalog_receipt", Some(path.clone()), source))?;
    file.sync_all()
        .map_err(|source| Error::io("sync_catalog_receipt", Some(path.clone()), source))?;
    drop(file);
    fs.rename_atomic(&path, &root.join(RECEIPT))?;
    fs.sync_directory(root)
}

pub(crate) fn read_receipt(
    fs: &ManagedFs,
    root: &Path,
    catalog: DatabaseId,
    transaction: DatabaseId,
) -> Result<Option<CatalogTransactionOutcome>> {
    let path = root.join(RECEIPT);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
        Ok(_) => return Err(invalid("receipt is not a regular file")),
        Err(source) if source.kind() == ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(Error::io("stat_catalog_receipt", Some(path), source)),
    }
    let mut bytes = Vec::new();
    fs.open_sequential(&path)?
        .take(46)
        .read_to_end(&mut bytes)
        .map_err(|source| Error::io("read_catalog_receipt", Some(path), source))?;
    if bytes.len() != 45
        || &bytes[..8] != RECEIPT_MAGIC
        || &bytes[8..24] != catalog.as_bytes()
        || bytes[41..45] != crc32c(&bytes[..41]).to_le_bytes()
    {
        return Err(invalid("receipt checksum or identity mismatch"));
    }
    let outcome = match bytes[40] {
        1 => CatalogTransactionOutcome::Committed,
        2 => CatalogTransactionOutcome::Aborted,
        _ => return Err(invalid("unknown receipt decision")),
    };
    Ok((&bytes[24..40] == transaction.as_bytes()).then_some(outcome))
}

pub(crate) fn stage_path(root: &Path, transaction: DatabaseId) -> PathBuf {
    root.join(format!(".forgedb-transaction-{transaction}"))
}

fn participant_path(stage: &Path, id: ColumnFamilyId) -> PathBuf {
    stage.join(format!("P-{:010}", id.get()))
}

fn invalid(reason: &str) -> Error {
    Error::corruption("catalog transaction", reason)
}

fn check_limits(
    batches: &[(ColumnFamilyId, Arc<StreamingDatabase>, Option<WriteBatch>)],
    limits: &Limits,
) -> Result<()> {
    let (mut count, mut bytes, mut operations) = (0usize, 0usize, 0usize);
    for (_, _, batch) in batches {
        if let Some(batch) = batch {
            batch.validate_against(limits)?;
            if batch.is_empty() {
                return Err(Error::invalid_argument(
                    "batch",
                    "empty catalog participant",
                ));
            }
            count = count.saturating_add(1);
            bytes = bytes.saturating_add(batch.encoded_size());
            operations = operations.saturating_add(batch.len());
        }
    }
    if count < 2 {
        return Err(Error::invalid_argument(
            "participants",
            "at least two families required",
        ));
    }
    for (resource, observed, limit) in [
        ("catalog_participants", count, CATALOG_MAX_PARTICIPANTS),
        ("catalog_transaction_payload", bytes, limits.max_batch_size),
        (
            "catalog_transaction_operations",
            operations,
            limits.max_batch_operations,
        ),
    ] {
        if observed > limit {
            return Err(Error::ResourceLimit {
                resource,
                limit: limit as u64,
                observed: observed as u64,
            });
        }
    }
    Ok(())
}

impl StreamingDatabase {
    /// Registry mutex held by caller; root (even if not a participant) first,
    /// followed by unique named families in ascending ID order.
    pub(crate) fn commit_catalog_batch(
        batches: &[(ColumnFamilyId, Arc<Self>, Option<WriteBatch>)],
        expected: &[Option<&Snapshot>],
        filesystem: &ManagedFs,
    ) -> Result<DatabaseId> {
        let root = &batches.first().ok_or_else(|| invalid("missing root"))?.1;
        let limits = root.inner.options.limits()?;
        check_limits(batches, &limits)?;
        let _gates = batches
            .iter()
            .map(|(_, db, _)| db.lock_write_gate())
            .collect::<Result<Vec<_>>>()?;
        // Flush the old horizon, including DisableWal writes. A crash must not
        // lose an earlier sequence required to install a committed participant.
        for (_, db, batch) in batches {
            db.inner.ensure_open()?;
            if db.inner.options.read_only {
                return Err(Error::ReadOnly);
            }
            if db.inner.lock_state()?.pitr.is_some() {
                return Err(Error::invalid_argument(
                    "pitr",
                    "coordinated transactions cannot be mixed with PITR",
                ));
            }
            if batch.is_some() {
                db.flush()?;
            }
        }
        let mut states = batches
            .iter()
            .map(|(_, db, _)| db.inner.lock_state())
            .collect::<Result<Vec<_>>>()?;
        if expected.len() != batches.len() {
            return Err(invalid("snapshot participant count mismatch"));
        }
        for (((_, db, _), state), snapshot) in batches.iter().zip(states.iter()).zip(expected) {
            if let Some(snapshot) = snapshot {
                if !snapshot.belongs_to(db.identity(), db.inner.handle_id) {
                    return Err(Error::invalid_argument(
                        "snapshot",
                        "snapshot belongs to another handle",
                    ));
                }
                if snapshot.sequence() != state.last_sequence {
                    return Err(Error::Conflict { keys: Vec::new() });
                }
            }
        }
        let mut prepared = Vec::with_capacity(batches.len());
        for ((_, db, batch), state) in batches.iter().zip(states.iter()) {
            ensure_writer_healthy(state)?;
            if state.flush_in_progress || state.pitr.is_some() {
                return Err(Error::Busy {
                    reason: "participant maintenance or PITR active".to_owned(),
                });
            }
            if let Some(batch) = batch {
                if !state.mutable.is_empty() || state.pending_flush.is_some() {
                    return Err(invalid("participant was not fully flushed"));
                }
                state
                    .next_sequence
                    .inclusive_end(batch.len())?
                    .checked_next()?;
                state
                    .wal
                    .as_ref()
                    .ok_or_else(|| invalid("missing WAL writer"))?
                    .sync()?;
                state
                    .manifest_writer
                    .as_ref()
                    .ok_or_else(|| invalid("missing MANIFEST writer"))?
                    .sync()?;
                prepared.push(Some(state.mutable.prepare(
                    state.next_sequence,
                    batch,
                    &limits,
                    db.inner.options.memtable_size,
                )?));
            } else {
                prepared.push(None);
            }
        }

        let transaction = DatabaseId::random();
        let stage = stage_path(root.path(), transaction);
        std::fs::create_dir(&stage)
            .map_err(|source| Error::io("create_catalog_stage", Some(stage.clone()), source))?;
        let mut descriptors = Vec::new();
        // Entire staged PREPARE is synced before publishing the root fence.
        // An orphan staged directory has no effect on a V1 identity.
        for ((id, db, batch), state) in batches.iter().zip(states.iter()) {
            if let Some(batch) = batch {
                let directory = participant_path(&stage, *id);
                filesystem.create_dir_all(&directory)?;
                descriptors.push(create_prepared_wal(
                    filesystem,
                    &directory,
                    PreparedWalIdentity {
                        transaction_id: *transaction.as_bytes(),
                        database_id: db.identity(),
                        family_id: *id,
                        wal_number: 1,
                    },
                    state.next_sequence,
                    batch,
                    &limits,
                )?);
            }
        }
        let mut journal = create_coordinator_journal(
            filesystem,
            &stage.join(CATALOG_JOURNAL),
            root.identity(),
            CATALOG_MAX_PARTICIPANTS,
            CATALOG_JOURNAL_BYTES,
        )?;
        let record = CoordinatorRecord {
            catalog_id: root.identity(),
            index: 1,
            transaction_id: *transaction.as_bytes(),
            payload: CoordinatorPayload::Prepare(descriptors),
        };
        let digest = Sha256::digest(&record.encode(CATALOG_MAX_PARTICIPANTS)?);
        journal.append(record)?;
        filesystem.sync_directory(&stage)?;
        filesystem.sync_directory(root.path())?;

        // From the first attempted fence publication, any I/O error is
        // outcome-unknown. Hold ALL state locks through installation and
        // fence restoration; poison all affected handles before releasing them.
        let result: Result<()> = (|| {
            for (id, db, batch) in batches {
                if *id != ColumnFamilyId::DEFAULT && batch.is_none() {
                    continue;
                }
                replace_catalog_fence(
                    filesystem,
                    db.path(),
                    db.identity(),
                    None,
                    Some(transaction),
                )?;
            }
            journal.append(CoordinatorRecord {
                catalog_id: root.identity(),
                index: 2,
                transaction_id: *transaction.as_bytes(),
                payload: CoordinatorPayload::Commit(digest),
            })?;
            for ((_, _, batch), (state, prepared)) in
                batches.iter().zip(states.iter_mut().zip(prepared))
            {
                if let (Some(batch), Some(prepared)) = (batch, prepared) {
                    let start = state.next_sequence;
                    install(state, start, batch, prepared, &limits)?;
                }
            }
            publish_receipt(
                filesystem,
                root.path(),
                root.identity(),
                transaction,
                CatalogTransactionOutcome::Committed,
            )?;
            // All installed WAL frames are synced before any unfencing.
            for (id, db, batch) in batches.iter().rev() {
                if *id != ColumnFamilyId::DEFAULT && batch.is_none() {
                    continue;
                }
                replace_catalog_fence(
                    filesystem,
                    db.path(),
                    db.identity(),
                    Some(transaction),
                    None,
                )?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            for (_, db, _) in batches {
                db.inner.recovery_required.store(true, Ordering::SeqCst);
            }
            return Err(Error::Busy {
                reason: format!(
                    "catalog transaction {transaction} requires recovery; outcome uncertain: {error}"
                ),
            });
        }
        drop(journal);
        // No recovery reference remains once root IDENTITY V1 is synced.
        // Cleanup failure can only leave an unreferenced immutable stage.
        let _ = filesystem.remove_stage(&stage);
        let _ = filesystem.sync_directory(root.path());
        Ok(transaction)
    }

    /// The caller has opened the root and all journal participants under the
    /// catalog lock, without exposing any handles to the application.
    pub(crate) fn recover_catalog_batch(
        databases: &[(ColumnFamilyId, Arc<Self>)],
        descriptors: &[CoordinatorParticipant],
        journal: &mut CoordinatorJournal<ManagedFile>,
        stage: &Path,
        transaction: DatabaseId,
        filesystem: &ManagedFs,
    ) -> Result<()> {
        let root = &databases.first().ok_or_else(|| invalid("missing root"))?.1;
        let limits = root.inner.options.limits()?;
        let mut states = databases
            .iter()
            .map(|(_, db)| db.inner.lock_state())
            .collect::<Result<Vec<_>>>()?;
        let mut fences = Vec::with_capacity(databases.len());
        for (_, db) in databases {
            let (identity, fence) = read_catalog_identity(filesystem, db.path())?;
            if identity != db.identity() || fence.is_some_and(|id| id != transaction) {
                return Err(invalid("participant identity/fence mismatch"));
            }
            fences.push(fence);
        }
        if fences.first() != Some(&Some(transaction)) {
            return Err(invalid("missing root transaction fence"));
        }
        for entry in descriptors {
            let (_, db) = databases
                .iter()
                .find(|(id, _)| *id == entry.family_id)
                .ok_or_else(|| invalid("missing registered participant"))?;
            if db.identity() != entry.database_id {
                return Err(invalid("registered participant identity mismatch"));
            }
        }
        let outcome = match journal.outcome(*transaction.as_bytes())? {
            Some(CoordinatorOutcome::Committed) => {
                let batches =
                    journal.read_committed(filesystem, *transaction.as_bytes(), &limits, |id| {
                        let (_, db) = databases
                            .iter()
                            .find(|(family, _)| *family == id)
                            .ok_or_else(|| invalid("unknown participant"))?;
                        Ok((db.identity(), participant_path(stage, id)))
                    })?;
                let mut pending = Vec::new();
                for batch in &batches {
                    let index = databases
                        .iter()
                        .position(|(id, _)| *id == batch.identity.family_id)
                        .ok_or_else(|| invalid("unknown committed participant"))?;
                    let state = &states[index];
                    if state
                        .last_sequence
                        .is_some_and(|last| last >= batch.sequence_end)
                    {
                        // This participant was already durably installed. Its
                        // fence may have been cleared after all installs.
                        continue;
                    }
                    if fences[index] != Some(transaction)
                        || state.next_sequence != batch.batch.sequence_start
                    {
                        return Err(invalid(
                            "committed participant has inconsistent sequence or fence",
                        ));
                    }
                    ensure_writer_healthy(state)?;
                    let prepared = state.mutable.prepare(
                        batch.batch.sequence_start,
                        &batch.batch.batch,
                        &limits,
                        databases[index].1.inner.options.memtable_size,
                    )?;
                    pending.push((index, batch, prepared));
                }
                for (index, batch, prepared) in pending {
                    install(
                        &mut states[index],
                        batch.batch.sequence_start,
                        &batch.batch.batch,
                        prepared,
                        &limits,
                    )?;
                }
                // A recovered complete V1 frame may have followed an uncertain
                // sync. Seal every WAL, including already installed participants.
                for state in &states {
                    state
                        .wal
                        .as_ref()
                        .ok_or_else(|| invalid("missing recovered WAL"))?
                        .sync()?;
                    state
                        .manifest_writer
                        .as_ref()
                        .ok_or_else(|| invalid("missing recovered MANIFEST"))?
                        .sync()?;
                }
                CatalogTransactionOutcome::Committed
            }
            Some(CoordinatorOutcome::Pending) => {
                let previous = journal
                    .records()?
                    .first()
                    .ok_or_else(|| invalid("missing PREPARE"))?;
                let digest = Sha256::digest(&previous.encode(CATALOG_MAX_PARTICIPANTS)?);
                journal.append(CoordinatorRecord {
                    catalog_id: root.identity(),
                    index: 2,
                    transaction_id: *transaction.as_bytes(),
                    payload: CoordinatorPayload::Abort(digest),
                })?;
                CatalogTransactionOutcome::Aborted
            }
            Some(CoordinatorOutcome::Aborted) => CatalogTransactionOutcome::Aborted,
            None => return Err(invalid("fence has no journal transaction")),
        };
        publish_receipt(
            filesystem,
            root.path(),
            root.identity(),
            transaction,
            outcome,
        )?;
        for ((_, db), fence) in databases.iter().zip(fences).rev() {
            if fence.is_some() {
                replace_catalog_fence(
                    filesystem,
                    db.path(),
                    db.identity(),
                    Some(transaction),
                    None,
                )?;
            }
        }
        Ok(())
    }
}

fn install(
    state: &mut DatabaseState,
    start: SequenceNumber,
    batch: &WriteBatch,
    prepared: crate::mvcc_memtable::PreparedBatch,
    limits: &Limits,
) -> Result<()> {
    let end = start.inclusive_end(batch.len())?;
    let next = end.checked_next()?;
    state
        .wal
        .as_mut()
        .ok_or_else(|| invalid("missing WAL writer"))?
        .append_batch(start, batch, limits, true)?;
    state.mutable.apply(prepared)?;
    state.last_sequence = Some(end);
    state.next_sequence = next;
    state.maintenance_stats.committed_payload_bytes = state
        .maintenance_stats
        .committed_payload_bytes
        .saturating_add(batch.encoded_size() as u64);
    Ok(())
}
