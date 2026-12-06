//! Потоковый логический архив V1: согласованный снимок видимых пар key/value.
//!
//! Формат не является физической копией WAL/SST/MANIFEST.

use std::fs;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::managed_fs::{ManagedFile, ManagedFs};
use forgedb_fs::{FileSystem, WritableFile};

use crate::{
    ColumnFamilies, ColumnFamiliesSnapshot, ColumnFamilyId, DatabaseId, Error, Limits, Options,
    ReadOptions, ResourceGovernor, Result, WriteOptions,
};

const MAGIC: &[u8; 8] = b"FGDBBK01";
const FORMAT_VERSION: u32 = 1;
const FAMILY_START: u8 = 1;
const ENTRY: u8 = 2;
const FAMILY_END: u8 = 3;
const ARCHIVE_END: u8 = 255;
const MAX_ARCHIVE_FAMILIES: u32 = 1025;
const MAX_FAMILY_NAME_BYTES: usize = 64;

const fn crc32c_table() -> [u32; 256] {
    let mut table = [0_u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut value = i as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 != 0 {
                (value >> 1) ^ 0x82f6_3b78
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[i] = value;
        i += 1;
    }
    table
}
const CRC32C_TABLE: [u32; 256] = crc32c_table();

fn update_crc(crc: &mut u32, bytes: &[u8]) {
    for &byte in bytes {
        let index = ((*crc as u8) ^ byte) as usize;
        *crc = CRC32C_TABLE[index] ^ (*crc >> 8);
    }
}

struct ArchiveWriter {
    output: BufWriter<ManagedFile>,
    crc: u32,
    written: u64,
    maximum: u64,
}

impl ArchiveWriter {
    fn new(output: ManagedFile, maximum: u64) -> Self {
        Self {
            output: BufWriter::new(output),
            crc: !0,
            written: 0,
            maximum,
        }
    }

    fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.written = charge(
            self.written,
            bytes.len() as u64,
            self.maximum,
            "archive_file_bytes",
        )?;
        self.output
            .write_all(bytes)
            .map_err(|source| Error::io("write_archive", None, source))?;
        update_crc(&mut self.crc, bytes);
        Ok(())
    }

    fn u8(&mut self, value: u8) -> Result<()> {
        self.bytes(&[value])
    }

    fn u16(&mut self, value: u16) -> Result<()> {
        self.bytes(&value.to_le_bytes())
    }

    fn u32(&mut self, value: u32) -> Result<()> {
        self.bytes(&value.to_le_bytes())
    }

    fn finish(mut self) -> Result<u64> {
        self.u8(ARCHIVE_END)?;
        self.written = charge(self.written, 4, self.maximum, "archive_file_bytes")?;
        self.output
            .write_all(&(!self.crc).to_le_bytes())
            .map_err(|source| Error::io("write_archive_checksum", None, source))?;
        self.output
            .flush()
            .map_err(|source| Error::io("flush_archive", None, source))?;
        let file = self
            .output
            .into_inner()
            .map_err(|error| Error::io("finish_archive", None, error.into_error()))?;
        file.sync_all()
            .map_err(|source| Error::io("sync_archive", None, source))?;
        Ok(self.written)
    }
}

struct ArchiveReader {
    input: BufReader<ManagedFile>,
    crc: u32,
    consumed: u64,
    maximum: u64,
}

impl ArchiveReader {
    fn new(input: ManagedFile, maximum: u64) -> Self {
        Self {
            input: BufReader::new(input),
            crc: !0,
            consumed: 0,
            maximum,
        }
    }

    fn bytes(&mut self, output: &mut [u8]) -> Result<()> {
        self.consumed = charge(
            self.consumed,
            output.len() as u64,
            self.maximum,
            "archive_file_bytes",
        )?;
        self.input.read_exact(output).map_err(|source| {
            if source.kind() == io::ErrorKind::UnexpectedEof {
                Error::corruption("logical archive", "преждевременное завершение файла")
            } else {
                Error::io("read_archive", None, source)
            }
        })?;
        update_crc(&mut self.crc, output);
        Ok(())
    }

    fn u8(&mut self) -> Result<u8> {
        let mut value = [0];
        self.bytes(&mut value)?;
        Ok(value[0])
    }

    fn u16(&mut self) -> Result<u16> {
        let mut value = [0; 2];
        self.bytes(&mut value)?;
        Ok(u16::from_le_bytes(value))
    }

    fn u32(&mut self) -> Result<u32> {
        let mut value = [0; 4];
        self.bytes(&mut value)?;
        Ok(u32::from_le_bytes(value))
    }

