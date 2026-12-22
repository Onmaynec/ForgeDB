//! Bounded, versioned range tombstone payload and MVCC coverage rules.
//!
//! This payload is not written into production WAL/SST files yet. Those
//! containers must explicitly fence their versions before using this codec.

use crate::{ColumnFamilyId, Error, Limits, Result, SequenceNumber, extend_crc32c};

const MAGIC: &[u8; 4] = b"FRT1";
const VERSION: u16 = 1;
const HEADER: usize = 28;
const ENTRY_HEADER: usize = 16;
const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;

/// An interval is half-open, [start, end), at a single MVCC sequence.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct RangeTombstone {
    start: Vec<u8>,
    end: Vec<u8>,
    sequence: SequenceNumber,
}

impl RangeTombstone {
    pub fn new(
        start: Vec<u8>,
        end: Vec<u8>,
        sequence: SequenceNumber,
        limits: &Limits,
    ) -> Result<Self> {
        limits.validate_key(&start)?;
        limits.validate_key(&end)?;
        if start >= end {
            return Err(Error::invalid_argument(
                "range_tombstone",
                "range must have strictly ordered bounds",
            ));
        }
        Ok(Self {
            start,
            end,
            sequence,
        })
    }

    pub fn start(&self) -> &[u8] {
        &self.start
    }

    pub fn end(&self) -> &[u8] {
        &self.end
    }

    pub const fn sequence(&self) -> SequenceNumber {
        self.sequence
    }

    pub fn covers(&self, key: &[u8]) -> bool {
        self.start() <= key && key < self.end()
    }

    pub fn overlaps(&self, start: &[u8], end: &[u8]) -> bool {
        start < end && self.start() < end && start < self.end()
    }
}

/// A canonical collection of intervals from one family. The bounded
/// reference lookup is deliberately independent of point-key Bloom filters.
/// Production SSTs will need an indexed covering-start lookup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RangeTombstoneBlock {
    family: ColumnFamilyId,
    entries: Vec<RangeTombstone>,
}

impl RangeTombstoneBlock {
    pub fn new(
        family: ColumnFamilyId,
        mut entries: Vec<RangeTombstone>,
        limits: &Limits,
    ) -> Result<Self> {
        check_limit(
            "range_tombstone_count",
            entries.len(),
            limits.max_batch_operations.min(MAX_ENTRIES),
        )?;
        entries.sort_unstable();
        let block = Self { family, entries };
        block.encoded_size(limits)?;
        Ok(block)
    }

    pub const fn family(&self) -> ColumnFamilyId {
        self.family
    }

    pub fn entries(&self) -> &[RangeTombstone] {
        &self.entries
    }

    /// The newest covering deletion visible at the requested snapshot.
    pub fn covering_sequence(
        &self,
        key: &[u8],
        snapshot: SequenceNumber,
    ) -> Option<SequenceNumber> {
        self.entries
            .iter()
            .take_while(|entry| entry.start() <= key)
            .filter(|entry| entry.sequence <= snapshot && entry.covers(key))
            .map(RangeTombstone::sequence)
            .max()
    }

    pub fn hides_point(
        &self,
        key: &[u8],
        point_sequence: SequenceNumber,
        snapshot: SequenceNumber,
    ) -> bool {
        self.covering_sequence(key, snapshot)
            .is_some_and(|deletion| deletion >= point_sequence)
    }

    /// Detect an overlapping interval newer than a serializable snapshot.
    pub fn has_newer_overlap(&self, start: &[u8], end: &[u8], snapshot: SequenceNumber) -> bool {
        self.entries
            .iter()
            .take_while(|entry| entry.start() < end)
            .any(|entry| entry.sequence > snapshot && entry.overlaps(start, end))
    }

