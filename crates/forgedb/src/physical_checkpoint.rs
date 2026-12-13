//! Portable physical checkpoints: copy only authoritative live files into a
//! private sibling staging tree, verify, then publish without replacement.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use forgedb_fs::{FileSystem, WritableFile};

use crate::archive::{
    absolute_destination, cleanup_error, publish, require_new_path, temporary_path,
};
use crate::managed_fs::ManagedFs;
use crate::{ColumnFamilyId, DatabaseId, Error, Result, SequenceNumber};

/// Typed file coordinates. No path components come from a backup index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LiveFile {
    Identity,
    Current,
    Manifest(u64),
    Wal(u64),
    Sst(u64),
    Registry,
}

impl LiveFile {
    pub(crate) fn name(self) -> String {
        match self {
            Self::Identity => forgedb_fs::IDENTITY_FILE_NAME.into(),
            Self::Current => forgedb_manifest::CURRENT_FILE_NAME.into(),
            Self::Manifest(n) => forgedb_manifest::manifest_file_name(n),
            Self::Wal(n) => forgedb_wal::wal_file_name(n),
            Self::Sst(n) => forgedb_sstable::sst_file_name(n),
            Self::Registry => crate::column_families::REGISTRY_NAME.into(),
        }
    }
}

/// Bounds for a single physical checkpoint. Limits include copied file bytes,
/// not filesystem allocation granularity, LOCK files or verification memory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PhysicalCheckpointLimits {
    pub max_bytes: u64,
    pub max_files: usize,
}

impl Default for PhysicalCheckpointLimits {
    fn default() -> Self {
        Self {
            max_bytes: u64::MAX,
            max_files: 1_000_000,
        }
    }
}

/// Persisted identity and visible sequence of one family in the checkpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckpointFamily {
    pub id: ColumnFamilyId,
    pub database_id: DatabaseId,
    pub sequence: Option<SequenceNumber>,
}

/// Successfully published physical checkpoint.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PhysicalCheckpointReport {
    pub bytes: u64,
    pub files: usize,
    pub families: Vec<CheckpointFamily>,
}

/// Offline helper limits, including a catalog size preflight.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CheckpointLimits {
    pub max_bytes: u64,
    pub max_files: u64,
    pub max_families: usize,
}

impl Default for CheckpointLimits {
    fn default() -> Self {
        Self {
            max_bytes: 1024 * 1024 * 1024 * 1024,
            max_files: 1_000_000,
            max_families: 1025,
        }
    }
}

/// Summary from the offline checkpoint helper.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CheckpointReport {
    pub families: usize,
    pub files: u64,
    pub bytes: u64,
}

/// Open a closed source read-only and publish a verified independent copy.
pub fn create_physical_checkpoint(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    mut options: crate::Options,
    limits: CheckpointLimits,
) -> Result<CheckpointReport> {
    options.read_only = true;
    options.create_if_missing = false;
    options.error_if_exists = false;
    let group = crate::ColumnFamilies::open(source, options)?;
    let count = group.list()?.len();
    if count > limits.max_families {
        return Err(Error::ResourceLimit {
            resource: "checkpoint_families",
            limit: limits.max_families as u64,
            observed: count as u64,
        });
    }
    let report = group.physical_checkpoint(
        destination,
        PhysicalCheckpointLimits {
            max_bytes: limits.max_bytes,
            max_files: usize::try_from(limits.max_files).unwrap_or(usize::MAX),
        },
    )?;
    group.close()?;
    Ok(CheckpointReport {
        families: report.families.len(),
        bytes: report.bytes,
        files: report.files as u64,
    })
}

pub(crate) struct CheckpointCopy<'a> {
    pub(crate) filesystem: &'a ManagedFs,
    limits: PhysicalCheckpointLimits,
    pub(crate) report: PhysicalCheckpointReport,
}

