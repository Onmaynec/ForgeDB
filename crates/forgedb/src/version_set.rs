use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use crate::managed_fs::ManagedFs;
use crate::resources::{Lease, reserve};
use forgedb_core::{DatabaseId, Error, Limits, Result, SequenceNumber};
use forgedb_manifest::ManifestState;
use forgedb_sstable::{
    BlockCache, CacheStats, PinnedLookup, TableHandlePool, TableHandleStats, TableMeta, TableReader,
};

use crate::table_scan::TableSnapshotLookup;

#[derive(Clone, Debug)]
pub(crate) struct TableHandle {
    metadata: TableMeta,
    reader: Arc<TableReader>,
    _metadata_lease: Option<Arc<Lease>>,
}

impl TableHandle {
    #[must_use]
    pub(crate) fn metadata(&self) -> &TableMeta {
        &self.metadata
    }

    #[must_use]
    pub(crate) fn path(&self) -> &Path {
        self.reader.path()
    }

    pub(crate) fn reader(&self) -> &TableReader {
        &self.reader
    }

    pub(crate) fn reader_weak(&self) -> Weak<TableReader> {
        Arc::downgrade(&self.reader)
    }
}

/// Immutable snapshot структуры LSM. Readers удерживают `Arc<VersionSet>` без writer mutex.
#[derive(Clone, Debug)]
pub(crate) struct VersionSet {
    directory: PathBuf,
    filesystem: ManagedFs,
    levels: Vec<Vec<TableHandle>>,
    block_cache: Arc<BlockCache>,
    handle_pool: Arc<TableHandlePool>,
}

