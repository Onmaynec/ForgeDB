//! Offline physical generations. Only live SSTs can reference an earlier
//! generation. Every generation carries its own current metadata and WAL.
mod index;
pub(crate) mod pitr;
mod sha256;

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use forgedb_fs::{FileSystem, WritableFile};

use crate::archive::absolute_destination;
use crate::column_families::{REGISTRY_NAME, family_path, registry_dir};
use crate::managed_fs::ManagedFs;
use crate::physical_checkpoint::{LiveFile, stage_directory};
use crate::{
    CheckpointFamily, CheckpointLimits, ColumnFamilies, ColumnFamilyId, Error, Options, Result,
    VerifyOptions,
};
use index::{Entry, Index, Key, check_counts, check_families, max_index_size};
use sha256::Sha256;

const MAX_GENERATIONS: u32 = 128;

/// Статистика поколения. Размеры учитывают содержимое файлов БД без INDEX.
/// Занято новым поколением в байтах полезных данных: `bytes - reused_bytes`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IncrementalBackupReport {
    pub generation: u32,
    pub families: usize,
    pub files: usize,
    pub bytes: u64,
    pub reused_files: usize,
    pub reused_bytes: u64,
    pub manifest_sha256: [u8; 32],
}

/// Создаёт поколение 1 в новом каталоге или дописывает следующее поколение
/// в существующую цепочку. Требует закрыть источник и все его семейства.
/// Лимиты применяются к полному срезу каждого поколения, включая унаследованные SST.
pub fn create_incremental_backup(
    source: impl AsRef<Path>,
    repository: impl AsRef<Path>,
    generation: u32,
    options: Options,
    limits: CheckpointLimits,
) -> Result<IncrementalBackupReport> {
    create(
        &ManagedFs::default(),
        source.as_ref(),
        repository.as_ref(),
        generation,
        options,
        limits,
    )
}

/// Читает только INDEX опубликованных поколений, проверяя непрерывность
/// цепочки. Сверку файлов выполняет `verify_incremental_backup`.
pub fn list_incremental_backups(
    repository: impl AsRef<Path>,
    limits: CheckpointLimits,
) -> Result<Vec<IncrementalBackupReport>> {
    let repo = directory(repository.as_ref())?;
    let io = ManagedFs::default();
    let mut reports = Vec::new();
    let mut parent = None;
    // Probe only canonical names. Never collect arbitrary directory contents
    // or mistake abandoned staging trees for generations.
    for n in 1..=MAX_GENERATIONS {
        let path = generation_dir(&repo, n);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(Error::io("backup_directory", Some(path), e)),
            Ok(_) => {}
        }
        let index = read_index(&io, &directory(&path)?, n, parent.as_ref(), limits)?;
        reports.push(index.report());
        parent = Some(index);
    }
    if reports.is_empty() {
        return Err(invalid("нет опубликованных поколений"));
    }
    Ok(reports)
}

/// Сверяет цепочку INDEX и содержимое всех файлов выбранного поколения.
/// Для полного теста восстановления с replay WAL используйте `restore_incremental_backup`.
pub fn verify_incremental_backup(
    repository: impl AsRef<Path>,
    generation: u32,
    limits: CheckpointLimits,
) -> Result<IncrementalBackupReport> {
    let io = ManagedFs::default();
    let repo = directory(repository.as_ref())?;
    let index = load_chain(&io, &repo, generation, limits)?;
    for entry in &index.files {
        check_file(&io, &stored_path(&repo, entry), entry)?;
    }
    Ok(index.report())
}

/// Собирает независимую БД в новом каталоге вне репозитория.
/// До публикации открывает её read-only, проверяет все семейства, их UUID,
/// sequence, live-файлы и содержимое SST. Существующий путь не заменяется.
pub fn restore_incremental_backup(
    repository: impl AsRef<Path>,
    generation: u32,
    destination: impl AsRef<Path>,
    options: Options,
    limits: CheckpointLimits,
) -> Result<IncrementalBackupReport> {
    restore(
        &ManagedFs::default(),
        repository.as_ref(),
        generation,
        destination.as_ref(),
        options,
        limits,
    )
}

