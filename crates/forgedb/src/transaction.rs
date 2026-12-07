use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, RangeBounds};

use forgedb_core::{BatchOperation, DatabaseId, Error, Result, WriteBatch};

use crate::database::StreamingDatabase;
use crate::iterator::{OwnedRange, prefix_range};
use crate::{Durability, ReadOptions, Snapshot, WriteOptions};

/// Состояние optimistic transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransactionState {
    /// Transaction принимает reads и buffered writes.
    Active,
    /// Atomic WriteBatch установлен обычным WAL write path.
    Committed,
    /// Buffered writes отброшены caller-ом.
    RolledBack,
    /// Commit обнаружил write-write conflict.
    Conflicted,
    /// Commit завершился другой storage/error ошибкой.
    Failed,
}

/// Isolation mode for a single-family optimistic transaction.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TransactionIsolation {
    /// Snapshot isolation with write-write conflict detection (legacy default).
    #[default]
    Snapshot,
    /// Validate point reads as well as writes; range reads validate bounded predicates.
    Serializable,
}

/// Opaque, transaction-scoped savepoint. Never persisted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransactionSavepoint {
    owner: DatabaseId,
    id: u64,
}

/// One visible key/value pair returned by a transaction scan.
pub type TransactionRow = (Vec<u8>, Vec<u8>);

/// Optimistic single-family transaction with read-your-writes and optional serializability.
#[derive(Debug)]
pub struct Transaction {
    database: StreamingDatabase,
    snapshot: Option<Snapshot>,
    read_set: BTreeSet<Vec<u8>>,
    read_set_bytes: usize,
    write_batch: WriteBatch,
    latest_writes: BTreeMap<Vec<u8>, usize>,
    state: TransactionState,
    max_tracked_reads: usize,
    max_tracked_bytes: usize,
    isolation: TransactionIsolation,
    range_fence: bool,
    predicates: Vec<OwnedRange>,
    predicate_bytes: usize,
    savepoint_owner: DatabaseId,
    next_savepoint: u64,
    savepoints: Vec<(TransactionSavepoint, usize)>,
}

impl Transaction {
    pub(crate) fn begin(database: &StreamingDatabase) -> Result<Self> {
        Self::begin_with_isolation(database, TransactionIsolation::Snapshot)
    }

    pub(crate) fn begin_with_isolation(
        database: &StreamingDatabase,
        isolation: TransactionIsolation,
    ) -> Result<Self> {
        let snapshot = database.snapshot()?;
        let (write_batch, max_tracked_reads, max_tracked_bytes) =
            database.new_transaction_batch()?;
        Ok(Self {
            database: database.transaction_handle(),
            snapshot: Some(snapshot),
            read_set: BTreeSet::new(),
            read_set_bytes: 0,
            write_batch,
            latest_writes: BTreeMap::new(),
            state: TransactionState::Active,
            max_tracked_reads,
            max_tracked_bytes,
            isolation,
            range_fence: false,
            predicates: Vec::new(),
            predicate_bytes: 0,
            savepoint_owner: DatabaseId::random(),
            next_savepoint: 0,
            savepoints: Vec::new(),
        })
    }

    /// Возвращает текущее terminal/active состояние transaction.
    #[must_use]
    pub const fn state(&self) -> TransactionState {
        self.state
    }

    /// Returns the selected isolation mode.
    #[must_use]
    pub const fn isolation(&self) -> TransactionIsolation {
        self.isolation
    }

    /// Bounded ascending range scan, merging the snapshot with buffered writes.
    pub fn scan<R: RangeBounds<Vec<u8>>>(
        &mut self,
        range: R,
        limit: usize,
    ) -> Result<Vec<TransactionRow>> {
        self.scan_direction(range, limit, false)
    }

    /// Bounded descending range scan with the same visibility rules as scan.
    pub fn scan_reverse<R: RangeBounds<Vec<u8>>>(
        &mut self,
        range: R,
        limit: usize,
    ) -> Result<Vec<TransactionRow>> {
        self.scan_direction(range, limit, true)
    }

    /// Bounded binary prefix scan, including empty and all-FF prefixes.
    pub fn scan_prefix(
        &mut self,
        prefix: impl AsRef<[u8]>,
        limit: usize,
    ) -> Result<Vec<TransactionRow>> {
        self.ensure_active()?;
        let prefix = prefix.as_ref();
        if !prefix.is_empty() {
            self.database.validate_transaction_key(prefix)?;
        }
        self.scan(prefix_range(prefix), limit)
    }

