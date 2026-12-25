use crate::managed_fs::{ManagedFile, ManagedFs};
use crate::resources::{Budget, Lease, reserve};
use forgedb_fs::FileSystem;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::entry_cursor::EntryCursor;
use forgedb_core::{DatabaseId, Error, InternalKey, Limits, Result, SequenceNumber};
use forgedb_sstable::{TableEntry, TableHandlePool, TableMeta, TableReader};

/// Ленивый cursor SSTable V1: в памяти находятся index и только один data block.
#[derive(Debug)]
pub(crate) struct SstEntryCursor {
    path: PathBuf,
    file: Option<ManagedFile>,
    budget: Option<Arc<Budget>>,
    _index_lease: Option<Lease>,
    block_lease: Option<Lease>,
    index_bytes: usize,
    block_bytes: usize,
    pool: Option<Arc<TableHandlePool>>,
    database_id: DatabaseId,
    metadata: TableMeta,
    limits: Limits,
    verify_checksums: bool,
    format_version: u16,
    blocks: Vec<forgedb_sstable::ScanBlock>,
    full_scan: bool,
    next_block: usize,
    // The decoded block owns its entries. Moving a row out avoids a second
    // key allocation and the merge heap when this is the only scan source.
    block_entries: std::vec::IntoIter<TableEntry>,
    previous_block_last: Option<InternalKey>,
    entries_seen: u64,
    first_user_key: Option<Vec<u8>>,
    last_user_key: Option<Vec<u8>>,
    smallest_sequence: Option<SequenceNumber>,
    largest_sequence: Option<SequenceNumber>,
    reverse: bool,
    prefetch: bool,
    prefetched: Vec<Vec<u8>>,
    prefetch_lease: Option<Lease>,
    #[cfg(test)]
    blocks_loaded: usize,
    #[cfg(test)]
    max_resident_entries: usize,
}

