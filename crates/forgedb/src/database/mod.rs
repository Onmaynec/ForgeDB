mod background;
mod bootstrap;
mod compaction;
pub(crate) mod coordinated;
#[cfg(test)]
mod fault_tests;
mod flush;
mod group_commit;
mod maintenance;
pub(crate) mod native_ranges;
mod sorted_import;
mod streaming;
mod write_path;

pub use background::{BackgroundOptions, BackgroundStats, BackgroundTask};
pub use group_commit::{GroupCommitOptions, GroupCommitStats, WritePipelineOptions};
pub use maintenance::MaintenanceStats;
pub use streaming::StreamingDatabase;

use std::io::ErrorKind;
use std::ops::RangeBounds;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use forgedb_core::{DatabaseId, Error, Limits, Result, SequenceNumber, WriteBatch};
use forgedb_fs::{FileSystem, IDENTITY_FILE_NAME, load_or_create_identity, read_identity};
use forgedb_manifest::{
    CURRENT_FILE_NAME, ManifestState, ManifestWriter, VersionEdit, checkpoint_manifest,
    create_manifest, open_manifest,
};
use forgedb_sstable::{
    CacheStats, TableBuildOptions, TableBuildRequest, TableCompression, TableHandleStats,
    TableReader, build_table_with_compression, sst_file_name,
};
use forgedb_wal::{
    WalBatch, WalWriter, create_wal, open_wal_numbered, replay_wal_numbered, wal_file_name,
};

use crate::inventory::FileInventory;
use crate::iterator::{DbIterator, OwnedRange};
use crate::managed_fs::{ManagedFile, ManagedFs, ManagedLock};
use crate::mvcc_memtable::{MemLookup, MvccMemTable};
use crate::obsolete::{CleanupReport, GcPlan, RetiredSstable};
use crate::resources::{Lease, ResourceGovernor, reserve};
use crate::retirement_journal::{fingerprint, read_journal, write_journal};
use crate::snapshot::SnapshotRegistry;
use crate::table_scan;
use crate::table_scan::TableSnapshotLookup;
use crate::verify::{VerifyOptions, VerifyReport, verify_version};
use crate::version_set::VersionSet;
use crate::{Durability, Options, ReadOptions, Snapshot, WriteOptions};

const LOCK_FILE_NAME: &str = "LOCK";
const TEMP_DIRECTORY_NAME: &str = "TEMP";

#[derive(Debug)]
struct PendingFlush {
    memtable: Arc<MvccMemTable>,
    old_log_number: u64,
    table_file_number: u64,
}

#[derive(Debug)]
struct DatabaseState {
    mutable: MvccMemTable,
    ranges: Option<native_ranges::RangeState>,
    pending_flush: Option<PendingFlush>,
    flush_in_progress: bool,
    wal: Option<WalWriter<ManagedFile>>,
    pitr: Option<crate::incremental::pitr::Binding>,
    manifest_writer: Option<ManifestWriter<ManagedFile>>,
    manifest: ManifestState,
    version: Arc<VersionSet>,
    retired_sstables: Vec<RetiredSstable>,
    maintenance_stats: MaintenanceStats,
    next_sequence: SequenceNumber,
    last_sequence: Option<SequenceNumber>,
    fatal_write_error: Option<String>,
    lock: Option<Arc<ManagedLock>>,
}

impl DatabaseState {
    fn read_lock_lease(&self) -> Result<Arc<ManagedLock>> {
        self.lock
            .as_ref()
            .map(Arc::clone)
            .ok_or(Error::InternalInvariant {
                invariant: "I-DATABASE-LOCK-PRESENT",
                reason: "открытая база не содержит LOCK".to_owned(),
            })
    }
}

#[derive(Debug)]
enum FlushWork {
    Noop,
    EmptyPending {
        old_log_number: u64,
        table_file_number: u64,
    },
    BuildTable {
        memtable: Arc<MvccMemTable>,
        charged_bytes: u64,
        _work: Option<Lease>,
        old_log_number: u64,
        table_file_number: u64,
    },
}

