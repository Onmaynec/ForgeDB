//! Изолированные именованные Column Families поверх проверенного локального LSM path.
//!
//! Каждая family — отдельный WAL/LSM каталог. Реестр хранит только ID↔name;
//! Cross-family writes use an explicit synced catalog transaction.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::ops::RangeBounds;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::ResourceGovernor;
use crate::managed_fs::{ManagedFs, ManagedLock};
use forgedb_fs::{FileSystem, WritableFile};

use crate::{
    ColumnFamilyId, Database, DbIterator, Error, Options, ReadOptions, Result, Snapshot,
    TableHandleStats, Transaction, VerifyOptions, VerifyReport, WriteBatch, WriteOptions,
};

const REGISTRY_DIRECTORY: &str = ".forgedb-column-families";
pub(crate) const REGISTRY_NAME: &str = "REGISTRY";
const REGISTRY_TEMP: &str = "REGISTRY.tmp";
const REGISTRY_MAGIC: &[u8; 8] = b"FGCFREG1";
const REGISTRY_VERSION: u32 = 1;
const MAX_FAMILIES: usize = 1024;
const MAX_NAME_BYTES: usize = 64;
const MAX_REGISTRY_BYTES: u64 = 128 * 1024;

/// Идентификатор и имя действующей Column Family.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColumnFamilyInfo {
    pub id: ColumnFamilyId,
    pub name: String,
}

/// Согласованный логический снимок всех зарегистрированных families.
#[derive(Debug)]
pub struct ColumnFamiliesSnapshot {
    entries: Vec<(ColumnFamilyInfo, Arc<Database>, Snapshot)>,
    _catalog_pin: Arc<()>,
}

impl ColumnFamiliesSnapshot {
    /// Состав каталога в момент снимка, в порядке ID (default первым).
    pub fn families(&self) -> impl ExactSizeIterator<Item = &ColumnFamilyInfo> {
        self.entries.iter().map(|(info, _, _)| info)
    }

    /// Читает ключ в зафиксированной версии выбранной family.
    pub fn get(&self, id: ColumnFamilyId, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>> {
        let (_, database, snapshot) = self.entry(id)?;
        database.get_with_options(key, ReadOptions::from_snapshot(snapshot))
    }

    /// Потоково читает диапазон на том же снимке; проверка checksum включена.
    pub fn scan<R: RangeBounds<Vec<u8>>>(
        &self,
        id: ColumnFamilyId,
        range: R,
    ) -> Result<DbIterator> {
        let (_, database, snapshot) = self.entry(id)?;
        let mut options = ReadOptions::from_snapshot(snapshot);
        options.fill_cache = false;
        database.scan(range, options)
    }

    pub(crate) fn resources(&self) -> Option<Arc<ResourceGovernor>> {
        self.entries
            .first()
            .and_then(|(_, database, _)| database.resource_governor())
    }

    pub(crate) fn entry(
        &self,
        id: ColumnFamilyId,
    ) -> Result<&(ColumnFamilyInfo, Arc<Database>, Snapshot)> {
        self.entries
            .binary_search_by_key(&id.get(), |(info, _, _)| info.id.get())
            .map(|index| &self.entries[index])
            .map_err(|_| unknown_family(id))
    }
}

#[derive(Clone, Debug)]
struct RegistryData {
    next_id: u32,
    names: BTreeMap<u32, String>,
}

impl Default for RegistryData {
    fn default() -> Self {
        Self {
            next_id: 1,
            names: BTreeMap::new(),
        }
    }
}

#[derive(Debug)]
struct RegistryState {
    data: RegistryData,
    opened: BTreeMap<u32, Arc<Database>>,
    // Удерживается даже после независимого close default_database().
    root_lock: Option<Arc<ManagedLock>>,
    registry_uncertain: bool,
    pitr: bool,
}

/// One coordinated maintenance pass. Jobs are serialized in family ID order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FamilyMaintenance {
    Flush,
    Compact,
    CheckpointManifest,
    CleanupObsolete,
}

/// Catalog residency, not a process FD count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FamilyResidency {
    pub registered_named: usize,
    pub open_named: usize,
    pub max_open_named: usize,
}

/// Successfully serviced families and continuation for a bounded maintenance pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FamilyMaintenanceBatchReport {
    pub completed: Vec<ColumnFamilyId>,
    pub next_after: Option<ColumnFamilyId>,
}

/// Independent result for one family during a catalog maintenance pass.
#[derive(Debug)]
pub struct FamilyMaintenanceReport {
    pub family: ColumnFamilyInfo,
    pub result: Result<crate::MaintenanceStats>,
}

/// Группа независимых LSM families с долговечным реестром имён.
///
/// У каждой family собственные WAL, MANIFEST, sequence numbers и process lock.
/// Ordinary transactions remain single-family; write_atomic is catalog-wide.
#[derive(Debug)]
pub struct ColumnFamilies {
    root: PathBuf,
    default: Arc<Database>,
    options: Options,
    filesystem: ManagedFs,
    registry: Mutex<RegistryState>,
    snapshot_pin: Arc<()>,
    max_open_named: usize,
    closed: AtomicBool,
}