    fn encoded_size(&self, limits: &Limits) -> Result<usize> {
        check_limit(
            "range_tombstone_count",
            self.entries.len(),
            limits.max_batch_operations.min(MAX_ENTRIES),
        )?;
        let mut bytes = HEADER;
        let mut previous = None;
        for entry in &self.entries {
            limits.validate_key(entry.start())?;
            limits.validate_key(entry.end())?;
            if entry.start >= entry.end || previous.is_some_and(|prior| prior >= entry) {
                return Err(corrupt("noncanonical interval ordering or invalid bounds"));
            }
            previous = Some(entry);
            bytes = bytes
                .saturating_add(ENTRY_HEADER)
                .saturating_add(entry.start.len())
                .saturating_add(entry.end.len());
        }
        check_limit(
            "range_tombstone_bytes",
            bytes,
            limits.max_batch_size.min(MAX_BYTES),
        )?;
        Ok(bytes)
    }

    /// LE header and entries, with CRC32C over all bytes except the CRC field.
    pub fn encode(&self, limits: &Limits) -> Result<Vec<u8>> {
        let size = self.encoded_size(limits)?;
        let mut bytes = Vec::with_capacity(size);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&[0; 2]);
        bytes.extend_from_slice(&(size as u32).to_le_bytes());
        bytes.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&self.family.get().to_le_bytes());
        bytes.extend_from_slice(&[0; 8]);
        for entry in &self.entries {
            bytes.extend_from_slice(&entry.sequence.get().to_le_bytes());
            bytes.extend_from_slice(&(entry.start.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&(entry.end.len() as u32).to_le_bytes());
            bytes.extend_from_slice(entry.start());
            bytes.extend_from_slice(entry.end());
        }
        let crc = checksum(&bytes);
        bytes[20..24].copy_from_slice(&crc.to_le_bytes());
        Ok(bytes)
    }

    /// Validate identity, version, lengths, checksum and canonical order
    /// before returning any intervals. Never interpret this as a point batch.
    pub fn decode(bytes: &[u8], expected_family: ColumnFamilyId, limits: &Limits) -> Result<Self> {
        check_limit(
            "range_tombstone_bytes",
            bytes.len(),
            limits.max_batch_size.min(MAX_BYTES),
        )?;
        let (header, mut payload) = bytes
            .split_first_chunk::<HEADER>()
            .ok_or_else(|| corrupt("short interval header"))?;
        if &header[..4] != MAGIC {
            return Err(corrupt("invalid interval magic"));
        }
        let version = u16::from_le_bytes(field(header, 4)?);
        if version != VERSION {
            return Err(Error::UnsupportedFormat {
                component: "range tombstone block",
                found: u32::from(version),
                minimum_supported: u32::from(VERSION),
                maximum_supported: u32::from(VERSION),
            });
        }
        let count = u32::from_le_bytes(field(header, 12)?) as usize;
        check_limit(
            "range_tombstone_count",
            count,
            limits.max_batch_operations.min(MAX_ENTRIES),
        )?;
        if header[6..8] != [0; 2]
            || header[24..28] != [0; 4]
            || u32::from_le_bytes(field(header, 8)?) as usize != bytes.len()
            || u32::from_le_bytes(field(header, 16)?) != expected_family.get()
            || count > payload.len() / (ENTRY_HEADER + 2)
            || checksum(bytes) != u32::from_le_bytes(field(header, 20)?)
        {
            return Err(corrupt(
                "invalid interval header, identity, count or checksum",
            ));
        }
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let (entry, rest) = payload
                .split_first_chunk::<ENTRY_HEADER>()
                .ok_or_else(|| corrupt("truncated interval entry"))?;
            let sequence = SequenceNumber::new(u64::from_le_bytes(field(entry, 0)?))?;
            let first = u32::from_le_bytes(field(entry, 8)?) as usize;
            let second = u32::from_le_bytes(field(entry, 12)?) as usize;
            let (start, rest) = rest
                .split_at_checked(first)
                .ok_or_else(|| corrupt("truncated start bound"))?;
            let (end, rest) = rest
                .split_at_checked(second)
                .ok_or_else(|| corrupt("truncated end bound"))?;
            // Check borrowed slices before allocating them.
            limits.validate_key(start)?;
            limits.validate_key(end)?;
            let tombstone = RangeTombstone::new(start.to_vec(), end.to_vec(), sequence, limits)?;
            if entries.last().is_some_and(|prior| prior >= &tombstone) {
                return Err(corrupt("interval ordering is not canonical"));
            }
            entries.push(tombstone);
            payload = rest;
        }
        if !payload.is_empty() {
            return Err(corrupt("trailing interval bytes"));
        }
        Ok(Self {
            family: expected_family,
            entries,
        })
    }
}