#[derive(Debug, Clone, Copy)]
struct BackgroundPressure {
    flush: bool,
    pending: bool,
    l0: usize,
}

/// Встраиваемая локальная key-value база ForgeDB.
#[derive(Debug)]
pub struct StorageEngine {
    directory: PathBuf,
    filesystem: ManagedFs,
    identity: DatabaseId,
    handle_id: DatabaseId,
    options: Options,
    compress_tables: AtomicBool,
    state: Mutex<DatabaseState>,
    snapshots: Arc<SnapshotRegistry>,
    closed: AtomicBool,
    recovery_required: AtomicBool,
}

impl StorageEngine {
    fn table_compression(&self) -> TableCompression {
        if self.compress_tables.load(Ordering::SeqCst) {
            TableCompression::Rle
        } else {
            TableCompression::None
        }
    }

    /// Возвращает latest visible value.
    pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>> {
        self.get_with_options(key, ReadOptions::default())
    }

    /// Выполняет snapshot-aware point lookup по всем read sources.
    pub fn get_with_options(
        &self,
        key: impl AsRef<[u8]>,
        read_options: ReadOptions,
    ) -> Result<Option<Vec<u8>>> {
        self.ensure_open()?;
        let key = key.as_ref();
        let limits = self.options.limits()?;
        limits.validate_key(key)?;

        let (_lock_lease, snapshot, version, floor) = {
            let mut state = self.lock_state()?;
            let snapshot = self.resolve_read_sequence(&state, &read_options)?;
            let floor =
                snapshot.and_then(|seq| state.ranges.as_ref()?.version.covering_sequence(key, seq));
            let mutable = if let (Some(snapshot), Some(floor)) = (snapshot, floor) {
                state.mutable.get_at_after(key, snapshot, floor)?
            } else {
                state.mutable.get_at_exclusive(key, snapshot)?
            };
            match mutable {
                MemLookup::Value(value) => return Ok(Some(value)),
                MemLookup::Tombstone => return Ok(None),
                MemLookup::Missing => {}
            }
            if let Some(pending) = &state.pending_flush {
                let found = if let (Some(snapshot), Some(floor)) = (snapshot, floor) {
                    pending.memtable.get_at_after(key, snapshot, floor)?
                } else {
                    pending.memtable.get_at(key, snapshot)?
                };
                match found {
                    MemLookup::Value(value) => return Ok(Some(value)),
                    MemLookup::Tombstone => return Ok(None),
                    MemLookup::Missing => {}
                }
            }
            (
                state.read_lock_lease()?,
                snapshot,
                Arc::clone(&state.version),
                floor,
            )
        };
        Ok(
            match version.pin_at_after(key, snapshot, floor, read_options.fill_cache)? {
                forgedb_sstable::PinnedLookup::Value(value) => Some(value.as_ref().to_vec()),
                _ => None,
            },
        )
    }

    /// Фиксирует latest visible sequence и регистрирует active snapshot.
    pub fn snapshot(&self) -> Result<Snapshot> {
        self.ensure_open()?;
        // Register while holding state: compaction must not choose a retention
        // horizon between reading the visible sequence and registering its lease.
        let state = self.lock_state()?;
        self.snapshots
            .register(self.identity, self.handle_id, state.last_sequence)
    }

