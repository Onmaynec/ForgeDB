//! Draft WAL V2 prepared-participant envelope.
//!
//! This codec intentionally does not append or replay records. Only coordinator
//! recovery may authorize the installation of a prepared batch.

use forgedb_core::{
    ColumnFamilyId, DatabaseId, Error, Limits, Result, SequenceNumber, Sha256, WriteBatch,
    extend_crc32c,
};

use crate::{WAL_FRAME_HEADER_SIZE, WalBatch, WalCodec};

/// Fixed size of a prepared participant envelope, excluding its nested batch.
pub const PREPARED_WAL_HEADER_SIZE: usize = 112;
const MAGIC: &[u8; 4] = b"FWP2";
const VERSION: u16 = 2;

/// Identity of a single participant in a catalog-scoped transaction.
///
/// The nested batch uses the participant's local default family. The catalog
/// family ID below is separate from that local key namespace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreparedWalIdentity {
    pub transaction_id: [u8; 16],
    pub database_id: DatabaseId,
    pub family_id: ColumnFamilyId,
    pub wal_number: u64,
}

impl PreparedWalIdentity {
    fn validate(self) -> Result<()> {
        if self.transaction_id == [0; 16] || self.wal_number == 0 {
            return Err(Error::invalid_argument(
                "prepared_identity",
                "transaction ID and WAL generation must be nonzero",
            ));
        }
        Ok(())
    }
}

/// Encoded envelope and the digest to bind in the coordinator PREPARE record.
#[derive(Clone, Debug)]
pub struct PreparedWalFrame {
    pub bytes: Vec<u8>,
    pub digest: [u8; 32],
}

/// Decoded participant data. Decoding is not a commit decision.
#[derive(Clone, Debug)]
pub struct PreparedWalBatch {
    pub identity: PreparedWalIdentity,
    pub sequence_end: SequenceNumber,
    pub digest: [u8; 32],
    pub batch: WalBatch,
}

/// Candidate WAL V2 record codec; not enabled by ordinary WAL readers/writers.
#[derive(Clone, Copy, Debug, Default)]
pub struct PreparedWalCodec;

impl PreparedWalCodec {
    /// Encode a prepared participant without writing to a WAL.
    pub fn encode_frame(
        identity: PreparedWalIdentity,
        sequence_start: SequenceNumber,
        batch: &WriteBatch,
        limits: &Limits,
    ) -> Result<PreparedWalFrame> {
        identity.validate()?;
        batch.validate_against(limits)?;
        let sequence_end = sequence_start.inclusive_end(batch.len())?;
        let total = PREPARED_WAL_HEADER_SIZE
            .checked_add(WAL_FRAME_HEADER_SIZE)
            .and_then(|size| size.checked_add(batch.encoded_size()))
            .ok_or_else(|| corrupt("frame length overflow"))?;
        let total_u32 = u32::try_from(total).map_err(|_| Error::ResourceLimit {
            resource: "prepared_wal_frame_length",
            limit: u64::from(u32::MAX),
            observed: u64::try_from(total).unwrap_or(u64::MAX),
        })?;
        let nested = WalCodec::encode_frame(sequence_start, batch, limits)?;
        let nested_len = u32::try_from(nested.len()).map_err(|_| corrupt("batch length overflow"))?;
        let mut bytes = Vec::with_capacity(total);
        bytes.resize(PREPARED_WAL_HEADER_SIZE, 0);
        bytes[..4].copy_from_slice(MAGIC);
        bytes[4..6].copy_from_slice(&VERSION.to_le_bytes());
        bytes[6..8].copy_from_slice(&(PREPARED_WAL_HEADER_SIZE as u16).to_le_bytes());
        bytes[8..12].copy_from_slice(&total_u32.to_le_bytes());
        bytes[16..32].copy_from_slice(&identity.transaction_id);
        bytes[32..48].copy_from_slice(identity.database_id.as_bytes());
        bytes[48..52].copy_from_slice(&identity.family_id.get().to_le_bytes());
        bytes[56..64].copy_from_slice(&identity.wal_number.to_le_bytes());
        bytes[64..72].copy_from_slice(&sequence_end.get().to_le_bytes());
        bytes[72..76].copy_from_slice(&nested_len.to_le_bytes());
        bytes.extend_from_slice(&nested);
        let digest = frame_digest(&bytes);
        bytes[80..112].copy_from_slice(&digest);
        let checksum = frame_crc(&bytes);
        bytes[12..16].copy_from_slice(&checksum.to_le_bytes());
        Ok(PreparedWalFrame { bytes, digest })
    }

