//! Строгий codec INCREMENTAL_BACKUP V1. Внешние пути в формате отсутствуют.
use crate::physical_checkpoint::LiveFile;
use crate::{
    CheckpointFamily, CheckpointLimits, ColumnFamilyId, DatabaseId, Error, Result, SequenceNumber,
};

use super::sha256::Sha256;
use super::{IncrementalBackupReport, invalid, limit};

const MAGIC: &[u8; 8] = b"FGDBINC1";
const HEADER: usize = 56;
const FAMILY: usize = 28;
const FILE: usize = 57;
const TRAILER: usize = 32;
const MAX_FILES: u64 = 1_000_000;
const MAX_FAMILIES: usize = 1025;

pub(super) fn check_counts(families: usize, files: usize, limits: CheckpointLimits) -> Result<()> {
    limit(
        "backup_families",
        limits.max_families.min(MAX_FAMILIES) as u64,
        families as u64,
    )?;
    limit(
        "backup_files",
        limits.max_files.min(MAX_FILES),
        files as u64,
    )
}

pub(super) fn max_index_size(limits: CheckpointLimits) -> u64 {
    (HEADER
        + FAMILY * MAX_FAMILIES.min(limits.max_families)
        + FILE * MAX_FILES.min(limits.max_files) as usize
        + TRAILER) as u64
}

pub(super) type Key = (ColumnFamilyId, LiveFile);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Entry {
    pub key: Key,
    pub owner: u32,
    pub bytes: u64,
    pub digest: [u8; 32],
}

#[derive(Debug)]
pub(super) struct Index {
    pub generation: u32,
    pub digest: [u8; 32],
    pub families: Vec<CheckpointFamily>,
    pub files: Vec<Entry>,
}

impl Index {
    pub fn entry(&self, key: Key) -> Option<&Entry> {
        self.files
            .binary_search_by_key(&key, |e| e.key)
            .ok()
            .map(|i| &self.files[i])
    }

    pub fn report(&self) -> IncrementalBackupReport {
        let mut report = IncrementalBackupReport {
            generation: self.generation,
            families: self.families.len(),
            files: self.files.len(),
            manifest_sha256: self.digest,
            ..Default::default()
        };
        for file in &self.files {
            report.bytes += file.bytes;
            if file.owner != self.generation {
                report.reused_files += 1;
                report.reused_bytes += file.bytes;
            }
        }
        report
    }