    fn scan_direction<R: RangeBounds<Vec<u8>>>(
        &mut self,
        range: R,
        limit: usize,
        reverse: bool,
    ) -> Result<Vec<TransactionRow>> {
        self.ensure_active()?;
        for bound in [range.start_bound(), range.end_bound()] {
            if let Bound::Included(key) | Bound::Excluded(key) = bound
                && !key.is_empty()
            {
                self.database.validate_transaction_key(key)?;
            }
        }
        let owned = OwnedRange::from_range(&range)?;
        if limit > self.max_tracked_reads {
            return Err(Error::ResourceLimit {
                resource: "transaction_scan_rows",
                limit: u64::try_from(self.max_tracked_reads).unwrap_or(u64::MAX),
                observed: u64::try_from(limit).unwrap_or(u64::MAX),
            });
        }
        if limit == 0 {
            return Ok(Vec::new());
        }

        // The index owns each distinct key once, never a second value copy.
        // Batch indices preserve the original WAL mutation order.
        let mut pending: Vec<_> = self
            .latest_writes
            .iter()
            .filter(|(key, _)| owned.contains(key))
            .map(|(key, &index)| {
                let value = match &self.write_batch.operations()[index] {
                    BatchOperation::Put { value, .. } => Some(value.as_slice()),
                    BatchOperation::Delete { .. } => None,
                };
                (key.as_slice(), value)
            })
            .collect();
        if reverse {
            pending.reverse();
        }
        let mut pending = pending.into_iter().peekable();
        let snapshot = self.snapshot.as_ref().ok_or(Error::InternalInvariant {
            invariant: "I-TRANSACTION-ACTIVE-SNAPSHOT",
            reason: "active transaction не содержит snapshot".to_owned(),
        })?;
        let options = ReadOptions::from_snapshot(snapshot);
        let mut iterator = if reverse {
            self.database.scan_reverse(owned.clone(), options)?
        } else {
            self.database.scan(owned.clone(), options)?
        };
        let mut base = iterator.next().transpose()?;
        let mut rows = Vec::new();
        let mut bytes = 0_usize;

        while rows.len() < limit {
            let choose_pending = match (pending.peek(), base.as_ref()) {
                (Some((key, _)), Some((base_key, _))) => {
                    if reverse {
                        *key >= base_key.as_slice()
                    } else {
                        *key <= base_key.as_slice()
                    }
                }
                (Some(_), None) => true,
                _ => false,
            };

            if choose_pending {
                let (key, value) = pending.next().ok_or(Error::InternalInvariant {
                    invariant: "I-TRANSACTION-SCAN-OVERLAY",
                    reason: "missing pending row".to_owned(),
                })?;
                let replace_base = base.as_ref().is_some_and(|(k, _)| k.as_slice() == key);
                if let Some(value) = value {
                    self.charge_scan_bytes(&mut bytes, key.len(), value.len())?;
                    rows.push((key.to_vec(), value.to_vec()));
                }
                if replace_base && rows.len() < limit {
                    base = iterator.next().transpose()?;
                }
            } else if let Some((key, value)) = base.take() {
                self.charge_scan_bytes(&mut bytes, key.len(), value.len())?;
                rows.push((key, value));
                if rows.len() < limit {
                    base = iterator.next().transpose()?;
                }
            } else {
                break;
            }
        }

        if self.isolation == TransactionIsolation::Serializable && !self.range_fence {
            let bytes = self.predicate_bytes.saturating_add(owned.bound_bytes());
            if !self.predicates.contains(&owned) {
                // Saturation falls back to the old family-wide fence rather than
                // forgetting dependencies or allowing unbounded allocation.
                if self.predicates.len() >= self.max_tracked_reads.min(128)
                    || bytes > self.max_tracked_bytes
                {
                    self.range_fence = true;
                    self.predicates.clear();
                    self.predicate_bytes = 0;
                } else {
                    self.predicates.push(owned);
                    self.predicate_bytes = bytes;
                }
            }
        }
        Ok(rows)
    }

    fn charge_scan_bytes(&self, bytes: &mut usize, key: usize, value: usize) -> Result<()> {
        let next = bytes.saturating_add(key).saturating_add(value);
        if next > self.max_tracked_bytes {
            return Err(Error::ResourceLimit {
                resource: "transaction_scan_bytes",
                limit: u64::try_from(self.max_tracked_bytes).unwrap_or(u64::MAX),
                observed: u64::try_from(next).unwrap_or(u64::MAX),
            });
        }
        *bytes = next;
        Ok(())
    }

