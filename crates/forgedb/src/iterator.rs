use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::ops::{Bound, RangeBounds};
use std::sync::Arc;

use crate::managed_fs::ManagedLock;
use crate::resources::Lease;
use forgedb_core::{Error, InternalKey, Result, SequenceNumber, ValueType};
use forgedb_sstable::{TableEntry, TableMeta};

use crate::entry_cursor::{EntryCursor, VecEntryCursor};
use crate::version_set::VersionSet;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RangePosition {
    Before,
    Inside,
    After,
}

/// Owned границы одного forward range scan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OwnedRange {
    start: Bound<Vec<u8>>,
    end: Bound<Vec<u8>>,
}

impl OwnedRange {
    pub(crate) fn from_range<R>(range: &R) -> Result<Self>
    where
        R: RangeBounds<Vec<u8>>,
    {
        let start = match range.start_bound() {
            Bound::Included(value) => Bound::Included(value.clone()),
            Bound::Excluded(value) => Bound::Excluded(value.clone()),
            Bound::Unbounded => Bound::Unbounded,
        };
        let end = match range.end_bound() {
            Bound::Included(value) => Bound::Included(value.clone()),
            Bound::Excluded(value) => Bound::Excluded(value.clone()),
            Bound::Unbounded => Bound::Unbounded,
        };
        let owned = Self { start, end };
        owned.validate()?;
        Ok(owned)
    }

    pub(crate) fn all() -> Self {
        Self {
            start: Bound::Unbounded,
            end: Bound::Unbounded,
        }
    }

    pub(crate) fn user_bounds(&self) -> (Bound<&[u8]>, Bound<&[u8]>) {
        (
            self.start.as_ref().map(Vec::as_slice),
            self.end.as_ref().map(Vec::as_slice),
        )
    }

    pub(crate) fn bound_bytes(&self) -> usize {
        let (start, end) = self.pruning_bounds();
        start
            .map_or(0, <[u8]>::len)
            .saturating_add(end.map_or(0, <[u8]>::len))
    }

    pub(crate) fn is_past_end(&self, key: &[u8]) -> bool {
        self.position(key) == RangePosition::After
    }

    pub(crate) fn contains(&self, key: &[u8]) -> bool {
        self.position(key) == RangePosition::Inside
    }

    fn position(&self, key: &[u8]) -> RangePosition {
        let before_start = match &self.start {
            Bound::Included(start) => key < start.as_slice(),
            Bound::Excluded(start) => key <= start.as_slice(),
            Bound::Unbounded => false,
        };
        if before_start {
            return RangePosition::Before;
        }
        let after_end = match &self.end {
            Bound::Included(end) => key > end.as_slice(),
            Bound::Excluded(end) => key >= end.as_slice(),
            Bound::Unbounded => false,
        };
        if after_end {
            RangePosition::After
        } else {
            RangePosition::Inside
        }
    }

    /// Консервативные границы для binary SST range planning.
    /// Excluded bounds обрабатываются точным overlaps() после pruning;
    /// здесь можно взять лишнюю пограничную таблицу, но не пропустить нужную.
    pub(crate) fn pruning_bounds(&self) -> (Option<&[u8]>, Option<&[u8]>) {
        let start = match &self.start {
            Bound::Included(key) | Bound::Excluded(key) => Some(key.as_slice()),
            Bound::Unbounded => None,
        };
        let end = match &self.end {
            Bound::Included(key) | Bound::Excluded(key) => Some(key.as_slice()),
            Bound::Unbounded => None,
        };
        (start, end)
    }

    pub(crate) fn overlaps(&self, metadata: &TableMeta) -> bool {
        let ends_before_start = match &self.start {
            Bound::Included(start) => metadata.largest_user_key.as_slice() < start.as_slice(),
            Bound::Excluded(start) => metadata.largest_user_key.as_slice() <= start.as_slice(),
            Bound::Unbounded => false,
        };
        let starts_after_end = match &self.end {
            Bound::Included(end) => metadata.smallest_user_key.as_slice() > end.as_slice(),
            Bound::Excluded(end) => metadata.smallest_user_key.as_slice() >= end.as_slice(),
            Bound::Unbounded => false,
        };
        !ends_before_start && !starts_after_end
    }