impl VersionSet {
    pub(crate) fn open(
        directory: &Path,
        identity: DatabaseId,
        manifest: &ManifestState,
        limits: &Limits,
        level_count: usize,
        max_file_size: u64,
        cache_capacities: (usize, usize),
    ) -> Result<Self> {
        Self::open_managed(
            directory,
            identity,
            manifest,
            limits,
            level_count,
            max_file_size,
            cache_capacities,
            &ManagedFs::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_managed(
        directory: &Path,
        identity: DatabaseId,
        manifest: &ManifestState,
        limits: &Limits,
        level_count: usize,
        max_file_size: u64,
        cache_capacities: (usize, usize),
        filesystem: &ManagedFs,
    ) -> Result<Self> {
        let (block_cache_size, table_cache_capacity) = cache_capacities;
        if level_count < 2 {
            return Err(Error::invalid_argument(
                "level_count",
                "VersionSet требует минимум L0 и L1",
            ));
        }
        let handle_pool = filesystem.0.as_ref().map_or_else(
            || Arc::new(TableHandlePool::new(table_cache_capacity)),
            |r| Arc::clone(&r.handle_pool),
        );
        let mut levels = (0..level_count).map(|_| Vec::new()).collect::<Vec<_>>();
        for metadata in &manifest.l0_files {
            let reader = TableReader::open(
                filesystem,
                directory,
                identity,
                metadata,
                limits,
                max_file_size,
            )?
            .with_native_pool(Arc::clone(&handle_pool))?;
            levels[0].push(TableHandle {
                metadata: metadata.clone(),
                _metadata_lease: metadata_lease(filesystem, &reader)?,
                reader: Arc::new(reader),
            });
        }
        for leveled in &manifest.level_files {
            let level = usize::try_from(leveled.level).map_err(|_| Error::ResourceLimit {
                resource: "lsm_level",
                limit: u64::try_from(level_count.saturating_sub(1)).unwrap_or(u64::MAX),
                observed: u64::from(leveled.level),
            })?;
            if level == 0 || level >= level_count {
                return Err(Error::corruption(
                    "VersionSet",
                    format!("MANIFEST содержит SSTable вне configured level_count: L{level}"),
                ));
            }
            let reader = TableReader::open(
                filesystem,
                directory,
                identity,
                &leveled.table,
                limits,
                max_file_size,
            )?
            .with_native_pool(Arc::clone(&handle_pool))?;
            levels[level].push(TableHandle {
                metadata: leveled.table.clone(),
                _metadata_lease: metadata_lease(filesystem, &reader)?,
                reader: Arc::new(reader),
            });
        }
        let version = Self {
            directory: directory.to_path_buf(),
            filesystem: filesystem.clone(),
            levels,
            block_cache: filesystem.0.as_ref().map_or_else(
                || Arc::new(BlockCache::new(block_cache_size)),
                |r| Arc::clone(&r.block_cache),
            ),
            handle_pool,
        };
        version.validate(limits)?;
        Ok(version)
    }

    pub(crate) fn with_l0(
        &self,
        metadata: TableMeta,
        reader: TableReader,
        limits: &Limits,
    ) -> Result<Self> {
        let mut next = self.clone();
        let level_zero = next.levels.get_mut(0).ok_or(Error::InternalInvariant {
            invariant: "I-VERSIONSET-L0-PRESENT",
            reason: "VersionSet не содержит L0".to_owned(),
        })?;
        level_zero.push(TableHandle {
            metadata,
            _metadata_lease: metadata_lease(&self.filesystem, &reader)?,
            reader: Arc::new(reader.with_native_pool(Arc::clone(&self.handle_pool))?),
        });
        next.validate(limits)?;
        Ok(next)
    }

    pub(crate) fn with_relocation(
        &self,
        source: usize,
        target: usize,
        file_number: u64,
        removed: &[(usize, u64)],
        limits: &Limits,
    ) -> Result<Self> {
        let mut next = self.clone();
        for (level, number) in removed {
            let files = next.levels.get_mut(*level).ok_or_else(|| {
                Error::corruption("compaction relocation", "missing retirement level")
            })?;
            let index = files
                .iter()
                .position(|file| file.metadata.file_number == *number)
                .ok_or_else(|| {
                    Error::corruption("compaction relocation", "missing retirement file")
                })?;
            files.remove(index);
        }
        let files = next
            .levels
            .get_mut(source)
            .ok_or_else(|| Error::invalid_argument("source_level", "missing level"))?;
        let index = files
            .iter()
            .position(|file| file.metadata.file_number == file_number)
            .ok_or_else(|| Error::corruption("compaction relocation", "missing live file"))?;
        let file = files.remove(index);
        let target_files = next
            .levels
            .get_mut(target)
            .ok_or_else(|| Error::invalid_argument("target_level", "missing level"))?;
        let index = target_files.partition_point(|current| {
            current.metadata.smallest_user_key < file.metadata.smallest_user_key
        });
        target_files.insert(index, file);
        next.validate(limits)?;
        Ok(next)
    }

    pub(crate) fn with_compaction(
        &self,
        deleted: &[(usize, u64)],
        added: Vec<(usize, TableMeta, TableReader)>,
        limits: &Limits,
    ) -> Result<Self> {
        let mut next = self.clone();
        for (level, file_number) in deleted {
            let files = next
                .levels
                .get_mut(*level)
                .ok_or(Error::InternalInvariant {
                    invariant: "I-COMPACTION-DELETE-LEVEL",
                    reason: format!("уровень L{level} отсутствует"),
                })?;
            let before = files.len();
            files.retain(|file| file.metadata.file_number != *file_number);
            if files.len() == before {
                return Err(Error::InternalInvariant {
                    invariant: "I-COMPACTION-DELETE-LIVE-FILE",
                    reason: format!("SST-{file_number:06} отсутствует в L{level}"),
                });
            }
        }
        for (level, metadata, reader) in added {
            if level == 0 {
                return Err(Error::InternalInvariant {
                    invariant: "I-COMPACTION-OUTPUT-LEVEL",
                    reason: "compaction output не устанавливается обратно в L0".to_owned(),
                });
            }
            let files = next.levels.get_mut(level).ok_or(Error::InternalInvariant {
                invariant: "I-COMPACTION-OUTPUT-LEVEL",
                reason: format!("уровень L{level} отсутствует"),
            })?;
            files.push(TableHandle {
                metadata,
                _metadata_lease: metadata_lease(&self.filesystem, &reader)?,
                reader: Arc::new(reader.with_native_pool(Arc::clone(&self.handle_pool))?),
            });
            files.sort_by(|left, right| {
                left.metadata
                    .smallest_user_key
                    .cmp(&right.metadata.smallest_user_key)
                    .then_with(|| left.metadata.file_number.cmp(&right.metadata.file_number))
            });
        }
        next.validate(limits)?;
        Ok(next)
    }

    pub(crate) fn get_at(
        &self,
        user_key: &[u8],
        snapshot: Option<SequenceNumber>,
        _limits: &Limits,
        _verify_checksums: bool,
        fill_cache: bool,
    ) -> Result<TableSnapshotLookup> {
        Ok(match self.pin_at(user_key, snapshot, fill_cache)? {
            PinnedLookup::Missing => TableSnapshotLookup::Missing,
            PinnedLookup::Tombstone => TableSnapshotLookup::Tombstone,
            PinnedLookup::Value(value) => TableSnapshotLookup::Value(value.as_ref().to_vec()),
        })
    }

    pub(crate) fn pin_at(
        &self,
        user_key: &[u8],
        snapshot: Option<SequenceNumber>,
        fill_cache: bool,
    ) -> Result<PinnedLookup> {
        self.pin_at_after(user_key, snapshot, None, fill_cache)
    }

    pub(crate) fn pin_at_after(
        &self,
        user_key: &[u8],
        snapshot: Option<SequenceNumber>,
        floor: Option<SequenceNumber>,
        fill_cache: bool,
    ) -> Result<PinnedLookup> {
        let Some(level_zero) = self.levels.first() else {
            return Err(Error::InternalInvariant {
                invariant: "I-VERSIONSET-L0-PRESENT",
                reason: "VersionSet не содержит L0".to_owned(),
            });
        };
        for table in level_zero.iter().rev() {
            if !table.metadata.may_contain_user_key(user_key) {
                continue;
            }
            if floor.is_some_and(|floor| table.metadata.largest_sequence <= floor) {
                continue;
            }
            let lookup = table.reader.pin_at_after(
                user_key,
                snapshot,
                floor,
                &self.block_cache,
                fill_cache,
            )?;
            if !matches!(lookup, PinnedLookup::Missing) {
                return Ok(lookup);
            }
        }
        for level in self.levels.iter().skip(1) {
            // L1+ ranges не пересекаются: binary search вместо линейного обхода уровня.
            let index = level
                .partition_point(|table| table.metadata.largest_user_key.as_slice() < user_key);
            let Some(table) = level
                .get(index)
                .filter(|table| table.metadata.may_contain_user_key(user_key))
            else {
                continue;
            };
            if floor.is_some_and(|floor| table.metadata.largest_sequence <= floor) {
                continue;
            }
            let lookup = table.reader.pin_at_after(
                user_key,
                snapshot,
                floor,
                &self.block_cache,
                fill_cache,
            )?;
            if !matches!(lookup, PinnedLookup::Missing) {
                return Ok(lookup);
            }
        }
        Ok(PinnedLookup::Missing)
    }

    /// Проверка write-write conflict использует SSTable index и Bloom filter:
    /// полная материализация всех entries таблицы больше не требуется.
    pub(crate) fn latest_sequence_after(
        &self,
        user_key: &[u8],
        after: Option<SequenceNumber>,
        _limits: &Limits,
        _verify_checksums: bool,
    ) -> Result<Option<SequenceNumber>> {
        let mut newest: Option<SequenceNumber> = None;
        let threshold = after.map(SequenceNumber::get).unwrap_or(0);
        let level_zero = self.levels.first().ok_or(Error::InternalInvariant {
            invariant: "I-VERSIONSET-L0-PRESENT",
            reason: "VersionSet не содержит L0".to_owned(),
        })?;
        // L0 ranges могут перекрываться: все релевантные таблицы проверяются.
        // Больше не читаем SST, чей largest_sequence заведомо старше уже
        // найденной версии ключа либо исходного threshold.
        for table in level_zero.iter().rev() {
            let cutoff = newest.map_or(threshold, |sequence| threshold.max(sequence.get()));
            if !table.metadata.may_contain_user_key(user_key)
                || table.metadata.largest_sequence.get() <= cutoff
            {
                continue;
            }
            if let Some(sequence) =
                table
                    .reader
                    .latest_sequence_after_cached(user_key, after, &self.block_cache)?
            {
                newest = Some(newest.map_or(sequence, |current| current.max(sequence)));
            }
        }
        // L1+ имеют непересекающиеся диапазоны (VersionSet::validate).
        // partition_point вместо полного прохода по каждому SST файла уровня.
        for level in self.levels.iter().skip(1) {
            let index = level
                .partition_point(|table| table.metadata.largest_user_key.as_slice() < user_key);
            let Some(table) = level.get(index) else {
                continue;
            };
            let cutoff = newest.map_or(threshold, |sequence| threshold.max(sequence.get()));
            if !table.metadata.may_contain_user_key(user_key)
                || table.metadata.largest_sequence.get() <= cutoff
            {
                continue;
            }
            if let Some(sequence) =
                table
                    .reader
                    .latest_sequence_after_cached(user_key, after, &self.block_cache)?
            {
                newest = Some(newest.map_or(sequence, |current| current.max(sequence)));
            }
        }
        Ok(newest)
    }

    /// Exact predicate validation over raw versions (including deletions).
    /// Read one candidate data block at a time; older tables are pruned.
    pub(crate) fn changed_in_range(
        &self,
        range: &crate::iterator::OwnedRange,
        after: Option<SequenceNumber>,
        limits: &Limits,
        identity: DatabaseId,
        max_file_size: u64,
    ) -> Result<bool> {
        use crate::entry_cursor::EntryCursor;
        let threshold = after.map_or(0, SequenceNumber::get);
        let (lower, upper) = range.pruning_bounds();
        for table in self.files_for_scan(lower, upper) {
            if table.metadata().largest_sequence.get() <= threshold
                || !range.overlaps(table.metadata())
            {
                continue;
            }
            let mut cursor = crate::sst_entry_cursor::SstEntryCursor::open_pooled_direction(
                table.path(),
                identity,
                table.metadata(),
                limits,
                max_file_size,
                true,
                self.handle_pool(),
                self.filesystem(),
                false,
                false,
                (lower, upper),
                Some(table.reader()),
            )?;
            while let Some(entry) = cursor.current() {
                let key = &entry.internal_key;
                if range.is_past_end(key.user_key()) {
                    break;
                }
                if key.sequence().get() > threshold && range.contains(key.user_key()) {
                    return Ok(true);
                }
                cursor.advance()?;
            }
        }
        Ok(false)
    }

    pub(crate) fn cache_stats(&self) -> Result<CacheStats> {
        self.block_cache.stats()
    }

    pub(crate) fn table_handle_stats(&self) -> Result<TableHandleStats> {
        self.handle_pool.stats()
    }

    /// Все поколения VersionSet и streaming cursors разделяют один SST FD budget.
    pub(crate) fn filesystem(&self) -> &ManagedFs {
        &self.filesystem
    }

    pub(crate) fn empty_generation(&self) -> Self {
        Self {
            directory: self.directory.clone(),
            filesystem: self.filesystem.clone(),
            levels: Vec::new(),
            block_cache: Arc::clone(&self.block_cache),
            handle_pool: Arc::clone(&self.handle_pool),
        }
    }

    pub(crate) fn handle_pool(&self) -> Arc<TableHandlePool> {
        Arc::clone(&self.handle_pool)
    }

    pub(crate) fn is_live_file(&self, file_number: u64) -> bool {
        self.levels
            .iter()
            .flatten()
            .any(|table| table.metadata.file_number == file_number)
    }

    pub(crate) fn evict_cached_table(&self, file_number: u64) -> Result<()> {
        // На Windows remove_file должен идти только ПОСЛЕ закрытия pooled FD.
        let path = self
            .directory
            .join(forgedb_sstable::sst_file_name(file_number));
        self.handle_pool.evict_path(&path)?;
        self.block_cache.evict_path(&path)
    }

    /// Streaming scan: L0 остаётся newest-first с проверкой каждого overlapping
    /// SST. Непересекающиеся L1+ используют binary seek по largest_user_key:
    /// O(log N + K) вместо O(N) и не создают промежуточный Vec<TableHandle>.
    ///
    /// Bounds здесь консервативные (без вида Included/Excluded): вызывающий
    /// код выполняет строгую проверку OwnedRange::overlaps для каждой SST.
    pub(crate) fn files_for_scan<'a>(
        &'a self,
        lower: Option<&'a [u8]>,
        upper: Option<&'a [u8]>,
    ) -> impl Iterator<Item = &'a TableHandle> + 'a {
        self.levels
            .first()
            .into_iter()
            .flat_map(|level| level.iter().rev())
            .chain(self.levels.iter().skip(1).flat_map(move |level| {
                let first = lower.map_or(0, |key| {
                    level.partition_point(|table| table.metadata.largest_user_key.as_slice() < key)
                });
                level[first..].iter().take_while(move |table| {
                    upper.is_none_or(|end| table.metadata.smallest_user_key.as_slice() <= end)
                })
            }))
    }

    pub(crate) fn files_in_read_order(&self) -> Result<Vec<TableHandle>> {
        let level_zero = self.levels.first().ok_or(Error::InternalInvariant {
            invariant: "I-VERSIONSET-L0-PRESENT",
            reason: "VersionSet не содержит L0".to_owned(),
        })?;
        let mut files = Vec::with_capacity(self.file_count());
        files.extend(level_zero.iter().rev().cloned());
        for level in self.levels.iter().skip(1) {
            files.extend(level.iter().cloned());
        }
        Ok(files)
    }

    pub(crate) fn level_files(&self, level: usize) -> Result<&[TableHandle]> {
        self.levels.get(level).map(Vec::as_slice).ok_or_else(|| {
            Error::invalid_argument("level", format!("уровень L{level} отсутствует"))
        })
    }

    pub(crate) fn overlapping_files(
        &self,
        level: usize,
        smallest: &[u8],
        largest: &[u8],
    ) -> Result<Vec<TableHandle>> {
        if smallest > largest {
            return Err(Error::invalid_argument(
                "compaction_range",
                "smallest key больше largest key",
            ));
        }
        Ok(self
            .level_files(level)?
            .iter()
            .filter(|table| {
                table.metadata.smallest_user_key.as_slice() <= largest
                    && smallest <= table.metadata.largest_user_key.as_slice()
            })
            .cloned()
            .collect())
    }

    pub(crate) fn level_size(&self, level: usize) -> Result<u64> {
        self.level_files(level)?
            .iter()
            .try_fold(0_u64, |sum, table| {
                sum.checked_add(table.metadata.file_size)
                    .ok_or(Error::ResourceLimit {
                        resource: "level_size",
                        limit: u64::MAX,
                        observed: u64::MAX,
                    })
            })
    }

    pub(crate) fn validate(&self, limits: &Limits) -> Result<()> {
        if self.levels.len() < 2 {
            return Err(Error::corruption(
                "VersionSet",
                "должно существовать минимум два уровня",
            ));
        }
        let mut file_numbers = BTreeSet::new();
        for (level_index, level) in self.levels.iter().enumerate() {
            let metadata = level
                .iter()
                .map(|table| table.metadata.clone())
                .collect::<Vec<_>>();
            validate_level_metadata(level_index, &metadata, limits)?;
            for file in metadata {
                if !file_numbers.insert(file.file_number) {
                    return Err(Error::corruption(
                        "VersionSet",
                        "duplicate file number между уровнями",
                    ));
                }
            }
        }
        Ok(())
    }

    #[must_use]
    pub(crate) fn file_count(&self) -> usize {
        self.levels.iter().map(Vec::len).sum()
    }

    #[must_use]
    pub(crate) fn level_count(&self) -> usize {
        self.levels.len()
    }

    #[must_use]
    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }
}

