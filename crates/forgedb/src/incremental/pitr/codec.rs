//! PITR V1. Фиксированный HEAD запечатывает префикс потока целых кадров WAL V1.
use std::io::{Read, Write};
use std::path::Path;

use forgedb_fs::{FileSystem, WritableFile};
use forgedb_wal::{WAL_FRAME_HEADER_SIZE, WalBatch, WalCodec};

use super::{PitrLimits, PitrPoint, corrupt};
use crate::incremental::{limit, regular_size, sha256::Sha256};
use crate::managed_fs::ManagedFs;
use crate::{ColumnFamilyId, DatabaseId, Error, Limits, Result};

const MAGIC: &[u8; 8] = b"FGDBPIT1";
const HEAD_SIZE: usize = 140;
const PREFIX: usize = 44;
const HASH: usize = 32;
pub(super) const OVERHEAD: u64 = (PREFIX + HASH) as u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Head {
    pub base: [u8; 32],
    pub start: u64,
    pub point: u64,
    pub time: u64,
    pub bytes: u64,
    pub digest: [u8; 32],
}

fn fixed<const N: usize>(input: &mut &[u8]) -> Result<[u8; N]> {
    let (field, rest) = input
        .split_first_chunk::<N>()
        .ok_or_else(|| corrupt("усечённое поле"))?;
    *input = rest;
    Ok(*field)
}

fn read_exact(reader: &mut impl Read, buffer: &mut [u8]) -> Result<()> {
    reader.read_exact(buffer).map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            corrupt("неполная запись PITR")
        } else {
            Error::io("read_pitr", None, e)
        }
    })
}

