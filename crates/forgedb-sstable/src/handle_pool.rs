//! Bounded native SST read-handle cache for point and streaming reads.
//!
//! Pool lock protects metadata and admission only. Pinned handles cannot be
//! evicted; Unix and Windows positional reads share a descriptor without sharing its cursor.
//! Старые VersionSet разделяют один pool через Arc, а ownership удаления SST
//! по-прежнему определяется reference-aware TableReader lifetime.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};

use forgedb_core::{DatabaseId, Error, Result};
use forgedb_fs::{FileSystem, NativeFileSystem, RandomAccessReader};

use crate::{SST_HEADER_SIZE, TableMeta, decode_header, read_exact_at};

/// Диагностика resident SST handles (point GET, streaming scan, compaction inputs).
/// Metadata validation, SST writes, WAL/MANIFEST/LOCK вне счётчика; shared pool может включать несколько DB.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TableHandleStats {
    /// Конфигурационный максимум resident SST handles этого pool.
    pub capacity: usize,
    /// Текущее число open handles внутри LRU.
    pub open_handles: usize,
    /// Повторные чтения уже открытого файла.
    pub hits: u64,
    /// Открытия нового handle, включая повторные после eviction.
    pub misses: u64,
    /// Закрытия LRU handle при достижении capacity.
    pub evictions: u64,
    /// Повторные открытия ранее использованного SST file number.
    pub reopens: u64,
}

#[derive(Debug)]
struct CachedHandle {
    identity: DatabaseId,
    number: u64,
    file: Arc<RwLock<File>>,
    access: u64,
}

#[derive(Debug, Default)]
struct PoolState {
    opened: BTreeMap<PathBuf, CachedHandle>,
    seen: BTreeMap<PathBuf, u64>,
    // Sorted LRU: (access counter, SST number). O(log N) insert/eviction.
    lru: BTreeSet<(u64, PathBuf)>,
    clock: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
    reopens: u64,
}

impl PoolState {
    fn tick(&mut self) -> u64 {
        self.clock = self.clock.saturating_add(1);
        self.clock
    }
}

/// Кэш SST handles с pin-aware eviction и параллельными чтениями.
/// Не кэширует декодированные blocks; этим занимается отдельный BlockCache.
#[derive(Debug)]
pub struct TableHandlePool {
    capacity: usize,
    state: Mutex<PoolState>,
    changed: Condvar,
    waiting: AtomicUsize,
    active: AtomicUsize,
}

