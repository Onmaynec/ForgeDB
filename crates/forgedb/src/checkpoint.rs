//! Физическая офлайн-копия существующих persisted formats.
use std::fs;
use std::io::{self, Read};
use std::path::Path;

use forgedb_fs::{FileSystem, WritableFile};

use crate::archive::{absolute_destination, require_new_path, temporary_path};
use crate::managed_fs::ManagedFs;
use crate::{ColumnFamilies, Error, Options, Result, VerifyOptions};

/// Ограничения объёма новой физической копии (без служебных LOCK-файлов).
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

/// Отчёт о проверенном наборе перенесённых persisted-файлов.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CheckpointReport {
    pub families: usize,
    pub files: u64,
    pub bytes: u64,
}

/// Создаёт самостоятельную физическую копию закрытой базы в новом каталоге.
///
/// Эксклюзивные LOCK всех семей удерживаются на протяжении копирования.
/// Копируются текущий MANIFEST, IDENTITY, CURRENT, live SST и WAL, registry.
/// LOCK, retired/orphan/user files не копируются. Сохраняются identity, family IDs,
/// последовательности и persisted history. Неподтверждённые DisableWal-записи
/// закрытого процесса не восстанавливаются. Не является online/PITR backup.
/// Источник и родитель назначения должны находиться под контролем caller.
pub fn create_physical_checkpoint(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    options: Options,
    limits: CheckpointLimits,
) -> Result<CheckpointReport> {
    create_checkpoint_impl(
        source.as_ref(),
        destination.as_ref(),
        options,
        limits,
        &ManagedFs::default(),
    )
}