    /// Decode exactly one complete envelope against coordinator expectations.
    /// No participant data is returned before all bound, identity and checksum
    /// checks succeed; the caller must still validate the durable COMMIT.
    pub fn decode_frame(
        frame: &[u8],
        expected: PreparedWalIdentity,
        expected_digest: [u8; 32],
        limits: &Limits,
    ) -> Result<PreparedWalBatch> {
        expected.validate()?;
        limits.validate()?;
        let (header, nested) = frame
            .split_first_chunk::<PREPARED_WAL_HEADER_SIZE>()
            .ok_or_else(|| corrupt("truncated envelope"))?;
        if &header[..4] != MAGIC {
            return Err(corrupt("invalid magic"));
        }
        let version = u16::from_le_bytes(field(header, 4)?);
        if version != VERSION {
            return Err(Error::UnsupportedFormat {
                component: "prepared WAL",
                found: u32::from(version),
                minimum_supported: u32::from(VERSION),
                maximum_supported: u32::from(VERSION),
            });
        }
        if usize::from(u16::from_le_bytes(field(header, 6)?)) != PREPARED_WAL_HEADER_SIZE
            || header[52..56] != [0; 4]
            || header[76..80] != [0; 4]
        {
            return Err(corrupt("invalid header length or reserved fields"));
        }
        let declared = u32::from_le_bytes(field(header, 8)?) as usize;
        let nested_len = u32::from_le_bytes(field(header, 72)?) as usize;
        if declared != frame.len() || nested_len != nested.len() {
            return Err(corrupt("frame length mismatch"));
        }
        let payload_len = nested
            .len()
            .checked_sub(WAL_FRAME_HEADER_SIZE)
            .ok_or_else(|| corrupt("truncated nested batch"))?;
        if payload_len > limits.max_batch_size {
            return Err(Error::ResourceLimit {
                resource: "prepared_wal_payload",
                limit: limits.max_batch_size as u64,
                observed: payload_len as u64,
            });
        }
        let identity = PreparedWalIdentity {
            transaction_id: field(header, 16)?,
            database_id: DatabaseId::from_bytes(field(header, 32)?),
            family_id: ColumnFamilyId::new(u32::from_le_bytes(field(header, 48)?)),
            wal_number: u64::from_le_bytes(field(header, 56)?),
        };
        if identity != expected {
            return Err(corrupt("participant identity mismatch"));
        }
        if frame_crc(frame) != u32::from_le_bytes(field(header, 12)?) {
            return Err(corrupt("CRC32C mismatch"));
        }
        let digest: [u8; 32] = field(header, 80)?;
        if digest != expected_digest || digest != frame_digest(frame) {
            return Err(corrupt("participant digest mismatch"));
        }
        let sequence_end = SequenceNumber::new(u64::from_le_bytes(field(header, 64)?))
            .map_err(|_| corrupt("invalid sequence end"))?;
        let batch = WalCodec::decode_frame(nested, limits)?;
        if batch.sequence_start.inclusive_end(batch.batch.len())? != sequence_end {
            return Err(corrupt("sequence interval mismatch"));
        }
        Ok(PreparedWalBatch {
            identity,
            sequence_end,
            digest,
            batch,
        })
    }
}

fn corrupt(reason: &'static str) -> Error {
    Error::corruption("prepared WAL", reason)
}

fn field<const N: usize>(header: &[u8], offset: usize) -> Result<[u8; N]> {
    header
        .get(offset..offset + N)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| corrupt("truncated header field"))
}

// Both the identity and nested frame are bound to the coordinator digest.
// Exclude only the CRC and digest storage fields from the SHA-256 calculation.
fn frame_digest(frame: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(&frame[..12]);
    hash.update(&frame[16..80]);
    hash.update(&frame[PREPARED_WAL_HEADER_SIZE..]);
    hash.finish()
}

