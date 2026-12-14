//! Outlook data files: `.pst` (and `.ost`, the offline copy), ANSI
//! (Outlook 97–2002) and Unicode (2003 on).
//!
//! The header records the file's length, and carries CRCs of itself. The
//! file is a database of blocks, listed in a B-tree (the BBT); every tree
//! page and every block ends in a trailer with its own CRC-32, its block
//! id and a signature tied to its offset. All of the B-tree pages, and
//! every block, are checked: a file where all of them match is verified;
//! the first that doesn't is where it was overwritten. Very large files
//! have their blocks checked only up to a budget.
//!
//! PST files aren't named: the store's display name lies deep in its
//! property tables. Layout and checks follow binal's `mail/outlook_pst.rs`
//! (MIT OR Apache-2.0, see `docs/THIRD-PARTY.md`).

use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Pst;

const MAX_LEN: u64 = 64 << 30;
/// Block bytes read to check CRCs, at most.
const VERIFY_BUDGET: u64 = 4 << 30;
const MAX_PAGES: usize = 1 << 20;
const MAX_DEPTH: usize = 16;
const PAGE: u64 = 512;
const BBT: u8 = 0x80;
const NBT: u8 = 0x81;

/// The CRC Outlook uses: CRC-32's polynomial, but starting from 0 and not
/// inverted at the end.
pub(crate) fn pst_crc(d: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new_with_initial(0xFFFF_FFFF);
    h.update(d);
    !h.finalize()
}

fn signature(ib: u64, bid: u64) -> u16 {
    let v = (ib ^ bid) as u32;
    ((v >> 16) ^ v) as u16
}

/// The sizes and offsets that differ between ANSI and Unicode files.
#[derive(Debug, Clone, Copy)]
struct Layout {
    unicode: bool,
}

impl Layout {
    /// Read an id or offset (8 bytes in Unicode files, 4 in ANSI).
    fn word(self, b: &[u8], at: usize) -> Option<u64> {
        if self.unicode {
            Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
        } else {
            Some(u64::from(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?)))
        }
    }
    fn w(self) -> usize {
        if self.unicode { 8 } else { 4 }
    }
    /// Where a page's entry counts and trailer are.
    fn counts(self) -> usize {
        if self.unicode { 488 } else { 496 }
    }
    fn trailer(self) -> usize {
        if self.unicode { 496 } else { 500 }
    }
    fn block_trailer(self) -> u64 {
        if self.unicode { 16 } else { 12 }
    }
}

/// A page's trailer: type, signature, CRC and id must all fit.
fn page_ok(l: Layout, p: &[u8], ptype: u8, ib: u64, bid: u64) -> bool {
    let t = l.trailer();
    let le16 = |o: usize| u16::from_le_bytes([p[o], p[o + 1]]);
    let le32 = |o: usize| u32::from_le_bytes([p[o], p[o + 1], p[o + 2], p[o + 3]]);
    let (crc, id) = if l.unicode { (le32(t + 4), l.word(p, t + 8)) } else { (le32(t + 8), l.word(p, t + 4)) };
    p[t] == ptype
        && p[t + 1] == ptype
        && le16(t + 2) == signature(ib, bid)
        && id == Some(bid)
        && pst_crc(&p[..t]) == crc
}

/// Walk a B-tree from its root, checking every page; returns the leaf
/// entries, or the offset of the first page that doesn't check out.
fn tree(r: &Reader<'_>, start: u64, len: u64, l: Layout, root: (u64, u64), ptype: u8) -> Result<Vec<Vec<u8>>, u64> {
    let mut stack = vec![(root, None::<u8>, 0usize)];
    let mut leaves = Vec::new();
    let mut pages = 0usize;
    while let Some(((bid, ib), level, depth)) = stack.pop() {
        pages += 1;
        if pages > MAX_PAGES || depth > MAX_DEPTH || !ib.is_multiple_of(PAGE) || ib + PAGE > len || ib == 0 {
            return Err(ib.min(len) / PAGE * PAGE);
        }
        let Some(p) = r.bytes(start + ib, PAGE as usize) else { return Err(ib) };
        if !page_ok(l, &p, ptype, ib, bid) {
            return Err(ib);
        }
        let c = l.counts();
        let (count, max, size, lvl) = (usize::from(p[c]), usize::from(p[c + 1]), usize::from(p[c + 2]), p[c + 3]);
        let leaf_size = match (ptype, l.unicode) {
            (BBT, true) => 24,
            (BBT, false) => 12,
            (_, true) => 32,
            (_, false) => 16,
        };
        let want = if lvl == 0 { leaf_size } else { 3 * l.w() };
        if size != want || count > max || max * size > c || level.is_some_and(|x| x != lvl) || (lvl > 0 && count == 0) {
            return Err(ib);
        }
        for e in p[..count * size].chunks_exact(size) {
            if lvl == 0 {
                leaves.push(e.to_vec());
            } else {
                let (Some(cb), Some(ci)) = (l.word(e, l.w()), l.word(e, 2 * l.w())) else { return Err(ib) };
                stack.push(((cb, ci), Some(lvl - 1), depth + 1));
            }
        }
    }
    Ok(leaves)
}

