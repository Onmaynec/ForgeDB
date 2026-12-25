//! Файловая абстракция ForgeDB, native-реализация, блокировка и database identity.
//!
//! Crate изолирует platform-specific I/O, синхронизацию каталогов,
//! усечение файлов и process-level lock от WAL и публичного API.

mod filesystem;
mod identity;
mod native;
#[cfg(windows)]
#[allow(unsafe_code)]
mod windows_handle;

pub use filesystem::{FileSystem, RandomAccessReader, SequentialReader, WritableFile};
pub use identity::{
    IDENTITY_FILE_NAME, StorageIdentity, load_or_create_identity, read_catalog_identity,
    read_identity, read_storage_identity, replace_catalog_fence, replace_storage_identity,
};
pub use native::{NativeFileSystem, NativeLockGuard};

#[allow(unsafe_code)]
mod publish;
pub use publish::rename_no_replace;