fn frame_crc(frame: &[u8]) -> u32 {
    !extend_crc32c(extend_crc32c(u32::MAX, &frame[..12]), &frame[16..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> PreparedWalIdentity {
        PreparedWalIdentity {
            transaction_id: [7; 16],
            database_id: DatabaseId::from_bytes([9; 16]),
            family_id: ColumnFamilyId::new(4),
            wal_number: 12,
        }
    }

    fn example() -> Result<PreparedWalFrame> {
        let mut batch = WriteBatch::new();
        batch.put(b"key", b"value")?;
        batch.delete(b"key")?;
        PreparedWalCodec::encode_frame(
            identity(),
            SequenceNumber::new(5)?,
            &batch,
            &Limits::default(),
        )
    }

    #[test]
    fn round_trip_is_not_a_v1_write_batch() -> Result<()> {
        let frame = example()?;
        let decoded = PreparedWalCodec::decode_frame(
            &frame.bytes,
            identity(),
            frame.digest,
            &Limits::default(),
        )?;
        assert_eq!(decoded.identity, identity());
        assert_eq!(decoded.sequence_end, SequenceNumber::new(6)?);
        assert_eq!(decoded.batch.sequence_start, SequenceNumber::new(5)?);
        assert_eq!(decoded.batch.batch.len(), 2);
        assert_eq!(decoded.digest, frame.digest);
        assert!(WalCodec::decode_frame(&frame.bytes, &Limits::default()).is_err());
        Ok(())
    }

    #[test]
    fn every_truncated_prefix_and_extra_byte_are_rejected() -> Result<()> {
        let frame = example()?;
        for length in 0..frame.bytes.len() {
            assert!(
                PreparedWalCodec::decode_frame(
                    &frame.bytes[..length],
                    identity(),
                    frame.digest,
                    &Limits::default(),
                )
                .is_err()
            );
        }
        let mut trailing = frame.bytes;
        trailing.push(0);
        assert!(
            PreparedWalCodec::decode_frame(
                &trailing,
                identity(),
                frame.digest,
                &Limits::default(),
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn rejects_wrong_identity_and_coordinator_digest() -> Result<()> {
        let frame = example()?;
        let limits = Limits::default();
        let expected = identity();
        for wrong in [
            PreparedWalIdentity {
                transaction_id: [1; 16],
                ..expected
            },
            PreparedWalIdentity {
                database_id: DatabaseId::from_bytes([1; 16]),
                ..expected
            },
            PreparedWalIdentity {
                family_id: ColumnFamilyId::new(5),
                ..expected
            },
            PreparedWalIdentity {
                wal_number: 13,
                ..expected
            },
        ] {
            assert!(
                PreparedWalCodec::decode_frame(&frame.bytes, wrong, frame.digest, &limits).is_err()
            );
        }
        assert!(
            PreparedWalCodec::decode_frame(&frame.bytes, expected, [0; 32], &limits).is_err()
        );
        Ok(())
    }

    #[test]
    fn rechecks_digest_even_if_outer_crc_is_repaired() -> Result<()> {
        let frame = example()?;
        let mut bytes = frame.bytes;
        bytes[PREPARED_WAL_HEADER_SIZE + WAL_FRAME_HEADER_SIZE] ^= 1;
        let crc = frame_crc(&bytes);
        bytes[12..16].copy_from_slice(&crc.to_le_bytes());
        assert!(
            PreparedWalCodec::decode_frame(
                &bytes,
                identity(),
                frame.digest,
                &Limits::default(),
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn rejects_inconsistent_sequence_interval_with_valid_checksums() -> Result<()> {
        let frame = example()?;
        let mut bytes = frame.bytes;
        bytes[64..72].copy_from_slice(&7u64.to_le_bytes());
        let digest = frame_digest(&bytes);
        bytes[80..112].copy_from_slice(&digest);
        let crc = frame_crc(&bytes);
        bytes[12..16].copy_from_slice(&crc.to_le_bytes());
        assert!(
            PreparedWalCodec::decode_frame(&bytes, identity(), digest, &Limits::default()).is_err()
        );
        Ok(())
    }

    #[test]
    fn rejects_unknown_version_overflow_and_small_limits() -> Result<()> {
        let frame = example()?;
        let mut bytes = frame.bytes.clone();
        bytes[4..6].copy_from_slice(&3u16.to_le_bytes());
        assert!(matches!(
            PreparedWalCodec::decode_frame(
                &bytes,
                identity(),
                frame.digest,
                &Limits::default(),
            ),
            Err(Error::UnsupportedFormat { .. })
        ));
        let limits = Limits::new(1, 1, 8, 1)?;
        assert!(
            PreparedWalCodec::decode_frame(&frame.bytes, identity(), frame.digest, &limits)
                .is_err()
        );
        let mut batch = WriteBatch::new();
        batch.put(b"a", b"b")?;
        batch.delete(b"a")?;
        assert!(
            PreparedWalCodec::encode_frame(
                identity(),
                SequenceNumber::new(u64::MAX)?,
                &batch,
                &Limits::default(),
            )
            .is_err()
        );
        Ok(())
    }
}
