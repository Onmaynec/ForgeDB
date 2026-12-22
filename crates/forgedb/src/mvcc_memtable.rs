use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};

use crate::entry_cursor::EntryCursor;
use crate::iterator::OwnedRange;
use crate::resources::{Budget, Lease, reserve};

use forgedb_core::{
    BatchOperation, ColumnFamilyId, Error, InternalKey, Limits, Result, SequenceNumber, ValueType,
    WriteBatch,
};
use forgedb_sstable::TableEntry;

const ENTRY_OVERHEAD_BYTES: usize = 72;

type MemTableLayer = Arc<RwLock<BTreeMap<InternalKey, Vec<u8>>>>;

/// Результат snapshot-aware lookup в памяти.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MemLookup {
    Missing,
    Tombstone,
    Value(Vec<u8>),
}

/// Полностью проверенное изменение memtable, применяемое одной критической секцией.
pub(crate) struct PreparedBatch {
    changes: Vec<TableEntry>,
    memory_usage: usize,
    charge: Option<Lease>,
}

/// MVCC memtable: user key по возрастанию, sequence и value type по убыванию.
///
/// Layers are independently addressable. A scan cursor keeps an Arc to one layer
/// and seeks its next item under a short read lock; it never materializes a range.
#[derive(Debug, Default)]
pub(crate) struct MvccMemTable {
    entries: MemTableLayer,
    // Whole batches only. Layers share one WAL and a single governor lease.
    frozen: Vec<MemTableLayer>,
    layer_bytes: usize,
    max_frozen: usize,
    memory_usage: usize,
    budget: Option<Arc<Budget>>,
    charge: Arc<Mutex<Option<Lease>>>,
}

impl MvccMemTable {
    pub(crate) fn with_budget(budget: Option<Arc<Budget>>) -> Self {
        Self {
            budget,
            ..Self::default()
        }
    }

    pub(crate) fn configure_layers(&mut self, maximum: usize, limit: usize) -> Result<()> {
        if maximum > 8 || !self.frozen.is_empty() {
            return Err(Error::invalid_argument(
                "immutable_memtables",
                "ожидается 0..8 до первой заморозки",
            ));
        }
        self.layer_bytes = limit.div_ceil(maximum + 1);
        self.max_frozen = maximum;
        Ok(())
    }

    pub(crate) fn successor(&self) -> Self {
        Self {
            budget: self.budget.clone(),
            layer_bytes: self.layer_bytes,
            max_frozen: self.max_frozen,
            ..Default::default()
        }
    }

    pub(crate) fn frozen_count(&self) -> usize {
        self.frozen.len()
    }

    fn table_layers(&self) -> Vec<MemTableLayer> {
        std::iter::once(Arc::clone(&self.entries))
            .chain(self.frozen.iter().rev().cloned())
            .collect()
    }