fn invalid(reason: impl Into<String>) -> Error {
    Error::corruption("INCREMENTAL_BACKUP", reason)
}

fn limit(resource: &'static str, max: u64, observed: u64) -> Result<()> {
    if observed > max {
        return Err(Error::ResourceLimit {
            resource,
            limit: max,
            observed,
        });
    }
    Ok(())
}

fn check_generation(n: u32) -> Result<()> {
    if n == 0 {
        return Err(Error::invalid_argument(
            "generation",
            "нумерация начинается с 1",
        ));
    }
    limit("backup_generations", MAX_GENERATIONS.into(), n.into())
}

fn directory(path: &Path) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| Error::io("backup_directory", Some(path.to_owned()), e))?;
    if !meta.is_dir() {
        return Err(invalid(format!(
            "ожидается обычный каталог: {}",
            path.display()
        )));
    }
    fs::canonicalize(path).map_err(|e| Error::io("backup_canonicalize", Some(path.to_owned()), e))
}

fn regular_size(path: &Path) -> Result<u64> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| Error::io("backup_stat", Some(path.to_owned()), e))?;
    if !meta.is_file() {
        return Err(invalid(format!(
            "ожидается обычный файл: {}",
            path.display()
        )));
    }
    Ok(meta.len())
}

fn generation_dir(repo: &Path, n: u32) -> PathBuf {
    repo.join(format!("GEN-{n:06}"))
}

fn blob_name((id, file): Key) -> String {
    format!("{:010}-{}", id.get(), file.name())
}

fn stored_path(repo: &Path, entry: &Entry) -> PathBuf {
    generation_dir(repo, entry.owner).join(blob_name(entry.key))
}

fn database_path(root: &Path, (id, file): Key) -> PathBuf {
    let dir = if file == LiveFile::Registry {
        registry_dir(root)
    } else if id == ColumnFamilyId::DEFAULT {
        root.to_owned()
    } else {
        family_path(root, id.get())
    };
    dir.join(file.name())
}

fn read_index(
    io: &ManagedFs,
    dir: &Path,
    n: u32,
    parent: Option<&Index>,
    limits: CheckpointLimits,
) -> Result<Index> {
    let path = dir.join("INDEX");
    let size = regular_size(&path)?;
    limit("backup_index_bytes", max_index_size(limits), size)?;
    let mut bytes = vec![0; size as usize];
    let mut reader = io.open_sequential(&path)?;
    let error = |e| Error::io("backup_read_index", Some(path.clone()), e);
    reader.read_exact(&mut bytes).map_err(error)?;
    if reader.read(&mut [0]).map_err(error)? != 0 {
        return Err(invalid("изменён размер INDEX"));
    }
    Index::decode(&bytes, n, parent, limits)
}

fn load_chain(io: &ManagedFs, repo: &Path, n: u32, limits: CheckpointLimits) -> Result<Index> {
    check_generation(n)?;
    let mut index = None;
    for number in 1..=n {
        let dir = directory(&generation_dir(repo, number))?;
        index = Some(read_index(io, &dir, number, index.as_ref(), limits)?);
    }
    index.ok_or_else(|| invalid("пустая цепочка"))
}

fn readonly(mut options: Options) -> Options {
    options.read_only = true;
    options.create_if_missing = false;
    options.error_if_exists = false;
    options
}

