//! Native interval plane: one identity-bound WAL record followed by an atomic
//! immutable range-table checkpoint. Point WAL/SST layouts remain unchanged.
use super::*;
use forgedb_core::{ColumnFamilyId, RangeTombstone, RangeTombstoneBlock, extend_crc32c};
use forgedb_fs::{StorageIdentity, WritableFile, replace_storage_identity};
use std::io::{Read, Write};

const SST_MAGIC: &[u8; 8] = b"FRANGES1";
const WAL_MAGIC: &[u8; 8] = b"FRANGEW1";
const HEADER: usize = 56;
const MAX_PAYLOAD: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct RangeVersion {
    pub(crate) block: RangeTombstoneBlock,
    pub(crate) frontier: Option<SequenceNumber>,
    // Balanced interval tree: each node stores the entry with the maximum
    // exclusive end among its descendants. Starts remain canonically sorted.
    end_tree: Vec<usize>,
    leaf_base: usize,
    _lease: Option<Lease>,
}

impl RangeVersion {
    pub(crate) fn covering_sequence(
        &self,
        key: &[u8],
        snapshot: SequenceNumber,
    ) -> Option<SequenceNumber> {
        let entries = self.block.entries();
        let limit = entries.partition_point(|entry| entry.start() <= key);
        fn search(
            version: &RangeVersion,
            node: usize,
            left: usize,
            right: usize,
            limit: usize,
            key: &[u8],
            snapshot: SequenceNumber,
        ) -> Option<SequenceNumber> {
            let entries = version.block.entries();
            if left >= limit
                || version.end_tree[node] == usize::MAX
                || entries[version.end_tree[node]].end() <= key
            {
                return None;
            }
            if right - left == 1 {
                let entry = &entries[left];
                return (entry.sequence() <= snapshot).then_some(entry.sequence());
            }
            let mid = left + (right - left) / 2;
            search(version, node * 2, left, mid, limit, key, snapshot).max(search(
                version,
                node * 2 + 1,
                mid,
                right,
                limit,
                key,
                snapshot,
            ))
        }
        search(self, 1, 0, self.leaf_base, limit, key, snapshot)
    }

    pub(crate) fn covers_table(
        &self,
        meta: &forgedb_sstable::TableMeta,
        snapshot: SequenceNumber,
    ) -> bool {
        self.block
            .entries()
            .iter()
            .take_while(|entry| entry.start() <= meta.smallest_user_key.as_slice())
            .any(|entry| {
                entry.sequence() <= snapshot
                    && entry.sequence() >= meta.largest_sequence
                    && entry.end() > meta.largest_user_key.as_slice()
            })
    }

    pub(crate) fn hides_point(
        &self,
        key: &[u8],
        sequence: SequenceNumber,
        snapshot: SequenceNumber,
    ) -> bool {
        self.covering_sequence(key, snapshot)
            .is_some_and(|floor| floor >= sequence)
    }
}

#[derive(Debug)]
pub(super) struct RangeState {
    pub(super) generation: DatabaseId,
    pub(super) version: Arc<RangeVersion>,
}

impl RangeState {
    pub(super) fn sst_name(&self) -> String {
        format!("RANGE-SST-{}.bin", self.generation)
    }
    pub(super) fn wal_name(&self) -> String {
        format!("RANGE-WAL-{}.bin", self.generation)
    }
}

fn corrupt(reason: &str) -> Error {
    Error::corruption("native ranges", reason)
}

fn field<const N: usize>(data: &[u8], offset: usize) -> Result<[u8; N]> {
    data.get(offset..offset + N)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| corrupt("truncated range file"))
}

