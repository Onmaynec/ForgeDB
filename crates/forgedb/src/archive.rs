//! Потоковый логический архив V1: согласованный снимок видимых пар key/value.
//!
//! Формат не является физической копией WAL/SST/MANIFEST.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::{
    ColumnFamilies, ColumnFamiliesSnapshot, ColumnFamilyId, DatabaseId, Error, Limits, Options,
    Result, WriteOptions,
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
    output: BufWriter<File>,
    crc: u32,
}

impl ArchiveWriter {
    fn new(output: File) -> Self {
        Self {
            output: BufWriter::new(output),
            crc: !0,
        }
    }

    fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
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

    fn finish(mut self) -> Result<()> {
        self.u8(ARCHIVE_END)?;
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
            .map_err(|source| Error::io("sync_archive", None, source))
    }
}

struct ArchiveReader {
    input: BufReader<File>,
    crc: u32,
}

impl ArchiveReader {
    fn new(input: File) -> Self {
        Self {
            input: BufReader::new(input),
            crc: !0,
        }
    }

    fn bytes(&mut self, output: &mut [u8]) -> Result<()> {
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

fn exclusive_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|source| Error::io("create_archive_temp", Some(path.to_owned()), source))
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

/// Экспортирует согласованный срез из открытой группы, не останавливая
/// запись на время сканирования. Существующий файл не заменяется.
pub fn export_archive(families: &ColumnFamilies, path: impl AsRef<Path>) -> Result<ArchiveReport> {
    let path = path.as_ref();
    require_new_path(path)?;
    export_snapshot(&families.snapshot_all()?, path)
}

/// Экспортирует ранее захваченный согласованный снимок в LOGICAL_ARCHIVE V1.
/// Не включает исторические версии и удалённые ключи.
pub fn export_snapshot(
    snapshot: &ColumnFamiliesSnapshot,
    path: impl AsRef<Path>,
) -> Result<ArchiveReport> {
    let path = path.as_ref();
    require_new_path(path)?;
    let count = u32::try_from(snapshot.families().len()).map_err(|_| Error::ResourceLimit {
        resource: "logical_archive_families",
        limit: u64::from(MAX_ARCHIVE_FAMILIES),
        observed: u64::MAX,
    })?;
    let temp = temporary_path(path, "export")?;
    // Only clean up a path actually created by this invocation.
    let file = exclusive_file(&temp)?;
    let result = (|| -> Result<ArchiveReport> {
        let mut archive = ArchiveWriter::new(file);
        archive.bytes(MAGIC)?;
        archive.u32(FORMAT_VERSION)?;
        archive.u32(count)?;
        let mut report = ArchiveReport {
            families: count,
            ..ArchiveReport::default()
        };
        for info in snapshot.families() {
            archive.u8(FAMILY_START)?;
            let name = info.name.as_bytes();
            let name_size = u16::try_from(name.len()).map_err(|_| Error::ResourceLimit {
                resource: "logical_archive_family_name",
                limit: u64::try_from(MAX_FAMILY_NAME_BYTES).unwrap_or(u64::MAX),
                observed: u64::try_from(name.len()).unwrap_or(u64::MAX),
            })?;
            archive.u16(name_size)?;
            archive.bytes(name)?;
            for row in snapshot.scan(info.id, ..)? {
                let (key, value) = row?;
                archive.u8(ENTRY)?;
                archive.u32(record_length(key.len())?)?;
                archive.u32(record_length(value.len())?)?;
                archive.bytes(&key)?;
                archive.bytes(&value)?;
                report.record(&key, &value)?;
            }
            archive.u8(FAMILY_END)?;
        }
        archive.finish()?;
        // Same-directory hard link never overwrites an existing destination.
        fs::hard_link(&temp, path)
            .map_err(|source| Error::io("publish_archive", Some(path.to_owned()), source))?;
        Ok(report)
    })();
    let cleanup = fs::remove_file(&temp);
    let report = result?;
    cleanup.map_err(|source| Error::io("cleanup_archive_temp", Some(temp), source))?;
    Ok(report)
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

fn open_archive(path: &Path) -> Result<ArchiveReader> {
    let input = File::open(path)
        .map_err(|source| Error::io("open_archive", Some(path.to_owned()), source))?;
    Ok(ArchiveReader::new(input))
}

/// Общий валидатор verify/restore: следующий record не читается до обработки
/// текущего; в памяти не более текущей пары, предыдущего ключа и имён families.
fn read_contents(
    archive: &mut ArchiveReader,
    count: u32,
    limits: &Limits,
    mut visit: impl FnMut(Record<'_>) -> Result<()>,
) -> Result<ArchiveReport> {
    let mut report = ArchiveReport {
        families: count,
        ..ArchiveReport::default()
    };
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
        visit(Record::Family(&name))?;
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
    Ok(report)
}

/// Проверяет структуру, лимиты, порядок, CRC32C и EOF без создания базы.
/// CRC32C не является проверкой подлинности.
pub fn verify_archive(path: impl AsRef<Path>, limits: Limits) -> Result<ArchiveReport> {
    limits.validate()?;
    let mut archive = open_archive(path.as_ref())?;
    let count = archive.header()?;
    read_contents(&mut archive, count, &limits, |_| Ok(()))
}

/// Восстанавливает архив в новый каталог. Staging публикуется только после
/// полной проверки и успешного close. Требуется доверенный родительский
/// каталог; не создавать target параллельно с restore.
pub fn restore_archive(
    archive_path: impl AsRef<Path>,
    target: impl AsRef<Path>,
    options: Options,
) -> Result<ArchiveReport> {
    let target = target.as_ref();
    require_new_path(target)?;
    if options.read_only {
        return Err(Error::ReadOnly);
    }
    let mut options = options;
    options.create_if_missing = true;
    options.error_if_exists = true;
    options.validate()?;
    let limits = options.limits()?;
    let mut archive = open_archive(archive_path.as_ref())?;
    let count = archive.header()?;
    let temp = temporary_path(target, "restore")?;
    fs::create_dir(&temp)
        .map_err(|source| Error::io("create_restore_stage", Some(temp.clone()), source))?;
    let result = (|| -> Result<ArchiveReport> {
        let families = ColumnFamilies::open(&temp, options)?;
        let mut id = ColumnFamilyId::DEFAULT;
        let imported = read_contents(&mut archive, count, &limits, |record| match record {
            Record::Family(name) => {
                id = if name == "default" {
                    ColumnFamilyId::DEFAULT
                } else {
                    families.create(name)?
                };
                Ok(())
            }
            Record::Entry(key, value) => families.put(id, key, value, WriteOptions::no_sync()),
        });
        let closing = families.close();
        let report = imported?;
        closing?;
        drop(families);
        require_new_path(target)?;
        fs::rename(&temp, target).map_err(|source| {
            Error::io("publish_restored_database", Some(target.to_owned()), source)
        })?;
        Ok(report)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&temp);
    }
    result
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
            let mut writer = ArchiveWriter::new(exclusive_file(&path)?);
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
}