    fn vector(&mut self, size: usize, maximum: usize) -> Result<Vec<u8>> {
        if size > maximum {
            return Err(Error::ResourceLimit {
                resource: "logical_archive_record_bytes",
                limit: u64::try_from(maximum).unwrap_or(u64::MAX),
                observed: u64::try_from(size).unwrap_or(u64::MAX),
            });
        }
        charge(
            self.consumed,
            size as u64,
            self.maximum,
            "archive_file_bytes",
        )?;
        let mut value = vec![0; size];
        self.bytes(&mut value)?;
        Ok(value)
    }

    fn header(&mut self) -> Result<u32> {
        let mut magic = [0; 8];
        self.bytes(&mut magic)?;
        if &magic != MAGIC {
            return Err(Error::corruption("logical archive", "неверный magic"));
        }
        let version = self.u32()?;
        if version != FORMAT_VERSION {
            return Err(Error::UnsupportedFormat {
                component: "ForgeDB logical backup",
                found: version,
                minimum_supported: FORMAT_VERSION,
                maximum_supported: FORMAT_VERSION,
            });
        }
        let count = self.u32()?;
        if !(1..=MAX_ARCHIVE_FAMILIES).contains(&count) {
            return Err(Error::corruption(
                "logical archive",
                "недопустимое число Column Families",
            ));
        }
        Ok(count)
    }

    fn finish(&mut self) -> Result<()> {
        if self.u8()? != ARCHIVE_END {
            return Err(Error::corruption(
                "logical archive",
                "отсутствует завершающий marker",
            ));
        }
        let actual = !self.crc;
        self.consumed = charge(self.consumed, 4, self.maximum, "archive_file_bytes")?;
        let mut expected = [0_u8; 4];
        self.input
            .read_exact(&mut expected)
            .map_err(|source| Error::io("read_archive_checksum", None, source))?;
        if actual != u32::from_le_bytes(expected) {
            return Err(Error::corruption(
                "logical archive",
                "CRC32C checksum не совпадает",
            ));
        }
        let mut trailing = [0];
        if self
            .input
            .read(&mut trailing)
            .map_err(|source| Error::io("read_archive_trailing", None, source))?
            != 0
        {
            return Err(Error::corruption(
                "logical archive",
                "лишние байты после checksum",
            ));
        }
        Ok(())
    }
}

fn absolute_destination(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)
        .map_err(|source| Error::io("absolute_archive_path", Some(path.to_owned()), source))?;
    let name = path.file_name().ok_or_else(|| {
        Error::invalid_argument("destination", "ожидается имя файла или каталога")
    })?;
    let parent = path
        .parent()
        .ok_or_else(|| Error::invalid_argument("destination", "нет родительского каталога"))?;
    let parent = fs::canonicalize(parent).map_err(|source| {
        Error::io(
            "canonicalize_archive_parent",
            Some(parent.to_owned()),
            source,
        )
    })?;
    Ok(parent.join(name))
}

fn temporary_path(path: &Path, suffix: &str) -> Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !parent.is_dir() {
        return Err(Error::invalid_argument(
            "path",
            "родительский каталог не существует",
        ));
    }
    Ok(parent.join(format!(".forgedb-{suffix}-{}", DatabaseId::random())))
}

fn path_present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(Error::io(
            "stat_archive_path",
            Some(path.to_owned()),
            source,
        )),
    }
}

/// Сводка проверенных или записанных логических данных (без служебных байтов).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ArchiveReport {
    pub families: u32,
    pub entries: u64,
    pub key_bytes: u64,
    pub value_bytes: u64,
}

impl ArchiveReport {
    fn record(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.entries = add_count(self.entries, 1)?;
        self.key_bytes = add_count(self.key_bytes, u64::try_from(key.len()).unwrap_or(u64::MAX))?;
        self.value_bytes = add_count(
            self.value_bytes,
            u64::try_from(value.len()).unwrap_or(u64::MAX),
        )?;
        Ok(())
    }
}

fn add_count(total: u64, add: u64) -> Result<u64> {
    total.checked_add(add).ok_or(Error::ResourceLimit {
        resource: "archive_report_counter",
        limit: u64::MAX,
        observed: u64::MAX,
    })
}

fn require_new_path(path: &Path) -> Result<()> {
    if path_present(path)? {
        return Err(Error::invalid_argument(
            "destination",
            "путь уже существует",
        ));
    }
    Ok(())
}

/// Ограничения одной операции. По умолчанию сохраняется совместимость
/// прежнего API; приложения задают конечные бюджеты для недоверенных архивов.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArchiveLimits {
    pub max_file_bytes: u64,
    pub max_entries: u64,
    pub max_families: u32,
    /// Контролируемый размер файлов staging (проверяется после каждой записи;
    /// одна операция движка может временно превысить его до cleanup).
    pub max_restore_bytes: u64,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: u64::MAX,
            max_entries: u64::MAX,
            max_families: MAX_ARCHIVE_FAMILIES,
            max_restore_bytes: u64::MAX,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArchivePhase {
    Export,
    Verify,
    Restore,
    Readback,
    Publish,
}

