//! Bounded native SST read-handle cache for point and streaming reads.
//!
//! Один mutex удерживается на время seek/read: это осознанный обмен
//! параллелизма на строгий лимит открытых handles без oversubscription.
//! Старые VersionSet разделяют один pool через Arc, а ownership удаления SST
//! по-прежнему определяется reference-aware TableReader lifetime.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use forgedb_core::{DatabaseId, Error, Result};
use forgedb_fs::{FileSystem, NativeFileSystem};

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
    file: File,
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

/// Кэш native SST-файлов для GET/streaming reads, использующий общую mutex-границу.
/// Не кэширует декодированные blocks; этим занимается отдельный BlockCache.
#[derive(Debug)]
pub struct TableHandlePool {
    capacity: usize,
    state: Mutex<PoolState>,
    waiting: AtomicUsize,
    active: AtomicUsize,
}

impl TableHandlePool {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            state: Mutex::new(PoolState::default()),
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
    /// Serialized read гарантирует, что во время callback pooled File не
    /// выселится/не будет удалён другим потоком.
    pub fn with_file<T>(
        &self,
        path: &Path,
        identity: DatabaseId,
        metadata: &TableMeta,
        read: impl FnOnce(&mut File) -> Result<T>,
    ) -> Result<T> {
        let waiting = Gauge::enter(&self.waiting);
        let mut state = self.lock()?;
        drop(waiting);
        let _active = Gauge::enter(&self.active);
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
            if self.capacity == 0 {
                return Err(Error::invalid_argument(
                    "table_cache_capacity",
                    "table cache capacity должен быть больше нуля",
                ));
            }
            // Ordered (last-access, number) LRU: O(log N) вместо
            // линейного обхода всех resident handles при каждом eviction.
            // Сначала закрываем старый FD, чтобы не превышать budget на reopen.
            if state.opened.len() >= self.capacity {
                let (access, oldest) =
                    state
                        .lru
                        .iter()
                        .next()
                        .cloned()
                        .ok_or(Error::InternalInvariant {
                            invariant: "I-SST-HANDLE-LRU",
                            reason: "open_handles > 0, но LRU пуст".to_owned(),
                        })?;
                state.lru.remove(&(access, oldest.clone()));
                state
                    .opened
                    .remove(&oldest)
                    .ok_or(Error::InternalInvariant {
                        invariant: "I-SST-HANDLE-LRU",
                        reason: "LRU ссылается на отсутствующий File".to_owned(),
                    })?;
                state.evictions = state.evictions.saturating_add(1);
            }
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
                    file,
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
            .ok_or(Error::InternalInvariant {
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
        let entry = state.opened.get_mut(path).ok_or(Error::InternalInvariant {
            invariant: "I-SST-HANDLE-LRU",
            reason: "открытый reader отсутствует в pool".to_owned(),
        })?;
        entry.access = access;
        read(&mut entry.file)
    }

    /// При удалении retired SST закрыть cached handle ДО Windows remove_file.
    /// Вызывающий код проверил, что TableReader больше не удерживается snapshot.
    pub fn evict_table(&self, file_number: u64) -> Result<()> {
        self.evict_matching(|_, number| number == file_number)
    }

    /// Evict only the specified path in a shared pool.
    pub fn evict_path(&self, path: &Path) -> Result<()> {
        Self::remove_path(&mut *self.lock()?, path)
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
