//! HFS+ B-tree files (catalog, extents overflow, attributes): nodes, their
//! records, and the leftovers deleted records leave behind.
//!
//! A node is a descriptor (14 bytes), records packed from the front, and a
//! table of record offsets growing back from the end. Deleting a record
//! moves the ones after it down, so the bytes between the new end of the
//! records and the offset table (the node's *slack*) still hold what was
//! there before. A node left empty is freed in the tree's map, its content
//! untouched.

use foundling_block::{BlockSource, read_tolerant};

use crate::header::{Extent, ForkData};
use crate::{be16, be32};

/// Node kinds in the descriptor.
pub const LEAF: i8 = -1;
pub const INDEX: i8 = 0;
pub const HEADER: i8 = 1;
pub const MAP: i8 = 2;
pub const DESCRIPTOR_LEN: usize = 14;

/// A node's descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Descriptor {
    pub flink: u32,
    pub blink: u32,
    pub kind: i8,
    pub height: u8,
    pub records: u16,
}

impl Descriptor {
    pub fn parse(b: &[u8]) -> Option<Self> {
        Some(Self {
            flink: be32(b, 0)?,
            blink: be32(b, 4)?,
            kind: *b.get(8)? as i8,
            height: *b.get(9)?,
            records: be16(b, 10)?,
        })
    }
}

/// The record offsets of a node (one more than its records: the last is
/// where free space starts), if they're consistent: the first at 14,
/// strictly increasing, even, and clear of the offset table.
pub fn record_offsets(node: &[u8], records: u16) -> Option<Vec<usize>> {
    let ns = node.len();
    let n = usize::from(records);
    let table = ns.checked_sub(2 * (n + 1))?;
    let mut v = Vec::with_capacity(n + 1);
    for i in 0..=n {
        v.push(usize::from(be16(node, ns - 2 * (i + 1))?));
    }
    let ok = v.first() == Some(&DESCRIPTOR_LEN)
        && v.windows(2).all(|w| w[0] < w[1])
        && v.iter().all(|o| o % 2 == 0)
        && v.last().is_some_and(|&l| l <= table);
    ok.then_some(v)
}

/// A leaf node's descriptor and record offsets, if it looks like a leaf of
/// a tree with this node size: the shape a raw search (journal, free
/// space) accepts.
pub fn leaf_shape(node: &[u8]) -> Option<Vec<usize>> {
    let d = Descriptor::parse(node)?;
    if d.kind != LEAF || d.height != 1 || d.records == 0 || usize::from(d.records) > node.len() / 8 {
        return None;
    }
    record_offsets(node, d.records)
}

/// The header record of a B-tree (record 0 of node 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderRecord {
    pub depth: u16,
    pub root: u32,
    pub leaf_records: u32,
    pub first_leaf: u32,
    pub last_leaf: u32,
    pub node_size: u16,
    pub max_key_len: u16,
    pub total_nodes: u32,
    pub free_nodes: u32,
    pub key_compare: u8,
    pub attributes: u32,
}

impl HeaderRecord {
    pub fn parse(b: &[u8]) -> Option<Self> {
        let o = DESCRIPTOR_LEN;
        Some(Self {
            depth: be16(b, o)?,
            root: be32(b, o + 2)?,
            leaf_records: be32(b, o + 6)?,
            first_leaf: be32(b, o + 10)?,
            last_leaf: be32(b, o + 14)?,
            node_size: be16(b, o + 18)?,
            max_key_len: be16(b, o + 20)?,
            total_nodes: be32(b, o + 22)?,
            free_nodes: be32(b, o + 26)?,
            key_compare: *b.get(o + 37)?,
            attributes: be32(b, o + 38)?,
        })
    }
}

/// A B-tree file on the volume.
#[derive(Debug, Clone)]
pub struct TreeFile {
    /// The file's extents in file order.
    pub extents: Vec<Extent>,
    pub block_size: u64,
    pub node_size: usize,
    pub header: HeaderRecord,
    /// Which nodes are in use, from the header node and map nodes. `None`
    /// if it couldn't be read whole.
    pub map: Option<Vec<u8>>,
    /// Bytes of the file that couldn't be read while opening it.
    pub unreadable: u64,
}

/// More nodes than this is damage (a 4 GiB catalog of 4 KiB nodes).
const MAX_NODES: u32 = 1 << 20;

