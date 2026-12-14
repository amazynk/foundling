//! B+trees: the allocation groups' short-form trees (free space by block,
//! inodes) and the files' long-form block-map trees (XFS Algorithms & Data
//! Structures, "B+trees", "Free Space Management", "Inode B+trees",
//! "B+tree Extent List").
//!
//! A block is used only when its magic is right, and on version 5 when its
//! CRC, UUID, own address and owner agree. Loops and impossible depths are
//! cut off.

use std::collections::HashSet;

use foundling_block::{BlockSource, read_tolerant};

use crate::sb::Superblock;
use crate::{be16, be32, be64, crc};

/// Deeper trees than this are damage.
const MAX_LEVEL: u16 = 9;
/// More blocks than this in one walk are damage.
const MAX_BLOCKS: usize = 1 << 22;

/// One packed extent record (128 bits).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    /// File offset, in blocks.
    pub offset: u64,
    /// File-system block number.
    pub start: u64,
    pub count: u64,
    /// Allocated but never written: reads as zeros.
    pub unwritten: bool,
}

impl Extent {
    pub fn parse(b: &[u8]) -> Option<Self> {
        let l0 = be64(b, 0)?;
        let l1 = be64(b, 8)?;
        Some(Self {
            unwritten: l0 >> 63 != 0,
            offset: (l0 & ((1u64 << 63) - 1)) >> 9,
            start: ((l0 & 0x1ff) << 43) | (l1 >> 21),
            count: l1 & ((1u64 << 21) - 1),
        })
    }
}

/// Which short-form tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Short {
    /// Free space by block number: records (start, count).
    FreeByBlock,
    /// Inodes: 16-byte chunk records.
    Inodes,
}

impl Short {
    fn magics(self) -> [&'static [u8; 4]; 2] {
        match self {
            Self::FreeByBlock => [b"ABTB", b"AB3B"],
            Self::Inodes => [b"IABT", b"IAB3"],
        }
    }

    fn rec_len(self) -> usize {
        match self {
            Self::FreeByBlock => 8,
            Self::Inodes => 16,
        }
    }

    fn key_len(self) -> usize {
        match self {
            Self::FreeByBlock => 8,
            Self::Inodes => 4,
        }
    }
}

/// How a walk went.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Walk {
    pub blocks: u64,
    /// Blocks that couldn't be read or didn't check out.
    pub bad: u64,
}

/// Read block `agbno` of group `agno`.
fn read_block(src: &dyn BlockSource, sb: &Superblock, agno: u32, agbno: u32) -> Option<Vec<u8>> {
    let at = sb.ag_byte(agno, agbno)?;
    let mut b = vec![0u8; sb.block_size as usize];
    read_tolerant(src, at, &mut b).is_complete().then_some(b)
}

/// Every leaf record of a short-form tree of group `agno` rooted at
/// `root`, in order.
pub fn walk_short(
    src: &dyn BlockSource,
    sb: &Superblock,
    which: Short,
    agno: u32,
    root: u32,
    levels: u32,
    rec: &mut dyn FnMut(&[u8]),
) -> Walk {
    let hdr = if sb.has_crc() { 56 } else { 16 };
    let bs = sb.block_size as usize;
    let mut w = Walk::default();
    let mut seen = HashSet::new();
    let mut stack: Vec<(u32, Option<u16>)> = vec![(root, levels.checked_sub(1).and_then(|l| u16::try_from(l).ok()))];
    while let Some((agbno, want_level)) = stack.pop() {
        if !seen.insert(agbno) || seen.len() > MAX_BLOCKS {
            continue;
        }
        let Some(b) = read_block(src, sb, agno, agbno) else {
            w.bad += 1;
            continue;
        };
        let magic_ok = which.magics()[usize::from(sb.has_crc())] == &b[0..4];
        let level = be16(&b, 4).unwrap_or(u16::MAX);
        let n = usize::from(be16(&b, 6).unwrap_or(0));
        let mut ok = magic_ok && level < MAX_LEVEL && want_level.is_none_or(|l| l == level);
        if ok && sb.has_crc() {
            let blkno = be64(&b, 16).unwrap_or(0);
            let expect = sb.ag_byte(agno, agbno).unwrap_or(0) >> 9;
            ok = blkno == expect
                && b[32..48] == sb.meta_uuid
                && be32(&b, 48) == Some(agno)
                && crc::verify(&b, 52) == Some(true);
        }
        if !ok {
            w.bad += 1;
            continue;
        }
        w.blocks += 1;
        if level == 0 {
            let max = (bs - hdr) / which.rec_len();
            for i in 0..n.min(max) {
                let p = hdr + i * which.rec_len();
                rec(&b[p..p + which.rec_len()]);
            }
        } else {
            let maxrecs = (bs - hdr) / (which.key_len() + 4);
            let ptrs = hdr + maxrecs * which.key_len();
            for i in (0..n.min(maxrecs)).rev() {
                if let Some(child) = be32(&b, ptrs + 4 * i) {
                    stack.push((child, Some(level - 1)));
                }
            }
        }
    }
    w
}

