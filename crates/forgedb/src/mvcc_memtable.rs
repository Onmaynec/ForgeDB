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

    pub(crate) fn get_at(&self, user_key: &[u8], snapshot: Option<SequenceNumber>) -> MemLookup {
        let Some(snapshot) = snapshot else {
            return MemLookup::Missing;
        };
        let Some(bound) = lookup_bound(user_key, snapshot) else {
            return MemLookup::Missing;
        };
        match self.entries.range(bound..).next() {
            Some((key, value)) if key.user_key() == user_key => match key.value_type() {
                ValueType::Deletion => MemLookup::Tombstone,
                ValueType::Value => MemLookup::Value(value.clone()),
            },
            _ => MemLookup::Missing,
        }
    }

    /// B-tree seek instead of visiting every preceding user key.
    pub(crate) fn latest_sequence(&self, user_key: &[u8]) -> Option<SequenceNumber> {
        let bound = lookup_bound(user_key, SequenceNumber::new(u64::MAX).ok()?)?;
        self.entries
            .range(bound..)
            .next()
            .filter(|(key, _)| key.user_key() == user_key)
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

        let mut changes = Vec::with_capacity(batch.len());
        let mut projected = self.memory_usage;
        for (index, operation) in batch.operations().iter().enumerate() {
            let offset = u64::try_from(index).map_err(|_| Error::ResourceLimit {
                resource: "sequence_range",
                limit: u64::MAX,
                observed: u64::MAX,
            })?;
            let sequence = sequence_start.checked_add(offset)?;
            let entry = match operation {
                BatchOperation::Put { key, value, .. } => {
                    TableEntry::value(key.clone(), sequence, value.clone(), limits)?
                }
                BatchOperation::Delete { key, .. } => {
                    TableEntry::tombstone(key.clone(), sequence, limits)?
                }
            };
            projected = projected
                .checked_add(entry_size(&entry)?)
                .ok_or(Error::ResourceLimit {
                    resource: "memtable_memory",
                    limit: u64::try_from(memory_limit).unwrap_or(u64::MAX),
                    observed: u64::MAX,
                })?;
            if projected > memory_limit {
                return Err(Error::ResourceLimit {
                    resource: "memtable_memory",
                    limit: u64::try_from(memory_limit).unwrap_or(u64::MAX),
                    observed: u64::try_from(projected).unwrap_or(u64::MAX),
                });
            }
            changes.push(entry);
        }

        Ok(PreparedBatch {
            changes,
            memory_usage: projected,
            charge: reserve(self.budget.as_ref(), projected - self.memory_usage)?,
        })
    }

    pub(crate) fn apply(&mut self, prepared: PreparedBatch) {
        for entry in prepared.changes {
            self.entries.insert(entry.internal_key, entry.value);
        }
        self.memory_usage = prepared.memory_usage;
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
        self.entries.is_empty()
    }

    #[must_use]
    pub(crate) fn memory_usage(&self) -> usize {
        self.memory_usage
    }

    pub(crate) fn table_entries(&self) -> Vec<TableEntry> {
        self.entries
            .iter()
            .map(|(internal_key, value)| TableEntry {
                internal_key: internal_key.clone(),
                value: value.clone(),
            })
            .collect()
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

fn entry_size(entry: &TableEntry) -> Result<usize> {
    entry
        .internal_key
        .user_key()
        .len()
        .checked_add(entry.value.len())
        .and_then(|size| size.checked_add(ENTRY_OVERHEAD_BYTES))
        .and_then(|size| size.checked_add(std::mem::size_of::<InternalKey>()))
        .ok_or(Error::ResourceLimit {
            resource: "memtable_entry_size",
            limit: u64::MAX,
            observed: u64::MAX,
        })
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