impl TreeFile {
    /// Open the tree stored in `fork` plus `more` extents (from the extents
    /// overflow file). `None` if its header node is unusable.
    pub fn open(src: &dyn BlockSource, block_size: u64, fork: &ForkData, more: &[Extent]) -> Option<Self> {
        let extents: Vec<Extent> = fork.used_extents().chain(more.iter().copied()).collect();
        let mut t = Self {
            extents,
            block_size,
            node_size: 512,
            header: HeaderRecord::parse(&[0u8; 128])?,
            map: None,
            unreadable: 0,
        };
        let first = t.read(src, 0, 512)?;
        let ns = usize::from(be16(&first, DESCRIPTOR_LEN + 18)?);
        if !ns.is_power_of_two() || !(512..=32768).contains(&ns) {
            return None;
        }
        t.node_size = ns;
        let (node0, complete) = t.read_node(src, 0)?;
        if !complete {
            t.unreadable += ns as u64;
        }
        let d = Descriptor::parse(&node0)?;
        if d.kind != HEADER || d.records < 3 {
            return None;
        }
        t.header = HeaderRecord::parse(&node0)?;
        let file_nodes = (t.file_len() / ns as u64).min(u64::from(MAX_NODES)) as u32;
        t.header.total_nodes = t.header.total_nodes.min(file_nodes);
        // The map: record 2 of the header node, then map nodes.
        let offs = record_offsets(&node0, d.records)?;
        let mut map = node0.get(offs[2]..offs[3])?.to_vec();
        let mut next = d.flink;
        let mut guard = 0;
        let mut whole = complete;
        while next != 0 && (map.len() * 8) < t.header.total_nodes as usize && guard < 4096 {
            guard += 1;
            let Some((m, ok)) = t.read_node(src, next) else {
                whole = false;
                break;
            };
            let Some(md) = Descriptor::parse(&m).filter(|d| d.kind == MAP && d.records >= 1) else {
                whole = false;
                break;
            };
            let Some(o) = record_offsets(&m, md.records) else {
                whole = false;
                break;
            };
            whole &= ok;
            map.extend_from_slice(m.get(o[0]..o[1]).unwrap_or(&[]));
            next = md.flink;
        }
        if whole && map.len() * 8 >= t.header.total_nodes as usize {
            t.map = Some(map);
        }
        Some(t)
    }

    pub fn file_len(&self) -> u64 {
        self.extents.iter().map(|e| u64::from(e.count) * self.block_size).sum()
    }

    pub fn total_nodes(&self) -> u32 {
        self.header.total_nodes
    }

    /// Whether node `n` is in use, if the map says.
    pub fn in_use(&self, n: u32) -> Option<bool> {
        let m = self.map.as_ref()?;
        let byte = m.get((n / 8) as usize)?;
        Some(byte & (0x80 >> (n % 8)) != 0)
    }

    /// The volume offset of file byte `pos`, and how many bytes from there
    /// are contiguous on the volume.
    pub fn vol_offset(&self, pos: u64) -> Option<(u64, u64)> {
        let mut base = 0u64;
        for e in &self.extents {
            let len = u64::from(e.count) * self.block_size;
            if pos < base + len {
                return Some((u64::from(e.start) * self.block_size + (pos - base), base + len - pos));
            }
            base += len;
        }
        None
    }

    /// Read `len` bytes of the file from `pos`; `None` if any is unreadable
    /// or past the file's end.
    pub fn read(&self, src: &dyn BlockSource, pos: u64, len: usize) -> Option<Vec<u8>> {
        let (b, ok) = self.read_tolerant(src, pos, len)?;
        ok.then_some(b)
    }

    /// Read `len` bytes of the file from `pos`, zero-filling what can't be
    /// read; the flag says whether all of it could. `None` past the end.
    pub fn read_tolerant(&self, src: &dyn BlockSource, pos: u64, len: usize) -> Option<(Vec<u8>, bool)> {
        let mut out = vec![0u8; len];
        let mut done = 0usize;
        let mut ok = true;
        while done < len {
            let (at, run) = self.vol_offset(pos + done as u64)?;
            let k = (run.min((len - done) as u64)) as usize;
            ok &= read_tolerant(src, at, &mut out[done..done + k]).is_complete();
            done += k;
        }
        Some((out, ok))
    }

    /// Node `n` (zero-filled where unreadable) and whether it was all read.
    pub fn read_node(&self, src: &dyn BlockSource, n: u32) -> Option<(Vec<u8>, bool)> {
        self.read_tolerant(src, u64::from(n) * self.node_size as u64, self.node_size)
    }

    /// The volume offset of byte `at` of node `n`.
    pub fn node_byte_offset(&self, n: u32, at: usize) -> Option<u64> {
        self.vol_offset(u64::from(n) * self.node_size as u64 + at as u64).map(|v| v.0)
    }

    /// The leaf chain from the first leaf: the nodes that hold the live
    /// records. Stops at a cycle, a node that isn't a leaf, or the map
    /// saying a node is free.
    pub fn leaf_chain(&self, src: &dyn BlockSource) -> Vec<u32> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut n = self.header.first_leaf;
        while n != 0 && n < self.total_nodes() && seen.insert(n) {
            if self.in_use(n) == Some(false) {
                break;
            }
            let Some((node, _)) = self.read_node(src, n) else { break };
            let Some(d) = Descriptor::parse(&node) else { break };
            if d.kind != LEAF {
                break;
            }
            out.push(n);
            n = d.flink;
        }
        out
    }
}

/// Records in `node` past its live ones: candidates in its slack, found by
/// `carve` (which returns a record's length if one starts at the given
/// bytes). Positions are node offsets.
pub fn carve_region(
    node: &[u8],
    from: usize,
    to: usize,
    carve: &dyn Fn(&[u8]) -> Option<usize>,
) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut p = from.next_multiple_of(2);
    let to = to.min(node.len());
    while p + 8 <= to {
        match carve(&node[p..to]) {
            Some(len) if len >= 8 && p + len <= to => {
                out.push((p, len));
                p += len;
            }
            _ => p += 2,
        }
    }
    out
}
