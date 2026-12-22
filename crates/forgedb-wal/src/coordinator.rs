//! Bounded catalog journal record codec. Not yet used for durable publication.

use forgedb_core::{
    ColumnFamilyId, DatabaseId, Error, Limits, Result, SequenceNumber, Sha256, extend_crc32c,
};

use crate::{PREPARED_WAL_HEADER_SIZE, PreparedWalBatch, PreparedWalCodec, PreparedWalIdentity};

const MAGIC: &[u8; 4] = b"FCJ1";
const VERSION: u16 = 1;
const HEADER: usize = 64;
const PARTICIPANT: usize = 96;
const MAX_PARTICIPANTS: usize = 1024;

/// A prepared frame's exact durable location and logical sequence interval.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CoordinatorParticipant {
    pub family_id: ColumnFamilyId,
    pub database_id: DatabaseId,
    pub wal_number: u64,
    pub offset: u64,
    pub length: u32,
    pub operations: u32,
    pub sequence_start: SequenceNumber,
    pub sequence_end: SequenceNumber,
    pub digest: [u8; 32],
}

impl CoordinatorParticipant {
    fn validate(&self) -> Result<()> {
        if self.wal_number == 0
            || self.offset < crate::WAL_HEADER_SIZE as u64
            || (self.length as usize) < PREPARED_WAL_HEADER_SIZE + crate::WAL_FRAME_HEADER_SIZE
            || self.offset.checked_add(u64::from(self.length)).is_none()
            || self.operations == 0
            || self
                .sequence_start
                .inclusive_end(self.operations as usize)?
                != self.sequence_end
        {
            return Err(corrupt("invalid participant location or interval"));
        }
        Ok(())
    }

    /// Validate bytes fetched at the recorded generation and offset.
    /// A successful check is not authorization to install the batch.
    pub fn decode_prepared(
        &self,
        transaction_id: [u8; 16],
        bytes: &[u8],
        limits: &Limits,
    ) -> Result<PreparedWalBatch> {
        self.validate()?;
        if bytes.len() != self.length as usize {
            return Err(corrupt("participant frame length mismatch"));
        }
        let decoded = PreparedWalCodec::decode_frame(
            bytes,
            PreparedWalIdentity {
                transaction_id,
                database_id: self.database_id,
                family_id: self.family_id,
                wal_number: self.wal_number,
            },
            self.digest,
            limits,
        )?;
        if decoded.batch.sequence_start != self.sequence_start
            || decoded.sequence_end != self.sequence_end
            || decoded.batch.batch.len() != self.operations as usize
        {
            return Err(corrupt("participant sequence or operation count mismatch"));
        }
        Ok(decoded)
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.family_id.get().to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(self.database_id.as_bytes());
        out.extend_from_slice(&self.wal_number.to_le_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.length.to_le_bytes());
        out.extend_from_slice(&self.operations.to_le_bytes());
        out.extend_from_slice(&self.sequence_start.get().to_le_bytes());
        out.extend_from_slice(&self.sequence_end.get().to_le_bytes());
        out.extend_from_slice(&self.digest);
    }

    fn decode(bytes: &[u8; PARTICIPANT]) -> Result<Self> {
        if bytes[4..8] != [0; 4] {
            return Err(corrupt("participant reserved bytes are not zero"));
        }
        let entry = Self {
            family_id: ColumnFamilyId::new(u32::from_le_bytes(field(bytes, 0)?)),
            database_id: DatabaseId::from_bytes(field(bytes, 8)?),
            wal_number: u64::from_le_bytes(field(bytes, 24)?),
            offset: u64::from_le_bytes(field(bytes, 32)?),
            length: u32::from_le_bytes(field(bytes, 40)?),
            operations: u32::from_le_bytes(field(bytes, 44)?),
            sequence_start: SequenceNumber::new(u64::from_le_bytes(field(bytes, 48)?))?,
            sequence_end: SequenceNumber::new(u64::from_le_bytes(field(bytes, 56)?))?,
            digest: field(bytes, 64)?,
        };
        entry.validate()?;
        Ok(entry)
    }
}

/// A terminal decision refers to the exact encoded PREPARE, not only its ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CoordinatorPayload {
    Prepare(Vec<CoordinatorParticipant>),
    Commit([u8; 32]),
    Abort([u8; 32]),
}

/// A single complete catalog journal record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoordinatorRecord {
    pub catalog_id: DatabaseId,
    pub index: u64,
    pub transaction_id: [u8; 16],
    pub payload: CoordinatorPayload,
}

impl CoordinatorRecord {
    fn validate(&self, maximum: usize) -> Result<()> {
        if self.index == 0 || self.transaction_id == [0; 16] {
            return Err(corrupt("zero journal index or transaction identity"));
        }
        if let CoordinatorPayload::Prepare(entries) = &self.payload {
            check_count(entries.len(), maximum)?;
            let mut previous = None;
            for entry in entries {
                entry.validate()?;
                if previous.is_some_and(|id| id >= entry.family_id) {
                    return Err(corrupt("participants must be unique and sorted"));
                }
                previous = Some(entry.family_id);
            }
        }
        Ok(())
    }

