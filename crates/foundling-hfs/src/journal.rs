//! Replaying the journal of a volume that wasn't cleanly unmounted.
//!
//! macOS writes each change to the journal first and to its home location
//! afterwards. A drive pulled out without ejecting can have transactions
//! that were never written home: the journal header's `start` hasn't caught
//! up with its `end`. macOS replays them when it mounts the volume; so does
//! Foundling, without writing anything: the replayed blocks are an
//! [`Overlay`] laid over the volume for reading metadata.
//!
//! The layout follows xnu's `vfs_journal.h`. The journal is in the byte
//! order of the Mac that wrote it (its header's magic says which).

use std::collections::BTreeMap;

use foundling_block::{BlockSource, ReadError, SharedSource, read_tolerant};

const MAGIC: u32 = 0x4a4e_4c78;
const ENDIAN: u32 = 0x1234_5678;
/// More block-list headers than this in one replay is damage.
const MAX_TRANSACTIONS: usize = 1 << 16;

/// xnu's journal checksum.
pub(crate) fn checksum(b: &[u8]) -> u32 {
    let mut ck: i32 = 0;
    for &x in b {
        ck = (ck << 8) ^ ck.wrapping_add(i32::from(x));
    }
    !(ck as u32)
}

/// Blocks to read from the journal instead of their home: home volume
/// offset → (length, pieces of the journal holding it, as volume offsets
/// and lengths).
#[derive(Debug, Clone, Default)]
pub struct Overlay {
    blocks: BTreeMap<u64, (u64, Vec<(u64, u64)>)>,
}

impl Overlay {
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// Where the byte at home offset `home` really is.
    pub fn locate(&self, home: u64) -> u64 {
        if let Some((&start, (len, pieces))) = self.blocks.range(..=home).next_back()
            && home < start + len
        {
            let mut rel = home - start;
            for &(at, n) in pieces {
                if rel < n {
                    return at + rel;
                }
                rel -= n;
            }
        }
        home
    }
}

#[derive(Debug, Clone, Copy)]
struct Header {
    le: bool,
    start: u64,
    end: u64,
    size: u64,
    blhdr_size: u64,
    jhdr_size: u64,
}

fn parse_header(b: &[u8]) -> Option<Header> {
    let le = match (b.get(0..4)?, b.get(4..8)?) {
        (m, e) if m == MAGIC.to_le_bytes() && e == ENDIAN.to_le_bytes() => true,
        (m, e) if m == MAGIC.to_be_bytes() && e == ENDIAN.to_be_bytes() => false,
        _ => return None,
    };
    let u32_at = |o: usize| -> Option<u32> {
        let a: [u8; 4] = b.get(o..o + 4)?.try_into().ok()?;
        Some(if le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) })
    };
    let u64_at = |o: usize| -> Option<u64> {
        let a: [u8; 8] = b.get(o..o + 8)?.try_into().ok()?;
        Some(if le { u64::from_le_bytes(a) } else { u64::from_be_bytes(a) })
    };
    let mut copy = b.get(..44)?.to_vec();
    copy[36..40].fill(0);
    if checksum(&copy) != u32_at(36)? {
        return None;
    }
    Some(Header {
        le,
        start: u64_at(8)?,
        end: u64_at(16)?,
        size: u64_at(24)?,
        blhdr_size: u64::from(u32_at(32)?),
        jhdr_size: u64::from(u32_at(40)?),
    })
}

