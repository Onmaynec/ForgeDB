mod background;
mod compaction;
#[cfg(test)]
mod fault_tests;
mod group_commit;
mod streaming;

pub use background::{BackgroundOptions, BackgroundStats, BackgroundTask};
pub use group_commit::{GroupCommitOptions, GroupCommitStats};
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
    CacheStats, TableBuildOptions, TableBuildRequest, TableHandleStats, TableReader, build_table,
    sst_file_name,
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
use crate::table_scan::{self, TableSnapshotLookup};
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
    pending_flush: Option<PendingFlush>,
    flush_in_progress: bool,
    wal: Option<WalWriter<ManagedFile>>,
    manifest_writer: Option<ManifestWriter<ManagedFile>>,
    manifest: ManifestState,
    version: Arc<VersionSet>,
    retired_sstables: Vec<RetiredSstable>,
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
pub struct Database {
    directory: PathBuf,
    filesystem: ManagedFs,
    identity: DatabaseId,
    handle_id: DatabaseId,
    options: Options,
    state: Mutex<DatabaseState>,
    snapshots: Arc<SnapshotRegistry>,
    closed: AtomicBool,
}

impl Database {
    /// Открывает базу, восстанавливает immutable VersionSet и оба допустимых WAL-поколения.
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        Self::open_with_resources(path, options, None)
    }

    pub(super) fn open_with_resources(
        path: impl AsRef<Path>,
        options: Options,
        resources: Option<Arc<ResourceGovernor>>,
    ) -> Result<Self> {
        Self::open_with_filesystem(path, options, ManagedFs::new(resources))
    }

    fn open_with_filesystem(
        path: impl AsRef<Path>,
        options: Options,
        filesystem: ManagedFs,
    ) -> Result<Self> {
        options.validate()?;
        let directory = std::path::absolute(path.as_ref()).map_err(|source| {
            Error::io(
                "absolute_database_path",
                Some(path.as_ref().to_path_buf()),
                source,
            )
        })?;
        let existed = directory.exists();
        let identity_path = directory.join(IDENTITY_FILE_NAME);
        let identity_existed = identity_path.exists();

        if !existed && !options.create_if_missing {
            return Err(Error::invalid_argument(
                "path",
                "каталог базы не существует и create_if_missing=false",
            ));
        }
        if options.error_if_exists && identity_existed {
            return Err(Error::invalid_argument(
                "path",
                "база уже существует и error_if_exists=true",
            ));
        }
        if options.read_only && !identity_existed {
            return Err(Error::invalid_argument(
                "read_only",
                "read-only открытие не создаёт новую базу",
            ));
        }

        filesystem.create_dir_all(&directory)?;
        // Все отложенные операции должны использовать один и тот же путь,
        // независимо от смены текущего рабочего каталога приложения.
        let directory = std::fs::canonicalize(&directory).map_err(|source| {
            Error::io("canonicalize_database", Some(directory.clone()), source)
        })?;
        let lock = filesystem.lock_exclusive(&directory.join(LOCK_FILE_NAME))?;
        if !directory.join(IDENTITY_FILE_NAME).exists() {
            for path in filesystem.list_dir(&directory)? {
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if name == CURRENT_FILE_NAME
                    || name == crate::retirement_journal::JOURNAL_NAME
                    || forgedb_manifest::parse_manifest_file_name(name).is_some()
                    || forgedb_wal::parse_wal_file_name(name).is_some()
                    || forgedb_sstable::parse_sst_file_name(name).is_some()
                {
                    return Err(Error::corruption(
                        "IDENTITY",
                        "IDENTITY отсутствует при существующем persisted storage",
                    ));
                }
            }
        }
        let identity = if options.read_only {
            read_identity(&filesystem, &directory)?
        } else {
            load_or_create_identity(&filesystem, &directory)?
        };
        let limits = options.limits()?;
        let journal = read_journal(&filesystem, &directory, identity)?;

        let current_exists = directory.join(CURRENT_FILE_NAME).exists();
        let (manifest_writer, manifest, _) = if current_exists {
            let opened = open_manifest(
                &filesystem,
                &directory,
                identity,
                &limits,
                options.read_only,
            )?;
            (opened.writer, opened.state, opened.replay)
        } else if options.read_only {
            return Err(Error::UnsupportedFormat {
                component: "CURRENT/MANIFEST",
                found: 0,
                minimum_supported: 1,
                maximum_supported: 1,
            });
        } else {
            let (writer, state) = create_manifest(&filesystem, &directory, identity, 1, &limits)?;
            (Some(writer), state, Default::default())
        };

        if journal
            .keys()
            .any(|number| *number >= manifest.next_file_number)
        {
            return Err(Error::corruption(
                "retirement journal",
                "record exceeds MANIFEST allocation frontier",
            ));
        }
        require_manifest_wal(&filesystem, &directory, manifest.log_number, "current WAL")?;
        if let Some(previous_log_number) = manifest.previous_log_number {
            require_manifest_wal(&filesystem, &directory, previous_log_number, "previous WAL")?;
        }

        let mut recovered_last = manifest.last_sequence;
        let mut wal_floor = crate::recovery_plan::sst_sequence_floor(&manifest);
        let pending_flush = recover_previous_wal(
            &filesystem,
            &directory,
            identity,
            &manifest,
            &limits,
            options.memtable_size,
            &mut wal_floor,
        )?;
        recovered_last = maximum_sequence(recovered_last, wal_floor);

        let mut mutable =
            MvccMemTable::with_budget(filesystem.0.as_ref().map(|r| Arc::clone(&r.memtables)));
        let (wal, current_summary) = if options.read_only {
            let current_path = directory.join(wal_file_name(manifest.log_number));
            let summary = replay_wal_numbered(
                &filesystem,
                &current_path,
                identity,
                manifest.log_number,
                &limits,
                |batch| {
                    crate::recovery_plan::check_wal_sequence(&batch, wal_floor)?;
                    apply_replayed_batch(&mut mutable, batch, &limits, options.memtable_size)
                },
            )?;
            (None, summary)
        } else {
            let (writer, summary) = open_wal_numbered(
                &filesystem,
                &directory,
                identity,
                manifest.log_number,
                &limits,
                |batch| {
                    crate::recovery_plan::check_wal_sequence(&batch, wal_floor)?;
                    apply_replayed_batch(&mut mutable, batch, &limits, options.memtable_size)
                },
            )?;
            (Some(writer), summary)
        };
        recovered_last = maximum_sequence(recovered_last, current_summary.last_sequence);

        let version = Arc::new(VersionSet::open_managed(
            &directory,
            identity,
            &manifest,
            &limits,
            options.level_count,
            options.max_compaction_bytes,
            (options.block_cache_size, options.table_cache_capacity),
            &filesystem,
        )?);
        let inventory = inventory_for(version.as_ref(), &manifest)?;
        if !inventory.blockers.is_empty() {
            return Err(Error::corruption(
                "file inventory",
                inventory.blockers.join("; "),
            ));
        }
        let next_sequence = match recovered_last {
            Some(last) => last.checked_next()?,
            None => SequenceNumber::FIRST,
        };

        Ok(Self {
            directory,
            filesystem,
            identity,
            handle_id: DatabaseId::random(),
            options,
            state: Mutex::new(DatabaseState {
                mutable,
                pending_flush,
                flush_in_progress: false,
                wal,
                manifest_writer,
                manifest,
                version,
                retired_sstables: Vec::new(),
                next_sequence,
                last_sequence: recovered_last,
                fatal_write_error: None,
                lock: Some(Arc::new(lock)),
            }),
            snapshots: Arc::new(SnapshotRegistry::default()),
            closed: AtomicBool::new(false),
        })
    }

    /// Записывает или заменяет значение одного ключа.
    #[cfg(test)]
    pub fn put(
        &self,
        key: impl AsRef<[u8]>,
        value: impl AsRef<[u8]>,
        write_options: WriteOptions,
    ) -> Result<()> {
        let mut batch = WriteBatch::with_limits(self.options.limits()?);
        batch.put(key, value)?;
        self.write(batch, write_options)
    }

    /// Добавляет MVCC tombstone.
    #[cfg(test)]
    pub fn delete(&self, key: impl AsRef<[u8]>, write_options: WriteOptions) -> Result<()> {
        let mut batch = WriteBatch::with_limits(self.options.limits()?);
        batch.delete(key)?;
        self.write(batch, write_options)
    }

    /// Применяет WriteBatch атомарно после выбранной WAL durability boundary.
    #[cfg(test)]
    pub fn write(&self, batch: WriteBatch, write_options: WriteOptions) -> Result<()> {
        self.write_ref(&batch, write_options)
    }

    /// Borrowed batch path lets the public wrapper flush and retry without cloning a large batch.
    fn write_ref(&self, batch: &WriteBatch, write_options: WriteOptions) -> Result<()> {
        self.ensure_open()?;
        if self.options.read_only {
            return Err(Error::ReadOnly);
        }
        let limits = self.options.limits()?;
        batch.validate_against(&limits)?;
        if batch.is_empty() {
            return Err(Error::invalid_argument(
                "batch",
                "batch не должен быть пустым",
            ));
        }

        let mut state = self.lock_state()?;
        ensure_writer_healthy(&state)?;
        let sequence_start = state.next_sequence;
        let sequence_end = sequence_start.inclusive_end(batch.len())?;
        let next_sequence = sequence_end.checked_next()?;
        let prepared =
            state
                .mutable
                .prepare(sequence_start, batch, &limits, self.options.memtable_size)?;

        let append_result = match write_options.durability() {
            Durability::Sync => state
                .wal
                .as_mut()
                .ok_or(Error::InternalInvariant {
                    invariant: "I-WAL-WRITER-PRESENT",
                    reason: "write path не содержит WAL writer".to_owned(),
                })?
                .append_batch(sequence_start, batch, &limits, true)
                .map(|_| ()),
            Durability::NoSync => state
                .wal
                .as_mut()
                .ok_or(Error::InternalInvariant {
                    invariant: "I-WAL-WRITER-PRESENT",
                    reason: "write path не содержит WAL writer".to_owned(),
                })?
                .append_batch(sequence_start, batch, &limits, false)
                .map(|_| ()),
            Durability::DisableWal => Ok(()),
        };
        if let Err(error) = append_result {
            state.fatal_write_error = Some(error.to_string());
            return Err(error);
        }

        state.mutable.apply(prepared);
        state.next_sequence = next_sequence;
        state.last_sequence = Some(sequence_end);
        Ok(())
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

        let (_lock_lease, snapshot, version) = {
            let state = self.lock_state()?;
            let snapshot = self.resolve_read_sequence(&state, &read_options)?;
            match state.mutable.get_at(key, snapshot) {
                MemLookup::Value(value) => return Ok(Some(value)),
                MemLookup::Tombstone => return Ok(None),
                MemLookup::Missing => {}
            }
            if let Some(pending) = &state.pending_flush {
                match pending.memtable.get_at(key, snapshot) {
                    MemLookup::Value(value) => return Ok(Some(value)),
                    MemLookup::Tombstone => return Ok(None),
                    MemLookup::Missing => {}
                }
            }
            (
                state.read_lock_lease()?,
                snapshot,
                Arc::clone(&state.version),
            )
        };

        match version.get_at(
            key,
            snapshot,
            &limits,
            read_options.verify_checksums,
            read_options.fill_cache,
        )? {
            TableSnapshotLookup::Missing | TableSnapshotLookup::Tombstone => Ok(None),
            TableSnapshotLookup::Value(value) => Ok(Some(value)),
        }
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
        let (lock_lease, snapshot, version, mut sources) = {
            let state = self.lock_state()?;
            let snapshot = self.resolve_read_sequence(&state, &read_options)?;
            let mut sources = vec![(0_usize, state.mutable.table_entries())];
            if let Some(pending) = &state.pending_flush {
                sources.push((1, pending.memtable.table_entries()));
            }
            (
                state.read_lock_lease()?,
                snapshot,
                Arc::clone(&state.version),
                sources,
            )
        };
        if snapshot.is_none() {
            return Ok(DbIterator::empty(snapshot, read_options.limit));
        }

        let mut priority = sources.len();
        for table in version.files_in_read_order()? {
            if !owned_range.overlaps(table.metadata()) {
                continue;
            }
            let entries = table_scan::read_entries(
                table.path(),
                self.identity,
                table.metadata(),
                &limits,
                self.options.max_compaction_bytes,
                read_options.verify_checksums,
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
                .with_leases(version, lock_lease),
        )
    }

    /// Синхронно переводит immutable memtable в установленный L0 SSTable.
    pub fn flush(&self) -> Result<()> {
        self.flush_controlled(None)
    }

    fn flush_controlled(&self, control: Option<&background::Control>) -> Result<()> {
        if let Some(control) = control {
            control.check_cancel()?;
        }
        self.ensure_open()?;
        if self.options.read_only {
            return Err(Error::ReadOnly);
        }
        let filesystem = self.filesystem.clone();
        let limits = self.options.limits()?;
        let work = self.prepare_flush(&filesystem, &limits)?;

        match work {
            FlushWork::Noop => Ok(()),
            FlushWork::EmptyPending {
                old_log_number,
                table_file_number,
            } => self.finish_empty_pending(old_log_number, table_file_number, &limits),
            FlushWork::BuildTable {
                memtable,
                charged_bytes,
                _work,
                old_log_number,
                table_file_number,
            } => {
                let _work_lease = _work;
                // Rotate/freeze before pacing output: foreground writes can
                // use the new mutable generation during the background wait.
                // Cancellation here keeps previous WAL + immutable authoritative.
                if let Some(control) = control
                    && let Err(error) = control.charge(charged_bytes)
                {
                    self.clear_flush_flag()?;
                    return Err(error);
                }
                // Immutable generation is pinned by Arc. Materialize the
                // builder entries without the database state mutex.
                let entries = memtable.table_entries();
                drop(memtable);
                self.build_and_install_table(
                    &filesystem,
                    &limits,
                    entries,
                    old_log_number,
                    table_file_number,
                )
            }
        }
    }

    /// Возвращает неразрушающий file inventory текущего VersionSet.
    pub fn file_inventory(&self) -> Result<FileInventory> {
        self.ensure_open()?;
        let (_lock_lease, manifest, version) = {
            let state = self.lock_state()?;
            (
                state.read_lock_lease()?,
                state.manifest.clone(),
                Arc::clone(&state.version),
            )
        };
        inventory_for(version.as_ref(), &manifest)
    }

    /// Выполняет quick или deep verification live state.
    pub fn verify(&self, verify_options: VerifyOptions) -> Result<VerifyReport> {
        self.ensure_open()?;
        let limits = self.options.limits()?;
        let (_lock_lease, manifest, version) = {
            let state = self.lock_state()?;
            (
                state.read_lock_lease()?,
                state.manifest.clone(),
                Arc::clone(&state.version),
            )
        };
        let inventory = inventory_for(version.as_ref(), &manifest)?;
        verify_version(
            version.as_ref(),
            self.identity,
            &limits,
            self.options.max_compaction_bytes,
            inventory,
            self.snapshots.oldest_active_sequence()?,
            verify_options,
        )
    }

    /// Счётчики point-lookup block cache этого open handle.
    pub fn cache_stats(&self) -> Result<CacheStats> {
        self.ensure_open()?;
        let version = Arc::clone(&self.lock_state()?.version);
        version.cache_stats()
    }

    /// Метрики общего resident SST read pool; WAL/MANIFEST/LOCK,
    /// temporary validation и output handles в budget не входят.
    pub fn table_handle_stats(&self) -> Result<TableHandleStats> {
        self.ensure_open()?;
        let version = Arc::clone(&self.lock_state()?.version);
        version.table_handle_stats()
    }

    /// Synchronously checkpoint MANIFEST V2 without changing WAL or SST layouts.
    pub fn checkpoint_manifest(&self) -> Result<u64> {
        if self.options.read_only {
            return Err(Error::ReadOnly);
        }
        let limits = self.options.limits()?;
        let mut state = self.lock_state()?;
        ensure_writer_healthy(&state)?;
        if state.flush_in_progress {
            return Err(Error::Busy {
                reason: "checkpoint during flush/compaction".into(),
            });
        }
        let number = state.manifest.next_file_number;
        let next = number.checked_add(1).ok_or(Error::ResourceLimit {
            resource: "manifest_number",
            limit: u64::MAX,
            observed: u64::MAX,
        })?;
        // A failure after the CURRENT rename is ambiguous. Reserve first,
        // then fail closed on any error; never append to the old writer again.
        let reservation = VersionEdit {
            next_file_number: Some(next),
            last_sequence: Some(state.last_sequence),
            ..VersionEdit::default()
        };
        append_manifest_edit(&mut state, &reservation, &limits)?;
        let installed = checkpoint_manifest(
            &self.filesystem,
            &self.directory,
            &state.manifest,
            number,
            &limits,
        );
        match installed {
            Ok((writer, manifest)) => {
                state.manifest_writer = Some(writer);
                state.manifest = manifest;
                Ok(number)
            }
            Err(error) => {
                state.fatal_write_error = Some(error.to_string());
                Err(error)
            }
        }
    }

    /// Inspect journal-proven SST candidates without deletion.
    pub fn gc_plan(&self) -> Result<GcPlan> {
        let state = self.lock_state()?;
        if state.flush_in_progress {
            return Err(Error::Busy {
                reason: "GC запрещён во время flush/compaction".to_owned(),
            });
        }
        let journal = read_journal(&self.filesystem, &self.directory, self.identity)?;
        self.classify_gc(
            state.manifest.next_file_number,
            &state.version,
            &state.retired_sstables,
            &journal,
            None,
        )
    }

    fn classify_gc(
        &self,
        frontier: u64,
        version: &VersionSet,
        retired: &[RetiredSstable],
        journal: &crate::retirement_journal::RetirementJournal,
        control: Option<&background::Control>,
    ) -> Result<GcPlan> {
        let mut plan = GcPlan::default();
        for (&number, expected) in journal {
            let name = sst_file_name(number);
            if number >= frontier {
                return Err(Error::corruption(
                    "retirement journal",
                    "record exceeds allocation frontier",
                ));
            }
            if version.is_live_file(number) {
                plan.still_live.push(name);
                continue;
            }
            if retired
                .iter()
                .any(|entry| entry.file_number == number && entry.reader.upgrade().is_some())
            {
                plan.deferred.push(name);
                continue;
            }
            if let Some(control) = control {
                control.charge(expected.size)?;
            }
            match fingerprint(&self.filesystem, &self.directory.join(&name), expected.size) {
                Ok(Some(actual)) if actual == *expected => plan.eligible.push(name),
                Ok(None) => plan.absent.push(name),
                Ok(Some(_)) => plan.blocked.push(format!("{name}: fingerprint mismatch")),
                Err(error) => plan.blocked.push(format!("{name}: {error}")),
            }
        }
        Ok(plan)
    }

    /// Reclaim only journal-proven non-live SSTs with no pinned reader.
    /// The journal survives restart; unknown or substituted files are preserved.
    pub fn cleanup_obsolete_sstables(&self) -> Result<CleanupReport> {
        self.cleanup_obsolete_controlled(None)
    }

    fn cleanup_obsolete_controlled(
        &self,
        control: Option<&background::Control>,
    ) -> Result<CleanupReport> {
        self.ensure_open()?;
        if self.options.read_only {
            return Err(Error::ReadOnly);
        }
        // The same maintenance exclusion protects the journal/topology, but
        // never hold state mutex while hashing/removing retired SSTs.
        let (frontier, version, retired) = {
            let mut state = self.lock_state()?;
            ensure_writer_healthy(&state)?;
            if state.flush_in_progress {
                return Err(Error::Busy {
                    reason: "cleanup запрещён во время flush/compaction".into(),
                });
            }
            state.flush_in_progress = true;
            (
                state.manifest.next_file_number,
                Arc::clone(&state.version),
                state.retired_sstables.clone(),
            )
        };
        let result = (|| -> Result<CleanupReport> {
            let mut journal = read_journal(&self.filesystem, &self.directory, self.identity)?;
            let plan = self.classify_gc(frontier, &version, &retired, &journal, control)?;
            if let Some(control) = control {
                control.check_cancel()?;
            }
            let mut report = CleanupReport {
                deferred: plan.deferred,
                failed: plan.blocked,
                absent: plan.absent,
                ..CleanupReport::default()
            };
            for name in plan.eligible {
                let number = forgedb_sstable::parse_sst_file_name(&name).ok_or_else(|| {
                    Error::corruption("retirement journal", "invalid canonical SST name")
                })?;
                if let Err(error) = version.evict_cached_table(number) {
                    report
                        .failed
                        .push(format!("{name}: cache eviction: {error}"));
                    continue;
                }
                match self.filesystem.remove_file(&self.directory.join(&name)) {
                    Ok(()) => report.removed.push(name),
                    Err(Error::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
                        report.absent.push(name)
                    }
                    Err(error) => report.failed.push(format!("{name}: {error}")),
                }
            }
            // Durably persist absence BEFORE removing evidence. No cancellation
            // between unlink and this boundary; old intent remains on error.
            if !report.removed.is_empty() || !report.absent.is_empty() {
                self.filesystem.sync_directory(&self.directory)?;
                for name in report.removed.iter().chain(&report.absent) {
                    if let Some(number) = forgedb_sstable::parse_sst_file_name(name) {
                        journal.remove(&number);
                    }
                }
                write_journal(&self.filesystem, &self.directory, self.identity, &journal)?;
                self.lock_state()?
                    .retired_sstables
                    .retain(|entry| journal.contains_key(&entry.file_number));
            }
            Ok(report)
        })();
        self.clear_flush_flag()?;
        result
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

    fn prepare_flush(&self, filesystem: &ManagedFs, limits: &Limits) -> Result<FlushWork> {
        let mut state = self.lock_state()?;
        ensure_writer_healthy(&state)?;
        if state.flush_in_progress {
            return Err(Error::Busy {
                reason: "другой flush уже выполняется".to_owned(),
            });
        }

        let work = reserve(
            self.filesystem.0.as_ref().map(|r| &r.maintenance),
            state
                .pending_flush
                .as_ref()
                .map_or(state.mutable.memory_usage(), |p| p.memtable.memory_usage()),
        )?;
        if state.pending_flush.is_none() {
            if state.mutable.is_empty() {
                return Ok(FlushWork::Noop);
            }
            state
                .wal
                .as_ref()
                .ok_or(Error::InternalInvariant {
                    invariant: "I-WAL-WRITER-PRESENT",
                    reason: "flush не содержит current WAL writer".to_owned(),
                })?
                .sync()?;
            let table_file_number = state.manifest.next_file_number;
            let new_log_number = table_file_number
                .checked_add(1)
                .ok_or(Error::ResourceLimit {
                    resource: "file_number",
                    limit: u64::MAX,
                    observed: u64::MAX,
                })?;
            let next_file_number = new_log_number.checked_add(1).ok_or(Error::ResourceLimit {
                resource: "file_number",
                limit: u64::MAX,
                observed: u64::MAX,
            })?;
            let old_log_number = state.manifest.log_number;
            let new_wal = create_wal(filesystem, &self.directory, self.identity, new_log_number)?;
            let rotation = VersionEdit {
                log_number: Some(new_log_number),
                previous_log_number: Some(Some(old_log_number)),
                next_file_number: Some(next_file_number),
                last_sequence: Some(state.last_sequence),
                ..VersionEdit::default()
            };
            append_manifest_edit(&mut state, &rotation, limits)?;
            let replacement = MvccMemTable::with_budget(
                self.filesystem.0.as_ref().map(|r| Arc::clone(&r.memtables)),
            );
            let frozen = std::mem::replace(&mut state.mutable, replacement);
            state.pending_flush = Some(PendingFlush {
                memtable: Arc::new(frozen),
                old_log_number,
                table_file_number,
            });
            state.wal = Some(new_wal);
        }

        state.flush_in_progress = true;
        let pending = state
            .pending_flush
            .as_ref()
            .ok_or(Error::InternalInvariant {
                invariant: "I-PENDING-FLUSH-PRESENT",
                reason: "flush не содержит immutable memtable".to_owned(),
            })?;
        if pending.memtable.is_empty() {
            return Ok(FlushWork::EmptyPending {
                old_log_number: pending.old_log_number,
                table_file_number: pending.table_file_number,
            });
        }
        Ok(FlushWork::BuildTable {
            memtable: Arc::clone(&pending.memtable),
            charged_bytes: pending.memtable.memory_usage() as u64,
            _work: work,
            old_log_number: pending.old_log_number,
            table_file_number: pending.table_file_number,
        })
    }

    fn finish_empty_pending(
        &self,
        old_log_number: u64,
        table_file_number: u64,
        limits: &Limits,
    ) -> Result<()> {
        let result = (|| -> Result<()> {
            let mut state = self.lock_state()?;
            ensure_writer_healthy(&state)?;
            validate_pending(&state, old_log_number, table_file_number)?;
            let edit = VersionEdit {
                previous_log_number: Some(None),
                last_sequence: Some(state.last_sequence),
                ..VersionEdit::default()
            };
            append_manifest_edit(&mut state, &edit, limits)?;
            state.pending_flush = None;
            state.flush_in_progress = false;
            Ok(())
        })();
        if let Err(error) = result {
            self.clear_flush_flag()?;
            return Err(error);
        }
        self.remove_obsolete_wal(old_log_number)
    }

    fn build_and_install_table(
        &self,
        filesystem: &ManagedFs,
        limits: &Limits,
        entries: Vec<forgedb_sstable::TableEntry>,
        old_log_number: u64,
        table_file_number: u64,
    ) -> Result<()> {
        if let Err(error) = remove_if_exists(
            filesystem,
            &self.directory.join(sst_file_name(table_file_number)),
            &self.directory,
        ) {
            self.clear_flush_flag()?;
            return Err(error);
        }

        let build_result = (|| -> Result<_> {
            let temporary_directory = self.directory.join(TEMP_DIRECTORY_NAME);
            let metadata = build_table(
                filesystem,
                TableBuildRequest::new(
                    &self.directory,
                    &temporary_directory,
                    self.identity,
                    table_file_number,
                    &entries,
                    limits,
                    TableBuildOptions {
                        data_block_size: self.options.data_block_size,
                        restart_interval: self.options.restart_interval,
                        bloom_bits_per_key: self.options.bloom_bits_per_key,
                    },
                ),
            )?;
            let reader = TableReader::open(
                filesystem,
                &self.directory,
                self.identity,
                &metadata,
                limits,
                self.options.max_compaction_bytes,
            )?;
            Ok((metadata, reader))
        })();
        let (metadata, reader) = match build_result {
            Ok(result) => result,
            Err(error) => {
                self.clear_flush_flag()?;
                return Err(error);
            }
        };

        let installation_result = (|| -> Result<()> {
            let mut state = self.lock_state()?;
            ensure_writer_healthy(&state)?;
            validate_pending(&state, old_log_number, table_file_number)?;
            let next_version = state.version.with_l0(metadata.clone(), reader, limits)?;
            let installation = VersionEdit {
                previous_log_number: Some(None),
                last_sequence: Some(state.last_sequence),
                added_files: vec![metadata],
                ..VersionEdit::default()
            };
            append_manifest_edit(&mut state, &installation, limits)?;
            state.version = Arc::new(next_version);
            state.pending_flush = None;
            state.flush_in_progress = false;
            Ok(())
        })();
        if let Err(error) = installation_result {
            self.clear_flush_flag()?;
            return Err(error);
        }
        self.remove_obsolete_wal(old_log_number)
    }

    fn remove_obsolete_wal(&self, old_log_number: u64) -> Result<()> {
        let filesystem = self.filesystem.clone();
        remove_if_exists(
            &filesystem,
            &self.directory.join(wal_file_name(old_log_number)),
            &self.directory,
        )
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

fn recover_previous_wal(
    filesystem: &ManagedFs,
    directory: &Path,
    identity: DatabaseId,
    manifest: &ManifestState,
    limits: &Limits,
    memory_limit: usize,
    wal_floor: &mut Option<SequenceNumber>,
) -> Result<Option<PendingFlush>> {
    let Some(previous_log_number) = manifest.previous_log_number else {
        return Ok(None);
    };
    let table_file_number = manifest
        .log_number
        .checked_sub(1)
        .filter(|number| *number != 0)
        .ok_or_else(|| {
            Error::corruption(
                "flush recovery",
                "current WAL не позволяет восстановить table file number",
            )
        })?;
    if table_file_number <= previous_log_number {
        return Err(Error::corruption(
            "flush recovery",
            "table file number не новее previous WAL",
        ));
    }

    let mut immutable =
        MvccMemTable::with_budget(filesystem.0.as_ref().map(|r| Arc::clone(&r.memtables)));
    let previous_path = directory.join(wal_file_name(previous_log_number));
    let summary = replay_wal_numbered(
        filesystem,
        &previous_path,
        identity,
        previous_log_number,
        limits,
        |batch| {
            crate::recovery_plan::check_wal_sequence(&batch, *wal_floor)?;
            apply_replayed_batch(&mut immutable, batch, limits, memory_limit)
        },
    )?;
    *wal_floor = maximum_sequence(*wal_floor, summary.last_sequence);
    Ok(Some(PendingFlush {
        memtable: Arc::new(immutable),
        old_log_number: previous_log_number,
        table_file_number,
    }))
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

fn validate_pending(
    state: &DatabaseState,
    old_log_number: u64,
    table_file_number: u64,
) -> Result<()> {
    let pending = state
        .pending_flush
        .as_ref()
        .ok_or(Error::InternalInvariant {
            invariant: "I-PENDING-FLUSH-PRESENT",
            reason: "immutable memtable исчезла до installation".to_owned(),
        })?;
    if pending.old_log_number != old_log_number || pending.table_file_number != table_file_number {
        return Err(Error::InternalInvariant {
            invariant: "I-FLUSH-GENERATION-STABLE",
            reason: "поколение flush изменилось во время построения SSTable".to_owned(),
        });
    }
    Ok(())
}

fn require_manifest_wal(
    filesystem: &ManagedFs,
    directory: &Path,
    file_number: u64,
    role: &'static str,
) -> Result<()> {
    let path = directory.join(wal_file_name(file_number));
    match filesystem.open_sequential(&path) {
        Ok(file) => {
            drop(file);
            Ok(())
        }
        Err(Error::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            Err(Error::corruption(
                role,
                format!("MANIFEST ссылается на отсутствующий WAL {}", path.display()),
            ))
        }
        Err(error) => Err(error),
    }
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

fn apply_replayed_batch(
    memtable: &mut MvccMemTable,
    wal_batch: WalBatch,
    limits: &Limits,
    memory_limit: usize,
) -> Result<()> {
    let prepared = memtable.prepare(
        wal_batch.sequence_start,
        &wal_batch.batch,
        limits,
        memory_limit,
    )?;
    memtable.apply(prepared);
    Ok(())
}

fn maximum_sequence(
    left: Option<SequenceNumber>,
    right: Option<SequenceNumber>,
) -> Option<SequenceNumber> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

fn inventory_for(version: &VersionSet, manifest: &ManifestState) -> Result<FileInventory> {
    let numbers = version
        .files_in_read_order()?
        .into_iter()
        .map(|table| table.metadata().file_number)
        .collect::<Vec<_>>();
    FileInventory::build_managed(version.directory(), manifest, numbers, version.filesystem())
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
        let db = Database::open(&directory, Options::default())?;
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
        let db = Database::open(&directory, Options::default())?;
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
        let first = Database::open(&first_directory, Options::default())?;
        let second = Database::open(&second_directory, Options::default())?;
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
        let db = Database::open(&directory, Options::default())?;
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
        let db = Database::open(&directory, Options::default())?;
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
        assert!(Database::open(&directory, Options::default()).is_err());
        assert_eq!(db.get(b"key")?, Some(b"durable".to_vec()));

        db.close()?;
        db.close()?;
        assert!(matches!(db.get(b"key"), Err(Error::Closed)));
        let reopened = Database::open(&directory, Options::default())?;
        assert_eq!(reopened.get(b"key")?, Some(b"durable".to_vec()));
        reopened.close()?;
        drop(reopened);
        drop(db);
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }
}