fn validate_level_metadata(level_index: usize, files: &[TableMeta], limits: &Limits) -> Result<()> {
    for file in files {
        file.validate(limits)?;
    }
    if level_index == 0 {
        if files.windows(2).any(|pair| {
            pair.first()
                .zip(pair.get(1))
                .is_some_and(|(left, right)| left.file_number >= right.file_number)
        }) {
            return Err(Error::corruption(
                "VersionSet L0",
                "L0 file numbers не строго возрастают",
            ));
        }
        return Ok(());
    }

    for pair in files.windows(2) {
        let left = pair.first().ok_or(Error::InternalInvariant {
            invariant: "I-LEVEL-WINDOW-LEFT",
            reason: "level window не содержит left file".to_owned(),
        })?;
        let right = pair.get(1).ok_or(Error::InternalInvariant {
            invariant: "I-LEVEL-WINDOW-RIGHT",
            reason: "level window не содержит right file".to_owned(),
        })?;
        if left.smallest_user_key >= right.smallest_user_key {
            return Err(Error::corruption(
                "VersionSet L1+",
                "файлы не отсортированы по smallest key",
            ));
        }
        if left.largest_user_key >= right.smallest_user_key {
            return Err(Error::corruption(
                "VersionSet L1+",
                "key ranges внутри уровня перекрываются",
            ));
        }
    }
    Ok(())
}

