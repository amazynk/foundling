//! dm-thin pool metadata and data, written from the kernel's
//! `thin-provisioning.rst` and the persistent-data on-disk format
//! (superblock in block 0, B-tree nodes with a CRC-32C XORed with a
//! constant, a two-level mapping tree, the device-details tree),
//! independently of `foundling-raid`'s reader. The space maps are left
//! empty: a reader doesn't need them.

use std::collections::HashMap;

/// Metadata block size.
pub const BLOCK: usize = 4096;
/// The kernel's B-tree nodes hold this many 8-byte values.
pub const KERNEL_FANOUT: usize = 252;

/// The kernel's `crc32c(~0, …)`: reflected 0x82F63B78, bit by bit, with no
/// final inversion; then XORed with `xor`.
pub fn dm_csum(data: &[u8], xor: u32) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82f6_3b78 } else { c >> 1 };
        }
    }
    c ^ xor
}

pub(crate) fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

pub(crate) fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

/// Metadata blocks being written: block 0 is kept for the superblock.
#[derive(Debug, Default)]
pub struct Blocks {
    pub blocks: Vec<Vec<u8>>,
}

/// A B-tree node or leaf the writer put down: its block, the keys it
/// covers (from its first key up to the next node's first, exclusive;
/// `u64::MAX` for the last) and whether it's a leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeAt {
    pub block: u64,
    pub from: u64,
    pub to: u64,
    pub leaf: bool,
}

impl Blocks {
    pub fn new() -> Self {
        Self { blocks: vec![vec![0u8; BLOCK]] }
    }

    fn alloc(&mut self) -> u64 {
        self.blocks.push(vec![0u8; BLOCK]);
        (self.blocks.len() - 1) as u64
    }

    /// One B-tree node: header (csum, flags, blocknr, nr_entries,
    /// max_entries, value_size, padding), `max` keys, then the values.
    fn node(&mut self, leaf: bool, max: usize, entries: &[(u64, Vec<u8>)], vsize: usize) -> u64 {
        let at = self.alloc();
        let b = &mut self.blocks[at as usize];
        put32(b, 4, if leaf { 2 } else { 1 });
        put64(b, 8, at);
        put32(b, 16, entries.len() as u32);
        put32(b, 20, max as u32);
        put32(b, 24, vsize as u32);
        for (i, (k, v)) in entries.iter().enumerate() {
            put64(b, 32 + 8 * i, *k);
            let o = 32 + 8 * max + vsize * i;
            b[o..o + vsize].copy_from_slice(v);
        }
        let c = dm_csum(&b[4..], 121_107);
        put32(b, 0, c);
        at
    }

    /// A B-tree of `entries` (sorted by key), `fanout` entries a node at
    /// most. Returns its root and every node written.
    pub fn btree(&mut self, entries: &[(u64, Vec<u8>)], vsize: usize, fanout: usize) -> (u64, Vec<NodeAt>) {
        assert!(fanout >= 2 && 32 + fanout * (8 + vsize) <= BLOCK);
        let mut nodes = Vec::new();
        if entries.is_empty() {
            let at = self.node(true, fanout, &[], vsize);
            nodes.push(NodeAt { block: at, from: 0, to: u64::MAX, leaf: true });
            return (at, nodes);
        }
        let mut level: Vec<(u64, u64)> = Vec::new(); // (first key, block)
        for group in entries.chunks(fanout) {
            let at = self.node(true, fanout, group, vsize);
            level.push((group[0].0, at));
        }
        let mut leaf = true;
        loop {
            for (i, &(k, at)) in level.iter().enumerate() {
                let to = level.get(i + 1).map_or(u64::MAX, |n| n.0);
                nodes.push(NodeAt { block: at, from: k, to, leaf });
            }
            if level.len() == 1 {
                return (level[0].1, nodes);
            }
            leaf = false;
            let mut up = Vec::new();
            for group in level.chunks(fanout) {
                let e: Vec<(u64, Vec<u8>)> = group.iter().map(|&(k, b)| (k, b.to_le_bytes().to_vec())).collect();
                let at = self.node(false, fanout, &e, 8);
                up.push((group[0].0, at));
            }
            level = up;
        }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.blocks.concat()
    }
}

