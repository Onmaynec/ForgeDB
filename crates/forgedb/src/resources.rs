//! Opt-in shared resource budgets. Charges represent engine-owned estimates,
//! not allocator RSS or the process-wide operating system descriptor limit.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use forgedb_core::{Error, Result};
use forgedb_sstable::{BlockCache, CacheStats, TableHandlePool, TableHandleStats};

/// Limits shared by databases opened with the same governor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResourceLimits {
    /// Total descriptor slots, including the cached SST partition.
    pub file_descriptors: usize,
    /// Maximum resident SST handles shared by all databases.
    pub cached_sst_handles: usize,
    /// Slots reserved for transient directory sync/truncate.
    pub reserved_descriptors: usize,
    /// Combined mutable and immutable memtable charge.
    pub memtable_bytes: usize,
    /// Shared decoded block cache residency.
    pub block_cache_bytes: usize,
    /// Estimated retained SST index and filter memory.
    pub table_metadata_bytes: usize,
    /// Estimated retained scan state and decoded blocks.
    pub iterator_bytes: usize,
    /// Admission budget for synchronous and background flush/compaction/verification work.
    pub maintenance_bytes: usize,
}

impl ResourceLimits {
    /// Validates shared descriptor partitions without allocating a governor.
    pub fn validate(&self) -> Result<()> {
        let Some(noncached) = self.file_descriptors.checked_sub(self.cached_sst_handles) else {
            return Err(Error::invalid_argument(
                "file_descriptors",
                "cached SST slots exceed total",
            ));
        };
        if self.cached_sst_handles == 0
            || self.reserved_descriptors == 0
            || noncached.saturating_sub(self.reserved_descriptors) < 5
        {
            return Err(Error::invalid_argument(
                "file_descriptors",
                "require cached slots, reserved slots and at least five ordinary slots",
            ));
        }
        Ok(())
    }
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            file_descriptors: 1024,
            cached_sst_handles: 512,
            reserved_descriptors: 16,
            memtable_bytes: 256 * 1024 * 1024,
            block_cache_bytes: 256 * 1024 * 1024,
            table_metadata_bytes: 128 * 1024 * 1024,
            iterator_bytes: 128 * 1024 * 1024,
            maintenance_bytes: 512 * 1024 * 1024,
        }
    }
}

/// Point-in-time counters for one accounting budget.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BudgetStats {
    pub capacity: usize,
    pub used: usize,
    pub peak: usize,
    /// Fail-fast backpressure; no blocking waiter queue.
    pub rejected: u64,
}

/// Shared resource diagnostics. Independent snapshots, not a global atomic sample.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResourceStats {
    pub noncached_descriptors: BudgetStats,
    pub cached_handles: TableHandleStats,
    pub sst_reads_active: usize,
    pub sst_read_waiters: usize,
    pub critical_io_waiters: usize,
    pub memtables: BudgetStats,
    pub block_cache: CacheStats,
    pub table_metadata: BudgetStats,
    pub iterators: BudgetStats,
    pub maintenance: BudgetStats,
}

#[derive(Debug)]
pub(crate) struct Budget {
    name: &'static str,
    reserved: usize,
    stats: Mutex<BudgetStats>,
}

