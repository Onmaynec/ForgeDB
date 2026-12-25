use std::fs::{self, File, Metadata, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use forgedb_core::{Error, Result};

use crate::FileSystem;

/// Безопасная native-реализация файловой системы.
#[derive(Clone, Copy, Debug, Default)]
pub struct NativeFileSystem;

/// Guard, удерживающий эксклюзивную системную блокировку файла.
#[derive(Debug)]
pub struct NativeLockGuard {
    file: File,
    path: PathBuf,
}

impl Drop for NativeLockGuard {
    fn drop(&mut self) {
        // Explicit unlock avoids a transient inherited descriptor during
        // concurrent process spawn retaining flock after the owning guard drops.
        let _ = self.file.unlock();
    }
}

impl NativeLockGuard {
    /// Возвращает путь lock-файла.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Возвращает заблокированный handle для диагностики.
    #[must_use]
    pub fn file(&self) -> &File {
        &self.file
    }
}

// Mutations of database files must not truncate or append through a linked
// leaf. Check the opened handle before performing any destructive operation.
// This is defense in depth for trusted directories, not a sandbox against
// concurrent modification of ancestor directories by a privileged process.
fn validate_mutable_metadata(metadata: &Metadata, path: &Path) -> Result<()> {
    if !metadata.is_file() {
        return Err(Error::invalid_argument(
            "path",
            format!("not a regular database file: {}", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(Error::invalid_argument(
                "path",
                format!("database file has multiple hard links: {}", path.display()),
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(Error::invalid_argument(
                "path",
                format!("database file is a reparse point: {}", path.display()),
            ));
        }
    }
    Ok(())
}

fn open_mutable(path: &Path, options: &mut OpenOptions, operation: &'static str) -> Result<File> {
    open_mutable_checked(path, options, operation, || Ok(()), || Ok(()))
}

// Hooks allow deterministic substitution tests at the two check/open
// boundaries without timing-sensitive competing threads or public test APIs.
fn open_mutable_checked(
    path: &Path,
    options: &mut OpenOptions,
    operation: &'static str,
    before_open: impl FnOnce() -> Result<()>,
    after_open: impl FnOnce() -> Result<()>,
) -> Result<File> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => validate_mutable_metadata(&metadata, path)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(Error::io(operation, Some(path.into()), error)),
    }

    // Linux's no-follow flag prevents a leaf symlink substitution between
    // inspection and open on the Linux x86-64 runner. Nonblocking open
    // prevents a substituted FIFO from hanging before its type is checked;
    // regular-file I/O is unaffected.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o400000;
        const O_NONBLOCK: i32 = 0o4000;
        options.custom_flags(O_NOFOLLOW | O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    before_open()?;
    let file = options
        .open(path)
        .map_err(|source| Error::io(operation, Some(path.into()), source))?;
    after_open()?;
    let opened = file
        .metadata()
        .map_err(|source| Error::io(operation, Some(path.into()), source))?;
    validate_mutable_metadata(&opened, path)?;
    let named = fs::symlink_metadata(path)
        .map_err(|source| Error::io(operation, Some(path.into()), source))?;
    validate_mutable_metadata(&named, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.dev() != named.dev() || opened.ino() != named.ino() {
            return Err(Error::invalid_argument(
                "path",
                format!("database file changed during open: {}", path.display()),
            ));
        }
    }
    #[cfg(windows)]
    crate::windows_handle::validate_handle(&file, path)
        .map_err(|source| Error::io(operation, Some(path.into()), source))?;
    Ok(file)
}

impl FileSystem for NativeFileSystem {
    type SequentialReader = File;
    type RandomAccessReader = File;
    type WritableFile = File;
    type LockGuard = NativeLockGuard;

    fn create_dir_all(&self, path: &Path) -> Result<()> {
        fs::create_dir_all(path)
            .map_err(|source| Error::io("create_dir_all", Some(path.into()), source))
    }

    fn open_sequential(&self, path: &Path) -> Result<Self::SequentialReader> {
        File::open(path).map_err(|source| Error::io("open_sequential", Some(path.into()), source))
    }

    fn open_random_access(&self, path: &Path) -> Result<Self::RandomAccessReader> {
        File::open(path)
            .map_err(|source| Error::io("open_random_access", Some(path.into()), source))
    }

    fn create_writable(&self, path: &Path) -> Result<Self::WritableFile> {
        let file = open_mutable(
            path,
            OpenOptions::new().create(true).truncate(false).write(true),
            "create_writable",
        )?;
        file.set_len(0)
            .map_err(|source| Error::io("create_writable", Some(path.into()), source))?;
        Ok(file)
    }

    fn create_new_writable(&self, path: &Path) -> Result<Self::WritableFile> {
        open_mutable(
            path,
            OpenOptions::new().create_new(true).read(true).write(true),
            "create_new_writable",
        )
    }

    fn open_appendable(&self, path: &Path) -> Result<Self::WritableFile> {
        open_mutable(
            path,
            OpenOptions::new().create(true).read(true).append(true),
            "open_appendable",
        )
    }

    fn rename_atomic(&self, from: &Path, to: &Path) -> Result<()> {
        fs::rename(from, to).map_err(|source| {
            Error::io(
                "rename_atomic",
                Some(PathBuf::from(format!(
                    "{} -> {}",
                    from.display(),
                    to.display()
                ))),
                source,
            )
        })
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        fs::remove_file(path).map_err(|source| Error::io("remove_file", Some(path.into()), source))
    }

    fn list_dir(&self, path: &Path) -> Result<Vec<PathBuf>> {
        let entries = fs::read_dir(path)
            .map_err(|source| Error::io("list_dir", Some(path.into()), source))?;
        let mut paths = Vec::new();
        for entry in entries {
            let entry =
                entry.map_err(|source| Error::io("list_dir_entry", Some(path.into()), source))?;
            paths.push(entry.path());
        }
        paths.sort();
        Ok(paths)
    }

    fn file_size(&self, path: &Path) -> Result<u64> {
        fs::metadata(path)
            .map(|metadata| metadata.len())
            .map_err(|source| Error::io("file_size", Some(path.into()), source))
    }

    fn truncate_file(&self, path: &Path, length: u64) -> Result<()> {
        let file = open_mutable(
            path,
            OpenOptions::new().read(true).write(true),
            "open_for_truncate",
        )?;
        file.set_len(length)
            .map_err(|source| Error::io("truncate_file", Some(path.into()), source))?;
        file.sync_all()
            .map_err(|source| Error::io("sync_truncated_file", Some(path.into()), source))
    }

    fn sync_directory(&self, path: &Path) -> Result<()> {
        sync_directory_native(path)
            .map_err(|source| Error::io("sync_directory", Some(path.into()), source))
    }

    fn lock_exclusive(&self, path: &Path) -> Result<Self::LockGuard> {
        let file = open_mutable(
            path,
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true),
            "open_lock_file",
        )?;
        match file.try_lock() {
            Ok(()) => Ok(NativeLockGuard {
                file,
                path: path.to_path_buf(),
            }),
            Err(TryLockError::WouldBlock) => Err(Error::Busy {
                reason: format!("блокировка базы уже удерживается: {}", path.display()),
            }),
            Err(TryLockError::Error(source)) => {
                Err(Error::io("lock_exclusive", Some(path.into()), source))
            }
        }
    }
}

#[cfg(unix)]
fn sync_directory_native(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(windows)]
fn sync_directory_native(path: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?
        .sync_all()
}

#[cfg(not(any(unix, windows)))]
fn sync_directory_native(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temporary_directory(name: &str) -> Result<PathBuf> {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("forgedb-{name}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&path)
            .map_err(|source| Error::io("create_test_directory", Some(path.clone()), source))?;
        Ok(path)
    }

    #[test]
    fn second_exclusive_lock_is_rejected() -> Result<()> {
        let directory = temporary_directory("lock")?;
        let path = directory.join("LOCK");
        let filesystem = NativeFileSystem;
        let first = filesystem.lock_exclusive(&path)?;
        assert!(matches!(
            filesystem.lock_exclusive(&path),
            Err(Error::Busy { .. })
        ));
        drop(first);
        let second = filesystem.lock_exclusive(&path)?;
        drop(second);
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn mutations_reject_linked_leaves_without_touching_target() -> Result<()> {
        use std::os::unix::fs::symlink;

        let directory = temporary_directory("linked-leaves")?;
        let target = directory.join("target");
        let symbolic = directory.join("symbolic");
        let hard = directory.join("hard");
        fs::write(&target, b"preserve")
            .map_err(|error| Error::io("test_write", Some(target.clone()), error))?;
        symlink(&target, &symbolic)
            .map_err(|error| Error::io("test_symlink", Some(symbolic.clone()), error))?;
        fs::hard_link(&target, &hard)
            .map_err(|error| Error::io("test_hardlink", Some(hard.clone()), error))?;
        let filesystem = NativeFileSystem;
        for path in [&symbolic, &hard, &target] {
            assert!(filesystem.create_writable(path).is_err());
            assert!(filesystem.create_new_writable(path).is_err());
            assert!(filesystem.open_appendable(path).is_err());
            assert!(filesystem.truncate_file(path, 0).is_err());
            assert!(filesystem.lock_exclusive(path).is_err());
        }
        assert_eq!(
            fs::read(&target).map_err(|error| Error::io(
                "test_read",
                Some(target.clone()),
                error
            ))?,
            b"preserve"
        );
        fs::remove_dir_all(&directory)
            .map_err(|error| Error::io("test_cleanup", Some(directory), error))?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn mutations_reject_windows_hard_links_without_touching_target() -> Result<()> {
        let directory = temporary_directory("windows-hard-links")?;
        let target = directory.join("target");
        let hard = directory.join("alias");
        fs::write(&target, b"preserve")
            .map_err(|error| Error::io("test_write", Some(target.clone()), error))?;
        fs::hard_link(&target, &hard)
            .map_err(|error| Error::io("test_hardlink", Some(hard.clone()), error))?;
        let filesystem = NativeFileSystem;
        for path in [&target, &hard] {
            assert!(filesystem.create_writable(path).is_err());
            assert!(filesystem.create_new_writable(path).is_err());
            assert!(filesystem.open_appendable(path).is_err());
            assert!(filesystem.truncate_file(path, 0).is_err());
            assert!(filesystem.lock_exclusive(path).is_err());
        }
        assert_eq!(
            fs::read(&target).map_err(|error| Error::io(
                "test_read",
                Some(target.clone()),
                error
            ))?,
            b"preserve"
        );
        fs::remove_dir_all(&directory)
            .map_err(|error| Error::io("test_cleanup", Some(directory), error))?;
        Ok(())
    }

    #[test]
    fn rejects_leaf_replacement_between_open_and_validation() -> Result<()> {
        let directory = temporary_directory("leaf-replacement")?;
        let path = directory.join("target");
        let original = directory.join("original");
        fs::write(&path, b"original")
            .map_err(|e| Error::io("test_write", Some(path.clone()), e))?;
        let result = open_mutable_checked(
            &path,
            OpenOptions::new().write(true).truncate(false),
            "test_checked_open",
            || Ok(()),
            || {
                fs::rename(&path, &original)
                    .map_err(|e| Error::io("test_rename", Some(path.clone()), e))?;
                fs::write(&path, b"replacement")
                    .map_err(|e| Error::io("test_write", Some(path.clone()), e))?;
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(
            fs::read(&path).map_err(|e| Error::io("test_read", Some(path.clone()), e))?,
            b"replacement"
        );
        assert_eq!(
            fs::read(&original).map_err(|e| Error::io("test_read", Some(original), e))?,
            b"original"
        );
        fs::remove_dir_all(&directory)
            .map_err(|e| Error::io("test_cleanup", Some(directory), e))?;
        Ok(())
    }

    #[test]
    fn rejects_hard_link_added_after_exclusive_creation() -> Result<()> {
        let directory = temporary_directory("new-linked-leaf")?;
        let path = directory.join("new");
        let alias = directory.join("alias");
        let result = open_mutable_checked(
            &path,
            OpenOptions::new().create_new(true).read(true).write(true),
            "test_checked_create",
            || Ok(()),
            || {
                fs::hard_link(&path, &alias)
                    .map_err(|e| Error::io("test_link", Some(alias.clone()), e))
            },
        );
        assert!(result.is_err());
        assert_eq!(NativeFileSystem.file_size(&alias)?, 0);
        fs::remove_dir_all(&directory)
            .map_err(|e| Error::io("test_cleanup", Some(directory), e))?;
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn rejects_fifo_substituted_after_preflight_without_hanging() -> Result<()> {
        let directory = temporary_directory("fifo-substitution")?;
        let path = directory.join("target");
        fs::write(&path, b"original")
            .map_err(|e| Error::io("test_write", Some(path.clone()), e))?;
        let result = open_mutable_checked(
            &path,
            OpenOptions::new().write(true).truncate(false),
            "test_checked_open",
            || {
                fs::remove_file(&path)
                    .map_err(|e| Error::io("test_remove", Some(path.clone()), e))?;
                let output = std::process::Command::new("mkfifo")
                    .arg(&path)
                    .status()
                    .map_err(|e| Error::io("test_mkfifo", Some(path.clone()), e))?;
                if !output.success() {
                    return Err(Error::invalid_argument("test", "mkfifo failed"));
                }
                Ok(())
            },
            || Ok(()),
        );
        assert!(result.is_err());
        fs::remove_dir_all(&directory)
            .map_err(|e| Error::io("test_cleanup", Some(directory), e))?;
        Ok(())
    }

    #[test]
    fn truncate_file_persists_new_length() -> Result<()> {
        let directory = temporary_directory("truncate")?;
        let path = directory.join("test.bin");
        let mut file = File::create(&path)
            .map_err(|source| Error::io("create_test_file", Some(path.clone()), source))?;
        file.write_all(b"123456")
            .map_err(|source| Error::io("write_test_file", Some(path.clone()), source))?;
        file.sync_all()
            .map_err(|source| Error::io("sync_test_file", Some(path.clone()), source))?;
        drop(file);
        NativeFileSystem.truncate_file(&path, 3)?;
        assert_eq!(NativeFileSystem.file_size(&path)?, 3);
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }
}