    /// Создаёт forward iterator по user keys в заданном range.
    pub fn scan<R>(&self, range: R, read_options: ReadOptions) -> Result<DbIterator>
    where
        R: RangeBounds<Vec<u8>>,
    {
        self.ensure_open()?;
        let owned_range = OwnedRange::from_range(&range)?;
        let limits = self.options.limits()?;
        let (lock_lease, snapshot, version, mut sources, ranges) = {
            let state = self.lock_state()?;
            let snapshot = self.resolve_read_sequence(&state, &read_options)?;
            let mut sources = vec![(0_usize, state.mutable.table_entries()?)];
            if let Some(pending) = &state.pending_flush {
                sources.push((1, pending.memtable.table_entries()?));
            }
            (
                state.read_lock_lease()?,
                snapshot,
                Arc::clone(&state.version),
                sources,
                state.ranges.as_ref().map(|r| Arc::clone(&r.version)),
            )
        };
        if snapshot.is_none() {
            return Ok(DbIterator::empty(snapshot, read_options.limit));
        }

        let mut priority = sources.len();
        for table in version.files_in_read_order()? {
            if !owned_range.overlaps(table.metadata())
                || snapshot.is_some_and(|snapshot| {
                    ranges
                        .as_ref()
                        .is_some_and(|ranges| ranges.covers_table(table.metadata(), snapshot))
                })
            {
                continue;
            }
            let entries = table_scan::read_entries(
                table.path(),
                self.identity,
                table.metadata(),
                &limits,
                self.options.max_compaction_bytes,
                true,
                &self.filesystem,
            )?;
            sources.push((priority, entries));
            priority = priority.checked_add(1).ok_or(Error::ResourceLimit {
                resource: "scan_source_count",
                limit: u64::MAX,
                observed: u64::MAX,
            })?;
        }
        Ok(
            DbIterator::new(sources, snapshot, owned_range, read_options.limit)?
                .with_leases(version, lock_lease)
                .with_range_version(ranges),
        )
    }

    /// Синхронизирует WAL и MANIFEST. При ошибке оставляет writers и LOCK для retry.
    pub fn close(&self) -> Result<()> {
        self.close_with_sync(|writer| writer.sync(), |writer| writer.sync())
    }

    /// Sync callbacks allow deterministic fault injection without altering persisted files.
    fn close_with_sync(
        &self,
        sync_wal: impl FnOnce(&WalWriter<ManagedFile>) -> Result<()>,
        sync_manifest: impl FnOnce(&ManifestWriter<ManagedFile>) -> Result<()>,
    ) -> Result<()> {
        let mut state = self.lock_state_allow_closed()?;
        if self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        if state.flush_in_progress {
            return Err(Error::Busy {
                reason: "нельзя закрыть базу во время flush".to_owned(),
            });
        }
        if let Some(writer) = state.wal.as_ref() {
            sync_wal(writer)?;
        }
        if let Some(writer) = state.manifest_writer.as_ref() {
            sync_manifest(writer)?;
        }
        // Publish Closed only after both sync boundaries succeeded while holding state mutex.
        self.closed.store(true, Ordering::SeqCst);
        state.wal.take();
        state.pitr.take();
        state.manifest_writer.take();
        if self.filesystem.0.is_some() {
            state.mutable = MvccMemTable::default();
            state.pending_flush = None;
            state.retired_sstables.clear();
            state.version = Arc::new(state.version.empty_generation());
        }
        // Чтения за пределами state mutex могут ещё использовать SST.
        // Последний read lease освобождает LOCK, включая случай drop базы.
        state.lock.take();
        Ok(())
    }

    /// Возвращает persisted UUID базы.
    #[must_use]
    pub const fn identity(&self) -> DatabaseId {
        self.identity
    }