    fn validate(&self) -> Result<()> {
        let start = match &self.start {
            Bound::Included(value) | Bound::Excluded(value) => Some(value),
            Bound::Unbounded => None,
        };
        let end = match &self.end {
            Bound::Included(value) | Bound::Excluded(value) => Some(value),
            Bound::Unbounded => None,
        };
        if start.zip(end).is_some_and(|(start, end)| start > end) {
            return Err(Error::invalid_argument(
                "range",
                "start bound больше end bound",
            ));
        }
        Ok(())
    }
}

/// Binary prefix bounds shared by database and transactional scans.
pub(crate) fn prefix_range(prefix: &[u8]) -> (Bound<Vec<u8>>, Bound<Vec<u8>>) {
    let mut upper = prefix.to_vec();
    let end = if let Some(index) = upper.iter().rposition(|byte| *byte != u8::MAX) {
        upper[index] += 1;
        upper.truncate(index + 1);
        Bound::Excluded(upper)
    } else {
        Bound::Unbounded
    };
    (Bound::Included(prefix.to_vec()), end)
}

#[derive(Debug)]
struct SourceCursor {
    cursor: Box<dyn EntryCursor>,
    priority: usize,
    previous: Option<InternalKey>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HeapItem {
    key: InternalKey,
    source_index: usize,
    priority: usize,
    reverse: bool,
}

impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.reverse
            .cmp(&other.reverse)
            .then_with(|| {
                if self.reverse {
                    self.key.cmp(&other.key)
                } else {
                    other.key.cmp(&self.key)
                }
            })
            .then_with(|| other.priority.cmp(&self.priority))
            .then_with(|| other.source_index.cmp(&self.source_index))
    }
}

impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Forward user-key iterator, объединяющий sorted MVCC cursors через binary heap.
#[derive(Debug)]
pub struct DbIterator {
    sources: Vec<SourceCursor>,
    heap: BinaryHeap<HeapItem>,
    direct: bool,
    snapshot: Option<SequenceNumber>,
    range: OwnedRange,
    limit: Option<usize>,
    emitted: usize,
    failed: bool,
    reverse: bool,
    // Пинним поколение файлов для Windows-safe lifetime SST cursors.
    version_lease: Option<Arc<VersionSet>>,
    lock_lease: Option<Arc<ManagedLock>>,
    memory_lease: Option<Lease>,
    range_version: Option<Arc<crate::database::native_ranges::RangeVersion>>,
}

impl DbIterator {
    pub(crate) fn new(
        sources: Vec<(usize, Vec<TableEntry>)>,
        snapshot: Option<SequenceNumber>,
        range: OwnedRange,
        limit: Option<usize>,
    ) -> Result<Self> {
        let cursors = sources
            .into_iter()
            .map(|(priority, entries)| {
                (
                    priority,
                    Box::new(VecEntryCursor::new(entries)) as Box<dyn EntryCursor>,
                )
            })
            .collect();
        Self::new_cursors(cursors, snapshot, range, limit)
    }

    pub(crate) fn new_cursors(
        sources: Vec<(usize, Box<dyn EntryCursor>)>,
        snapshot: Option<SequenceNumber>,
        range: OwnedRange,
        limit: Option<usize>,
    ) -> Result<Self> {
        Self::new_direction(sources, snapshot, range, limit, false)
    }

    pub(crate) fn new_direction(
        sources: Vec<(usize, Box<dyn EntryCursor>)>,
        snapshot: Option<SequenceNumber>,
        range: OwnedRange,
        limit: Option<usize>,
        reverse: bool,
    ) -> Result<Self> {
        if limit == Some(0) {
            return Ok(Self::empty(snapshot, limit));
        }
        let direct = sources.len() == 1 && sources[0].1.supports_owned_advance();
        let mut iterator = Self {
            sources: sources
                .into_iter()
                .map(|(priority, cursor)| SourceCursor {
                    cursor,
                    priority,
                    previous: None,
                })
                .collect(),
            heap: BinaryHeap::new(),
            direct,
            snapshot,
            range,
            limit,
            emitted: 0,
            failed: false,
            reverse,
            version_lease: None,
            lock_lease: None,
            memory_lease: None,
            range_version: None,
        };
        if !direct {
            for source_index in 0..iterator.sources.len() {
                iterator.queue_current(source_index)?;
            }
        }
        Ok(iterator)
    }

    pub(crate) fn empty(snapshot: Option<SequenceNumber>, limit: Option<usize>) -> Self {
        Self {
            sources: Vec::new(),
            heap: BinaryHeap::new(),
            direct: false,
            snapshot,
            range: OwnedRange::all(),
            limit,
            emitted: 0,
            failed: false,
            reverse: false,
            version_lease: None,
            lock_lease: None,
            memory_lease: None,
            range_version: None,
        }
    }