impl CheckpointCopy<'_> {
    fn charge(&mut self, size: u64) -> Result<()> {
        let bytes = self
            .report
            .bytes
            .checked_add(size)
            .ok_or(Error::ResourceLimit {
                resource: "physical_checkpoint_bytes",
                limit: self.limits.max_bytes,
                observed: u64::MAX,
            })?;
        let files = self
            .report
            .files
            .checked_add(1)
            .ok_or(Error::ResourceLimit {
                resource: "physical_checkpoint_files",
                limit: self.limits.max_files as u64,
                observed: u64::MAX,
            })?;
        if bytes > self.limits.max_bytes {
            return Err(Error::ResourceLimit {
                resource: "physical_checkpoint_bytes",
                limit: self.limits.max_bytes,
                observed: bytes,
            });
        }
        if files > self.limits.max_files {
            return Err(Error::ResourceLimit {
                resource: "physical_checkpoint_files",
                limit: self.limits.max_files as u64,
                observed: files as u64,
            });
        }
        self.report.bytes = bytes;
        self.report.files = files;
        Ok(())
    }

    pub(crate) fn copy_file(&mut self, from: &Path, to: &Path) -> Result<()> {
        let metadata = fs::symlink_metadata(from)
            .map_err(|e| Error::io("checkpoint_stat", Some(from.to_owned()), e))?;
        if !metadata.file_type().is_file() {
            return Err(Error::corruption(
                "physical checkpoint",
                format!("non-regular source: {}", from.display()),
            ));
        }
        let size = metadata.len();
        self.charge(size)?;
        let mut reader = self.filesystem.open_sequential(from)?;
        let mut writer = self.filesystem.create_new_writable(to)?;
        let mut remaining = size;
        let mut buffer = [0u8; 64 * 1024];
        while remaining != 0 {
            let count = usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
            reader
                .read_exact(&mut buffer[..count])
                .map_err(|e| Error::io("checkpoint_read", Some(from.to_owned()), e))?;
            writer
                .write_all(&buffer[..count])
                .map_err(|e| Error::io("checkpoint_write", Some(to.to_owned()), e))?;
            remaining -= count as u64;
        }
        if reader
            .read(&mut buffer[..1])
            .map_err(|e| Error::io("checkpoint_read", Some(from.to_owned()), e))?
            != 0
        {
            return Err(Error::corruption(
                "physical checkpoint",
                "source size changed during copy",
            ));
        }
        writer
            .sync_all()
            .map_err(|e| Error::io("checkpoint_sync", Some(to.to_owned()), e))?;
        Ok(())
    }

    pub(crate) fn write_registry(&mut self, path: &Path, bytes: &[u8]) -> Result<()> {
        self.charge(bytes.len() as u64)?;
        let mut file = self.filesystem.create_new_writable(path)?;
        file.write_all(bytes)
            .map_err(|e| Error::io("checkpoint_registry_write", Some(path.to_owned()), e))?;
        file.sync_all()
            .map_err(|e| Error::io("checkpoint_registry_sync", Some(path.to_owned()), e))?;
        Ok(())
    }
}

