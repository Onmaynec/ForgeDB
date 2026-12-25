//! Bounded catalog journal codec, validated replay and synced append.

use std::collections::{BTreeMap, BTreeSet};

use forgedb_core::{
    ColumnFamilyId, DatabaseId, Error, Limits, Result, SequenceNumber, Sha256, extend_crc32c,
};

use crate::{PREPARED_WAL_HEADER_SIZE, PreparedWalBatch, PreparedWalCodec, PreparedWalIdentity};

const MAGIC: &[u8; 4] = b"FCJ1";
const VERSION: u16 = 1;
const HEADER: usize = 64;
const PARTICIPANT: usize = 96;
const MAX_PARTICIPANTS: usize = 1024;

/// A prepared frame's exact durable location and logical sequence interval.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CoordinatorParticipant {
    pub family_id: ColumnFamilyId,
    pub database_id: DatabaseId,
    pub wal_number: u64,
    pub offset: u64,
    pub length: u32,
    pub operations: u32,
    pub sequence_start: SequenceNumber,
    pub sequence_end: SequenceNumber,
    pub digest: [u8; 32],
}

impl CoordinatorParticipant {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.wal_number == 0
            || self.offset < crate::WAL_HEADER_SIZE as u64
            || (self.length as usize) < PREPARED_WAL_HEADER_SIZE + crate::WAL_FRAME_HEADER_SIZE
            || self.offset.checked_add(u64::from(self.length)).is_none()
            || self.operations == 0
            || self
                .sequence_start
                .inclusive_end(self.operations as usize)?
                != self.sequence_end
        {
            return Err(corrupt("invalid participant location or interval"));
        }
        Ok(())
    }

    /// Validate bytes fetched at the recorded generation and offset.
    /// A successful check is not authorization to install the batch.
    pub fn decode_prepared(
        &self,
        transaction_id: [u8; 16],
        bytes: &[u8],
        limits: &Limits,
    ) -> Result<PreparedWalBatch> {
        self.validate()?;
        if bytes.len() != self.length as usize {
            return Err(corrupt("participant frame length mismatch"));
        }
        let decoded = PreparedWalCodec::decode_frame(
            bytes,
            PreparedWalIdentity {
                transaction_id,
                database_id: self.database_id,
                family_id: self.family_id,
                wal_number: self.wal_number,
            },
            self.digest,
            limits,
        )?;
        if decoded.batch.sequence_start != self.sequence_start
            || decoded.sequence_end != self.sequence_end
            || decoded.batch.batch.len() != self.operations as usize
        {
            return Err(corrupt("participant sequence or operation count mismatch"));
        }
        Ok(decoded)
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.family_id.get().to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(self.database_id.as_bytes());
        out.extend_from_slice(&self.wal_number.to_le_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.length.to_le_bytes());
        out.extend_from_slice(&self.operations.to_le_bytes());
        out.extend_from_slice(&self.sequence_start.get().to_le_bytes());
        out.extend_from_slice(&self.sequence_end.get().to_le_bytes());
        out.extend_from_slice(&self.digest);
    }

    fn decode(bytes: &[u8; PARTICIPANT]) -> Result<Self> {
        if bytes[4..8] != [0; 4] {
            return Err(corrupt("participant reserved bytes are not zero"));
        }
        let entry = Self {
            family_id: ColumnFamilyId::new(u32::from_le_bytes(field(bytes, 0)?)),
            database_id: DatabaseId::from_bytes(field(bytes, 8)?),
            wal_number: u64::from_le_bytes(field(bytes, 24)?),
            offset: u64::from_le_bytes(field(bytes, 32)?),
            length: u32::from_le_bytes(field(bytes, 40)?),
            operations: u32::from_le_bytes(field(bytes, 44)?),
            sequence_start: SequenceNumber::new(u64::from_le_bytes(field(bytes, 48)?))?,
            sequence_end: SequenceNumber::new(u64::from_le_bytes(field(bytes, 56)?))?,
            digest: field(bytes, 64)?,
        };
        entry.validate()?;
        Ok(entry)
    }
}

/// A terminal decision refers to the exact encoded PREPARE, not only its ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CoordinatorPayload {
    Prepare(Vec<CoordinatorParticipant>),
    Commit([u8; 32]),
    Abort([u8; 32]),
}

/// A single complete catalog journal record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoordinatorRecord {
    pub catalog_id: DatabaseId,
    pub index: u64,
    pub transaction_id: [u8; 16],
    pub payload: CoordinatorPayload,
}

impl CoordinatorRecord {
    fn validate(&self, maximum: usize) -> Result<()> {
        if self.index == 0 || self.transaction_id == [0; 16] {
            return Err(corrupt("zero journal index or transaction identity"));
        }
        if let CoordinatorPayload::Prepare(entries) = &self.payload {
            check_count(entries.len(), maximum)?;
            let mut previous = None;
            let mut identities = BTreeSet::new();
            for entry in entries {
                entry.validate()?;
                if !identities.insert(*entry.database_id.as_bytes()) {
                    return Err(corrupt(
                        "participant database identity reused by another family",
                    ));
                }
                if previous.is_some_and(|id| id >= entry.family_id) {
                    return Err(corrupt("participants must be unique and sorted"));
                }
                previous = Some(entry.family_id);
            }
        }
        Ok(())
    }

