//! CRC32C Castagnoli, shared by every persisted V1 codec.
const fn table() -> [u32; 256] {
    let mut result = [0; 256];
    let mut index = 0;
    while index < 256 {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ (0x82f6_3b78 & 0u32.wrapping_sub(crc & 1));
            bit += 1;
        }
        result[index] = crc;
        index += 1;
    }
    result
}
const TABLE: [u32; 256] = table();

// T[n] advances the byte contribution over another n zero bytes.
const fn slices() -> [[u32; 256]; 8] {
    let mut t = [TABLE; 8];
    let mut n = 1;
    while n < 8 {
        let mut b = 0;
        while b < 256 {
            let prev = t[n - 1][b];
            t[n][b] = (prev >> 8) ^ TABLE[(prev & 255) as usize];
            b += 1;
        }
        n += 1;
    }
    t
}
static SLICES: [[u32; 256]; 8] = slices();

/// Extends an unfinalized CRC32C state (initially u32::MAX).
pub fn extend_crc32c(mut crc: u32, bytes: &[u8]) -> u32 {
    let (blocks, tail) = bytes.as_chunks::<8>();
    for &[a, b, c, d, e, f, g, h] in blocks {
        let [a, b, c, d] = (crc ^ u32::from_le_bytes([a, b, c, d])).to_le_bytes();
        crc = SLICES[7][a as usize]
            ^ SLICES[6][b as usize]
            ^ SLICES[5][c as usize]
            ^ SLICES[4][d as usize]
            ^ SLICES[3][e as usize]
            ^ SLICES[2][f as usize]
            ^ SLICES[1][g as usize]
            ^ SLICES[0][h as usize];
    }
    for &byte in tail {
        crc = TABLE[((crc as u8) ^ byte) as usize] ^ (crc >> 8);
    }
    crc
}

/// Computes CRC32C Castagnoli with the standard initial/final XOR.
pub fn crc32c(bytes: &[u8]) -> u32 {
    !extend_crc32c(u32::MAX, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slicing_matches_bytewise_at_every_boundary() {
        let input: Vec<u8> = (0..523).map(|i| (i * 73 + 11) as u8).collect();
        for end in 0..=input.len() {
            let slow = input[..end].iter().fold(0x7538_2345u32, |state, &b| {
                TABLE[(state as u8 ^ b) as usize] ^ (state >> 8)
            });
            let middle = end / 3;
            assert_eq!(
                slow,
                extend_crc32c(
                    extend_crc32c(0x7538_2345, &input[..middle]),
                    &input[middle..end]
                )
            );
        }
    }

    #[test]
    fn known_vector_and_chunking() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        assert_eq!(
            !extend_crc32c(extend_crc32c(u32::MAX, b"1234"), b"56789"),
            0xe306_9283
        );
        assert_eq!(crc32c(b""), 0);
    }
}
