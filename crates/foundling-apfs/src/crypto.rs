//! AES-128-XTS sector decryption, RFC 3394 AES Key Wrap/Unwrap, and
//! a transparent read-only [`BlockSource`] view for unlocked APFS extents.

use std::sync::{Arc, RwLock};

use aes::cipher::array::Array;
use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Aes256, Block};
use foundling_block::{BlockSource, ReadError, SharedSource, check_bounds};
use xts_mode::Xts128;
use zeroize::Zeroizing;

pub(crate) const XTS_SECTOR: usize = 512;

/// Registered encrypted byte extent decrypted transparently by [`ApfsViewSource`].
#[derive(Clone)]
pub(crate) struct EncryptedExtent {
    pub start: u64,
    pub end: u64,
    pub key: Zeroizing<[u8; 32]>,
    pub base_tweak: u64,
    pub priority: (u8, u64),
}

impl std::fmt::Debug for EncryptedExtent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncryptedExtent")
            .field("start", &self.start)
            .field("end", &self.end)
            .field("base_tweak", &self.base_tweak)
            .field("priority", &self.priority)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct ExtentMap {
    /// Sorted by `(start, Reverse(priority), Reverse(end))`.
    list: Vec<EncryptedExtent>,
    max_len: u64,
}

impl ExtentMap {
    fn insert_batch(&mut self, batch: impl IntoIterator<Item = EncryptedExtent>) {
        let mut added = false;
        for ext in batch {
            if ext.end > ext.start {
                self.list.push(ext);
                added = true;
            }
        }
        if !added {
            return;
        }
        self.list.sort_by_key(|e| (e.start, e.end, std::cmp::Reverse(e.priority)));
        self.list.dedup_by(|later, kept| {
            later.start == kept.start && later.end == kept.end && later.base_tweak == kept.base_tweak
        });
        // After sorting by `(start, end, Reverse(priority))`, re-sort with highest
        // priority first within identical `start` for overlap arbitration.
        self.list.sort_by_key(|e| (e.start, std::cmp::Reverse(e.priority), std::cmp::Reverse(e.end)));
        self.max_len = self.list.iter().map(|e| e.end - e.start).max().unwrap_or(0);
    }
}

/// Transparent read-only overlay over an APFS container source.
///
/// When no encrypted FileVault extents are registered, reads pass straight
/// through to the underlying source with zero allocation. Once FileVault
/// volumes are unlocked and their file extents registered, reads overlapping
/// those byte ranges decrypt 512-byte AES-128-XTS sectors on the fly.
#[derive(Debug)]
pub(crate) struct ApfsViewSource {
    inner: SharedSource,
    extents: RwLock<ExtentMap>,
}

impl ApfsViewSource {
    pub fn new(inner: SharedSource) -> Self {
        Self { inner, extents: RwLock::new(ExtentMap::default()) }
    }

    pub fn register_batch(&self, batch: Vec<EncryptedExtent>) {
        if batch.is_empty() {
            return;
        }
        let Ok(mut guard) = self.extents.write() else {
            log::warn!("APFS decryption map lock poisoned while registering extents");
            return;
        };
        guard.insert_batch(batch);
    }

    #[cfg(test)]
    pub fn register_extent(&self, start: u64, end: u64, key: &[u8; 32], base_tweak: u64, priority: (u8, u64)) {
        self.register_batch(vec![EncryptedExtent { start, end, key: Zeroizing::new(*key), base_tweak, priority }]);
    }

    fn decrypt_range(
        &self,
        ext: &EncryptedExtent,
        offset: u64,
        ov_start: u64,
        ov_end: u64,
        buf: &mut [u8],
    ) -> Result<(), ReadError> {
        let unit = XTS_SECTOR as u64;
        let rel_start = ov_start - ext.start;
        let rel_end = ov_end - ext.start;
        let sec_first = rel_start / unit;
        let sec_last = rel_end.div_ceil(unit);
        let aligned_start = ext.start + sec_first * unit;
        let aligned_len = ((sec_last - sec_first) * unit) as usize;

        let mut tmp = Zeroizing::new(vec![0u8; aligned_len]);
        self.inner.read_at(aligned_start, &mut tmp)?;
        decrypt_xts_block(&ext.key, &mut tmp, ext.base_tweak.saturating_add(sec_first));

        let copy_off = (ov_start - aligned_start) as usize;
        let copy_len = (ov_end - ov_start) as usize;
        let dst_off = (ov_start - offset) as usize;
        buf[dst_off..dst_off + copy_len].copy_from_slice(&tmp[copy_off..copy_off + copy_len]);
        Ok(())
    }
}