    /// Encode a bounded record. The caller must append and sync it.
    pub fn encode(&self, maximum: usize) -> Result<Vec<u8>> {
        self.validate(maximum)?;
        let (kind, count, payload_len) = match &self.payload {
            CoordinatorPayload::Prepare(entries) => (1, entries.len(), PARTICIPANT * entries.len()),
            CoordinatorPayload::Commit(_) => (2, 0, 32),
            CoordinatorPayload::Abort(_) => (3, 0, 32),
        };
        let total = HEADER + payload_len;
        let mut bytes = vec![0; HEADER];
        bytes[..4].copy_from_slice(MAGIC);
        bytes[4..6].copy_from_slice(&VERSION.to_le_bytes());
        bytes[6] = kind;
        bytes[8..12].copy_from_slice(&(total as u32).to_le_bytes());
        bytes[16..32].copy_from_slice(self.catalog_id.as_bytes());
        bytes[32..40].copy_from_slice(&self.index.to_le_bytes());
        bytes[40..56].copy_from_slice(&self.transaction_id);
        bytes[56..60].copy_from_slice(&(count as u32).to_le_bytes());
        match &self.payload {
            CoordinatorPayload::Prepare(entries) => {
                for entry in entries {
                    entry.encode(&mut bytes);
                }
            }
            CoordinatorPayload::Commit(digest) | CoordinatorPayload::Abort(digest) => {
                bytes.extend_from_slice(digest);
            }
        }
        let checksum = crc(&bytes);
        bytes[12..16].copy_from_slice(&checksum.to_le_bytes());
        Ok(bytes)
    }

    /// Decode exactly one record, rejecting malformed lengths before allocating.
    pub fn decode(bytes: &[u8], catalog_id: DatabaseId, maximum: usize) -> Result<Self> {
        let (header, payload) = bytes
            .split_first_chunk::<HEADER>()
            .ok_or_else(|| corrupt("truncated journal header"))?;
        if &header[..4] != MAGIC {
            return Err(corrupt("invalid journal magic"));
        }
        let version = u16::from_le_bytes(field(header, 4)?);
        if version != VERSION {
            return Err(Error::UnsupportedFormat {
                component: "coordinator journal",
                found: u32::from(version),
                minimum_supported: u32::from(VERSION),
                maximum_supported: u32::from(VERSION),
            });
        }
        if header[7] != 0
            || header[60..64] != [0; 4]
            || u32::from_le_bytes(field(header, 8)?) as usize != bytes.len()
            || DatabaseId::from_bytes(field(header, 16)?) != catalog_id
        {
            return Err(corrupt("journal header, identity or length mismatch"));
        }
        let count = u32::from_le_bytes(field(header, 56)?) as usize;
        match header[6] {
            1 => {
                check_count(count, maximum)?;
                if payload.len() != count * PARTICIPANT {
                    return Err(corrupt("participant manifest length mismatch"));
                }
            }
            2 | 3 if count == 0 && payload.len() == 32 => {}
            _ => return Err(corrupt("unknown kind or invalid decision payload")),
        }
        if crc(bytes) != u32::from_le_bytes(field(header, 12)?) {
            return Err(corrupt("journal CRC mismatch"));
        }
        let data = match header[6] {
            1 => CoordinatorPayload::Prepare(
                payload
                    .as_chunks::<PARTICIPANT>()
                    .0
                    .iter()
                    .map(CoordinatorParticipant::decode)
                    .collect::<Result<Vec<_>>>()?,
            ),
            2 => CoordinatorPayload::Commit(field(payload, 0)?),
            3 => CoordinatorPayload::Abort(field(payload, 0)?),
            _ => return Err(corrupt("unknown journal record")),
        };
        let result = Self {
            catalog_id,
            index: u64::from_le_bytes(field(header, 32)?),
            transaction_id: field(header, 40)?,
            payload: data,
        };
        result.validate(maximum)?;
        Ok(result)
    }

    /// Verify a serialized PREPARE against its immediate terminal decision.
    /// A catalog serializes coordinated commits; an unrelated or duplicate
    /// decision with a different index or digest cannot authorize this manifest.
    pub fn verify_decision(&self, prepare: &[u8], maximum: usize) -> Result<()> {
        self.validate(maximum)?;
        let prior = Self::decode(prepare, self.catalog_id, maximum)?;
        let digest = match &self.payload {
            CoordinatorPayload::Commit(digest) | CoordinatorPayload::Abort(digest) => *digest,
            CoordinatorPayload::Prepare(_) => return Err(corrupt("expected terminal decision")),
        };
        if !matches!(prior.payload, CoordinatorPayload::Prepare(_))
            || prior.index.checked_add(1) != Some(self.index)
            || prior.transaction_id != self.transaction_id
            || Sha256::digest(prepare) != digest
        {
            return Err(corrupt("terminal decision does not match PREPARE"));
        }
        Ok(())
    }
}

fn check_count(count: usize, maximum: usize) -> Result<()> {
    let limit = maximum.min(MAX_PARTICIPANTS);
    if count == 0 || count > limit {
        return Err(Error::ResourceLimit {
            resource: "coordinator_participants",
            limit: limit as u64,
            observed: count as u64,
        });
    }
    Ok(())
}

