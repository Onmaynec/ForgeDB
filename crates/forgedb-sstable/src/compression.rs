//! SSTable V2 data-block codec. Metadata blocks remain raw.
//! A small, fixed decoded-size ceiling makes expansion bounded independent of
//! the advertised length, disk size, caller options or compression ratio.
use forgedb_core::{Error, Result};

pub(crate) const MAX_RLE_DECODED_BYTES: usize = 64 * 1024;

/// u32 decoded length, followed by (nonzero u8 run length, byte) pairs.
/// Return None unless encoding is strictly smaller (including prefix).
pub(crate) fn encode_rle(payload: &[u8]) -> Option<Vec<u8>> {
    if payload.is_empty() || payload.len() > MAX_RLE_DECODED_BYTES {
        return None;
    }
    let mut encoded = Vec::with_capacity(payload.len().min(1024));
    encoded.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    let mut offset = 0;
    while offset < payload.len() {
        let byte = payload[offset];
        let count = payload[offset..]
            .iter()
            .take(255)
            .take_while(|&&v| v == byte)
            .count();
        if encoded.len().saturating_add(2) >= payload.len() {
            return None;
        }
        encoded.extend_from_slice(&[count as u8, byte]);
        offset += count;
    }
    Some(encoded)
}

pub(crate) fn decode_rle(payload: &[u8], component: &'static str) -> Result<Vec<u8>> {
    let declared = payload
        .get(..4)
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .map(u32::from_le_bytes)
        .ok_or_else(|| Error::corruption(component, "truncated RLE length"))?
        as usize;
    if declared == 0 {
        return Err(Error::corruption(component, "zero decoded length"));
    }
    if declared > MAX_RLE_DECODED_BYTES {
        return Err(Error::ResourceLimit {
            resource: "sstable_rle_decoded_bytes",
            limit: MAX_RLE_DECODED_BYTES as u64,
            observed: declared as u64,
        });
    }
    let runs = &payload[4..];
    if runs.is_empty() || runs.len() % 2 != 0 || payload.len() >= declared {
        return Err(Error::corruption(
            component,
            "invalid RLE framing or non-beneficial encoding",
        ));
    }
    // Prove the full run sum and every nonzero count before allocation.
    let mut actual = 0usize;
    for run in runs.chunks_exact(2) {
        if run[0] == 0 {
            return Err(Error::corruption(component, "zero RLE run"));
        }
        actual = actual
            .checked_add(run[0] as usize)
            .filter(|&n| n <= declared)
            .ok_or_else(|| Error::corruption(component, "RLE length overflow"))?;
    }
    if actual != declared {
        return Err(Error::corruption(component, "RLE decoded length mismatch"));
    }
    let mut bytes = Vec::with_capacity(declared);
    for run in runs.chunks_exact(2) {
        bytes.resize(bytes.len() + run[0] as usize, run[1]);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_codec_roundtrips_and_rejects_malformed_runs() -> Result<()> {
        let data = vec![b'x'; MAX_RLE_DECODED_BYTES];
        let encoded =
            encode_rle(&data).ok_or_else(|| Error::corruption("test", "expected compression"))?;
        assert_eq!(decode_rle(&encoded, "test")?, data);
        assert!(encode_rle(&vec![0; MAX_RLE_DECODED_BYTES + 1]).is_none());
        assert!(encode_rle(&(0..=255).collect::<Vec<_>>()).is_none());
        for mutation in [
            vec![0; 4],
            vec![255; 4],
            vec![100, 0, 0, 0, 0, 1],
            vec![100, 0, 0, 0, 101, 1],
            vec![100, 0, 0, 0, 1, 1],
            vec![100, 0, 0, 0, 100],
        ] {
            assert!(decode_rle(&mutation, "test").is_err());
        }
        Ok(())
    }
}