    /// Возвращает путь открытого каталога.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.directory
    }

    /// Evaluate mutable/WAL soft pressure without I/O. Pending recovery
    /// work is requested only when not already under maintenance.
    fn background_pressure(&self) -> Result<BackgroundPressure> {
        let state = self.lock_state()?;
        ensure_writer_healthy(&state)?;
        let pending = state.pending_flush.is_some();
        let mutable = state.mutable.memory_usage();
        let soft_limit = self
            .options
            .memtable_size
            .saturating_sub(self.options.memtable_size / 4);
        let wal_full = state
            .wal
            .as_ref()
            .is_some_and(|writer| writer.bytes_written() >= self.options.wal_file_size);
        let flush = (pending && !state.flush_in_progress)
            || (!state.mutable.is_empty() && (mutable >= soft_limit || wal_full));
        Ok(BackgroundPressure {
            flush,
            pending,
            l0: state.version.level_files(0)?.len(),
        })
    }

    fn validate_background_options(options: &Options) -> Result<()> {
        options.validate()?;
        if options.read_only {
            return Err(Error::ReadOnly);
        }
        if options.max_background_flushes != 1 || options.max_background_compactions != 1 {
            return Err(Error::invalid_argument(
                "max_background_flushes/max_background_compactions",
                "в v1.3 фоновый режим поддерживает ровно одну flush/compaction установку",
            ));
        }
        Ok(())
    }

    fn resolve_read_sequence(
        &self,
        state: &DatabaseState,
        read_options: &ReadOptions,
    ) -> Result<Option<SequenceNumber>> {
        let Some(snapshot) = &read_options.snapshot else {
            return Ok(state.last_sequence);
        };
        if !snapshot.belongs_to(self.identity, self.handle_id) {
            return Err(Error::invalid_argument(
                "snapshot",
                "snapshot создан другой базой или другим open handle",
            ));
        }
        Ok(snapshot.sequence())
    }

    fn clear_flush_flag(&self) -> Result<()> {
        let mut state = self.lock_state()?;
        state.flush_in_progress = false;
        Ok(())
    }

    fn ensure_open(&self) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Error::Closed);
        }
        if self.recovery_required.load(Ordering::SeqCst) {
            return Err(Error::Busy {
                reason: "storage recovery requires reopening the database or ColumnFamilies"
                    .to_owned(),
            });
        }
        Ok(())
    }

    fn lock_state(&self) -> Result<MutexGuard<'_, DatabaseState>> {
        // Recheck after acquiring the mutex: a concurrent close may have finished
        // between the caller's first ensure_open() and entry into this section.
        let state = self.lock_state_allow_closed()?;
        self.ensure_open()?;
        Ok(state)
    }

    fn lock_state_allow_closed(&self) -> Result<MutexGuard<'_, DatabaseState>> {
        self.state.lock().map_err(|_| Error::InternalInvariant {
            invariant: "I-DATABASE-MUTEX",
            reason: "mutex состояния базы poisoned".to_owned(),
        })
    }
}

fn append_manifest_edit(
    state: &mut DatabaseState,
    edit: &VersionEdit,
    limits: &Limits,
) -> Result<()> {
    let result = {
        let DatabaseState {
            manifest_writer,
            manifest,
            ..
        } = state;
        manifest_writer
            .as_mut()
            .ok_or(Error::InternalInvariant {
                invariant: "I-MANIFEST-WRITER-PRESENT",
                reason: "read-write база не содержит MANIFEST writer".to_owned(),
            })?
            .append_edit(manifest, edit, limits)
    };
    if let Err(error) = &result {
        state.fatal_write_error = Some(error.to_string());
    }
    result
}

fn ensure_writer_healthy(state: &DatabaseState) -> Result<()> {
    if let Some(reason) = &state.fatal_write_error {
        return Err(Error::BackgroundFailure {
            component: "storage writer",
            reason: reason.clone(),
        });
    }
    Ok(())
}