impl BlockSource for ApfsViewSource {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.inner.len())?;
        self.inner.read_at(offset, buf)?;

        let guard = self.extents.read().map_err(|_| ReadError::Io {
            offset,
            source: std::io::Error::other("APFS decryption map lock poisoned"),
        })?;
        if guard.list.is_empty() || buf.is_empty() {
            return Ok(());
        }

        let req_end = offset.saturating_add(buf.len() as u64);
        let hi = guard.list.partition_point(|e| e.start < req_end);
        let min_start = offset.saturating_sub(guard.max_len);
        let lo = guard.list[..hi].partition_point(|e| e.start < min_start);
        let mut hits: Vec<&EncryptedExtent> =
            guard.list[lo..hi].iter().filter(|e| offset.max(e.start) < req_end.min(e.end)).collect();
        if hits.is_empty() {
            return Ok(());
        }
        if hits.len() == 1 {
            let ext = hits[0];
            let ov_start = offset.max(ext.start);
            let ov_end = req_end.min(ext.end);
            return self.decrypt_range(ext, offset, ov_start, ov_end, buf);
        }
        hits.sort_by_key(|e| std::cmp::Reverse(e.priority));
        // Apply highest-priority extent first, filling only uncovered sub-intervals
        // so stale pool/snapshot extents never overwrite newer live blocks.
        let mut covered: Vec<(u64, u64)> = Vec::with_capacity(hits.len());
        for ext in hits {
            let mut cursor = offset.max(ext.start);
            let end = req_end.min(ext.end);
            covered.sort_unstable();
            for &(c_start, c_end) in &covered {
                if c_end <= cursor {
                    continue;
                }
                if c_start >= end {
                    break;
                }
                if cursor < c_start {
                    self.decrypt_range(ext, offset, cursor, c_start, buf)?;
                }
                cursor = cursor.max(c_end);
                if cursor >= end {
                    break;
                }
            }
            if cursor < end {
                self.decrypt_range(ext, offset, cursor, end, buf)?;
                covered.push((offset.max(ext.start), end));
            }
        }
        Ok(())
    }

    fn describe(&self) -> String {
        self.inner.describe()
    }
}

/// Shared constructor helper so `ApfsContainer` holds `SharedSource` cleanly.
pub(crate) fn wrap_source(inner: SharedSource) -> (Arc<ApfsViewSource>, SharedSource) {
    let view = Arc::new(ApfsViewSource::new(inner));
    let shared: SharedSource = view.clone();
    (view, shared)
}

/// Decrypt an APFS block (multiple of 512 bytes) with AES-128-XTS.
pub(crate) fn decrypt_xts_block(key: &[u8; 32], buf: &mut [u8], first_sector_tweak: u64) {
    let Ok(k1) = Aes128::new_from_slice(&key[..16]) else { return };
    let Ok(k2) = Aes128::new_from_slice(&key[16..]) else { return };
    let xts = Xts128::new(k1, k2);
    for (i, sec) in buf.as_chunks_mut::<XTS_SECTOR>().0.iter_mut().enumerate() {
        let tweak = u128::from(first_sector_tweak.wrapping_add(i as u64)).to_le_bytes();
        xts.decrypt_sector(sec, Array(tweak));
    }
}

/// Encrypt an APFS block with AES-128-XTS (used by test helpers).
pub(crate) fn encrypt_xts_block(key: &[u8; 32], buf: &mut [u8], first_sector_tweak: u64) {
    let Ok(k1) = Aes128::new_from_slice(&key[..16]) else { return };
    let Ok(k2) = Aes128::new_from_slice(&key[16..]) else { return };
    let xts = Xts128::new(k1, k2);
    for (i, sec) in buf.as_chunks_mut::<XTS_SECTOR>().0.iter_mut().enumerate() {
        let tweak = u128::from(first_sector_tweak.wrapping_add(i as u64)).to_le_bytes();
        xts.encrypt_sector(sec, Array(tweak));
    }
}

const RFC3394_IV: [u8; 8] = [0xA6; 8];

#[derive(Clone)]
enum AesKek {
    K128(Aes128),
    K256(Aes256),
}

impl AesKek {
    fn new(key: &[u8]) -> Option<Self> {
        match key.len() {
            16 => Aes128::new_from_slice(key).ok().map(Self::K128),
            32 => Aes256::new_from_slice(key).ok().map(Self::K256),
            _ => None,
        }
    }

    fn encrypt_block(&self, b: &mut Block) {
        match self {
            Self::K128(c) => c.encrypt_block(b),
            Self::K256(c) => c.encrypt_block(b),
        }
    }

    fn decrypt_block(&self, b: &mut Block) {
        match self {
            Self::K128(c) => c.decrypt_block(b),
            Self::K256(c) => c.decrypt_block(b),
        }
    }
}

/// RFC 3394 AES Key Unwrap supporting 128-bit and 256-bit KEKs.
pub(crate) fn aes_unwrap_key(kek: &[u8], wrapped: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    if wrapped.len() < 24 || !wrapped.len().is_multiple_of(8) {
        return None;
    }
    let cipher = AesKek::new(kek)?;
    let n = wrapped.len() / 8 - 1;
    let mut a = [0u8; 8];
    a.copy_from_slice(&wrapped[..8]);
    let mut r = Zeroizing::new(wrapped[8..].to_vec());

    for j in (0..=5usize).rev() {
        for i in (1..=n).rev() {
            let t = (n * j + i) as u64;
            let tb = t.to_be_bytes();
            let mut b = Block::default();
            for k in 0..8 {
                b[k] = a[k] ^ tb[k];
            }
            let r_off = (i - 1) * 8;
            b[8..16].copy_from_slice(&r[r_off..r_off + 8]);
            cipher.decrypt_block(&mut b);
            a.copy_from_slice(&b[..8]);
            r[r_off..r_off + 8].copy_from_slice(&b[8..16]);
            b.fill(0);
        }
    }

    (a == RFC3394_IV).then_some(r)
}

