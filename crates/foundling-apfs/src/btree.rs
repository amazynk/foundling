//! B-tree nodes (Apple File System Reference, "B-Trees").
//!
//! Every tree in APFS (object maps, file-system trees, snapshot metadata,
//! free queues) uses one node format: a header, a table of contents, keys
//! growing up from it and values growing down from the end of the node (or
//! from the `btree_info_t` at the end of a root node).

use std::collections::HashSet;
use std::ops::{ControlFlow, Range};

use crate::obj::{ObjHeader, checksum_ok, ty};
use crate::{le16, le32, le64};

pub(crate) const BTNODE_ROOT: u16 = 0x1;
pub(crate) const BTNODE_LEAF: u16 = 0x2;
pub(crate) const BTNODE_FIXED_KV_SIZE: u16 = 0x4;
const BTREE_INFO_LEN: usize = 40;
const NODE_HEADER_LEN: usize = 56;
/// Deeper trees than this are corruption (a full-size APFS tree is under 10).
const MAX_DEPTH: u16 = 16;

/// `btree_info_t`, at the end of a root node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BtreeInfo {
    pub key_size: u32,
    pub val_size: u32,
    pub node_count: u64,
}

/// A parsed node, borrowing its block.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Node<'a> {
    pub b: &'a [u8],
    pub header: ObjHeader,
    pub flags: u16,
    pub level: u16,
    pub nkeys: u32,
    toc: usize,
    keys: usize,
    vals_end: usize,
    /// Key and value sizes for fixed-size trees.
    fixed: Option<(usize, usize)>,
}

impl<'a> Node<'a> {
    /// Parse a node. `fixed` gives a fixed-size tree's key and value sizes
    /// when this node isn't the root (only the root says).
    pub fn parse(b: &'a [u8], fixed: Option<(usize, usize)>) -> Option<Self> {
        let header = ObjHeader::parse(b)?;
        if header.kind != ty::BTREE && header.kind != ty::BTREE_NODE {
            return None;
        }
        let flags = le16(b, 32)?;
        let level = le16(b, 34)?;
        let nkeys = le32(b, 36)?;
        let toc_off = usize::from(le16(b, 40)?);
        let toc_len = usize::from(le16(b, 42)?);
        let toc = NODE_HEADER_LEN + toc_off;
        let keys = toc + toc_len;
        let vals_end = if flags & BTNODE_ROOT != 0 { b.len().checked_sub(BTREE_INFO_LEN)? } else { b.len() };
        if keys > vals_end || level > MAX_DEPTH || (level == 0) != (flags & BTNODE_LEAF != 0) {
            return None;
        }
        let mut node = Self { b, header, flags, level, nkeys, toc, keys, vals_end, fixed: None };
        if flags & BTNODE_FIXED_KV_SIZE != 0 {
            let sizes = match node.info() {
                Some(i) if flags & BTNODE_ROOT != 0 => (i.key_size as usize, i.val_size as usize),
                _ => fixed?,
            };
            if sizes.0 == 0 || sizes.0 > 256 || sizes.1 > 256 {
                return None;
            }
            node.fixed = Some(sizes);
        }
        let entry = if node.fixed.is_some() { 4 } else { 8 };
        if (nkeys as usize).checked_mul(entry)? > toc_len {
            return None;
        }
        Some(node)
    }

    pub fn is_leaf(&self) -> bool {
        self.level == 0
    }

    /// The tree's `btree_info_t`, if this is a root node.
    pub fn info(&self) -> Option<BtreeInfo> {
        if self.flags & BTNODE_ROOT == 0 {
            return None;
        }
        let o = self.b.len().checked_sub(BTREE_INFO_LEN)?;
        Some(BtreeInfo {
            key_size: le32(self.b, o + 8)?,
            val_size: le32(self.b, o + 12)?,
            node_count: le64(self.b, o + 32)?,
        })
    }

    pub fn fixed_sizes(&self) -> Option<(usize, usize)> {
        self.fixed
    }

    /// Entry `i`'s key and value as byte ranges of the node. A value with
    /// no data (a free-queue "ghost") is an empty range.
    pub fn entry(&self, i: u32) -> Option<(Range<usize>, Range<usize>)> {
        if i >= self.nkeys {
            return None;
        }
        let (k_off, k_len, v_off, v_len) = match self.fixed {
            Some((ks, vs)) => {
                let e = self.toc + 4 * i as usize;
                let vlen = if self.is_leaf() { vs } else { 8 };
                (usize::from(le16(self.b, e)?), ks, le16(self.b, e + 2)?, vlen)
            }
            None => {
                let e = self.toc + 8 * i as usize;
                (
                    usize::from(le16(self.b, e)?),
                    usize::from(le16(self.b, e + 2)?),
                    le16(self.b, e + 4)?,
                    usize::from(le16(self.b, e + 6)?),
                )
            }
        };
        let k_start = self.keys + k_off;
        let k = k_start..k_start.checked_add(k_len)?;
        if k.end > self.vals_end {
            return None;
        }
        let v = if v_off == 0xFFFF {
            0..0
        } else {
            let start = self.vals_end.checked_sub(usize::from(v_off))?;
            let r = start..start.checked_add(v_len)?;
            if r.start < self.keys || r.end > self.vals_end {
                return None;
            }
            r
        };
        Some((k, v))
    }

