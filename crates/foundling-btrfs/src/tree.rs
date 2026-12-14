//! Tree blocks: their header, leaf items and node pointers, and walking a
//! tree from its root (Btrfs documentation, "On-disk format": "Tree
//! blocks").
//!
//! A block is only believed when its checksum, its fsid and chunk-tree
//! UUID, its own address and (when reached from a parent) its generation
//! and level all agree; otherwise the next copy is tried, and a block no
//! copy of which checks out is skipped with its subtree.

use std::collections::HashSet;

use foundling_block::{BlockSource, read_tolerant};

use crate::chunk::ChunkMap;
use crate::csum::CsumType;
use crate::{Key, le32, le64};

pub const HEADER: usize = 101;
const ITEM: usize = 25;
const PTR: usize = 33;
/// Deeper trees than this are damage (real ones stay under 8).
pub const MAX_LEVEL: u8 = 8;

/// A tree block header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub fsid: [u8; 16],
    pub bytenr: u64,
    pub chunk_tree_uuid: [u8; 16],
    pub generation: u64,
    pub owner: u64,
    pub nritems: u32,
    pub level: u8,
}

impl Header {
    pub fn parse(b: &[u8]) -> Option<Self> {
        let mut fsid = [0u8; 16];
        fsid.copy_from_slice(b.get(32..48)?);
        let mut ct = [0u8; 16];
        ct.copy_from_slice(b.get(64..80)?);
        Some(Self {
            fsid,
            bytenr: le64(b, 48)?,
            chunk_tree_uuid: ct,
            generation: le64(b, 80)?,
            owner: le64(b, 88)?,
            nritems: le32(b, 96)?,
            level: *b.get(100)?,
        })
    }
}

/// One leaf item: its key and where its data is in the block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item {
    pub key: Key,
    /// Offset of the data from the start of the block.
    pub at: usize,
    pub len: usize,
}

/// A node's pointer to a child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ptr {
    pub key: Key,
    pub blockptr: u64,
    pub generation: u64,
}

/// A checked tree block.
#[derive(Debug, Clone)]
pub struct Block {
    pub header: Header,
    pub data: Vec<u8>,
    /// Where the copy that checked out is on this device.
    pub physical: u64,
}

impl Block {
    /// The leaf's items (in order, data inside the block).
    pub fn items(&self) -> Vec<Item> {
        let b = &self.data;
        let max = (b.len().saturating_sub(HEADER)) / ITEM;
        let n = (self.header.nritems as usize).min(max);
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let p = HEADER + i * ITEM;
            let Some(key) = Key::parse(b, p) else { break };
            let (Some(off), Some(len)) = (le32(b, p + 17), le32(b, p + 21)) else { break };
            let at = HEADER.saturating_add(off as usize);
            let len = len as usize;
            if at.checked_add(len).is_none_or(|e| e > b.len()) {
                continue;
            }
            out.push(Item { key, at, len });
        }
        out
    }

    pub fn item_data(&self, it: &Item) -> &[u8] {
        self.data.get(it.at..it.at + it.len).unwrap_or(&[])
    }

    /// A node's pointers.
    pub fn ptrs(&self) -> Vec<Ptr> {
        let b = &self.data;
        let max = (b.len().saturating_sub(HEADER)) / PTR;
        let n = (self.header.nritems as usize).min(max);
        (0..n)
            .filter_map(|i| {
                let p = HEADER + i * PTR;
                Some(Ptr { key: Key::parse(b, p)?, blockptr: le64(b, p + 17)?, generation: le64(b, p + 25)? })
            })
            .collect()
    }
}

/// What every tree block of this file system must carry.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    pub src: &'a dyn BlockSource,
    pub map: &'a ChunkMap,
    pub nodesize: u32,
    pub csum: CsumType,
    pub fsid: [u8; 16],
    /// The chunk tree's UUID, once known (from the chunk root).
    pub chunk_uuid: Option<[u8; 16]>,
}

/// Why a block wasn't believed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Miss {
    /// No copy is on this device (or no chunk maps the address).
    NotHere,
    /// It couldn't be read.
    Unreadable,
    /// It was read, but doesn't check out (overwritten, or damaged).
    Invalid,
}

