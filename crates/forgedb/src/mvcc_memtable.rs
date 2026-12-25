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
// One short read-lock acquisition/B-tree seek per bounded window, not per row.
// First entry and limited scans remain strictly lazy. A large entry is admitted
// individually under the existing governor limit, never as speculative read-ahead.
const SCAN_WINDOW_ENTRIES: usize = 32;
const SCAN_WINDOW_BYTES: usize = 16 * 1024;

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
/// and loads bounded windows under a short read lock; it never materializes a range.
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

    fn table_layers(&self) -> impl Iterator<Item = &MemTableLayer> {
        std::iter::once(&self.entries).chain(self.frozen.iter().rev())
    }

    fn read_layer(
        layer: &MemTableLayer,
    ) -> Result<RwLockReadGuard<'_, BTreeMap<InternalKey, Vec<u8>>>> {
        layer.read().map_err(|_| Error::InternalInvariant {
            invariant: "I-MEMTABLE-LAYER-LOCK",
            reason: "memtable layer read lock poisoned".to_owned(),
        })
    }

    fn lookup<T>(
        &self,
        user_key: &[u8],
        snapshot: SequenceNumber,
        visit: impl FnOnce(&InternalKey, &[u8]) -> T,
    ) -> Result<Option<T>> {
        if self.is_empty() {
            return Ok(None);
        }
        let Some(bound) = lookup_bound(user_key, snapshot) else {
            return Ok(None);
        };
        for table in self.table_layers() {
            let entries = Self::read_layer(table)?;
            if let Some((key, value)) = visible_in_layer(&entries, &bound, user_key) {
                return Ok(Some(visit(key, value)));
            }
        }
        Ok(None)
    }

    pub(crate) fn get_at(
        &self,
        user_key: &[u8],
        snapshot: Option<SequenceNumber>,
    ) -> Result<MemLookup> {
        let value = self.with_get_at(user_key, snapshot, |value| match value {
            Some(value) => MemLookup::Value(value.to_vec()),
            None => MemLookup::Tombstone,
        })?;
        Ok(value.unwrap_or(MemLookup::Missing))
    }

    pub(crate) fn get_at_exclusive(
        &mut self,
        user_key: &[u8],
        snapshot: Option<SequenceNumber>,
    ) -> Result<MemLookup> {
        let Some(snapshot) = snapshot else {
            return Ok(MemLookup::Missing);
        };
        if self.is_empty() {
            return Ok(MemLookup::Missing);
        }
        let Some(bound) = lookup_bound(user_key, snapshot) else {
            return Ok(MemLookup::Missing);
        };
        for layer in std::iter::once(&mut self.entries).chain(self.frozen.iter_mut().rev()) {
            // The caller already owns the database state lock. With no pinned
            // cursor, exclusive Arc ownership lets us read without the layer lock.
            // Shared layers still take a normal read guard; poison is always fatal.
            let get = |entries: &BTreeMap<InternalKey, Vec<u8>>| {
                visible_in_layer(entries, &bound, user_key).map(|(key, value)| {
                    if key.value_type() == ValueType::Deletion {
                        MemLookup::Tombstone
                    } else {
                        MemLookup::Value(value.to_vec())
                    }
                })
            };
            let found = if let Some(lock) = Arc::get_mut(layer) {
                get(lock.get_mut().map_err(|_| Error::InternalInvariant {
                    invariant: "I-MEMTABLE-LAYER-LOCK",
                    reason: "memtable layer read lock poisoned".to_owned(),
                })?)
            } else {
                {
                    let entries = Self::read_layer(layer)?;
                    get(&entries)
                }
            };
            if let Some(value) = found {
                return Ok(value);
            }
        }
        Ok(MemLookup::Missing)
    }

    /// Like point lookup but an interval deletion hides older visible points.
    pub(crate) fn get_at_after(
        &self,
        user_key: &[u8],
        snapshot: SequenceNumber,
        floor: SequenceNumber,
    ) -> Result<MemLookup> {
        Ok(self
            .lookup(user_key, snapshot, |key, value| {
                if key.sequence() <= floor || key.value_type() == ValueType::Deletion {
                    MemLookup::Tombstone
                } else {
                    MemLookup::Value(value.to_vec())
                }
            })?
            .unwrap_or(MemLookup::Missing))
    }

    /// Batch lookups hold each layer's read guard for the batch, not each key.
    /// Callers must already hold the database state lock and not run user callbacks.
    pub(crate) fn read_view(&self) -> Result<MemTableReadView<'_>> {
        if self.is_empty() {
            return Ok(MemTableReadView {
                mutable: None,
                frozen: Vec::new(),
            });
        }
        let mutable = Some(Self::read_layer(&self.entries)?);
        let frozen = self
            .frozen
            .iter()
            .rev()
            .map(Self::read_layer)
            .collect::<Result<Vec<_>>>()?;
        Ok(MemTableReadView { mutable, frozen })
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
        self.lookup(user_key, snapshot, |key, value| {
            visit((key.value_type() != ValueType::Deletion).then_some(value))
        })
    }

    /// B-tree seek instead of visiting every preceding user key.
    pub(crate) fn latest_sequence(&self, user_key: &[u8]) -> Result<Option<SequenceNumber>> {
        let Some(maximum) = SequenceNumber::new(u64::MAX).ok() else {
            return Ok(None);
        };
        self.lookup(user_key, maximum, |key, _| key.sequence())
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
        if self.is_empty() {
            0
        } else {
            1usize.saturating_add(self.frozen.len())
        }
    }

    /// An exact inclusive key range can contain at most one snapshot-visible
    /// mutation per memtable. Seek directly to that sequence rather than pinning
    /// every layer and walking older versions. The database state lock is held
    /// by the caller; reserve before cloning and retain tombstones for SST merge.
    pub(crate) fn point_cursor(
        &self,
        user_key: &[u8],
        snapshot: SequenceNumber,
        budget: Option<&Arc<Budget>>,
    ) -> Result<Option<Box<dyn EntryCursor>>> {
        self.lookup(user_key, snapshot, |key, value| {
            let lease = reserve(budget, scan_entry_charge(key, value))?;
            Ok(Box::new(PointEntryCursor {
                entry: Some(TableEntry {
                    internal_key: key.clone(),
                    value: value.to_vec(),
                }),
                _lease: lease,
            }) as Box<dyn EntryCursor>)
        })?
        .transpose()
    }

    /// Creates one lazy, seek-based cursor for each mutable/immutable layer.
    /// Each cursor retains a small bounded window; the merge owns its ordering bookmark.
    pub(crate) fn entry_cursors(
        &self,
        range: &OwnedRange,
        reverse: bool,
        budget: Option<Arc<Budget>>,
        read_ahead: bool,
    ) -> Result<Vec<Box<dyn EntryCursor>>> {
        // Under the database state lock an empty memtable cannot contain any
        // version visible at the captured snapshot. Later writes cannot make it visible.
        if self.is_empty() {
            return Ok(Vec::new());
        }
        let bounds = Arc::new(MemTableScanBounds::new(range, reverse)?);
        self.table_layers()
            .map(|layer| {
                Ok(Box::new(MemTableEntryCursor::new(
                    Arc::clone(layer),
                    Arc::clone(&bounds),
                    reverse,
                    budget.clone(),
                    read_ahead,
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
            let entries = Self::read_layer(table)?;
            for (key, _) in entries.range((lower.clone(), upper.clone())) {
                if range.contains(key.user_key()) && key.sequence().get() > threshold {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub(crate) fn table_entries(&self) -> Result<Vec<TableEntry>> {
        let mut entries = Vec::new();
        for table in self.table_layers() {
            let table = Self::read_layer(table)?;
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

fn visible_in_layer<'a>(
    entries: &'a BTreeMap<InternalKey, Vec<u8>>,
    bound: &InternalKey,
    user_key: &[u8],
) -> Option<(&'a InternalKey, &'a [u8])> {
    entries
        .range(bound..)
        .next()
        .filter(|(key, _)| key.user_key() == user_key)
        .map(|(key, value)| (key, value.as_slice()))
}

pub(crate) struct MemTableReadView<'a> {
    mutable: Option<RwLockReadGuard<'a, BTreeMap<InternalKey, Vec<u8>>>>,
    frozen: Vec<RwLockReadGuard<'a, BTreeMap<InternalKey, Vec<u8>>>>,
}

impl MemTableReadView<'_> {
    pub(crate) fn get_at_ref(
        &self,
        user_key: &[u8],
        snapshot: Option<SequenceNumber>,
        scratch: &mut Vec<u8>,
    ) -> Option<Option<&[u8]>> {
        let mutable = self.mutable.as_ref()?;
        let snapshot = snapshot?;
        // Reuse the probe allocation across sorted MultiGet keys, including
        // pending-layer fallback. The probe never borrows a stored value.
        scratch.clear();
        scratch.extend_from_slice(user_key);
        let bound = InternalKey::new(
            ColumnFamilyId::DEFAULT,
            std::mem::take(scratch),
            snapshot,
            ValueType::Value,
            &Limits {
                max_key_size: user_key.len(),
                ..Limits::default()
            },
        )
        .ok()?;
        let found = visible_in_layer(mutable, &bound, user_key).or_else(|| {
            self.frozen
                .iter()
                .find_map(|layer| visible_in_layer(layer, &bound, user_key))
        });
        *scratch = bound.into_user_key();
        found.map(|(key, value)| (key.value_type() != ValueType::Deletion).then_some(value))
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
    // Reversed so pop/last consume in scan order without moving entries.
    current: Option<TableEntry>,
    window: Vec<TableEntry>,
    budget: Option<Arc<Budget>>,
    read_ahead: bool,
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
        read_ahead: bool,
        memtable_charge: Arc<Mutex<Option<Lease>>>,
    ) -> Result<Self> {
        let mut cursor = Self {
            layer,
            bounds,
            reverse,
            current: None,
            window: Vec::new(),
            budget,
            read_ahead,
            lease: None,
            _memtable_charge: memtable_charge,
        };
        cursor.load_next(None)?;
        Ok(cursor)
    }

    fn load_next(&mut self, bookmark: Option<&InternalKey>) -> Result<()> {
        let table = MvccMemTable::read_layer(&self.layer)?;
        let mut range = match (bookmark, self.reverse) {
            (Some(last), false) => {
                table.range::<InternalKey, _>((Bound::Excluded(last), Bound::Unbounded))
            }
            (Some(last), true) => {
                table.range::<InternalKey, _>((Bound::Unbounded, Bound::Excluded(last)))
            }
            (None, false) => {
                table.range::<InternalKey, _>((self.bounds.start.as_ref(), Bound::Unbounded))
            }
            (None, true) => {
                table.range::<InternalKey, _>((Bound::Unbounded, self.bounds.start.as_ref()))
            }
        };
        // Record bounded borrowed entries under this lock, then charge the
        // entire window before copying any payload. Avoid traversing the B-tree
        // twice; these stack-only references never escape the read guard.
        let Some((first_key, first_value)) = next_scan_entry(&mut range, self.reverse)
            .filter(|(key, _)| self.bounds.range.contains(key.user_key()))
        else {
            return Ok(());
        };
        let first_charge = scan_entry_charge(first_key, first_value);
        let mut charge = first_charge;
        let mut count = 1;
        let mut candidates = [None; SCAN_WINDOW_ENTRIES - 1];
        if bookmark.is_some() && self.read_ahead {
            // Bounded ranges frequently stop after a few rows. Keep their
            // original smaller window; full scans amortize seeks over 32 rows.
            let (lower, upper) = self.bounds.range.user_bounds();
            let full_scan = matches!((lower, upper), (Bound::Unbounded, Bound::Unbounded));
            let (window_entries, window_bytes) = if full_scan {
                (SCAN_WINDOW_ENTRIES, SCAN_WINDOW_BYTES)
            } else {
                (SCAN_WINDOW_ENTRIES / 2, SCAN_WINDOW_BYTES / 2)
            };
            while count < window_entries {
                let Some((key, value)) = next_scan_entry(&mut range, self.reverse)
                    .filter(|(key, _)| self.bounds.range.contains(key.user_key()))
                else {
                    break;
                };
                let projected = charge.saturating_add(scan_entry_charge(key, value));
                if projected > window_bytes {
                    break;
                }
                candidates[count - 1] = Some((key, value));
                charge = projected;
                count += 1;
            }
        }
        // Read-ahead is optional: don't reject a valid one-entry cursor merely
        // because another scan owns the remaining shared budget.
        let lease = match (self.budget.as_ref(), count > 1) {
            (Some(budget), true) => match budget.try_acquire_read_ahead(charge) {
                Some(lease) => Some(lease),
                None => {
                    count = 1;
                    reserve(Some(budget), first_charge)?
                }
            },
            (budget, _) => reserve(budget, first_charge)?,
        };
        let mut entries = Vec::with_capacity(count - 1);
        let copy = |key: &InternalKey, value: &[u8]| TableEntry {
            internal_key: key.clone(),
            value: value.to_vec(),
        };
        // No write can change the copied range while the read lock is held.
        // Future inserts have sequences newer than the DB iterator snapshot;
        // skipping one inside a buffered window cannot hide a visible version.
        let current = copy(first_key, first_value);
        for candidate in candidates.into_iter().take(count - 1) {
            let (key, value) = candidate.ok_or_else(|| Error::InternalInvariant {
                invariant: "I-MEMTABLE-CURSOR-WINDOW",
                reason: "missing charged memtable candidate".to_owned(),
            })?;
            entries.push(copy(key, value));
        }
        entries.reverse();
        // Only cloned entries retained; no layer lock lives across next().
        self.current = Some(current);
        self.window = entries;
        self.lease = lease;
        Ok(())
    }
}

impl MemTableEntryCursor {
    fn advance_after_take(&mut self, consumed: &InternalKey) -> Result<()> {
        self.current = self.window.pop();
        if self.current.is_none() {
            // Release storage before the charge, including vector capacity.
            self.window = Vec::new();
            self.lease = None;
            self.load_next(Some(consumed))?;
        }
        Ok(())
    }
}

fn next_scan_entry<'a>(
    range: &mut std::collections::btree_map::Range<'a, InternalKey, Vec<u8>>,
    reverse: bool,
) -> Option<(&'a InternalKey, &'a Vec<u8>)> {
    if reverse {
        range.next_back()
    } else {
        range.next()
    }
}

// Preserve the existing conservative charge for heap/bookmark/returned keys
// and retain it for the entire buffered window, including its vector slots.
fn scan_entry_charge(key: &InternalKey, value: &[u8]) -> usize {
    entry_charge(key.user_key().len().saturating_mul(5), value.len())
        .saturating_add(std::mem::size_of::<InternalKey>().saturating_mul(3))
}

// A point-range needs no retained layer, seek bookmark or read-ahead window.
#[derive(Debug)]
struct PointEntryCursor {
    entry: Option<TableEntry>,
    _lease: Option<Lease>,
}

impl EntryCursor for PointEntryCursor {
    fn current(&self) -> Option<&TableEntry> {
        self.entry.as_ref()
    }

    fn current_mut(&mut self) -> Option<&mut TableEntry> {
        self.entry.as_mut()
    }

    fn advance(&mut self) -> Result<()> {
        self.take_owned_and_advance().map(drop)
    }

    fn supports_owned_advance(&self) -> bool {
        true
    }

    fn take_owned_and_advance(&mut self) -> Result<TableEntry> {
        self.entry.take().ok_or_else(|| Error::InternalInvariant {
            invariant: "I-POINT-CURSOR-ADVANCE",
            reason: "attempt to advance an exhausted point cursor".to_owned(),
        })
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
        let consumed = self
            .current()
            .ok_or_else(|| Error::InternalInvariant {
                invariant: "I-MEMTABLE-CURSOR-ADVANCE",
                reason: "attempt to advance an exhausted memtable cursor".to_owned(),
            })?
            .internal_key
            .clone();
        self.advance_with_key(&consumed)
    }

    fn advance_with_key(&mut self, consumed: &InternalKey) -> Result<()> {
        if self.current.take().is_none() {
            return Err(Error::InternalInvariant {
                invariant: "I-MEMTABLE-CURSOR-ADVANCE",
                reason: "attempt to advance an exhausted memtable cursor".to_owned(),
            });
        }
        self.advance_after_take(consumed)
    }

    fn supports_owned_advance(&self) -> bool {
        true
    }

    fn take_owned_and_advance(&mut self) -> Result<TableEntry> {
        let entry = self
            .current
            .take()
            .ok_or_else(|| Error::InternalInvariant {
                invariant: "I-MEMTABLE-CURSOR-ADVANCE",
                reason: "attempt to advance an exhausted memtable cursor".to_owned(),
            })?;
        self.advance_after_take(&entry.internal_key)?;
        Ok(entry)
    }

    #[cfg(test)]
    fn resident_entries(&self) -> usize {
        self.window.len() + usize::from(self.current.is_some())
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
    fn scan_cursor_keeps_a_bounded_window_and_advances_by_btree_seek() -> Result<()> {
        let mut table = MvccMemTable::default();
        for index in 0..128u64 {
            insert(&mut table, &index.to_be_bytes(), b"value", index + 1)?;
        }
        let cursors = table.entry_cursors(&OwnedRange::all(), false, None, true)?;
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
        assert!(cursor.resident_entries() > 1);
        assert!(cursor.resident_entries() <= SCAN_WINDOW_ENTRIES);
        assert_eq!(
            cursor.current().map(|entry| entry.internal_key.user_key()),
            Some(1u64.to_be_bytes().as_slice())
        );
        Ok(())
    }

    #[test]
    fn empty_memtable_does_not_allocate_a_scan_source() -> Result<()> {
        let table = MvccMemTable::default();
        assert_eq!(table.cursor_count(), 0);
        assert!(
            table
                .entry_cursors(&OwnedRange::all(), false, None, true)?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn read_ahead_falls_back_under_tight_budget_and_releases_leases() -> Result<()> {
        use crate::{ResourceGovernor, ResourceLimits};
        let governor = ResourceGovernor::new(ResourceLimits {
            iterator_bytes: 1024,
            ..Default::default()
        })?;
        let mut table = MvccMemTable::default();
        for index in 0..96u64 {
            insert(&mut table, &index.to_be_bytes(), b"value", index + 1)?;
        }
        for reverse in [false, true] {
            let mut cursor = table
                .entry_cursors(
                    &OwnedRange::all(),
                    reverse,
                    Some(Arc::clone(&governor.iterators)),
                    true,
                )?
                .remove(0);
            for index in 0..96u64 {
                let expected = if reverse { 95 - index } else { index };
                assert_eq!(
                    cursor.current().map(|entry| entry.internal_key.user_key()),
                    Some(expected.to_be_bytes().as_slice())
                );
                assert_eq!(cursor.resident_entries(), 1);
                cursor.advance()?;
            }
            assert!(cursor.current().is_none());
            let stats = governor.stats()?.iterators;
            assert_eq!(stats.used, 0);
            assert_eq!(stats.rejected, 0);
            assert!(stats.peak <= 1024);
        }
        let mut limited = table
            .entry_cursors(&OwnedRange::all(), false, None, false)?
            .remove(0);
        limited.advance()?;
        assert_eq!(limited.resident_entries(), 1);
        Ok(())
    }

    #[test]
    fn buffered_scan_preserves_snapshot_across_new_writes_and_drops_budget() -> Result<()> {
        use crate::{ResourceGovernor, ResourceLimits};
        for reverse in [false, true] {
            let governor = ResourceGovernor::new(ResourceLimits::default())?;
            let mut table = MvccMemTable::default();
            for index in 0..96u64 {
                insert(&mut table, &index.to_be_bytes(), b"old", index + 1)?;
            }
            let snapshot = SequenceNumber::new(96)?;
            let sources = table
                .entry_cursors(
                    &OwnedRange::all(),
                    reverse,
                    Some(Arc::clone(&governor.iterators)),
                    true,
                )?
                .into_iter()
                .enumerate()
                .collect();
            let mut scan = crate::iterator::DbIterator::new_direction(
                sources,
                Some(snapshot),
                OwnedRange::all(),
                None,
                reverse,
            )?;
            let first = scan
                .next()
                .transpose()?
                .ok_or_else(|| Error::corruption("scan test", "missing first row"))?;
            // The first advance fills a window. Writers must still acquire the
            // layer lock and older snapshots must not observe their new values.
            let key = 48u64.to_be_bytes();
            insert(&mut table, &key, b"new", 97)?;
            let mut deletion = WriteBatch::new();
            deletion.delete(3u64.to_be_bytes())?;
            let prepared = table.prepare(
                SequenceNumber::new(98)?,
                &deletion,
                &Limits::default(),
                1024 * 1024,
            )?;
            table.apply(prepared)?;
            assert_eq!(
                table.get_at_exclusive(&key, Some(snapshot))?,
                MemLookup::Value(b"old".to_vec())
            );
            assert_eq!(
                table.get_at_exclusive(&key, Some(SequenceNumber::new(98)?))?,
                MemLookup::Value(b"new".to_vec())
            );
            let view = table.read_view()?;
            assert_eq!(
                view.get_at_ref(
                    &3u64.to_be_bytes(),
                    Some(SequenceNumber::new(98)?),
                    &mut Vec::new(),
                ),
                Some(None)
            );
            drop(view);
            let mut actual = vec![first];
            actual.extend(scan.collect::<Result<Vec<_>>>()?);
            let mut expected = (0..96u64)
                .map(|key| (key.to_be_bytes().to_vec(), b"old".to_vec()))
                .collect::<Vec<_>>();
            if reverse {
                expected.reverse();
            }
            assert_eq!(actual, expected);
            assert_eq!(governor.stats()?.iterators.used, 0);
            let mut cursor = table
                .entry_cursors(
                    &OwnedRange::all(),
                    reverse,
                    Some(Arc::clone(&governor.iterators)),
                    true,
                )?
                .remove(0);
            cursor.advance()?;
            assert!(cursor.resident_entries() > 1);
            assert!(governor.stats()?.iterators.used <= SCAN_WINDOW_BYTES);
            drop(cursor);
            assert_eq!(governor.stats()?.iterators.used, 0);
        }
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

        let cursors = table.entry_cursors(&OwnedRange::all(), false, None, true)?;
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

        let cursors = table.entry_cursors(&OwnedRange::all(), false, None, true)?;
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
            .entry_cursors(&OwnedRange::all(), false, None, true)?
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
            .entry_cursors(&range, true, None, true)?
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
                .entry_cursors(&range, reverse, Some(Arc::clone(&governor.iterators)), true)?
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
    fn direct_owned_scan_matches_heap_reference_across_versions() -> Result<()> {
        use crate::entry_cursor::VecEntryCursor;
        let mut table = MvccMemTable::default();
        let limits = Limits::default();
        for (index, key, value) in [
            (1, b"a", Some(b"old")),
            (2, b"b", Some(b"bee")),
            (3, b"a", None),
            (4, b"a", Some(b"new")),
            (5, b"c", Some(b"cee")),
            (6, b"b", None),
        ] {
            let mut batch = WriteBatch::new();
            if let Some(value) = value {
                batch.put(key, value)?;
            } else {
                batch.delete(key)?;
            }
            table.apply(table.prepare(SequenceNumber::new(index)?, &batch, &limits, 4096)?)?;
        }
        let reference = table.table_entries()?;
        let ranges = [
            OwnedRange::all(),
            OwnedRange::from_range(&(
                Bound::Excluded(b"a".to_vec()),
                Bound::Included(b"c".to_vec()),
            ))?,
            OwnedRange::from_range(&(
                Bound::Included(b"b".to_vec()),
                Bound::Excluded(b"b".to_vec()),
            ))?,
        ];
        for reverse in [false, true] {
            for seq in 1..=6 {
                let snapshot = Some(SequenceNumber::new(seq)?);
                for range in &ranges {
                    for limit in [None, Some(0), Some(1), Some(2)] {
                        let actual = crate::iterator::DbIterator::new_direction(
                            table
                                .entry_cursors(range, reverse, None, limit.is_none())?
                                .into_iter()
                                .enumerate()
                                .collect(),
                            snapshot,
                            range.clone(),
                            limit,
                            reverse,
                        )?
                        .collect::<Result<Vec<_>>>()?;
                        let mut ordered = reference.clone();
                        if reverse {
                            ordered.reverse();
                        }
                        let expected = crate::iterator::DbIterator::new_direction(
                            vec![(0, Box::new(VecEntryCursor::new(ordered)))],
                            snapshot,
                            range.clone(),
                            limit,
                            reverse,
                        )?
                        .collect::<Result<Vec<_>>>()?;
                        assert_eq!(actual, expected);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn direct_scan_releases_budget_on_required_entry_failure() -> Result<()> {
        use crate::{ResourceGovernor, ResourceLimits};
        let governor = ResourceGovernor::new(ResourceLimits {
            iterator_bytes: 1024,
            ..Default::default()
        })?;
        let mut table = MvccMemTable::default();
        insert(&mut table, b"a", b"small", 1)?;
        insert(&mut table, b"b", &[7; 4096], 2)?;
        let range = OwnedRange::all();
        let mut iterator = crate::iterator::DbIterator::new_direction(
            table
                .entry_cursors(&range, false, Some(Arc::clone(&governor.iterators)), true)?
                .into_iter()
                .enumerate()
                .collect(),
            Some(SequenceNumber::new(2)?),
            range,
            None,
            false,
        )?;
        assert!(matches!(
            iterator.next(),
            Some(Err(Error::ResourceLimit { .. }))
        ));
        assert!(iterator.next().is_none());
        let stats = governor.stats()?.iterators;
        assert_eq!(stats.used, 0);
        assert_eq!(stats.rejected, 1);
        Ok(())
    }

    #[test]
    fn batch_probe_reuses_allocation_and_preserves_visibility() -> Result<()> {
        let mut table = MvccMemTable::default();
        insert(&mut table, b"long-key", b"old", 1)?;
        insert(&mut table, b"short", b"value", 2)?;
        insert(&mut table, b"long-key", b"new", 3)?;
        let view = table.read_view()?;
        let mut scratch = Vec::with_capacity(16);
        let pointer = scratch.as_ptr();
        for (key, sequence, expected) in [
            (b"long-key".as_slice(), 1, Some(b"old".as_slice())),
            (b"short".as_slice(), 2, Some(b"value".as_slice())),
            (b"long-key".as_slice(), 3, Some(b"new".as_slice())),
            (b"absent".as_slice(), 3, None),
        ] {
            let actual = view
                .get_at_ref(key, Some(SequenceNumber::new(sequence)?), &mut scratch)
                .flatten();
            assert_eq!(actual, expected);
            assert_eq!(scratch.as_ptr(), pointer);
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
            let prepared =
                table.prepare(SequenceNumber::new(sequence)?, &batch, &limits, 1024 * 1024)?;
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
                            .entry_cursors(&range, reverse, None, true)?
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
