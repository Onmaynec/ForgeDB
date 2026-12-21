//! Catalog-wide visibility barrier used by cross-family operations.
//!
//! Ordinary family operations take a shared lease. A coordinated multi-family
//! commit or catalog snapshot takes the exclusive lease. The lock order is:
//! catalog barrier -> family writer gates in ascending ColumnFamilyId order ->
//! participant WAL handles in the same order -> coordinator journal.
//!
//! This primitive is intentionally separate from the registry mutex: the latter
//! protects handle residency and registry metadata, not data visibility.

use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError};

use crate::{Error, Result};

#[derive(Debug, Default)]
pub(crate) struct CatalogBarrier {
    gate: RwLock<()>,
}

impl CatalogBarrier {
    pub(crate) fn read(&self) -> Result<RwLockReadGuard<'_, ()>> {
        self.gate.read().map_err(|_| poisoned())
    }

    pub(crate) fn write(&self) -> Result<RwLockWriteGuard<'_, ()>> {
        self.gate.write().map_err(|_| poisoned())
    }

    /// Returns None when another lease currently prevents the requested mode.
    pub(crate) fn try_read(&self) -> Result<Option<RwLockReadGuard<'_, ()>>> {
        match self.gate.try_read() {
            Ok(guard) => Ok(Some(guard)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Poisoned(_)) => Err(poisoned()),
        }
    }

    /// Returns None when another lease currently prevents the requested mode.
    pub(crate) fn try_write(&self) -> Result<Option<RwLockWriteGuard<'_, ()>>> {
        match self.gate.try_write() {
            Ok(guard) => Ok(Some(guard)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Poisoned(_)) => Err(poisoned()),
        }
    }
}

fn poisoned() -> Error {
    Error::InternalInvariant {
        invariant: "I-CATALOG-BARRIER",
        reason: "catalog visibility barrier poisoned".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_leases_allow_readers_and_block_exclusive_commit() -> Result<()> {
        let barrier = CatalogBarrier::default();
        let first = barrier.read()?;
        let second = barrier.try_read()?.expect("shared lease should coexist");
        assert!(barrier.try_write()?.is_none());
        drop(first);
        assert!(barrier.try_write()?.is_none());
        drop(second);
        assert!(barrier.try_write()?.is_some());
        Ok(())
    }

    #[test]
    fn exclusive_lease_blocks_readers_and_other_writers() -> Result<()> {
        let barrier = CatalogBarrier::default();
        let exclusive = barrier.write()?;
        assert!(barrier.try_read()?.is_none());
        assert!(barrier.try_write()?.is_none());
        drop(exclusive);
        assert!(barrier.try_read()?.is_some());
        Ok(())
    }

    #[test]
    fn exclusive_lease_is_released_on_guard_drop() -> Result<()> {
        let barrier = CatalogBarrier::default();
        {
            let _exclusive = barrier.write()?;
            assert!(barrier.try_read()?.is_none());
        }
        assert!(barrier.try_read()?.is_some());
        Ok(())
    }
}