impl TableHandlePool {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            state: Mutex::new(PoolState::default()),
            changed: Condvar::new(),
            waiting: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
        }
    }

    /// Independent active and waiting read gauges, sampled without the pool mutex.
    #[must_use]
    pub fn read_activity(&self) -> (usize, usize) {
        (
            self.active.load(Ordering::Relaxed),
            self.waiting.load(Ordering::Relaxed),
        )
    }

    pub fn stats(&self) -> Result<TableHandleStats> {
        let state = self.lock()?;
        Ok(TableHandleStats {
            capacity: self.capacity,
            open_handles: state.opened.len(),
            hits: state.hits,
            misses: state.misses,
            evictions: state.evictions,
            reopens: state.reopens,
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, PoolState>> {
        self.state.lock().map_err(|_| Error::InternalInvariant {
            invariant: "I-SST-HANDLE-POOL-MUTEX",
            reason: "SST native handle pool mutex poisoned".to_owned(),
        })
    }

    /// Использовать открытый native File или создать заново после LRU eviction.
    /// Reopen перепроверяет file length, header checksum, DB identity, number,
    /// sequence range. Data block checksum проверяется вызывающим кодом.
    ///
    /// Compatibility callback with exclusive access to this file cursor.
    /// Different files can be read concurrently; the pool lock is not held.
    pub fn with_file<T>(
        &self,
        path: &Path,
        identity: DatabaseId,
        metadata: &TableMeta,
        read: impl FnOnce(&mut File) -> Result<T>,
    ) -> Result<T> {
        let lease = self.pin(path, identity, metadata)?;
        let waiting = Gauge::enter(&self.waiting);
        let mut file = lease.file()?.write().map_err(|_| file_lock_error())?;
        drop(waiting);
        let _active = Gauge::enter(&self.active);
        read(&mut file)
    }

    /// Uses positional I/O on Unix and Windows, a per-file cursor lock elsewhere.
    /// No duplicate file descriptors; pinned handles count toward the capacity.
    pub fn with_reader<T>(
        &self,
        path: &Path,
        identity: DatabaseId,
        metadata: &TableMeta,
        read: impl FnOnce(&mut dyn RandomAccessReader) -> Result<T>,
    ) -> Result<T> {
        #[cfg(any(unix, windows))]
        {
            let lease = self.pin(path, identity, metadata)?;
            let waiting = Gauge::enter(&self.waiting);
            let file = lease.file()?.read().map_err(|_| file_lock_error())?;
            drop(waiting);
            let _active = Gauge::enter(&self.active);
            let mut reader = PositionedReader {
                file: &file,
                offset: 0,
            };
            read(&mut reader)
        }
        #[cfg(not(any(unix, windows)))]
        self.with_file(path, identity, metadata, |file| read(file))
    }

    fn wait<'a>(&self, state: MutexGuard<'a, PoolState>) -> Result<MutexGuard<'a, PoolState>> {
        self.changed.wait(state).map_err(|_| file_lock_error())
    }

    fn pin(
        &self,
        path: &Path,
        identity: DatabaseId,
        metadata: &TableMeta,
    ) -> Result<HandleLease<'_>> {
        let waiting = Gauge::enter(&self.waiting);
        let mut state = self.lock()?;
        if self.capacity == 0 {
            return Err(Error::invalid_argument(
                "table_cache_capacity",
                "table cache capacity должен быть больше нуля",
            ));
        }
        // A sequential reader normally owns the hottest handle. No LRU
        // mutation or PathBuf allocation is necessary when its rank is unchanged.
        if let Some(h) = state.opened.get(path)
            && h.access == state.clock
            && h.identity == identity
            && h.number == metadata.file_number
        {
            let file = Arc::clone(&h.file);
            state.hits = state.hits.saturating_add(1);
            return Ok(HandleLease {
                pool: self,
                file: Some(file),
            });
        }
        // Capacity includes pinned handles. Wait when every resident handle is
        // active; never close a pinned descriptor or temporarily oversubscribe.
        while !state.opened.contains_key(path) && state.opened.len() >= self.capacity {
            let candidate = state
                .lru
                .iter()
                .find(|(_, path)| {
                    state
                        .opened
                        .get(path)
                        .is_some_and(|handle| Arc::strong_count(&handle.file) == 1)
                })
                .cloned();
            if let Some((access, oldest)) = candidate {
                state.lru.remove(&(access, oldest.clone()));
                state.opened.remove(&oldest);
                state.evictions = state.evictions.saturating_add(1);
                break;
            }
            state = self.wait(state)?;
        }
        drop(waiting);
        let number = metadata.file_number;
        let was_open = state.opened.contains_key(path);
        if let Some(existing) = state.opened.get(path) {
            if existing.identity != identity || existing.number != number {
                return Err(Error::corruption(
                    "SSTable handle",
                    "cached path belongs to another database",
                ));
            }
        } else {
            let actual_size = NativeFileSystem.file_size(path)?;
            if actual_size != metadata.file_size {
                return Err(Error::corruption(
                    "SSTable handle reopen",
                    "физический SST размер не совпадает с проверенным MANIFEST",
                ));
            }
            let mut file = NativeFileSystem.open_random_access(path)?;
            let mut header = [0_u8; SST_HEADER_SIZE];
            read_exact_at(&mut file, path, 0, &mut header, "reopen_sstable_header")?;
            let decoded = decode_header(&header, identity, number)?;
            if decoded.smallest_sequence != metadata.smallest_sequence
                || decoded.largest_sequence != metadata.largest_sequence
            {
                return Err(Error::corruption(
                    "SSTable handle reopen",
                    "последовательности в header не совпадают с MANIFEST",
                ));
            }
            if state.seen.contains_key(path) {
                state.reopens = state.reopens.saturating_add(1);
            } else {
                state.seen.insert(path.to_path_buf(), number);
            }
            state.misses = state.misses.saturating_add(1);
            let access = state.tick();
            state.opened.insert(
                path.to_path_buf(),
                CachedHandle {
                    identity,
                    number,
                    file: Arc::new(RwLock::new(file)),
                    access,
                },
            );
        }

        // Счётчик hit учитывает только повторное использование уже открытого FD.
        // A successful first open is miss, not hit.
        if was_open {
            state.hits = state.hits.saturating_add(1);
        }
        // Всегда держим LRU и opened в одинаковом состоянии.
        // Даже при повторном чтении File владеет handle до конца callback.
        let previous = state
            .opened
            .get(path)
            .ok_or_else(|| Error::InternalInvariant {
                invariant: "I-SST-HANDLE-LRU",
                reason: "открытый reader отсутствует в pool".to_owned(),
            })?
            .access;
        if was_open && !state.lru.remove(&(previous, path.to_path_buf())) {
            return Err(Error::InternalInvariant {
                invariant: "I-SST-HANDLE-LRU",
                reason: "resident handle отсутствует в LRU индексе".to_owned(),
            });
        }
        let access = state.tick();
        state.lru.insert((access, path.to_path_buf()));
        let entry = state
            .opened
            .get_mut(path)
            .ok_or_else(|| Error::InternalInvariant {
                invariant: "I-SST-HANDLE-LRU",
                reason: "открытый reader отсутствует в pool".to_owned(),
            })?;
        entry.access = access;
        Ok(HandleLease {
            pool: self,
            file: Some(Arc::clone(&entry.file)),
        })
    }

    /// При удалении retired SST закрыть cached handle ДО Windows remove_file.
    /// Вызывающий код проверил, что TableReader больше не удерживается snapshot.
    pub fn evict_table(&self, file_number: u64) -> Result<()> {
        self.evict_matching(|_, number| number == file_number)
    }

    /// Evict only the specified path in a shared pool.
    pub fn evict_path(&self, path: &Path) -> Result<()> {
        let mut state = self.lock()?;
        while state
            .opened
            .get(path)
            .is_some_and(|handle| Arc::strong_count(&handle.file) > 1)
        {
            state = self.wait(state)?;
        }
        Self::remove_path(&mut state, path)
    }

    /// Release all cached handles belonging to one database.
    pub fn evict_directory(&self, directory: &Path) -> Result<()> {
        self.evict_matching(|path, _| path.parent() == Some(directory))
    }

    fn evict_matching(&self, matches: impl Fn(&Path, u64) -> bool) -> Result<()> {
        let mut state = self.lock()?;
        let paths = state
            .seen
            .iter()
            .filter(|(p, number)| matches(p, **number))
            .map(|(p, _)| p.clone())
            .collect::<Vec<_>>();
        for path in paths {
            while state
                .opened
                .get(&path)
                .is_some_and(|handle| Arc::strong_count(&handle.file) > 1)
            {
                state = self.wait(state)?;
            }
            Self::remove_path(&mut state, &path)?;
        }
        Ok(())
    }

    fn remove_path(state: &mut PoolState, path: &Path) -> Result<()> {
        if let Some(removed) = state.opened.remove(path) {
            if !state.lru.remove(&(removed.access, path.to_path_buf())) {
                return Err(Error::InternalInvariant {
                    invariant: "I-SST-HANDLE-LRU",
                    reason: "evicted handle отсутствует в LRU индексе".to_owned(),
                });
            }
            state.evictions = state.evictions.saturating_add(1);
        }
        state.seen.remove(path);
        Ok(())
    }
}

