//! Файлы вычисляются из HEAD. Перечисление каталога в выборе сегментов не участвует.
use crate::archive::{publish, temporary_path};
use crate::managed_fs::ManagedFs;
use forgedb_fs::{FileSystem, WritableFile};
use std::fs;
use std::io::{Read, Write};

use std::path::{Path, PathBuf};

use super::{Head, corrupt, regular_size};
use crate::{Error, Result};

const HEADER: u64 = 48;

impl Head {
    fn header(&self) -> [u8; HEADER as usize] {
        let mut bytes = [0; HEADER as usize];
        bytes[..8].copy_from_slice(b"FGDBSEG2");
        bytes[8..16].copy_from_slice(&self.point.to_le_bytes());
        bytes[16..].copy_from_slice(&self.digest);
        bytes
    }

    pub fn header_len(&self) -> u64 {
        if self.layout.is_some() { HEADER } else { 0 }
    }

    pub fn check_header(&self, reader: &mut impl Read) -> Result<()> {
        if self.layout.is_some() {
            let mut buf = [0; HEADER as usize];
            reader
                .read_exact(&mut buf)
                .map_err(|e| Error::io("read_segment_header", None, e))?;
            if buf != self.header() {
                return Err(corrupt("чужой сегмент или неверная граница"));
            }
        }
        Ok(())
    }

    pub fn create_segment(&self, io: &ManagedFs, path: &Path) -> Result<()> {
        let temp = temporary_path(path, "segment")?;
        let mut f = io.create_new_writable(&temp)?;
        let result = (|| {
            f.write_all(&self.header())
                .and_then(|_| f.sync_all())
                .map_err(|e| Error::io("sync_segment_header", Some(temp.clone()), e))?;
            drop(f);
            publish(io, &temp, path)
        })();
        if result.is_err() {
            let _ = io.remove_file(&temp);
        }
        result
    }

    pub fn base_path(&self, root: &Path) -> PathBuf {
        match self.layout {
            None => root.join("BASE"),
            Some(layout) => root.join(format!("BASE-{}", layout.id)),
        }
    }

    // 'after' is the last point BEFORE the next write.
    pub fn stream_path(&self, root: &Path, after: u64) -> PathBuf {
        match self.layout {
            None => root.join("STREAM"),
            Some(layout) => root.join(format!("STREAM-{:020}", after / layout.points)),
        }
    }
}

pub(super) struct Segment {
    pub path: PathBuf,
    pub end_point: u64,
    pub end_bytes: u64,
}

pub(super) struct Streams {
    pub segments: Vec<Segment>,
    pub offset: u64,
    pub tail: u64,
}

pub(super) fn optional_size(path: &Path) -> Result<Option<u64>> {
    match fs::symlink_metadata(path) {
        Ok(_) => regular_size(path).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io("pitr_stat", Some(path.to_owned()), e)),
    }
}

impl Streams {
    // All full segments must end at exactly the expected batch boundary.
    // Only the file for the next append may have an uncommitted suffix.
    pub fn open(io: &ManagedFs, root: &Path, head: Head) -> Result<Self> {
        let mut segments = Vec::new();
        let mut after = head.anchor().point;
        let mut sealed = 0u64;
        if let Some(layout) = head.layout {
            while head.point - after >= layout.points {
                let path = head.stream_path(root, after);
                sealed = sealed
                    .checked_add(
                        regular_size(&path)?
                            .checked_sub(HEADER)
                            .ok_or_else(|| corrupt("усечён заголовок сегмента"))?,
                    )
                    .filter(|&n| n <= head.bytes)
                    .ok_or_else(|| corrupt("лишние данные в закрытом сегменте"))?;
                after += layout.points;
                segments.push(Segment {
                    path,
                    end_point: after,
                    end_bytes: sealed,
                });
            }
        }
        let active = head.stream_path(root, head.point);
        let offset = head.bytes - sealed;
        let size = if after == head.point && head.layout.is_some() {
            if offset != 0 {
                return Err(corrupt("утрачены данные закрытого сегмента"));
            }
            if let Some(len) = optional_size(&active)? {
                head.check_header(&mut io.open_sequential(&active)?)?;
                len.checked_sub(HEADER)
                    .ok_or_else(|| corrupt("усечён заголовок сегмента"))?
            } else {
                0
            }
        } else {
            segments.push(Segment {
                path: active.clone(),
                end_point: head.point,
                end_bytes: head.bytes,
            });
            regular_size(&active)?
                .checked_sub(head.header_len())
                .ok_or_else(|| corrupt("усечён заголовок сегмента"))?
        };
        let tail = size
            .checked_sub(offset)
            .ok_or_else(|| corrupt("утрачены подтверждённые записи"))?;
        Ok(Self {
            segments,
            offset,
            tail,
        })
    }
}