impl ColumnFamilies {
    /// Открывает default базу без миграции и загружает реестр именованных families.
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        Self::open_internal(path, options, None)
    }

    /// Open default and future named families with one shared budget.
    pub fn open_with_resources(
        path: impl AsRef<Path>,
        options: Options,
        resources: Arc<ResourceGovernor>,
    ) -> Result<Self> {
        Self::open_internal(path, options, Some(resources))
    }

    /// Share a governor and cap resident named families. Default is additional.
    /// Idle handles are closed on demand without changing registry IDs.
    /// When every slot is pinned, return ResourceLimit instead of invalidating a lease.
    pub fn open_coordinated(
        path: impl AsRef<Path>,
        options: Options,
        resources: Arc<ResourceGovernor>,
        max_open_named: usize,
    ) -> Result<Self> {
        if max_open_named == 0 || max_open_named > MAX_FAMILIES {
            return Err(Error::invalid_argument(
                "max_open_named",
                "ожидается 1..=1024",
            ));
        }
        let mut group = Self::open_with_resources(path, options, resources)?;
        group.max_open_named = max_open_named;
        Ok(group)
    }

    fn open_internal(
        path: impl AsRef<Path>,
        options: Options,
        resources: Option<Arc<ResourceGovernor>>,
    ) -> Result<Self> {
        Self::open_managed(path, options, ManagedFs::new(resources))
    }

    pub(crate) fn open_managed(
        path: impl AsRef<Path>,
        options: Options,
        filesystem: ManagedFs,
    ) -> Result<Self> {
        let default = Arc::new(Database::open_for_catalog(
            path,
            options.clone(),
            filesystem.clone(),
        )?);
        let root = default.path().to_path_buf();
        let data = load_registry(&root, &filesystem)?;
        let root_lock = default.catalog_lock_lease()?;
        let group = Self {
            root,
            default,
            options,
            filesystem,
            registry: Mutex::new(RegistryState {
                data,
                opened: BTreeMap::new(),
                root_lock: Some(root_lock),
                registry_uncertain: false,
                pitr: false,
            }),
            snapshot_pin: Arc::new(()),
            max_open_named: MAX_FAMILIES,
            closed: AtomicBool::new(false),
        };
        group.recover_catalog_transaction()?;
        Ok(group)
    }

    fn recover_catalog_transaction(&self) -> Result<()> {
        use crate::database::coordinated::*;
        use forgedb_wal::{CoordinatorPayload, open_coordinator_journal};

        let (_, fence) = forgedb_fs::read_catalog_identity(&self.filesystem, &self.root)?;
        let Some(transaction) = fence else {
            return Ok(());
        };
        let stage = stage_path(&self.root, transaction);
        reject_symlink(&stage)?;
        let path = stage.join(CATALOG_JOURNAL);
        reject_symlink(&path)?;
        let mut journal = open_coordinator_journal(
            &self.filesystem,
            &path,
            self.default.identity(),
            CATALOG_MAX_PARTICIPANTS,
            CATALOG_JOURNAL_BYTES,
        )?;
        let records = journal.records()?;
        let Some(first) = records.first() else {
            return Err(Error::corruption(
                "catalog recovery",
                "missing durable PREPARE",
            ));
        };
        if first.transaction_id != *transaction.as_bytes() || records.len() > 2 {
            return Err(Error::corruption(
                "catalog recovery",
                "journal transaction mismatch",
            ));
        }
        let CoordinatorPayload::Prepare(descriptors) = &first.payload else {
            return Err(Error::corruption(
                "catalog recovery",
                "missing participant manifest",
            ));
        };
        let descriptors = descriptors.clone();
        let mut registry = self.lock_registry()?;
        let mut databases = vec![(ColumnFamilyId::DEFAULT, Arc::clone(&self.default))];
        for entry in &descriptors {
            if entry.family_id == ColumnFamilyId::DEFAULT {
                continue;
            }
            if !registry.data.names.contains_key(&entry.family_id.get()) {
                return Err(unknown_family(entry.family_id));
            }
            self.ensure_open_slot(&mut registry)?;
            let child_path = family_path(&self.root, entry.family_id.get());
            reject_symlink(&child_path)?;
            if !child_path.join("CURRENT").is_file() || !child_path.join("IDENTITY").is_file() {
                return Err(Error::corruption(
                    "catalog recovery",
                    "missing participant storage",
                ));
            }
            let mut options = self.options.clone();
            options.create_if_missing = false;
            options.error_if_exists = false;
            let db = Arc::new(Database::open_for_catalog(
                &child_path,
                options,
                self.filesystem.clone(),
            )?);
            registry
                .opened
                .insert(entry.family_id.get(), Arc::clone(&db));
            databases.push((entry.family_id, db));
        }
        Database::recover_catalog_batch(
            &databases,
            &descriptors,
            &mut journal,
            &stage,
            transaction,
            &self.filesystem,
        )?;
        drop(journal);
        let _ = self.filesystem.remove_stage(&stage);
        let _ = self.filesystem.sync_directory(&self.root);
        Ok(())
    }

    /// Atomically commit nonempty batches across at least two distinct registered
    /// families. Always uses Sync durability, regardless of earlier write modes.
    /// No participant becomes visible before all participant WALs are durable.
    /// After an uncertain I/O failure, close/drop and reopen ColumnFamilies
    /// before inspecting the outcome or retrying. Ordinary single-family APIs
    /// retain their existing contract. PITR-bound catalogs reject this operation.
    pub fn write_atomic(
        &self,
        batches: Vec<(ColumnFamilyId, WriteBatch)>,
    ) -> Result<crate::DatabaseId> {
        self.write_atomic_checked(batches, None)
    }

    /// Optimistic serializable cross-family commit against a catalog snapshot.
    /// All families in the snapshot are validated under the ordered writer
    /// gates; any intervening mutation causes a conservative conflict.
    /// This also protects reads and predicates in families not being written.
    pub fn write_atomic_if_snapshot(
        &self,
        snapshot: &ColumnFamiliesSnapshot,
        batches: Vec<(ColumnFamilyId, WriteBatch)>,
    ) -> Result<crate::DatabaseId> {
        if !Arc::ptr_eq(&self.snapshot_pin, &snapshot._catalog_pin) {
            return Err(Error::invalid_argument(
                "snapshot",
                "snapshot belongs to another catalog handle",
            ));
        }
        self.write_atomic_checked(batches, Some(snapshot))
    }

    fn write_atomic_checked(
        &self,
        mut batches: Vec<(ColumnFamilyId, WriteBatch)>,
        snapshot: Option<&ColumnFamiliesSnapshot>,
    ) -> Result<crate::DatabaseId> {
        self.ensure_writable()?;
        batches.sort_by_key(|(id, _)| *id);
        if batches.len() < 2 || batches.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(Error::invalid_argument(
                "participants",
                "expected at least two distinct families",
            ));
        }
        if batches.len() > crate::database::coordinated::CATALOG_MAX_PARTICIPANTS {
            return Err(Error::ResourceLimit {
                resource: "catalog_participants",
                limit: crate::database::coordinated::CATALOG_MAX_PARTICIPANTS as u64,
                observed: batches.len() as u64,
            });
        }
        let mut registry = self.lock_registry()?;
        if registry.pitr {
            return Err(Error::invalid_argument(
                "pitr",
                "coordinated transactions cannot be mixed with PITR",
            ));
        }
        let mut by_id = BTreeMap::new();
        by_id.insert(
            ColumnFamilyId::DEFAULT,
            (Arc::clone(&self.default), None, None),
        );
        if let Some(snapshot) = snapshot {
            // Creation can extend the registry while a snapshot pins old
            // handles. Validate membership as well as every captured horizon.
            if snapshot.entries.len() != registry.data.names.len() + 1
                || snapshot.entries.iter().any(|(info, _, _)| {
                    info.id != ColumnFamilyId::DEFAULT
                        && registry.data.names.get(&info.id.get()) != Some(&info.name)
                })
            {
                return Err(Error::Conflict { keys: Vec::new() });
            }
            for (info, db, token) in &snapshot.entries {
                by_id.insert(info.id, (Arc::clone(db), None, Some(token)));
            }
        }
        for (id, batch) in batches {
            let db = self.resolve_locked(id, &mut registry)?;
            let entry = by_id.entry(id).or_insert((db, None, None));
            if snapshot.is_some() && entry.2.is_none() {
                return Err(Error::Conflict { keys: Vec::new() });
            }
            entry.1 = Some(batch);
        }
        let (databases, expected): (Vec<_>, Vec<_>) = by_id
            .into_iter()
            .map(|(id, (db, batch, token))| ((id, db, batch), token))
            .unzip();
        Database::commit_catalog_batch(&databases, &expected, &self.filesystem)
    }

    /// Look up the latest durable decision by transaction ID after reopening.
    /// Older decisions may have been replaced; None is not proof of abort.
    pub fn catalog_transaction_outcome(
        &self,
        transaction: crate::DatabaseId,
    ) -> Result<Option<crate::CatalogTransactionOutcome>> {
        let _registry = self.lock_registry()?;
        crate::database::coordinated::read_receipt(
            &self.filesystem,
            &self.root,
            self.default.identity(),
            transaction,
        )
    }

    pub(crate) fn pin_pitr_catalog(&self) -> Result<()> {
        self.lock_registry()?.pitr = true;
        Ok(())
    }

    /// Доступ к старому default Database API без изменения существующего каталога.
    /// Независимый close запрещает новые операции группы, но не освобождает
    /// её корневую блокировку: завершите группу через ColumnFamilies::close.
    #[must_use]
    pub fn default_database(&self) -> &Database {
        &self.default
    }

    /// Возвращает зарегистрированные families, включая default (ID 0).
    pub fn list(&self) -> Result<Vec<ColumnFamilyInfo>> {
        self.ensure_open()?;
        let state = self.lock_registry()?;
        let mut entries = vec![ColumnFamilyInfo {
            id: ColumnFamilyId::DEFAULT,
            name: "default".to_owned(),
        }];
        for (&id, name) in &state.data.names {
            entries.push(ColumnFamilyInfo {
                id: ColumnFamilyId::new(id),
                name: name.clone(),
            });
        }
        Ok(entries)
    }

    /// Фиксирует каталог и видимость всех families в одну логическую точку.
    ///
    /// Запись может продолжаться после захвата. Созданные позже families не
    /// входят в снимок. Пока снимок жив, drop_family и close группы возвращают
    /// Busy. Прямой вызов close через default_database не поддерживается
    /// во время работы со снимком.
    pub fn snapshot_all(&self) -> Result<ColumnFamiliesSnapshot> {
        self.snapshot_all_bounded(MAX_FAMILIES + 1)
    }

    /// Проверяет число семейств до открытия дочерних баз.
    pub fn snapshot_all_bounded(&self, max_families: usize) -> Result<ColumnFamiliesSnapshot> {
        let mut registry = self.lock_registry()?;
        let count = registry.data.names.len() + 1;
        if count > max_families {
            return Err(Error::ResourceLimit {
                resource: "archive_families",
                limit: max_families as u64,
                observed: count as u64,
            });
        }
        if registry.data.names.len() > self.max_open_named {
            return Err(Error::ResourceLimit {
                resource: "open_named_families",
                limit: self.max_open_named as u64,
                observed: registry.data.names.len() as u64,
            });
        }
        let mut infos = vec![ColumnFamilyInfo {
            id: ColumnFamilyId::DEFAULT,
            name: "default".to_owned(),
        }];
        infos.extend(
            registry
                .data
                .names
                .iter()
                .map(|(&id, name)| ColumnFamilyInfo {
                    id: ColumnFamilyId::new(id),
                    name: name.clone(),
                }),
        );
        let previously_open: BTreeSet<_> = registry.opened.keys().copied().collect();
        let captured = (|| {
            let databases = infos
                .iter()
                .map(|info| self.resolve_locked(info.id, &mut registry))
                .collect::<Result<Vec<_>>>()?;
            let snapshots = Database::capture_family_snapshots(&databases)?;
            Ok((databases, snapshots))
        })();
        let (databases, snapshots) = match captured {
            Ok(captured) => captured,
            Err(error) => {
                // An unsuccessful capture must not retain newly opened handles.
                // Keep a handle only if its close itself failed, for safe retry.
                registry.opened.retain(|id, database| {
                    previously_open.contains(id) || database.close().is_err()
                });
                return Err(error);
            }
        };
        Ok(ColumnFamiliesSnapshot {
            entries: infos
                .into_iter()
                .zip(databases)
                .zip(snapshots)
                .map(|((info, database), snapshot)| (info, database, snapshot))
                .collect(),
            _catalog_pin: Arc::clone(&self.snapshot_pin),
        })
    }

    /// Создаёт family с уникальным именем и невозобновляемым числовым ID.
    ///
    /// До публикации registry сначала полностью инициализируется дочерняя база.
    /// Каталог от прерванного создания остаётся orphan и никогда не переиспользуется.
    pub fn create(&self, name: &str) -> Result<ColumnFamilyId> {
        self.ensure_writable()?;
        validate_name(name)?;
        let mut state = self.lock_registry()?;
        if state.pitr {
            return Err(Error::invalid_argument(
                "pitr",
                "состав семейств фиксирован на срок архива",
            ));
        }
        if name == "default" || state.data.names.values().any(|value| value == name) {
            return Err(Error::invalid_argument(
                "column_family_name",
                "family с этим именем уже существует",
            ));
        }
        if state.data.names.len() >= MAX_FAMILIES {
            return Err(Error::ResourceLimit {
                resource: "column_families",
                limit: u64::try_from(MAX_FAMILIES).unwrap_or(u64::MAX),
                observed: u64::try_from(state.data.names.len().saturating_add(1))
                    .unwrap_or(u64::MAX),
            });
        }

        // Публикуем пустой каталог ДО первого создания child. После сбоя
        // незарегистрированный child можно однозначно считать orphan.
        let filesystem = &self.filesystem;
        if state.data.next_id == 1
            && !entry_exists(&registry_dir(&self.root).join(REGISTRY_NAME))?
            && let Err(error) = persist_registry(&self.root, &state.data, filesystem)
        {
            state.registry_uncertain = true;
            return Err(error);
        }

        // Если процесс упал до записи registry, существующий orphan-каталог
        // никогда не должен стать новой зарегистрированной family.
        let mut candidate = state.data.next_id;
        loop {
            let next = candidate.checked_add(1).ok_or(Error::ResourceLimit {
                resource: "column_family_id",
                limit: u64::from(u32::MAX - 1),
                observed: u64::from(candidate),
            })?;
            if !entry_exists(&family_path(&self.root, candidate))? {
                let mut proposed = state.data.clone();
                proposed.next_id = next;
                proposed.names.insert(candidate, name.to_owned());

                let mut child_options = self.options.clone();
                child_options.read_only = false;
                child_options.error_if_exists = false;
                child_options.create_if_missing = true;
                self.ensure_open_slot(&mut state)?;
                let child = self.open_child(&family_path(&self.root, candidate), child_options)?;
                child.close()?;
                drop(child);
                if let Err(error) = persist_registry(&self.root, &proposed, filesystem) {
                    // rename мог завершиться до ошибки sync. Не позволяем
                    // следующей операции использовать устаревший каталог.
                    state.registry_uncertain = true;
                    return Err(error);
                }
                state.data = proposed;
                return Ok(ColumnFamilyId::new(candidate));
            }
            candidate = next;
        }
    }

    /// Логически удаляет family. Её каталог сохраняется как orphan для безопасной
    /// диагностики, автоматической очистки без подтверждения происхождения нет.
    ///
    /// Физические ID никогда не переиспользуются. Default family удалить нельзя.
    pub fn drop_family(&self, id: ColumnFamilyId) -> Result<()> {
        self.ensure_writable()?;
        if id == ColumnFamilyId::DEFAULT {
            return Err(Error::invalid_argument(
                "column_family",
                "default family не может быть удалена",
            ));
        }
        let mut state = self.lock_registry()?;
        if state.pitr {
            return Err(Error::invalid_argument(
                "pitr",
                "состав семейств фиксирован на срок архива",
            ));
        }
        self.ensure_no_group_snapshot()?;
        if !state.data.names.contains_key(&id.get()) {
            return Err(unknown_family(id));
        }
        // Sync/close precedes registry removal. Failure keeps the family active.
        if let Some(child) = state.opened.get(&id.get()) {
            child.close()?;
        }
        state.opened.remove(&id.get());
        let mut proposed = state.data.clone();
        proposed.names.remove(&id.get());
        if let Err(error) = persist_registry(&self.root, &proposed, &self.filesystem) {
            state.registry_uncertain = true;
            return Err(error);
        }
        state.data = proposed;
        Ok(())
    }

    /// Записывает ключ в выбранную family.
    pub fn put(
        &self,
        id: ColumnFamilyId,
        key: impl AsRef<[u8]>,
        value: impl AsRef<[u8]>,
        options: WriteOptions,
    ) -> Result<()> {
        self.resolve(id)?.put(key, value, options)
    }

    /// Добавляет tombstone в выбранную family.
    pub fn delete(
        &self,
        id: ColumnFamilyId,
        key: impl AsRef<[u8]>,
        options: WriteOptions,
    ) -> Result<()> {
        self.resolve(id)?.delete(key, options)
    }

    /// Persists an MVCC interval in one family without enumerating keys.
    pub fn delete_range_native(
        &self,
        id: ColumnFamilyId,
        start: impl AsRef<[u8]>,
        end: impl AsRef<[u8]>,
        options: WriteOptions,
    ) -> Result<()> {
        self.resolve(id)?.delete_range_native(start, end, options)
    }

    /// Snapshot-validated native range mutation in one family.
    pub fn delete_range_native_if_snapshot(
        &self,
        id: ColumnFamilyId,
        start: impl AsRef<[u8]>,
        end: impl AsRef<[u8]>,
        snapshot: &Snapshot,
        options: WriteOptions,
    ) -> Result<()> {
        self.resolve(id)?
            .delete_range_native_if_snapshot(start, end, snapshot, options)
    }

    /// Atomic bounded point-tombstone range deletion in one family.
    pub fn delete_range_bounded<R: RangeBounds<Vec<u8>>>(
        &self,
        id: ColumnFamilyId,
        range: R,
        max_keys: usize,
        options: WriteOptions,
    ) -> Result<usize> {
        self.resolve(id)?
            .delete_range_bounded(range, max_keys, options)
    }

    /// Alias for bounded atomic range deletion in one family.
    pub fn delete_range<R: RangeBounds<Vec<u8>>>(
        &self,
        id: ColumnFamilyId,
        range: R,
        max_keys: usize,
        options: WriteOptions,
    ) -> Result<usize> {
        self.delete_range_bounded(id, range, max_keys, options)
    }

    /// Атомарно применяет обычный WriteBatch внутри одной family.
    ///
    /// Для mixed-family batch нет общего WAL boundary: каждая family имеет
    /// собственный WAL. `WriteBatch::put_cf` здесь намеренно не используется.
    pub fn write(
        &self,
        id: ColumnFamilyId,
        batch: WriteBatch,
        options: WriteOptions,
    ) -> Result<()> {
        self.resolve(id)?.write(batch, options)
    }

    /// Возвращает последнее значение ключа выбранной family.
    pub fn get(&self, id: ColumnFamilyId, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>> {
        self.resolve(id)?.get(key)
    }

    /// Snapshot-aware point lookup внутри одной family.
    pub fn get_with_options(
        &self,
        id: ColumnFamilyId,
        key: impl AsRef<[u8]>,
        options: ReadOptions,
    ) -> Result<Option<Vec<u8>>> {
        self.resolve(id)?.get_with_options(key, options)
    }

    /// Snapshot конкретной family, неприменимый к другой family.
    pub fn snapshot(&self, id: ColumnFamilyId) -> Result<Snapshot> {
        self.resolve(id)?.snapshot()
    }

    /// Optimistic snapshot-isolation transaction в пределах одной family.
    pub fn begin_transaction(&self, id: ColumnFamilyId) -> Result<Transaction> {
        self.resolve(id)?.begin_transaction()
    }

    /// Выбирает isolation level для транзакции одной family.
    pub fn begin_transaction_with_isolation(
        &self,
        id: ColumnFamilyId,
        isolation: crate::TransactionIsolation,
    ) -> Result<Transaction> {
        self.resolve(id)?
            .begin_transaction_with_isolation(isolation)
    }

    /// Forward scan одной family, не объединяет unrelated keyspaces.
    pub fn scan<R>(&self, id: ColumnFamilyId, range: R, options: ReadOptions) -> Result<DbIterator>
    where
        R: RangeBounds<Vec<u8>>,
    {
        self.resolve(id)?.scan(range, options)
    }

    /// Flush только выбранной family.
    pub fn flush(&self, id: ColumnFamilyId) -> Result<()> {
        self.resolve(id)?.flush()
    }

    /// Метрики point-read SST handles конкретной family, не глобальная FD квота.
    pub fn table_handle_stats(&self, id: ColumnFamilyId) -> Result<TableHandleStats> {
        self.resolve(id)?.table_handle_stats()
    }

    /// Leveled compaction выбранной family.
    pub fn compact_range(
        &self,
        id: ColumnFamilyId,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Result<()> {
        self.resolve(id)?.compact_range(start, end)
    }

    /// Проверяет выбранную family, включая открытие и восстановление WAL.
    pub fn verify(&self, id: ColumnFamilyId, options: VerifyOptions) -> Result<VerifyReport> {
        let mut state = self.lock_registry()?;
        if id == ColumnFamilyId::DEFAULT {
            return self.default.verify(options);
        }
        if let Some(database) = state.opened.get(&id.get()) {
            return database.verify(options);
        }
        if !state.data.names.contains_key(&id.get()) {
            return Err(unknown_family(id));
        }
        self.ensure_open_slot(&mut state)?;
        let database = self.open_registered_child(id, &state)?;
        let result = database.verify(options);
        let closing = database.close();
        let report = result?;
        closing?;
        Ok(report)
    }

    /// Coordinated physical copy of all active families, preserving IDs,
    /// registry allocation frontier and persisted database identities.
    /// Requires enough resident slots and shared resources for all families.
    pub fn physical_checkpoint(
        &self,
        target: impl AsRef<Path>,
        limits: crate::PhysicalCheckpointLimits,
    ) -> Result<crate::PhysicalCheckpointReport> {
        let mut state = self.lock_registry()?;
        if state.data.names.len() > self.max_open_named {
            return Err(Error::ResourceLimit {
                resource: "open_named_families",
                limit: self.max_open_named as u64,
                observed: state.data.names.len() as u64,
            });
        }
        let ids = std::iter::once(ColumnFamilyId::DEFAULT)
            .chain(state.data.names.keys().copied().map(ColumnFamilyId::new))
            .collect::<Vec<_>>();
        let mut options = self.options.clone();
        options.read_only = true;
        options.create_if_missing = false;
        options.error_if_exists = false;
        // Hold the catalog mutex through publication: IDs cannot be created,
        // dropped or reused while capturing the physical view.
        crate::physical_checkpoint::stage_checkpoint(
            &self.root,
            target.as_ref(),
            &self.filesystem,
            limits,
            |stage, copy| {
                let previously_open: BTreeSet<_> = state.opened.keys().copied().collect();
                let result = (|| {
                    let databases = ids
                        .iter()
                        .map(|id| self.resolve_locked(*id, &mut state))
                        .collect::<Result<Vec<_>>>()?;
                    let entries = ids
                        .iter()
                        .zip(&databases)
                        .map(|(&id, db)| {
                            let path = if id == ColumnFamilyId::DEFAULT {
                                stage.to_owned()
                            } else {
                                family_path(stage, id.get())
                            };
                            (id, db.as_ref(), path)
                        })
                        .collect::<Vec<_>>();
                    Database::copy_family_checkpoints(&entries, copy)?;
                    if state.data.next_id > 1
                        || entry_exists(&registry_dir(&self.root).join(REGISTRY_NAME))?
                    {
                        let dir = registry_dir(stage);
                        copy.filesystem.create_dir_all(&dir)?;
                        copy.write_registry(
                            &dir.join(REGISTRY_NAME),
                            &encode_registry(&state.data)?,
                        )?;
                        copy.filesystem.sync_directory(&dir)?;
                    }
                    Ok(())
                })();
                // Reclaim newly opened handles before readback (which has its
                // own descriptor and memtable budgets). Keep any failed close
                // resident, and report it rather than publishing silently.
                let newly_open: Vec<_> = state
                    .opened
                    .keys()
                    .copied()
                    .filter(|id| !previously_open.contains(id))
                    .collect();
                for id in newly_open {
                    if !Self::evict_one(&mut state, id)? {
                        return Err(Error::Busy {
                            reason: "checkpoint child still pinned".to_owned(),
                        });
                    }
                }
                result
            },
            |stage, report| {
                let restored = Self::open_managed(stage, options, self.filesystem.clone())?;
                let actual = restored.list()?;
                if actual.len() != report.families.len() {
                    return Err(Error::corruption(
                        "physical checkpoint",
                        "registry count mismatch",
                    ));
                }
                for (info, expected) in actual.iter().zip(&report.families) {
                    if info.id != expected.id {
                        return Err(Error::corruption(
                            "physical checkpoint",
                            "family ID mismatch",
                        ));
                    }
                    let snapshot = restored.snapshot(info.id)?;
                    if snapshot.database_id() != expected.database_id
                        || snapshot.sequence() != expected.sequence
                    {
                        return Err(Error::corruption(
                            "physical checkpoint",
                            "family identity/sequence mismatch",
                        ));
                    }
                    drop(snapshot);
                    restored.verify(info.id, VerifyOptions::deep())?;
                    restored.release_idle(1)?;
                }
                restored.close()
            },
        )
    }

    /// Number of registered and currently resident children.
    pub fn residency(&self) -> Result<FamilyResidency> {
        let state = self.lock_registry()?;
        Ok(FamilyResidency {
            registered_named: state.data.names.len(),
            open_named: state.opened.len(),
            max_open_named: self.max_open_named,
        })
    }

    /// Close up to max_count idle named handles. Active operations, snapshots,
    /// transactions and iterators are never invalidated. No directory is deleted.
    pub fn release_idle(&self, max_count: usize) -> Result<Vec<ColumnFamilyId>> {
        let mut state = self.lock_registry()?;
        let mut released = Vec::new();
        let candidates: Vec<_> = state.opened.keys().copied().collect();
        for id in candidates {
            if released.len() == max_count {
                break;
            }
            if Self::evict_one(&mut state, id)? {
                released.push(ColumnFamilyId::new(id));
            }
        }
        Ok(released)
    }

    /// Serialize a bounded number of maintenance jobs over the catalog,
    /// starting after the given ID, default first. No cross-family atomicity:
    /// on error earlier completed jobs remain committed. Callers may retry.
    pub fn maintain(
        &self,
        action: FamilyMaintenance,
        after: Option<ColumnFamilyId>,
        max_families: usize,
    ) -> Result<FamilyMaintenanceBatchReport> {
        self.ensure_writable()?;
        if max_families == 0 {
            return Err(Error::invalid_argument(
                "max_families",
                "должно быть больше нуля",
            ));
        }
        let mut state = self.lock_registry()?;
        let ids = std::iter::once(0)
            .chain(state.data.names.keys().copied())
            .filter(|id| after.is_none_or(|after| *id > after.get()))
            .take(max_families.saturating_add(1))
            .collect::<Vec<_>>();
        let mut completed = Vec::new();
        for &id in ids.iter().take(max_families) {
            let id = ColumnFamilyId::new(id);
            let database = self.resolve_locked(id, &mut state)?;
            match action {
                FamilyMaintenance::Flush => database.flush()?,
                FamilyMaintenance::Compact => database.compact_range(None, None)?,
                FamilyMaintenance::CheckpointManifest => {
                    database.checkpoint_manifest()?;
                }
                FamilyMaintenance::CleanupObsolete => {
                    database.cleanup_obsolete_sstables()?;
                }
            }
            completed.push(id);
        }
        let next_after = if ids.len() > completed.len() {
            completed.last().copied()
        } else {
            None
        };
        Ok(FamilyMaintenanceBatchReport {
            completed,
            next_after,
        })
    }

    /// Service the whole catalog with a bounded preflight and independent reports.
    /// Errors in one family do not roll back or prevent work in other families.
    pub fn maintain_all(
        &self,
        action: FamilyMaintenance,
        max_families: usize,
    ) -> Result<Vec<FamilyMaintenanceReport>> {
        self.ensure_writable()?;
        let mut state = self.lock_registry()?;
        let count = state.data.names.len() + 1;
        if count > max_families {
            return Err(Error::ResourceLimit {
                resource: "maintenance_families",
                limit: max_families as u64,
                observed: count as u64,
            });
        }
        let mut infos = vec![ColumnFamilyInfo {
            id: ColumnFamilyId::DEFAULT,
            name: "default".to_owned(),
        }];
        infos.extend(state.data.names.iter().map(|(&id, name)| ColumnFamilyInfo {
            id: ColumnFamilyId::new(id),
            name: name.clone(),
        }));
        let mut reports = Vec::with_capacity(count);
        for family in infos {
            let was_open = state.opened.contains_key(&family.id.get());
            let mut result = self.resolve_locked(family.id, &mut state).and_then(|db| {
                match action {
                    FamilyMaintenance::Flush => db.flush()?,
                    FamilyMaintenance::Compact => db.compact_range(None, None)?,
                    FamilyMaintenance::CheckpointManifest => {
                        db.checkpoint_manifest()?;
                    }
                    FamilyMaintenance::CleanupObsolete => {
                        db.cleanup_obsolete_sstables()?;
                    }
                }
                db.maintenance_stats()
            });
            if !was_open && family.id != ColumnFamilyId::DEFAULT {
                let closed = Self::evict_one(&mut state, family.id.get());
                if result.is_ok()
                    && let Err(error) = closed
                {
                    result = Err(error);
                }
            }
            reports.push(FamilyMaintenanceReport { family, result });
        }
        Ok(reports)
    }

    fn evict_one(state: &mut RegistryState, id: u32) -> Result<bool> {
        if state.pitr {
            return Ok(false);
        }
        let Some(database) = state.opened.get(&id) else {
            return Ok(false);
        };
        if Arc::strong_count(database) != 1 || !database.close_if_idle()? {
            return Ok(false);
        }
        state.opened.remove(&id);
        Ok(true)
    }

    fn ensure_open_slot(&self, state: &mut RegistryState) -> Result<()> {
        if state.opened.len() < self.max_open_named {
            return Ok(());
        }
        let candidates: Vec<_> = state.opened.keys().copied().collect();
        for id in candidates {
            if Self::evict_one(state, id)? {
                return Ok(());
            }
        }
        Err(Error::ResourceLimit {
            resource: "open_named_families",
            limit: self.max_open_named as u64,
            observed: state.opened.len().saturating_add(1) as u64,
        })
    }

    /// Синхронизирует все открытые families перед освобождением корневого lock.
    /// При первой ошибке сохраняет состояние для retry.
    pub fn close(&self) -> Result<()> {
        // The registry mutex serializes close with create/drop/open.
        // Re-check while holding the lock so concurrent close remains idempotent.
        let mut state = self.registry.lock().map_err(|_| Error::InternalInvariant {
            invariant: "I-CF-REGISTRY-MUTEX",
            reason: "column family registry mutex poisoned".to_owned(),
        })?;
        if self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.ensure_no_group_snapshot()?;
        for child in state.opened.values() {
            child.close()?;
        }
        self.default.close()?;
        self.closed.store(true, Ordering::SeqCst);
        state.root_lock.take();
        Ok(())
    }

    fn resolve(&self, id: ColumnFamilyId) -> Result<Arc<Database>> {
        let mut state = self.lock_registry()?;
        self.resolve_locked(id, &mut state)
    }

    fn resolve_locked(
        &self,
        id: ColumnFamilyId,
        state: &mut RegistryState,
    ) -> Result<Arc<Database>> {
        if id == ColumnFamilyId::DEFAULT {
            return Ok(Arc::clone(&self.default));
        }
        if let Some(database) = state.opened.get(&id.get()) {
            return Ok(Arc::clone(database));
        }
        if !state.data.names.contains_key(&id.get()) {
            return Err(unknown_family(id));
        }
        self.ensure_open_slot(state)?;
        let database = Arc::new(self.open_registered_child(id, state)?);
        state.opened.insert(id.get(), Arc::clone(&database));
        Ok(database)
    }

    fn open_registered_child(&self, id: ColumnFamilyId, state: &RegistryState) -> Result<Database> {
        if !state.data.names.contains_key(&id.get()) {
            return Err(unknown_family(id));
        }
        let path = family_path(&self.root, id.get());
        reject_symlink(&path)?;
        if !path.is_dir() || !path.join("CURRENT").is_file() || !path.join("IDENTITY").is_file() {
            return Err(Error::corruption(
                "column family",
                format!(
                    "зарегистрированная family {} отсутствует или не инициализирована",
                    id.get()
                ),
            ));
        }
        let mut options = self.options.clone();
        options.create_if_missing = false;
        options.error_if_exists = false;
        self.open_child(&path, options)
    }

    fn open_child(&self, path: &Path, options: Options) -> Result<Database> {
        Database::open_with_managed_fs(path, options, self.filesystem.clone())
    }

    // Called while holding the registry mutex: no new group snapshot can
    // acquire a catalog pin until this lifecycle operation finishes.
    fn ensure_no_group_snapshot(&self) -> Result<()> {
        if Arc::strong_count(&self.snapshot_pin) > 1 {
            return Err(Error::Busy {
                reason: "активен согласованный снимок Column Families".to_owned(),
            });
        }
        Ok(())
    }

    fn ensure_open(&self) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Error::Closed);
        }
        self.default.ensure_catalog_open()
    }

    fn ensure_writable(&self) -> Result<()> {
        self.ensure_open()?;
        if self.options.read_only {
            return Err(Error::ReadOnly);
        }
        Ok(())
    }

    fn lock_registry(&self) -> Result<MutexGuard<'_, RegistryState>> {
        let state = self.registry.lock().map_err(|_| Error::InternalInvariant {
            invariant: "I-CF-REGISTRY-MUTEX",
            reason: "column family registry mutex poisoned".to_owned(),
        })?;
        // An operation may have passed ensure_open before concurrent close
        // obtained the mutex. Do not allow registry mutations after close.
        self.ensure_open()?;
        if state.registry_uncertain {
            return Err(Error::corruption(
                "CF registry",
                "неопределённый результат публикации реестра; закройте и повторно откройте группу",
            ));
        }
        Ok(state)
    }
}

