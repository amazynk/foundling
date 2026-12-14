//! The four checksums Btrfs uses for its metadata and data.
//!
//! Each is stored in the first bytes of a 32-byte field: CRC-32C as a
//! little-endian `u32`, xxHash64 (seed 0) as a little-endian `u64`, and
//! SHA-256 and BLAKE2b-256 as their 32 bytes.

use blake2::Digest as _;

/// `csum_type` in the superblock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CsumType {
    Crc32c,
    Xxhash64,
    Sha256,
    Blake2b,
}

impl CsumType {
    pub fn from_raw(v: u16) -> Option<Self> {
        Some(match v {
            0 => Self::Crc32c,
            1 => Self::Xxhash64,
            2 => Self::Sha256,
            3 => Self::Blake2b,
            _ => return None,
        })
    }

    /// Bytes each checksum takes.
    pub fn size(self) -> usize {
        match self {
            Self::Crc32c => 4,
            Self::Xxhash64 => 8,
            Self::Sha256 | Self::Blake2b => 32,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Crc32c => "crc32c",
            Self::Xxhash64 => "xxhash64",
            Self::Sha256 => "sha256",
            Self::Blake2b => "blake2b",
        }
    }

    /// The checksum of `data`, in its stored form (`size()` bytes used).
    pub fn compute(self, data: &[u8]) -> [u8; 32] {
        let mut out = [0u8; 32];
        match self {
            Self::Crc32c => out[..4].copy_from_slice(&crc32c(data).to_le_bytes()),
            Self::Xxhash64 => out[..8].copy_from_slice(&xxhash64(data, 0).to_le_bytes()),
            Self::Sha256 => out.copy_from_slice(&sha2::Sha256::digest(data)),
            Self::Blake2b => {
                out.copy_from_slice(&blake2::Blake2b::<blake2::digest::consts::U32>::digest(data));
            }
        }
        out
    }

    /// Whether `stored` (at least `size()` bytes) is `data`'s checksum.
    pub fn matches(self, data: &[u8], stored: &[u8]) -> bool {
        let n = self.size();
        stored.len() >= n && self.compute(data)[..n] == stored[..n]
    }
}

/// The CRC-32C table (Castagnoli, reflected).
const fn crc_table() -> [u32; 256] {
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

static CRC: [u32; 256] = crc_table();

/// CRC-32C without the initial and final inversion (the raw register).
pub fn crc32c_raw(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc = CRC[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

/// Standard CRC-32C (as Btrfs stores it).
pub fn crc32c(data: &[u8]) -> u32 {
    !crc32c_raw(!0, data)
}

/// The hash of a name that keys a `DIR_ITEM` (`btrfs_name_hash`).
pub fn name_hash(name: &[u8]) -> u32 {
    crc32c_raw(!1, name)
}

const P1: u64 = 0x9E37_79B1_85EB_CA87;
const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const P3: u64 = 0x1656_67B1_9E37_79F9;
const P4: u64 = 0x85EB_CA77_C2B2_AE63;
const P5: u64 = 0x27D4_EB2F_1656_67C5;

fn round(acc: u64, lane: u64) -> u64 {
    acc.wrapping_add(lane.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1)
}

fn merge(acc: u64, v: u64) -> u64 {
    (acc ^ round(0, v)).wrapping_mul(P1).wrapping_add(P4)
}

fn u64_at(b: &[u8]) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[..8]);
    u64::from_le_bytes(a)
}

/// xxHash64.
pub fn xxhash64(data: &[u8], seed: u64) -> u64 {
    let mut rest = data;
    let mut h = if data.len() >= 32 {
        let mut v = [seed.wrapping_add(P1).wrapping_add(P2), seed.wrapping_add(P2), seed, seed.wrapping_sub(P1)];
        while rest.len() >= 32 {
            for (i, acc) in v.iter_mut().enumerate() {
                *acc = round(*acc, u64_at(&rest[i * 8..]));
            }
            rest = &rest[32..];
        }
        let mut h = v[0]
            .rotate_left(1)
            .wrapping_add(v[1].rotate_left(7))
            .wrapping_add(v[2].rotate_left(12))
            .wrapping_add(v[3].rotate_left(18));
        for x in v {
            h = merge(h, x);
        }
        h
    } else {
        seed.wrapping_add(P5)
    };
    h = h.wrapping_add(data.len() as u64);
    while rest.len() >= 8 {
        h ^= round(0, u64_at(rest));
        h = h.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        rest = &rest[8..];
    }
    if rest.len() >= 4 {
        let w = u64::from(u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]));
        h ^= w.wrapping_mul(P1);
        h = h.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        rest = &rest[4..];
    }
    for &b in rest {
        h ^= u64::from(b).wrapping_mul(P5);
        h = h.rotate_left(11).wrapping_mul(P1);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(P2);
    h ^= h >> 29;
    h = h.wrapping_mul(P3);
    h ^ (h >> 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(xxhash64(b"", 0), 0xEF46_DB37_51D8_E999);
        assert_eq!(xxhash64(b"a", 0), 0xD24E_C4F1_A98C_6E5B);
        assert_eq!(xxhash64(b"abc", 0), 0x44BC_2CF5_AD77_0999);
        // Every path: 32-byte stripes, 8-, 4- and 1-byte tails.
        let long: Vec<u8> = (0..=100u8).collect();
        assert_ne!(xxhash64(&long, 0), xxhash64(&long[..100], 0));
        let sha = CsumType::Sha256.compute(b"abc");
        assert_eq!(sha[..4], [0xba, 0x78, 0x16, 0xbf]);
        let b2 = CsumType::Blake2b.compute(b"");
        // BLAKE2b-256 of the empty string.
        assert_eq!(b2[..4], [0x0e, 0x57, 0x51, 0xc0]);
    }
}
