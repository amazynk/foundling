//! Sector ciphers: how one sector (data unit) is turned back into plain
//! data, given where it sits on the disk.
//!
//! Every mode here is AES. Which IV a sector gets is the one thing that
//! differs between BitLocker and dm-crypt (LUKS), so each mode says what it
//! takes: a sector number in its own unit (XTS, `plain64`, ESSIV) or the
//! byte offset (BitLocker's CBC modes).

use std::fmt;

use aes::cipher::array::Array;
use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Aes256, Block};
use sha2::{Digest, Sha256};
use xts_mode::Xts128;
use zeroize::Zeroizing;

/// AES with a 128- or 256-bit key. The key schedule is wiped when dropped.
#[derive(Clone)]
pub(crate) enum AesKey {
    A128(Aes128),
    A256(Aes256),
}

impl fmt::Debug for AesKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::A128(_) => "AES-128",
            Self::A256(_) => "AES-256",
        })
    }
}

impl AesKey {
    pub(crate) fn new(key: &[u8]) -> Option<Self> {
        match key.len() {
            16 => Aes128::new_from_slice(key).ok().map(Self::A128),
            32 => Aes256::new_from_slice(key).ok().map(Self::A256),
            _ => None,
        }
    }

    pub(crate) fn encrypt_block(&self, b: &mut Block) {
        match self {
            Self::A128(c) => c.encrypt_block(b),
            Self::A256(c) => c.encrypt_block(b),
        }
    }

    fn decrypt_blocks(&self, b: &mut [Block]) {
        match self {
            Self::A128(c) => c.decrypt_blocks(b),
            Self::A256(c) => c.decrypt_blocks(b),
        }
    }

    fn encrypt_blocks_one_by_one(&self, b: &mut [Block]) {
        for x in b {
            self.encrypt_block(x);
        }
    }

    /// AES of a little-endian number in an otherwise zero block.
    fn encrypt_number(&self, n: u64) -> Block {
        let mut b = Block::default();
        b[..8].copy_from_slice(&n.to_le_bytes());
        self.encrypt_block(&mut b);
        b
    }
}

/// How the IV for a sector is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Iv {
    /// The sector number as a little-endian 64-bit number (`plain64`).
    Plain64,
    /// The sector number truncated to 32 bits (dm-crypt's old `plain`).
    Plain,
}

/// One AES sector mode with its keys.
pub(crate) enum SectorCipher {
    /// AES-XTS with a 128-bit (`Xts128<Aes128>`) or 256-bit data key. The
    /// tweak is the sector number in `unit`-byte sectors.
    Xts128 {
        xts: Xts128<Aes128>,
        iv: Iv,
        unit: u64,
    },
    Xts256 {
        xts: Xts128<Aes256>,
        iv: Iv,
        unit: u64,
    },
    /// AES-CBC, IV = AES(byte offset). BitLocker without the diffuser.
    CbcEboiv {
        key: AesKey,
    },
    /// AES-CBC plus the Elephant diffuser (BitLocker on Vista and Windows 7).
    CbcElephant {
        key: AesKey,
        tweak: AesKey,
    },
    /// AES-CBC with a sector-number IV (dm-crypt `plain`, `plain64`).
    CbcPlain {
        key: AesKey,
        iv: Iv,
        unit: u64,
    },
    /// AES-CBC with ESSIV: IV = AES_{SHA-256(key)}(sector number).
    CbcEssiv {
        key: AesKey,
        essiv: AesKey,
        unit: u64,
    },
}

impl fmt::Debug for SectorCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never the keys.
        f.write_str(&self.name())
    }
}

impl SectorCipher {
    /// XTS from the full key (two halves: data key, tweak key).
    pub(crate) fn xts(key: &[u8], iv: Iv, unit: u64) -> Option<Self> {
        match key.len() {
            32 => Some(Self::Xts128 {
                xts: Xts128::new(Aes128::new_from_slice(&key[..16]).ok()?, Aes128::new_from_slice(&key[16..]).ok()?),
                iv,
                unit,
            }),
            64 => Some(Self::Xts256 {
                xts: Xts128::new(Aes256::new_from_slice(&key[..32]).ok()?, Aes256::new_from_slice(&key[32..]).ok()?),
                iv,
                unit,
            }),
            _ => None,
        }
    }

    pub(crate) fn essiv(key: &[u8], unit: u64) -> Option<Self> {
        let salt: Zeroizing<[u8; 32]> = Zeroizing::new(Sha256::digest(key).into());
        Some(Self::CbcEssiv { key: AesKey::new(key)?, essiv: AesKey::new(&salt[..])?, unit })
    }