    /// Encode a bounded record. The caller must append and sync it.
    pub fn encode(&self, maximum: usize) -> Result<Vec<u8>> {
        self.validate(maximum)?;
        let (kind, count, payload_len) = match &self.payload {
            CoordinatorPayload::Prepare(entries) => (1, entries.len(), PARTICIPANT * entries.len()),
            CoordinatorPayload::Commit(_) => (2, 0, 32),
            CoordinatorPayload::Abort(_) => (3, 0, 32),
        };
        let total = HEADER + payload_len;
        let mut bytes = vec![0; HEADER];
        bytes[..4].copy_from_slice(MAGIC);
        bytes[4..6].copy_from_slice(&VERSION.to_le_bytes());
        bytes[6] = kind;
        bytes[8..12].copy_from_slice(&(total as u32).to_le_bytes());
        bytes[16..32].copy_from_slice(self.catalog_id.as_bytes());
        bytes[32..40].copy_from_slice(&self.index.to_le_bytes());
        bytes[40..56].copy_from_slice(&self.transaction_id);
        bytes[56..60].copy_from_slice(&(count as u32).to_le_bytes());
        match &self.payload {
            CoordinatorPayload::Prepare(entries) => {
                for entry in entries {
                    entry.encode(&mut bytes);
                }
            }
            CoordinatorPayload::Commit(digest) | CoordinatorPayload::Abort(digest) => {
                bytes.extend_from_slice(digest);
            }
        }
        let checksum = crc(&bytes);
        bytes[12..16].copy_from_slice(&checksum.to_le_bytes());
        Ok(bytes)
    }

    /// Decode exactly one record, rejecting malformed lengths before allocating.
    pub fn decode(bytes: &[u8], catalog_id: DatabaseId, maximum: usize) -> Result<Self> {
        let (header, payload) = bytes
            .split_first_chunk::<HEADER>()
            .ok_or_else(|| corrupt("truncated journal header"))?;
        if &header[..4] != MAGIC {
            return Err(corrupt("invalid journal magic"));
        }
        let version = u16::from_le_bytes(field(header, 4)?);
        if version != VERSION {
            return Err(Error::UnsupportedFormat {
                component: "coordinator journal",
                found: u32::from(version),
                minimum_supported: u32::from(VERSION),
                maximum_supported: u32::from(VERSION),
            });
        }
        if header[7] != 0
            || header[60..64] != [0; 4]
            || u32::from_le_bytes(field(header, 8)?) as usize != bytes.len()
            || DatabaseId::from_bytes(field(header, 16)?) != catalog_id
        {
            return Err(corrupt("journal header, identity or length mismatch"));
        }
        let count = u32::from_le_bytes(field(header, 56)?) as usize;
        match header[6] {
            1 => {
                check_count(count, maximum)?;
                if payload.len() != count * PARTICIPANT {
                    return Err(corrupt("participant manifest length mismatch"));
                }
            }
            2 | 3 if count == 0 && payload.len() == 32 => {}
            _ => return Err(corrupt("unknown kind or invalid decision payload")),
        }
        if crc(bytes) != u32::from_le_bytes(field(header, 12)?) {
            return Err(corrupt("journal CRC mismatch"));
        }
        let data = match header[6] {
            1 => CoordinatorPayload::Prepare(
                payload
                    .as_chunks::<PARTICIPANT>()
                    .0
                    .iter()
                    .map(CoordinatorParticipant::decode)
                    .collect::<Result<Vec<_>>>()?,
            ),
            2 => CoordinatorPayload::Commit(field(payload, 0)?),
            3 => CoordinatorPayload::Abort(field(payload, 0)?),
            _ => return Err(corrupt("unknown journal record")),
        };
        let result = Self {
            catalog_id,
            index: u64::from_le_bytes(field(header, 32)?),
            transaction_id: field(header, 40)?,
            payload: data,
        };
        result.validate(maximum)?;
        Ok(result)
    }

    /// Verify a serialized PREPARE against its immediate terminal decision.
    /// A catalog serializes coordinated commits; an unrelated or duplicate
    /// decision with a different index or digest cannot authorize this manifest.
    pub fn verify_decision(&self, prepare: &[u8], maximum: usize) -> Result<()> {
        self.validate(maximum)?;
        let prior = Self::decode(prepare, self.catalog_id, maximum)?;
        let digest = match &self.payload {
            CoordinatorPayload::Commit(digest) | CoordinatorPayload::Abort(digest) => *digest,
            CoordinatorPayload::Prepare(_) => return Err(corrupt("expected terminal decision")),
        };
        if !matches!(prior.payload, CoordinatorPayload::Prepare(_))
            || prior.index.checked_add(1) != Some(self.index)
            || prior.transaction_id != self.transaction_id
            || Sha256::digest(prepare) != digest
        {
            return Err(corrupt("terminal decision does not match PREPARE"));
        }
        Ok(())
    }
}