fn unknown_family(id: ColumnFamilyId) -> Error {
    Error::invalid_argument(
        "column_family",
        format!("family id {} не зарегистрирована", id.get()),
    )
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(Error::invalid_argument(
            "column_family_name",
            "имя должно содержать 1–64 ASCII букв/цифр, '-' или '_'",
        ));
    }
    Ok(())
}

pub(crate) fn registry_dir(root: &Path) -> PathBuf {
    root.join(REGISTRY_DIRECTORY)
}

pub(crate) fn family_path(root: &Path, id: u32) -> PathBuf {
    registry_dir(root).join(format!("CF-{id:010}"))
}

fn entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(Error::io("stat_cf_path", Some(path.to_path_buf()), source)),
    }
}

/// Подмена зарезервированных путей symlink не должна переносить storage I/O
/// за пределы каталога базы. Даже dangling symlink считается занятым путём.
fn reject_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(Error::corruption(
            "column family path",
            format!("символьная ссылка недопустима: {}", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(Error::io("stat_cf_path", Some(path.to_path_buf()), source)),
    }
}

fn load_registry(root: &Path, filesystem: &ManagedFs) -> Result<RegistryData> {
    reject_symlink(&registry_dir(root))?;
    let path = registry_dir(root).join(REGISTRY_NAME);
    reject_symlink(&path)?;
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let directory = registry_dir(root);
            match fs::read_dir(&directory) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = entry.map_err(|source| {
                            Error::io("read_cf_directory", Some(directory.clone()), source)
                        })?;
                        let name = entry.file_name();
                        if name
                            .to_str()
                            .is_some_and(|name| name.starts_with("CF-") || name == REGISTRY_TEMP)
                        {
                            return Err(Error::corruption(
                                "CF registry",
                                "REGISTRY отсутствует при существующих артефактах families; требуется диагностика",
                            ));
                        }
                    }
                }
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(Error::io("read_cf_directory", Some(directory), source));
                }
            }
            return Ok(RegistryData::default());
        }
        Err(source) => return Err(Error::io("stat_cf_registry", Some(path), source)),
    };
    if metadata.len() > MAX_REGISTRY_BYTES {
        return Err(Error::ResourceLimit {
            resource: "column_family_registry",
            limit: MAX_REGISTRY_BYTES,
            observed: metadata.len(),
        });
    }
    let file = filesystem.open_sequential(&path)?;
    let mut bytes = Vec::new();
    file.take(MAX_REGISTRY_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| Error::io("read_cf_registry", Some(path), source))?;
    if bytes.len() as u64 > MAX_REGISTRY_BYTES {
        return Err(Error::ResourceLimit {
            resource: "column_family_registry",
            limit: MAX_REGISTRY_BYTES,
            observed: bytes.len() as u64,
        });
    }
    decode_registry(&bytes)
}