    /// A short technical name, for the log: "aes-xts-plain64 (256-bit key)".
    pub(crate) fn name(&self) -> String {
        match self {
            Self::Xts128 { iv, .. } => format!("aes-xts-{} (256-bit key)", iv_name(*iv)),
            Self::Xts256 { iv, .. } => format!("aes-xts-{} (512-bit key)", iv_name(*iv)),
            Self::CbcEboiv { key } => format!("aes-cbc ({key:?}, BitLocker IV)"),
            Self::CbcElephant { key, .. } => format!("aes-cbc + Elephant diffuser ({key:?})"),
            Self::CbcPlain { key, iv, .. } => format!("aes-cbc-{} ({key:?})", iv_name(*iv)),
            Self::CbcEssiv { key, .. } => format!("aes-cbc-essiv:sha256 ({key:?})"),
        }
    }

    fn number(iv: Iv, pos: u64, unit: u64) -> u64 {
        let n = pos / unit.max(1);
        match iv {
            Iv::Plain64 => n,
            Iv::Plain => n & 0xFFFF_FFFF,
        }
    }

    /// Decrypt one sector in place. `pos` is the byte position the IV is
    /// made from (where the sector is stored, or where its segment says).
    /// `data` must be a whole number of 16-byte blocks.
    pub(crate) fn decrypt(&self, data: &mut [u8], pos: u64) {
        match self {
            Self::Xts128 { xts, iv, unit } => {
                xts.decrypt_sector(data, Array(u128::from(Self::number(*iv, pos, *unit)).to_le_bytes()));
            }
            Self::Xts256 { xts, iv, unit } => {
                xts.decrypt_sector(data, Array(u128::from(Self::number(*iv, pos, *unit)).to_le_bytes()));
            }
            Self::CbcEboiv { key } => cbc_decrypt(key, key.encrypt_number(pos), data),
            Self::CbcElephant { key, tweak } => {
                cbc_decrypt(key, key.encrypt_number(pos), data);
                let sector_key = elephant_sector_key(tweak, pos);
                elephant_decrypt(data, &sector_key);
            }
            Self::CbcPlain { key, iv, unit } => cbc_decrypt(key, number_block(Self::number(*iv, pos, *unit)), data),
            Self::CbcEssiv { key, essiv, unit } => {
                cbc_decrypt(key, essiv.encrypt_number(Self::number(Iv::Plain64, pos, *unit)), data);
            }
        }
    }

    /// The inverse of [`Self::decrypt`], for building test images.
    pub(crate) fn encrypt(&self, data: &mut [u8], pos: u64) {
        match self {
            Self::Xts128 { xts, iv, unit } => {
                xts.encrypt_sector(data, Array(u128::from(Self::number(*iv, pos, *unit)).to_le_bytes()));
            }
            Self::Xts256 { xts, iv, unit } => {
                xts.encrypt_sector(data, Array(u128::from(Self::number(*iv, pos, *unit)).to_le_bytes()));
            }
            Self::CbcEboiv { key } => cbc_encrypt(key, key.encrypt_number(pos), data),
            Self::CbcElephant { key, tweak } => {
                let sector_key = elephant_sector_key(tweak, pos);
                elephant_encrypt(data, &sector_key);
                cbc_encrypt(key, key.encrypt_number(pos), data);
            }
            Self::CbcPlain { key, iv, unit } => cbc_encrypt(key, number_block(Self::number(*iv, pos, *unit)), data),
            Self::CbcEssiv { key, essiv, unit } => {
                cbc_encrypt(key, essiv.encrypt_number(Self::number(Iv::Plain64, pos, *unit)), data);
            }
        }
    }
}

fn iv_name(iv: Iv) -> &'static str {
    match iv {
        Iv::Plain64 => "plain64",
        Iv::Plain => "plain",
    }
}

fn number_block(n: u64) -> Block {
    let mut b = Block::default();
    b[..8].copy_from_slice(&n.to_le_bytes());
    b
}

fn cbc_decrypt(key: &AesKey, iv: Block, data: &mut [u8]) {
    let (blocks, _) = Array::slice_as_chunks_mut(data);
    // Decrypt all blocks at once (AES pipelines well), then chain.
    let prev: Vec<Block> =
        std::iter::once(iv).chain(blocks.iter().take(blocks.len().saturating_sub(1)).cloned()).collect();
    key.decrypt_blocks(blocks);
    for (b, p) in blocks.iter_mut().zip(&prev) {
        for (x, y) in b.iter_mut().zip(p.iter()) {
            *x ^= y;
        }
    }
}

fn cbc_encrypt(key: &AesKey, iv: Block, data: &mut [u8]) {
    let (blocks, _) = Array::slice_as_chunks_mut(data);
    let mut prev = iv;
    for b in blocks {
        for (x, y) in b.iter_mut().zip(prev.iter()) {
            *x ^= y;
        }
        key.encrypt_blocks_one_by_one(std::slice::from_mut(b));
        prev = *b;
    }
}

// ------------------------------------------------------------ Elephant

