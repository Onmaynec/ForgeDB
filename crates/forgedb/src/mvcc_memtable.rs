use std::collections::BTreeMap;
use std::sync::Arc;

use crate::resources::{Budget, Lease, reserve};

use forgedb_core::{
    BatchOperation, ColumnFamilyId, Error, InternalKey, Limits, Result, SequenceNumber, ValueType,
    WriteBatch,
};
use forgedb_sstable::TableEntry;

const ENTRY_OVERHEAD_BYTES: usize = 72;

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
#[derive(Debug, Default)]
pub(crate) struct MvccMemTable {
    entries: BTreeMap<InternalKey, Vec<u8>>,
    // Whole batches only. Layers share one WAL and a single governor lease.
    frozen: Vec<BTreeMap<InternalKey, Vec<u8>>>,
    layer_bytes: usize,
    max_frozen: usize,
    memory_usage: usize,
    budget: Option<Arc<Budget>>,
    charge: Option<Lease>,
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

    fn tables(&self) -> impl Iterator<Item = &BTreeMap<InternalKey, Vec<u8>>> {
        std::iter::once(&self.entries).chain(self.frozen.iter().rev())
    }

    fn lookup(
        &self,
        user_key: &[u8],
        snapshot: SequenceNumber,
    ) -> Option<(&InternalKey, &Vec<u8>)> {
        if self.is_empty() {
            return None;
        }
        let bound = lookup_bound(user_key, snapshot)?;
        self.tables().find_map(|table| {
            table
                .range(&bound..)
                .next()
                .filter(|(k, _)| k.user_key() == user_key)
        })
    }

    pub(crate) fn get_at(&self, user_key: &[u8], snapshot: Option<SequenceNumber>) -> MemLookup {
        match self.get_at_ref(user_key, snapshot) {
            None => MemLookup::Missing,
            Some(None) => MemLookup::Tombstone,
            Some(Some(value)) => MemLookup::Value(value.to_vec()),
        }
    }

    pub(crate) fn get_at_ref(
        &self,
        user_key: &[u8],
        snapshot: Option<SequenceNumber>,
    ) -> Option<Option<&[u8]>> {
        let (key, value) = self.lookup(user_key, snapshot?)?;
        Some(match key.value_type() {
            ValueType::Deletion => None,
            ValueType::Value => Some(value.as_slice()),
        })
    }

    /// B-tree seek instead of visiting every preceding user key.
    pub(crate) fn latest_sequence(&self, user_key: &[u8]) -> Option<SequenceNumber> {
        self.lookup(user_key, SequenceNumber::new(u64::MAX).ok()?)
            .map(|(key, _)| key.sequence())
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

    pub(crate) fn apply(&mut self, prepared: PreparedBatch) {
        for entry in prepared.changes {
            self.entries.insert(entry.internal_key, entry.value);
        }
        self.memory_usage = prepared.memory_usage;
        if self.frozen.len() < self.max_frozen
            && self.memory_usage >= self.layer_bytes.saturating_mul(self.frozen.len() + 1)
        {
            self.frozen.push(std::mem::take(&mut self.entries));
        }
        if let Some(charge) = prepared.charge {
            if let Some(existing) = &mut self.charge {
                existing.absorb(charge);
            } else {
                self.charge = Some(charge);
            }
        }
    }

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.frozen.is_empty()
    }

    #[must_use]
    pub(crate) fn memory_usage(&self) -> usize {
        self.memory_usage
    }