    pub fn encode(&self, parent: Option<&Self>) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            HEADER + FAMILY * self.families.len() + FILE * self.files.len() + TRAILER,
        );
        out.extend(MAGIC);
        out.extend(1u32.to_le_bytes());
        out.extend(self.generation.to_le_bytes());
        out.extend(parent.map_or([0; 32], |p| p.digest));
        out.extend((self.families.len() as u32).to_le_bytes());
        out.extend((self.files.len() as u32).to_le_bytes());
        for family in &self.families {
            out.extend(family.id.get().to_le_bytes());
            out.extend(family.database_id.as_bytes());
            out.extend(family.sequence.map_or(0, SequenceNumber::get).to_le_bytes());
        }
        for file in &self.files {
            out.extend(file.key.0.get().to_le_bytes());
            let (kind, number) = match file.key.1 {
                LiveFile::Identity => (1, 0),
                LiveFile::Current => (2, 0),
                LiveFile::Manifest(n) => (3, n),
                LiveFile::Wal(n) => (4, n),
                LiveFile::Sst(n) => (5, n),
                LiveFile::Registry => (6, 0),
            };
            out.push(kind);
            out.extend(number.to_le_bytes());
            out.extend(file.owner.to_le_bytes());
            out.extend(file.bytes.to_le_bytes());
            out.extend(file.digest);
        }
        out.extend(Sha256::digest(&out));
        out
    }

    pub fn decode(
        bytes: &[u8],
        generation: u32,
        parent: Option<&Self>,
        limits: CheckpointLimits,
    ) -> Result<Self> {
        if bytes.len() < HEADER + TRAILER || &bytes[..8] != MAGIC {
            return Err(invalid("неверный заголовок INDEX"));
        }
        let (content, trailer) = bytes.split_at(bytes.len() - TRAILER);
        let mut input = &content[8..];
        let version = u32::from_le_bytes(take(&mut input)?);
        if version != 1 {
            return Err(Error::UnsupportedFormat {
                component: "INCREMENTAL_BACKUP",
                found: version,
                minimum_supported: 1,
                maximum_supported: 1,
            });
        }
        if u32::from_le_bytes(take(&mut input)?) != generation
            || parent.map_or(1, |p| p.generation + 1) != generation
            || take::<32>(&mut input)? != parent.map_or([0; 32], |p| p.digest)
        {
            return Err(invalid("нарушена цепочка поколений"));
        }
        let family_count = u32::from_le_bytes(take(&mut input)?) as usize;
        let file_count = u32::from_le_bytes(take(&mut input)?) as usize;
        check_counts(family_count, file_count, limits)?;
        if family_count == 0 || input.len() != FAMILY * family_count + FILE * file_count {
            return Err(invalid("неверная длина INDEX"));
        }
        let digest = Sha256::digest(content);
        if digest != trailer {
            return Err(invalid("неверный SHA-256 INDEX"));
        }
        let mut families = Vec::with_capacity(family_count);
        for _ in 0..family_count {
            let id = ColumnFamilyId::new(u32::from_le_bytes(take(&mut input)?));
            let database_id = DatabaseId::from_bytes(take(&mut input)?);
            let sequence = match u64::from_le_bytes(take(&mut input)?) {
                0 => None,
                n => Some(SequenceNumber::new(n)?),
            };
            families.push(CheckpointFamily {
                id,
                database_id,
                sequence,
            });
        }
        check_families(&families, parent)?;
        let mut files = Vec::with_capacity(file_count);
        let mut total = 0u64;
        for _ in 0..file_count {
            let id = ColumnFamilyId::new(u32::from_le_bytes(take(&mut input)?));
            let [kind] = take(&mut input)?;
            let number = u64::from_le_bytes(take(&mut input)?);
            let file = match (kind, number) {
                (1, 0) => LiveFile::Identity,
                (2, 0) => LiveFile::Current,
                (3, 1..) => LiveFile::Manifest(number),
                (4, 1..) => LiveFile::Wal(number),
                (5, 1..) => LiveFile::Sst(number),
                (6, 0) if id == ColumnFamilyId::DEFAULT => LiveFile::Registry,
                _ => return Err(invalid("недопустимый тип или номер файла")),
            };
            let entry = Entry {
                key: (id, file),
                owner: u32::from_le_bytes(take(&mut input)?),
                bytes: u64::from_le_bytes(take(&mut input)?),
                digest: take(&mut input)?,
            };
            total = total
                .checked_add(entry.bytes)
                .ok_or_else(|| invalid("переполнение размера"))?;
            limit("backup_bytes", limits.max_bytes.min(u64::MAX / 8), total)?;
            // An inherited reference must be identical to its immediate parent's
            // record, including the original owner. No arbitrary ancestor jumps.
            if entry.owner != generation
                && (!matches!(file, LiveFile::Sst(_))
                    || parent.and_then(|p| p.entry(entry.key)) != Some(&entry))
            {
                return Err(invalid("недопустимая ссылка на файл предыдущего поколения"));
            }
            files.push(entry);
        }
        if !files.windows(2).all(|pair| pair[0].key < pair[1].key) {
            return Err(invalid("дубликат или нарушение порядка файлов"));
        }
        let index = Self {
            generation,
            digest,
            families,
            files,
        };
        index.check_inventory()?;
        Ok(index)
    }

    fn check_inventory(&self) -> Result<()> {
        let mut rest = self.files.as_slice();
        for family in &self.families {
            if rest.first().map(|e| e.key.0) != Some(family.id) {
                return Err(invalid("неизвестное или пропущенное семейство"));
            }
            let count = rest.partition_point(|e| e.key.0 == family.id);
            let (entries, next) = rest.split_at(count);
            rest = next;
            let mut manifests = 0;
            let mut logs = 0;
            for e in entries {
                match e.key.1 {
                    LiveFile::Manifest(_) => manifests += 1,
                    LiveFile::Wal(_) => logs += 1,
                    _ => {}
                }
            }
            if self.entry((family.id, LiveFile::Identity)).is_none()
                || self.entry((family.id, LiveFile::Current)).is_none()
                || manifests != 1
                || !(1..=2).contains(&logs)
            {
                return Err(invalid("неполный состав файлов семейства"));
            }
        }
        if !rest.is_empty()
            || (self.families.len() > 1
                && self
                    .entry((ColumnFamilyId::DEFAULT, LiveFile::Registry))
                    .is_none())
        {
            return Err(invalid("файлы не соответствуют реестру"));
        }
        Ok(())
    }
}