fn remove_if_exists(filesystem: &ManagedFs, path: &Path, directory: &Path) -> Result<()> {
    match filesystem.remove_file(path) {
        Ok(()) => filesystem.sync_directory(directory),
        Err(Error::Io { source, .. }) if source.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temporary_directory(name: &str) -> Result<PathBuf> {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "forgedb-v030-{name}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path)
            .map_err(|source| Error::io("create_test_directory", Some(path.clone()), source))?;
        Ok(path)
    }

    #[test]
    fn snapshot_survives_overwrite_and_flush() -> Result<()> {
        let directory = temporary_directory("snapshot-flush")?;
        let db = StorageEngine::open(&directory, Options::default())?;
        db.put(b"key", b"old", WriteOptions::sync())?;
        let snapshot = db.snapshot()?;
        db.put(b"key", b"new", WriteOptions::sync())?;
        db.flush()?;
        assert_eq!(db.get(b"key")?, Some(b"new".to_vec()));
        assert_eq!(
            db.get_with_options(b"key", ReadOptions::from_snapshot(&snapshot))?,
            Some(b"old".to_vec())
        );
        db.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn scan_matches_reference_model_across_flushes() -> Result<()> {
        let directory = temporary_directory("scan-model")?;
        let db = StorageEngine::open(&directory, Options::default())?;
        let mut model = BTreeMap::<Vec<u8>, Option<Vec<u8>>>::new();
        for index in 0..120_u64 {
            let key = format!("key-{index:03}").into_bytes();
            if index % 7 == 0 {
                db.delete(&key, WriteOptions::sync())?;
                model.insert(key, None);
            } else {
                let value = format!("value-{index}").into_bytes();
                db.put(&key, &value, WriteOptions::sync())?;
                model.insert(key, Some(value));
            }
            if index % 31 == 30 {
                db.flush()?;
            }
        }
        let actual = db
            .scan(.., ReadOptions::default())?
            .collect::<Result<Vec<_>>>()?;
        let expected = model
            .into_iter()
            .filter_map(|(key, value)| value.map(|value| (key, value)))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
        db.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn foreign_snapshot_is_rejected() -> Result<()> {
        let first_directory = temporary_directory("foreign-first")?;
        let second_directory = temporary_directory("foreign-second")?;
        let first = StorageEngine::open(&first_directory, Options::default())?;
        let second = StorageEngine::open(&second_directory, Options::default())?;
        let snapshot = first.snapshot()?;
        assert!(
            second
                .get_with_options(b"key", ReadOptions::from_snapshot(&snapshot))
                .is_err()
        );
        first.close()?;
        second.close()?;
        fs::remove_dir_all(&first_directory)
            .map_err(|source| Error::io("remove_test_directory", Some(first_directory), source))?;
        fs::remove_dir_all(&second_directory)
            .map_err(|source| Error::io("remove_test_directory", Some(second_directory), source))?;
        Ok(())
    }

    #[test]
    fn deep_verify_reads_installed_table() -> Result<()> {
        let directory = temporary_directory("verify")?;
        let db = StorageEngine::open(&directory, Options::default())?;
        db.put(b"alpha", b"one", WriteOptions::sync())?;
        db.flush()?;
        let report = db.verify(VerifyOptions::deep())?;
        assert_eq!(report.live_sstables, 1);
        assert_eq!(report.entries_checked, 1);
        db.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }
    #[test]
    fn failed_close_sync_retains_writers_and_lock_until_retry() -> Result<()> {
        let directory = temporary_directory("close-sync-retry")?;
        let db = StorageEngine::open(&directory, Options::default())?;
        db.put(b"key", b"durable", WriteOptions::sync())?;

        let wal_failure = db.close_with_sync(
            |_| Err(Error::invalid_argument("injected_wal_sync", "test failure")),
            |_| Ok(()),
        );
        assert!(wal_failure.is_err());
        assert!(!db.closed.load(Ordering::SeqCst));

        let manifest_failure = db.close_with_sync(
            |_| Ok(()),
            |_| {
                Err(Error::invalid_argument(
                    "injected_manifest_sync",
                    "test failure",
                ))
            },
        );
        assert!(manifest_failure.is_err());
        assert!(!db.closed.load(Ordering::SeqCst));
        {
            let state = db.lock_state()?;
            assert!(state.wal.is_some());
            assert!(state.manifest_writer.is_some());
            assert!(state.lock.is_some());
        }
        assert!(StorageEngine::open(&directory, Options::default()).is_err());
        assert_eq!(db.get(b"key")?, Some(b"durable".to_vec()));

        db.close()?;
        db.close()?;
        assert!(matches!(db.get(b"key"), Err(Error::Closed)));
        let reopened = StorageEngine::open(&directory, Options::default())?;
        assert_eq!(reopened.get(b"key")?, Some(b"durable".to_vec()));
        reopened.close()?;
        drop(reopened);
        drop(db);
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }
}