impl Head {
    pub fn first(base: [u8; 32], start: u64) -> Self {
        let mut hash = Sha256::new();
        hash.update(MAGIC);
        hash.update(&base);
        hash.update(&start.to_le_bytes());
        Self {
            base,
            start,
            point: 0,
            time: start,
            bytes: 0,
            digest: hash.finish(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(HEAD_SIZE);
        bytes.extend(MAGIC);
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(self.base);
        for n in [self.start, self.point, self.time, self.bytes] {
            bytes.extend(n.to_le_bytes());
        }
        bytes.extend(self.digest);
        bytes.extend(Sha256::digest(&bytes));
        bytes
    }

    pub fn load(io: &ManagedFs, root: &Path, limits: PitrLimits) -> Result<Self> {
        let path = root.join("HEAD");
        if regular_size(&path)? != HEAD_SIZE as u64 {
            return Err(corrupt("неверная длина HEAD"));
        }
        let mut bytes = [0u8; HEAD_SIZE];
        read_exact(&mut io.open_sequential(&path)?, &mut bytes)?;
        let mut input = bytes.as_slice();
        if &fixed::<8>(&mut input)? != MAGIC {
            return Err(corrupt("сигнатура HEAD"));
        }
        let version = u32::from_le_bytes(fixed(&mut input)?);
        if version != 1 {
            return Err(Error::UnsupportedFormat {
                component: "PITR",
                found: version,
                minimum_supported: 1,
                maximum_supported: 1,
            });
        }
        let head = Self {
            base: fixed(&mut input)?,
            start: u64::from_le_bytes(fixed(&mut input)?),
            point: u64::from_le_bytes(fixed(&mut input)?),
            time: u64::from_le_bytes(fixed(&mut input)?),
            bytes: u64::from_le_bytes(fixed(&mut input)?),
            digest: fixed(&mut input)?,
        };
        if Sha256::digest(&bytes[..HEAD_SIZE - HASH]) != input || head.time < head.start {
            return Err(corrupt("повреждён HEAD"));
        }
        limit("pitr_points", limits.max_points, head.point)?;
        limit("pitr_log_bytes", limits.max_log_bytes, head.bytes)?;
        if head.point > head.bytes / (OVERHEAD + WAL_FRAME_HEADER_SIZE as u64) {
            return Err(corrupt("число точек превышает длину потока"));
        }
        Ok(head)
    }

    pub fn publish(&self, io: &ManagedFs, root: &Path) -> Result<()> {
        let path = root.join("HEAD");
        let temp = root.join(format!("HEAD-{}.tmp", DatabaseId::random()));
        let mut file = io.create_new_writable(&temp)?;
        let result = (|| {
            file.write_all(&self.encode())
                .map_err(|e| Error::io("write_pitr_head", Some(temp.clone()), e))?;
            file.sync_all()
                .map_err(|e| Error::io("sync_pitr_head", Some(temp.clone()), e))?;
            drop(file);
            io.rename_atomic(&temp, &path)
        })();
        if let Err(error) = result {
            let _ = io.remove_file(&temp);
            return Err(error);
        }
        io.sync_directory(root)
    }

    fn advance(&self, time: u64, prefix: &[u8], frame: &[u8]) -> Result<Self> {
        let mut hash = Sha256::new();
        hash.update(&self.digest);
        hash.update(prefix);
        hash.update(frame);
        Ok(Self {
            point: self
                .point
                .checked_add(1)
                .ok_or_else(|| corrupt("переполнение номера точки"))?,
            bytes: self
                .bytes
                .checked_add(OVERHEAD + frame.len() as u64)
                .ok_or_else(|| corrupt("переполнение длины"))?,
            digest: hash.finish(),
            time,
            ..*self
        })
    }

    pub fn prepare(
        &self,
        time: u64,
        family: ColumnFamilyId,
        id: DatabaseId,
        frame: &[u8],
        limits: PitrLimits,
    ) -> Result<(Self, Vec<u8>)> {
        let time = time.max(self.time);
        let point = self
            .point
            .checked_add(1)
            .ok_or_else(|| corrupt("переполнение номера точки"))?;
        limit("pitr_points", limits.max_points, point)?;
        let size = u32::try_from(frame.len()).map_err(|_| corrupt("кадр WAL слишком велик"))?;
        let mut prefix = Vec::with_capacity(PREFIX);
        prefix.extend(b"FPT1");
        prefix.extend(point.to_le_bytes());
        prefix.extend(time.to_le_bytes());
        prefix.extend(family.get().to_le_bytes());
        prefix.extend(id.as_bytes());
        prefix.extend(size.to_le_bytes());
        let next = self.advance(time, &prefix, frame)?;
        limit("pitr_log_bytes", limits.max_log_bytes, next.bytes)?;
        Ok((next, prefix))
    }

    pub fn read_record(
        &self,
        reader: &mut impl Read,
        end: u64,
        limits: &Limits,
    ) -> Result<(Self, PitrPoint, WalBatch)> {
        let remaining = end
            .checked_sub(self.bytes)
            .ok_or_else(|| corrupt("смещение за пределами потока"))?;
        if remaining < OVERHEAD + WAL_FRAME_HEADER_SIZE as u64 {
            return Err(corrupt("усечена точка восстановления"));
        }
        let mut prefix = [0u8; PREFIX];
        read_exact(reader, &mut prefix)?;
        let mut input = prefix.as_slice();
        if &fixed::<4>(&mut input)? != b"FPT1" {
            return Err(corrupt("неверная сигнатура записи"));
        }
        let number = u64::from_le_bytes(fixed(&mut input)?);
        let time = u64::from_le_bytes(fixed(&mut input)?);
        let family = ColumnFamilyId::new(u32::from_le_bytes(fixed(&mut input)?));
        let database_id = DatabaseId::from_bytes(fixed(&mut input)?);
        let length = u32::from_le_bytes(fixed(&mut input)?) as usize;
        if Some(number) != self.point.checked_add(1)
            || time < self.time
            || length < WAL_FRAME_HEADER_SIZE
            || length as u64 > remaining - OVERHEAD
        {
            return Err(corrupt("нарушен порядок, время или размер записи"));
        }
        limit(
            "pitr_frame_bytes",
            limits.max_batch_size.saturating_add(WAL_FRAME_HEADER_SIZE) as u64,
            length as u64,
        )?;
        let mut frame = vec![0; length];
        read_exact(reader, &mut frame)?;
        let mut digest = [0; HASH];
        read_exact(reader, &mut digest)?;
        let next = self.advance(time, &prefix, &frame)?;
        if digest != next.digest {
            return Err(corrupt("нарушена цепочка SHA-256"));
        }
        let decoded = WalCodec::decode_frame(&frame, limits)?;
        let point = PitrPoint {
            number,
            unix_ms: time,
            family,
            database_id,
            first_sequence: decoded.sequence_start.get(),
            last_sequence: decoded
                .sequence_start
                .inclusive_end(decoded.batch.len())?
                .get(),
        };
        Ok((next, point, decoded))
    }
}
