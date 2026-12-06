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

/// Extends an unfinalized CRC32C state (initially u32::MAX).
pub fn extend_crc32c(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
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
    fn known_vector_and_chunking() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        assert_eq!(
            !extend_crc32c(extend_crc32c(u32::MAX, b"1234"), b"56789"),
            0xe306_9283
        );
        assert_eq!(crc32c(b""), 0);
    }
}
