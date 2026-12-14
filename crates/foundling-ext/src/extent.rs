//! Block maps: ext4 extent trees and the older direct/indirect block
//! pointers (ext2, ext3), turned into runs of logical → physical blocks.
//!
//! Index and indirect blocks are fetched through a [`MetaReader`], so the
//! caller decides where they come from: the disk as it is now, or an older
//! copy kept in the journal (a deleted file's tree is usually zeroed on
//! disk but still whole in the journal).

use std::collections::HashSet;

use crate::crc::crc32c;
use crate::{le16, le32};

pub const MAGIC: u16 = 0xF30A;
/// ext4 never builds deeper trees than this.
const MAX_DEPTH: u16 = 5;
/// Cap runs per file (~4 million, ~130 MiB) to bound memory on corrupt
/// trees. Enough for 16 GiB of 4 KiB single-block runs or a 16 TiB file
/// at 4 MiB average extent size (a maximally fragmented 16 TiB file could
/// theoretically have 2^32 runs, which won't fit in memory).
const MAX_RUNS: usize = 1 << 22;

/// A contiguous piece of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    /// First block of the file this run covers.
    pub logical: u64,
    /// Where it is on the volume.
    pub physical: u64,
    pub len: u64,
    /// Allocated but never written (`fallocate`): reads as zeros.
    pub unwritten: bool,
}

/// A file's block map.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mapping {
    pub runs: Vec<Run>,
    /// Every index or indirect block was found and made sense.
    pub complete: bool,
    /// Index, leaf and indirect blocks: blocks the file owns besides its data.
    pub meta_blocks: Vec<u64>,
    /// An extent block's checksum didn't match.
    pub checksum_bad: bool,
}

/// What kind of metadata block is wanted, so the reader can check a
/// candidate before handing it over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    /// An extent tree node at this depth.
    ExtentNode { depth: u16 },
    /// An indirect block: block numbers, or zeros for holes.
    Indirect,
}

/// Fetches metadata blocks by number. `accept` says whether a candidate
/// is usable; the reader returns the first candidate it accepts.
pub trait MetaReader {
    fn read_meta(&mut self, block: u64, want: Want, accept: &mut dyn FnMut(&[u8]) -> bool) -> Option<Vec<u8>>;
}

/// The checksum context for extent blocks (`metadata_csum`).
#[derive(Debug, Clone, Copy)]
pub struct CsumCtx {
    /// `crc32c(crc32c(volume seed, inode number), generation)`.
    pub inode_seed: u32,
}

/// The checksum seed of an inode's metadata blocks.
pub fn inode_seed(volume_seed: u32, ino: u32, generation: u32) -> u32 {
    crc32c(crc32c(volume_seed, &ino.to_le_bytes()), &generation.to_le_bytes())
}

/// An extent node's header. [`header`] reads it from `b` if it's sane and
/// its `max` entries fit in `b`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub entries: u16,
    pub max: u16,
    pub depth: u16,
}

pub fn header(b: &[u8]) -> Option<Header> {
    if le16(b, 0)? != MAGIC {
        return None;
    }
    let h = Header { entries: le16(b, 2)?, max: le16(b, 4)?, depth: le16(b, 6)? };
    let fits = 12 + usize::from(h.max) * 12 <= b.len();
    (h.entries <= h.max && fits && h.depth <= MAX_DEPTH).then_some(h)
}

/// Whether a whole extent block's tail checksum matches.
pub fn block_checksum_ok(b: &[u8], h: Header, ctx: CsumCtx) -> Option<bool> {
    let tail = 12 + usize::from(h.max) * 12;
    let stored = le32(b, tail)?;
    Some(crc32c(ctx.inode_seed, &b[..tail]) == stored)
}

/// The capacity an extent block of `block_size` bytes has.
pub fn block_capacity(block_size: u64) -> u16 {
    ((block_size - 12) / 12).min(u64::from(u16::MAX)) as u16
}

/// Leaf entries of an extent node, as runs. Entries pointing outside
/// `blocks_count` are dropped.
pub fn leaf_runs(b: &[u8], h: Header, blocks_count: u64) -> Vec<Run> {
    let mut out = Vec::new();
    for i in 0..usize::from(h.entries) {
        let o = 12 + i * 12;
        let (Some(logical), Some(len), Some(hi), Some(lo)) =
            (le32(b, o), le16(b, o + 4), le16(b, o + 6), le32(b, o + 8))
        else {
            break;
        };
        let (len, unwritten) = if len > 32768 { (len - 32768, true) } else { (len, false) };
        let physical = u64::from(lo) | u64::from(hi) << 32;
        let len = u64::from(len);
        if len == 0 || physical == 0 || physical.saturating_add(len) > blocks_count {
            continue;
        }
        out.push(Run { logical: u64::from(logical), physical, len, unwritten });
    }
    out
}