fn field<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N]> {
    bytes
        .get(offset..offset + N)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| corrupt("truncated record field"))
}

fn corrupt(reason: &'static str) -> Error {
    Error::corruption("coordinator journal", reason)
}

fn crc(bytes: &[u8]) -> u32 {
    !extend_crc32c(extend_crc32c(u32::MAX, &bytes[..12]), &bytes[16..])
}

/// Maximum total encoded journal size until catalog checkpoint/GC is implemented.
pub const MAX_COORDINATOR_JOURNAL_BYTES: usize = 64 * 1024 * 1024;

// Unlike the record stream, a journal file has a mandatory identity-bound
// header even when no records have been appended. A damaged/truncated header
// is never treated as a recoverable torn record tail.
const FILE_MAGIC: &[u8; 8] = b"FORGECJR";
const FILE_HEADER: usize = 64;

fn journal_header(catalog_id: DatabaseId) -> [u8; FILE_HEADER] {
    let mut bytes = [0; FILE_HEADER];
    bytes[..8].copy_from_slice(FILE_MAGIC);
    bytes[8..10].copy_from_slice(&VERSION.to_le_bytes());
    bytes[10..12].copy_from_slice(&(FILE_HEADER as u16).to_le_bytes());
    bytes[16..32].copy_from_slice(catalog_id.as_bytes());
    let crc = forgedb_core::crc32c(&bytes[..60]);
    bytes[60..64].copy_from_slice(&crc.to_le_bytes());
    bytes
}

fn verify_journal_header(bytes: &[u8], catalog_id: DatabaseId) -> Result<()> {
    let Some((header, _)) = bytes.split_first_chunk::<FILE_HEADER>() else {
        return Err(corrupt("truncated journal file header"));
    };
    if &header[..8] != FILE_MAGIC {
        return Err(corrupt("invalid journal file magic"));
    }
    let version = u16::from_le_bytes(field(header, 8)?);
    if version != VERSION {
        return Err(Error::UnsupportedFormat {
            component: "coordinator file",
            found: u32::from(version),
            minimum_supported: u32::from(VERSION),
            maximum_supported: u32::from(VERSION),
        });
    }
    if header != &journal_header(catalog_id) {
        return Err(corrupt(
            "journal file identity, header or checksum mismatch",
        ));
    }
    Ok(())
}

fn record_budget(maximum_bytes: usize) -> Result<usize> {
    let maximum = maximum_bytes.min(MAX_COORDINATOR_JOURNAL_BYTES);
    maximum
        .checked_sub(FILE_HEADER)
        .ok_or(Error::ResourceLimit {
            resource: "coordinator_journal_bytes",
            limit: maximum as u64,
            observed: FILE_HEADER as u64,
        })
}

/// Last durable decision, or an undecided PREPARE. A missing transaction is
/// represented by None; pending is not permission to install any participant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CoordinatorOutcome {
    Pending,
    Committed,
    Aborted,
}

#[derive(Debug, Default)]
struct JournalState {
    records: Vec<CoordinatorRecord>,
    outcomes: BTreeMap<[u8; 16], CoordinatorOutcome>,
    prepares: BTreeMap<[u8; 16], usize>,
    frontiers: BTreeMap<ColumnFamilyId, CoordinatorParticipant>,
    identities: BTreeMap<[u8; 16], ColumnFamilyId>,
    valid_bytes: usize,
}

impl JournalState {
    fn check(&self, record: &CoordinatorRecord, maximum: usize) -> Result<()> {
        if record.index != self.records.len() as u64 + 1 {
            return Err(corrupt("nonconsecutive journal index"));
        }
        let pending = self
            .records
            .last()
            .filter(|prior| matches!(&prior.payload, CoordinatorPayload::Prepare(_)));
        match (&record.payload, pending) {
            (CoordinatorPayload::Prepare(entries), None)
                if !self.outcomes.contains_key(&record.transaction_id) =>
            {
                for entry in entries {
                    if self
                        .identities
                        .get(entry.database_id.as_bytes())
                        .is_some_and(|id| *id != entry.family_id)
                    {
                        return Err(corrupt("participant database identity changed family"));
                    }
                    if let Some(prior) = self.frontiers.get(&entry.family_id)
                        && (entry.database_id != prior.database_id
                            || entry.sequence_start <= prior.sequence_end
                            || entry.wal_number < prior.wal_number
                            || (entry.wal_number == prior.wal_number
                                && entry.offset < prior.offset + u64::from(prior.length)))
                    {
                        return Err(corrupt(
                            "participant identity, sequence or WAL frontier regressed",
                        ));
                    }
                }
                Ok(())
            }
            (CoordinatorPayload::Commit(_) | CoordinatorPayload::Abort(_), Some(prior)) => {
                record.verify_decision(&prior.encode(maximum)?, maximum)
            }
            _ => Err(corrupt(
                "illegal coordinator state transition or reused transaction",
            )),
        }
    }