    pub(crate) fn with_leases(mut self, version: Arc<VersionSet>, lock: Arc<ManagedLock>) -> Self {
        if self.has_current() {
            self.version_lease = Some(version);
            self.lock_lease = Some(lock);
        } else {
            self.release_leases();
        }
        self
    }

    pub(crate) fn with_memory_lease(mut self, lease: Option<Lease>) -> Self {
        if self.has_current() {
            self.memory_lease = lease;
        }
        self
    }

    pub(crate) fn with_range_version(
        mut self,
        ranges: Option<Arc<crate::database::native_ranges::RangeVersion>>,
    ) -> Self {
        if self.has_current() {
            self.range_version = ranges;
        }
        self
    }

    fn hidden_by_range(
        &self,
        key: &[u8],
        sequence: SequenceNumber,
        snapshot: SequenceNumber,
    ) -> bool {
        self.range_version
            .as_ref()
            .is_some_and(|ranges| ranges.hides_point(key, sequence, snapshot))
    }

    fn has_current(&self) -> bool {
        if self.direct {
            self.sources
                .first()
                .is_some_and(|source| source.cursor.current().is_some())
        } else {
            !self.heap.is_empty()
        }
    }

    fn release_leases(&mut self) {
        self.sources.clear();
        self.heap.clear();
        self.version_lease.take();
        self.lock_lease.take();
        self.memory_lease.take();
        self.range_version.take();
    }

    fn queue_current(&mut self, source_index: usize) -> Result<()> {
        loop {
            let (position, key, priority) = {
                let source =
                    self.sources
                        .get(source_index)
                        .ok_or_else(|| Error::InternalInvariant {
                            invariant: "I-MERGE-SOURCE-INDEX",
                            reason: "source index выходит за границы".to_owned(),
                        })?;
                let Some(entry) = source.cursor.current() else {
                    return Ok(());
                };
                (
                    self.range.position(entry.internal_key.user_key()),
                    entry.internal_key.clone(),
                    source.priority,
                )
            };
            let position = if self.reverse {
                match position {
                    RangePosition::Before => RangePosition::After,
                    RangePosition::After => RangePosition::Before,
                    RangePosition::Inside => RangePosition::Inside,
                }
            } else {
                position
            };
            match position {
                RangePosition::Before => {
                    self.advance_source(source_index, key, false)?;
                }
                RangePosition::Inside => {
                    self.heap.push(HeapItem {
                        key,
                        source_index,
                        priority,
                        reverse: self.reverse,
                    });
                    return Ok(());
                }
                RangePosition::After => return Ok(()),
            }
        }
    }

    fn advance_source(
        &mut self,
        source_index: usize,
        current_key: InternalKey,
        retain: bool,
    ) -> Result<Option<TableEntry>> {
        let source =
            self.sources
                .get_mut(source_index)
                .ok_or_else(|| Error::InternalInvariant {
                    invariant: "I-MERGE-SOURCE-INDEX",
                    reason: "source index выходит за границы".to_owned(),
                })?;
        if source.previous.as_ref().is_some_and(|previous| {
            if self.reverse {
                previous <= &current_key
            } else {
                previous >= &current_key
            }
        }) {
            return Err(Error::corruption(
                "merge iterator source",
                "source internal keys не строго возрастают",
            ));
        }
        let entry = source
            .cursor
            .current_mut()
            .ok_or_else(|| Error::InternalInvariant {
                invariant: "I-MERGE-SOURCE-POSITION",
                reason: "нет текущей записи".to_owned(),
            })?;
        if entry.internal_key != current_key {
            return Err(Error::InternalInvariant {
                invariant: "I-MERGE-HEAP-KEY",
                reason: "heap key не совпадает с source cursor".to_owned(),
            });
        }
        // Recycle the previous sort key as a placeholder for the exhausted slot.
        let old = source.previous.replace(current_key);
        let visible_entry = retain.then(|| TableEntry {
            internal_key: match old {
                Some(key) => std::mem::replace(&mut entry.internal_key, key),
                None => entry.internal_key.clone(),
            },
            value: std::mem::take(&mut entry.value),
        });
        let consumed = source
            .previous
            .as_ref()
            .ok_or_else(|| Error::InternalInvariant {
                invariant: "I-MERGE-SOURCE-BOOKMARK",
                reason: "consumed source key missing".to_owned(),
            })?;
        source.cursor.advance_with_key(consumed)?;
        Ok(visible_entry)
    }