/// Счётчики относятся к текущей фазе, а не к оценке времени.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArchiveProgress {
    pub phase: ArchivePhase,
    pub families: u32,
    pub entries: u64,
    pub file_bytes: u64,
}

/// Отмена выполняется на границе записи/семейства/публикации;
/// false из callback означает отмену. Вызов после rename отсутствует.
#[derive(Default)]
pub struct ArchiveControl<'a> {
    pub limits: ArchiveLimits,
    pub progress: Option<&'a mut dyn FnMut(ArchiveProgress) -> bool>,
    /// Общий бюджет дескрипторов архивного I/O и restore. Для online export
    /// передайте тот же governor, с которым открыта исходная группа.
    pub resources: Option<Arc<ResourceGovernor>>,
}

impl ArchiveControl<'_> {
    fn tick(&mut self, phase: ArchivePhase, report: &ArchiveDetails, bytes: u64) -> Result<()> {
        if let Some(callback) = &mut self.progress
            && !callback(ArchiveProgress {
                phase,
                families: report.families.len() as u32,
                entries: report.totals.entries,
                file_bytes: bytes,
            })
        {
            return Err(Error::io(
                "archive_cancelled",
                None,
                io::Error::new(io::ErrorKind::Interrupted, "операция отменена"),
            ));
        }
        Ok(())
    }
}

/// Отчёт о логическом содержимом каждого семейства. CRC32C не криптографический.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchiveFamilyReport {
    pub name: String,
    pub entries: u64,
    pub key_bytes: u64,
    pub value_bytes: u64,
    pub logical_crc32c: u32,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ArchiveDetails {
    pub totals: ArchiveReport,
    pub families: Vec<ArchiveFamilyReport>,
    pub file_bytes: u64,
}

impl ArchiveDetails {
    fn begin_family(&mut self, name: &str) {
        self.families.push(ArchiveFamilyReport {
            name: name.to_owned(),
            entries: 0,
            key_bytes: 0,
            value_bytes: 0,
            logical_crc32c: 0,
        });
        self.totals.families = self.families.len() as u32;
    }

    fn record(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let family = self
            .families
            .last_mut()
            .ok_or_else(|| Error::corruption("logical archive", "entry outside family"))?;
        family.entries = add_count(family.entries, 1)?;
        family.key_bytes = add_count(family.key_bytes, key.len() as u64)?;
        family.value_bytes = add_count(family.value_bytes, value.len() as u64)?;
        let mut crc = !family.logical_crc32c;
        update_crc(&mut crc, &(key.len() as u64).to_le_bytes());
        update_crc(&mut crc, &(value.len() as u64).to_le_bytes());
        update_crc(&mut crc, key);
        update_crc(&mut crc, value);
        family.logical_crc32c = !crc;
        self.totals.record(key, value)
    }

    /// Сопоставляет ожидаемый каталог и логические счётчики/CRC.
    /// Не является доказательством подлинности или криптографической целостности.
    pub fn require_same_contents(&self, expected: &Self) -> Result<()> {
        if self.totals != expected.totals || self.families != expected.families {
            return Err(Error::corruption(
                "logical archive",
                "логический отчёт не совпадает с ожидаемым",
            ));
        }
        Ok(())
    }
}

fn charge(current: u64, add: u64, limit: u64, resource: &'static str) -> Result<u64> {
    match current.checked_add(add) {
        Some(next) if next <= limit => Ok(next),
        next => Err(Error::ResourceLimit {
            resource,
            limit,
            observed: next.unwrap_or(u64::MAX),
        }),
    }
}

fn check_count(count: u32, limits: &ArchiveLimits) -> Result<()> {
    charge(
        0,
        u64::from(count),
        u64::from(limits.max_families.min(MAX_ARCHIVE_FAMILIES)),
        "archive_families",
    )?;
    Ok(())
}

fn cleanup_error(error: Error, cleanup: Result<()>, stage: &Path) -> Error {
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => Error::io(
            "archive_stage_cleanup",
            Some(stage.to_owned()),
            io::Error::other(format!("{error}; временный путь сохранён: {cleanup}")),
        ),
    }
}

fn publish(fs: &ManagedFs, stage: &Path, target: &Path) -> Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| Error::invalid_argument("destination", "нет родительского каталога"))?;
    // Pre-sync makes staging's name durable; after no-replace rename, sync the parent again.
    fs.sync_directory(parent)?;
    fs.publish_new(stage, target)?;
    fs.sync_directory(parent).map_err(|error| {
        Error::io(
            "sync_published_archive_parent",
            Some(target.to_owned()),
            io::Error::other(format!(
                "путь опубликован; долговечность не подтверждена: {error}"
            )),
        )
    })
}