/// The extent records of a file whose data fork is a B+tree, from the
/// root kept in the inode (`fork`). `owner` is the inode number (checked
/// on version 5).
pub fn walk_bmap(src: &dyn BlockSource, sb: &Superblock, fork: &[u8], owner: u64) -> (Vec<Extent>, Walk) {
    let mut w = Walk::default();
    let mut out = Vec::new();
    let (Some(level), Some(n)) = (be16(fork, 0), be16(fork, 2)) else { return (out, w) };
    if level == 0 || level >= MAX_LEVEL {
        return (out, w);
    }
    let maxrecs = fork.len().saturating_sub(4) / 16;
    let ptrs = 4 + maxrecs * 8;
    let mut stack: Vec<(u64, u16)> = Vec::new();
    for i in (0..usize::from(n).min(maxrecs)).rev() {
        if let Some(p) = be64(fork, ptrs + 8 * i) {
            stack.push((p, level - 1));
        }
    }
    let hdr = if sb.has_crc() { 72 } else { 24 };
    let bs = sb.block_size as usize;
    let mut seen = HashSet::new();
    while let Some((fsb, want)) = stack.pop() {
        if !seen.insert(fsb) || seen.len() > MAX_BLOCKS {
            continue;
        }
        let Some(at) = sb.fsb_byte(fsb) else {
            w.bad += 1;
            continue;
        };
        let mut b = vec![0u8; bs];
        if !read_tolerant(src, at, &mut b).is_complete() {
            w.bad += 1;
            continue;
        }
        let magic = if sb.has_crc() { b"BMA3" } else { b"BMAP" };
        let lvl = be16(&b, 4).unwrap_or(u16::MAX);
        let n = usize::from(be16(&b, 6).unwrap_or(0));
        let mut ok = &b[0..4] == magic && lvl == want;
        if ok && sb.has_crc() {
            ok = be64(&b, 24) == Some(at >> 9)
                && b[40..56] == sb.meta_uuid
                && be64(&b, 56) == Some(owner)
                && crc::verify(&b, 64) == Some(true);
        }
        if !ok {
            w.bad += 1;
            continue;
        }
        w.blocks += 1;
        if lvl == 0 {
            for i in 0..n.min((bs - hdr) / 16) {
                if let Some(e) = Extent::parse(&b[hdr + 16 * i..]) {
                    out.push(e);
                }
            }
        } else {
            let maxrecs = (bs - hdr) / 16;
            let ptrs = hdr + maxrecs * 8;
            for i in (0..n.min(maxrecs)).rev() {
                if let Some(p) = be64(&b, ptrs + 8 * i) {
                    stack.push((p, lvl - 1));
                }
            }
        }
    }
    (out, w)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extent_record_fields() {
        // A start block with bits on both sides of the 64-bit word split.
        const START: u64 = (3 << 43) | 0x2345_6789;
        // offset 5, start `START`, count 7, written.
        let l0: u64 = (5u64 << 9) | (START >> 43);
        let l1: u64 = ((START & ((1 << 43) - 1)) << 21) | 7;
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&l0.to_be_bytes());
        b[8..].copy_from_slice(&l1.to_be_bytes());
        assert_eq!(Extent::parse(&b), Some(Extent { offset: 5, start: START, count: 7, unwritten: false }));
    }
}
