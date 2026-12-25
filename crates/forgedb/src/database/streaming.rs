use super::background::BackgroundOwner;
use super::group_commit::GroupCommit;
use super::*;
use crate::physical_checkpoint::LiveFile;
use std::ops::Bound;

/// Публичный Database wrapper с block-at-a-time SSTable scan и единым public write gate.
#[derive(Debug)]
pub struct StreamingDatabase {
    pub(super) inner: Arc<StorageEngine>,
    write_gate: Arc<Mutex<()>>,
    pub(super) background: Option<Arc<BackgroundOwner>>,
    group_commit: Option<Arc<GroupCommit>>,
}

impl StreamingDatabase {
    #[cfg(test)]
    pub(super) fn from_test_inner(inner: StorageEngine) -> Self {
        Self {
            inner: Arc::new(inner),
            write_gate: Arc::new(Mutex::new(())),
            background: None,
            group_commit: None,
        }
    }

    /// Открывает базу и восстанавливает WAL/MANIFEST/VersionSet через основной storage core.
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        StorageEngine::open(path, options).map(|inner| Self {
            inner: Arc::new(inner),
            write_gate: Arc::new(Mutex::new(())),
            background: None,
            group_commit: None,
        })
    }

    /// Open a database sharing descriptor and memory budgets with other handles.
    pub fn open_with_resources(
        path: impl AsRef<Path>,
        options: Options,
        resources: Arc<ResourceGovernor>,
    ) -> Result<Self> {
        StorageEngine::open_with_resources(path, options, Some(resources)).map(|inner| Self {
            inner: Arc::new(inner),
            write_gate: Arc::new(Mutex::new(())),
            background: None,
            group_commit: None,
        })
    }

    /// Открывает writable базу с одним фоновым maintenance worker.
    /// Старый Database::open остаётся синхронным; persisted форматы не меняются.
    pub fn open_background(
        path: impl AsRef<Path>,
        options: Options,
        background: BackgroundOptions,
    ) -> Result<Self> {
        StorageEngine::validate_background_options(&options)?;
        Self::with_background(StorageEngine::open(path, options)?, background)
    }

    pub(crate) fn open_with_managed_fs(
        path: impl AsRef<Path>,
        options: Options,
        filesystem: crate::managed_fs::ManagedFs,
    ) -> Result<Self> {
        StorageEngine::open_with_filesystem(path, options, filesystem).map(|inner| Self {
            inner: Arc::new(inner),
            write_gate: Arc::new(Mutex::new(())),
            background: None,
            group_commit: None,
        })
    }

    /// Internal catalog open, which must finish recovery before being exposed.
    pub(crate) fn open_for_catalog(
        path: impl AsRef<Path>,
        options: Options,
        filesystem: crate::managed_fs::ManagedFs,
    ) -> Result<Self> {
        StorageEngine::open_with_catalog_mode(path, options, filesystem, true).map(|inner| Self {
            inner: Arc::new(inner),
            write_gate: Arc::new(Mutex::new(())),
            background: None,
            group_commit: None,
        })
    }

    /// Фоновый режим с общим ResourceGovernor.
    pub fn open_background_with_resources(
        path: impl AsRef<Path>,
        options: Options,
        resources: Arc<ResourceGovernor>,
        background: BackgroundOptions,
    ) -> Result<Self> {
        StorageEngine::validate_background_options(&options)?;
        Self::with_background(
            StorageEngine::open_with_resources(path, options, Some(resources))?,
            background,
        )
    }

    pub(super) fn with_background(
        inner: StorageEngine,
        options: BackgroundOptions,
    ) -> Result<Self> {
        let inner = Arc::new(inner);
        let background = BackgroundOwner::start(Arc::clone(&inner), options)?;
        Ok(Self {
            inner,
            write_gate: Arc::new(Mutex::new(())),
            background: Some(background),
            group_commit: None,
        })
    }

    /// Selects the format of future flushed/compacted SSTables.
    /// Opt-in RLE writes V2, which requires ForgeDB 1.7 or later to open.
    /// Reopening without this option reads both versions and writes V1.
    pub fn with_table_compression(self, compression: TableCompression) -> Result<Self> {
        self.inner.ensure_open()?;
        if self.inner.options.read_only {
            return Err(Error::ReadOnly);
        }
        self.inner
            .compress_tables
            .store(compression == TableCompression::Rle, Ordering::SeqCst);
        Ok(self)
    }

    /// Opt-in grouping of concurrent Sync put/delete/write on this handle.
    /// Can be used with synchronous or background maintenance.
    pub fn with_group_commit(mut self, options: GroupCommitOptions) -> Result<Self> {
        self.inner.ensure_open()?;
        if self.inner.options.read_only {
            return Err(Error::ReadOnly);
        }
        self.group_commit = Some(Arc::new(GroupCommit::new(options)?));
        Ok(self)
    }

    /// Адаптивная очередь поверх Group Commit. Один лидер синхронизирует WAL,
    /// пока следующие вызовы заполняют ограниченную очередь. Настройка
    /// не увеличивает memtable_size и не меняет формат WAL.
    pub fn with_write_pipeline(mut self, options: WritePipelineOptions) -> Result<Self> {
        self.inner.ensure_open()?;
        if self.inner.options.read_only {
            return Err(Error::ReadOnly);
        }
        let group = GroupCommit::pipeline(options)?;
        self.inner.lock_state()?.mutable.configure_layers(
            options.immutable_memtables,
            self.inner.options.memtable_size,
        )?;
        self.group_commit = Some(Arc::new(group));
        Ok(self)
    }

    /// Число замороженных таблиц текущего WAL без предыдущего WAL на flush.
    pub fn immutable_memtable_count(&self) -> Result<usize> {
        Ok(self.inner.lock_state()?.mutable.frozen_count())
    }

    /// In-memory counters for the optional group-commit queue.
    #[must_use]
    pub fn group_commit_stats(&self) -> Option<GroupCommitStats> {
        self.group_commit.as_ref().map(|group| group.stats())
    }

    /// None для обычного синхронного open; метрики доступны и после close.
    #[must_use]
    pub fn background_stats(&self) -> Option<BackgroundStats> {
        self.background.as_ref().map(|owner| owner.control.stats())
    }

    fn require_background(&self) -> Result<&BackgroundOwner> {
        self.background
            .as_deref()
            .ok_or_else(|| Error::invalid_argument("background", "фоновый режим не включён"))
    }

    /// Coalesced asynchronous flush request; подтверждение не означает SST installation.
    pub fn request_background_flush(&self) -> Result<()> {
        let _guard = self.lock_write_gate()?;
        self.inner.ensure_open()?;
        let owner = self.require_background()?;
        owner.control.ensure_healthy()?;
        owner.control.request(true, true);
        Ok(())
    }

    /// Ждёт завершения уже запрошенной работы, не форсируя flush малой memtable.
    pub fn wait_for_background(&self) -> Result<()> {
        let _guard = self.lock_write_gate()?;
        self.inner.ensure_open()?;
        self.require_background()?.control.wait_idle()
    }

    /// Отменяет очередь и ожидает безопасной границы выполняемой задачи.
    /// После возврата новые записи снова могут планировать обслуживание.
    pub fn cancel_background(&self) -> Result<()> {
        self.inner.ensure_open()?;
        let owner = self.require_background()?;
        // Wake a writer already waiting for throttled maintenance before
        // acquiring the writer gate; cancellation must not wait for it.
        owner.control.pause(false);
        let _guard = self.lock_write_gate()?;
        owner.control.cancel_pending()
    }

    /// Повторяет recoverable фоновую ошибку. Fatal WAL/MANIFEST state не сбрасывается.
    pub fn retry_background(&self) -> Result<()> {
        let _guard = self.lock_write_gate()?;
        self.inner.ensure_open()?;
        self.require_background()?.control.retry(&self.inner)
    }

    /// Возвращает общий governor, если он был подключён при open.
    #[must_use]
    pub fn resource_governor(&self) -> Option<Arc<ResourceGovernor>> {
        self.inner.filesystem.0.clone()
    }

    /// Записывает или заменяет значение одного ключа.
    pub fn put(
        &self,
        key: impl AsRef<[u8]>,
        value: impl AsRef<[u8]>,
        write_options: WriteOptions,
    ) -> Result<()> {
        self.inner.ensure_open()?;
        if self.inner.options.read_only {
            return Err(Error::ReadOnly);
        }
        let limits = self.inner.options.limits()?;
        let key = key.as_ref();
        let value = value.as_ref();
        limits.validate_key(key)?;
        limits.validate_value(value)?;
        let observed = crate::mvcc_memtable::entry_charge(key.len(), value.len());
        if observed > self.inner.options.memtable_size {
            return Err(Error::ResourceLimit {
                resource: "memtable_memory",
                limit: self.inner.options.memtable_size as u64,
                observed: observed as u64,
            });
        }
        let mut batch = WriteBatch::with_limits(limits);
        batch.put(key, value)?;
        self.write(batch, write_options)
    }

    /// Добавляет MVCC tombstone.
    pub fn delete(&self, key: impl AsRef<[u8]>, write_options: WriteOptions) -> Result<()> {
        let mut batch = WriteBatch::with_limits(self.inner.options.limits()?);
        batch.delete(key)?;
        self.write(batch, write_options)
    }

    /// Применяет WriteBatch атомарно после выбранной WAL durability boundary.
    pub fn write(&self, batch: WriteBatch, write_options: WriteOptions) -> Result<()> {
        self.inner.ensure_open()?;
        if self.inner.options.read_only {
            return Err(Error::ReadOnly);
        }
        crate::mvcc_memtable::batch_charge(&batch, 0, self.inner.options.memtable_size)?;
        if write_options.durability() == Durability::Sync
            && let Some(group) = &self.group_commit
        {
            return group.submit(self, batch);
        }
        self.write_direct(&batch, write_options)
    }

    pub(super) fn write_direct(
        &self,
        batch: &WriteBatch,
        write_options: WriteOptions,
    ) -> Result<()> {
        let _write_guard = self.lock_write_gate()?;
        self.apply_write_stall()?;
        self.retry_after_memtable_full(|| self.inner.write_ref(batch, write_options))
    }

    /// Один synchronous flush/retry только при исчерпании бюджета mutable memtable.
    /// Первый отказ происходит до WAL append, поэтому batch не применяется частично.
    fn retry_after_memtable_full(&self, mut operation: impl FnMut() -> Result<()>) -> Result<()> {
        let result = match operation() {
            Err(Error::ResourceLimit {
                resource: "memtable_memory" | "shared_memtable_bytes",
                ..
            }) => {
                if let Some(owner) = &self.background {
                    owner.control.wait_flush()?;
                } else {
                    self.flush()?;
                }
                operation()
            }
            result => result,
        };
        if result.is_ok()
            && let Some(owner) = &self.background
        {
            owner.request_after_write(&self.inner);
        }
        result
    }

    /// Возвращает latest visible value.
    pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>> {
        self.inner.get(key)
    }

    /// Передаёт значение без копии из декодированного SST-блока.
    /// MemTable отдаёт отдельную копию. Callback работает вне блокировок,
    /// но удерживает блок и версию до своего возврата.
    pub fn with_value<R>(
        &self,
        key: impl AsRef<[u8]>,
        options: ReadOptions,
        visit: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>> {
        let key = key.as_ref();
        self.inner.ensure_open()?;
        self.inner.options.limits()?.validate_key(key)?;
        let (_lease, snapshot, version) = {
            let state = self.inner.lock_state()?;
            let snapshot = self.inner.resolve_read_sequence(&state, &options)?;
            if state.ranges.is_some() {
                let snapshot = self.inner.snapshots.register(
                    self.identity(),
                    self.inner.handle_id,
                    snapshot,
                )?;
                drop(state);
                let mut options = options;
                options.snapshot = Some(snapshot);
                return Ok(self
                    .inner
                    .get_with_options(key, options)?
                    .as_deref()
                    .map(visit));
            }
            let mut value = state
                .mutable
                .with_get_at(key, snapshot, |value| value.map(<[u8]>::to_vec))?;
            if value.is_none()
                && let Some(pending) = &state.pending_flush
            {
                value = pending
                    .memtable
                    .with_get_at(key, snapshot, |value| value.map(<[u8]>::to_vec))?;
            }
            if let Some(value) = value {
                drop(state);
                return Ok(value.as_deref().map(visit));
            }
            (
                state.read_lock_lease()?,
                snapshot,
                Arc::clone(&state.version),
            )
        };
        Ok(match version.pin_at(key, snapshot, options.fill_cache)? {
            forgedb_sstable::PinnedLookup::Value(value) => Some(visit(value.as_ref())),
            _ => None,
        })
    }

    /// Выполняет snapshot-aware point lookup.
    pub fn get_with_options(
        &self,
        key: impl AsRef<[u8]>,
        read_options: ReadOptions,
    ) -> Result<Option<Vec<u8>>> {
        self.inner.get_with_options(key, read_options)
    }

    /// Reads an ordered key list at one captured MVCC sequence/version.
    /// Duplicates are preserved and disk misses sorted/deduplicated.
    pub fn multi_get<K: AsRef<[u8]>>(
        &self,
        keys: &[K],
        options: ReadOptions,
    ) -> Result<Vec<Option<Vec<u8>>>> {
        self.multi_get_bounded(keys, options, self.inner.options.max_batch_size)
    }

    /// Like multi_get, with a caller-provided maximum total returned value bytes.
    /// The configured max_batch_size also caps this request. Repeated keys count
    /// once per result; exceeding the budget returns ResourceLimit without partial results.
    pub fn multi_get_bounded<K: AsRef<[u8]>>(
        &self,
        keys: &[K],
        options: ReadOptions,
        max_result_bytes: usize,
    ) -> Result<Vec<Option<Vec<u8>>>> {
        self.inner.ensure_open()?;
        let limits = self.inner.options.limits()?;
        let budget = max_result_bytes.min(limits.max_batch_size);
        if keys.len() > limits.max_batch_operations {
            return Err(Error::ResourceLimit {
                resource: "multi_get_keys",
                limit: limits.max_batch_operations as u64,
                observed: keys.len() as u64,
            });
        }
        for key in keys {
            limits.validate_key(key.as_ref())?;
        }
        // Common small batches do not need a heap allocation for sort indices.
        const INLINE_ORDER: usize = 64;
        let mut inline_order = [0usize; INLINE_ORDER];
        let mut large_order;
        let order: &mut [usize] = if keys.len() <= INLINE_ORDER {
            let order = &mut inline_order[..keys.len()];
            for (index, slot) in order.iter_mut().enumerate() {
                *slot = index;
            }
            order
        } else {
            large_order = (0..keys.len()).collect::<Vec<_>>();
            &mut large_order
        };
        if !keys.is_sorted_by(|a, b| a.as_ref() <= b.as_ref()) {
            order.sort_unstable_by(|a, b| keys[*a].as_ref().cmp(keys[*b].as_ref()));
        }
        let mut results = vec![None; keys.len()];
        let mut misses = Vec::new();
        let mut used = 0usize;
        let (_lease, snapshot, version) = {
            let state = self.inner.lock_state()?;
            let snapshot = self.inner.resolve_read_sequence(&state, &options)?;
            if state.ranges.is_some() {
                let snapshot = self.inner.snapshots.register(
                    self.identity(),
                    self.inner.handle_id,
                    snapshot,
                )?;
                drop(state);
                let mut options = options;
                options.snapshot = Some(snapshot);
                for group in order.chunk_by(|a, b| keys[*a].as_ref() == keys[*b].as_ref()) {
                    if let Some(value) = self
                        .inner
                        .get_with_options(keys[group[0]].as_ref(), options.clone())?
                    {
                        fill_multi_get(
                            &mut results,
                            group,
                            std::borrow::Cow::Owned(value),
                            &mut used,
                            budget,
                        )?;
                    }
                }
                return Ok(results);
            }
            let mutable = state.mutable.read_view()?;
            let pending = state
                .pending_flush
                .as_ref()
                .map(|pending| pending.memtable.read_view())
                .transpose()?;
            let mut probe = Vec::new();
            for group in order.chunk_by(|a, b| keys[*a].as_ref() == keys[*b].as_ref()) {
                let key = keys[group[0]].as_ref();
                let lookup = mutable
                    .get_at_ref(key, snapshot, &mut probe)
                    .or_else(|| pending.as_ref()?.get_at_ref(key, snapshot, &mut probe));
                match lookup {
                    Some(Some(value)) => fill_multi_get(
                        &mut results,
                        group,
                        std::borrow::Cow::Borrowed(value),
                        &mut used,
                        budget,
                    )?,
                    Some(None) => {}
                    None => misses.push(group),
                }
            }
            drop(mutable);
            drop(pending);
            // Every value/tombstone was resolved at one captured sequence.
            // Do not pin a disk version or filesystem lock for memory-only hits.
            if misses.is_empty() {
                return Ok(results);
            }
            (
                state.read_lock_lease()?,
                snapshot,
                Arc::clone(&state.version),
            )
        };
        for group in misses {
            if let TableSnapshotLookup::Value(value) = version.get_at(
                keys[group[0]].as_ref(),
                snapshot,
                &limits,
                options.verify_checksums,
                options.fill_cache,
            )? {
                // One disk lookup per distinct key. Charge all duplicate output
                // copies before allocating any of them.
                fill_multi_get(
                    &mut results,
                    group,
                    std::borrow::Cow::Owned(value),
                    &mut used,
                    budget,
                )?;
            }
        }
        Ok(results)
    }

    /// Bounded streaming ingestion. Each chunk is an atomic WriteBatch; the
    /// entire input is NOT a transaction. Previously acknowledged chunks remain
    /// committed if a subsequent row/chunk fails.
    pub fn bulk_load<K: AsRef<[u8]>, V: AsRef<[u8]>>(
        &self,
        rows: impl IntoIterator<Item = (K, V)>,
        options: WriteOptions,
    ) -> Result<usize> {
        self.ingest(rows.into_iter().map(Ok), options, |batch, k, v| {
            batch.put(k, v)
        })
    }

    /// Потоковая загрузка готовых буферов без их копирования в WriteBatch.
    /// При ошибке успешно записанные пакеты сохраняются.
    pub fn bulk_load_owned(
        &self,
        rows: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>,
        options: WriteOptions,
    ) -> Result<usize> {
        self.ingest(rows.into_iter().map(Ok), options, WriteBatch::put_owned)
    }

    pub(super) fn ingest<K: AsRef<[u8]>, V: AsRef<[u8]>>(
        &self,
        rows: impl IntoIterator<Item = Result<(K, V)>>,
        options: WriteOptions,
        append: impl Fn(&mut WriteBatch, K, V) -> Result<()>,
    ) -> Result<usize> {
        self.inner.ensure_open()?;
        let limits = self.inner.options.limits()?;
        let mut batch = WriteBatch::with_limits(limits);
        let mut memory = 0usize;
        let mut committed = 0usize;
        for row in rows {
            let (k, v) = row?;
            let key = k.as_ref();
            let value = v.as_ref();
            limits.validate_key(key)?;
            limits.validate_value(value)?;
            // Conservative charge includes current MVCC per-entry accounting.
            let charge = crate::mvcc_memtable::entry_charge(key.len(), value.len());
            let estimated_encoded = key.len().saturating_add(value.len()).saturating_add(32);
            if !batch.is_empty()
                && (batch.len() >= limits.max_batch_operations.min(1024)
                    || self.group_commit.as_ref().is_some_and(|group| {
                        group.exceeds_queue_size(
                            batch.encoded_size().saturating_add(estimated_encoded),
                        )
                    })
                    || memory.saturating_add(charge) > self.inner.options.memtable_size
                    || batch.encoded_size().saturating_add(estimated_encoded)
                        > limits.max_batch_size)
            {
                let count = batch.len();
                self.write(batch, options)?;
                committed = committed.saturating_add(count);
                batch = WriteBatch::with_limits(limits);
                memory = 0;
            }
            append(&mut batch, k, v)?;
            memory = memory.saturating_add(charge);
        }
        if !batch.is_empty() {
            let count = batch.len();
            self.write(batch, options)?;
            committed = committed.saturating_add(count);
        }
        Ok(committed)
    }

    /// Фиксирует latest visible sequence.
    pub fn snapshot(&self) -> Result<Snapshot> {
        self.inner.snapshot()
    }

    /// Caller supplies unique databases in ascending family ID order, with
    /// the registry locked. No disk I/O or public write gate is acquired here.
    pub(crate) fn capture_family_snapshots(databases: &[Arc<Self>]) -> Result<Vec<Snapshot>> {
        let states = databases
            .iter()
            .map(|database| database.inner.lock_state())
            .collect::<Result<Vec<_>>>()?;
        databases
            .iter()
            .zip(states.iter())
            .map(|(database, state)| {
                database.inner.snapshots.register(
                    database.inner.identity,
                    database.inner.handle_id,
                    state.last_sequence,
                )
            })
            .collect()
    }

    /// Начинает optimistic transaction на snapshot текущего visible sequence.
    pub fn begin_transaction(&self) -> Result<crate::Transaction> {
        crate::Transaction::begin(self)
    }

    /// Выбирает isolation level без изменения режима по умолчанию.
    pub fn begin_transaction_with_isolation(
        &self,
        isolation: crate::TransactionIsolation,
    ) -> Result<crate::Transaction> {
        crate::Transaction::begin_with_isolation(self, isolation)
    }

    /// Atomically deletes all visible keys in a bounded binary interval.
    /// This is a point-tombstone batch, not a persisted native range tombstone.
    /// A concurrent mutation inside the interval conflicts; no partial deletion.
    pub fn delete_range_bounded<R: RangeBounds<Vec<u8>>>(
        &self,
        range: R,
        max_keys: usize,
        write_options: WriteOptions,
    ) -> Result<usize> {
        let limits = self.inner.options.limits()?;
        let limit = max_keys
            .checked_add(1)
            .filter(|n| *n <= limits.max_batch_operations)
            .ok_or(Error::ResourceLimit {
                resource: "range_delete_keys",
                limit: limits.max_batch_operations.saturating_sub(1) as u64,
                observed: max_keys as u64,
            })?;
        let mut tx =
            self.begin_transaction_with_isolation(crate::TransactionIsolation::Serializable)?;
        let rows = tx.scan(range, limit)?;
        if rows.len() > max_keys {
            return Err(Error::ResourceLimit {
                resource: "range_delete_keys",
                limit: max_keys as u64,
                observed: rows.len() as u64,
            });
        }
        let count = rows.len();
        for (key, _) in rows {
            tx.delete(key)?;
        }
        tx.commit(write_options)?;
        Ok(count)
    }

    /// Alias for bounded atomic range deletion.
    pub fn delete_range<R: RangeBounds<Vec<u8>>>(
        &self,
        range: R,
        max_keys: usize,
        options: WriteOptions,
    ) -> Result<usize> {
        self.delete_range_bounded(range, max_keys, options)
    }

    /// Создаёт forward iterator; SSTable sources держат index и один data block,
    /// а native FD следующего блока берут из общего LRU вместо собственного File.
    pub fn scan<R>(&self, range: R, read_options: ReadOptions) -> Result<DbIterator>
    where
        R: RangeBounds<Vec<u8>>,
    {
        let sequential = read_options.limit.is_none() && self.inner.filesystem.0.is_none();
        self.scan_direction(range, read_options, false, sequential)
    }

    /// Descending binary user-key scan, preserving MVCC and range limits.
    pub fn scan_reverse<R: RangeBounds<Vec<u8>>>(
        &self,
        range: R,
        read_options: ReadOptions,
    ) -> Result<DbIterator> {
        let sequential = read_options.limit.is_none() && self.inner.filesystem.0.is_none();
        self.scan_direction(range, read_options, true, sequential)
    }

    /// Scan the lexicographic range of an arbitrary binary prefix.
    /// Empty prefix means all keys; all-FF prefix has an unbounded upper end.
    pub fn scan_prefix(
        &self,
        prefix: impl AsRef<[u8]>,
        read_options: ReadOptions,
    ) -> Result<DbIterator> {
        self.scan(crate::iterator::prefix_range(prefix.as_ref()), read_options)
    }

    /// Forward scan with bounded adjacent-block read-ahead.
    pub fn scan_prefetch<R: RangeBounds<Vec<u8>>>(
        &self,
        range: R,
        read_options: ReadOptions,
    ) -> Result<DbIterator> {
        self.scan_direction(range, read_options, false, true)
    }

    fn scan_direction<R: RangeBounds<Vec<u8>>>(
        &self,
        range: R,
        read_options: ReadOptions,
        reverse: bool,
        prefetch: bool,
    ) -> Result<DbIterator> {
        self.inner.ensure_open()?;
        let owned_range = OwnedRange::from_range(&range)?;
        let limits = self.inner.options.limits()?;
        let (lock_lease, snapshot, version, mut sources, memory_lease, ranges) = {
            let state = self.inner.lock_state()?;
            let snapshot = self.inner.resolve_read_sequence(&state, &read_options)?;
            let mut sources: Vec<(usize, Box<dyn crate::entry_cursor::EntryCursor>)> = Vec::new();
            let memory_lease = if let Some(snapshot) =
                snapshot.filter(|_| read_options.limit != Some(0))
            {
                let iterator_budget = self
                    .inner
                    .filesystem
                    .0
                    .as_ref()
                    .map(|governor| Arc::clone(&governor.iterators));
                if let (Bound::Included(lower), Bound::Included(upper)) = owned_range.user_bounds()
                    && lower == upper
                {
                    // Exactly one user key: no layer pins or repeat seeks.
                    let lease = reserve(iterator_budget.as_ref(), owned_range.bound_bytes())?;
                    if let Some(cursor) =
                        state
                            .mutable
                            .point_cursor(lower, snapshot, iterator_budget.as_ref())?
                    {
                        sources.push((sources.len(), cursor));
                    }
                    if let Some(pending) = &state.pending_flush
                        && let Some(cursor) = pending.memtable.point_cursor(
                            lower,
                            snapshot,
                            iterator_budget.as_ref(),
                        )?
                    {
                        sources.push((sources.len(), cursor));
                    }
                    lease
                } else {
                    let cursor_count = state.mutable.cursor_count().saturating_add(
                        state
                            .pending_flush
                            .as_ref()
                            .map_or(0, |pending| pending.memtable.cursor_count()),
                    );
                    // The iterator owns its range, and each of the mutable and
                    // pending-flush memtables may retain a shared range and seek key.
                    let metadata_charge = owned_range
                        .bound_bytes()
                        .saturating_mul(5)
                        .saturating_add(cursor_count.saturating_mul(256));
                    let lease = reserve(iterator_budget.as_ref(), metadata_charge)?;
                    for cursor in state.mutable.entry_cursors(
                        &owned_range,
                        reverse,
                        iterator_budget.clone(),
                        read_options.limit.is_none(),
                    )? {
                        sources.push((sources.len(), cursor));
                    }
                    if let Some(pending) = &state.pending_flush {
                        for cursor in pending.memtable.entry_cursors(
                            &owned_range,
                            reverse,
                            iterator_budget.clone(),
                            read_options.limit.is_none(),
                        )? {
                            sources.push((sources.len(), cursor));
                        }
                    }
                    lease
                }
            } else {
                None
            };
            (
                state.read_lock_lease()?,
                snapshot,
                Arc::clone(&state.version),
                sources,
                memory_lease,
                state
                    .ranges
                    .as_ref()
                    .map(|ranges| Arc::clone(&ranges.version)),
            )
        };
        if snapshot.is_none() || read_options.limit == Some(0) {
            return Ok(DbIterator::empty(snapshot, read_options.limit));
        }

        let mut priority = sources.len();
        let (lower, upper) = owned_range.pruning_bounds();
        for table in version.files_for_scan(lower, upper) {
            if !owned_range.overlaps(table.metadata())
                || snapshot.is_some_and(|snapshot| {
                    ranges
                        .as_ref()
                        .is_some_and(|ranges| ranges.covers_table(table.metadata(), snapshot))
                })
            {
                continue;
            }
            let cursor = crate::sst_entry_cursor::SstEntryCursor::open_pooled_direction(
                table.path(),
                self.inner.identity,
                table.metadata(),
                &limits,
                self.inner.options.max_compaction_bytes,
                true,
                version.handle_pool(),
                &self.inner.filesystem,
                reverse,
                prefetch,
                (lower, upper),
                Some(table.reader()),
            )?;
            sources.push((priority, Box::new(cursor)));
            priority = priority.checked_add(1).ok_or(Error::ResourceLimit {
                resource: "scan_source_count",
                limit: u64::MAX,
                observed: u64::MAX,
            })?;
        }
        Ok(
            DbIterator::new_direction(sources, snapshot, owned_range, read_options.limit, reverse)?
                .with_leases(version, lock_lease)
                .with_memory_lease(memory_lease)
                .with_range_version(ranges),
        )
    }

    /// Transitional materialized iterator remains available for internal tests.
    /// Public reads use the block-at-a-time streaming implementation above.
    #[allow(dead_code)]
    fn legacy_materialized_scan<R>(&self, range: R, read_options: ReadOptions) -> Result<DbIterator>
    where
        R: RangeBounds<Vec<u8>>,
    {
        self.inner.scan(range, read_options)
    }

    /// Синхронно переводит immutable memtable в установленный L0 SSTable и при необходимости
    /// выполняет synchronous leveled compaction до снижения compaction pressure.
    pub fn flush(&self) -> Result<()> {
        self.inner.ensure_open()?;
        if let Some(owner) = &self.background {
            let _write_guard = self.lock_write_gate()?;
            owner.control.ensure_healthy()?;
            let _maintenance = owner.lock_maintenance()?;
            self.flush_barrier()?;
            self.compact_if_needed()
        } else {
            self.inner.flush()?;
            self.compact_if_needed()
        }
    }

    pub(super) fn flush_barrier(&self) -> Result<()> {
        let pending = self.inner.lock_state()?.pending_flush.is_some();
        self.inner.flush()?;
        if pending {
            self.inner.flush()?;
        }
        Ok(())
    }

    /// Возвращает неразрушающий file inventory.
    pub fn file_inventory(&self) -> Result<FileInventory> {
        self.inner.file_inventory()
    }

    /// Выполняет quick или deep verification live state.
    pub fn verify(&self, verify_options: VerifyOptions) -> Result<VerifyReport> {
        self.inner.verify(verify_options)
    }

    /// Logical installation counters for this open handle; not OS I/O telemetry.
    pub fn maintenance_stats(&self) -> Result<MaintenanceStats> {
        self.inner.maintenance_stats()
    }

    /// Текущие hits/misses/evictions и residency bounded SST block cache.
    pub fn cache_stats(&self) -> Result<CacheStats> {
        self.inner.cache_stats()
    }

    /// Resident SST FD metrics для GET/scan/compaction inputs.
    /// Для opted-in handle это общий pool; остальные FD учитывает ResourceGovernor.
    pub fn table_handle_stats(&self) -> Result<forgedb_sstable::TableHandleStats> {
        self.inner.table_handle_stats()
    }

    /// Consistent physical checkpoint of a standalone database. The result is
    /// a directly openable directory with the original identity and sequence.
    /// Use ColumnFamilies::physical_checkpoint for a catalog root.
    pub fn physical_checkpoint(
        &self,
        target: impl AsRef<Path>,
        limits: crate::PhysicalCheckpointLimits,
    ) -> Result<crate::PhysicalCheckpointReport> {
        let catalog_path = self.path().join(".forgedb-column-families");
        match std::fs::symlink_metadata(&catalog_path) {
            Ok(_) => {
                return Err(Error::invalid_argument(
                    "checkpoint",
                    "используйте ColumnFamilies для каталога семейств",
                ));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Error::io(
                    "checkpoint_catalog_stat",
                    Some(catalog_path),
                    error,
                ));
            }
        }
        let mut options = self.inner.options.clone();
        options.read_only = true;
        options.create_if_missing = false;
        options.error_if_exists = false;
        crate::physical_checkpoint::stage_checkpoint(
            self.path(),
            target.as_ref(),
            &self.inner.filesystem,
            limits,
            |stage, copy| {
                Self::copy_family_checkpoints(
                    &[(crate::ColumnFamilyId::DEFAULT, self, stage.to_owned())],
                    copy,
                )
            },
            |stage, report| {
                let restored =
                    Self::open_with_managed_fs(stage, options, self.inner.filesystem.clone())?;
                restored.verify(VerifyOptions::deep())?;
                let expected = report
                    .families
                    .first()
                    .ok_or_else(|| Error::corruption("physical checkpoint", "missing report"))?;
                if restored.identity() != expected.database_id
                    || restored.snapshot()?.sequence() != expected.sequence
                {
                    return Err(Error::corruption(
                        "physical checkpoint",
                        "identity/sequence mismatch on readback",
                    ));
                }
                restored.close()
            },
        )
    }

    /// Database order is ascending ID. Holding *all* writer gates, flush
    /// each writable handle (including DisableWal), then lock every state.
    /// A concurrent independently initiated maintenance task returns Busy.
    pub(crate) fn copy_family_checkpoints(
        databases: &[(crate::ColumnFamilyId, &Self, PathBuf)],
        copy: &mut crate::physical_checkpoint::CheckpointCopy<'_>,
    ) -> Result<()> {
        let _writers = databases
            .iter()
            .map(|(_, db, _)| db.lock_write_gate())
            .collect::<Result<Vec<_>>>()?;
        let _maintenance = databases
            .iter()
            .map(|(_, db, _)| {
                db.background
                    .as_ref()
                    .map(|owner| owner.lock_maintenance())
                    .transpose()
            })
            .collect::<Result<Vec<_>>>()?;
        for (_, db, _) in databases {
            db.inner.ensure_open()?;
            if !db.inner.options.read_only {
                if let Some(owner) = &db.background {
                    owner.control.ensure_healthy()?;
                }
                db.flush_barrier()?;
            }
        }
        let states = databases
            .iter()
            .map(|(_, db, _)| db.inner.lock_state())
            .collect::<Result<Vec<_>>>()?;
        for ((id, db, destination), state) in databases.iter().zip(states.iter()) {
            if state.flush_in_progress {
                return Err(Error::Busy {
                    reason: "maintenance in progress during checkpoint".to_owned(),
                });
            }
            ensure_writer_healthy(state)?;
            if !db.inner.options.read_only {
                // Both writer files are synchronized, even if a flush was a noop.
                if let Some(wal) = &state.wal {
                    wal.sync()?;
                }
                if let Some(manifest) = &state.manifest_writer {
                    manifest.sync()?;
                }
                if !state.mutable.is_empty() || state.pending_flush.is_some() {
                    return Err(Error::Busy {
                        reason: "memtable changed during checkpoint".to_owned(),
                    });
                }
            }
            copy.filesystem.create_dir_all(destination)?;
            for file in Self::checkpoint_files(state)? {
                let name = file.name();
                copy.copy_file(&db.path().join(&name), &destination.join(&name))?;
            }
            if let Some(ranges) = &state.ranges {
                let name = ranges.sst_name();
                copy.copy_file(&db.path().join(&name), &destination.join(&name))?;
                let name = ranges.wal_name();
                if native_ranges::wal_exists(db.path(), &name)? {
                    copy.copy_file(&db.path().join(&name), &destination.join(&name))?;
                }
            }
            copy.filesystem.sync_directory(destination)?;
            copy.report.families.push(crate::CheckpointFamily {
                id: *id,
                database_id: db.identity(),
                sequence: state.last_sequence,
            });
        }
        Ok(())
    }

    // Both checkpoint formats must select exactly the same authoritative files.
    fn checkpoint_files(state: &DatabaseState) -> Result<Vec<LiveFile>> {
        let mut files = vec![
            LiveFile::Identity,
            LiveFile::Current,
            LiveFile::Manifest(state.manifest.manifest_number),
            LiveFile::Wal(state.manifest.log_number),
        ];
        if let Some(number) = state.manifest.previous_log_number {
            files.push(LiveFile::Wal(number));
        }
        for table in state.version.files_in_read_order()? {
            files.push(LiveFile::Sst(table.metadata().file_number));
        }
        Ok(files)
    }

    pub(crate) fn offline_checkpoint_files(&self) -> Result<Vec<LiveFile>> {
        if !self.inner.options.read_only {
            return Err(Error::invalid_argument(
                "source",
                "требуется read-only открытие",
            ));
        }
        let state = self.inner.lock_state()?;
        if state.ranges.is_some() {
            return Err(Error::invalid_argument(
                "source",
                "incremental V1 backup does not support native ranges; use a physical checkpoint or logical archive",
            ));
        }
        Self::checkpoint_files(&state)
    }

    pub(crate) fn attach_pitr(&self, binding: crate::incremental::pitr::Binding) -> Result<()> {
        let mut state = self.inner.lock_state()?;
        if state.ranges.is_some() {
            return Err(Error::invalid_argument(
                "pitr",
                "PITR V2 does not support native ranges",
            ));
        }
        state.pitr = Some(binding);
        Ok(())
    }

    // Only on a private, newly opened handle. A complete unsealed record is
    // recoverable only when the exact same batch survived in the local WAL.
    pub(crate) fn confirm_pending_pitr(&self, pending: &WalBatch) -> Result<()> {
        let state = self.inner.lock_state()?;
        let wal = state.wal.as_ref().ok_or(Error::ReadOnly)?;
        let mut matched = false;
        let summary = replay_wal_numbered(
            &self.inner.filesystem,
            wal.path(),
            self.identity(),
            wal.file_number(),
            &self.inner.options.limits()?,
            |frame| {
                matched = frame.sequence_start == pending.sequence_start
                    && frame.batch.operations() == pending.batch.operations();
                Ok(())
            },
        )?;
        if !matched || summary.truncated_tail || summary.last_sequence != state.last_sequence {
            return Err(Error::corruption(
                "PITR",
                "неподтверждённый пакет не совпадает с локальным WAL",
            ));
        }
        wal.sync()
    }

    /// Explicit synchronous MANIFEST V2 checkpoint, preserving old WAL/SST files.
    pub fn checkpoint_manifest(&self) -> Result<u64> {
        let _write_guard = self.lock_write_gate()?;
        let _maintenance = self
            .background
            .as_ref()
            .map(|owner| owner.lock_maintenance())
            .transpose()?;
        self.inner.checkpoint_manifest()
    }

    /// Non-destructive plan for restart-safe journal-proven GC.
    pub fn gc_plan(&self) -> Result<crate::GcPlan> {
        let _maintenance = self
            .background
            .as_ref()
            .map(|owner| owner.lock_maintenance())
            .transpose()?;
        self.inner.gc_plan()
    }

    /// Безопасно убирает выведенные из MANIFEST SST после освобождения readers.
    pub fn cleanup_obsolete_sstables(&self) -> Result<crate::CleanupReport> {
        if let Some(owner) = &self.background {
            let _write_guard = self.lock_write_gate()?;
            let _maintenance = owner.lock_maintenance()?;
            self.inner.cleanup_obsolete_sstables()
        } else {
            self.inner.cleanup_obsolete_sstables()
        }
    }

    /// Синхронизирует writers и закрывает API; активные чтения сохраняют LOCK.
    pub fn close(&self) -> Result<()> {
        if let Some(owner) = &self.background {
            // Stop admission and wake hard-pressure writers first, or a
            // throttled job could hold a waiter on the public gate indefinitely.
            owner.stop()?;
        }
        let _write_guard = self.lock_write_gate()?;
        self.inner.close()
    }

    // Called only under the catalog mutex and when no external Arc<Database>
    // exists. An active snapshot, transaction or iterator must retain its handle.
    pub(crate) fn close_if_idle(&self) -> Result<bool> {
        if Arc::strong_count(&self.inner) != 1
            || self.inner.snapshots.oldest_active_horizon()?.is_some()
        {
            return Ok(false);
        }
        {
            let state = self.inner.lock_state()?;
            if state.flush_in_progress
                || state
                    .lock
                    .as_ref()
                    .is_none_or(|lock| Arc::strong_count(lock) != 1)
            {
                return Ok(false);
            }
        }
        // Unlike explicit close, eviction must preserve even acknowledged
        // DisableWal mutations. On failed flush the child remains resident.
        if !self.inner.options.read_only {
            self.flush_barrier()?;
        }
        self.close()?;
        Ok(true)
    }

    /// Группа удерживает корневой LOCK независимо от close default-базы.
    pub(crate) fn catalog_lock_lease(&self) -> Result<Arc<ManagedLock>> {
        self.inner.lock_state()?.read_lock_lease()
    }

    pub(crate) fn ensure_catalog_open(&self) -> Result<()> {
        self.inner.ensure_open()
    }

    /// Возвращает persisted UUID базы.
    #[must_use]
    pub fn identity(&self) -> DatabaseId {
        self.inner.identity()
    }

    /// Возвращает путь открытого каталога.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.inner.path()
    }

    pub(crate) fn transaction_handle(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            write_gate: Arc::clone(&self.write_gate),
            background: self.background.clone(),
            group_commit: self.group_commit.clone(),
        }
    }

    pub(crate) fn new_transaction_batch(&self) -> Result<(WriteBatch, usize, usize)> {
        let limits = self.inner.options.limits()?;
        Ok((
            WriteBatch::with_limits(limits),
            limits.max_batch_operations,
            limits.max_batch_size,
        ))
    }

    pub(crate) fn validate_transaction_key(&self, key: &[u8]) -> Result<()> {
        self.inner.options.limits()?.validate_key(key)
    }

    pub(crate) fn commit_transaction(
        &self,
        snapshot: &Snapshot,
        batch: WriteBatch,
        write_options: WriteOptions,
        read_set: Option<&std::collections::BTreeSet<Vec<u8>>>,
        predicates: &[OwnedRange],
    ) -> Result<()> {
        if write_options.durability() == Durability::DisableWal {
            return Err(Error::invalid_argument(
                "durability",
                "DisableWal запрещён для transaction commit",
            ));
        }
        if !snapshot.belongs_to(self.inner.identity, self.inner.handle_id) {
            return Err(Error::invalid_argument(
                "snapshot",
                "transaction snapshot создан другой базой или другим open handle",
            ));
        }
        let limits = self.inner.options.limits()?;
        batch.validate_against(&limits)?;
        if !batch.is_empty() && self.inner.options.read_only {
            return Err(Error::ReadOnly);
        }

        let snapshot_sequence = snapshot.sequence();
        let threshold = snapshot_sequence.map_or(0, SequenceNumber::get);
        // Borrow keys from the bounded sets; copy only reported conflicts.
        let mut keys = std::collections::BTreeSet::<&[u8]>::new();
        for operation in batch.operations() {
            let key = match operation {
                forgedb_core::BatchOperation::Put { key, .. }
                | forgedb_core::BatchOperation::Delete { key, .. } => key,
            };
            keys.insert(key.as_slice());
        }
        if let Some(read_set) = read_set {
            keys.extend(read_set.iter().map(Vec::as_slice));
        }
        // All public mutation paths share the gate, including group commit.
        let _write_guard = self.lock_write_gate()?;
        self.inner.ensure_open()?;
        if batch.is_empty() && read_set.is_none() && predicates.is_empty() {
            return Ok(());
        }
        if !batch.is_empty() {
            self.apply_write_stall()?;
        }
        let (version, mut conflicts) = {
            let state = self.inner.lock_state()?;
            if !batch.is_empty() {
                ensure_writer_healthy(&state)?;
            }
            // Gate prevents new mutations. Equal horizons exclude conflicts,
            // including predicates, regardless of concurrent compaction.
            if state.last_sequence == snapshot_sequence {
                drop(state);
                if batch.is_empty() {
                    return Ok(());
                }
                return self
                    .retry_after_memtable_full(|| self.inner.write_ref(&batch, write_options));
            }
            if let Some(ranges) = &state.ranges {
                for entry in ranges
                    .version
                    .block
                    .entries()
                    .iter()
                    .filter(|entry| entry.sequence().get() > threshold)
                {
                    if predicates.iter().any(|predicate| {
                        use std::ops::Bound;
                        let (lower, upper) = predicate.user_bounds();
                        (match lower {
                            Bound::Included(key) | Bound::Excluded(key) => key < entry.end(),
                            Bound::Unbounded => true,
                        }) && (match upper {
                            Bound::Included(key) => key >= entry.start(),
                            Bound::Excluded(key) => key > entry.start(),
                            Bound::Unbounded => true,
                        })
                    }) {
                        return Err(Error::Conflict { keys: Vec::new() });
                    }
                    let covered = keys
                        .iter()
                        .filter(|key| entry.covers(key))
                        .map(|key| key.to_vec())
                        .collect::<Vec<_>>();
                    if !covered.is_empty() {
                        return Err(Error::Conflict { keys: covered });
                    }
                }
            }
            // Check raw mutations, including tombstones and absent-key ABA.
            // Active snapshot retention keeps mutations newer than its horizon.
            for range in predicates {
                let mut changed = state.mutable.changed_in_range(range, snapshot_sequence)?;
                if !changed && let Some(pending) = &state.pending_flush {
                    changed = pending
                        .memtable
                        .changed_in_range(range, snapshot_sequence)?;
                }
                if changed {
                    return Err(Error::Conflict { keys: Vec::new() });
                }
            }
            let mut conflicts = std::collections::BTreeSet::new();
            for &key in &keys {
                let mutable_conflict = state
                    .mutable
                    .latest_sequence(key)?
                    .is_some_and(|sequence| sequence.get() > threshold);
                let immutable_conflict = if let Some(pending) = &state.pending_flush {
                    pending
                        .memtable
                        .latest_sequence(key)?
                        .is_some_and(|sequence| sequence.get() > threshold)
                } else {
                    false
                };
                if mutable_conflict || immutable_conflict {
                    conflicts.insert(key);
                }
            }
            (Arc::clone(&state.version), conflicts)
        };

        for range in predicates {
            if version.changed_in_range(
                range,
                snapshot_sequence,
                &limits,
                self.inner.identity,
                self.inner.options.max_compaction_bytes,
            )? {
                return Err(Error::Conflict { keys: Vec::new() });
            }
        }

        for key in keys {
            if !conflicts.contains(key)
                && version
                    .latest_sequence_after(key, snapshot_sequence, &limits, true)?
                    .is_some()
            {
                conflicts.insert(key);
            }
        }
        if !conflicts.is_empty() {
            return Err(Error::Conflict {
                keys: conflicts.into_iter().map(<[u8]>::to_vec).collect(),
            });
        }
        if batch.is_empty() {
            return Ok(());
        }
        self.retry_after_memtable_full(|| self.inner.write_ref(&batch, write_options))
    }

    pub(super) fn lock_write_gate(&self) -> Result<MutexGuard<'_, ()>> {
        self.write_gate
            .lock()
            .map_err(|_| Error::InternalInvariant {
                invariant: "I-PUBLIC-WRITE-GATE",
                reason: "public write gate mutex poisoned".to_owned(),
            })
    }
}