struct Gauge<'a>(&'a AtomicUsize);

impl<'a> Gauge<'a> {
    fn enter(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for Gauge<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn file_lock_error() -> Error {
    Error::InternalInvariant {
        invariant: "I-SST-HANDLE-LOCK",
        reason: "SST handle lock poisoned".into(),
    }
}

struct HandleLease<'a> {
    pool: &'a TableHandlePool,
    file: Option<Arc<RwLock<File>>>,
}

impl HandleLease<'_> {
    fn file(&self) -> Result<&RwLock<File>> {
        // File is Some throughout the callback. Drop takes it after the read.
        self.file.as_deref().ok_or_else(file_lock_error)
    }
}
impl Drop for HandleLease<'_> {
    fn drop(&mut self) {
        let _state = self
            .pool
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(self.file.take());
        self.pool.changed.notify_all();
    }
}

#[cfg(any(unix, windows))]
struct PositionedReader<'a> {
    file: &'a File,
    offset: u64,
}

#[cfg(any(unix, windows))]
impl std::io::Read for PositionedReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        #[cfg(unix)]
        let count = std::os::unix::fs::FileExt::read_at(self.file, buffer, self.offset)?;
        // seek_read may update the OS cursor. Every read supplies an explicit
        // offset and with_file holds the exclusive guard for cursor-based I/O.
        #[cfg(windows)]
        let count = std::os::windows::fs::FileExt::seek_read(self.file, buffer, self.offset)?;
        self.offset = self
            .offset
            .checked_add(count as u64)
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        Ok(count)
    }
}

#[cfg(any(unix, windows))]
impl std::io::Seek for PositionedReader<'_> {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::{ErrorKind, SeekFrom};
        self.offset = match position {
            SeekFrom::Start(offset) => offset,
            SeekFrom::Current(delta) => self
                .offset
                .checked_add_signed(delta)
                .ok_or(ErrorKind::InvalidInput)?,
            SeekFrom::End(delta) => self
                .file
                .metadata()?
                .len()
                .checked_add_signed(delta)
                .ok_or(ErrorKind::InvalidInput)?,
        };
        Ok(self.offset)
    }
}