    /// Marks the current buffered write position. Savepoints are bounded by batch operation limits.
    pub fn savepoint(&mut self) -> Result<TransactionSavepoint> {
        self.ensure_active()?;
        if self.savepoints.len() >= self.max_tracked_reads {
            return Err(Error::ResourceLimit {
                resource: "transaction_savepoints",
                limit: u64::try_from(self.max_tracked_reads).unwrap_or(u64::MAX),
                observed: u64::try_from(self.savepoints.len().saturating_add(1))
                    .unwrap_or(u64::MAX),
            });
        }
        self.next_savepoint =
            self.next_savepoint
                .checked_add(1)
                .ok_or(Error::InternalInvariant {
                    invariant: "I-TRANSACTION-SAVEPOINT-ID",
                    reason: "savepoint ID overflow".to_owned(),
                })?;
        let token = TransactionSavepoint {
            owner: self.savepoint_owner,
            id: self.next_savepoint,
        };
        self.savepoints.push((token, self.write_batch.len()));
        Ok(token)
    }

    /// Drops mutations and descendant savepoints after the specified mark.
    /// Read dependencies remain tracked for conservative serializable validation.
    pub fn rollback_to_savepoint(&mut self, token: TransactionSavepoint) -> Result<()> {
        self.ensure_active()?;
        let index = self.savepoint_index(token)?;
        self.write_batch.truncate(self.savepoints[index].1)?;
        self.latest_writes.clear();
        for (index, operation) in self.write_batch.operations().iter().enumerate() {
            let key = match operation {
                BatchOperation::Put { key, .. } | BatchOperation::Delete { key, .. } => key,
            };
            self.latest_writes.insert(key.clone(), index);
        }
        self.savepoints.truncate(index + 1);
        Ok(())
    }

    /// Releases the specified mark and all descendants, preserving buffered writes.
    pub fn release_savepoint(&mut self, token: TransactionSavepoint) -> Result<()> {
        self.ensure_active()?;
        let index = self.savepoint_index(token)?;
        self.savepoints.truncate(index);
        Ok(())
    }

    fn savepoint_index(&self, token: TransactionSavepoint) -> Result<usize> {
        self.savepoints
            .iter()
            .position(|(existing, _)| *existing == token)
            .ok_or_else(|| Error::invalid_argument("savepoint", "unknown or stale savepoint"))
    }