fn fill_multi_get(
    results: &mut [Option<Vec<u8>>],
    group: &[usize],
    value: std::borrow::Cow<'_, [u8]>,
    used: &mut usize,
    budget: usize,
) -> Result<()> {
    let next = used.saturating_add(value.len().saturating_mul(group.len()));
    if next > budget {
        return Err(Error::ResourceLimit {
            resource: "multi_get_result_bytes",
            limit: budget as u64,
            observed: next as u64,
        });
    }
    *used = next;
    if let Some((&first, rest)) = group.split_first() {
        for &index in rest {
            results[index] = Some(value.to_vec());
        }
        results[first] = Some(value.into_owned());
    }
    Ok(())
}

#[cfg(test)]
mod streaming_wrapper_tests {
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
            "forgedb-streaming-db-{name}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path)
            .map_err(|source| Error::io("create_test_directory", Some(path.clone()), source))?;
        Ok(path)
    }

    #[test]
    fn multi_get_inline_and_heap_order_preserve_duplicates_and_budget() -> Result<()> {
        let directory = temporary_directory("multi-get-inline-order")?;
        let database = StreamingDatabase::open(&directory, Options::default())?;
        for key in 0..80u8 {
            database.put([key], [key, key], WriteOptions::no_sync())?;
        }
        let snapshot = database.snapshot()?;
        database.delete([79], WriteOptions::no_sync())?;
        for count in [0, 1, 63, 64, 65, 81] {
            let mut keys = (0..count)
                .rev()
                .map(|key| [key as u8 % 80])
                .collect::<Vec<_>>();
            if count > 1 {
                keys[count - 1] = keys[0];
            }
            for opts in [
                ReadOptions::default(),
                ReadOptions::from_snapshot(&snapshot),
            ] {
                let expected = keys
                    .iter()
                    .map(|key| database.get_with_options(key, opts.clone()))
                    .collect::<Result<Vec<_>>>()?;
                assert_eq!(database.multi_get(&keys, opts.clone())?, expected);
                let total: usize = expected.iter().flatten().map(Vec::len).sum();
                assert_eq!(
                    database.multi_get_bounded(&keys, opts.clone(), total)?,
                    expected
                );
                if total > 0 {
                    assert!(matches!(
                        database.multi_get_bounded(&keys, opts, total - 1),
                        Err(Error::ResourceLimit { .. })
                    ));
                }
            }
        }
        database.flush()?;
        let keys = [[79], [0], [1], [1], [100]];
        assert_eq!(
            database.multi_get(&keys, ReadOptions::default())?,
            vec![
                None,
                Some(vec![0, 0]),
                Some(vec![1, 1]),
                Some(vec![1, 1]),
                None
            ]
        );
        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn public_database_scan_streams_multiple_sstables() -> Result<()> {
        let directory = temporary_directory("multi-file-range")?;
        let options = Options {
            data_block_size: 1024,
            l0_compaction_trigger: 8,
            l0_slowdown_trigger: 9,
            l0_stop_trigger: 10,
            ..Options::default()
        };
        let database = StreamingDatabase::open(&directory, options)?;

        for generation in 0..3_u64 {
            let mut batch = WriteBatch::new();
            for offset in 0..120_u64 {
                let index = generation
                    .checked_mul(120)
                    .and_then(|base| base.checked_add(offset))
                    .ok_or(Error::ResourceLimit {
                        resource: "test_key_index",
                        limit: u64::MAX,
                        observed: u64::MAX,
                    })?;
                batch.put(
                    format!("key-{index:04}").into_bytes(),
                    vec![u8::try_from(index % 251).unwrap_or(0); 256],
                )?;
            }
            database.write(batch, WriteOptions::sync())?;
            database.flush()?;
        }

        assert_eq!(database.file_inventory()?.live_sst.len(), 3);
        let rows = database
            .scan(
                b"key-0050".to_vec()..b"key-0310".to_vec(),
                ReadOptions::default(),
            )?
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(rows.len(), 260);
        assert!(rows.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert_eq!(
            rows.first().map(|row| row.0.as_slice()),
            Some(b"key-0050".as_slice())
        );
        assert_eq!(
            rows.last().map(|row| row.0.as_slice()),
            Some(b"key-0309".as_slice())
        );

        database.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn flush_trigger_compacts_l0_and_reopen_preserves_state() -> Result<()> {
        let directory = temporary_directory("leveled-reopen")?;
        let options = Options {
            l0_compaction_trigger: 2,
            l0_slowdown_trigger: 3,
            l0_stop_trigger: 4,
            target_sst_size: 1024 * 1024,
            ..Options::default()
        };
        let database = StreamingDatabase::open(&directory, options.clone())?;
        database.put(b"a", b"one", WriteOptions::sync())?;
        database.flush()?;
        database.put(b"b", b"two", WriteOptions::sync())?;
        database.flush()?;
        assert_eq!(database.get(b"a")?, Some(b"one".to_vec()));
        assert_eq!(database.get(b"b")?, Some(b"two".to_vec()));
        database.close()?;

        let reopened = StreamingDatabase::open(&directory, options)?;
        assert_eq!(reopened.get(b"a")?, Some(b"one".to_vec()));
        assert_eq!(reopened.get(b"b")?, Some(b"two".to_vec()));
        reopened.close()?;
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }
}