/// Walk an extent tree whose root is `root` (an inode's `i_block`).
pub fn extent_map(
    root: &[u8],
    blocks_count: u64,
    block_size: u64,
    csum: Option<CsumCtx>,
    reader: &mut dyn MetaReader,
) -> Mapping {
    let mut m = Mapping { complete: true, ..Mapping::default() };
    let Some(h) = header(root) else {
        m.complete = false;
        return m;
    };
    let cap = block_capacity(block_size);
    let mut seen: HashSet<u64> = HashSet::new();
    // Depth-first, in logical order: a stack of (node bytes, header, next entry).
    let mut stack: Vec<(Vec<u8>, Header, usize)> = vec![(root.to_vec(), h, 0)];
    while let Some((node, h, next)) = stack.pop() {
        if h.depth == 0 {
            m.runs.extend(leaf_runs(&node, h, blocks_count));
            if m.runs.len() > MAX_RUNS {
                m.complete = false;
                break;
            }
            continue;
        }
        if next >= usize::from(h.entries) {
            continue;
        }
        let o = 12 + next * 12;
        stack.push((node.clone(), h, next + 1));
        let (Some(lo), Some(hi)) = (le32(&node, o + 4), le16(&node, o + 8)) else {
            m.complete = false;
            continue;
        };
        let child = u64::from(lo) | u64::from(hi) << 32;
        if child == 0 || child >= blocks_count || !seen.insert(child) || seen.len() > MAX_RUNS {
            m.complete = false;
            continue;
        }
        let want_depth = h.depth - 1;
        let mut bad_csum = false;
        let got = reader.read_meta(child, Want::ExtentNode { depth: want_depth }, &mut |b| {
            let Some(ch) = header(b) else { return false };
            if ch.depth != want_depth || ch.max != cap || ch.entries == 0 {
                return false;
            }
            match csum.and_then(|c| block_checksum_ok(b, ch, c)) {
                Some(false) => {
                    bad_csum = true;
                    // Prefer a copy whose checksum fits; a copy that
                    // doesn't is only taken if nothing better turns up.
                    false
                }
                _ => true,
            }
        });
        let got = match got {
            Some(b) => Some(b),
            None if bad_csum => {
                // Take the best structurally sound copy despite the checksum.
                m.checksum_bad = true;
                reader.read_meta(child, Want::ExtentNode { depth: want_depth }, &mut |b| {
                    header(b).is_some_and(|ch| ch.depth == want_depth && ch.max == cap && ch.entries > 0)
                })
            }
            None => None,
        };
        let Some(b) = got else {
            m.complete = false;
            continue;
        };
        m.meta_blocks.push(child);
        let Some(ch) = header(&b) else { continue };
        stack.push((b, ch, 0));
    }
    m.runs.sort_by_key(|r| r.logical);
    // Overlapping logical ranges mean a damaged tree: keep the first.
    let mut end = 0u64;
    m.runs.retain(|r| {
        let ok = r.logical >= end;
        if ok {
            end = r.logical + r.len;
        }
        ok
    });
    m
}

/// Follow direct and indirect block pointers (ext2/ext3 style), for a
/// file of `size_blocks` blocks.
pub fn indirect_map(
    root: &[u8],
    blocks_count: u64,
    block_size: u64,
    size_blocks: u64,
    reader: &mut dyn MetaReader,
) -> Mapping {
    let mut m = Mapping { complete: true, ..Mapping::default() };
    let per = block_size / 4;
    let ptr = |b: &[u8], i: usize| le32(b, i * 4).map(u64::from).unwrap_or(0);
    let mut push = |m: &mut Mapping, logical: u64, phys: u64| {
        if phys == 0 || logical >= size_blocks {
            return;
        }
        if phys >= blocks_count {
            m.complete = false;
            return;
        }
        if let Some(last) = m.runs.last_mut()
            && last.logical + last.len == logical
            && last.physical + last.len == phys
        {
            last.len += 1;
            return;
        }
        if m.runs.len() < MAX_RUNS {
            m.runs.push(Run { logical, physical: phys, len: 1, unwritten: false });
        } else {
            m.complete = false;
        }
    };
    for i in 0..12 {
        push(&mut m, i as u64, ptr(root, i));
    }
    // (pointer in i_block, levels of indirection, first logical block)
    let mut base = 12u64;
    for (slot, levels) in [(12usize, 1u32), (13, 2), (14, 3)] {
        let span = per.saturating_pow(levels);
        let top = ptr(root, slot);
        if top != 0 && base < size_blocks {
            walk_indirect(&mut m, top, levels, base, per, blocks_count, reader, &mut push);
        }
        base = base.saturating_add(span);
    }
    m
}