// The group is opened privately read-only. snapshot_all obtains every family
// LOCK before we enumerate any live files. No database can be mutated by
// another cooperative opener while the group holds these handles.
fn capture(group: &ColumnFamilies, limits: CheckpointLimits) -> Result<Index> {
    let root = group.default_database().path();
    let snapshot = group.snapshot_all_bounded(limits.max_families)?;
    let mut families = Vec::new();
    let mut files = Vec::new();
    let mut total = 0u64;
    let registry = registry_dir(root).join(REGISTRY_NAME);
    let has_registry = registry
        .try_exists()
        .map_err(|e| Error::io("backup_registry", Some(registry), e))?;
    for info in snapshot.families() {
        let (_, db, view) = snapshot.entry(info.id)?;
        families.push(CheckpointFamily {
            id: info.id,
            database_id: view.database_id(),
            sequence: view.sequence(),
        });
        let mut live = db.offline_checkpoint_files()?;
        if info.id == ColumnFamilyId::DEFAULT && has_registry {
            live.push(LiveFile::Registry);
        }
        check_counts(families.len(), files.len() + live.len(), limits)?;
        live.sort_unstable();
        for file in live {
            let key = (info.id, file);
            let bytes = regular_size(&database_path(root, key))?;
            total = total
                .checked_add(bytes)
                .ok_or_else(|| invalid("переполнение размера"))?;
            limit("backup_bytes", limits.max_bytes.min(u64::MAX / 8), total)?;
            files.push(Entry {
                key,
                bytes,
                owner: 0,
                digest: [0; 32],
            });
        }
    }
    for family in &families {
        group.verify(family.id, VerifyOptions::deep())?;
    }
    Ok(Index {
        generation: 0,
        digest: [0; 32],
        families,
        files,
    })
}

fn create(
    io: &ManagedFs,
    source: &Path,
    repository: &Path,
    n: u32,
    options: Options,
    limits: CheckpointLimits,
) -> Result<IncrementalBackupReport> {
    check_generation(n)?;
    let source = directory(source)?;
    let repo = if n == 1 {
        absolute_destination(repository)?
    } else {
        directory(repository)?
    };
    if repo.starts_with(&source) || source.starts_with(&repo) {
        return Err(Error::invalid_argument(
            "repository",
            "каталоги источника и копий должны быть раздельными",
        ));
    }
    let target = if n == 1 {
        repo.clone()
    } else {
        generation_dir(&repo, n)
    };
    stage_directory(&source, &target, io, "backup", |stage| {
        let parent = if n == 1 {
            None
        } else {
            Some(load_chain(io, &repo, n - 1, limits)?)
        };
        let dir = if n == 1 {
            let first = generation_dir(stage, 1);
            io.create_dir_all(&first)?;
            first
        } else {
            stage.to_owned()
        };
        let group = ColumnFamilies::open_managed(&source, readonly(options), io.clone())?;
        let mut index = capture(&group, limits)?;
        index.generation = n;
        check_families(&index.families, parent.as_ref())?;
        for entry in &mut index.files {
            let path = database_path(&source, entry.key);
            if matches!(entry.key.1, LiveFile::Sst(_))
                && let Some(old) = parent.as_ref().and_then(|p| p.entry(entry.key))
                && old.bytes == entry.bytes
                && transfer(io, &path, None, entry.bytes)? == old.digest
            {
                check_file(io, &stored_path(&repo, old), old)?;
                *entry = old.clone();
                continue;
            }
            let dest = dir.join(blob_name(entry.key));
            entry.owner = n;
            entry.digest = transfer(io, &path, Some(&dest), entry.bytes)?;
            check_file(io, &dest, entry)?;
        }
        group.close()?;
        io.sync_directory(&dir)?;
        let path = dir.join("INDEX");
        let bytes = index.encode(parent.as_ref());
        let mut writer = io.create_new_writable(&path)?;
        writer
            .write_all(&bytes)
            .map_err(|e| Error::io("backup_write_index", Some(path.clone()), e))?;
        writer
            .sync_all()
            .map_err(|e| Error::io("backup_sync_index", Some(path), e))?;
        drop(writer);
        drop(bytes);
        let saved = read_index(io, &dir, n, parent.as_ref(), limits)?;
        if saved.files != index.files || saved.families != index.families {
            return Err(invalid("INDEX изменился при записи"));
        }
        io.sync_directory(&dir)?;
        Ok(saved.report())
    })
}