/// The transactions of the journal at volume bytes `buffer` that were never
/// written home, as an overlay. Empty if the journal is empty (the usual
/// case) or doesn't hold together.
pub fn pending(src: &dyn BlockSource, buffer: std::ops::Range<u64>) -> Overlay {
    let mut out = Overlay::default();
    let mut hb = [0u8; 48];
    if !read_tolerant(src, buffer.start, &mut hb).is_complete() {
        return out;
    }
    let Some(h) = parse_header(&hb) else { return out };
    let len = buffer.end - buffer.start;
    let ok = h.size == len
        && h.jhdr_size.is_power_of_two()
        && (512..=65536).contains(&h.jhdr_size)
        && (h.jhdr_size..=1 << 20).contains(&h.blhdr_size)
        && (h.jhdr_size..h.size).contains(&h.start)
        && (h.jhdr_size..h.size).contains(&h.end);
    if !ok || h.start == h.end {
        return out;
    }
    // Journal-relative position after `p` advances by `n`, wrapping past
    // the header.
    let wrap = |p: u64, n: u64| -> u64 {
        let ring = h.size - h.jhdr_size;
        h.jhdr_size + (p - h.jhdr_size + n) % ring
    };
    // Volume pieces of journal bytes `p..p + n`.
    let pieces = |p: u64, n: u64| -> Vec<(u64, u64)> {
        let first = n.min(h.size - p);
        let mut v = vec![(buffer.start + p, first)];
        if first < n {
            v.push((buffer.start + h.jhdr_size, n - first));
        }
        v
    };
    let read = |p: u64, n: u64| -> Option<Vec<u8>> {
        let mut b = vec![0u8; n as usize];
        let mut at = 0usize;
        for (off, k) in pieces(p, n) {
            if !read_tolerant(src, off, &mut b[at..at + k as usize]).is_complete() {
                return None;
            }
            at += k as usize;
        }
        Some(b)
    };
    let u16_at = |b: &[u8], o: usize| -> u64 {
        let a = [b[o], b[o + 1]];
        u64::from(if h.le { u16::from_le_bytes(a) } else { u16::from_be_bytes(a) })
    };
    let u32_at = |b: &[u8], o: usize| -> u64 {
        let a = [b[o], b[o + 1], b[o + 2], b[o + 3]];
        u64::from(if h.le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) })
    };
    let u64_at = |b: &[u8], o: usize| -> u64 {
        let mut a = [0u8; 8];
        a.copy_from_slice(&b[o..o + 8]);
        if h.le { u64::from_le_bytes(a) } else { u64::from_be_bytes(a) }
    };
    // (home offset, length, journal pieces) per block, oldest first.
    type Found = Vec<(u64, u64, Vec<(u64, u64)>)>;
    let mut found: Found = Vec::new();
    let mut pos = h.start;
    let mut n = 0;
    while pos != h.end && n < MAX_TRANSACTIONS {
        n += 1;
        let Some(blhdr) = read(pos, h.blhdr_size) else { break };
        let max = u16_at(&blhdr, 0);
        let count = u16_at(&blhdr, 2);
        let used = u32_at(&blhdr, 4);
        let mut copy = blhdr[..32].to_vec();
        copy[8..12].fill(0);
        let sum_ok = checksum(&copy) as u64 == u32_at(&blhdr, 8);
        if !sum_ok || count == 0 || count > max || used < h.blhdr_size || used > h.size - h.jhdr_size {
            // A torn transaction: nothing from here on is trustworthy.
            break;
        }
        let mut data = wrap(pos, h.blhdr_size);
        for i in 1..count as usize {
            let o = 16 + 16 * i;
            if o + 16 > blhdr.len() {
                break;
            }
            let bnum = u64_at(&blhdr, o);
            let bsize = u32_at(&blhdr, o + 8);
            if bnum != u64::MAX
                && bsize > 0
                && bsize <= 1 << 20
                && let Some(home) = bnum.checked_mul(h.jhdr_size)
            {
                found.push((home, bsize, pieces(data, bsize)));
            }
            data = wrap(data, bsize);
        }
        pos = wrap(pos, used);
    }
    // Later transactions win.
    for (home, len, p) in found {
        out.blocks.retain(|&s, (l, _)| !(s < home + len && home < s + *l));
        out.blocks.insert(home, (len, p));
    }
    out
}

/// A volume with replayed journal blocks laid over it.
#[derive(Debug)]
pub struct Replayed {
    pub inner: SharedSource,
    pub overlay: Overlay,
}

impl BlockSource for Replayed {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        self.inner.read_at(offset, buf)?;
        let end = offset + buf.len() as u64;
        for (&home, (len, pieces)) in self.overlay.blocks.range(..end) {
            let home_end = home + len;
            if home_end <= offset {
                continue;
            }
            let mut rel = 0u64;
            for &(at, n) in pieces {
                let (s, e) = ((home + rel).max(offset), (home + rel + n).min(end));
                if s < e {
                    let dst = &mut buf[(s - offset) as usize..(e - offset) as usize];
                    self.inner.read_at(at + (s - home - rel), dst)?;
                }
                rel += n;
            }
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("{} (journal replayed)", self.inner.describe())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_matches_xnu() {
        // calc_checksum of nothing is ~0.
        assert_eq!(checksum(&[]), !0);
        assert_ne!(checksum(b"abc"), checksum(b"abd"));
    }
}
