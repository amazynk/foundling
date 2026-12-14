//! dm-cache metadata, written from the kernel's `cache.rst` and the
//! persistent-data on-disk format (superblock; the mapping array, cache
//! block → origin block << 16 | flags; format 2's dirty bitset, an array
//! of 64-bit words), independently of `foundling-raid`'s reader. Space
//! maps and policy hints are left empty.

use crate::thin::{BLOCK, Blocks, NodeAt, dm_csum, put32, put64};

/// What to write.
#[derive(Debug, Clone)]
pub struct CacheSpec {
    /// Metadata format: 1 (dirty flags in the mapping) or 2 (a bitset).
    pub version: u32,
    pub block_sectors: u32,
    pub cache_blocks: u32,
    /// (cache block, origin block, dirty).
    pub mappings: Vec<(u64, u64, bool)>,
    /// Values per array block (the kernel's is 509) and entries per B-tree
    /// node: small ones make deep structures out of few blocks.
    pub array_max: usize,
    pub fanout: usize,
}

/// What [`metadata`] wrote.
#[derive(Debug, Clone)]
pub struct Written {
    pub bytes: Vec<u8>,
    /// The mapping array's blocks, in index order.
    pub array_blocks: Vec<u64>,
    pub tree: Vec<NodeAt>,
}

/// An array: blocks of `max` 8-byte values (header: csum, max_entries,
/// nr_entries, value_size, blocknr), under a B-tree from block index to
/// block. Returns the tree's root, the array blocks and the tree's nodes.
fn array(m: &mut Blocks, values: &[u64], max: usize, fanout: usize) -> (u64, Vec<u64>, Vec<NodeAt>) {
    assert!(max > 0 && 24 + 8 * max <= BLOCK);
    let mut entries = Vec::new();
    let mut blocks = Vec::new();
    for (i, group) in values.chunks(max).enumerate() {
        m.blocks.push(vec![0u8; BLOCK]);
        let at = (m.blocks.len() - 1) as u64;
        let b = &mut m.blocks[at as usize];
        put32(b, 4, max as u32);
        put32(b, 8, group.len() as u32);
        put32(b, 12, 8);
        put64(b, 16, at);
        for (k, v) in group.iter().enumerate() {
            put64(b, 24 + 8 * k, *v);
        }
        let c = dm_csum(&b[4..], 595_846_735);
        put32(b, 0, c);
        entries.push((i as u64, at.to_le_bytes().to_vec()));
        blocks.push(at);
    }
    let (root, nodes) = m.btree(&entries, 8, fanout);
    (root, blocks, nodes)
}

/// A cache's metadata device.
pub fn metadata(spec: &CacheSpec) -> Written {
    let mut m = Blocks::new();
    let n = spec.cache_blocks as usize;
    let mut map = vec![0u64; n];
    let mut dirty = vec![0u64; n.div_ceil(64)];
    for &(c, o, d) in &spec.mappings {
        let flags = 1 | if d && spec.version == 1 { 2 } else { 0 };
        map[c as usize] = (o << 16) | flags;
        if d {
            dirty[c as usize / 64] |= 1 << (c % 64);
        }
    }
    let (mapping_root, array_blocks, tree) = array(&mut m, &map, spec.array_max, spec.fanout);
    let dirty_root = if spec.version >= 2 { array(&mut m, &dirty, spec.array_max, spec.fanout).0 } else { 0 };
    let sb = &mut m.blocks[0];
    sb[16..32].copy_from_slice(b"cache-pool-uuid!");
    put64(sb, 32, 1_623_043); // 06142003 octal
    put32(sb, 40, spec.version);
    sb[44..47].copy_from_slice(b"smq");
    put32(sb, 60, 4);
    put64(sb, 192, mapping_root);
    put32(sb, 232, spec.block_sectors);
    put32(sb, 236, 8);
    put32(sb, 240, spec.cache_blocks);
    for (i, v) in [2u32, 0, 0].iter().enumerate() {
        put32(sb, 272 + 4 * i, *v);
    }
    put64(sb, 284, dirty_root);
    let c = dm_csum(&sb[4..], 9_031_977);
    put32(sb, 0, c);
    Written { bytes: m.into_bytes(), array_blocks, tree }
}