fn reserve_version(
    fs: &ManagedFs,
    block: RangeTombstoneBlock,
    frontier: Option<SequenceNumber>,
) -> Result<Arc<RangeVersion>> {
    let bytes = block.entries().iter().fold(64usize, |sum, entry| {
        sum.saturating_add(80)
            .saturating_add(entry.start().len())
            .saturating_add(entry.end().len())
    });
    let entries = block.entries();
    let leaf_base = entries.len().max(1).next_power_of_two();
    let tree_len = 2 * leaf_base;
    let lease = reserve(
        fs.0.as_ref().map(|r| &r.metadata),
        bytes.saturating_add(tree_len * std::mem::size_of::<usize>()),
    )?;
    let mut end_tree = vec![usize::MAX; tree_len];
    for index in 0..entries.len() {
        end_tree[leaf_base + index] = index;
    }
    for node in (1..leaf_base).rev() {
        let a = end_tree[node * 2];
        let b = end_tree[node * 2 + 1];
        end_tree[node] = if a == usize::MAX {
            b
        } else if b == usize::MAX || entries[a].end() >= entries[b].end() {
            a
        } else {
            b
        };
    }
    Ok(Arc::new(RangeVersion {
        block,
        frontier,
        end_tree,
        leaf_base,
        _lease: lease,
    }))
}

fn encode(
    magic: &[u8; 8],
    identity: DatabaseId,
    generation: DatabaseId,
    block: &RangeTombstoneBlock,
    frontier: Option<SequenceNumber>,
    limits: &Limits,
) -> Result<Vec<u8>> {
    let payload = block.encode(limits)?;
    let len = u32::try_from(payload.len()).map_err(|_| corrupt("range payload length overflow"))?;
    let mut bytes = Vec::with_capacity(HEADER + payload.len());
    bytes.extend(magic);
    bytes.extend(identity.as_bytes());
    bytes.extend(generation.as_bytes());
    bytes.extend(frontier.map_or(0, SequenceNumber::get).to_le_bytes());
    bytes.extend(len.to_le_bytes());
    bytes.extend([0u8; 4]);
    bytes.extend(payload);
    let crc = !extend_crc32c(extend_crc32c(u32::MAX, &bytes[..52]), &bytes[HEADER..]);
    bytes[52..56].copy_from_slice(&crc.to_le_bytes());
    Ok(bytes)
}

fn read_file(
    fs: &ManagedFs,
    path: &Path,
    magic: &[u8; 8],
    identity: DatabaseId,
    generation: DatabaseId,
    limits: &Limits,
) -> Result<(RangeTombstoneBlock, Option<SequenceNumber>)> {
    let bound = HEADER + limits.max_batch_size.min(MAX_PAYLOAD);
    let mut bytes = Vec::new();
    fs.open_sequential(path)?
        .take(bound as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| Error::io("read_range_file", Some(path.to_owned()), source))?;
    if bytes.len() < HEADER
        || bytes.len() > bound
        || &bytes[..8] != magic
        || &bytes[8..24] != identity.as_bytes()
        || &bytes[24..40] != generation.as_bytes()
        || u32::from_le_bytes(field(&bytes, 48)?) as usize != bytes.len() - HEADER
        || u32::from_le_bytes(field(&bytes, 52)?)
            != !extend_crc32c(extend_crc32c(u32::MAX, &bytes[..52]), &bytes[HEADER..])
    {
        return Err(corrupt(
            "range file header, length, identity or checksum mismatch",
        ));
    }
    let frontier = match u64::from_le_bytes(field(&bytes, 40)?) {
        0 => None,
        n => Some(SequenceNumber::new(n)?),
    };
    let block = RangeTombstoneBlock::decode(&bytes[HEADER..], ColumnFamilyId::DEFAULT, limits)?;
    if block
        .entries()
        .iter()
        .any(|entry| frontier.is_none_or(|seq| entry.sequence() > seq))
    {
        return Err(corrupt("range entry exceeds frontier"));
    }
    Ok((block, frontier))
}

fn publish(fs: &ManagedFs, directory: &Path, name: &str, bytes: &[u8], new: bool) -> Result<()> {
    let stage = directory.join(format!("RANGE-stage-{}.tmp", DatabaseId::random()));
    let mut file = fs.create_new_writable(&stage)?;
    file.write_all(bytes)
        .map_err(|source| Error::io("write_range_file", Some(stage.clone()), source))?;
    file.sync_all()
        .map_err(|source| Error::io("sync_range_file", Some(stage.clone()), source))?;
    drop(file);
    if new {
        fs.publish_new(&stage, &directory.join(name))?;
    } else {
        fs.rename_atomic(&stage, &directory.join(name))?;
    }
    fs.sync_directory(directory)
}