pub(crate) fn stage_checkpoint(
    source: &Path,
    target: &Path,
    filesystem: &ManagedFs,
    limits: PhysicalCheckpointLimits,
    capture: impl FnOnce(&Path, &mut CheckpointCopy<'_>) -> Result<()>,
    readback: impl FnOnce(&Path, &PhysicalCheckpointReport) -> Result<()>,
) -> Result<PhysicalCheckpointReport> {
    stage_directory(source, target, filesystem, "physical-checkpoint", |stage| {
        let mut copy = CheckpointCopy {
            filesystem,
            limits,
            report: PhysicalCheckpointReport::default(),
        };
        capture(stage, &mut copy)?;
        readback(stage, &copy.report)?;
        Ok(copy.report)
    })
}

/// Prepare a private sibling, then publish exactly once. Never clean up a
/// published target when the final parent sync has an uncertain outcome.
pub(crate) fn stage_directory<T>(
    source: &Path,
    target: &Path,
    filesystem: &ManagedFs,
    suffix: &str,
    prepare: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    let target = absolute_destination(target)?;
    if target.starts_with(source) {
        return Err(Error::invalid_argument(
            "destination",
            "checkpoint не может находиться внутри исходной базы",
        ));
    }
    require_new_path(&target)?;
    let stage: PathBuf = temporary_path(&target, suffix)?;
    fs::create_dir(&stage)
        .map_err(|e| Error::io("create_checkpoint_stage", Some(stage.clone()), e))?;
    let result = (|| {
        let report = prepare(&stage)?;
        filesystem.sync_directory(&stage)?;
        publish(filesystem, &stage, &target)?;
        Ok(report)
    })();
    match result {
        Ok(report) => Ok(report),
        Err(error)
            if matches!(
                &error,
                Error::Io {
                    operation: "sync_published_archive_parent",
                    ..
                }
            ) =>
        {
            Err(error)
        }
        Err(error) => Err(cleanup_error(
            error,
            filesystem.remove_stage(&stage),
            &stage,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fault::{Action, Faults, Op};
    use crate::{Database, Options, WriteOptions};
    use std::io::ErrorKind;
    use std::sync::Arc;

    #[test]
    fn copy_and_publication_faults_never_replace_target() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("forgedb-checkpoint-fault-{}", DatabaseId::random()));
        fs::create_dir(&root).map_err(|e| Error::io("test_create", Some(root.clone()), e))?;
        let source = root.join("source");
        let target = root.join("target");
        let faults = Arc::new(Faults::default());
        let database = Database::open_with_managed_fs(
            &source,
            Options::default(),
            ManagedFs(None, Some(faults.clone())),
        )?;
        database.put(b"k", b"v", WriteOptions::sync())?;
        database.flush()?;
        let parent_name = root.file_name().unwrap_or_default().to_string_lossy();
        for (op, prefix, skip, kind) in [
            (Op::Write, "IDENTITY", 0, ErrorKind::StorageFull),
            (Op::Sync, "IDENTITY", 0, ErrorKind::Other),
            (Op::Rename, "target", 0, ErrorKind::Other),
            (Op::DirectorySync, parent_name.as_ref(), 0, ErrorKind::Other),
            (Op::DirectorySync, parent_name.as_ref(), 1, ErrorKind::Other),
        ] {
            faults.arm(op, prefix, skip, Action::Fail(kind));
            let result = database.physical_checkpoint(&target, PhysicalCheckpointLimits::default());
            assert!(result.is_err());
            if op == Op::DirectorySync && skip == 1 {
                assert!(matches!(
                    result,
                    Err(Error::Io {
                        operation: "sync_published_archive_parent",
                        ..
                    })
                ));
                let copy = Database::open(
                    &target,
                    Options {
                        read_only: true,
                        create_if_missing: false,
                        ..Options::default()
                    },
                )?;
                assert_eq!(copy.get(b"k")?, Some(b"v".to_vec()));
                copy.close()?;
                drop(copy);
                fs::remove_dir_all(&target)
                    .map_err(|e| Error::io("test_cleanup", Some(target.clone()), e))?;
            } else {
                assert!(!target.exists());
            }
            assert_eq!(database.get(b"k")?, Some(b"v".to_vec()));
            assert_eq!(
                fs::read_dir(&root)
                    .map_err(|e| Error::io("test_dir", None, e))?
                    .count(),
                1
            );
        }
        database.close()?;
        drop(database);
        fs::remove_dir_all(&root).map_err(|e| Error::io("test_cleanup", Some(root), e))?;
        Ok(())
    }
    #[test]
    fn abrupt_checkpoint_exit_before_and_after_publish() -> Result<()> {
        const ROOT: &str = "FORGEDB_TEST_PHYSICAL_CHECKPOINT_CRASH_ROOT";
        const MODE: &str = "FORGEDB_TEST_PHYSICAL_CHECKPOINT_CRASH_MODE";
        if let Some(root) = std::env::var_os(ROOT) {
            let root = PathBuf::from(root);
            let mode = std::env::var(MODE).unwrap_or_default();
            let faults = Arc::new(Faults::default());
            let db = Database::open_with_managed_fs(
                root.join("source"),
                Options {
                    read_only: true,
                    create_if_missing: false,
                    ..Options::default()
                },
                ManagedFs(None, Some(faults.clone())),
            )?;
            let (op, prefix) = if mode == "before" {
                (Op::Sync, "IDENTITY")
            } else {
                (Op::Rename, "target")
            };
            faults.arm(op, prefix, 0, Action::ExitAfter);
            db.physical_checkpoint(root.join("target"), PhysicalCheckpointLimits::default())?;
            return Err(Error::corruption("test", "fault not reached"));
        }
        let root =
            std::env::temp_dir().join(format!("forgedb-checkpoint-crash-{}", DatabaseId::random()));
        fs::create_dir(&root).map_err(|e| Error::io("test_create", Some(root.clone()), e))?;
        let source = root.join("source");
        let target = root.join("target");
        let db = Database::open(&source, Options::default())?;
        db.put(b"sst", b"first", WriteOptions::sync())?;
        db.flush()?;
        db.put(b"wal", b"second", WriteOptions::sync())?;
        db.close()?;
        drop(db);
        let exe = std::env::current_exe().map_err(|e| Error::io("test_exe", None, e))?;
        for mode in ["before", "after"] {
            let status = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "physical_checkpoint::tests::abrupt_checkpoint_exit_before_and_after_publish",
                ])
                .env(ROOT, &root)
                .env(MODE, mode)
                .status()
                .map_err(|e| Error::io("test_child", None, e))?;
            assert_eq!(status.code(), Some(91));
            let original = Database::open(&source, Options::default())?;
            assert_eq!(original.get(b"wal")?, Some(b"second".to_vec()));
            original.close()?;
            drop(original);
            if mode == "before" {
                assert!(!target.exists());
            } else {
                let copy = Database::open(
                    &target,
                    Options {
                        read_only: true,
                        create_if_missing: false,
                        ..Options::default()
                    },
                )?;
                assert_eq!(copy.get(b"sst")?, Some(b"first".to_vec()));
                assert_eq!(copy.get(b"wal")?, Some(b"second".to_vec()));
                copy.verify(crate::VerifyOptions::deep())?;
                copy.close()?;
            }
        }
        fs::remove_dir_all(&root).map_err(|e| Error::io("test_cleanup", Some(root), e))?;
        Ok(())
    }
}