fn metadata_lease(filesystem: &ManagedFs, reader: &TableReader) -> Result<Option<Arc<Lease>>> {
    Ok(reserve(
        filesystem.0.as_ref().map(|r| &r.metadata),
        reader.estimated_metadata_bytes(),
    )?
    .map(Arc::new))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(number: u64, smallest: &[u8], largest: &[u8]) -> Result<TableMeta> {
        Ok(TableMeta {
            file_number: number,
            file_size: 256,
            smallest_user_key: smallest.to_vec(),
            largest_user_key: largest.to_vec(),
            smallest_sequence: SequenceNumber::FIRST,
            largest_sequence: SequenceNumber::FIRST,
            entry_count: 1,
        })
    }

    #[test]
    fn l1_rejects_overlapping_ranges() -> Result<()> {
        let files = vec![metadata(10, b"a", b"m")?, metadata(11, b"m", b"z")?];
        assert!(validate_level_metadata(1, &files, &Limits::default()).is_err());
        Ok(())
    }

    #[test]
    fn l1_accepts_strictly_disjoint_ranges() -> Result<()> {
        let files = vec![metadata(10, b"a", b"m")?, metadata(11, b"n", b"z")?];
        validate_level_metadata(1, &files, &Limits::default())
    }

    #[test]
    fn l0_requires_creation_order() -> Result<()> {
        let files = vec![metadata(20, b"a", b"z")?, metadata(19, b"a", b"z")?];
        assert!(validate_level_metadata(0, &files, &Limits::default()).is_err());
        Ok(())
    }
}