impl Budget {
    fn new(name: &'static str, capacity: usize, reserved: usize) -> Arc<Self> {
        Arc::new(Self {
            name,
            reserved,
            stats: Mutex::new(BudgetStats {
                capacity,
                ..BudgetStats::default()
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BudgetStats> {
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn stats(&self) -> BudgetStats {
        *self.lock()
    }

    pub(crate) fn acquire(self: &Arc<Self>, amount: usize, critical: bool) -> Result<Lease> {
        let mut stats = self.lock();
        let limit = if critical {
            stats.capacity
        } else {
            stats.capacity - self.reserved
        };
        let observed = stats.used.saturating_add(amount);
        if amount > limit.saturating_sub(stats.used) {
            stats.rejected = stats.rejected.saturating_add(1);
            return Err(Error::ResourceLimit {
                resource: self.name,
                limit: limit as u64,
                observed: observed as u64,
            });
        }
        stats.used = observed;
        stats.peak = stats.peak.max(observed);
        Ok(Lease {
            budget: Arc::clone(self),
            amount,
        })
    }

    /// Optional read-ahead never reports a rejection and leaves at least half
    /// of the shared budget available for mandatory iterator/other-source work.
    pub(crate) fn try_acquire_read_ahead(self: &Arc<Self>, amount: usize) -> Option<Lease> {
        let mut stats = self.lock();
        let soft_limit = (stats.capacity - self.reserved) / 2;
        if amount > soft_limit.saturating_sub(stats.used) {
            return None;
        }
        stats.used += amount;
        stats.peak = stats.peak.max(stats.used);
        Some(Lease {
            budget: Arc::clone(self),
            amount,
        })
    }
}

/// Move-only RAII charge. Release also happens on error and early return.
#[derive(Debug)]
pub(crate) struct Lease {
    budget: Arc<Budget>,
    amount: usize,
}

impl Lease {
    pub(crate) fn absorb(&mut self, mut other: Self) {
        debug_assert!(Arc::ptr_eq(&self.budget, &other.budget));
        self.amount += other.amount;
        other.amount = 0;
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.budget.lock().used -= self.amount;
    }
}

/// Share one instance between independently opened databases and column families.
/// Existing `Database::open` retains independent v1.0 behavior.
#[derive(Debug)]
pub struct ResourceGovernor {
    limits: ResourceLimits,
    pub(crate) descriptors: Arc<Budget>,
    critical_io: Mutex<()>,
    critical_waiters: AtomicUsize,
    pub(crate) memtables: Arc<Budget>,
    pub(crate) metadata: Arc<Budget>,
    pub(crate) iterators: Arc<Budget>,
    pub(crate) maintenance: Arc<Budget>,
    pub(crate) block_cache: Arc<BlockCache>,
    pub(crate) handle_pool: Arc<TableHandlePool>,
}

impl ResourceGovernor {
    pub fn new(limits: ResourceLimits) -> Result<Self> {
        limits.validate()?;
        let noncached = limits.file_descriptors - limits.cached_sst_handles;
        Ok(Self {
            limits,
            critical_io: Mutex::new(()),
            critical_waiters: AtomicUsize::new(0),
            descriptors: Budget::new(
                "shared_file_descriptors",
                noncached,
                limits.reserved_descriptors,
            ),
            memtables: Budget::new("shared_memtable_bytes", limits.memtable_bytes, 0),
            metadata: Budget::new(
                "shared_table_metadata_bytes",
                limits.table_metadata_bytes,
                0,
            ),
            iterators: Budget::new("shared_iterator_bytes", limits.iterator_bytes, 0),
            maintenance: Budget::new("shared_maintenance_bytes", limits.maintenance_bytes, 0),
            block_cache: Arc::new(BlockCache::new(limits.block_cache_bytes)),
            handle_pool: Arc::new(TableHandlePool::new(limits.cached_sst_handles)),
        })
    }

    #[must_use]
    pub const fn limits(&self) -> ResourceLimits {
        self.limits
    }

    pub(crate) fn lock_critical(&self) -> std::sync::MutexGuard<'_, ()> {
        self.critical_waiters.fetch_add(1, Ordering::Relaxed);
        let guard = self
            .critical_io
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.critical_waiters.fetch_sub(1, Ordering::Relaxed);
        guard
    }

    pub fn stats(&self) -> Result<ResourceStats> {
        let (sst_reads_active, sst_read_waiters) = self.handle_pool.read_activity();
        Ok(ResourceStats {
            sst_reads_active,
            sst_read_waiters,
            critical_io_waiters: self.critical_waiters.load(Ordering::Relaxed),
            noncached_descriptors: self.descriptors.stats(),
            cached_handles: self.handle_pool.stats()?,
            memtables: self.memtables.stats(),
            block_cache: self.block_cache.stats()?,
            table_metadata: self.metadata.stats(),
            iterators: self.iterators.stats(),
            maintenance: self.maintenance.stats(),
        })
    }
}

pub(crate) fn reserve(budget: Option<&Arc<Budget>>, amount: usize) -> Result<Option<Lease>> {
    budget
        .map(|budget| budget.acquire(amount, false))
        .transpose()
}