fn restore(
    io: &ManagedFs,
    repository: &Path,
    n: u32,
    destination: &Path,
    options: Options,
    limits: CheckpointLimits,
) -> Result<IncrementalBackupReport> {
    let repo = directory(repository)?;
    let index = load_chain(io, &repo, n, limits)?;
    stage_directory(&repo, destination, io, "backup-restore", |stage| {
        restore_into(io, &repo, &index, stage, options, limits)?;
        Ok(index.report())
    })
}

fn restore_into(
    io: &ManagedFs,
    repo: &Path,
    index: &Index,
    stage: &Path,
    options: Options,
    limits: CheckpointLimits,
) -> Result<()> {
    for entry in &index.files {
        let dest = database_path(stage, entry.key);
        if let Some(parent) = dest.parent() {
            io.create_dir_all(parent)?;
        }
        let path = stored_path(repo, entry);
        if transfer(io, &path, Some(&dest), entry.bytes)? != entry.digest {
            return Err(invalid(format!("неверный SHA-256: {}", path.display())));
        }
        check_file(io, &dest, entry)?;
    }
    let group = ColumnFamilies::open_managed(stage, readonly(options), io.clone())?;
    let actual = capture(&group, limits)?;
    group.close()?;
    if actual.families != index.families
        || !actual
            .files
            .iter()
            .map(|e| (e.key, e.bytes))
            .eq(index.files.iter().map(|e| (e.key, e.bytes)))
    {
        return Err(invalid(
            "состав, UUID или sequence восстановленной базы не совпадает с INDEX",
        ));
    }
    for family in index.families.iter().skip(1) {
        io.sync_directory(&family_path(stage, family.id.get()))?;
    }
    if index
        .entry((ColumnFamilyId::DEFAULT, LiveFile::Registry))
        .is_some()
    {
        io.sync_directory(&registry_dir(stage))?;
    }
    Ok(())
}

fn check_file(io: &ManagedFs, path: &Path, entry: &Entry) -> Result<()> {
    if transfer(io, path, None, entry.bytes)? != entry.digest {
        return Err(invalid(format!("неверный SHA-256: {}", path.display())));
    }
    Ok(())
}

// Hash exactly the announced number of bytes and reject both truncation and
// growth. A corrupt stored length never drives an allocation.
fn transfer(io: &ManagedFs, source: &Path, target: Option<&Path>, bytes: u64) -> Result<[u8; 32]> {
    if regular_size(source)? != bytes {
        return Err(invalid(format!(
            "размер файла не совпадает: {}",
            source.display()
        )));
    }
    let mut input = io.open_sequential(source)?;
    let mut output = target
        .map(|path| io.create_new_writable(path))
        .transpose()?;
    let mut hash = Sha256::new();
    let mut remaining = bytes;
    let mut buffer = [0u8; 64 * 1024];
    let read_error = |e| Error::io("backup_read", Some(source.to_owned()), e);
    while remaining != 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        let chunk = &mut buffer[..count];
        input.read_exact(chunk).map_err(read_error)?;
        hash.update(chunk);
        if let Some(writer) = &mut output {
            writer
                .write_all(chunk)
                .map_err(|e| Error::io("backup_write", target.map(Path::to_owned), e))?;
        }
        remaining -= count as u64;
    }
    if input.read(&mut buffer[..1]).map_err(read_error)? != 0 {
        return Err(invalid("файл изменился во время чтения"));
    }
    if let Some(writer) = output {
        writer
            .sync_all()
            .map_err(|e| Error::io("backup_sync", target.map(Path::to_owned), e))?;
    }
    Ok(hash.finish())
}

#[cfg(test)]
mod tests;
