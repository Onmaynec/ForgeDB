//! Durable retirement intent: written before the synced MANIFEST deletion.
//! A record is not permission to delete a live table. It authorizes only the
//! exact fingerprint of a formerly live, now unreachable SST under DB LOCK.
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use forgedb_core::{DatabaseId, Error, Result};
use forgedb_fs::{FileSystem, WritableFile};

pub(crate) const JOURNAL_NAME: &str = ".forgedb-retired";
const MAGIC: &[u8; 8] = b"FGRET001";
const HEADER: usize = 28;
const RECORD: usize = 20;
const MAX_RECORDS: usize = 1_000_000;
const MAX_BYTES: usize = HEADER + RECORD * MAX_RECORDS + 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Fingerprint {
    pub(crate) size: u64,
    crc: u32,
}

pub(crate) type RetirementJournal = BTreeMap<u64, Fingerprint>;

const fn crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut value = i as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 == 1 {
                (value >> 1) ^ 0x82f63b78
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

const CRC_TABLE: [u32; 256] = crc_table();

fn extend_crc(mut crc: u32, bytes: &[u8]) -> u32 {
    for byte in bytes {
        crc = (crc >> 8) ^ CRC_TABLE[((crc ^ u32::from(*byte)) & 255) as usize];
    }
    crc
}

fn crc32c(bytes: &[u8]) -> u32 {
    !extend_crc(u32::MAX, bytes)
}

fn corrupt(reason: &str) -> Error {
    Error::corruption("retirement journal", reason)
}

pub(crate) fn read_journal<F: FileSystem>(
    fs: &F,
    directory: &Path,
    identity: DatabaseId,
) -> Result<RetirementJournal> {
    let path = directory.join(JOURNAL_NAME);
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Err(corrupt("journal must be a regular non-symlink file")),
        Err(source) if source.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(source) => return Err(Error::io("stat_retirement_journal", Some(path), source)),
    }
    let mut bytes = Vec::new();
    fs.open_sequential(&path)?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| Error::io("read_retirement_journal", Some(path), source))?;
    decode(&bytes, identity)
}

fn decode(bytes: &[u8], identity: DatabaseId) -> Result<RetirementJournal> {
    if bytes.len() < HEADER + 4
        || bytes.len() > MAX_BYTES
        || &bytes[..8] != MAGIC
        || &bytes[8..24] != identity.as_bytes()
    {
        return Err(corrupt("invalid journal size, magic or database identity"));
    }
    let count =
        u32::from_le_bytes(bytes[24..28].try_into().map_err(|_| corrupt("count"))?) as usize;
    if count > MAX_RECORDS || bytes.len() != HEADER + count * RECORD + 4 {
        return Err(corrupt("record count does not match file length"));
    }
    let end = bytes.len() - 4;
    let checksum = u32::from_le_bytes(bytes[end..].try_into().map_err(|_| corrupt("checksum"))?);
    if crc32c(&bytes[..end]) != checksum {
        return Err(corrupt("checksum mismatch"));
    }
    let mut map = BTreeMap::new();
    for record in bytes[HEADER..end].as_chunks::<RECORD>().0 {
        let number = u64::from_le_bytes(record[..8].try_into().map_err(|_| corrupt("number"))?);
        let size = u64::from_le_bytes(record[8..16].try_into().map_err(|_| corrupt("size"))?);
        let crc = u32::from_le_bytes(
            record[16..20]
                .try_into()
                .map_err(|_| corrupt("fingerprint"))?,
        );
        if number == 0 || size == 0 || map.insert(number, Fingerprint { size, crc }).is_some() {
            return Err(corrupt("invalid or duplicate retirement entry"));
        }
    }
    Ok(map)
}

/// Atomic replacement. If rename succeeds but directory sync fails, either
/// old or new journal is safe: both are only retirement intents.
pub(crate) fn write_journal<F: FileSystem>(
    fs: &F,
    directory: &Path,
    identity: DatabaseId,
    map: &RetirementJournal,
) -> Result<()> {
    if map.len() > MAX_RECORDS {
        return Err(Error::ResourceLimit {
            resource: "retirement_records",
            limit: MAX_RECORDS as u64,
            observed: map.len() as u64,
        });
    }
    let mut bytes = Vec::with_capacity(HEADER + RECORD * map.len() + 4);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(identity.as_bytes());
    bytes.extend_from_slice(&(map.len() as u32).to_le_bytes());
    for (number, fingerprint) in map {
        bytes.extend_from_slice(&number.to_le_bytes());
        bytes.extend_from_slice(&fingerprint.size.to_le_bytes());
        bytes.extend_from_slice(&fingerprint.crc.to_le_bytes());
    }
    bytes.extend_from_slice(&crc32c(&bytes).to_le_bytes());
    let temporary = directory.join(format!("{JOURNAL_NAME}-{}.tmp", DatabaseId::random()));
    let mut file = fs.create_new_writable(&temporary)?;
    file.write_all(&bytes)
        .map_err(|source| Error::io("write_retirement_journal", Some(temporary.clone()), source))?;
    file.sync_all()
        .map_err(|source| Error::io("sync_retirement_journal", Some(temporary.clone()), source))?;
    drop(file);
    fs.rename_atomic(&temporary, &directory.join(JOURNAL_NAME))?;
    fs.sync_directory(directory)
}

/// Never follow a symlink or read unbounded bytes. The caller holds LOCK and
/// physical files must not be altered by an external process concurrently.
pub(crate) fn fingerprint<F: FileSystem>(
    fs: &F,
    path: &Path,
    expected_size: u64,
) -> Result<Option<Fingerprint>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(Error::io(
                "stat_retired_sst",
                Some(path.to_path_buf()),
                source,
            ));
        }
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() != expected_size {
        return Err(corrupt("retired SST replaced, symlinked or size mismatch"));
    }
    let mut reader = fs
        .open_sequential(path)?
        .take(expected_size.saturating_add(1));
    let mut buffer = [0_u8; 64 * 1024];
    let mut crc = u32::MAX;
    let mut size = 0_u64;
    loop {
        let n = match reader.read(&mut buffer) {
            Ok(n) => n,
            Err(source) if source.kind() == ErrorKind::Interrupted => continue,
            Err(source) => {
                return Err(Error::io(
                    "fingerprint_retired_sst",
                    Some(path.to_path_buf()),
                    source,
                ));
            }
        };
        if n == 0 {
            break;
        }
        size = size.saturating_add(n as u64);
        crc = extend_crc(crc, &buffer[..n]);
    }
    if size != expected_size {
        return Err(corrupt("retired SST changed while reading"));
    }
    Ok(Some(Fingerprint { size, crc: !crc }))
}