/// A thin pool to write.
#[derive(Debug, Clone)]
pub struct PoolSpec {
    /// Data block size in sectors.
    pub chunk_sectors: u32,
    /// Thin devices: (id, [(virtual block, data block)]).
    pub devices: Vec<(u64, Vec<(u64, u64)>)>,
    /// Entries per B-tree node (the kernel's is [`KERNEL_FANOUT`]; small
    /// ones make deep trees out of few blocks).
    pub fanout: usize,
    pub transaction: u64,
    /// Data blocks in the pool.
    pub data_blocks: u64,
}

/// What [`metadata`] wrote.
#[derive(Debug, Clone)]
pub struct Written {
    pub bytes: Vec<u8>,
    /// Each device's mapping-tree nodes.
    pub nodes: HashMap<u64, Vec<NodeAt>>,
    /// The top-level tree's nodes (device id → tree).
    pub top: Vec<NodeAt>,
}

/// A pool's metadata device.
pub fn metadata(spec: &PoolSpec) -> Written {
    let mut m = Blocks::new();
    let mut tops = Vec::new();
    let mut details = Vec::new();
    let mut nodes = HashMap::new();
    let mut devices = spec.devices.clone();
    devices.sort_by_key(|d| d.0);
    for (id, map) in &devices {
        let mut map = map.clone();
        map.sort_unstable();
        // Value: data block << 24 | the time it was provisioned.
        let e: Vec<(u64, Vec<u8>)> = map.iter().map(|&(v, d)| (v, ((d << 24) | 1).to_le_bytes().to_vec())).collect();
        let (root, n) = m.btree(&e, 8, spec.fanout);
        nodes.insert(*id, n);
        tops.push((*id, root.to_le_bytes().to_vec()));
        // mapped_blocks, transaction_id, creation_time, snapshotted_time.
        let mut d = vec![0u8; 24];
        put64(&mut d, 0, map.len() as u64);
        put64(&mut d, 8, spec.transaction);
        put32(&mut d, 16, 1);
        put32(&mut d, 20, 1);
        details.push((*id, d));
    }
    let (mapping_root, top) = m.btree(&tops, 8, spec.fanout);
    let (details_root, _) = m.btree(&details, 24, spec.fanout.min(126));
    let nr = m.blocks.len() as u64;
    let sb = &mut m.blocks[0];
    put64(sb, 8, 0);
    sb[16..32].copy_from_slice(b"thin-pool-uuid!!");
    put64(sb, 32, 27_022_010);
    put32(sb, 40, 2);
    put32(sb, 44, 1);
    put64(sb, 48, spec.transaction);
    put64(sb, 320, mapping_root);
    put64(sb, 328, details_root);
    put32(sb, 336, spec.chunk_sectors);
    put32(sb, 340, 8);
    put64(sb, 344, nr);
    let c = dm_csum(&sb[4..], 160_774);
    put32(sb, 0, c);
    Written { bytes: m.into_bytes(), nodes, top }
}

/// Provision thin volumes: each chunk of each volume that isn't all
/// zeros gets a data block (chunks with the same bytes share one, as a
/// thin snapshot shares its origin's), allocated back to front so data
/// blocks don't follow virtual ones. Returns each volume's mappings and
/// the pool's data.
pub fn provision(volumes: &[&[u8]], chunk: usize) -> (Vec<Vec<(u64, u64)>>, Vec<u8>) {
    let mut chunks: Vec<&[u8]> = Vec::new();
    let mut seen: HashMap<&[u8], u64> = HashMap::new();
    let mut maps = vec![Vec::new(); volumes.len()];
    for (vi, vol) in volumes.iter().enumerate().rev() {
        for (ci, c) in vol.chunks(chunk).enumerate().rev() {
            if c.iter().all(|&b| b == 0) {
                continue;
            }
            let d = *seen.entry(c).or_insert_with(|| {
                chunks.push(c);
                (chunks.len() - 1) as u64
            });
            maps[vi].push((ci as u64, d));
        }
    }
    let mut data = vec![0u8; chunks.len() * chunk];
    for (i, c) in chunks.iter().enumerate() {
        data[i * chunk..i * chunk + c.len()].copy_from_slice(c);
    }
    (maps, data)
}