/// RFC 3394 AES Key Wrap supporting 128-bit and 256-bit KEKs (for tests).
pub(crate) fn aes_wrap_key(kek: &[u8], plain: &[u8]) -> Option<Vec<u8>> {
    if plain.len() < 16 || !plain.len().is_multiple_of(8) {
        return None;
    }
    let cipher = AesKek::new(kek)?;
    let n = plain.len() / 8;
    let mut a = RFC3394_IV;
    let mut out = vec![0u8; (n + 1) * 8];
    out[8..].copy_from_slice(plain);

    for j in 0..=5usize {
        for i in 1..=n {
            let r_off = i * 8;
            let mut b = Block::default();
            b[..8].copy_from_slice(&a);
            b[8..16].copy_from_slice(&out[r_off..r_off + 8]);
            cipher.encrypt_block(&mut b);
            a.copy_from_slice(&b[..8]);
            let t = (n * j + i) as u64;
            let tb = t.to_be_bytes();
            for k in 0..8 {
                a[k] ^= tb[k];
            }
            out[r_off..r_off + 8].copy_from_slice(&b[8..16]);
        }
    }
    out[..8].copy_from_slice(&a);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3394_section_4_1_and_4_3_vectors() {
        // RFC 3394 Section 4.1: 128-bit KEK, 128-bit Key Data
        let kek128 = [0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F];
        let pt128 = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
        let ct128 = [
            0x1F, 0xA6, 0x8B, 0x0A, 0x81, 0x12, 0xB4, 0x47, 0xAE, 0xF3, 0x4B, 0xD8, 0xFB, 0x5A, 0x7B, 0x82, 0x9D, 0x3E,
            0x86, 0x23, 0x71, 0xD2, 0xCF, 0xE5,
        ];
        assert_eq!(aes_wrap_key(&kek128, &pt128).unwrap(), ct128);
        assert_eq!(&*aes_unwrap_key(&kek128, &ct128).unwrap(), &pt128);

        // RFC 3394 Section 4.3: 256-bit KEK, 256-bit Key Data
        let kek256 = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x10, 0x11,
            0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C, 0x1D, 0x1E, 0x1F,
        ];
        let pt256 = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x00, 0x01,
            0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F,
        ];
        let ct256 = [
            0x28, 0xC9, 0xF4, 0x04, 0xC4, 0xB8, 0x10, 0xF4, 0xCB, 0xCC, 0xB3, 0x5C, 0xFB, 0x87, 0xF8, 0x26, 0x3F, 0x57,
            0x86, 0xE2, 0xD8, 0x0E, 0xD3, 0x26, 0xCB, 0xC7, 0xF0, 0xE7, 0x1A, 0x99, 0xF4, 0x3B, 0xFB, 0x98, 0x8B, 0x9B,
            0x7A, 0x02, 0xDD, 0x21,
        ];
        assert_eq!(aes_wrap_key(&kek256, &pt256).unwrap(), ct256);
        assert_eq!(&*aes_unwrap_key(&kek256, &ct256).unwrap(), &pt256);

        let mut bad = ct256;
        bad[0] ^= 0x01;
        assert!(aes_unwrap_key(&kek256, &bad).is_none());
    }

    #[test]
    fn view_source_binary_search_priority_and_poison_error() {
        use foundling_block::MemSource;
        let plain = b"Higher-priority live FileVault block data!!".repeat(24);
        let mut raw = vec![0xAAu8; 4096];
        let k_live = [0x11u8; 32];
        let k_stale = [0x22u8; 32];
        let mut cipher = plain[..512].to_vec();
        encrypt_xts_block(&k_live, &mut cipher, 2);
        raw[1024..1536].copy_from_slice(&cipher);

        let view = ApfsViewSource::new(Arc::new(MemSource::new(raw)));
        view.register_extent(1024, 1536, &k_stale, 99, (0, 1));
        view.register_extent(1024, 1536, &k_live, 2, (2, 5));
        let mut out = vec![0u8; 512];
        view.read_at(1024, &mut out).unwrap();
        assert_eq!(&out, &plain[..512]);

        // Poisoned lock must return ReadError rather than returning ciphertext.
        let v = Arc::new(view);
        let v2 = v.clone();
        let _ = std::thread::spawn(move || {
            let _g = v2.extents.write().unwrap();
            panic!("poison write lock intentionally");
        })
        .join();
        assert!(v.read_at(1024, &mut out).is_err());
    }
}