    /// Every entry that parses, in order.
    pub fn entries(&self) -> impl Iterator<Item = (Range<usize>, Range<usize>)> + '_ {
        (0..self.nkeys).map_while(|i| self.entry(i))
    }
}

/// Where a tree's nodes are and how to read them.
pub(crate) struct Walker<'r> {
    /// A block by physical address, `None` if unreadable.
    pub read: &'r dyn Fn(u64) -> Option<Vec<u8>>,
    /// A child pointer's block: identity for physical trees, an object-map
    /// lookup for virtual ones.
    pub resolve: &'r dyn Fn(u64) -> Option<u64>,
    /// The node subtype the tree must have (`o_subtype`), if any.
    pub subtype: Option<u32>,
    /// Whether encrypted B-tree nodes (`OBJ_ENCRYPTED`) are permitted
    /// (because the caller's read closure already decrypted them with the VEK).
    pub allow_encrypted: bool,
    /// Stop after this many nodes (the source can't hold more).
    pub max_nodes: u64,
}

/// What a walk saw.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WalkStats {
    pub nodes: u64,
    /// Nodes that couldn't be read, failed their checksum, or weren't the
    /// node they should be.
    pub bad_nodes: u64,
    /// Why, for the log: pointers the object map doesn't resolve, blocks
    /// that couldn't be read, checksums that failed, nodes that don't
    /// parse, and nodes that aren't what the parent said (level, type,
    /// encrypted).
    pub unresolved: u64,
    pub unreadable: u64,
    pub bad_checksum: u64,
    pub malformed: u64,
    pub misplaced: u64,
    pub stopped: bool,
}

impl WalkStats {
    /// The reasons as text, for the log.
    pub fn why(&self) -> String {
        format!(
            "{} not in the object map, {} unreadable, {} checksum failed, {} malformed, {} not the node expected",
            self.unresolved, self.unreadable, self.bad_checksum, self.malformed, self.misplaced
        )
    }
}

/// A node still to visit: its pointer, the level it must have, and the
/// fixed key and value sizes from the root.
type Pending = (u64, Option<u16>, Option<(usize, usize)>);

/// A leaf entry handed to a walk's visitor.
pub(crate) struct Leaf<'n> {
    pub node: &'n Node<'n>,
    pub paddr: u64,
    pub key: &'n [u8],
    pub val: &'n [u8],
    /// Where the value starts in the node.
    pub val_off: usize,
}

impl Walker<'_> {
    /// Visit every leaf entry under `root` (a pointer as the tree's index
    /// nodes hold them). `visit` returning `Break` stops the walk.
    pub fn walk(&self, root: u64, visit: &mut dyn FnMut(&Leaf<'_>) -> ControlFlow<()>) -> WalkStats {
        let mut stats = WalkStats::default();
        let mut seen: HashSet<u64> = HashSet::new();
        // (pointer, level the node must have, fixed sizes from the root)
        let mut stack: Vec<Pending> = vec![(root, None, None)];
        while let Some((ptr, want_level, fixed)) = stack.pop() {
            if stats.nodes >= self.max_nodes {
                stats.stopped = true;
                break;
            }
            let Some(paddr) = (self.resolve)(ptr) else {
                log::trace!("APFS tree walk: object {ptr} isn't in the object map");
                stats.bad_nodes += 1;
                stats.unresolved += 1;
                continue;
            };
            if !seen.insert(paddr) {
                continue;
            }
            stats.nodes += 1;
            let Some(block) = (self.read)(paddr) else {
                log::trace!("APFS tree walk: node at block {paddr} unreadable");
                stats.bad_nodes += 1;
                stats.unreadable += 1;
                continue;
            };
            if !checksum_ok(&block) {
                log::trace!("APFS tree walk: node at block {paddr}: checksum failed");
                stats.bad_nodes += 1;
                stats.bad_checksum += 1;
                continue;
            }
            let Some(node) = Node::parse(&block, fixed) else {
                log::trace!("APFS tree walk: node at block {paddr} doesn't parse");
                stats.bad_nodes += 1;
                stats.malformed += 1;
                continue;
            };
            if want_level.is_some_and(|l| l != node.level)
                || self.subtype.is_some_and(|s| s != node.header.subtype)
                || (!self.allow_encrypted && node.header.flags & crate::obj::OBJ_ENCRYPTED != 0)
            {
                log::trace!("APFS tree walk: node at block {paddr} isn't the node expected (level, type or encrypted)");
                stats.bad_nodes += 1;
                stats.misplaced += 1;
                continue;
            }
            let fixed = node.fixed_sizes();
            if node.is_leaf() {
                for (k, v) in node.entries() {
                    let leaf = Leaf { node: &node, paddr, key: &block[k], val: &block[v.clone()], val_off: v.start };
                    if visit(&leaf).is_break() {
                        stats.stopped = true;
                        return stats;
                    }
                }
            } else {
                // Children in reverse so they're visited in key order.
                let kids: Vec<u64> = node.entries().filter_map(|(_, v)| le64(&block, v.start)).collect();
                for c in kids.into_iter().rev() {
                    stack.push((c, Some(node.level - 1), fixed));
                }
            }
        }
        stats
    }
}