/// Экспортирует согласованный срез из открытой группы.
pub fn export_archive(families: &ColumnFamilies, path: impl AsRef<Path>) -> Result<ArchiveReport> {
    Ok(export_archive_controlled(families, path, &mut ArchiveControl::default())?.totals)
}

/// Экспорт с лимитами и подробным отчётом по семействам.
pub fn export_archive_controlled(
    families: &ColumnFamilies,
    path: impl AsRef<Path>,
    control: &mut ArchiveControl<'_>,
) -> Result<ArchiveDetails> {
    let path = absolute_destination(path.as_ref())?;
    require_new_path(&path)?;
    control.tick(ArchivePhase::Export, &ArchiveDetails::default(), 0)?;
    let snapshot = families.snapshot_all_bounded(control.limits.max_families as usize)?;
    export_snapshot_controlled(&snapshot, &path, control)
}

/// Экспортирует ранее захваченный согласованный снимок в LOGICAL_ARCHIVE V1.
pub fn export_snapshot(
    snapshot: &ColumnFamiliesSnapshot,
    path: impl AsRef<Path>,
) -> Result<ArchiveReport> {
    Ok(export_snapshot_controlled(snapshot, path, &mut ArchiveControl::default())?.totals)
}

pub fn export_snapshot_controlled(
    snapshot: &ColumnFamiliesSnapshot,
    path: impl AsRef<Path>,
    control: &mut ArchiveControl<'_>,
) -> Result<ArchiveDetails> {
    let source = snapshot.resources();
    if let (Some(source), Some(requested)) = (&source, &control.resources)
        && !Arc::ptr_eq(source, requested)
    {
        return Err(Error::invalid_argument(
            "archive_resources",
            "используйте общий ResourceGovernor исходной группы",
        ));
    }
    let filesystem = ManagedFs::new(source.or_else(|| control.resources.clone()));
    export_snapshot_impl(snapshot, path.as_ref(), control, &filesystem)
}