    fn consume_item(&mut self, item: HeapItem, retain_value: bool) -> Result<Option<TableEntry>> {
        let visible_entry = self.advance_source(item.source_index, item.key, retain_value)?;
        self.queue_current(item.source_index)?;
        Ok(visible_entry)
    }
}

impl DbIterator {
    fn take_direct(&mut self) -> Result<TableEntry> {
        let source = self
            .sources
            .first_mut()
            .ok_or_else(|| Error::InternalInvariant {
                invariant: "I-DIRECT-SOURCE",
                reason: "missing direct cursor".to_owned(),
            })?;
        let entry = source.cursor.take_owned_and_advance()?;
        // The merge compares each consumed key to its previous key. Here the
        // owned key is still available, so validate the next key immediately.
        if source.cursor.current().is_some_and(|next| {
            if self.reverse {
                next.internal_key >= entry.internal_key
            } else {
                next.internal_key <= entry.internal_key
            }
        }) {
            return Err(Error::corruption(
                "direct iterator source",
                "source internal keys out of order",
            ));
        }
        Ok(entry)
    }

    fn next_direct(&mut self, snapshot: SequenceNumber) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        loop {
            let Some(current) = self
                .sources
                .first()
                .and_then(|source| source.cursor.current())
            else {
                return Ok(None);
            };
            let position = self.range.position(current.internal_key.user_key());
            if position != RangePosition::Inside {
                let before = if self.reverse {
                    position == RangePosition::After
                } else {
                    position == RangePosition::Before
                };
                if before {
                    self.take_direct()?;
                    continue;
                }
                return Ok(None);
            }
            let first = self.take_direct()?;
            let mut visible = (first.internal_key.sequence() <= snapshot).then_some((
                first.internal_key.value_type(),
                first.internal_key.sequence(),
                first.value,
            ));
            let key = first.internal_key.into_user_key();
            while self
                .sources
                .first()
                .and_then(|source| source.cursor.current())
                .is_some_and(|entry| entry.internal_key.user_key() == key.as_slice())
            {
                let entry = self.take_direct()?;
                // Strict internal ordering places newest versions first in
                // forward and last in reverse scans (including type ordering).
                if entry.internal_key.sequence() <= snapshot && (visible.is_none() || self.reverse)
                {
                    visible = Some((
                        entry.internal_key.value_type(),
                        entry.internal_key.sequence(),
                        entry.value,
                    ));
                }
            }
            if let Some((ValueType::Value, sequence, value)) = visible {
                if self.hidden_by_range(&key, sequence, snapshot) {
                    continue;
                }
                self.emitted = self.emitted.checked_add(1).ok_or(Error::ResourceLimit {
                    resource: "scan_result_count",
                    limit: u64::MAX,
                    observed: u64::MAX,
                })?;
                return Ok(Some((key, value)));
            }
        }
    }

    fn next_entry(&mut self) -> Option<Result<(Vec<u8>, Vec<u8>)>> {
        if self.failed || self.limit.is_some_and(|limit| self.emitted >= limit) {
            return None;
        }
        let snapshot = self.snapshot?;
        if self.direct {
            return match self.next_direct(snapshot) {
                Ok(row) => row.map(Ok),
                Err(error) => {
                    self.failed = true;
                    Some(Err(error))
                }
            };
        }

        loop {
            let first = self.heap.pop()?;
            let mut visible: Option<TableEntry> = None;
            let first_visible = first.key.sequence() <= snapshot;
            // A visible entry already owns this user key. Only an invisible
            // first version needs a separate anchor while searching for an older
            // visible version; avoid allocating a third key for ordinary rows.
            let invisible_anchor = (!first_visible).then(|| first.key.user_key().to_vec());
            match self.consume_item(first, first_visible) {
                Ok(Some(entry)) => visible = Some(entry),
                Ok(None) => {}
                Err(error) => {
                    self.failed = true;
                    return Some(Err(error));
                }
            }

            while self.heap.peek().is_some_and(|item| {
                let anchor = visible
                    .as_ref()
                    .map(|entry| entry.internal_key.user_key())
                    .or(invisible_anchor.as_deref());
                anchor == Some(item.key.user_key())
            }) {
                let Some(item) = self.heap.pop() else {
                    self.failed = true;
                    return Some(Err(Error::InternalInvariant {
                        invariant: "I-MERGE-HEAP-PEEK-POP",
                        reason: "heap изменился между peek и pop".to_owned(),
                    }));
                };
                let retain_value = item.key.sequence() <= snapshot
                    && visible
                        .as_ref()
                        .is_none_or(|current| self.reverse && item.key < current.internal_key);
                match self.consume_item(item, retain_value) {
                    Ok(Some(entry)) => visible = Some(entry),
                    Ok(None) => {}
                    Err(error) => {
                        self.failed = true;
                        return Some(Err(error));
                    }
                }
            }

            let Some(entry) = visible else {
                continue;
            };
            if self.hidden_by_range(
                entry.internal_key.user_key(),
                entry.internal_key.sequence(),
                snapshot,
            ) {
                continue;
            }
            match entry.internal_key.value_type() {
                ValueType::Deletion => continue,
                ValueType::Value => {
                    self.emitted = match self.emitted.checked_add(1) {
                        Some(value) => value,
                        None => {
                            self.failed = true;
                            return Some(Err(Error::ResourceLimit {
                                resource: "scan_result_count",
                                limit: u64::MAX,
                                observed: u64::MAX,
                            }));
                        }
                    };
                    return Some(Ok((entry.internal_key.into_user_key(), entry.value)));
                }
            }
        }
    }
}