    fn push(&mut self, record: CoordinatorRecord, encoded_len: usize) {
        let outcome = match &record.payload {
            CoordinatorPayload::Prepare(entries) => {
                self.prepares
                    .insert(record.transaction_id, self.records.len());
                // Even an aborted prepare consumes its transaction ID,
                // physical location and logical sequence interval.
                for entry in entries {
                    self.frontiers.insert(entry.family_id, *entry);
                    self.identities
                        .insert(*entry.database_id.as_bytes(), entry.family_id);
                }
                CoordinatorOutcome::Pending
            }
            CoordinatorPayload::Commit(_) => CoordinatorOutcome::Committed,
            CoordinatorPayload::Abort(_) => CoordinatorOutcome::Aborted,
        };
        self.outcomes.insert(record.transaction_id, outcome);
        self.records.push(record);
        self.valid_bytes += encoded_len;
    }
}

/// Fully validated replay. A final PREPARE has no decision and must never
/// authorize participant installation. The caller must additionally validate
/// every referenced participant before publishing any recovered transaction.
#[derive(Debug)]
pub struct CoordinatorReplay {
    state: JournalState,
    pub truncated_tail: bool,
}

impl CoordinatorReplay {
    pub fn records(&self) -> &[CoordinatorRecord] {
        &self.state.records
    }

    pub fn valid_bytes(&self) -> usize {
        self.state.valid_bytes
    }

    /// Lookup in the completely validated record prefix.
    pub fn outcome(&self, transaction_id: [u8; 16]) -> Option<CoordinatorOutcome> {
        self.state.outcomes.get(&transaction_id).copied()
    }
}

fn check_journal_size(size: usize, maximum: usize) -> Result<()> {
    let limit = maximum.min(MAX_COORDINATOR_JOURNAL_BYTES);
    if size > limit {
        return Err(Error::ResourceLimit {
            resource: "coordinator_journal_bytes",
            limit: limit as u64,
            observed: size as u64,
        });
    }
    Ok(())
}

/// Validate a complete journal prefix before returning any decisions.
/// A short final record is a torn tail; a complete invalid record is corruption.
pub fn replay_coordinator_bytes(
    bytes: &[u8],
    catalog_id: DatabaseId,
    maximum_participants: usize,
    maximum_bytes: usize,
) -> Result<CoordinatorReplay> {
    check_journal_size(bytes.len(), maximum_bytes)?;
    let mut state = JournalState::default();
    while state.valid_bytes < bytes.len() {
        let rest = &bytes[state.valid_bytes..];
        let Some((header, _)) = rest.split_first_chunk::<HEADER>() else {
            // A torn header must at least match the available magic prefix.
            if !MAGIC.starts_with(&rest[..rest.len().min(MAGIC.len())]) {
                return Err(corrupt("invalid partial journal magic"));
            }
            break;
        };
        if &header[..4] != MAGIC {
            return Err(corrupt("invalid journal magic"));
        }
        let version = u16::from_le_bytes(field(header, 4)?);
        if version != VERSION {
            return Err(Error::UnsupportedFormat {
                component: "coordinator journal",
                found: u32::from(version),
                minimum_supported: u32::from(VERSION),
                maximum_supported: u32::from(VERSION),
            });
        }
        let count = u32::from_le_bytes(field(header, 56)?) as usize;
        let payload_len = match header[6] {
            1 => {
                check_count(count, maximum_participants)?;
                count * PARTICIPANT
            }
            2 | 3 if count == 0 => 32,
            _ => return Err(corrupt("invalid journal record kind or count")),
        };
        let length = HEADER + payload_len;
        if u32::from_le_bytes(field(header, 8)?) as usize != length
            || header[7] != 0
            || header[60..64] != [0; 4]
            || DatabaseId::from_bytes(field(header, 16)?) != catalog_id
            || u64::from_le_bytes(field(header, 32)?) != state.records.len() as u64 + 1
            || field::<16>(header, 40)? == [0; 16]
        {
            return Err(corrupt("invalid journal header"));
        }
        let Some(record_bytes) = rest.get(..length) else {
            break;
        };
        let record = CoordinatorRecord::decode(record_bytes, catalog_id, maximum_participants)?;
        state.check(&record, maximum_participants)?;
        state.push(record, length);
    }
    Ok(CoordinatorReplay {
        truncated_tail: state.valid_bytes != bytes.len(),
        state,
    })
}

/// A synced append-only coordinator journal. The catalog-exclusive process
/// lock and visibility barrier must be held by the caller throughout use.
/// This type does not make prepared participant WALs durable or install them.
#[derive(Debug)]
pub struct CoordinatorJournal<W: forgedb_fs::WritableFile> {
    file: W,
    path: std::path::PathBuf,
    catalog_id: DatabaseId,
    maximum_participants: usize,
    maximum_bytes: usize,
    state: JournalState,
    poisoned: bool,
}

impl<W: forgedb_fs::WritableFile> CoordinatorJournal<W> {
    pub fn records(&self) -> Result<&[CoordinatorRecord]> {
        if self.poisoned {
            return Err(corrupt("journal must be reopened after uncertain append"));
        }
        Ok(&self.state.records)
    }

    /// Lookup an outcome on the synced journal. An uncertain append prevents
    /// inspection until reopen, just as it prevents subsequent appends.
    pub fn outcome(&self, transaction_id: [u8; 16]) -> Result<Option<CoordinatorOutcome>> {
        self.records()?;
        Ok(self.state.outcomes.get(&transaction_id).copied())
    }