fn checkpoint(
    fs: &ManagedFs,
    directory: &Path,
    identity: DatabaseId,
    ranges: &RangeState,
    limits: &Limits,
    new: bool,
) -> Result<()> {
    let bytes = encode(
        SST_MAGIC,
        identity,
        ranges.generation,
        &ranges.version.block,
        ranges.version.frontier,
        limits,
    )?;
    publish(fs, directory, &ranges.sst_name(), &bytes, new)
}

pub(super) fn wal_exists(directory: &Path, name: &str) -> Result<bool> {
    match std::fs::symlink_metadata(directory.join(name)) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => Ok(true),
        Ok(_) => Err(corrupt("range WAL is not a regular file")),
        Err(source) if source.kind() == ErrorKind::NotFound => Ok(false),
        Err(source) => Err(Error::io(
            "range_wal_stat",
            Some(directory.join(name)),
            source,
        )),
    }
}

pub(super) fn load_ranges(
    fs: &ManagedFs,
    directory: &Path,
    identity: DatabaseId,
    generation: DatabaseId,
    limits: &Limits,
    read_only: bool,
) -> Result<RangeState> {
    let sst_name = format!("RANGE-SST-{generation}.bin");
    if !wal_exists(directory, &sst_name)? {
        return Err(corrupt("range SST missing"));
    }
    let (mut block, mut frontier) = read_file(
        fs,
        &directory.join(sst_name),
        SST_MAGIC,
        identity,
        generation,
        limits,
    )?;
    let wal_name = format!("RANGE-WAL-{generation}.bin");
    let has_wal = wal_exists(directory, &wal_name)?;
    if has_wal {
        let (wal, end) = read_file(
            fs,
            &directory.join(&wal_name),
            WAL_MAGIC,
            identity,
            generation,
            limits,
        )?;
        let [entry] = wal.entries() else {
            return Err(corrupt("range WAL must contain exactly one interval"));
        };
        if end != Some(entry.sequence()) {
            return Err(corrupt("range WAL frontier mismatch"));
        }
        if end > frontier {
            let mut entries = block.entries().to_vec();
            entries.push(entry.clone());
            block = RangeTombstoneBlock::new(ColumnFamilyId::DEFAULT, entries, limits)?;
            frontier = end;
        } else if end != frontier || !block.entries().contains(entry) {
            return Err(corrupt("range WAL conflicts with checkpoint"));
        }
    }
    let state = RangeState {
        generation,
        version: reserve_version(fs, block, frontier)?,
    };
    if has_wal && !read_only {
        checkpoint(fs, directory, identity, &state, limits, false)?;
        fs.remove_file(&directory.join(wal_name))?;
        fs.sync_directory(directory)?;
    }
    Ok(state)
}

impl StreamingDatabase {
    /// Persist one half-open native interval without enumerating point keys.
    /// Always Sync. First use activates the feature identity; older binaries
    /// fail closed. Logical archives are the downgrade/migration path.
    pub fn delete_range_native(
        &self,
        start: impl AsRef<[u8]>,
        end: impl AsRef<[u8]>,
        options: WriteOptions,
    ) -> Result<()> {
        self.delete_range_checked(start.as_ref(), end.as_ref(), None, options)
    }

    /// Optimistic range mutation at a snapshot. Rejects any newer point or
    /// range event in the requested span, including invisible tombstones/ABA.
    pub fn delete_range_native_if_snapshot(
        &self,
        start: impl AsRef<[u8]>,
        end: impl AsRef<[u8]>,
        snapshot: &Snapshot,
        options: WriteOptions,
    ) -> Result<()> {
        self.delete_range_checked(start.as_ref(), end.as_ref(), Some(snapshot), options)
    }