impl Iterator for DbIterator {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        let result = self.next_entry();
        if result.as_ref().is_none_or(Result::is_err)
            || !self.has_current()
            || self.limit.is_some_and(|limit| self.emitted >= limit)
        {
            self.release_leases();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use forgedb_core::{Limits, SequenceNumber};

    use super::*;

    fn value(key: &[u8], sequence: u64, value: &[u8]) -> Result<TableEntry> {
        TableEntry::value(
            key.to_vec(),
            SequenceNumber::new(sequence)?,
            value.to_vec(),
            &Limits::default(),
        )
    }

    fn tombstone(key: &[u8], sequence: u64) -> Result<TableEntry> {
        TableEntry::tombstone(
            key.to_vec(),
            SequenceNumber::new(sequence)?,
            &Limits::default(),
        )
    }

    #[test]
    fn merge_hides_old_versions_and_tombstones() -> Result<()> {
        let newest = vec![value(b"a", 5, b"new")?, tombstone(b"b", 4)?];
        let older = vec![
            value(b"a", 2, b"old")?,
            value(b"b", 1, b"visible-before-delete")?,
            value(b"c", 3, b"three")?,
        ];
        let iterator = DbIterator::new(
            vec![(0, newest), (1, older)],
            Some(SequenceNumber::new(5)?),
            OwnedRange::all(),
            None,
        )?;
        let rows = iterator.collect::<Result<Vec<_>>>()?;
        assert_eq!(
            rows,
            vec![
                (b"a".to_vec(), b"new".to_vec()),
                (b"c".to_vec(), b"three".to_vec())
            ]
        );
        Ok(())
    }

    #[test]
    fn snapshot_selects_older_version() -> Result<()> {
        let source = vec![value(b"key", 9, b"new")?, value(b"key", 3, b"old")?];
        let iterator = DbIterator::new(
            vec![(0, source)],
            Some(SequenceNumber::new(3)?),
            OwnedRange::all(),
            None,
        )?;
        let rows = iterator.collect::<Result<Vec<_>>>()?;
        assert_eq!(rows, vec![(b"key".to_vec(), b"old".to_vec())]);
        Ok(())
    }

    #[test]
    fn range_filtering_is_incremental() -> Result<()> {
        let source = vec![
            value(b"a", 1, b"one")?,
            value(b"b", 2, b"two")?,
            value(b"c", 3, b"three")?,
        ];
        let range = OwnedRange::from_range(&(b"b".to_vec()..b"c".to_vec()))?;
        let iterator = DbIterator::new(
            vec![(0, source)],
            Some(SequenceNumber::new(3)?),
            range,
            None,
        )?;
        let rows = iterator.collect::<Result<Vec<_>>>()?;
        assert_eq!(rows, vec![(b"b".to_vec(), b"two".to_vec())]);
        Ok(())
    }

    #[test]
    fn invalid_source_order_is_reported_during_iteration() -> Result<()> {
        let source = vec![value(b"b", 2, b"two")?, value(b"a", 1, b"one")?];
        let iterator = DbIterator::new(
            vec![(0, source)],
            Some(SequenceNumber::new(2)?),
            OwnedRange::all(),
            None,
        )?;
        assert!(iterator.collect::<Result<Vec<_>>>().is_err());
        Ok(())
    }
}