    /// Verify every participant of one durable committed transaction before
    /// returning any batches to the caller. Pending, aborted, unknown and
    /// poisoned outcomes never authorize reads or installation.
    ///
    /// The resolver must return the current registry's database identity and
    /// trusted directory for each family, under the exclusive catalog lock.
    /// The aggregate encoded payload and operation counts share the supplied
    /// batch limits, checked before resolving or reading any file. This is
    /// still only recovery validation: it neither installs nor checkpoints
    /// the returned batches, and the caller must keep the visibility barrier
    /// exclusive until all participants have been installed atomically.
    pub fn read_committed<F: forgedb_fs::FileSystem>(
        &self,
        fs: &F,
        transaction_id: [u8; 16],
        limits: &Limits,
        mut resolve: impl FnMut(ColumnFamilyId) -> Result<(DatabaseId, std::path::PathBuf)>,
    ) -> Result<Vec<PreparedWalBatch>> {
        if self.outcome(transaction_id)? != Some(CoordinatorOutcome::Committed) {
            return Err(corrupt("transaction does not have a durable COMMIT"));
        }
        limits.validate()?;
        let index = self
            .state
            .prepares
            .get(&transaction_id)
            .ok_or_else(|| corrupt("committed transaction has no PREPARE"))?;
        let Some(CoordinatorPayload::Prepare(entries)) =
            self.state.records.get(*index).map(|record| &record.payload)
        else {
            return Err(corrupt("committed transaction has invalid PREPARE"));
        };
        let overhead = (PREPARED_WAL_HEADER_SIZE + crate::WAL_FRAME_HEADER_SIZE) as u64;
        let mut bytes = 0u64;
        let mut operations = 0u64;
        for entry in entries {
            entry.validate()?;
            if entry.offset != crate::WAL_HEADER_SIZE as u64 {
                return Err(corrupt("invalid immutable participant offset"));
            }
            bytes = bytes
                .checked_add(u64::from(entry.length) - overhead)
                .ok_or_else(|| corrupt("transaction payload size overflow"))?;
            operations = operations
                .checked_add(u64::from(entry.operations))
                .ok_or_else(|| corrupt("transaction operation count overflow"))?;
        }
        for (resource, observed, limit) in [
            (
                "coordinator_transaction_payload",
                bytes,
                limits.max_batch_size,
            ),
            (
                "coordinator_transaction_operations",
                operations,
                limits.max_batch_operations,
            ),
        ] {
            if observed > limit as u64 {
                return Err(Error::ResourceLimit {
                    resource,
                    limit: limit as u64,
                    observed,
                });
            }
        }
        let mut directories = Vec::with_capacity(entries.len());
        for entry in entries {
            let (database_id, directory) = resolve(entry.family_id)?;
            if database_id != entry.database_id {
                return Err(corrupt("participant identity does not match registry"));
            }
            directories.push(directory);
        }
        entries
            .iter()
            .zip(directories)
            .map(|(entry, directory)| {
                crate::read_prepared_wal(fs, &directory, transaction_id, entry, limits)
            })
            .collect()
    }

    /// Append and fsync exactly one legal transition. An uncertain write or
    /// sync poisons this handle; only a fresh replay can resolve the decision.
    pub fn append(&mut self, record: CoordinatorRecord) -> Result<()> {
        if self.poisoned {
            return Err(corrupt("journal must be reopened after uncertain append"));
        }
        if record.catalog_id != self.catalog_id {
            return Err(corrupt("journal catalog identity mismatch"));
        }
        let bytes = record.encode(self.maximum_participants)?;
        self.state.check(&record, self.maximum_participants)?;
        check_journal_size(
            self.state.valid_bytes.saturating_add(bytes.len()),
            self.maximum_bytes,
        )?;
        self.poisoned = true;
        self.file
            .write_all(&bytes)
            .map_err(|source| Error::io("append_coordinator", Some(self.path.clone()), source))?;
        self.file
            .sync_all()
            .map_err(|source| Error::io("sync_coordinator", Some(self.path.clone()), source))?;
        self.state.push(record, bytes.len());
        self.poisoned = false;
        Ok(())
    }
}

/// Create a new journal without overwriting an existing recovery history.
/// The caller must have durably enabled the catalog format fence first.
pub fn create_coordinator_journal<F: forgedb_fs::FileSystem>(
    fs: &F,
    path: &std::path::Path,
    catalog_id: DatabaseId,
    maximum_participants: usize,
    maximum_bytes: usize,
) -> Result<CoordinatorJournal<F::WritableFile>> {
    use forgedb_fs::WritableFile;
    use std::io::Write;

    let maximum_bytes = record_budget(maximum_bytes)?;
    let parent = path
        .parent()
        .ok_or_else(|| corrupt("journal requires a parent directory"))?;
    let mut file = fs.create_new_writable(path)?;
    file.write_all(&journal_header(catalog_id))
        .map_err(|source| Error::io("write_coordinator_header", Some(path.to_owned()), source))?;
    file.sync_all()
        .map_err(|source| Error::io("sync_coordinator_create", Some(path.to_owned()), source))?;
    fs.sync_directory(parent)?;
    drop(file);
    let file = fs.open_appendable(path)?;
    Ok(CoordinatorJournal {
        file,
        path: path.to_owned(),
        catalog_id,
        maximum_participants,
        maximum_bytes,
        state: JournalState::default(),
        poisoned: false,
    })
}