fn create_checkpoint_impl(
    source: &Path,
    destination: &Path,
    mut options: Options,
    limits: CheckpointLimits,
    filesystem: &ManagedFs,
) -> Result<CheckpointReport> {
    let source = fs::canonicalize(source)
        .map_err(|error| Error::io("checkpoint_source", Some(source.to_owned()), error))?;
    let destination = absolute_destination(destination)?;
    require_new_path(&destination)?;
    if destination.starts_with(&source) {
        return Err(Error::invalid_argument(
            "destination",
            "checkpoint внутри исходной базы",
        ));
    }
    options.read_only = true;
    options.create_if_missing = false;
    options.error_if_exists = false;
    let families = ColumnFamilies::open_managed(&source, options.clone(), filesystem.clone())?;
    let snapshot = families.snapshot_all_bounded(limits.max_families)?;
    let mut report = CheckpointReport {
        families: snapshot.families().len(),
        ..CheckpointReport::default()
    };
    let stage = temporary_path(&destination, "checkpoint")?;
    fs::create_dir(&stage)
        .map_err(|error| Error::io("create_checkpoint_stage", Some(stage.clone()), error))?;
    let result = (|| {
        snapshot.visit_checkpoint_files(&source, |relative| {
            let input = source.join(relative);
            let output = stage.join(relative);
            let metadata = fs::symlink_metadata(&input)
                .map_err(|error| Error::io("checkpoint_stat", Some(input.clone()), error))?;
            if !metadata.file_type().is_file() {
                return Err(Error::invalid_argument(
                    "checkpoint_source",
                    "требуется обычный файл",
                ));
            }
            let bytes = report
                .bytes
                .checked_add(metadata.len())
                .ok_or(Error::ResourceLimit {
                    resource: "checkpoint_bytes",
                    limit: limits.max_bytes,
                    observed: u64::MAX,
                })?;
            let files = report.files.saturating_add(1);
            for (resource, observed, limit) in [
                ("checkpoint_bytes", bytes, limits.max_bytes),
                ("checkpoint_files", files, limits.max_files),
            ] {
                if observed > limit {
                    return Err(Error::ResourceLimit {
                        resource,
                        observed,
                        limit,
                    });
                }
            }
            let parent = output
                .parent()
                .ok_or_else(|| Error::invalid_argument("checkpoint", "missing parent"))?;
            filesystem.create_dir_all(parent)?;
            let reader = filesystem.open_sequential(&input)?;
            let mut writer = filesystem.create_new_writable(&output)?;
            let actual = io::copy(
                &mut reader.take(metadata.len().saturating_add(1)),
                &mut writer,
            )
            .map_err(|error| Error::io("copy_checkpoint_file", Some(output.clone()), error))?;
            if actual != metadata.len() {
                return Err(Error::corruption(
                    "checkpoint",
                    "source file changed during copy",
                ));
            }
            writer
                .sync_all()
                .map_err(|error| Error::io("sync_checkpoint_file", Some(output.clone()), error))?;
            filesystem.sync_directory(parent)?;
            report.files = files;
            report.bytes = bytes;
            Ok(())
        })?;
        // Registry and child directory entries must be durable, not just files.
        let copy = ColumnFamilies::open_managed(&stage, options, filesystem.clone())?;
        let expected = snapshot.families().cloned().collect::<Vec<_>>();
        if copy.list()? != expected {
            return Err(Error::corruption("checkpoint", "catalog mismatch"));
        }
        for info in expected {
            copy.verify(info.id, VerifyOptions::deep())?;
        }
        copy.close()?;
        drop(copy);
        // All child paths are descendants of the registry directory.
        let registry = stage.join(".forgedb-column-families");
        if registry.is_dir() {
            filesystem.sync_directory(&registry)?;
        }
        filesystem.sync_directory(&stage)?;
        Ok(())
    })();
    drop(snapshot);
    let closing = families.close();
    drop(families);
    let result = result.and(closing);
    let parent = destination
        .parent()
        .ok_or_else(|| Error::invalid_argument("destination", "missing parent"))?;
    let result = result.and_then(|()| {
        filesystem.sync_directory(parent)?;
        filesystem.publish_new(&stage, &destination)
    });
    if let Err(error) = result {
        return match filesystem.remove_stage(&stage) {
            Ok(()) => Err(error),
            Err(cleanup) => Err(Error::io(
                "checkpoint_stage_cleanup",
                Some(stage),
                io::Error::other(format!("{error}; {cleanup}")),
            )),
        };
    }
    filesystem.sync_directory(parent).map_err(|error| {
        Error::io(
            "sync_published_checkpoint_parent",
            Some(destination),
            io::Error::other(format!(
                "checkpoint опубликован, долговечность не подтверждена: {error}"
            )),
        )
    })?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::sync::Arc;

    use super::*;
    use crate::fault::{Action, Faults, Op};
    use crate::{Database, DatabaseId, WriteOptions};

    #[test]
    fn prepublication_io_errors_leave_no_destination_and_source_reopens() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("forgedb-checkpoint-fault-{}", DatabaseId::random()));
        fs::create_dir(&root).map_err(|error| Error::io("test_dir", Some(root.clone()), error))?;
        let source = root.join("source");
        let target = root.join("target");
        let db = Database::open(&source, Options::default())?;
        db.put(b"key", b"value", WriteOptions::sync())?;
        db.flush()?;
        db.close()?;
        drop(db);
        for (op, prefix) in [
            (Op::Write, "IDENTITY"),
            (Op::Sync, "CURRENT"),
            (Op::Rename, "target"),
        ] {
            let faults = Arc::new(Faults::default());
            faults.arm(op, prefix, 0, Action::Fail(ErrorKind::Other));
            let filesystem = ManagedFs(None, Some(faults));
            assert!(
                create_checkpoint_impl(
                    &source,
                    &target,
                    Options::default(),
                    CheckpointLimits::default(),
                    &filesystem
                )
                .is_err()
            );
            assert!(!target.exists());
            let db = Database::open(&source, Options::default())?;
            assert_eq!(db.get(b"key")?, Some(b"value".to_vec()));
            db.close()?;
            drop(db);
            assert_eq!(
                fs::read_dir(&root)
                    .map_err(|error| Error::io("test_list", Some(root.clone()), error))?
                    .count(),
                1
            );
        }
        fs::remove_dir_all(&root).map_err(|error| Error::io("test_cleanup", Some(root), error))?;
        Ok(())
    }
}