/// The 32-byte sector key: AES_tweak(offset) and AES_tweak(offset with the
/// last byte set to 0x80).
fn elephant_sector_key(tweak: &AesKey, pos: u64) -> Zeroizing<[u8; 32]> {
    let mut out = Zeroizing::new([0u8; 32]);
    let mut b = number_block(pos);
    tweak.encrypt_block(&mut b);
    out[..16].copy_from_slice(&b);
    let mut b = number_block(pos);
    b[15] = 0x80;
    tweak.encrypt_block(&mut b);
    out[16..].copy_from_slice(&b);
    out
}

const RA: [u32; 4] = [9, 0, 13, 0];
const RB: [u32; 4] = [0, 10, 0, 25];

fn words(data: &[u8]) -> Vec<u32> {
    data.as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect()
}

fn put_words(w: &[u32], data: &mut [u8]) {
    for (c, x) in data.as_chunks_mut::<4>().0.iter_mut().zip(w) {
        *c = x.to_le_bytes();
    }
}

/// Elephant's diffusers undone (B, then A), then the sector key.
fn elephant_decrypt(data: &mut [u8], sector_key: &[u8; 32]) {
    let mut d = Zeroizing::new(words(data));
    let n = d.len();
    if n >= 8 {
        for _ in 0..3 {
            for i in 0..n {
                d[i] = d[i].wrapping_add(d[(i + 2) % n] ^ d[(i + 5) % n].rotate_left(RB[i % 4]));
            }
        }
        for _ in 0..5 {
            for i in 0..n {
                d[i] = d[i].wrapping_add(d[(i + n - 2) % n] ^ d[(i + n - 5) % n].rotate_left(RA[i % 4]));
            }
        }
    }
    put_words(&d, data);
    for (i, x) in data.iter_mut().enumerate() {
        *x ^= sector_key[i % 32];
    }
}

fn elephant_encrypt(data: &mut [u8], sector_key: &[u8; 32]) {
    for (i, x) in data.iter_mut().enumerate() {
        *x ^= sector_key[i % 32];
    }
    let mut d = Zeroizing::new(words(data));
    let n = d.len();
    if n >= 8 {
        for _ in 0..5 {
            for i in (0..n).rev() {
                d[i] = d[i].wrapping_sub(d[(i + n - 2) % n] ^ d[(i + n - 5) % n].rotate_left(RA[i % 4]));
            }
        }
        for _ in 0..3 {
            for i in (0..n).rev() {
                d[i] = d[i].wrapping_sub(d[(i + 2) % n] ^ d[(i + 5) % n].rotate_left(RB[i % 4]));
            }
        }
    }
    put_words(&d, data);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn sample() -> Vec<u8> {
        (0..512u32).map(|i| (i * 7 + 3) as u8).collect()
    }

    #[test]
    fn every_mode_round_trips_and_depends_on_position() {
        let k32: Vec<u8> = (0..32).collect();
        let k64: Vec<u8> = (0..64).collect();
        let modes = [
            SectorCipher::xts(&k32, Iv::Plain64, 512).unwrap(),
            SectorCipher::xts(&k64, Iv::Plain64, 512).unwrap(),
            SectorCipher::CbcEboiv { key: AesKey::new(&k32[..16]).unwrap() },
            SectorCipher::CbcElephant { key: AesKey::new(&k32).unwrap(), tweak: AesKey::new(&k64[32..]).unwrap() },
            SectorCipher::CbcPlain { key: AesKey::new(&k32).unwrap(), iv: Iv::Plain, unit: 512 },
            SectorCipher::essiv(&k32, 512).unwrap(),
        ];
        for m in &modes {
            let mut a = sample();
            m.encrypt(&mut a, 4096);
            assert_ne!(a, sample(), "{m:?}");
            let mut b = sample();
            m.encrypt(&mut b, 4608);
            assert_ne!(a, b, "{m:?} ignores the position");
            m.decrypt(&mut a, 4096);
            assert_eq!(a, sample(), "{m:?}");
        }
    }

    /// IEEE 1619 XTS-AES-128 vector 4 (sector 0, keys 2718…/3141…).
    #[test]
    fn xts_matches_ieee_1619_vector_4() {
        let key: Vec<u8> = ["27182818284590452353602874713526", "31415926535897932384626433832795"]
            .concat()
            .as_bytes()
            .chunks(2)
            .map(|h| u8::from_str_radix(std::str::from_utf8(h).unwrap(), 16).unwrap())
            .collect();
        let c = SectorCipher::xts(&key, Iv::Plain64, 512).unwrap();
        let mut data: Vec<u8> = (0..512).map(|i| i as u8).collect();
        c.encrypt(&mut data, 0);
        assert_eq!(
            &data[..16],
            &[0x27, 0xa7, 0x47, 0x9b, 0xef, 0xa1, 0xd4, 0x76, 0x48, 0x9f, 0x30, 0x8c, 0xd4, 0xcf, 0xa6, 0xe2]
        );
    }
}