#[allow(clippy::too_many_arguments)]
fn walk_indirect(
    m: &mut Mapping,
    top: u64,
    levels: u32,
    base: u64,
    per: u64,
    blocks_count: u64,
    reader: &mut dyn MetaReader,
    push: &mut dyn FnMut(&mut Mapping, u64, u64),
) {
    // (block, levels left, first logical block it covers)
    let mut stack = vec![(top, levels, base)];
    let mut seen = HashSet::new();
    while let Some((blk, lv, first)) = stack.pop() {
        if blk >= blocks_count || !seen.insert(blk) {
            m.complete = false;
            continue;
        }
        let got = reader.read_meta(blk, Want::Indirect, &mut |b| {
            let mut any = false;
            for c in b.as_chunks::<4>().0 {
                let v = u64::from(u32::from_le_bytes(*c));
                if v >= blocks_count {
                    return false;
                }
                any |= v != 0;
            }
            any
        });
        let Some(b) = got else {
            m.complete = false;
            continue;
        };
        m.meta_blocks.push(blk);
        let span = per.saturating_pow(lv - 1);
        if lv == 1 {
            for i in 0..per as usize {
                let v = le32(&b, i * 4).map(u64::from).unwrap_or(0);
                push(m, first + i as u64, v);
            }
        } else {
            for i in (0..per as usize).rev() {
                let v = le32(&b, i * 4).map(u64::from).unwrap_or(0);
                if v != 0 {
                    stack.push((v, lv - 1, first + i as u64 * span));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Blocks(std::collections::HashMap<u64, Vec<u8>>);
    impl MetaReader for Blocks {
        fn read_meta(&mut self, block: u64, _: Want, accept: &mut dyn FnMut(&[u8]) -> bool) -> Option<Vec<u8>> {
            self.0.get(&block).filter(|b| accept(b)).cloned()
        }
    }

    fn node(depth: u16, max: u16, entries: &[[u32; 3]], len: usize) -> Vec<u8> {
        let mut b = vec![0u8; len];
        b[0..2].copy_from_slice(&MAGIC.to_le_bytes());
        b[2..4].copy_from_slice(&(entries.len() as u16).to_le_bytes());
        b[4..6].copy_from_slice(&max.to_le_bytes());
        b[6..8].copy_from_slice(&depth.to_le_bytes());
        for (i, e) in entries.iter().enumerate() {
            let o = 12 + i * 12;
            b[o..o + 4].copy_from_slice(&e[0].to_le_bytes());
            if depth == 0 {
                b[o + 4..o + 6].copy_from_slice(&(e[1] as u16).to_le_bytes());
                b[o + 8..o + 12].copy_from_slice(&e[2].to_le_bytes());
            } else {
                b[o + 4..o + 8].copy_from_slice(&e[2].to_le_bytes());
            }
        }
        b
    }

    #[test]
    fn two_level_tree() {
        let leaf = node(0, block_capacity(1024), &[[0, 3, 100], [3, 32768 + 2, 200], [10, 1, 300]], 1024);
        let root = node(1, 4, &[[0, 0, 50]], 60);
        let mut r = Blocks([(50u64, leaf)].into_iter().collect());
        let m = extent_map(&root, 1000, 1024, None, &mut r);
        assert!(m.complete);
        assert_eq!(m.meta_blocks, [50]);
        assert_eq!(
            m.runs,
            [
                Run { logical: 0, physical: 100, len: 3, unwritten: false },
                Run { logical: 3, physical: 200, len: 2, unwritten: true },
                Run { logical: 10, physical: 300, len: 1, unwritten: false },
            ]
        );
    }

    #[test]
    fn loops_and_missing_blocks_stop() {
        let root = node(1, 4, &[[0, 0, 50], [5, 0, 50]], 60);
        let looped = node(1, block_capacity(1024), &[[0, 0, 50]], 1024);
        let mut r = Blocks([(50u64, looped)].into_iter().collect());
        let m = extent_map(&root, 1000, 1024, None, &mut r);
        assert!(!m.complete);
        assert!(m.runs.is_empty());
    }

    #[test]
    fn indirect_pointers() {
        let mut root = vec![0u8; 60];
        for i in 0..12u32 {
            root[i as usize * 4..i as usize * 4 + 4].copy_from_slice(&(100 + i).to_le_bytes());
        }
        root[48..52].copy_from_slice(&500u32.to_le_bytes());
        let mut ind = vec![0u8; 1024];
        for i in 0..3u32 {
            ind[i as usize * 4..i as usize * 4 + 4].copy_from_slice(&(112 + i).to_le_bytes());
        }
        let mut r = Blocks([(500u64, ind)].into_iter().collect());
        let m = indirect_map(&root, 1000, 1024, 15, &mut r);
        assert!(m.complete);
        assert_eq!(m.runs, [Run { logical: 0, physical: 100, len: 15, unwritten: false }]);
        assert_eq!(m.meta_blocks, [500]);
    }
}
