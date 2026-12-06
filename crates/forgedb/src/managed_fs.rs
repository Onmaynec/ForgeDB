//! Native I/O with RAII accounting. Unmanaged opens preserve the previous API.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use forgedb_core::Result;
use forgedb_fs::{FileSystem, NativeFileSystem, NativeLockGuard, WritableFile};

use crate::resources::{Lease, ResourceGovernor};

#[derive(Clone, Debug, Default)]
pub(crate) struct ManagedFs(
    pub(crate) Option<Arc<ResourceGovernor>>,
    #[cfg(test)] pub(crate) Option<Arc<crate::fault::Faults>>,
);

#[derive(Debug)]
pub(crate) struct ManagedFile {
    // Drop the underlying handle before returning the permit.
    file: File,
    _permit: Option<Lease>,
    #[cfg(test)]
    faults: Option<Arc<crate::fault::Faults>>,
    #[cfg(test)]
    path: PathBuf,
}

impl Read for ManagedFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.file.read(buf)
    }
}
impl Write for ManagedFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        #[cfg(test)]
        if let Some(faults) = &self.faults {
            return faults.write(&self.path, &mut self.file, buf);
        }
        self.file.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}
impl Seek for ManagedFile {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.file.seek(position)
    }
}
impl WritableFile for ManagedFile {
    fn sync_all(&self) -> std::io::Result<()> {
        #[cfg(test)]
        if let Some(faults) = &self.faults {
            return faults.io(crate::fault::Op::Sync, &self.path, || self.file.sync_all());
        }
        self.file.sync_all()
    }
    fn sync_data(&self) -> std::io::Result<()> {
        #[cfg(test)]
        if let Some(faults) = &self.faults {
            return faults.io(crate::fault::Op::Sync, &self.path, || self.file.sync_data());
        }
        self.file.sync_data()
    }
}

#[derive(Debug)]
pub(crate) struct ManagedLock {
    lock: NativeLockGuard,
    resources: Option<Arc<ResourceGovernor>>,
    _permit: Option<Lease>,
}

impl Drop for ManagedLock {
    fn drop(&mut self) {
        // Retired cursors pin this same guard. Evict both caches before LOCK
        // is released, so a later open at the same path cannot see stale data.
        if let (Some(resources), Some(directory)) = (&self.resources, self.lock.path().parent()) {
            let _ = resources.handle_pool.evict_directory(directory);
            let _ = resources.block_cache.evict_directory(directory);
        }
    }
}

impl ManagedFs {
    pub(crate) fn new(resources: Option<Arc<ResourceGovernor>>) -> Self {
        Self(
            resources,
            #[cfg(test)]
            None,
        )
    }

    pub(crate) fn publish_new(&self, from: &Path, to: &Path) -> Result<()> {
        #[cfg(test)]
        if let Some(faults) = &self.1 {
            return faults.fs(crate::fault::Op::Rename, to, || {
                forgedb_fs::rename_no_replace(from, to)
            });
        }
        forgedb_fs::rename_no_replace(from, to)
    }

    pub(crate) fn remove_stage(&self, path: &Path) -> Result<()> {
        let remove = || {
            std::fs::remove_dir_all(path).map_err(|source| {
                forgedb_core::Error::io("cleanup_restore_stage", Some(path.to_owned()), source)
            })
        };
        #[cfg(test)]
        if let Some(faults) = &self.1 {
            return faults.fs(crate::fault::Op::Remove, path, remove);
        }
        remove()
    }

    fn permit(&self, critical: bool) -> Result<Option<Lease>> {
        self.0
            .as_ref()
            .map(|r| r.descriptors.acquire(1, critical))
            .transpose()
    }

    fn open(&self, _path: &Path, operation: impl FnOnce() -> Result<File>) -> Result<ManagedFile> {
        let permit = self.permit(false)?;
        Ok(ManagedFile {
            file: operation()?,
            _permit: permit,
            #[cfg(test)]
            faults: self.1.clone(),
            #[cfg(test)]
            path: _path.to_path_buf(),
        })
    }
}

impl FileSystem for ManagedFs {
    type SequentialReader = ManagedFile;
    type RandomAccessReader = ManagedFile;
    type WritableFile = ManagedFile;
    type LockGuard = ManagedLock;

    fn create_dir_all(&self, path: &Path) -> Result<()> {
        NativeFileSystem.create_dir_all(path)
    }
    fn open_sequential(&self, path: &Path) -> Result<ManagedFile> {
        self.open(path, || NativeFileSystem.open_sequential(path))
    }
    fn open_random_access(&self, path: &Path) -> Result<ManagedFile> {
        self.open(path, || NativeFileSystem.open_random_access(path))
    }
    fn create_writable(&self, path: &Path) -> Result<ManagedFile> {
        self.open(path, || NativeFileSystem.create_writable(path))
    }
    fn create_new_writable(&self, path: &Path) -> Result<ManagedFile> {
        self.open(path, || NativeFileSystem.create_new_writable(path))
    }
    fn open_appendable(&self, path: &Path) -> Result<ManagedFile> {
        self.open(path, || NativeFileSystem.open_appendable(path))
    }
    fn rename_atomic(&self, from: &Path, to: &Path) -> Result<()> {
        #[cfg(test)]
        if let Some(faults) = &self.1 {
            return faults.fs(crate::fault::Op::Rename, to, || {
                NativeFileSystem.rename_atomic(from, to)
            });
        }
        NativeFileSystem.rename_atomic(from, to)
    }
    fn remove_file(&self, path: &Path) -> Result<()> {
        #[cfg(test)]
        if let Some(faults) = &self.1 {
            return faults.fs(crate::fault::Op::Remove, path, || {
                NativeFileSystem.remove_file(path)
            });
        }
        NativeFileSystem.remove_file(path)
    }
    fn list_dir(&self, path: &Path) -> Result<Vec<PathBuf>> {
        let _permit = self.permit(false)?;
        NativeFileSystem.list_dir(path)
    }
    fn file_size(&self, path: &Path) -> Result<u64> {
        NativeFileSystem.file_size(path)
    }
    fn truncate_file(&self, path: &Path, length: u64) -> Result<()> {
        let _critical = self.0.as_ref().map(|r| r.lock_critical());
        let _permit = self.permit(true)?;
        #[cfg(test)]
        if let Some(faults) = &self.1 {
            return faults.fs(crate::fault::Op::Truncate, path, || {
                NativeFileSystem.truncate_file(path, length)
            });
        }
        NativeFileSystem.truncate_file(path, length)
    }
    fn sync_directory(&self, path: &Path) -> Result<()> {
        let _critical = self.0.as_ref().map(|r| r.lock_critical());
        let _permit = self.permit(true)?;
        #[cfg(test)]
        if let Some(faults) = &self.1 {
            return faults.fs(crate::fault::Op::DirectorySync, path, || {
                NativeFileSystem.sync_directory(path)
            });
        }
        NativeFileSystem.sync_directory(path)
    }
    fn lock_exclusive(&self, path: &Path) -> Result<ManagedLock> {
        let permit = self.permit(false)?;
        Ok(ManagedLock {
            lock: NativeFileSystem.lock_exclusive(path)?,
            resources: self.0.clone(),
            _permit: permit,
        })
    }
}