    fn read_layer(
        layer: &MemTableLayer,
    ) -> Result<RwLockReadGuard<'_, BTreeMap<InternalKey, Vec<u8>>>> {
        layer.read().map_err(|_| Error::InternalInvariant {
            invariant: "I-MEMTABLE-LAYER-LOCK",
            reason: "memtable layer read lock poisoned".to_owned(),
        })
    }

    fn lookup(
        &self,
        user_key: &[u8],
        snapshot: SequenceNumber,
    ) -> Result<Option<(InternalKey, Vec<u8>)>> {
        let Some(bound) = lookup_bound(user_key, snapshot) else {
            return Ok(None);
        };
        for table in self.table_layers() {
            let entries = Self::read_layer(&table)?;
            if let Some((key, value)) = entries
                .range(bound.clone()..)
                .next()
                .filter(|(key, _)| key.user_key() == user_key)
            {
                return Ok(Some((key.clone(), value.clone())));
            }
        }
        Ok(None)
    }

    pub(crate) fn get_at(
        &self,
        user_key: &[u8],
        snapshot: Option<SequenceNumber>,
    ) -> Result<MemLookup> {
        let Some(snapshot) = snapshot else {
            return Ok(MemLookup::Missing);
        };
        Ok(match self.lookup(user_key, snapshot)? {
            None => MemLookup::Missing,
            Some((key, _)) if key.value_type() == ValueType::Deletion => MemLookup::Tombstone,
            Some((_, value)) => MemLookup::Value(value),
        })
    }

    /// Visits the snapshot-visible value while holding only this layer's
    /// short read lock. The callback result cannot borrow from the memtable.
    /// An inner None is a tombstone; an outer None means no visible version.
    pub(crate) fn with_get_at<T>(
        &self,
        user_key: &[u8],
        snapshot: Option<SequenceNumber>,
        visit: impl FnOnce(Option<&[u8]>) -> T,
    ) -> Result<Option<T>> {
        let Some(snapshot) = snapshot else {
            return Ok(None);
        };
        let Some(bound) = lookup_bound(user_key, snapshot) else {
            return Ok(None);
        };
        let mut visit = Some(visit);
        for layer in self.table_layers() {
            let entries = Self::read_layer(&layer)?;
            if let Some((key, value)) = entries
                .range(bound.clone()..)
                .next()
                .filter(|(key, _)| key.user_key() == user_key)
            {
                let value = if key.value_type() == ValueType::Deletion {
                    None
                } else {
                    Some(value.as_slice())
                };
                let callback = visit.take().ok_or(Error::InternalInvariant {
                    invariant: "I-MEMTABLE-LOOKUP-CALLBACK",
                    reason: "snapshot lookup callback was already consumed".to_owned(),
                })?;
                return Ok(Some(callback(value)));
            }
        }
        Ok(None)
    }

    /// B-tree seek instead of visiting every preceding user key.
    pub(crate) fn latest_sequence(&self, user_key: &[u8]) -> Result<Option<SequenceNumber>> {
        let Some(maximum) = SequenceNumber::new(u64::MAX).ok() else {
            return Ok(None);
        };
        Ok(self
            .lookup(user_key, maximum)?
            .map(|(key, _)| key.sequence()))
    }

    pub(crate) fn prepare(
        &self,
        sequence_start: SequenceNumber,
        batch: &WriteBatch,
        limits: &Limits,
        memory_limit: usize,
    ) -> Result<PreparedBatch> {
        if batch.is_empty() {
            return Err(Error::invalid_argument(
                "batch",
                "batch не должен быть пустым",
            ));
        }
        sequence_start.inclusive_end(batch.len())?;

        // Preflight the full batch and reserve its budget before cloning any values.
        let projected = batch_charge(batch, self.memory_usage, memory_limit)?;
        let charge = reserve(self.budget.as_ref(), projected - self.memory_usage)?;
        let mut changes = Vec::with_capacity(batch.len());
        for (index, operation) in batch.operations().iter().enumerate() {
            let sequence = sequence_start.checked_add(index as u64)?;
            let entry = match operation {
                BatchOperation::Put { key, value, .. } => {
                    TableEntry::value(key.clone(), sequence, value.clone(), limits)?
                }
                BatchOperation::Delete { key, .. } => {
                    TableEntry::tombstone(key.clone(), sequence, limits)?
                }
            };
            changes.push(entry);
        }

        Ok(PreparedBatch {
            changes,
            memory_usage: projected,
            charge,
        })
    }

    pub(crate) fn apply(&mut self, prepared: PreparedBatch) -> Result<()> {
        {
            let mut entries = self.entries.write().map_err(|_| Error::InternalInvariant {
                invariant: "I-MEMTABLE-LAYER-LOCK",
                reason: "memtable layer write lock poisoned".to_owned(),
            })?;
            for entry in prepared.changes {
                entries.insert(entry.internal_key, entry.value);
            }
        }
        self.memory_usage = prepared.memory_usage;
        if self.frozen.len() < self.max_frozen
            && self.memory_usage >= self.layer_bytes.saturating_mul(self.frozen.len() + 1)
        {
            let previous = std::mem::take(&mut self.entries);
            self.frozen.push(previous);
        }
        if let Some(charge) = prepared.charge {
            let mut retained = self
                .charge
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = &mut *retained {
                existing.absorb(charge);
            } else {
                *retained = Some(charge);
            }
        }
        Ok(())
    }

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.memory_usage == 0
    }

    pub(crate) fn memory_usage(&self) -> usize {
        self.memory_usage
    }

    pub(crate) fn cursor_count(&self) -> usize {
        1usize.saturating_add(self.frozen.len())
    }

    /// Creates one lazy, seek-based cursor for each mutable/immutable layer.
    /// Each cursor retains at most one entry and one ordering bookmark.
    pub(crate) fn entry_cursors(
        &self,
        range: &OwnedRange,
        reverse: bool,
        budget: Option<Arc<Budget>>,
    ) -> Result<Vec<Box<dyn EntryCursor>>> {
        let bounds = Arc::new(MemTableScanBounds::new(range, reverse)?);
        self.table_layers()
            .into_iter()
            .map(|layer| {
                Ok(Box::new(MemTableEntryCursor::new(
                    layer,
                    Arc::clone(&bounds),
                    reverse,
                    budget.clone(),
                    Arc::clone(&self.charge),
                )?) as Box<dyn EntryCursor>)
            })
            .collect()
    }

    pub(crate) fn changed_in_range(
        &self,
        range: &OwnedRange,
        after: Option<SequenceNumber>,
    ) -> Result<bool> {
        let threshold = after.map_or(0, SequenceNumber::get);
        let (lower, upper) = range_key_bounds(range)?;
        for table in self.table_layers() {
            let entries = Self::read_layer(&table)?;
            for (key, _) in entries.range((lower.clone(), upper.clone())) {
                if range.contains(key.user_key()) && key.sequence().get() > threshold {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub(crate) fn table_entries(&self) -> Result<Vec<TableEntry>> {
        let layers = self.table_layers();
        let mut entries = Vec::new();
        for table in layers {
            let table = Self::read_layer(&table)?;
            entries.extend(table.iter().map(|(internal_key, value)| TableEntry {
                internal_key: internal_key.clone(),
                value: value.clone(),
            }));
        }
        if self.frozen.is_empty() {
            return Ok(entries);
        }
        entries.sort_unstable_by(|a, b| a.internal_key.cmp(&b.internal_key));
        Ok(entries)
    }
}

// Shared across the mutable and frozen cursors of one memtable. Seek past
// excluded start keys directly; never clone a value outside the requested range.
#[derive(Debug)]
struct MemTableScanBounds {
    start: Bound<InternalKey>,
    range: OwnedRange,
}

impl MemTableScanBounds {
    fn new(range: &OwnedRange, reverse: bool) -> Result<Self> {
        let (lower, upper) = range.user_bounds();
        let maximum = SequenceNumber::new(u64::MAX)?;
        let start = match (if reverse { upper } else { lower }, reverse) {
            (Bound::Included(key), false) => {
                lookup_bound(key, maximum).map_or(Bound::Unbounded, Bound::Included)
            }
            (Bound::Excluded(key), false) => {
                last_bound(key).map_or(Bound::Unbounded, Bound::Excluded)
            }
            (Bound::Included(key), true) => {
                last_bound(key).map_or(Bound::Unbounded, Bound::Included)
            }
            (Bound::Excluded(key), true) => {
                lookup_bound(key, maximum).map_or(Bound::Unbounded, Bound::Excluded)
            }
            (Bound::Unbounded, _) => Bound::Unbounded,
        };
        Ok(Self {
            start,
            range: range.clone(),
        })
    }
}

#[derive(Debug)]
struct MemTableEntryCursor {
    layer: MemTableLayer,
    bounds: Arc<MemTableScanBounds>,
    reverse: bool,
    bookmark: Option<InternalKey>,
    current_key: Option<InternalKey>,
    current: Option<TableEntry>,
    budget: Option<Arc<Budget>>,
    lease: Option<Lease>,
    // Keep the entire memtable reservation alive while this cursor pins a layer.
    _memtable_charge: Arc<Mutex<Option<Lease>>>,
}

impl MemTableEntryCursor {
    fn new(
        layer: MemTableLayer,
        bounds: Arc<MemTableScanBounds>,
        reverse: bool,
        budget: Option<Arc<Budget>>,
        memtable_charge: Arc<Mutex<Option<Lease>>>,
    ) -> Result<Self> {
        let mut cursor = Self {
            layer,
            bounds,
            reverse,
            bookmark: None,
            current_key: None,
            current: None,
            budget,
            lease: None,
            _memtable_charge: memtable_charge,
        };
        cursor.load_next()?;
        Ok(cursor)
    }

    fn load_next(&mut self) -> Result<()> {
        let table = self.layer.read().map_err(|_| Error::InternalInvariant {
            invariant: "I-MEMTABLE-LAYER-LOCK",
            reason: "memtable layer read lock poisoned".to_owned(),
        })?;
        let candidate = match (&self.bookmark, self.reverse) {
            (Some(last), false) => table
                .range::<InternalKey, _>((Bound::Excluded(last), Bound::Unbounded))
                .next(),
            (Some(last), true) => table
                .range::<InternalKey, _>((Bound::Unbounded, Bound::Excluded(last)))
                .next_back(),
            (None, false) => table
                .range::<InternalKey, _>((self.bounds.start.as_ref(), Bound::Unbounded))
                .next(),
            (None, true) => table
                .range::<InternalKey, _>((Bound::Unbounded, self.bounds.start.as_ref()))
                .next_back(),
        };
        let Some((key, value)) =
            candidate.filter(|(key, _)| self.bounds.range.contains(key.user_key()))
        else {
            self.current = None;
            self.current_key = None;
            self.lease = None;
            return Ok(());
        };

        // Reserve before allocating the current entry and its ordering bookmark.
        // Account the cursor-owned entry, current ordering key, bookmark,
        // merge-heap key and DbIterator's per-source ordering bookmark.
        let key_bytes = key.user_key().len().saturating_mul(5);
        let charge = entry_charge(key_bytes, value.len())
            .saturating_add(std::mem::size_of::<InternalKey>().saturating_mul(3));
        let lease = reserve(self.budget.as_ref(), charge)?;
        let current_key = key.clone();
        let bookmark_key = key.clone();
        let entry = TableEntry {
            internal_key: key.clone(),
            value: value.clone(),
        };
        drop(table);
        self.current = Some(entry);
        self.current_key = Some(current_key);
        self.bookmark = Some(bookmark_key);
        self.lease = lease;
        Ok(())
    }
}

impl EntryCursor for MemTableEntryCursor {
    fn current(&self) -> Option<&TableEntry> {
        self.current.as_ref()
    }

    fn current_mut(&mut self) -> Option<&mut TableEntry> {
        self.current.as_mut()
    }

    fn advance(&mut self) -> Result<()> {
        if self.current.is_none() {
            return Err(Error::InternalInvariant {
                invariant: "I-MEMTABLE-CURSOR-ADVANCE",
                reason: "attempt to advance an exhausted memtable cursor".to_owned(),
            });
        }
        self.bookmark = self.current_key.take();
        self.current = None;
        self.lease = None;
        self.load_next()
    }
}

// Read keys have already been validated against the database limits. Use the
// largest possible type at the target sequence to seek to its first version.
fn lookup_bound(user_key: &[u8], sequence: SequenceNumber) -> Option<InternalKey> {
    InternalKey::new(
        ColumnFamilyId::DEFAULT,
        user_key,
        sequence,
        ValueType::Value,
        &Limits {
            max_key_size: user_key.len(),
            ..Limits::default()
        },
    )
    .ok()
}

// The last possible internal key for a user key, used to seek the reverse scan.
fn last_bound(user_key: &[u8]) -> Option<InternalKey> {
    InternalKey::new(
        ColumnFamilyId::DEFAULT,
        user_key,
        SequenceNumber::FIRST,
        ValueType::Deletion,
        &Limits {
            max_key_size: user_key.len(),
            ..Limits::default()
        },
    )
    .ok()
}

fn range_key_bounds(range: &OwnedRange) -> Result<(Bound<InternalKey>, Bound<InternalKey>)> {
    let (lower, upper) = range.pruning_bounds();
    let maximum = SequenceNumber::new(u64::MAX)?;
    let lower = lower
        .and_then(|key| lookup_bound(key, maximum))
        .map_or(Bound::Unbounded, Bound::Included);
    let upper = upper
        .and_then(last_bound)
        .map_or(Bound::Unbounded, Bound::Included);
    Ok((lower, upper))
}

pub(crate) fn batch_charge(
    batch: &WriteBatch,
    initial: usize,
    memory_limit: usize,
) -> Result<usize> {
    batch
        .operations()
        .iter()
        .try_fold(initial, |total, operation| {
            let (key, value_len) = match operation {
                BatchOperation::Put { key, value, .. } => (key, value.len()),
                BatchOperation::Delete { key, .. } => (key, 0),
            };
            let next = total.saturating_add(entry_charge(key.len(), value_len));
            if next > memory_limit {
                return Err(Error::ResourceLimit {
                    resource: "memtable_memory",
                    limit: memory_limit as u64,
                    observed: next as u64,
                });
            }
            Ok(next)
        })
}

pub(crate) const fn entry_charge(key: usize, value: usize) -> usize {
    key.saturating_add(value)
        .saturating_add(ENTRY_OVERHEAD_BYTES + std::mem::size_of::<InternalKey>())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert(table: &mut MvccMemTable, key: &[u8], value: &[u8], sequence: u64) -> Result<()> {
        let mut batch = WriteBatch::new();
        batch.put(key, value)?;
        let prepared = table.prepare(
            SequenceNumber::new(sequence)?,
            &batch,
            &Limits::default(),
            1024 * 1024,
        )?;
        table.apply(prepared)
    }

    #[test]
    fn snapshot_reads_older_version() -> Result<()> {
        let limits = Limits::default();
        let mut table = MvccMemTable::default();

        let mut first = WriteBatch::new();
        first.put(b"key", b"old")?;
        let prepared = table.prepare(SequenceNumber::FIRST, &first, &limits, 4096)?;
        table.apply(prepared)?;

        let mut second = WriteBatch::new();
        second.put(b"key", b"new")?;
        let prepared = table.prepare(SequenceNumber::new(2)?, &second, &limits, 4096)?;
        table.apply(prepared)?;

        assert_eq!(
            table.get_at(b"key", Some(SequenceNumber::FIRST))?,
            MemLookup::Value(b"old".to_vec())
        );
        assert_eq!(
            table.get_at(b"key", Some(SequenceNumber::new(2)?))?,
            MemLookup::Value(b"new".to_vec())
        );
        assert_eq!(
            table.latest_sequence(b"key")?,
            Some(SequenceNumber::new(2)?)
        );
        Ok(())
    }

    #[test]
    fn tombstone_is_snapshot_visible() -> Result<()> {
        let limits = Limits::default();
        let mut table = MvccMemTable::default();
        let mut batch = WriteBatch::new();
        batch.put(b"key", b"value")?;
        batch.delete(b"key")?;
        let prepared = table.prepare(SequenceNumber::FIRST, &batch, &limits, 4096)?;
        table.apply(prepared)?;
        assert_eq!(
            table.get_at(b"key", Some(SequenceNumber::FIRST))?,
            MemLookup::Value(b"value".to_vec())
        );
        assert_eq!(
            table.get_at(b"key", Some(SequenceNumber::new(2)?))?,
            MemLookup::Tombstone
        );
        assert_eq!(
            table.latest_sequence(b"key")?,
            Some(SequenceNumber::new(2)?)
        );
        Ok(())
    }

    #[test]
    fn rejected_batch_preserves_state() -> Result<()> {
        let limits = Limits::default();
        let table = MvccMemTable::default();
        let mut batch = WriteBatch::new();
        batch.put(b"key", b"value")?;
        assert!(
            table
                .prepare(SequenceNumber::FIRST, &batch, &limits, 1)
                .is_err()
        );
        assert_eq!(table.memory_usage(), 0);
        Ok(())
    }

    #[test]
    fn scan_cursor_keeps_one_entry_and_advances_by_btree_seek() -> Result<()> {
        let mut table = MvccMemTable::default();
        for index in 0..128u64 {
            insert(&mut table, &index.to_be_bytes(), b"value", index + 1)?;
        }
        let cursors = table.entry_cursors(&OwnedRange::all(), false, None)?;
        assert_eq!(cursors.len(), 1);
        assert_eq!(cursors[0].resident_entries(), 1);
        assert_eq!(
            cursors[0]
                .current()
                .map(|entry| entry.internal_key.user_key()),
            Some(0u64.to_be_bytes().as_slice())
        );
        let mut cursor = cursors.into_iter().next().ok_or(Error::InternalInvariant {
            invariant: "I-MEMTABLE-CURSOR-TEST",
            reason: "missing cursor".to_owned(),
        })?;
        cursor.advance()?;
        assert_eq!(cursor.resident_entries(), 1);
        assert_eq!(
            cursor.current().map(|entry| entry.internal_key.user_key()),
            Some(1u64.to_be_bytes().as_slice())
        );
        Ok(())
    }

    #[test]
    fn streaming_cursors_merge_frozen_layers_with_snapshot_visibility() -> Result<()> {
        let limits = Limits::default();
        let mut table = MvccMemTable::default();
        table.configure_layers(1, 1)?;

        let mut old = WriteBatch::new();
        old.put(b"key", b"old")?;
        table.apply(table.prepare(SequenceNumber::FIRST, &old, &limits, 4096)?)?;
        assert_eq!(table.frozen_count(), 1);

        let mut new = WriteBatch::new();
        new.put(b"key", b"new")?;
        table.apply(table.prepare(SequenceNumber::new(2)?, &new, &limits, 4096)?)?;

        let cursors = table.entry_cursors(&OwnedRange::all(), false, None)?;
        assert_eq!(cursors.len(), 2);
        let sources = cursors.into_iter().enumerate().collect();
        let latest = crate::iterator::DbIterator::new_direction(
            sources,
            Some(SequenceNumber::new(2)?),
            OwnedRange::all(),
            None,
            false,
        )?
        .collect::<Result<Vec<_>>>()?;
        assert_eq!(latest, vec![(b"key".to_vec(), b"new".to_vec())]);

        let cursors = table.entry_cursors(&OwnedRange::all(), false, None)?;
        let sources = cursors.into_iter().enumerate().collect();
        let historical = crate::iterator::DbIterator::new_direction(
            sources,
            Some(SequenceNumber::FIRST),
            OwnedRange::all(),
            None,
            false,
        )?
        .collect::<Result<Vec<_>>>()?;
        assert_eq!(historical, vec![(b"key".to_vec(), b"old".to_vec())]);
        Ok(())
    }

    #[test]
    fn cursor_does_not_hold_layer_lock_between_advances() -> Result<()> {
        let mut table = MvccMemTable::default();
        insert(&mut table, b"a", b"one", 1)?;
        let mut cursor = table
            .entry_cursors(&OwnedRange::all(), false, None)?
            .into_iter()
            .next()
            .ok_or(Error::InternalInvariant {
                invariant: "I-MEMTABLE-CURSOR-TEST",
                reason: "missing cursor".to_owned(),
            })?;
        assert_eq!(
            cursor.current().map(|entry| entry.internal_key.user_key()),
            Some(b"a".as_slice())
        );

        insert(&mut table, b"b", b"two", 2)?;
        cursor.advance()?;
        assert_eq!(
            cursor.current().map(|entry| entry.internal_key.user_key()),
            Some(b"b".as_slice())
        );
        Ok(())
    }

    #[test]
    fn reverse_scan_cursor_seeks_from_upper_user_bound() -> Result<()> {
        let mut table = MvccMemTable::default();
        for index in 0..8u64 {
            insert(&mut table, &index.to_be_bytes(), b"value", index + 1)?;
        }
        let range = OwnedRange::from_range(&(
            Bound::Included(2u64.to_be_bytes().to_vec()),
            Bound::Included(5u64.to_be_bytes().to_vec()),
        ))?;
        let mut cursor = table
            .entry_cursors(&range, true, None)?
            .into_iter()
            .next()
            .ok_or(Error::InternalInvariant {
                invariant: "I-MEMTABLE-CURSOR-TEST",
                reason: "missing reverse cursor".to_owned(),
            })?;
        assert_eq!(
            cursor.current().map(|entry| entry.internal_key.user_key()),
            Some(5u64.to_be_bytes().as_slice())
        );
        cursor.advance()?;
        assert_eq!(
            cursor.current().map(|entry| entry.internal_key.user_key()),
            Some(4u64.to_be_bytes().as_slice())
        );
        Ok(())
    }

    #[test]
    fn bounded_cursors_do_not_charge_outside_values() -> Result<()> {
        use crate::{ResourceGovernor, ResourceLimits};

        let governor = ResourceGovernor::new(ResourceLimits {
            iterator_bytes: 1024,
            ..Default::default()
        })?;
        let mut table = MvccMemTable::default();
        insert(&mut table, b"a", &[1; 4096], 1)?;
        insert(&mut table, b"b", b"inside", 2)?;
        insert(&mut table, b"c", &[2; 4096], 3)?;
        let range = OwnedRange::from_range(&(
            Bound::Excluded(b"a".to_vec()),
            Bound::Excluded(b"c".to_vec()),
        ))?;

        for reverse in [false, true] {
            let sources = table
                .entry_cursors(&range, reverse, Some(Arc::clone(&governor.iterators)))?
                .into_iter()
                .enumerate()
                .collect();
            let rows = crate::iterator::DbIterator::new_direction(
                sources,
                Some(SequenceNumber::new(3)?),
                range.clone(),
                None,
                reverse,
            )?
            .collect::<Result<Vec<_>>>()?;
            assert_eq!(rows, vec![(b"b".to_vec(), b"inside".to_vec())]);
            assert_eq!(governor.stats()?.iterators.used, 0);
            assert_eq!(governor.stats()?.iterators.rejected, 0);
        }
        Ok(())
    }

    #[test]
    fn generated_streaming_scans_match_snapshot_model() -> Result<()> {
        let mut table = MvccMemTable::default();
        table.configure_layers(3, 4096)?;
        let limits = Limits::default();
        let mut model = BTreeMap::<Vec<u8>, Vec<u8>>::new();
        let mut snapshots = Vec::new();
        let mut seed = 0x5eed_f0db_1110_u64;

        for sequence in 1..=96u64 {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let index = ((seed >> 32) % 24) as u8;
            let prefix = match index % 3 {
                0 => b'p',
                1 => b'q',
                _ => u8::MAX,
            };
            let key = vec![prefix, index];
            let mut batch = WriteBatch::new();
            if sequence.is_multiple_of(5) {
                batch.delete(&key)?;
                model.remove(&key);
            } else {
                let value = vec![sequence as u8; 128];
                batch.put(&key, &value)?;
                model.insert(key, value);
            }
            let prepared = table.prepare(
                SequenceNumber::new(sequence)?,
                &batch,
                &limits,
                1024 * 1024,
            )?;
            table.apply(prepared)?;
            if sequence.is_multiple_of(16) {
                snapshots.push((SequenceNumber::new(sequence)?, model.clone()));
            }
        }
        assert_eq!(table.frozen_count(), 3);

        let ranges = [
            (Bound::Unbounded, Bound::Unbounded),
            (
                Bound::Included(vec![b'p', 3]),
                Bound::Excluded(vec![b'q', 10]),
            ),
            (
                Bound::Excluded(vec![b'p', 3]),
                Bound::Included(vec![b'q', 10]),
            ),
            (
                Bound::Included(vec![b'q', 1]),
                Bound::Excluded(vec![b'q', 1]),
            ),
            (Bound::Unbounded, Bound::Included(Vec::new())),
            crate::iterator::prefix_range(b"p"),
            crate::iterator::prefix_range(&[u8::MAX]),
            crate::iterator::prefix_range(b""),
        ];
        for (sequence, snapshot) in snapshots {
            for bounds in &ranges {
                let range = OwnedRange::from_range(bounds)?;
                for reverse in [false, true] {
                    for limit in [None, Some(0), Some(3)] {
                        let mut expected: Vec<_> = snapshot
                            .range(bounds.clone())
                            .map(|(key, value)| (key.clone(), value.clone()))
                            .collect();
                        if reverse {
                            expected.reverse();
                        }
                        if let Some(limit) = limit {
                            expected.truncate(limit);
                        }

                        let sources = table
                            .entry_cursors(&range, reverse, None)?
                            .into_iter()
                            .enumerate()
                            .collect();
                        let actual = crate::iterator::DbIterator::new_direction(
                            sources,
                            Some(sequence),
                            range.clone(),
                            limit,
                            reverse,
                        )?
                        .collect::<Result<Vec<_>>>()?;
                        assert_eq!(actual, expected, "snapshot={sequence:?}, reverse={reverse}");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn changed_in_range_respects_exclusive_bounds_and_sequence_horizon() -> Result<()> {
        let mut table = MvccMemTable::default();
        insert(&mut table, b"a", b"left", 1)?;
        insert(&mut table, b"b", b"inside", 2)?;
        insert(&mut table, b"c", b"right", 3)?;

        let open_range = OwnedRange::from_range(&(
            Bound::Excluded(b"a".to_vec()),
            Bound::Excluded(b"c".to_vec()),
        ))?;

        assert!(table.changed_in_range(&open_range, None)?);
        assert!(table.changed_in_range(&open_range, Some(SequenceNumber::FIRST))?);
        assert!(!table.changed_in_range(&open_range, Some(SequenceNumber::new(2)?))?);

        let left_only = OwnedRange::from_range(&(
            Bound::Included(b"a".to_vec()),
            Bound::Included(b"a".to_vec()),
        ))?;
        assert!(!table.changed_in_range(&left_only, Some(SequenceNumber::FIRST))?);
        assert!(table.changed_in_range(&left_only, None)?);

        let right_only =
            OwnedRange::from_range(&(Bound::Included(b"c".to_vec()), Bound::Unbounded))?;
        assert!(table.changed_in_range(&right_only, Some(SequenceNumber::new(2)?))?);
        assert!(!table.changed_in_range(&right_only, Some(SequenceNumber::new(3)?))?);
        Ok(())
    }
}