fn export_snapshot_impl(
    snapshot: &ColumnFamiliesSnapshot,
    path: &Path,
    control: &mut ArchiveControl<'_>,
    filesystem: &ManagedFs,
) -> Result<ArchiveDetails> {
    let path = absolute_destination(path)?;
    require_new_path(&path)?;
    let count = snapshot.families().len() as u32;
    check_count(count, &control.limits)?;
    let mut report = ArchiveDetails::default();
    control.tick(ArchivePhase::Export, &report, 0)?;
    let temp = temporary_path(&path, "export")?;
    let file = filesystem.create_new_writable(&temp)?;
    let result = (|| -> Result<ArchiveDetails> {
        let mut archive = ArchiveWriter::new(file, control.limits.max_file_bytes);
        archive.bytes(MAGIC)?;
        archive.u32(FORMAT_VERSION)?;
        archive.u32(count)?;
        for info in snapshot.families() {
            report.begin_family(&info.name);
            archive.u8(FAMILY_START)?;
            let name = info.name.as_bytes();
            let name_size = u16::try_from(name.len())
                .map_err(|_| Error::corruption("logical archive", "family name too long"))?;
            archive.u16(name_size)?;
            archive.bytes(name)?;
            control.tick(ArchivePhase::Export, &report, archive.written)?;
            for row in snapshot.scan(info.id, ..)? {
                let (key, value) = row?;
                charge(
                    report.totals.entries,
                    1,
                    control.limits.max_entries,
                    "archive_entries",
                )?;
                archive.u8(ENTRY)?;
                archive.u32(record_length(key.len())?)?;
                archive.u32(record_length(value.len())?)?;
                archive.bytes(&key)?;
                archive.bytes(&value)?;
                report.record(&key, &value)?;
                control.tick(ArchivePhase::Export, &report, archive.written)?;
            }
            archive.u8(FAMILY_END)?;
        }
        report.file_bytes = archive.finish()?;
        control.tick(ArchivePhase::Publish, &report, report.file_bytes)?;
        publish(filesystem, &temp, &path)?;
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
        Err(error) => Err(cleanup_error(error, filesystem.remove_file(&temp), &temp)),
    }
}

fn record_length(length: usize) -> Result<u32> {
    u32::try_from(length).map_err(|_| Error::ResourceLimit {
        resource: "logical_archive_record_bytes",
        limit: u64::from(u32::MAX),
        observed: u64::try_from(length).unwrap_or(u64::MAX),
    })
}

enum Record<'a> {
    Family(&'a str),
    Entry(&'a [u8], &'a [u8]),
}

fn open_archive(path: &Path, filesystem: &ManagedFs, maximum: u64) -> Result<ArchiveReader> {
    let meta = fs::metadata(path)
        .map_err(|source| Error::io("stat_archive", Some(path.to_owned()), source))?;
    if !meta.is_file() {
        return Err(Error::invalid_argument("archive", "ожидается обычный файл"));
    }
    charge(0, meta.len(), maximum, "archive_file_bytes")?;
    Ok(ArchiveReader::new(
        filesystem.open_sequential(path)?,
        maximum,
    ))
}

/// Общий валидатор verify/restore: следующий record не читается до обработки
/// текущего; в памяти не более текущей пары, предыдущего ключа и имён families.
fn read_contents(
    archive: &mut ArchiveReader,
    count: u32,
    limits: &Limits,
    control: &mut ArchiveControl<'_>,
    phase: ArchivePhase,
    mut visit: impl FnMut(Record<'_>) -> Result<()>,
) -> Result<ArchiveDetails> {
    check_count(count, &control.limits)?;
    let mut report = ArchiveDetails::default();
    control.tick(phase, &report, archive.consumed)?;
    let mut names = std::collections::BTreeSet::new();
    for index in 0..count {
        if archive.u8()? != FAMILY_START {
            return Err(Error::corruption(
                "logical archive",
                "ожидалась запись family",
            ));
        }
        let name_size = usize::from(archive.u16()?);
        let name = archive.vector(name_size, MAX_FAMILY_NAME_BYTES)?;
        let name = String::from_utf8(name)
            .map_err(|_| Error::corruption("logical archive", "имя family не является UTF-8"))?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            || (index == 0) != (name == "default")
            || !names.insert(name.clone())
        {
            return Err(Error::corruption(
                "logical archive",
                "неверное или повторное имя Column Family",
            ));
        }
        report.begin_family(&name);
        visit(Record::Family(&name))?;
        control.tick(phase, &report, archive.consumed)?;
        let mut previous_key: Option<Vec<u8>> = None;
        loop {
            match archive.u8()? {
                ENTRY => {
                    let key_size = usize::try_from(archive.u32()?).map_err(|_| {
                        Error::corruption("logical archive", "key size переполняет usize")
                    })?;
                    let value_size = usize::try_from(archive.u32()?).map_err(|_| {
                        Error::corruption("logical archive", "value size переполняет usize")
                    })?;
                    if key_size == 0 {
                        return Err(Error::corruption("logical archive", "пустой ключ"));
                    }
                    charge(
                        report.totals.entries,
                        1,
                        control.limits.max_entries,
                        "archive_entries",
                    )?;
                    // Bound lengths before allocation, including malformed records.
                    let key = archive.vector(key_size, limits.max_key_size)?;
                    let value = archive.vector(value_size, limits.max_value_size)?;
                    if previous_key
                        .as_ref()
                        .is_some_and(|previous| previous.as_slice() >= key.as_slice())
                    {
                        return Err(Error::corruption(
                            "logical archive",
                            "ключи внутри family должны строго возрастать",
                        ));
                    }
                    report.record(&key, &value)?;
                    visit(Record::Entry(&key, &value))?;
                    control.tick(phase, &report, archive.consumed)?;
                    previous_key = Some(key);
                }
                FAMILY_END => break,
                _ => {
                    return Err(Error::corruption(
                        "logical archive",
                        "неизвестный тип записи",
                    ));
                }
            }
        }
    }
    archive.finish()?;
    report.file_bytes = archive.consumed;
    Ok(report)
}

/// Проверяет структуру, лимиты, порядок, CRC32C и EOF без создания базы.
pub fn verify_archive(path: impl AsRef<Path>, limits: Limits) -> Result<ArchiveReport> {
    Ok(verify_archive_controlled(path, limits, &mut ArchiveControl::default())?.totals)
}

pub fn verify_archive_controlled(
    path: impl AsRef<Path>,
    limits: Limits,
    control: &mut ArchiveControl<'_>,
) -> Result<ArchiveDetails> {
    limits.validate()?;
    let filesystem = ManagedFs::new(control.resources.clone());
    let mut archive = open_archive(path.as_ref(), &filesystem, control.limits.max_file_bytes)?;
    let count = archive.header()?;
    read_contents(
        &mut archive,
        count,
        &limits,
        control,
        ArchivePhase::Verify,
        |_| Ok(()),
    )
}

/// Проверяет полное совпадение логического отчёта с независимо сохранённым отчётом.
pub fn verify_archive_against(
    path: impl AsRef<Path>,
    limits: Limits,
    expected: &ArchiveDetails,
) -> Result<ArchiveDetails> {
    let report = verify_archive_controlled(path, limits, &mut ArchiveControl::default())?;
    report.require_same_contents(expected)?;
    Ok(report)
}

fn check_stage_size(path: &Path, max: u64, filesystem: &ManagedFs) -> Result<()> {
    if max == u64::MAX {
        return Ok(());
    }
    fn walk(path: &Path, total: &mut u64, max: u64, filesystem: &ManagedFs) -> Result<()> {
        for item in filesystem.list_dir(path)? {
            let metadata = fs::symlink_metadata(&item)
                .map_err(|source| Error::io("stat_restore_stage", Some(item.clone()), source))?;
            if metadata.is_dir() {
                walk(&item, total, max, filesystem)?;
            } else if metadata.is_file() {
                *total = charge(*total, metadata.len(), max, "archive_restore_stage_bytes")?;
            } else {
                return Err(Error::corruption(
                    "restore stage",
                    "unexpected non-regular file",
                ));
            }
        }
        Ok(())
    }
    walk(path, &mut 0, max, filesystem)
}

/// Восстановление только в новый каталог. Файлы staging никогда не
/// публикуются до проверки CRC, readback и успешного close.
pub fn restore_archive(
    archive_path: impl AsRef<Path>,
    target: impl AsRef<Path>,
    options: Options,
) -> Result<ArchiveReport> {
    Ok(restore_archive_controlled(
        archive_path,
        target,
        options,
        &mut ArchiveControl::default(),
    )?
    .totals)
}

pub fn restore_archive_controlled(
    archive_path: impl AsRef<Path>,
    target: impl AsRef<Path>,
    options: Options,
    control: &mut ArchiveControl<'_>,
) -> Result<ArchiveDetails> {
    let filesystem = ManagedFs::new(control.resources.clone());
    restore_archive_impl(
        archive_path.as_ref(),
        target.as_ref(),
        options,
        control,
        &filesystem,
    )
}

fn restore_archive_impl(
    archive_path: &Path,
    target: &Path,
    mut options: Options,
    control: &mut ArchiveControl<'_>,
    filesystem: &ManagedFs,
) -> Result<ArchiveDetails> {
    let target = absolute_destination(target)?;
    require_new_path(&target)?;
    if options.read_only {
        return Err(Error::ReadOnly);
    }
    options.create_if_missing = true;
    options.error_if_exists = true;
    options.validate()?;
    let limits = options.limits()?;
    let mut archive = open_archive(archive_path, filesystem, control.limits.max_file_bytes)?;
    let count = archive.header()?;
    check_count(count, &control.limits)?;
    control.tick(
        ArchivePhase::Restore,
        &ArchiveDetails::default(),
        archive.consumed,
    )?;
    let temp = temporary_path(&target, "restore")?;
    fs::create_dir(&temp)
        .map_err(|source| Error::io("create_restore_stage", Some(temp.clone()), source))?;
    let result = (|| -> Result<ArchiveDetails> {
        let families = ColumnFamilies::open_managed(&temp, options.clone(), filesystem.clone())?;
        let maximum = control.limits.max_restore_bytes;
        check_stage_size(&temp, maximum, filesystem)?;
        let mut id = ColumnFamilyId::DEFAULT;
        let imported = read_contents(
            &mut archive,
            count,
            &limits,
            control,
            ArchivePhase::Restore,
            |record| {
                match record {
                    Record::Family(name) => {
                        id = if name == "default" {
                            ColumnFamilyId::DEFAULT
                        } else {
                            families.create(name)?
                        };
                    }
                    Record::Entry(key, value) => {
                        families.put(id, key, value, WriteOptions::no_sync())?
                    }
                }
                check_stage_size(&temp, maximum, filesystem)
            },
        )?;
        drop(archive);
        families.close()?;
        drop(families);
        check_stage_size(&temp, maximum, filesystem)?;
        // Read back from a new read-only handle, not the importer's memtable.
        options.read_only = true;
        options.create_if_missing = false;
        options.error_if_exists = false;
        let families = ColumnFamilies::open_managed(&temp, options, filesystem.clone())?;
        let mut actual = ArchiveDetails::default();
        for info in families.list()? {
            actual.begin_family(&info.name);
            control.tick(ArchivePhase::Readback, &actual, imported.file_bytes)?;
            for row in families.scan(info.id, .., ReadOptions::default())? {
                let (key, value) = row?;
                charge(
                    actual.totals.entries,
                    1,
                    control.limits.max_entries,
                    "archive_entries",
                )?;
                actual.record(&key, &value)?;
                control.tick(ArchivePhase::Readback, &actual, imported.file_bytes)?;
            }
        }
        actual.require_same_contents(&imported)?;
        families.close()?;
        drop(families);
        check_stage_size(&temp, maximum, filesystem)?;
        filesystem.sync_directory(&temp)?;
        control.tick(ArchivePhase::Publish, &imported, imported.file_bytes)?;
        publish(filesystem, &temp, &target)?;
        Ok(imported)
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
        Err(error) => Err(cleanup_error(error, filesystem.remove_stage(&temp), &temp)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_crc_does_not_make_invalid_records_valid() -> Result<()> {
        // Construct syntactically invalid data with a correct CRC: the
        // verifier must reject independently of checksum.
        for keys in [[b"b", b"a"], [b"a", b"a"]] {
            let path =
                std::env::temp_dir().join(format!("forgedb-archive-test-{}", DatabaseId::random()));
            let mut writer =
                ArchiveWriter::new(ManagedFs::default().create_new_writable(&path)?, u64::MAX);
            let result = (|| -> Result<()> {
                writer.bytes(MAGIC)?;
                writer.u32(FORMAT_VERSION)?;
                writer.u32(1)?;
                writer.u8(FAMILY_START)?;
                writer.u16(7)?;
                writer.bytes(b"default")?;
                for key in keys {
                    writer.u8(ENTRY)?;
                    writer.u32(record_length(key.len())?)?;
                    writer.u32(0)?;
                    writer.bytes(key)?;
                }
                writer.u8(FAMILY_END)?;
                writer.finish()?;
                Ok(())
            })();
            let checked = verify_archive(&path, Limits::default());
            let cleanup = fs::remove_file(&path);
            result?;
            cleanup.map_err(|source| Error::io("test_archive_cleanup", Some(path), source))?;
            assert!(matches!(checked, Err(Error::Corruption { .. })));
        }
        Ok(())
    }

    #[test]
    fn crc32c_castagnoli_known_vector() {
        let mut crc = !0_u32;
        update_crc(&mut crc, b"123456789");
        assert_eq!(!crc, 0xe306_9283);
    }
    fn test_directory() -> Result<PathBuf> {
        let path =
            std::env::temp_dir().join(format!("forgedb-archive-fault-{}", DatabaseId::random()));
        fs::create_dir(&path)
            .map_err(|source| Error::io("test_directory", Some(path.clone()), source))?;
        Ok(path)
    }

    #[test]
    fn archive_write_sync_rename_and_directory_sync_faults() -> Result<()> {
        use crate::fault::{Action, Faults, Op};
        use std::io::ErrorKind;
        let root = test_directory()?;
        let group = ColumnFamilies::open(root.join("source"), Options::default())?;
        group.put(ColumnFamilyId::DEFAULT, b"k", b"v", WriteOptions::sync())?;
        let snapshot = group.snapshot_all()?;
        let target = root.join("output.fdbk");
        let parent_name = root.file_name().unwrap_or_default().to_string_lossy();
        for (op, prefix, skip, kind) in [
            (Op::Write, ".forgedb-export-", 0, ErrorKind::StorageFull),
            (Op::Sync, ".forgedb-export-", 0, ErrorKind::Other),
            (Op::Rename, "output.fdbk", 0, ErrorKind::Other),
            (Op::DirectorySync, parent_name.as_ref(), 0, ErrorKind::Other),
            (Op::DirectorySync, parent_name.as_ref(), 1, ErrorKind::Other),
        ] {
            let faults = Arc::new(Faults::default());
            faults.arm(op, prefix, skip, Action::Fail(kind));
            let filesystem = ManagedFs(None, Some(faults));
            let result = export_snapshot_impl(
                &snapshot,
                &target,
                &mut ArchiveControl::default(),
                &filesystem,
            );
            assert!(result.is_err());
            if op == Op::DirectorySync && skip == 1 {
                assert!(matches!(
                    result,
                    Err(Error::Io {
                        operation: "sync_published_archive_parent",
                        ..
                    })
                ));
                assert_eq!(verify_archive(&target, Limits::default())?.entries, 1);
                fs::remove_file(&target)
                    .map_err(|source| Error::io("test_cleanup", Some(target.clone()), source))?;
            } else {
                assert!(!target.exists());
            }
            assert_eq!(
                fs::read_dir(&root)
                    .map_err(|source| Error::io("test_dir", None, source))?
                    .count(),
                1
            );
        }
        drop(snapshot);
        group.close()?;
        drop(group);
        fs::remove_dir_all(&root)
            .map_err(|source| Error::io("test_cleanup", Some(root), source))?;
        Ok(())
    }

    #[test]
    fn restore_io_failures_leave_destination_absent_and_preserve_existing_data() -> Result<()> {
        use crate::fault::{Action, Faults, Op};
        use std::io::ErrorKind;
        let root = test_directory()?;
        let group = ColumnFamilies::open(root.join("source"), Options::default())?;
        group.put(ColumnFamilyId::DEFAULT, b"k", b"v", WriteOptions::sync())?;
        let archive = root.join("input.fdbk");
        export_archive(&group, &archive)?;
        group.close()?;
        drop(group);
        let target = root.join("target");
        for (op, prefix, kind) in [
            (Op::Write, "WAL-", ErrorKind::StorageFull),
            (Op::Sync, "WAL-", ErrorKind::Other),
            (Op::Rename, "target", ErrorKind::Other),
        ] {
            let faults = Arc::new(Faults::default());
            faults.arm(op, prefix, 0, Action::Fail(kind));
            assert!(
                restore_archive_impl(
                    &archive,
                    &target,
                    Options::default(),
                    &mut ArchiveControl::default(),
                    &ManagedFs(None, Some(faults))
                )
                .is_err()
            );
            assert!(!target.exists());
            assert_eq!(
                fs::read_dir(&root)
                    .map_err(|source| Error::io("test_dir", None, source))?
                    .count(),
                2
            );
            assert_eq!(verify_archive(&archive, Limits::default())?.entries, 1);
        }
        fs::remove_dir_all(&root)
            .map_err(|source| Error::io("test_cleanup", Some(root), source))?;
        Ok(())
    }

    #[test]
    fn archive_process_crash_at_publish_boundary() -> Result<()> {
        use crate::fault::{Action, Faults, Op};
        const PATH: &str = "FORGEDB_TEST_ARCHIVE_CRASH_PATH";
        const KIND: &str = "FORGEDB_TEST_ARCHIVE_CRASH_KIND";
        if let Some(path) = std::env::var_os(PATH) {
            let root = PathBuf::from(path);
            let faults = Arc::new(Faults::default());
            let kind = std::env::var(KIND).unwrap_or_default();
            if kind == "export-sync" || kind == "export-rename" {
                let group = ColumnFamilies::open(root.join("source"), Options::default())?;
                let snapshot = group.snapshot_all()?;
                if kind == "export-sync" {
                    faults.arm(Op::Sync, ".forgedb-export-", 0, Action::ExitAfter);
                } else {
                    faults.arm(Op::Rename, "crash.fdbk", 0, Action::ExitAfter);
                }
                export_snapshot_impl(
                    &snapshot,
                    &root.join("crash.fdbk"),
                    &mut ArchiveControl::default(),
                    &ManagedFs(None, Some(faults)),
                )?;
            } else {
                faults.arm(Op::Rename, "restored", 0, Action::ExitAfter);
                restore_archive_impl(
                    &root.join("input.fdbk"),
                    &root.join("restored"),
                    Options::default(),
                    &mut ArchiveControl::default(),
                    &ManagedFs(None, Some(faults)),
                )?;
            }
            return Err(Error::corruption("test", "fault not reached"));
        }
        for kind in ["export-sync", "export-rename", "restore-rename"] {
            let root = test_directory()?;
            let group = ColumnFamilies::open(root.join("source"), Options::default())?;
            group.put(ColumnFamilyId::DEFAULT, b"k", b"v", WriteOptions::sync())?;
            export_archive(&group, root.join("input.fdbk"))?;
            group.close()?;
            drop(group);
            let exe =
                std::env::current_exe().map_err(|source| Error::io("test_exe", None, source))?;
            let status = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "archive::tests::archive_process_crash_at_publish_boundary",
                ])
                .env(PATH, &root)
                .env(KIND, kind)
                .status()
                .map_err(|source| Error::io("test_child", None, source))?;
            assert_eq!(status.code(), Some(91));
            match kind {
                "export-sync" => assert!(!root.join("crash.fdbk").exists()),
                "export-rename" => assert_eq!(
                    verify_archive(root.join("crash.fdbk"), Limits::default())?.entries,
                    1
                ),
                _ => {
                    let restored = ColumnFamilies::open(root.join("restored"), Options::default())?;
                    assert_eq!(
                        restored.get(ColumnFamilyId::DEFAULT, b"k")?,
                        Some(b"v".to_vec())
                    );
                    restored.close()?;
                }
            }
            fs::remove_dir_all(&root)
                .map_err(|source| Error::io("test_cleanup", Some(root), source))?;
        }
        Ok(())
    }
    #[test]
    fn failed_cleanup_reports_retained_staging_path() -> Result<()> {
        use crate::fault::{Action, Faults, Op};
        let root = test_directory()?;
        let group = ColumnFamilies::open(root.join("source"), Options::default())?;
        group.put(ColumnFamilyId::DEFAULT, b"k", b"v", WriteOptions::sync())?;
        let snapshot = group.snapshot_all()?;
        let faults = Arc::new(Faults::default());
        faults.arm(
            Op::Remove,
            ".forgedb-export-",
            0,
            Action::Fail(io::ErrorKind::PermissionDenied),
        );
        let target = root.join("output.fdbk");
        let mut stop = |p: ArchiveProgress| p.phase != ArchivePhase::Publish;
        let result = export_snapshot_impl(
            &snapshot,
            &target,
            &mut ArchiveControl {
                progress: Some(&mut stop),
                ..ArchiveControl::default()
            },
            &ManagedFs(None, Some(faults)),
        );
        assert!(
            matches!(result, Err(Error::Io { operation: "archive_stage_cleanup", path: Some(path), .. }) if path.is_file())
        );
        assert!(!target.exists());
        drop(snapshot);
        group.close()?;
        drop(group);
        fs::remove_dir_all(&root)
            .map_err(|source| Error::io("test_cleanup", Some(root), source))?;
        Ok(())
    }
}
