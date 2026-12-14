//! CRC-32C, as XFS uses it for version 5 metadata: computed over the
//! structure with its CRC field zeroed, stored little-endian.

const fn table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static TABLE: [u32; 256] = table();

/// Standard CRC-32C.
pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc = TABLE[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

/// Whether the little-endian CRC at `at` in `b` matches `b` (with the CRC
/// field read as zeros). `None` if `b` is too short.
pub fn verify(b: &[u8], at: usize) -> Option<bool> {
    let stored = b.get(at..at.checked_add(4)?)?;
    let stored = u32::from_le_bytes([stored[0], stored[1], stored[2], stored[3]]);
    let mut crc = !0u32;
    for (i, &x) in b.iter().enumerate() {
        let x = if (at..at + 4).contains(&i) { 0 } else { x };
        crc = TABLE[((crc ^ u32::from(x)) & 0xff) as usize] ^ (crc >> 8);
    }
    Some(!crc == stored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_value() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        let mut b = b"abcd\0\0\0\0efgh".to_vec();
        let c = {
            let mut z = b.clone();
            z[4..8].fill(0);
            crc32c(&z)
        };
        b[4..8].copy_from_slice(&c.to_le_bytes());
        assert_eq!(verify(&b, 4), Some(true));
        b[0] ^= 1;
        assert_eq!(verify(&b, 4), Some(false));
    }
}