pub(super) fn check_families(families: &[CheckpointFamily], parent: Option<&Index>) -> Result<()> {
    if families.first().map(|f| f.id) != Some(ColumnFamilyId::DEFAULT)
        || !families.windows(2).all(|pair| pair[0].id < pair[1].id)
    {
        return Err(invalid("неверный порядок или дубликат семейств"));
    }
    if let Some(parent) = parent {
        for family in families {
            if let Ok(i) = parent.families.binary_search_by_key(&family.id, |f| f.id) {
                let previous = &parent.families[i];
                if family.database_id != previous.database_id || family.sequence < previous.sequence
                {
                    return Err(invalid("изменился UUID или уменьшился sequence семейства"));
                }
            }
        }
    }
    Ok(())
}

fn take<const N: usize>(input: &mut &[u8]) -> Result<[u8; N]> {
    let (value, rest) = input
        .split_first_chunk::<N>()
        .ok_or_else(|| invalid("усечён INDEX"))?;
    *input = rest;
    Ok(*value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Index {
        let id = ColumnFamilyId::DEFAULT;
        let files = [
            LiveFile::Identity,
            LiveFile::Current,
            LiveFile::Manifest(1),
            LiveFile::Wal(2),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, file)| Entry {
            key: (id, file),
            owner: 1,
            bytes: (i + 1) as u64,
            digest: [(i + 1) as u8; 32],
        })
        .collect();
        Index {
            generation: 1,
            digest: [0; 32],
            families: vec![CheckpointFamily {
                id,
                database_id: DatabaseId::from_bytes(std::array::from_fn(|i| i as u8)),
                sequence: SequenceNumber::new(42).ok(),
            }],
            files,
        }
    }

    #[test]
    fn v1_wire_fixture_and_every_truncated_prefix() -> Result<()> {
        let source = fixture();
        let bytes = source.encode(None);
        // Independent Python struct.pack("<8sII32sII", ...), "<I16sQ",
        // four "<IBQIQ32s" records and hashlib.sha256 over the 312 bytes.
        let expected = [
            24, 176, 19, 139, 179, 162, 203, 122, 222, 132, 240, 253, 231, 70, 51, 215, 185, 128,
            226, 139, 231, 49, 40, 162, 21, 155, 228, 165, 195, 165, 1, 217,
        ];
        assert_eq!(bytes.len(), 344);
        assert_eq!(&bytes[312..], &expected);
        let decode = |data: &[u8]| Index::decode(data, 1, None, CheckpointLimits::default());
        let decoded = decode(&bytes)?;
        assert_eq!(decoded.encode(None), bytes);
        for end in 0..bytes.len() {
            assert!(decode(&bytes[..end]).is_err());
        }
        let mut future = bytes.clone();
        future[8] = 2;
        assert!(matches!(
            decode(&future),
            Err(Error::UnsupportedFormat { found: 2, .. })
        ));
        let mut damaged = bytes.clone();
        damaged[120] ^= 1;
        assert!(decode(&damaged).is_err());
        let mut surplus = bytes;
        surplus.push(0);
        assert!(decode(&surplus).is_err());
        Ok(())
    }

    #[test]
    fn valid_checksum_cannot_authorize_bad_coordinates_or_unbounded_counts() {
        let first = fixture().encode(None);
        for (offset, patch) in [
            (48, u32::MAX.to_le_bytes().to_vec()),
            (52, u32::MAX.to_le_bytes().to_vec()),
            (56, 1u32.to_le_bytes().to_vec()),
            (84, 2u32.to_le_bytes().to_vec()),
            (88, vec![7]),
            (89, vec![1]),
            (97, vec![0]),
            (101, u64::MAX.to_le_bytes().to_vec()),
            (145, vec![1]),
            (16, vec![1]),
        ] {
            let mut changed = first[..312].to_vec();
            changed[offset..offset + patch.len()].copy_from_slice(&patch);
            changed.extend(Sha256::digest(&changed));
            assert!(
                Index::decode(&changed, 1, None, CheckpointLimits::default()).is_err(),
                "offset {offset}"
            );
        }
    }
}