/// Open an existing journal under the exclusive catalog lock. Never recreate
/// a missing journal. Remove only a verified torn tail, preserving complete
/// decisions; no pending PREPARE is implicitly committed or aborted.
pub fn open_coordinator_journal<F: forgedb_fs::FileSystem>(
    fs: &F,
    path: &std::path::Path,
    catalog_id: DatabaseId,
    maximum_participants: usize,
    maximum_bytes: usize,
) -> Result<CoordinatorJournal<F::WritableFile>> {
    use forgedb_fs::WritableFile;
    use std::io::Read;

    let maximum = maximum_bytes.min(MAX_COORDINATOR_JOURNAL_BYTES);
    let maximum_bytes = record_budget(maximum_bytes)?;
    let mut bytes = Vec::new();
    fs.open_sequential(path)?
        .take(maximum as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| Error::io("read_coordinator", Some(path.to_owned()), source))?;
    check_journal_size(bytes.len(), maximum)?;
    verify_journal_header(&bytes, catalog_id)?;
    let replay = replay_coordinator_bytes(
        &bytes[FILE_HEADER..],
        catalog_id,
        maximum_participants,
        maximum_bytes,
    )?;
    if replay.truncated_tail {
        fs.truncate_file(path, (FILE_HEADER + replay.valid_bytes()) as u64)?;
    }
    let file = fs.open_appendable(path)?;
    // Seal the observed prefix before exposing any recovered decision, even
    // if the preceding process saw an uncertain sync result.
    file.sync_all()
        .map_err(|source| Error::io("sync_coordinator_reopen", Some(path.to_owned()), source))?;
    Ok(CoordinatorJournal {
        file,
        path: path.to_owned(),
        catalog_id,
        maximum_participants,
        maximum_bytes,
        state: replay.state,
        poisoned: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepare() -> CoordinatorRecord {
        let id = DatabaseId::from_bytes([3; 16]);
        let first = CoordinatorParticipant {
            family_id: ColumnFamilyId::DEFAULT,
            database_id: id,
            wal_number: 1,
            offset: 64,
            length: 160,
            operations: 1,
            sequence_start: SequenceNumber::FIRST,
            sequence_end: SequenceNumber::FIRST,
            digest: [4; 32],
        };
        CoordinatorRecord {
            catalog_id: id,
            index: 1,
            transaction_id: [1; 16],
            payload: CoordinatorPayload::Prepare(vec![
                first,
                CoordinatorParticipant {
                    family_id: ColumnFamilyId::new(1),
                    database_id: DatabaseId::from_bytes([2; 16]),
                    ..first
                },
            ]),
        }
    }

    #[test]
    fn decision_binds_exact_manifest_and_index() -> Result<()> {
        let record = prepare();
        let bytes = record.encode(2)?;
        assert_eq!(
            CoordinatorRecord::decode(&bytes, record.catalog_id, 2)?,
            record
        );
        let decision = CoordinatorRecord {
            index: 2,
            payload: CoordinatorPayload::Commit(Sha256::digest(&bytes)),
            ..record
        };
        decision.verify_decision(&bytes, 2)?;
        let encoded = decision.encode(2)?;
        assert_eq!(
            CoordinatorRecord::decode(&encoded, decision.catalog_id, 2)?,
            decision
        );
        let invalid = CoordinatorRecord {
            index: 3,
            ..decision.clone()
        };
        assert!(invalid.verify_decision(&bytes, 2).is_err());
        let invalid = CoordinatorRecord {
            transaction_id: [2; 16],
            ..decision.clone()
        };
        assert!(invalid.verify_decision(&bytes, 2).is_err());
        let mut changed = prepare();
        changed.index = 9;
        assert!(decision.verify_decision(&changed.encode(2)?, 2).is_err());
        Ok(())
    }

    #[test]
    fn rejects_truncation_corruption_and_excess_participants() -> Result<()> {
        let mut record = prepare();
        let bytes = record.encode(2)?;
        for end in 0..bytes.len() {
            assert!(CoordinatorRecord::decode(&bytes[..end], record.catalog_id, 2).is_err());
        }
        assert!(CoordinatorRecord::decode(&bytes, record.catalog_id, 1).is_err());
        assert!(CoordinatorRecord::decode(&bytes, DatabaseId::random(), 2).is_err());
        let mut damaged = bytes;
        damaged[HEADER + 64] ^= 1;
        assert!(CoordinatorRecord::decode(&damaged, record.catalog_id, 2).is_err());
        if let CoordinatorPayload::Prepare(entries) = &mut record.payload {
            entries[1] = entries[0];
        }
        assert!(record.encode(2).is_err());
        Ok(())
    }

    #[test]
    fn manifest_validates_real_prepared_bytes() -> Result<()> {
        use forgedb_core::WriteBatch;

        let record = prepare();
        let mut batch = WriteBatch::new();
        batch.put(b"key", b"value")?;
        let limits = Limits::default();
        let frame = PreparedWalCodec::encode_frame(
            PreparedWalIdentity {
                transaction_id: record.transaction_id,
                database_id: record.catalog_id,
                family_id: ColumnFamilyId::DEFAULT,
                wal_number: 1,
            },
            SequenceNumber::FIRST,
            &batch,
            &limits,
        )?;
        let participant = CoordinatorParticipant {
            family_id: ColumnFamilyId::DEFAULT,
            database_id: record.catalog_id,
            wal_number: 1,
            offset: 64,
            length: frame.bytes.len() as u32,
            operations: 1,
            sequence_start: SequenceNumber::FIRST,
            sequence_end: SequenceNumber::FIRST,
            digest: frame.digest,
        };
        participant.decode_prepared(record.transaction_id, &frame.bytes, &limits)?;
        let wrong = CoordinatorParticipant {
            wal_number: 2,
            ..participant
        };
        assert!(
            wrong
                .decode_prepared(record.transaction_id, &frame.bytes, &limits)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn replay_preserves_only_complete_decisions() -> Result<()> {
        let prior = prepare();
        let first = prior.encode(2)?;
        let terminal = CoordinatorRecord {
            index: 2,
            payload: CoordinatorPayload::Commit(Sha256::digest(&first)),
            ..prior.clone()
        };
        let second = terminal.encode(2)?;
        for cut in 0..second.len() {
            let mut bytes = first.clone();
            bytes.extend_from_slice(&second[..cut]);
            let replay = replay_coordinator_bytes(&bytes, prior.catalog_id, 2, 4096)?;
            assert_eq!(replay.records(), std::slice::from_ref(&prior));
            assert_eq!(replay.valid_bytes(), first.len());
            assert_eq!(replay.truncated_tail, cut != 0);
        }
        let mut bytes = first.clone();
        bytes.extend_from_slice(&second);
        let replay = replay_coordinator_bytes(&bytes, prior.catalog_id, 2, 4096)?;
        assert_eq!(replay.records(), &[prior.clone(), terminal]);
        assert!(!replay.truncated_tail);
        let duplicate = CoordinatorRecord {
            index: 3,
            ..prior.clone()
        };
        bytes.extend_from_slice(&duplicate.encode(2)?);
        assert!(replay_coordinator_bytes(&bytes, prior.catalog_id, 2, 4096).is_err());
        assert!(replay_coordinator_bytes(&first, prior.catalog_id, 2, 1).is_err());
        let mut damage = first;
        damage.extend_from_slice(&second);
        let end = damage.len() - 1;
        damage[end] ^= 1;
        assert!(replay_coordinator_bytes(&damage, prior.catalog_id, 2, 4096).is_err());
        Ok(())
    }

    #[test]
    fn native_journal_reopens_pending_and_truncates_only_torn_tail() -> Result<()> {
        use forgedb_fs::{FileSystem, NativeFileSystem};
        use std::io::Write;

        let directory =
            std::env::temp_dir().join(format!("forgedb-coordinator-{}", DatabaseId::random()));
        let fs = NativeFileSystem;
        fs.create_dir_all(&directory)?;
        let path = directory.join("COORDINATOR");
        let prior = prepare();
        let encoded = prior.encode(2)?;
        let terminal = CoordinatorRecord {
            index: 2,
            payload: CoordinatorPayload::Abort(Sha256::digest(&encoded)),
            ..prior.clone()
        };
        {
            let mut journal = create_coordinator_journal(&fs, &path, prior.catalog_id, 2, 4096)?;
            assert!(journal.append(terminal.clone()).is_err());
            journal.append(prior.clone())?;
            assert!(journal.append(prior.clone()).is_err());
        }
        let mut file = fs.open_appendable(&path)?;
        file.write_all(&terminal.encode(2)?[..17])
            .map_err(|source| Error::io("test_append", Some(path.clone()), source))?;
        file.sync_all()
            .map_err(|source| Error::io("test_sync", Some(path.clone()), source))?;
        drop(file);
        {
            let mut journal = open_coordinator_journal(&fs, &path, prior.catalog_id, 2, 4096)?;
            assert_eq!(journal.records()?, std::slice::from_ref(&prior));
            assert_eq!(fs.file_size(&path)?, (FILE_HEADER + encoded.len()) as u64);
            journal.append(terminal.clone())?;
        }
        let journal = open_coordinator_journal(&fs, &path, prior.catalog_id, 2, 4096)?;
        assert_eq!(journal.records()?, &[prior, terminal]);
        drop(journal);
        fs.remove_file(&path)?;
        std::fs::remove_dir(&directory)
            .map_err(|source| Error::io("test_remove_dir", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn replay_rejects_reused_sequence_location_and_identity_after_abort() -> Result<()> {
        let first = prepare();
        let prep = first.encode(2)?;
        let abort = CoordinatorRecord {
            index: 2,
            payload: CoordinatorPayload::Abort(Sha256::digest(&prep)),
            ..first.clone()
        };
        let mut bytes = prep;
        bytes.extend_from_slice(&abort.encode(2)?);
        let replay = replay_coordinator_bytes(&bytes, first.catalog_id, 2, 4096)?;
        assert_eq!(
            replay.outcome(first.transaction_id),
            Some(CoordinatorOutcome::Aborted)
        );
        assert_eq!(replay.outcome([9; 16]), None);

        let next = CoordinatorRecord {
            index: 3,
            transaction_id: [2; 16],
            ..first.clone()
        };
        let CoordinatorPayload::Prepare(entries) = &next.payload else {
            return Err(corrupt("test PREPARE missing"));
        };
        let mut advanced = entries.clone();
        for entry in &mut advanced {
            entry.sequence_start = SequenceNumber::new(2)?;
            entry.sequence_end = SequenceNumber::new(2)?;
            entry.wal_number += 1;
        }
        for invalid in [
            entries.clone(),
            {
                let mut entries = advanced.clone();
                entries[0].wal_number = 1;
                entries
            },
            {
                let mut entries = advanced.clone();
                entries[0].database_id = DatabaseId::random();
                entries
            },
            {
                let mut entries = advanced.clone();
                entries[0].sequence_start = SequenceNumber::FIRST;
                entries[0].sequence_end = SequenceNumber::FIRST;
                entries
            },
        ] {
            let mut trial = bytes.clone();
            trial.extend_from_slice(
                &CoordinatorRecord {
                    payload: CoordinatorPayload::Prepare(invalid),
                    ..next.clone()
                }
                .encode(2)?,
            );
            assert!(replay_coordinator_bytes(&trial, first.catalog_id, 2, 4096).is_err());
        }
        let next = CoordinatorRecord {
            payload: CoordinatorPayload::Prepare(advanced),
            ..next
        };
        bytes.extend_from_slice(&next.encode(2)?);
        let replay = replay_coordinator_bytes(&bytes, first.catalog_id, 2, 4096)?;
        assert_eq!(
            replay.outcome(next.transaction_id),
            Some(CoordinatorOutcome::Pending)
        );
        Ok(())
    }

    #[test]
    fn empty_native_journal_binds_identity_and_rejects_every_short_header() -> Result<()> {
        use forgedb_fs::{FileSystem, NativeFileSystem};
        let directory = std::env::temp_dir().join(format!(
            "forgedb-coordinator-header-{}",
            DatabaseId::random()
        ));
        let fs = NativeFileSystem;
        fs.create_dir_all(&directory)?;
        let path = directory.join("COORDINATOR");
        let catalog_id = DatabaseId::random();
        assert!(create_coordinator_journal(&fs, &path, catalog_id, 2, FILE_HEADER - 1).is_err());
        drop(create_coordinator_journal(&fs, &path, catalog_id, 2, 4096)?);
        assert!(open_coordinator_journal(&fs, &path, DatabaseId::random(), 2, 4096).is_err());
        let header = journal_header(catalog_id);
        for cut in 0..FILE_HEADER {
            std::fs::write(&path, &header[..cut])
                .map_err(|source| Error::io("test_write", Some(path.clone()), source))?;
            assert!(open_coordinator_journal(&fs, &path, catalog_id, 2, 4096).is_err());
            assert_eq!(fs.file_size(&path)?, cut as u64);
        }
        let mut damaged = header;
        damaged[60] ^= 1;
        std::fs::write(&path, damaged)
            .map_err(|source| Error::io("test_write", Some(path.clone()), source))?;
        assert!(open_coordinator_journal(&fs, &path, catalog_id, 2, 4096).is_err());
        std::fs::write(&path, header)
            .map_err(|source| Error::io("test_write", Some(path.clone()), source))?;
        let reopened = open_coordinator_journal(&fs, &path, catalog_id, 2, 4096)?;
        assert!(reopened.records()?.is_empty());
        assert_eq!(reopened.outcome([1; 16])?, None);
        drop(reopened);
        fs.remove_file(&path)?;
        std::fs::remove_dir(&directory)
            .map_err(|source| Error::io("test_remove_dir", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn uncertain_sync_blocks_reuse_and_replay_resolves_decision() -> Result<()> {
        use std::io::{Cursor, Seek, SeekFrom, Write};

        #[derive(Debug, Default)]
        struct FailingSync {
            bytes: Cursor<Vec<u8>>,
            fail: bool,
        }

        impl Write for FailingSync {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.bytes.write(bytes)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                self.bytes.flush()
            }
        }

        impl Seek for FailingSync {
            fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
                self.bytes.seek(from)
            }
        }

        impl forgedb_fs::WritableFile for FailingSync {
            fn sync_all(&self) -> std::io::Result<()> {
                if self.fail {
                    return Err(std::io::Error::other("injected sync failure"));
                }
                Ok(())
            }

            fn sync_data(&self) -> std::io::Result<()> {
                self.sync_all()
            }
        }

        let prior = prepare();
        let terminal = CoordinatorRecord {
            index: 2,
            payload: CoordinatorPayload::Commit(Sha256::digest(&prior.encode(2)?)),
            ..prior.clone()
        };
        let mut journal = CoordinatorJournal {
            file: FailingSync::default(),
            path: "COORDINATOR".into(),
            catalog_id: prior.catalog_id,
            maximum_participants: 2,
            maximum_bytes: 4096,
            state: JournalState::default(),
            poisoned: false,
        };
        journal.append(prior.clone())?;
        journal.file.fail = true;
        assert!(journal.append(terminal.clone()).is_err());
        assert!(journal.records().is_err());
        assert!(journal.append(terminal.clone()).is_err());
        let replay =
            replay_coordinator_bytes(journal.file.bytes.get_ref(), prior.catalog_id, 2, 4096)?;
        assert_eq!(replay.records(), &[prior, terminal]);
        Ok(())
    }
}