fn persist_registry(root: &Path, data: &RegistryData, fs: &ManagedFs) -> Result<()> {
    let directory = registry_dir(root);
    reject_symlink(&directory)?;
    fs.create_dir_all(&directory)?;
    let path = directory.join(REGISTRY_TEMP);
    reject_symlink(&path)?;
    reject_symlink(&directory.join(REGISTRY_NAME))?;
    let bytes = encode_registry(data)?;
    let mut file = fs.create_writable(&path)?;
    file.write_all(&bytes)
        .map_err(|source| Error::io("write_cf_registry", Some(path.clone()), source))?;
    file.sync_all()
        .map_err(|source| Error::io("sync_cf_registry", Some(path.clone()), source))?;
    drop(file);
    fs.rename_atomic(&path, &directory.join(REGISTRY_NAME))?;
    fs.sync_directory(&directory)?;
    fs.sync_directory(root)
}

fn encode_registry(data: &RegistryData) -> Result<Vec<u8>> {
    if data.names.len() > MAX_FAMILIES {
        return Err(Error::corruption("CF registry", "слишком много families"));
    }
    let mut bytes = Vec::with_capacity(256);
    bytes.extend_from_slice(REGISTRY_MAGIC);
    bytes.extend_from_slice(&REGISTRY_VERSION.to_le_bytes());
    bytes.extend_from_slice(&data.next_id.to_le_bytes());
    let count = u32::try_from(data.names.len())
        .map_err(|_| Error::corruption("CF registry", "число families переполнено"))?;
    bytes.extend_from_slice(&count.to_le_bytes());
    for (&id, name) in &data.names {
        validate_name(name)?;
        let len = u8::try_from(name.len())
            .map_err(|_| Error::corruption("CF registry", "имя слишком длинное"))?;
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.push(len);
        bytes.extend_from_slice(name.as_bytes());
    }
    let checksum = crc32c(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_REGISTRY_BYTES {
        return Err(Error::ResourceLimit {
            resource: "column_family_registry",
            limit: MAX_REGISTRY_BYTES,
            observed: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        });
    }
    Ok(bytes)
}

fn decode_registry(bytes: &[u8]) -> Result<RegistryData> {
    const HEADER: usize = 8 + 4 + 4 + 4;
    if bytes.len() < HEADER + 4 || bytes.get(..8) != Some(REGISTRY_MAGIC.as_slice()) {
        return Err(Error::corruption("CF registry", "неверный header"));
    }
    let payload_end = bytes.len() - 4;
    let stored = u32::from_le_bytes(
        bytes[payload_end..]
            .try_into()
            .map_err(|_| Error::corruption("CF registry", "усечён checksum"))?,
    );
    if crc32c(&bytes[..payload_end]) != stored {
        return Err(Error::corruption("CF registry", "CRC32C mismatch"));
    }
    let version = read_u32(bytes, 8)?;
    if version != REGISTRY_VERSION {
        return Err(Error::UnsupportedFormat {
            component: "CF registry",
            found: version,
            minimum_supported: REGISTRY_VERSION,
            maximum_supported: REGISTRY_VERSION,
        });
    }
    let next_id = read_u32(bytes, 12)?;
    let count = usize::try_from(read_u32(bytes, 16)?)
        .map_err(|_| Error::corruption("CF registry", "некорректное число записей"))?;
    if next_id == 0 || count > MAX_FAMILIES {
        return Err(Error::corruption("CF registry", "неверный next_id/count"));
    }
    let mut offset = HEADER;
    let mut names = BTreeMap::new();
    let mut seen_names = BTreeSet::new();
    for _ in 0..count {
        let id = read_u32(bytes, offset)?;
        offset = offset
            .checked_add(4)
            .ok_or_else(|| Error::corruption("CF registry", "offset overflow"))?;
        let len = usize::from(
            *bytes
                .get(offset)
                .ok_or_else(|| Error::corruption("CF registry", "усечён name length"))?,
        );
        offset += 1;
        let end = offset
            .checked_add(len)
            .ok_or_else(|| Error::corruption("CF registry", "name offset overflow"))?;
        if end > payload_end {
            return Err(Error::corruption("CF registry", "усечено имя"));
        }
        let name = std::str::from_utf8(&bytes[offset..end])
            .map_err(|_| Error::corruption("CF registry", "имя не ASCII/UTF-8"))?;
        validate_name(name).map_err(|_| Error::corruption("CF registry", "недопустимое имя"))?;
        if id == 0
            || id >= next_id
            || name == "default"
            || names.insert(id, name.to_owned()).is_some()
            || !seen_names.insert(name.to_owned())
        {
            return Err(Error::corruption(
                "CF registry",
                "повтор/неверный family ID или name",
            ));
        }
        offset = end;
    }
    if offset != payload_end {
        return Err(Error::corruption(
            "CF registry",
            "лишние bytes после records",
        ));
    }
    Ok(RegistryData { next_id, names })
}

fn read_u32(bytes: &[u8], start: usize) -> Result<u32> {
    let end = start
        .checked_add(4)
        .ok_or_else(|| Error::corruption("CF registry", "offset overflow"))?;
    let raw: [u8; 4] = bytes
        .get(start..end)
        .ok_or_else(|| Error::corruption("CF registry", "усечено u32"))?
        .try_into()
        .map_err(|_| Error::corruption("CF registry", "неверный u32"))?;
    Ok(u32::from_le_bytes(raw))
}

use forgedb_core::crc32c;

#[cfg(test)]
mod tests {
    #[test]
    fn catalog_atomic_commit_crash_boundaries() -> Result<()> {
        use super::*;
        use crate::fault::{Action, Faults, Op};
        const PATH: &str = "FORGEDB_TEST_ATOMIC_CATALOG_PATH";
        const CASE: &str = "FORGEDB_TEST_ATOMIC_CATALOG_CASE";
        fn payload(value: &[u8]) -> Result<WriteBatch> {
            let mut batch = WriteBatch::new();
            batch.put(b"key", value)?;
            Ok(batch)
        }
        if let Some(path) = std::env::var_os(PATH) {
            let case =
                std::env::var(CASE).map_err(|_| Error::corruption("test", "missing crash case"))?;
            let faults = Arc::new(Faults::default());
            let group = ColumnFamilies::open_managed(
                PathBuf::from(path),
                Options::default(),
                ManagedFs(None, Some(faults.clone())),
            )?;
            let family = ColumnFamilyId::new(1);
            // Resolve participant before arming so opening never consumes a fault.
            group.get(family, b"key")?;
            let (op, prefix, skip) = match case.as_str() {
                "prepared" => (Op::Sync, "COORDINATOR", 1),
                "root-fenced" => (Op::Rename, "IDENTITY", 0),
                "all-fenced" => (Op::Rename, "IDENTITY", 1),
                "commit" | "commit-missing" => (Op::Sync, "COORDINATOR", 2),
                "receipt" => (Op::Rename, ".forgedb-last-transaction", 0),
                "one-install" => (Op::Sync, "WAL-", 4),
                "one-cleared" => (Op::Rename, "IDENTITY", 2),
                "root-cleared" => (Op::Rename, "IDENTITY", 3),
                _ => return Err(Error::corruption("test", "unknown crash case")),
            };
            faults.arm(op, prefix, skip, Action::ExitAfter);
            group.write_atomic(vec![
                (ColumnFamilyId::DEFAULT, payload(b"new")?),
                (family, payload(b"new")?),
            ])?;
            return Err(Error::corruption(
                "test",
                format!("fault not reached: {case}"),
            ));
        }
        for (case, committed) in [
            ("prepared", false),
            ("root-fenced", false),
            ("all-fenced", false),
            ("commit", true),
            ("commit-missing", true),
            ("receipt", true),
            ("one-install", true),
            ("one-cleared", true),
            ("root-cleared", true),
        ] {
            let root = std::env::temp_dir().join(format!(
                "forgedb-atomic-{case}-{}",
                crate::DatabaseId::random()
            ));
            let group = ColumnFamilies::open(&root, Options::default())?;
            let family = group.create("named")?;
            group.write(
                ColumnFamilyId::DEFAULT,
                payload(b"old")?,
                WriteOptions::sync(),
            )?;
            group.write(family, payload(b"old")?, WriteOptions::sync())?;
            group.flush(ColumnFamilyId::DEFAULT)?;
            group.flush(family)?;
            group.close()?;
            drop(group);
            let exe =
                std::env::current_exe().map_err(|source| Error::io("test_exe", None, source))?;
            let status = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "column_families::tests::catalog_atomic_commit_crash_boundaries",
                ])
                .env(PATH, &root)
                .env(CASE, case)
                .status()
                .map_err(|source| Error::io("test_child", None, source))?;
            assert_eq!(status.code(), Some(91), "{case}");
            if case != "prepared" && case != "root-cleared" {
                assert!(Database::open(&root, Options::default()).is_err(), "{case}");
            }
            let (_, fence) = forgedb_fs::read_catalog_identity(&ManagedFs::default(), &root)?;
            if case == "commit-missing" {
                let transaction =
                    fence.ok_or_else(|| Error::corruption("test", "missing root fence"))?;
                let participant = crate::database::coordinated::stage_path(&root, transaction)
                    .join("P-0000000001");
                fs::remove_dir_all(&participant).map_err(|source| {
                    Error::io("test_remove_participant", Some(participant), source)
                })?;
                assert!(ColumnFamilies::open(&root, Options::default()).is_err());
                assert!(Database::open(&root, Options::default()).is_err());
                fs::remove_dir_all(&root)
                    .map_err(|source| Error::io("test_cleanup", Some(root), source))?;
                continue;
            }
            let group = ColumnFamilies::open(&root, Options::default())?;
            if let Some(transaction) = fence {
                let outcome = if committed {
                    crate::CatalogTransactionOutcome::Committed
                } else {
                    crate::CatalogTransactionOutcome::Aborted
                };
                assert_eq!(
                    group.catalog_transaction_outcome(transaction)?,
                    Some(outcome),
                    "{case}"
                );
            }
            let expected = if committed { b"new" } else { b"old" };
            assert_eq!(
                group.get(ColumnFamilyId::DEFAULT, b"key")?,
                Some(expected.to_vec()),
                "{case}"
            );
            assert_eq!(
                group.get(family, b"key")?,
                Some(expected.to_vec()),
                "{case}"
            );
            group.close()?;
            drop(group);
            let reopened = ColumnFamilies::open(&root, Options::default())?;
            assert_eq!(
                reopened.get(family, b"key")?,
                Some(expected.to_vec()),
                "{case}"
            );
            reopened.close()?;
            drop(reopened);
            fs::remove_dir_all(&root)
                .map_err(|source| Error::io("test_cleanup", Some(root), source))?;
        }
        Ok(())
    }

    use super::*;

    #[test]
    fn registry_rejects_damage_and_duplicate_names() -> Result<()> {
        let mut data = RegistryData {
            next_id: 3,
            ..RegistryData::default()
        };
        data.names.insert(1, "events".to_owned());
        data.names.insert(2, "sessions".to_owned());
        let bytes = encode_registry(&data)?;
        let restored = decode_registry(&bytes)?;
        assert_eq!(restored.next_id, 3);
        assert_eq!(restored.names, data.names);
        let mut damaged = bytes.clone();
        damaged[20] ^= 0x80;
        assert!(matches!(
            decode_registry(&damaged),
            Err(Error::Corruption { .. })
        ));
        let mut future = bytes.clone();
        future[8..12].copy_from_slice(&2_u32.to_le_bytes());
        let end = future.len() - 4;
        let checksum = crc32c(&future[..end]);
        future[end..].copy_from_slice(&checksum.to_le_bytes());
        assert!(matches!(
            decode_registry(&future),
            Err(Error::UnsupportedFormat { .. })
        ));
        assert!(validate_name("../escape").is_err());
        assert!(validate_name("тест").is_err());
        Ok(())
    }
    #[test]
    fn registry_publication_failures_require_reopen() -> Result<()> {
        use crate::fault::{Action, Faults, Op};
        use std::io::ErrorKind;
        for (op, prefix, kind) in [
            (Op::Write, REGISTRY_TEMP, ErrorKind::StorageFull),
            (Op::Sync, REGISTRY_TEMP, ErrorKind::Other),
            (Op::Rename, REGISTRY_NAME, ErrorKind::Other),
            (Op::DirectorySync, REGISTRY_DIRECTORY, ErrorKind::Other),
        ] {
            let path = std::env::temp_dir().join(format!(
                "forgedb-registry-fault-{}",
                crate::DatabaseId::random()
            ));
            let faults = Arc::new(Faults::default());
            let group = ColumnFamilies::open_managed(
                &path,
                Options::default(),
                ManagedFs(None, Some(faults.clone())),
            )?;
            let first = group.create("first")?;
            group.put(first, b"k", b"v", WriteOptions::sync())?;
            faults.arm(op, prefix, 0, Action::Fail(kind));
            assert!(group.create("second").is_err());
            assert!(group.create("third").is_err());
            assert!(group.list().is_err());
            assert!(
                group
                    .put(first, b"unsafe", b"no", WriteOptions::sync())
                    .is_err()
            );
            group.close()?;
            drop(group);
            let reopened = ColumnFamilies::open(&path, Options::default())?;
            assert_eq!(reopened.get(first, b"k")?, Some(b"v".to_vec()));
            assert_eq!(reopened.get(first, b"unsafe")?, None);
            let list = reopened.list()?;
            assert_eq!(list.len(), if op == Op::DirectorySync { 3 } else { 2 });
            let next = reopened.create("third")?;
            assert!(next.get() > first.get());
            reopened.close()?;
            drop(reopened);
            fs::remove_dir_all(&path)
                .map_err(|source| Error::io("test_cleanup", Some(path), source))?;
        }
        Ok(())
    }

    #[test]
    fn registry_rename_process_crash_recovers_published_catalog() -> Result<()> {
        use crate::fault::{Action, Faults, Op};
        const PATH: &str = "FORGEDB_TEST_REGISTRY_CRASH_PATH";
        if let Some(path) = std::env::var_os(PATH) {
            let faults = Arc::new(Faults::default());
            let group = ColumnFamilies::open_managed(
                PathBuf::from(path),
                Options::default(),
                ManagedFs(None, Some(faults.clone())),
            )?;
            faults.arm(Op::Rename, REGISTRY_NAME, 0, Action::ExitAfter);
            group.create("second")?;
            return Err(Error::corruption("test", "fault not reached"));
        }
        let path = std::env::temp_dir().join(format!(
            "forgedb-registry-crash-{}",
            crate::DatabaseId::random()
        ));
        let group = ColumnFamilies::open(&path, Options::default())?;
        let first = group.create("first")?;
        group.put(first, b"k", b"v", WriteOptions::sync())?;
        group.close()?;
        drop(group);
        let exe = std::env::current_exe().map_err(|source| Error::io("test_exe", None, source))?;
        let status = std::process::Command::new(exe)
            .args([
                "--exact",
                "column_families::tests::registry_rename_process_crash_recovers_published_catalog",
            ])
            .env(PATH, &path)
            .status()
            .map_err(|source| Error::io("test_child", None, source))?;
        assert_eq!(status.code(), Some(91));
        let group = ColumnFamilies::open(&path, Options::default())?;
        assert_eq!(group.list()?.len(), 3);
        assert_eq!(group.get(first, b"k")?, Some(b"v".to_vec()));
        group.close()?;
        drop(group);
        fs::remove_dir_all(&path)
            .map_err(|source| Error::io("test_cleanup", Some(path), source))?;
        Ok(())
    }
}
