//! The checksums the decoders need that `crc32fast` doesn't give: xz's
//! CRC-64 (ECMA-182 polynomial, bit-reflected, as the `.xz` specification
//! gives it) and bzip2's CRC-32 (the same polynomial as zlib's, but most
//! significant bit first and not reflected).

/// The table for xz's CRC-64.
const CRC64_TABLE: [u64; 256] = {
    const POLY: u64 = 0xC96C_5795_D787_0F42;
    let mut t = [0u64; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u64;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

/// xz's CRC-64, updated piece by piece.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Crc64(u64);

impl Default for Crc64 {
    fn default() -> Self {
        Self(!0)
    }
}

impl Crc64 {
    pub(crate) fn update(&mut self, data: &[u8]) {
        let mut c = self.0;
        for &b in data {
            c = CRC64_TABLE[((c ^ u64::from(b)) & 0xFF) as usize] ^ (c >> 8);
        }
        self.0 = c;
    }
    pub(crate) fn finish(self) -> u64 {
        !self.0
    }
}

/// The table for bzip2's CRC.
const BZ_TABLE: [u32; 256] = {
    const POLY: u32 = 0x04C1_1DB7;
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ POLY } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

/// bzip2's block CRC, updated piece by piece.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BzCrc(u32);

impl Default for BzCrc {
    fn default() -> Self {
        Self(!0)
    }
}

impl BzCrc {
    #[inline]
    pub(crate) fn byte(&mut self, b: u8) {
        self.0 = (self.0 << 8) ^ BZ_TABLE[((self.0 >> 24) ^ u32::from(b)) as usize];
    }
    #[cfg(test)]
    pub(crate) fn update(&mut self, data: &[u8]) {
        for &b in data {
            self.byte(b);
        }
    }
    pub(crate) fn finish(self) -> u32 {
        !self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_values() {
        // The standard check value: the CRC of "123456789".
        let mut c = Crc64::default();
        c.update(b"1234");
        c.update(b"56789");
        assert_eq!(c.finish(), 0x995D_C9BB_DF19_39FA);
        let mut b = BzCrc::default();
        b.update(b"123456789");
        // CRC-32/BZIP2.
        assert_eq!(b.finish(), 0xFC89_1918);
    }
}