fn check_count(count: usize, maximum: usize) -> Result<()> {
    let limit = maximum.min(MAX_PARTICIPANTS);
    if count == 0 || count > limit {
        return Err(Error::ResourceLimit {
            resource: "coordinator_participants",
            limit: limit as u64,
            observed: count as u64,
        });
    }
    Ok(())
}

fn field<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N]> {
    bytes
        .get(offset..offset + N)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| corrupt("truncated record field"))
}

fn corrupt(reason: &'static str) -> Error {
    Error::corruption("coordinator journal", reason)
}

fn crc(bytes: &[u8]) -> u32 {
    !extend_crc32c(extend_crc32c(u32::MAX, &bytes[..12]), &bytes[16..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepare() -> CoordinatorRecord {
        let id = DatabaseId::from_bytes([3; 16]);
        let first = CoordinatorParticipant {
            family_id: ColumnFamilyId::DEFAULT,
            database_id: id,
            wal_number: 1,
            offset: 64,
            length: 160,
            operations: 1,
            sequence_start: SequenceNumber::FIRST,
            sequence_end: SequenceNumber::FIRST,
            digest: [4; 32],
        };
        CoordinatorRecord {
            catalog_id: id,
            index: 1,
            transaction_id: [1; 16],
            payload: CoordinatorPayload::Prepare(vec![
                first,
                CoordinatorParticipant {
                    family_id: ColumnFamilyId::new(1),
                    database_id: DatabaseId::from_bytes([2; 16]),
                    ..first
                },
            ]),
        }
    }

    #[test]
    fn decision_binds_exact_manifest_and_index() -> Result<()> {
        let record = prepare();
        let bytes = record.encode(2)?;
        assert_eq!(
            CoordinatorRecord::decode(&bytes, record.catalog_id, 2)?,
            record
        );
        let decision = CoordinatorRecord {
            index: 2,
            payload: CoordinatorPayload::Commit(Sha256::digest(&bytes)),
            ..record
        };
        decision.verify_decision(&bytes, 2)?;
        let encoded = decision.encode(2)?;
        assert_eq!(
            CoordinatorRecord::decode(&encoded, decision.catalog_id, 2)?,
            decision
        );
        let invalid = CoordinatorRecord {
            index: 3,
            ..decision.clone()
        };
        assert!(invalid.verify_decision(&bytes, 2).is_err());
        let invalid = CoordinatorRecord {
            transaction_id: [2; 16],
            ..decision.clone()
        };
        assert!(invalid.verify_decision(&bytes, 2).is_err());
        let mut changed = prepare();
        changed.index = 9;
        assert!(decision.verify_decision(&changed.encode(2)?, 2).is_err());
        Ok(())
    }

    #[test]
    fn rejects_truncation_corruption_and_excess_participants() -> Result<()> {
        let mut record = prepare();
        let bytes = record.encode(2)?;
        for end in 0..bytes.len() {
            assert!(CoordinatorRecord::decode(&bytes[..end], record.catalog_id, 2).is_err());
        }
        assert!(CoordinatorRecord::decode(&bytes, record.catalog_id, 1).is_err());
        assert!(CoordinatorRecord::decode(&bytes, DatabaseId::random(), 2).is_err());
        let mut damaged = bytes;
        damaged[HEADER + 64] ^= 1;
        assert!(CoordinatorRecord::decode(&damaged, record.catalog_id, 2).is_err());
        if let CoordinatorPayload::Prepare(entries) = &mut record.payload {
            entries[1] = entries[0];
        }
        assert!(record.encode(2).is_err());
        Ok(())
    }

    #[test]
    fn manifest_validates_real_prepared_bytes() -> Result<()> {
        use forgedb_core::WriteBatch;

        let record = prepare();
        let mut batch = WriteBatch::new();
        batch.put(b"key", b"value")?;
        let limits = Limits::default();
        let frame = PreparedWalCodec::encode_frame(
            PreparedWalIdentity {
                transaction_id: record.transaction_id,
                database_id: record.catalog_id,
                family_id: ColumnFamilyId::DEFAULT,
                wal_number: 1,
            },
            SequenceNumber::FIRST,
            &batch,
            &limits,
        )?;
        let participant = CoordinatorParticipant {
            family_id: ColumnFamilyId::DEFAULT,
            database_id: record.catalog_id,
            wal_number: 1,
            offset: 64,
            length: frame.bytes.len() as u32,
            operations: 1,
            sequence_start: SequenceNumber::FIRST,
            sequence_end: SequenceNumber::FIRST,
            digest: frame.digest,
        };
        participant.decode_prepared(record.transaction_id, &frame.bytes, &limits)?;
        let wrong = CoordinatorParticipant {
            wal_number: 2,
            ..participant
        };
        assert!(
            wrong
                .decode_prepared(record.transaction_id, &frame.bytes, &limits)
                .is_err()
        );
        Ok(())
    }
}