impl SstEntryCursor {
    #[cfg(test)]
    pub(crate) fn open(
        path: &Path,
        expected_database_id: DatabaseId,
        metadata: &TableMeta,
        limits: &Limits,
        max_file_size: u64,
        verify_checksums: bool,
    ) -> Result<Self> {
        Self::open_managed(
            path,
            expected_database_id,
            metadata,
            limits,
            max_file_size,
            verify_checksums,
            &ManagedFs::default(),
            false,
            false,
            (None, None),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_managed(
        path: &Path,
        expected_database_id: DatabaseId,
        metadata: &TableMeta,
        limits: &Limits,
        max_file_size: u64,
        verify_checksums: bool,
        filesystem: &ManagedFs,
        reverse: bool,
        prefetch: bool,
        bounds: (Option<&[u8]>, Option<&[u8]>),
    ) -> Result<Self> {
        Self::open_cursor(
            path,
            expected_database_id,
            metadata,
            limits,
            max_file_size,
            verify_checksums,
            filesystem,
            reverse,
            prefetch,
            bounds,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn open_cursor(
        path: &Path,
        expected_database_id: DatabaseId,
        metadata: &TableMeta,
        limits: &Limits,
        max_file_size: u64,
        verify_checksums: bool,
        filesystem: &ManagedFs,
        reverse: bool,
        prefetch: bool,
        bounds: (Option<&[u8]>, Option<&[u8]>),
        pool: Option<Arc<TableHandlePool>>,
        validated_reader: Option<&TableReader>,
    ) -> Result<Self> {
        // For ordinary scans the immutable VersionSet already pins a validated
        // reader/index. Deep verification and compaction reopen metadata.
        let (mut blocks, full_scan, format_version) = {
            let fresh;
            let reader = if let Some(reader) = validated_reader {
                reader
            } else {
                let directory = path
                    .parent()
                    .ok_or_else(|| Error::invalid_argument("sst_path", "missing parent"))?;
                fresh = TableReader::open(
                    filesystem,
                    directory,
                    expected_database_id,
                    metadata,
                    limits,
                    max_file_size,
                )?;
                &fresh
            };
            let (blocks, full_scan) = reader.scan_blocks(bounds.0, bounds.1);
            (blocks, full_scan, reader.format_version())
        };
        if reverse {
            blocks.reverse();
        }
        // Public pooled cursors obtain even the first block from the shared pool.
        let file = if pool.is_none() {
            Some(filesystem.open_random_access(path)?)
        } else {
            None
        };
        let budget = filesystem.0.as_ref().map(|r| Arc::clone(&r.iterators));
        let index_bytes = blocks
            .capacity()
            .saturating_mul(std::mem::size_of::<forgedb_sstable::ScanBlock>())
            .saturating_add(
                blocks
                    .iter()
                    .map(|b| b.separator.user_key().len())
                    .fold(0, usize::saturating_add),
            )
            .saturating_add(std::mem::size_of::<Self>())
            .saturating_add(metadata.smallest_user_key.len())
            .saturating_add(metadata.largest_user_key.len());
        let index_lease = reserve(budget.as_ref(), index_bytes)?;
        let mut cursor = Self {
            path: path.to_path_buf(),
            file,
            budget,
            _index_lease: index_lease,
            block_lease: None,
            index_bytes,
            block_bytes: 0,
            pool,
            database_id: expected_database_id,
            metadata: metadata.clone(),
            limits: *limits,
            verify_checksums,
            format_version,
            blocks,
            full_scan,
            next_block: 0,
            block_entries: Vec::new().into_iter(),
            previous_block_last: None,
            entries_seen: 0,
            first_user_key: None,
            last_user_key: None,
            smallest_sequence: None,
            largest_sequence: None,
            reverse,
            prefetch,
            prefetched: Vec::new(),
            prefetch_lease: None,
            #[cfg(test)]
            blocks_loaded: 0,
            #[cfg(test)]
            max_resident_entries: 0,
        };
        cursor.load_next_block()?;
        Ok(cursor)
    }

    /// Для опубликованных VersionSet файлов cursor не оставляет выделенный
    /// File на весь срок жизни iterator. Init по-прежнему валидирует SST
    /// header/index/footer/properties и первый data block, затем закрывает FD.
    /// Следующие data blocks читаются через тот же пул, что и point reads.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_pooled(
        path: &Path,
        expected_database_id: DatabaseId,
        metadata: &TableMeta,
        limits: &Limits,
        max_file_size: u64,
        verify_checksums: bool,
        pool: Arc<TableHandlePool>,
        filesystem: &ManagedFs,
    ) -> Result<Self> {
        Self::open_pooled_direction(
            path,
            expected_database_id,
            metadata,
            limits,
            max_file_size,
            verify_checksums,
            pool,
            filesystem,
            false,
            false,
            (None, None),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_pooled_direction(
        path: &Path,
        expected_database_id: DatabaseId,
        metadata: &TableMeta,
        limits: &Limits,
        max_file_size: u64,
        verify_checksums: bool,
        pool: Arc<TableHandlePool>,
        filesystem: &ManagedFs,
        reverse: bool,
        prefetch: bool,
        bounds: (Option<&[u8]>, Option<&[u8]>),
        validated_reader: Option<&TableReader>,
    ) -> Result<Self> {
        Self::open_cursor(
            path,
            expected_database_id,
            metadata,
            limits,
            max_file_size,
            verify_checksums,
            filesystem,
            reverse,
            prefetch,
            bounds,
            Some(pool),
            validated_reader,
        )
    }

    /// Approximate retained cursor/index bytes, cached at block boundaries.
    pub(crate) fn merge_resident_bytes(&self) -> u64 {
        self.index_bytes.saturating_add(self.block_bytes) as u64
    }

    fn read_data_payload(&mut self) -> Result<Vec<u8>> {
        if let Some(bytes) = self.prefetched.pop() {
            if self.prefetched.is_empty() {
                self.prefetch_lease = None;
            }
            return check_block(
                &self.path,
                bytes,
                "SSTable data block",
                self.verify_checksums,
                self.format_version,
            );
        }
        let current = self.next_block - 1;
        let handle = &self.blocks[current];
        // Promote long sequential runs from 1 to 2, 4 and 8 adjacent
        // encoded blocks. Reverse reads also issue one ascending file read.
        let window = if !self.prefetch {
            1
        } else {
            match current {
                0 => 1,
                1..=2 => 2,
                3..=6 => 4,
                _ => 8,
            }
        };
        let mut first = handle.offset;
        let mut span = handle.length;
        let mut count = 1;
        for next in self.blocks.iter().skip(self.next_block).take(window - 1) {
            let adjacent = if self.reverse {
                next.offset.checked_add(next.length) == Some(first)
            } else {
                first.checked_add(span) == Some(next.offset)
            };
            if !adjacent || span.saturating_add(next.length) > 128 * 1024 {
                break;
            }
            span += next.length;
            first = first.min(next.offset);
            count += 1;
        }
        if count > 1 {
            match reserve(self.budget.as_ref(), (span - handle.length) as usize) {
                Ok(lease) => self.prefetch_lease = lease,
                Err(_) => {
                    count = 1;
                    span = handle.length;
                    first = handle.offset;
                }
            }
        }
        let total = usize::try_from(span).map_err(|_| Error::ResourceLimit {
            resource: "sstable_block_length",
            limit: usize::MAX as u64,
            observed: span,
        })?;
        let read = |file: &mut dyn forgedb_fs::RandomAccessReader| {
            read_exact_at(file, &self.path, first, total, "read_sstable_block")
        };
        let mut bytes = if let Some(pool) = &self.pool {
            pool.with_reader(&self.path, self.database_id, &self.metadata, read)?
        } else {
            let file = self.file.as_mut().ok_or_else(|| Error::InternalInvariant {
                invariant: "I-SST-CURSOR-FILE",
                reason: "cursor не имеет ни pooled handle, ни собственного файла".into(),
            })?;
            read(file)?
        };
        // Split from the high end so each extra block is copied at most once.
        if count > 1 {
            let run = &self.blocks[current..current + count];
            if self.reverse {
                let current_bytes = bytes.split_off((handle.offset - first) as usize);
                for block in &run[1..count - 1] {
                    self.prefetched
                        .push(bytes.split_off((block.offset - first) as usize));
                }
                // Do not retain capacity charged to the current decoded block.
                bytes.shrink_to_fit();
                self.prefetched.push(bytes);
                self.prefetched.reverse();
                bytes = current_bytes;
            } else {
                for block in run[1..].iter().rev() {
                    self.prefetched
                        .push(bytes.split_off((block.offset - first) as usize));
                }
            }
        }
        check_block(
            &self.path,
            bytes,
            "SSTable data block",
            self.verify_checksums,
            self.format_version,
        )
    }

    fn load_next_block(&mut self) -> Result<()> {
        if self.next_block < self.blocks.len() {
            self.next_block = self.next_block.checked_add(1).ok_or(Error::ResourceLimit {
                resource: "sstable_cursor_block_index",
                limit: u64::MAX,
                observed: u64::MAX,
            })?;
            let payload = self.read_data_payload()?;
            let mut entries = decode_data_block(&self.path, &payload, self.limits)?;
            if entries.last().map(|entry| &entry.internal_key)
                != Some(&self.blocks[self.next_block - 1].separator)
            {
                return Err(corruption(
                    &self.path,
                    "SSTable index",
                    "separator does not match data block",
                ));
            }
            if self.reverse {
                entries.reverse();
            }
            let charge = entries.iter().fold(
                entries
                    .capacity()
                    .saturating_mul(std::mem::size_of::<TableEntry>()),
                |size, entry| {
                    size.saturating_add(entry.internal_key.user_key().len().saturating_mul(3))
                        .saturating_add(entry.value.capacity())
                },
            );
            let block_lease = reserve(self.budget.as_ref(), charge)?;
            if entries.is_empty() {
                return Err(corruption(
                    &self.path,
                    "SSTable data block",
                    "data block не содержит entries",
                ));
            }
            if self
                .previous_block_last
                .as_ref()
                .zip(entries.first())
                .is_some_and(|(previous, first)| {
                    if self.reverse {
                        previous <= &first.internal_key
                    } else {
                        previous >= &first.internal_key
                    }
                })
            {
                return Err(corruption(
                    &self.path,
                    "SSTable ordering",
                    "internal keys не строго возрастают между blocks",
                ));
            }
            self.observe_block(&entries)?;
            self.previous_block_last = entries.last().map(|entry| entry.internal_key.clone());
            self.block_entries = entries.into_iter();
            self.block_lease = block_lease;
            self.block_bytes = charge;
            #[cfg(test)]
            {
                self.blocks_loaded =
                    self.blocks_loaded
                        .checked_add(1)
                        .ok_or(Error::ResourceLimit {
                            resource: "sstable_cursor_blocks_loaded",
                            limit: u64::MAX,
                            observed: u64::MAX,
                        })?;
                self.max_resident_entries = self.max_resident_entries.max(self.block_entries.len());
            }
            return Ok(());
        }

        self.block_entries = Vec::new().into_iter();
        self.block_lease = None;
        self.block_bytes = 0;
        if self.full_scan {
            self.validate_complete_metadata()?;
        }
        Ok(())
    }

    fn observe_block(&mut self, entries: &[TableEntry]) -> Result<()> {
        let block_count = u64::try_from(entries.len()).map_err(|_| Error::ResourceLimit {
            resource: "sstable_cursor_entry_count",
            limit: u64::MAX,
            observed: u64::MAX,
        })?;
        self.entries_seen =
            self.entries_seen
                .checked_add(block_count)
                .ok_or(Error::ResourceLimit {
                    resource: "sstable_cursor_entry_count",
                    limit: self.metadata.entry_count,
                    observed: u64::MAX,
                })?;
        if self.entries_seen > self.metadata.entry_count {
            return Err(corruption(
                &self.path,
                "SSTable properties",
                "фактическое число entries превышает MANIFEST",
            ));
        }

        if self.first_user_key.is_none() {
            self.first_user_key = entries
                .first()
                .map(|entry| entry.internal_key.user_key().to_vec());
        }
        self.last_user_key = entries
            .last()
            .map(|entry| entry.internal_key.user_key().to_vec());
        for entry in entries {
            let sequence = entry.internal_key.sequence();
            if sequence < self.metadata.smallest_sequence
                || sequence > self.metadata.largest_sequence
                || !self
                    .metadata
                    .may_contain_user_key(entry.internal_key.user_key())
            {
                return Err(corruption(
                    &self.path,
                    "SSTable properties",
                    "entry outside MANIFEST bounds",
                ));
            }
            self.smallest_sequence = Some(
                self.smallest_sequence
                    .map_or(sequence, |current| current.min(sequence)),
            );
            self.largest_sequence = Some(
                self.largest_sequence
                    .map_or(sequence, |current| current.max(sequence)),
            );
        }
        Ok(())
    }

    fn validate_complete_metadata(&self) -> Result<()> {
        if self.entries_seen != self.metadata.entry_count {
            return Err(corruption(
                &self.path,
                "SSTable properties",
                "entry count не совпадает с MANIFEST",
            ));
        }
        let (first, last) = if self.reverse {
            (
                &self.metadata.largest_user_key,
                &self.metadata.smallest_user_key,
            )
        } else {
            (
                &self.metadata.smallest_user_key,
                &self.metadata.largest_user_key,
            )
        };
        if self.first_user_key.as_deref() != Some(first.as_slice())
            || self.last_user_key.as_deref() != Some(last.as_slice())
        {
            return Err(corruption(
                &self.path,
                "SSTable properties",
                "key range не совпадает с MANIFEST",
            ));
        }
        if self.smallest_sequence != Some(self.metadata.smallest_sequence)
            || self.largest_sequence != Some(self.metadata.largest_sequence)
        {
            return Err(corruption(
                &self.path,
                "SSTable properties",
                "sequence range не совпадает с MANIFEST",
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    fn blocks_loaded(&self) -> usize {
        self.blocks_loaded
    }

    #[cfg(test)]
    fn max_resident_entries(&self) -> usize {
        self.max_resident_entries
    }
}

impl EntryCursor for SstEntryCursor {
    fn current(&self) -> Option<&TableEntry> {
        self.block_entries.as_slice().first()
    }

    fn current_mut(&mut self) -> Option<&mut TableEntry> {
        self.block_entries.as_mut_slice().first_mut()
    }

    fn advance(&mut self) -> Result<()> {
        self.take_owned_and_advance().map(drop)
    }

    fn supports_owned_advance(&self) -> bool {
        true
    }

    fn take_owned_and_advance(&mut self) -> Result<TableEntry> {
        let entry = self
            .block_entries
            .next()
            .ok_or_else(|| Error::InternalInvariant {
                invariant: "I-SST-CURSOR-ADVANCE",
                reason: "attempt to advance an exhausted SST cursor".to_owned(),
            })?;
        // Block CRC, separator, metadata and strict ordering are validated
        // before any entry is exposed, including at the next block boundary.
        // Keep the existing block lease until the backing allocation is freed.
        if self.block_entries.as_slice().is_empty() {
            self.load_next_block()?;
        }
        Ok(entry)
    }
}

fn read_exact_at(
    file: &mut (impl Read + Seek + ?Sized),
    path: &Path,
    offset: u64,
    length: usize,
    operation: &'static str,
) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))
        .map_err(|source| Error::io(operation, Some(path.to_path_buf()), source))?;
    let mut bytes = vec![0_u8; length];
    file.read_exact(&mut bytes)
        .map_err(|source| Error::io(operation, Some(path.to_path_buf()), source))?;
    Ok(bytes)
}

fn check_block(
    path: &Path,
    block: Vec<u8>,
    component: &'static str,
    verify_checksums: bool,
    format_version: u16,
) -> Result<Vec<u8>> {
    forgedb_sstable::decode_checked_data_payload(block, component, verify_checksums, format_version)
        .map_err(|error| with_path(error, path))
}

fn decode_data_block(path: &Path, payload: &[u8], limits: Limits) -> Result<Vec<TableEntry>> {
    forgedb_sstable::decode_data_block(payload, &limits).map_err(|error| with_path(error, path))
}

fn with_path(error: Error, path: &Path) -> Error {
    match error {
        Error::Corruption {
            component,
            reason,
            offset,
            ..
        } => Error::Corruption {
            component,
            reason,
            offset,
            file: Some(path.to_path_buf()),
        },
        other => other,
    }
}

fn corruption(path: &Path, component: &'static str, reason: impl Into<String>) -> Error {
    Error::Corruption {
        file: Some(path.to_path_buf()),
        offset: None,
        component,
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use forgedb_fs::NativeFileSystem;
    use forgedb_sstable::{TableBuildOptions, TableBuildRequest, build_table, sst_file_name};

    use super::*;

    fn temporary_directory(name: &str) -> Result<PathBuf> {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "forgedb-sst-cursor-{name}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(path.join("TEMP"))
            .map_err(|source| Error::io("create_test_directory", Some(path.clone()), source))?;
        Ok(path)
    }

    #[test]
    fn cursor_keeps_only_one_data_block_resident() -> Result<()> {
        let directory = temporary_directory("bounded")?;
        let identity = DatabaseId::random();
        let limits = Limits::default();
        let mut entries = Vec::new();
        for index in 0..160_u64 {
            entries.push(TableEntry::value(
                format!("key-{index:04}").into_bytes(),
                SequenceNumber::new(index + 1)?,
                vec![u8::try_from(index % 251).unwrap_or(0); 256],
                &limits,
            )?);
        }
        entries.sort_by(|left, right| left.internal_key.cmp(&right.internal_key));
        let temporary_directory = directory.join("TEMP");
        let metadata = build_table(
            &NativeFileSystem,
            TableBuildRequest::new(
                &directory,
                &temporary_directory,
                identity,
                7,
                &entries,
                &limits,
                TableBuildOptions {
                    data_block_size: 1024,
                    restart_interval: 4,
                    bloom_bits_per_key: 10,
                },
            ),
        )?;
        let path = directory.join(sst_file_name(7));
        let mut cursor = SstEntryCursor::open(&path, identity, &metadata, &limits, u64::MAX, true)?;
        let mut observed = 0_usize;
        while cursor.current().is_some() {
            observed = observed.checked_add(1).ok_or(Error::ResourceLimit {
                resource: "test_observed_entries",
                limit: u64::MAX,
                observed: u64::MAX,
            })?;
            cursor.advance()?;
        }
        assert_eq!(observed, entries.len());
        assert!(cursor.blocks_loaded() > 1);
        assert!(cursor.max_resident_entries() < entries.len());
        drop(cursor);

        // Owned advance is used by single-source public scans. Validate that
        // moving entries, including at a data-block boundary, preserves the
        // exact forward and reverse order and exhausts metadata validation.
        for reverse in [false, true] {
            let mut cursor = SstEntryCursor::open_managed(
                &path,
                identity,
                &metadata,
                &limits,
                u64::MAX,
                true,
                &ManagedFs::default(),
                reverse,
                false,
                (None, None),
            )?;
            assert!(cursor.supports_owned_advance());
            for index in 0..entries.len() {
                let expected = &entries[if reverse {
                    entries.len() - 1 - index
                } else {
                    index
                }];
                let actual = cursor.take_owned_and_advance()?;
                assert_eq!(actual.internal_key, expected.internal_key);
                assert_eq!(actual.value, expected.value);
            }
            assert!(cursor.current().is_none());
            assert!(cursor.take_owned_and_advance().is_err());
            assert!(cursor.blocks_loaded() > 1);
        }
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }
}