    fn delete_range_checked(
        &self,
        start: &[u8],
        end: &[u8],
        snapshot: Option<&Snapshot>,
        options: WriteOptions,
    ) -> Result<()> {
        if options.durability() != Durability::Sync {
            return Err(Error::invalid_argument(
                "durability",
                "native range deletion requires Sync",
            ));
        }
        let _gate = self.lock_write_gate()?;
        self.inner.ensure_open()?;
        if self.inner.options.read_only {
            return Err(Error::ReadOnly);
        }
        let limits = self.inner.options.limits()?;
        let fs = &self.inner.filesystem;
        let mut state = self.inner.lock_state()?;
        ensure_writer_healthy(&state)?;
        if state.pitr.is_some() {
            return Err(Error::invalid_argument(
                "pitr",
                "native ranges are not supported by PITR V2",
            ));
        }
        let seq = state.next_sequence;
        let next = seq.checked_next()?;
        limits.validate_key(start)?;
        limits.validate_key(end)?;
        let entry = RangeTombstone::new(start.to_vec(), end.to_vec(), seq, &limits)?;
        if let Some(snapshot) = snapshot {
            if !snapshot.belongs_to(self.identity(), self.inner.handle_id) {
                return Err(Error::invalid_argument(
                    "snapshot",
                    "snapshot belongs to another open handle",
                ));
            }
            if state.last_sequence != snapshot.sequence() {
                let range =
                    crate::iterator::OwnedRange::from_range(&(start.to_vec()..end.to_vec()))?;
                let horizon = snapshot.sequence();
                let mut changed = state.mutable.changed_in_range(&range, horizon)?;
                if !changed && let Some(pending) = &state.pending_flush {
                    changed = pending.memtable.changed_in_range(&range, horizon)?;
                }
                if changed
                    || state.ranges.as_ref().is_some_and(|ranges| {
                        ranges.version.block.entries().iter().any(|entry| {
                            entry.sequence().get() > horizon.map_or(0, SequenceNumber::get)
                                && entry.overlaps(start, end)
                        })
                    })
                    || state.version.changed_in_range(
                        &range,
                        horizon,
                        &limits,
                        self.identity(),
                        self.inner.options.max_compaction_bytes,
                    )?
                {
                    return Err(Error::Conflict { keys: Vec::new() });
                }
            }
        }
        let prior = state
            .ranges
            .as_ref()
            .map_or(&[][..], |r| r.version.block.entries());
        let count = prior.len().saturating_add(1);
        let bytes = prior
            .iter()
            .chain(std::iter::once(&entry))
            .fold(28usize, |sum, entry| {
                sum.saturating_add(16)
                    .saturating_add(entry.start().len())
                    .saturating_add(entry.end().len())
            });
        for (resource, observed, limit) in [
            (
                "range_tombstone_count",
                count,
                limits.max_batch_operations.min(100_000),
            ),
            (
                "range_tombstone_bytes",
                bytes,
                limits.max_batch_size.min(MAX_PAYLOAD),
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
        let mut entries = state
            .ranges
            .as_ref()
            .map_or_else(Vec::new, |ranges| ranges.version.block.entries().to_vec());
        entries.push(entry.clone());
        let block = RangeTombstoneBlock::new(ColumnFamilyId::DEFAULT, entries, &limits)?;
        let version = reserve_version(fs, block, Some(seq))?;
        let generation = state
            .ranges
            .as_ref()
            .map_or_else(DatabaseId::random, |ranges| ranges.generation);
        let new_ranges = RangeState {
            generation,
            version,
        };
        let wal_block = RangeTombstoneBlock::new(ColumnFamilyId::DEFAULT, vec![entry], &limits)?;
        let wal = encode(
            WAL_MAGIC,
            self.identity(),
            generation,
            &wal_block,
            Some(seq),
            &limits,
        )?;
        // Preflight old DisableWal/NoSync point history via normal sequence
        // monotonicity. Native tombstones need no point WAL frame.
        if let Some(point_wal) = &state.wal {
            point_wal.sync()?;
        }
        let result: Result<()> = (|| {
            if state.ranges.is_none() {
                let empty = RangeState {
                    generation,
                    version: reserve_version(
                        fs,
                        RangeTombstoneBlock::new(ColumnFamilyId::DEFAULT, Vec::new(), &limits)?,
                        None,
                    )?,
                };
                checkpoint(fs, self.path(), self.identity(), &empty, &limits, true)?;
                let previous = StorageIdentity {
                    database: self.identity(),
                    catalog_transaction: None,
                    range_generation: None,
                };
                replace_storage_identity(
                    fs,
                    self.path(),
                    previous,
                    StorageIdentity {
                        range_generation: Some(generation),
                        ..previous
                    },
                )?;
            }
            publish(fs, self.path(), &new_ranges.wal_name(), &wal, true)?;
            checkpoint(
                fs,
                self.path(),
                self.identity(),
                &new_ranges,
                &limits,
                false,
            )?;
            fs.remove_file(&self.path().join(new_ranges.wal_name()))?;
            fs.sync_directory(self.path())?;
            Ok(())
        })();
        if let Err(error) = result {
            self.inner.recovery_required.store(true, Ordering::SeqCst);
            return Err(error);
        }
        state.ranges = Some(new_ranges);
        state.last_sequence = Some(seq);
        state.next_sequence = next;
        state.maintenance_stats.committed_payload_bytes = state
            .maintenance_stats
            .committed_payload_bytes
            .saturating_add(wal.len() as u64);
        Ok(())
    }
}

impl StreamingDatabase {
    /// Compact covered point versions and retire only intervals whose covered
    /// history is absent from every authoritative live point table. Returns
    /// the number retired. Active snapshots conservatively defer reclamation.
    pub fn compact_native_ranges(&self) -> Result<usize> {
        use crate::entry_cursor::EntryCursor;
        use crate::sst_entry_cursor::SstEntryCursor;
        self.inner.ensure_open()?;
        if self.inner.options.read_only {
            return Err(Error::ReadOnly);
        }
        self.compact_range(None, None)?;
        let _gate = self.lock_write_gate()?;
        let _maintenance = self
            .background
            .as_ref()
            .map(|owner| owner.lock_maintenance())
            .transpose()?;
        self.flush_barrier()?;
        self.inner.compact_native_bottom()?;
        let mut state = self.inner.lock_state()?;
        ensure_writer_healthy(&state)?;
        if state.flush_in_progress
            || state.pending_flush.is_some()
            || !state.mutable.is_empty()
            || self.inner.snapshots.oldest_active_horizon()?.is_some()
        {
            return Ok(0);
        }
        let Some(old) = &state.ranges else {
            return Ok(0);
        };
        let limits = self.inner.options.limits()?;
        let entries = old.version.block.entries();
        if entries.is_empty() {
            return Ok(0);
        }
        let mut keep = vec![false; entries.len()];
        let tables = state
            .version
            .files_in_read_order()?
            .into_iter()
            .filter(|table| {
                let meta = table.metadata();
                entries.iter().any(|entry| {
                    entry.sequence() >= meta.smallest_sequence
                        && entry.start() <= meta.largest_user_key.as_slice()
                        && entry.end() > meta.smallest_user_key.as_slice()
                })
            })
            .collect::<Vec<_>>();
        // Bound each cursor and total proof I/O. If the full proof is too
        // expensive, retain the intervals rather than guessing.
        let input = tables.iter().fold(0u64, |sum, table| {
            sum.saturating_add(table.metadata().file_size)
        });
        if input > self.inner.options.max_compaction_bytes {
            return Ok(0);
        }
        for table in tables {
            let mut cursor = SstEntryCursor::open_pooled(
                table.path(),
                self.identity(),
                table.metadata(),
                &limits,
                self.inner.options.max_compaction_bytes,
                true,
                state.version.handle_pool(),
                &self.inner.filesystem,
            )?;
            while let Some(point) = cursor.current() {
                let key = point.internal_key.user_key();
                let sequence = point.internal_key.sequence();
                for (i, entry) in entries
                    .iter()
                    .enumerate()
                    .take_while(|(_, entry)| entry.start() <= key)
                {
                    if entry.sequence() >= sequence && entry.covers(key) {
                        keep[i] = true;
                    }
                }
                cursor.advance()?;
            }
        }
        let retired = keep.iter().filter(|&&keep| !keep).count();
        if retired == 0 {
            return Ok(0);
        }
        let block = RangeTombstoneBlock::new(
            ColumnFamilyId::DEFAULT,
            entries
                .iter()
                .zip(keep)
                .filter_map(|(entry, keep)| keep.then_some(entry.clone()))
                .collect(),
            &limits,
        )?;
        let ranges = RangeState {
            generation: old.generation,
            version: reserve_version(&self.inner.filesystem, block, old.version.frontier)?,
        };
        if let Err(error) = checkpoint(
            &self.inner.filesystem,
            self.path(),
            self.identity(),
            &ranges,
            &limits,
            false,
        ) {
            self.inner.recovery_required.store(true, Ordering::SeqCst);
            return Err(error);
        }
        state.ranges = Some(ranges);
        Ok(retired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fault::{Action, Faults, Op};

    #[test]
    fn native_range_crash_boundaries() -> Result<()> {
        const PATH: &str = "FORGEDB_TEST_RANGE_CRASH_PATH";
        const CASE: &str = "FORGEDB_TEST_RANGE_CRASH_CASE";
        if let Some(path) = std::env::var_os(PATH) {
            let case = std::env::var(CASE).map_err(|_| corrupt("missing crash case"))?;
            let faults = Arc::new(Faults::default());
            let db = StreamingDatabase::open_with_managed_fs(
                PathBuf::from(path),
                Options::default(),
                ManagedFs(None, Some(faults.clone())),
            )?;
            let (op, prefix, skip) = match case.as_str() {
                "empty-sst" => (Op::Rename, "RANGE-SST-", 0),
                "identity" => (Op::Rename, "IDENTITY", 0),
                "wal" => (Op::Rename, "RANGE-WAL-", 0),
                "checkpoint" => (Op::Rename, "RANGE-SST-", 1),
                "retire-wal" => (Op::Remove, "RANGE-WAL-", 0),
                "manifest" => (Op::Sync, "MANIFEST-", 0),
                _ => return Err(corrupt("unknown crash case")),
            };
            faults.arm(op, prefix, skip, Action::ExitAfter);
            if case == "manifest" {
                db.compact_native_ranges()?;
            } else {
                db.delete_range_native(b"a", b"z", WriteOptions::sync())?;
            }
            return Err(corrupt("fault not reached"));
        }
        for (case, committed) in [
            ("empty-sst", false),
            ("identity", false),
            ("wal", true),
            ("checkpoint", true),
            ("retire-wal", true),
            ("manifest", true),
        ] {
            let path = std::env::temp_dir().join(format!(
                "forgedb-range-crash-{case}-{}",
                DatabaseId::random()
            ));
            let db = StreamingDatabase::open(&path, Options::default())?;
            db.put(b"key", b"value", WriteOptions::sync())?;
            db.flush()?;
            if case == "manifest" {
                db.delete_range_native(b"a", b"z", WriteOptions::sync())?;
            }
            db.close()?;
            drop(db);
            let exe =
                std::env::current_exe().map_err(|source| Error::io("test_exe", None, source))?;
            let status = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "database::native_ranges::tests::native_range_crash_boundaries",
                ])
                .env(PATH, &path)
                .env(CASE, case)
                .status()
                .map_err(|source| Error::io("test_child", None, source))?;
            assert_eq!(status.code(), Some(91), "{case}");
            let expected = (!committed).then(|| b"value".to_vec());
            // Read-only replay must not modify the pending WAL.
            let db = StreamingDatabase::open(
                &path,
                Options {
                    read_only: true,
                    create_if_missing: false,
                    ..Options::default()
                },
            )?;
            assert_eq!(db.get(b"key")?, expected, "{case}");
            db.close()?;
            drop(db);
            for _ in 0..2 {
                let db = StreamingDatabase::open(&path, Options::default())?;
                assert_eq!(db.get(b"key")?, expected, "{case}");
                db.close()?;
            }
            std::fs::remove_dir_all(&path)
                .map_err(|source| Error::io("test_cleanup", Some(path), source))?;
        }
        Ok(())
    }
}