fn field<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N]> {
    bytes
        .get(offset..offset + N)
        .and_then(|value| value.try_into().ok())
        .ok_or_else(|| corrupt("truncated interval field"))
}

fn corrupt(reason: &'static str) -> Error {
    Error::corruption("range tombstone block", reason)
}

fn checksum(bytes: &[u8]) -> u32 {
    !extend_crc32c(extend_crc32c(u32::MAX, &bytes[..20]), &bytes[24..])
}

fn check_limit(resource: &'static str, observed: usize, limit: usize) -> Result<()> {
    if observed > limit {
        return Err(Error::ResourceLimit {
            resource,
            limit: limit as u64,
            observed: observed as u64,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interval(start: u8, end: u8, sequence: u64) -> Result<RangeTombstone> {
        RangeTombstone::new(
            vec![start],
            vec![end],
            SequenceNumber::new(sequence)?,
            &Limits::default(),
        )
    }

    #[test]
    fn overlapping_nested_adjacent_intervals_match_reference_model() -> Result<()> {
        let family = ColumnFamilyId::new(3);
        let entries = vec![
            interval(1, 9, 4)?,
            interval(3, 5, 9)?,
            interval(9, 15, 7)?,
            interval(4, 12, 11)?,
        ];
        let limits = Limits::default();
        let block = RangeTombstoneBlock::new(family, entries.clone(), &limits)?;
        let bytes = block.encode(&limits)?;
        assert_eq!(RangeTombstoneBlock::decode(&bytes, family, &limits)?, block);
        for key in 0..=16 {
            for snapshot in 1..=13 {
                let horizon = SequenceNumber::new(snapshot)?;
                let expected = entries
                    .iter()
                    .filter(|entry| {
                        entry.start[0] <= key
                            && key < entry.end[0]
                            && entry.sequence.get() <= snapshot
                    })
                    .map(RangeTombstone::sequence)
                    .max();
                assert_eq!(block.covering_sequence(&[key], horizon), expected);
                for point in 1..=snapshot {
                    assert_eq!(
                        block.hides_point(&[key], SequenceNumber::new(point)?, horizon),
                        expected.is_some_and(|deletion| deletion.get() >= point),
                    );
                }
            }
        }
        assert!(block.has_newer_overlap(&[5], &[6], SequenceNumber::new(10)?));
        assert!(!block.has_newer_overlap(&[12], &[15], SequenceNumber::new(10)?));
        assert!(!block.has_newer_overlap(&[5], &[5], SequenceNumber::FIRST));
        Ok(())
    }

    #[test]
    fn corruption_limits_and_old_family_rejected() -> Result<()> {
        let limits = Limits::default();
        let family = ColumnFamilyId::DEFAULT;
        let block = RangeTombstoneBlock::new(family, vec![interval(1, 2, 1)?], &limits)?;
        let bytes = block.encode(&limits)?;
        for end in 0..bytes.len() {
            assert!(RangeTombstoneBlock::decode(&bytes[..end], family, &limits).is_err());
        }
        assert!(RangeTombstoneBlock::decode(&bytes, ColumnFamilyId::new(1), &limits).is_err());
        let mut bad = bytes.clone();
        bad[4] = 2;
        assert!(matches!(
            RangeTombstoneBlock::decode(&bad, family, &limits),
            Err(Error::UnsupportedFormat { .. })
        ));
        let mut bad = bytes;
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(RangeTombstoneBlock::decode(&bad, family, &limits).is_err());
        assert!(interval(2, 2, 1).is_err());
        assert!(interval(3, 2, 1).is_err());
        let duplicate = interval(1, 2, 1)?;
        assert!(
            RangeTombstoneBlock::new(family, vec![duplicate.clone(), duplicate], &limits).is_err()
        );
        let small = Limits {
            max_batch_size: HEADER,
            ..limits
        };
        assert!(block.encode(&small).is_err());
        Ok(())
    }
}
