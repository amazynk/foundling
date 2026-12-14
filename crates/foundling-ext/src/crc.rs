//! The two checksums ext4 uses: CRC32C (Castagnoli) for `metadata_csum`
//! and the journal, and CRC16 (ANSI) for the older `uninit_bg` group
//! descriptor checksums.
//!
//! ext4 and jbd2 use the *raw* CRC32C: no inversion before or after, with
//! the seed passed in. Starting from `!0` and feeding the UUID gives the
//! per-volume seed.

const fn crc32c_table() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut i = 0;
    while i < 256 {
        let mut s = 1;
        while s < 8 {
            let prev = t[s - 1][i];
            t[s][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            s += 1;
        }
        i += 1;
    }
    t
}

static CRC32C: [[u32; 256]; 8] = crc32c_table();

/// Raw CRC32C of `data`, continuing from `crc` (ext4's `ext4_chksum`).
pub fn crc32c(mut crc: u32, data: &[u8]) -> u32 {
    let (chunks, rest) = data.as_chunks::<8>();
    for c in chunks {
        let lo = crc ^ u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        crc = CRC32C[7][(lo & 0xFF) as usize]
            ^ CRC32C[6][((lo >> 8) & 0xFF) as usize]
            ^ CRC32C[5][((lo >> 16) & 0xFF) as usize]
            ^ CRC32C[4][(lo >> 24) as usize]
            ^ CRC32C[3][c[4] as usize]
            ^ CRC32C[2][c[5] as usize]
            ^ CRC32C[1][c[6] as usize]
            ^ CRC32C[0][c[7] as usize];
    }
    for &b in rest {
        crc = (crc >> 8) ^ CRC32C[0][((crc ^ u32::from(b)) & 0xFF) as usize];
    }
    crc
}

/// Raw CRC32C of `len` zero bytes, continuing from `crc`. Used to check
/// many seeds against one block at once: the raw CRC is linear, so
/// `crc32c(s, d) == crc32c_zeros(s, d.len()) ^ crc32c(0, d)`.
pub fn crc32c_zeros(mut crc: u32, len: usize) -> u32 {
    const Z: [u8; 256] = [0; 256];
    let mut left = len;
    while left > 0 {
        let n = left.min(Z.len());
        crc = crc32c(crc, &Z[..n]);
        left -= n;
    }
    crc
}

const fn crc16_table() -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u16;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xA001 } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC16: [u16; 256] = crc16_table();

/// CRC16 (ANSI, reflected 0x8005) continuing from `crc`, as e2fsprogs'
/// `ext2fs_crc16`.
pub fn crc16(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc = (crc >> 8) ^ CRC16[((crc ^ u16::from(b)) & 0xFF) as usize];
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_check_value() {
        // The standard check value is for the inverted form.
        assert_eq!(!crc32c(!0, b"123456789"), 0xE306_9283);
    }

    #[test]
    fn crc32c_is_linear_in_the_seed() {
        let d: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        for seed in [0u32, 1, 0xDEAD_BEEF, !0] {
            assert_eq!(crc32c(seed, &d), crc32c_zeros(seed, d.len()) ^ crc32c(0, &d));
        }
    }

    #[test]
    fn crc16_check_value() {
        // CRC-16/ARC.
        assert_eq!(crc16(0, b"123456789"), 0xBB3D);
    }
}