impl Format for Pst {
    fn name(&self) -> &'static str {
        "pst"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"!")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        &h[..4] == b"!BDN"
            && (&h[8..10] == b"SM" || &h[8..10] == b"SO")
            && matches!(u16::from_le_bytes([h[10], h[11]]), 14 | 15 | 23)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let h = r.bytes(start, 564)?;
        let le32 = |o: usize| u32::from_le_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]);
        let l = Layout { unicode: u16::from_le_bytes([h[10], h[11]]) == 23 };
        let ext = if &h[8..10] == b"SO" { "ost" } else { "pst" };
        if le32(4) != pst_crc(&h[8..479]) || (l.unicode && le32(524) != pst_crc(&h[8..524])) {
            return why::not(why::CHECKSUM);
        }
        let (sentinel, crypt) = if l.unicode { (h[512], h[513]) } else { (h[460], h[461]) };
        if sentinel != 0x80 || !matches!(crypt, 0 | 1 | 2 | 0x10) {
            return why::not(why::FAILED_VALIDATION);
        }
        let (len, nbt, bbt) = if l.unicode {
            (l.word(&h, 184)?, (l.word(&h, 216)?, l.word(&h, 224)?), (l.word(&h, 232)?, l.word(&h, 240)?))
        } else {
            (l.word(&h, 168)?, (l.word(&h, 184)?, l.word(&h, 188)?), (l.word(&h, 192)?, l.word(&h, 196)?))
        };
        if !(564..=MAX_LEN).contains(&len) {
            return why::not(why::FAILED_VALIDATION);
        }
        if len > avail {
            return Some(Carved::new(avail, ext, Category::Email, Check::DamagedFrom { intact: avail }));
        }
        let damaged =
            |at: u64| Some(Carved::new(len, ext, Category::Email, Check::DamagedFrom { intact: at.max(512) }));
        let blocks = match tree(r, start, len, l, bbt, BBT).and_then(|b| tree(r, start, len, l, nbt, NBT).map(|_| b)) {
            Ok(b) => b,
            Err(at) => return damaged(at),
        };
        let mut budget = VERIFY_BUDGET;
        let mut checked_all = true;
        let mut first_bad: Option<u64> = None;
        for e in &blocks {
            let (Some(bid), Some(ib)) = (l.word(e, 0), l.word(e, l.w())) else { return damaged(512) };
            let cb = u64::from(u16::from_le_bytes([e[2 * l.w()], e[2 * l.w() + 1]]));
            let phys = (cb + l.block_trailer()).next_multiple_of(64);
            if ib + phys > len {
                first_bad = Some(first_bad.map_or(ib, |b| b.min(ib)));
                continue;
            }
            if phys > budget {
                checked_all = false;
                continue;
            }
            budget -= phys;
            let b = r.bytes(start + ib, phys as usize)?;
            let t = (phys - l.block_trailer()) as usize;
            let le16 = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
            let le32 = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
            let (crc, id) = if l.unicode { (le32(t + 4), l.word(&b, t + 8)) } else { (le32(t + 8), l.word(&b, t + 4)) };
            let ok = u64::from(le16(t)) == cb
                && le16(t + 2) == signature(ib, bid)
                && id == Some(bid)
                && pst_crc(&b[..cb as usize]) == crc;
            if !ok {
                first_bad = Some(first_bad.map_or(ib, |x| x.min(ib)));
            }
        }
        if let Some(at) = first_bad {
            return damaged(at / PAGE * PAGE);
        }
        let check = if checked_all && !blocks.is_empty() { Check::Verified } else { Check::StructureOk };
        Some(Carved::new(len, ext, Category::Email, check))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitwise(d: &[u8]) -> u32 {
        let mut crc = 0u32;
        for &b in d {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        crc
    }

    #[test]
    fn crc_matches_outlooks() {
        for d in [&b""[..], b"a", b"123456789", &[0xFF; 300]] {
            assert_eq!(pst_crc(d), bitwise(d));
        }
    }
}