    /// Читает ключ: own writes имеют приоритет над зафиксированным snapshot.
    pub fn get(&mut self, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>> {
        self.ensure_active()?;
        let key = key.as_ref();
        self.database.validate_transaction_key(key)?;
        if let Some(own) = self.own_write(key) {
            return Ok(own);
        }
        if !self.read_set.contains(key) {
            if self.read_set.len() >= self.max_tracked_reads {
                return Err(Error::ResourceLimit {
                    resource: "transaction_read_set",
                    limit: u64::try_from(self.max_tracked_reads).unwrap_or(u64::MAX),
                    observed: u64::try_from(self.read_set.len().saturating_add(1))
                        .unwrap_or(u64::MAX),
                });
            }
            let next_bytes =
                self.read_set_bytes
                    .checked_add(key.len())
                    .ok_or(Error::ResourceLimit {
                        resource: "transaction_read_set_bytes",
                        limit: u64::try_from(self.max_tracked_bytes).unwrap_or(u64::MAX),
                        observed: u64::MAX,
                    })?;
            if next_bytes > self.max_tracked_bytes {
                return Err(Error::ResourceLimit {
                    resource: "transaction_read_set_bytes",
                    limit: u64::try_from(self.max_tracked_bytes).unwrap_or(u64::MAX),
                    observed: u64::try_from(next_bytes).unwrap_or(u64::MAX),
                });
            }
            self.read_set.insert(key.to_vec());
            self.read_set_bytes = next_bytes;
        }
        let snapshot = self.snapshot.as_ref().ok_or(Error::InternalInvariant {
            invariant: "I-TRANSACTION-ACTIVE-SNAPSHOT",
            reason: "active transaction не содержит snapshot".to_owned(),
        })?;
        self.database
            .get_with_options(key, ReadOptions::from_snapshot(snapshot))
    }

    /// Буферизует Put. Mutation не становится видимой другим readers до commit.
    pub fn put(&mut self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<()> {
        self.ensure_active()?;
        let key = key.as_ref();
        self.write_batch.put(key, value)?;
        self.index_write(key);
        Ok(())
    }

    /// Буферизует Delete tombstone.
    pub fn delete(&mut self, key: impl AsRef<[u8]>) -> Result<()> {
        self.ensure_active()?;
        let key = key.as_ref();
        self.write_batch.delete(key)?;
        self.index_write(key);
        Ok(())
    }

    /// Validates conflicts according to the isolation mode, then atomically commits the batch.
    ///
    /// `DisableWal` для transaction commit запрещён: transaction durability должна проходить
    /// через обычный WAL protocol. Доступны `Sync` и `NoSync` с теми же гарантиями, что у
    /// `Database::write`.
    pub fn commit(&mut self, write_options: WriteOptions) -> Result<()> {
        self.ensure_state_active()?;
        if let Err(error) = self.database.ensure_catalog_open() {
            self.state = TransactionState::Failed;
            self.clear_buffers();
            return Err(error);
        }
        if write_options.durability() == Durability::DisableWal {
            self.state = TransactionState::Failed;
            self.clear_buffers();
            return Err(Error::invalid_argument(
                "durability",
                "DisableWal запрещён для transaction commit",
            ));
        }
        let snapshot = self.snapshot.as_ref().ok_or(Error::InternalInvariant {
            invariant: "I-TRANSACTION-ACTIVE-SNAPSHOT",
            reason: "active transaction не содержит snapshot".to_owned(),
        })?;
        let batch = std::mem::take(&mut self.write_batch);
        let serializable = self.isolation == TransactionIsolation::Serializable;
        let result = self.database.commit_transaction(
            snapshot,
            batch,
            write_options,
            serializable.then_some(&self.read_set),
            serializable && self.range_fence,
            &self.predicates,
        );
        self.clear_buffers();
        match result {
            Ok(()) => {
                self.state = TransactionState::Committed;
                Ok(())
            }
            Err(error @ Error::Conflict { .. }) => {
                self.state = TransactionState::Conflicted;
                Err(error)
            }
            Err(error) => {
                self.state = TransactionState::Failed;
                Err(error)
            }
        }
    }

    /// Отбрасывает buffered writes. На disk ничего не записывается.
    pub fn rollback(&mut self) -> Result<()> {
        self.ensure_state_active()?;
        self.clear_buffers();
        self.state = TransactionState::RolledBack;
        Ok(())
    }

    fn clear_buffers(&mut self) {
        self.write_batch = WriteBatch::new();
        self.latest_writes.clear();
        self.read_set.clear();
        self.predicates.clear();
        self.predicate_bytes = 0;
        self.read_set_bytes = 0;
        self.savepoints.clear();
        self.snapshot.take();
    }

    fn index_write(&mut self, key: &[u8]) {
        let index = self.write_batch.len() - 1;
        if let Some(previous) = self.latest_writes.get_mut(key) {
            *previous = index;
        } else {
            self.latest_writes.insert(key.to_vec(), index);
        }
    }

    fn own_write(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        let index = *self.latest_writes.get(key)?;
        Some(match &self.write_batch.operations()[index] {
            BatchOperation::Put { value, .. } => Some(value.clone()),
            BatchOperation::Delete { .. } => None,
        })
    }

    fn ensure_active(&self) -> Result<()> {
        self.ensure_state_active()?;
        self.database.ensure_catalog_open()
    }

    fn ensure_state_active(&self) -> Result<()> {
        if self.state != TransactionState::Active {
            return Err(Error::invalid_argument(
                "transaction",
                format!(
                    "operation требует Active state; текущее состояние: {:?}",
                    self.state
                ),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::{Database, Options, WriteOptions};

    fn temporary_directory(name: &str) -> Result<PathBuf> {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "forgedb-v050-transaction-{name}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path)
            .map_err(|source| Error::io("create_test_directory", Some(path.clone()), source))?;
        Ok(path)
    }

    #[test]
    fn serializable_prevents_write_skew_and_read_only_conflicts() -> Result<()> {
        let directory = temporary_directory("serializable-skew")?;
        let database = Database::open(&directory, Options::default())?;
        database.put(b"a", b"on", WriteOptions::sync())?;
        database.put(b"b", b"on", WriteOptions::sync())?;
        let mut first =
            database.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
        let mut second =
            database.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
        let mut reader =
            database.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
        assert_eq!(first.get(b"b")?, Some(b"on".to_vec()));
        assert_eq!(second.get(b"a")?, Some(b"on".to_vec()));
        assert_eq!(reader.get(b"a")?, Some(b"on".to_vec()));
        first.put(b"a", b"off")?;
        second.put(b"b", b"off")?;
        first.commit(WriteOptions::sync())?;
        assert!(
            matches!(second.commit(WriteOptions::sync()), Err(Error::Conflict { keys }) if keys == vec![b"a".to_vec()])
        );
        assert!(matches!(
            reader.commit(WriteOptions::sync()),
            Err(Error::Conflict { .. })
        ));
        assert_eq!(second.state(), TransactionState::Conflicted);
        assert_eq!(database.get(b"b")?, Some(b"on".to_vec()));

        let mut one =
            database.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
        let mut two =
            database.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
        assert_eq!(one.get(b"x")?, None);
        assert_eq!(two.get(b"y")?, None);
        one.put(b"x", b"1")?;
        two.put(b"y", b"2")?;
        one.commit(WriteOptions::sync())?;
        two.commit(WriteOptions::sync())?;
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn empty_snapshot_detects_absent_key_aba_after_compaction() -> Result<()> {
        let directory = temporary_directory("serializable-empty-aba")?;
        let database = Database::open(&directory, Options::default())?;
        let mut transaction =
            database.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
        assert_eq!(transaction.get(b"key")?, None);
        database.put(b"key", b"new", WriteOptions::sync())?;
        database.flush()?;
        database.delete(b"key", WriteOptions::sync())?;
        database.flush()?;
        database.compact_range(None, None)?;
        assert_eq!(transaction.get(b"key")?, None);
        transaction.put(b"other", b"should-not-commit")?;
        assert!(
            matches!(transaction.commit(WriteOptions::sync()), Err(Error::Conflict { keys }) if keys == vec![b"key".to_vec()])
        );
        assert_eq!(database.get(b"other")?, None);
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn transaction_scan_merges_snapshot_and_own_writes_in_both_directions() -> Result<()> {
        let directory = temporary_directory("scan-overlay")?;
        let database = Database::open(&directory, Options::default())?;
        for key in [b"p:a", b"p:b", b"p:d"] {
            database.put(key, b"old", WriteOptions::sync())?;
        }
        database.put([255], b"old", WriteOptions::sync())?;
        database.flush()?;
        let mut transaction = database.begin_transaction()?;
        database.put(b"p:c", b"external", WriteOptions::sync())?;
        transaction.delete(b"p:a")?;
        transaction.put(b"p:b", b"new")?;
        transaction.put(b"p:c", b"own")?;
        transaction.put(b"p:e", b"temporary")?;
        transaction.delete(b"p:e")?;
        transaction.put([255, 0], b"binary")?;
        let expected = vec![
            (b"p:b".to_vec(), b"new".to_vec()),
            (b"p:c".to_vec(), b"own".to_vec()),
            (b"p:d".to_vec(), b"old".to_vec()),
        ];
        assert_eq!(transaction.scan_prefix(b"p:", 10)?, expected);
        assert_eq!(
            transaction.scan(b"p:b".to_vec()..b"p:d".to_vec(), 1)?,
            expected[..1]
        );
        assert_eq!(
            transaction.scan_reverse(b"p:".to_vec()..b"p;".to_vec(), 2)?,
            vec![expected[2].clone(), expected[1].clone()]
        );
        assert_eq!(
            transaction.scan_prefix([255], 3)?,
            vec![
                (vec![255], b"old".to_vec()),
                (vec![255, 0], b"binary".to_vec())
            ]
        );
        assert_eq!(
            transaction.scan_prefix(b"", 0)?,
            Vec::<TransactionRow>::new()
        );
        transaction.rollback()?;
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn serializable_predicates_detect_phantoms_but_allow_disjoint_writes() -> Result<()> {
        let directory = temporary_directory("range-predicate")?;
        let database = Database::open(&directory, Options::default())?;
        let mut reader =
            database.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
        assert!(reader.scan_prefix(b"p:", 10)?.is_empty());
        database.put(b"other", b"new", WriteOptions::sync())?;
        reader.commit(WriteOptions::sync())?;

        // Absence, ABA and a tombstone in flushed/compacted storage must conflict.
        let mut reader =
            database.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
        assert!(reader.scan_prefix(b"p:", 10)?.is_empty());
        database.put(b"p:phantom", b"new", WriteOptions::sync())?;
        database.flush()?;
        database.delete(b"p:phantom", WriteOptions::sync())?;
        database.flush()?;
        database.compact_range(None, None)?;
        assert!(
            matches!(reader.commit(WriteOptions::sync()), Err(Error::Conflict { keys }) if keys.is_empty())
        );

        // A table overlapping the predicate bounds does not itself constitute a conflict.
        let mut reader =
            database.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
        assert!(reader.scan_prefix(b"p:", 10)?.is_empty());
        database.put(b"o", b"left", WriteOptions::sync())?;
        database.put(b"q", b"right", WriteOptions::sync())?;
        database.flush()?;
        reader.commit(WriteOptions::sync())?;

        let mut reader =
            database.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
        assert!(reader.scan(.., 0)?.is_empty());
        database.put(b"elsewhere", b"new", WriteOptions::sync())?;
        reader.commit(WriteOptions::sync())?;
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn predicate_budget_falls_back_to_family_fence() -> Result<()> {
        let directory = temporary_directory("predicate-budget")?;
        let database = Database::open(
            &directory,
            Options {
                max_batch_operations: 1,
                ..Options::default()
            },
        )?;
        let mut reader =
            database.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
        reader.scan_prefix(b"a", 1)?;
        reader.scan_prefix(b"b", 1)?;
        assert!(reader.range_fence);
        database.put(b"z", b"new", WriteOptions::sync())?;
        assert!(matches!(
            reader.commit(WriteOptions::sync()),
            Err(Error::Conflict { .. })
        ));
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn savepoints_restore_batch_and_keep_read_dependencies() -> Result<()> {
        let directory = temporary_directory("savepoints")?;
        let database = Database::open(&directory, Options::default())?;
        let mut transaction =
            database.begin_transaction_with_isolation(TransactionIsolation::Serializable)?;
        let mut other = database.begin_transaction()?;
        let foreign = other.savepoint()?;
        transaction.put(b"keep", b"first")?;
        let mark = transaction.savepoint()?;
        let size = transaction.write_batch.encoded_size();
        transaction.put(b"keep", b"second")?;
        let child = transaction.savepoint()?;
        transaction.delete(b"keep")?;
        assert_eq!(transaction.get(b"dependency")?, None);
        assert!(transaction.rollback_to_savepoint(foreign).is_err());
        transaction.rollback_to_savepoint(mark)?;
        assert_eq!(transaction.write_batch.encoded_size(), size);
        assert!(transaction.rollback_to_savepoint(child).is_err());
        assert_eq!(transaction.get(b"keep")?, Some(b"first".to_vec()));
        let child = transaction.savepoint()?;
        transaction.put(b"released", b"value")?;
        transaction.release_savepoint(mark)?;
        assert!(transaction.release_savepoint(child).is_err());
        assert_eq!(transaction.get(b"released")?, Some(b"value".to_vec()));
        database.put(b"dependency", b"new", WriteOptions::sync())?;
        assert!(matches!(
            transaction.commit(WriteOptions::sync()),
            Err(Error::Conflict { .. })
        ));
        assert_eq!(database.get(b"keep")?, None);
        other.rollback()?;
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn transaction_scans_report_row_and_byte_limits() -> Result<()> {
        let directory = temporary_directory("scan-budget")?;
        let options = Options {
            max_key_size: 128,
            max_value_size: 128,
            max_batch_size: 300,
            max_batch_operations: 8,
            ..Options::default()
        };
        let database = Database::open(&directory, options)?;
        for key in *b"ab" {
            database.put([key; 100], [b'v'; 100], WriteOptions::sync())?;
        }
        let mut transaction = database.begin_transaction()?;
        assert!(matches!(
            transaction.scan(.., 9),
            Err(Error::ResourceLimit {
                resource: "transaction_scan_rows",
                ..
            })
        ));
        assert!(matches!(
            transaction.scan(.., 2),
            Err(Error::ResourceLimit {
                resource: "transaction_scan_bytes",
                ..
            })
        ));
        assert_eq!(transaction.scan(.., 1)?.len(), 1);
        transaction.rollback()?;
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn own_writes_are_visible_before_commit() -> Result<()> {
        let directory = temporary_directory("own-writes")?;
        let database = Database::open(&directory, Options::default())?;
        database.put(b"key", b"base", WriteOptions::sync())?;
        let mut transaction = database.begin_transaction()?;
        transaction.put(b"key", b"updated")?;
        assert_eq!(transaction.get(b"key")?, Some(b"updated".to_vec()));
        transaction.delete(b"key")?;
        assert_eq!(transaction.get(b"key")?, None);
        assert_eq!(database.get(b"key")?, Some(b"base".to_vec()));
        transaction.rollback()?;
        assert_eq!(database.get(b"key")?, Some(b"base".to_vec()));
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn same_key_write_write_conflict_rejects_second_commit() -> Result<()> {
        let directory = temporary_directory("conflict")?;
        let database = Database::open(&directory, Options::default())?;
        database.put(b"key", b"base", WriteOptions::sync())?;
        let mut first = database.begin_transaction()?;
        let mut second = database.begin_transaction()?;
        first.put(b"key", b"first")?;
        second.put(b"key", b"second")?;
        first.commit(WriteOptions::sync())?;
        let result = second.commit(WriteOptions::sync());
        assert!(matches!(result, Err(Error::Conflict { .. })));
        assert_eq!(second.state(), TransactionState::Conflicted);
        assert_eq!(database.get(b"key")?, Some(b"first".to_vec()));
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn sequence_change_conflicts_even_when_value_returns_to_snapshot_bytes() -> Result<()> {
        let directory = temporary_directory("sequence-conflict")?;
        let database = Database::open(&directory, Options::default())?;
        database.put(b"key", b"base", WriteOptions::sync())?;
        let mut transaction = database.begin_transaction()?;
        database.put(b"key", b"temporary", WriteOptions::sync())?;
        database.put(b"key", b"base", WriteOptions::sync())?;
        transaction.put(b"key", b"transaction")?;
        let result = transaction.commit(WriteOptions::sync());
        assert!(matches!(result, Err(Error::Conflict { .. })));
        assert_eq!(database.get(b"key")?, Some(b"base".to_vec()));
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn conflict_is_found_after_newer_version_is_flushed_to_sstable() -> Result<()> {
        let directory = temporary_directory("sst-conflict")?;
        let options = Options {
            l0_compaction_trigger: 8,
            l0_slowdown_trigger: 9,
            l0_stop_trigger: 10,
            ..Options::default()
        };
        let database = Database::open(&directory, options)?;
        database.put(b"key", b"base", WriteOptions::sync())?;
        database.flush()?;
        let mut transaction = database.begin_transaction()?;
        database.put(b"key", b"newer", WriteOptions::sync())?;
        database.flush()?;
        transaction.put(b"key", b"transaction")?;
        let result = transaction.commit(WriteOptions::sync());
        assert!(matches!(result, Err(Error::Conflict { .. })));
        assert_eq!(database.get(b"key")?, Some(b"newer".to_vec()));
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn disjoint_write_sets_can_commit_from_same_snapshot() -> Result<()> {
        let directory = temporary_directory("disjoint")?;
        let database = Database::open(&directory, Options::default())?;
        let mut first = database.begin_transaction()?;
        let mut second = database.begin_transaction()?;
        first.put(b"a", b"one")?;
        second.put(b"b", b"two")?;
        first.commit(WriteOptions::sync())?;
        second.commit(WriteOptions::sync())?;
        assert_eq!(database.get(b"a")?, Some(b"one".to_vec()));
        assert_eq!(database.get(b"b")?, Some(b"two".to_vec()));
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn snapshot_read_stays_stable_while_other_key_can_commit() -> Result<()> {
        let directory = temporary_directory("snapshot")?;
        let database = Database::open(&directory, Options::default())?;
        database.put(b"observed", b"old", WriteOptions::sync())?;
        let mut transaction = database.begin_transaction()?;
        database.put(b"observed", b"new", WriteOptions::sync())?;
        assert_eq!(transaction.get(b"observed")?, Some(b"old".to_vec()));
        transaction.put(b"other", b"value")?;
        transaction.commit(WriteOptions::sync())?;
        assert_eq!(database.get(b"observed")?, Some(b"new".to_vec()));
        assert_eq!(database.get(b"other")?, Some(b"value".to_vec()));
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn disable_wal_is_rejected_for_transaction_commit() -> Result<()> {
        let directory = temporary_directory("disable-wal")?;
        let database = Database::open(&directory, Options::default())?;
        let mut transaction = database.begin_transaction()?;
        transaction.put(b"key", b"value")?;
        let result = transaction.commit(WriteOptions::disable_wal());
        assert!(matches!(result, Err(Error::InvalidArgument { .. })));
        assert_eq!(transaction.state(), TransactionState::Failed);
        assert_eq!(database.get(b"key")?, None);
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn disable_wal_is_rejected_for_empty_transaction_too() -> Result<()> {
        let directory = temporary_directory("disable-wal-empty")?;
        let database = Database::open(&directory, Options::default())?;
        let mut transaction = database.begin_transaction()?;
        let result = transaction.commit(WriteOptions::disable_wal());
        assert!(matches!(result, Err(Error::InvalidArgument { .. })));
        assert_eq!(transaction.state(), TransactionState::Failed);
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn read_set_rejects_oversized_keys_and_total_bytes_before_allocation() -> Result<()> {
        let directory = temporary_directory("read-set-budget")?;
        let options = Options {
            max_key_size: 128,
            max_value_size: 4,
            max_batch_size: 256,
            max_batch_operations: 10,
            ..Options::default()
        };
        let database = Database::open(&directory, options)?;
        let mut transaction = database.begin_transaction()?;

        assert!(matches!(
            transaction.get([b'x'; 129]),
            Err(Error::ResourceLimit {
                resource: "key_size",
                ..
            })
        ));
        assert_eq!(transaction.get([b'a'; 128])?, None);
        assert_eq!(transaction.get([b'b'; 128])?, None);
        assert!(matches!(
            transaction.get(b"c"),
            Err(Error::ResourceLimit {
                resource: "transaction_read_set_bytes",
                ..
            })
        ));
        // Повторное чтение уже учтённого ключа не расходует бюджет повторно.
        assert_eq!(transaction.get([b'a'; 128])?, None);
        transaction.rollback()?;
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn active_transaction_preserves_snapshot_across_leveled_compaction() -> Result<()> {
        let directory = temporary_directory("snapshot-compaction")?;
        let database = Database::open(&directory, Options::default())?;
        database.put(b"key", b"old", WriteOptions::sync())?;
        database.flush()?;
        let mut transaction = database.begin_transaction()?;
        assert_eq!(transaction.get(b"key")?, Some(b"old".to_vec()));
        database.put(b"key", b"new", WriteOptions::sync())?;
        database.flush()?;
        database.compact_range(None, None)?;
        assert_eq!(transaction.get(b"key")?, Some(b"old".to_vec()));
        transaction.put(b"key", b"transaction")?;
        assert!(matches!(
            transaction.commit(WriteOptions::sync()),
            Err(Error::Conflict { .. })
        ));
        assert_eq!(database.get(b"key")?, Some(b"new".to_vec()));
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn concurrent_commits_to_same_key_have_one_winner() -> Result<()> {
        use std::sync::{Arc, Barrier};

        let directory = temporary_directory("concurrent-commit")?;
        let database = Database::open(&directory, Options::default())?;
        database.put(b"key", b"initial", WriteOptions::sync())?;
        let mut first = database.begin_transaction()?;
        let mut second = database.begin_transaction()?;
        first.put(b"key", b"first")?;
        second.put(b"key", b"second")?;

        let barrier = Arc::new(Barrier::new(3));
        let first_barrier = Arc::clone(&barrier);
        let second_barrier = Arc::clone(&barrier);
        let first_thread = std::thread::spawn(move || {
            first_barrier.wait();
            first.commit(WriteOptions::sync())
        });
        let second_thread = std::thread::spawn(move || {
            second_barrier.wait();
            second.commit(WriteOptions::sync())
        });
        barrier.wait();

        let first_result = first_thread.join().map_err(|_| Error::InternalInvariant {
            invariant: "I-TRANSACTION-THREAD",
            reason: "первый поток завершился с panic".to_owned(),
        })?;
        let second_result = second_thread.join().map_err(|_| Error::InternalInvariant {
            invariant: "I-TRANSACTION-THREAD",
            reason: "второй поток завершился с panic".to_owned(),
        })?;
        assert!(matches!(
            (first_result, second_result),
            (Ok(()), Err(Error::Conflict { .. })) | (Err(Error::Conflict { .. }), Ok(()))
        ));
        assert!(matches!(
            database.get(b"key")?,
            Some(value) if value.as_slice() == b"first" || value.as_slice() == b"second"
        ));
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn committed_transaction_recovers_as_one_wal_batch() -> Result<()> {
        let directory = temporary_directory("recovery")?;
        let database = Database::open(&directory, Options::default())?;
        let mut transaction = database.begin_transaction()?;
        transaction.put(b"a", b"one")?;
        transaction.put(b"b", b"two")?;
        transaction.commit(WriteOptions::sync())?;
        drop(transaction);
        database.close()?;

        let reopened = Database::open(&directory, Options::default())?;
        assert_eq!(reopened.get(b"a")?, Some(b"one".to_vec()));
        assert_eq!(reopened.get(b"b")?, Some(b"two".to_vec()));
        reopened.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }
}