impl Reader<'_> {
    /// The tree block at logical `addr`, from the first copy that checks
    /// out. `expect` is (generation, level) when a parent names them.
    pub fn read(&self, addr: u64, expect: Option<(u64, u8)>) -> Result<Block, Miss> {
        let n = self.nodesize as u64;
        let mut miss = Miss::NotHere;
        for copy in 0..self.map.copies(addr) {
            let Some(phys) = self.map.physical(addr, n, copy) else { continue };
            let mut data = vec![0u8; self.nodesize as usize];
            if !read_tolerant(self.src, phys, &mut data).is_complete() {
                miss = Miss::Unreadable;
                continue;
            }
            match self.check(&data, addr, expect) {
                Some(header) => return Ok(Block { header, data, physical: phys }),
                None => miss = Miss::Invalid,
            }
        }
        Err(miss)
    }

    /// Whether `data` is a valid tree block at `addr`.
    pub fn check(&self, data: &[u8], addr: u64, expect: Option<(u64, u8)>) -> Option<Header> {
        let h = Header::parse(data)?;
        if h.bytenr != addr || h.fsid != self.fsid || self.chunk_uuid.is_some_and(|u| u != h.chunk_tree_uuid) {
            return None;
        }
        if h.level >= MAX_LEVEL {
            return None;
        }
        if let Some((generation, level)) = expect
            && (h.generation != generation || h.level != level)
        {
            return None;
        }
        self.csum.matches(&data[32..], &data[..32]).then_some(h)
    }

    /// Visit every leaf of the tree rooted at `root` (with `level` and
    /// `generation` when known). Subtrees that don't check out are counted
    /// in the result and skipped. `seen` stops loops and repeated work
    /// across walks.
    pub fn walk(
        &self,
        root: u64,
        expect: Option<(u64, u8)>,
        seen: &mut HashSet<u64>,
        leaf: &mut dyn FnMut(&Block),
    ) -> WalkStats {
        let mut stats = WalkStats::default();
        let mut stack: Vec<(u64, Option<(u64, u8)>)> = vec![(root, expect)];
        while let Some((addr, expect)) = stack.pop() {
            if !seen.insert(addr) {
                continue;
            }
            let b = match self.read(addr, expect) {
                Ok(b) => b,
                Err(m) => {
                    match m {
                        Miss::NotHere => stats.not_here += 1,
                        Miss::Unreadable => stats.unreadable += 1,
                        Miss::Invalid => stats.invalid += 1,
                    }
                    continue;
                }
            };
            stats.blocks += 1;
            if b.header.level == 0 {
                leaf(&b);
            } else {
                // Pushed in reverse so leaves come out in key order.
                for p in b.ptrs().into_iter().rev() {
                    stack.push((p.blockptr, Some((p.generation, b.header.level - 1))));
                }
            }
        }
        stats
    }

    /// The leaf that would hold `key` in the tree at `root`, and the index
    /// of the last item at or before `key` in it.
    pub fn search(&self, root: u64, expect: Option<(u64, u8)>, key: Key) -> Option<(Block, Option<usize>)> {
        let mut addr = root;
        let mut expect = expect;
        for _ in 0..=MAX_LEVEL {
            let b = self.read(addr, expect).ok()?;
            if b.header.level == 0 {
                let items = b.items();
                let i = items.partition_point(|it| it.key <= key);
                return Some((b, i.checked_sub(1)));
            }
            let ptrs = b.ptrs();
            let i = ptrs.partition_point(|p| p.key <= key).checked_sub(1)?;
            addr = ptrs[i].blockptr;
            expect = Some((ptrs[i].generation, b.header.level - 1));
        }
        None
    }
}

/// What a walk read and skipped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WalkStats {
    pub blocks: u64,
    pub not_here: u64,
    pub unreadable: u64,
    pub invalid: u64,
}

impl WalkStats {
    pub fn add(&mut self, o: WalkStats) {
        self.blocks += o.blocks;
        self.not_here += o.not_here;
        self.unreadable += o.unreadable;
        self.invalid += o.invalid;
    }

    pub fn skipped(&self) -> u64 {
        self.not_here + self.unreadable + self.invalid
    }
}