    fn entries_in_range<'a>(
        &'a self,
        range: &'a crate::iterator::OwnedRange,
        snapshot: Option<SequenceNumber>,
    ) -> impl Iterator<Item = (&'a InternalKey, &'a Vec<u8>)> {
        use std::ops::Bound;
        let (lower, upper) = range.pruning_bounds();
        let lower = lower.and_then(|key| lookup_bound(key, SequenceNumber::new(u64::MAX).ok()?));
        let upper = upper.and_then(|key| {
            InternalKey::new(
                ColumnFamilyId::DEFAULT,
                key,
                SequenceNumber::FIRST,
                ValueType::Deletion,
                &Limits {
                    max_key_size: key.len(),
                    ..Limits::default()
                },
            )
            .ok()
        });
        self.tables()
            .flat_map(move |table| {
                table.range((
                    lower.as_ref().map_or(Bound::Unbounded, Bound::Included),
                    upper.as_ref().map_or(Bound::Unbounded, Bound::Included),
                ))
            })
            .filter(move |(key, _)| {
                range.contains(key.user_key()) && snapshot.is_some_and(|seq| key.sequence() <= seq)
            })
    }

    pub(crate) fn changed_in_range(
        &self,
        range: &crate::iterator::OwnedRange,
        after: Option<SequenceNumber>,
    ) -> bool {
        let threshold = after.map_or(0, SequenceNumber::get);
        self.entries_in_range(range, SequenceNumber::new(u64::MAX).ok())
            .any(|(key, _)| key.sequence().get() > threshold)
    }

    pub(crate) fn range_charge(
        &self,
        range: &crate::iterator::OwnedRange,
        snapshot: Option<SequenceNumber>,
    ) -> usize {
        self.entries_in_range(range, snapshot)
            .fold(0, |sum, (key, value)| {
                sum.saturating_add(entry_charge(key.user_key().len(), value.len()))
            })
    }

    pub(crate) fn range_entries(
        &self,
        range: &crate::iterator::OwnedRange,
        snapshot: Option<SequenceNumber>,
    ) -> Vec<TableEntry> {
        if self.is_empty() {
            return Vec::new();
        }
        // Only the newest visible mutation of a key is needed for this
        // snapshot. Preserve tombstones, which hide older SST entries.
        let mut previous: Option<&[u8]> = None;
        let mut entries: Vec<_> = self
            .entries_in_range(range, snapshot)
            .filter(|(key, _)| previous.replace(key.user_key()) != Some(key.user_key()))
            .map(|(key, value)| TableEntry {
                internal_key: key.clone(),
                value: value.clone(),
            })
            .collect();
        if !self.frozen.is_empty() {
            entries.sort_unstable_by(|a, b| a.internal_key.cmp(&b.internal_key));
            entries.dedup_by(|a, b| a.internal_key.user_key() == b.internal_key.user_key());
        }
        entries
    }

    pub(crate) fn table_entries(&self) -> Vec<TableEntry> {
        let mut entries: Vec<_> = self
            .tables()
            .flatten()
            .map(|(internal_key, value)| TableEntry {
                internal_key: internal_key.clone(),
                value: value.clone(),
            })
            .collect();
        if !self.frozen.is_empty() {
            entries.sort_unstable_by(|a, b| a.internal_key.cmp(&b.internal_key));
        }
        entries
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

    #[test]
    fn snapshot_reads_older_version() -> Result<()> {
        let limits = Limits::default();
        let mut table = MvccMemTable::default();

        let mut first = WriteBatch::new();
        first.put(b"key", b"old")?;
        let prepared = table.prepare(SequenceNumber::FIRST, &first, &limits, 4096)?;
        table.apply(prepared);

        let mut second = WriteBatch::new();
        second.put(b"key", b"new")?;
        let prepared = table.prepare(SequenceNumber::new(2)?, &second, &limits, 4096)?;
        table.apply(prepared);

        assert_eq!(
            table.get_at(b"key", Some(SequenceNumber::FIRST)),
            MemLookup::Value(b"old".to_vec())
        );
        assert_eq!(
            table.get_at(b"key", Some(SequenceNumber::new(2)?)),
            MemLookup::Value(b"new".to_vec())
        );
        assert_eq!(table.latest_sequence(b"key"), Some(SequenceNumber::new(2)?));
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
        table.apply(prepared);
        assert_eq!(
            table.get_at(b"key", Some(SequenceNumber::FIRST)),
            MemLookup::Value(b"value".to_vec())
        );
        assert_eq!(
            table.get_at(b"key", Some(SequenceNumber::new(2)?)),
            MemLookup::Tombstone
        );
        assert_eq!(table.latest_sequence(b"key"), Some(SequenceNumber::new(2)?));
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
}
