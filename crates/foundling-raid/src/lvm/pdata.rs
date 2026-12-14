//! Linux's "persistent data" structures, in which dm-thin and dm-cache keep
//! their metadata: 4 KiB blocks, each carrying a CRC-32C (inverted, XORed
//! with a per-kind constant) and its own block number; B-trees of 64-bit
//! keys; and arrays (a B-tree of array blocks). Read-only and bounded:
//! every node is checked before it's used, lookups go at most
//! [`MAX_DEPTH`] levels down, and whole-tree walks visit each block once.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use foundling_block::{BlockSource, SharedSource};

/// Metadata block size: dm-thin and dm-cache only use 4 KiB.
pub const BLOCK: usize = 4096;
/// The B-tree node checksum's XOR.
pub const BTREE_CSUM_XOR: u32 = 121_107;
/// The array block checksum's XOR.
pub const ARRAY_CSUM_XOR: u32 = 595_846_735;
/// B-tree node flags.
pub const INTERNAL_NODE: u32 = 1;
pub const LEAF_NODE: u32 = 2;
/// Persistent-data trees are shallow (a node holds over a hundred
/// entries); deeper than this is damage or a loop.
pub const MAX_DEPTH: usize = 8;
/// Nodes kept in memory per metadata device.
const CACHE_NODES: usize = 2048;

const fn crc32c_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82f6_3b78 } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC32C: [u32; 256] = crc32c_table();

/// CRC-32C (Castagnoli), as usually defined (start and finish inverted).
pub fn crc32c(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c = CRC32C[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// `dm_bm_checksum`: the kernel's raw `crc32c(~0, …)` (not inverted at the
/// end) XORed with a constant.
pub fn checksum(data: &[u8], xor: u32) -> u32 {
    !crc32c(data) ^ xor
}

pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

pub(crate) fn le64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map_or(0, |s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_le_bytes(a)
    })
}

/// A checked B-tree node with 64-bit values (child blocks in internal
/// nodes; whatever the tree holds in leaves).
#[derive(Debug)]
pub struct Node {
    pub leaf: bool,
    pub keys: Vec<u64>,
    pub values: Vec<u64>,
}

/// Parse and check block `at` as a B-tree node with 8-byte values.
pub fn parse_node(b: &[u8], at: u64) -> Result<Node, String> {
    if b.len() != BLOCK {
        return Err("short block".into());
    }
    if checksum(&b[4..], BTREE_CSUM_XOR) != le32(b, 0) {
        return Err(format!("tree node {at} fails its checksum"));
    }
    if le64(b, 8) != at {
        return Err(format!("tree node {at} says it's block {}", le64(b, 8)));
    }
    let flags = le32(b, 4);
    let leaf = match flags {
        INTERNAL_NODE => false,
        LEAF_NODE => true,
        f => return Err(format!("tree node {at} has flags {f:#x}")),
    };
    let (nr, max, vsize) = (le32(b, 16) as usize, le32(b, 20) as usize, le32(b, 24) as usize);
    if vsize != 8 || nr > max || max > (BLOCK - 32) / 16 {
        return Err(format!("tree node {at}: {nr} of {max} entries of {vsize} bytes"));
    }
    if !leaf && nr == 0 {
        return Err(format!("tree node {at} is an empty inner node"));
    }
    let keys: Vec<u64> = (0..nr).map(|i| le64(b, 32 + 8 * i)).collect();
    if keys.windows(2).any(|w| w[0] >= w[1]) {
        return Err(format!("tree node {at}: keys out of order"));
    }
    let base = 32 + 8 * max;
    let values = (0..nr).map(|i| le64(b, base + 8 * i)).collect();
    Ok(Node { leaf, keys, values })
}

/// What a lookup found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Find {
    Found(u64),
    /// Not in the tree: nothing is stored for keys from the one asked
    /// up to `until` (exclusive; `u64::MAX` for "no end").
    Hole {
        until: u64,
    },
    /// The part of the tree that would say is unreadable or damaged, for
    /// keys up to `until` at most.
    Unknown {
        until: u64,
    },
}

/// A metadata device read in 4 KiB blocks, checked nodes cached.
#[derive(Debug)]
pub struct Meta {
    src: SharedSource,
    blocks: u64,
    cache: Mutex<HashMap<u64, Option<Arc<Node>>>>,
}

impl Meta {
    /// `blocks`: how many blocks the metadata says it has; reads stay
    /// below that and the device's end.
    pub fn new(src: SharedSource, blocks: u64) -> Self {
        let blocks = blocks.min(src.len() / BLOCK as u64);
        Self { src, blocks, cache: Mutex::new(HashMap::new()) }
    }

    pub fn blocks(&self) -> u64 {
        self.blocks
    }

    /// Block `at`'s bytes.
    pub fn block(&self, at: u64) -> Result<Vec<u8>, String> {
        if at >= self.blocks {
            return Err(format!("block {at} is past the metadata's end"));
        }
        let mut b = vec![0u8; BLOCK];
        self.src.read_at(at * BLOCK as u64, &mut b).map_err(|e| format!("metadata block {at}: {e}"))?;
        Ok(b)
    }

    /// The checked node in block `at`.
    pub fn node(&self, at: u64) -> Option<Arc<Node>> {
        let mut cache = self.cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(n) = cache.get(&at) {
            return n.clone();
        }
        let n = match self.block(at).and_then(|b| parse_node(&b, at)) {
            Ok(n) => Some(Arc::new(n)),
            Err(e) => {
                log::debug!("persistent data: {e}");
                None
            }
        };
        if cache.len() >= CACHE_NODES {
            cache.clear();
        }
        cache.insert(at, n.clone());
        n
    }

    /// Look `key` up in the tree at `root`.
    pub fn lookup(&self, root: u64, key: u64) -> Find {
        let mut hi = u64::MAX;
        let mut lo = 0u64;
        let mut at = root;
        for _ in 0..MAX_DEPTH {
            let Some(n) = self.node(at) else { return Find::Unknown { until: hi } };
            // A child's keys stay inside the range its parent gave it.
            if n.keys.first().is_some_and(|&k| k < lo) || n.keys.last().is_some_and(|&k| k >= hi) {
                log::debug!("persistent data: tree node {at} has keys outside its parent's range");
                return Find::Unknown { until: hi };
            }
            let i = n.keys.partition_point(|&k| k <= key);
            if n.leaf {
                return match i.checked_sub(1) {
                    Some(j) if n.keys[j] == key => Find::Found(n.values[j]),
                    _ => Find::Hole { until: n.keys.get(i).copied().unwrap_or(hi) },
                };
            }
            let Some(j) = i.checked_sub(1) else {
                return Find::Hole { until: n.keys[0] };
            };
            lo = n.keys[j];
            if let Some(&next) = n.keys.get(j + 1) {
                hi = next;
            }
            at = n.values[j];
        }
        log::debug!("persistent data: tree deeper than {MAX_DEPTH} levels under block {root}");
        Find::Unknown { until: hi }
    }

    /// Every (key, value) of the tree at `root`, in order; `Err` if any
    /// part of it can't be read. At most `limit` entries.
    pub fn walk(&self, root: u64, limit: usize) -> Result<Vec<(u64, u64)>, String> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        self.walk_at(root, 0, u64::MAX, 0, limit, &mut seen, &mut out)?;
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_at(
        &self,
        at: u64,
        lo: u64,
        hi: u64,
        depth: usize,
        limit: usize,
        seen: &mut HashSet<u64>,
        out: &mut Vec<(u64, u64)>,
    ) -> Result<(), String> {
        if depth >= MAX_DEPTH {
            return Err(format!("tree deeper than {MAX_DEPTH} levels"));
        }
        if !seen.insert(at) {
            return Err(format!("tree node {at} is reached twice"));
        }
        let n = self.node(at).ok_or_else(|| format!("tree node {at} is unreadable or damaged"))?;
        if n.keys.first().is_some_and(|&k| k < lo) || n.keys.last().is_some_and(|&k| k >= hi) {
            return Err(format!("tree node {at} has keys outside its parent's range"));
        }
        if n.leaf {
            if out.len().saturating_add(n.keys.len()) > limit {
                return Err(format!("more than {limit} entries"));
            }
            out.extend(n.keys.iter().copied().zip(n.values.iter().copied()));
            return Ok(());
        }
        for (j, (&k, &child)) in n.keys.iter().zip(&n.values).enumerate() {
            let next = n.keys.get(j + 1).copied().unwrap_or(hi);
            self.walk_at(child, k, next, depth + 1, limit, seen, out)?;
        }
        Ok(())
    }

    /// The values of the persistent array at `root` (a tree of array
    /// blocks), by index: at most `len` of them; `Err` if any part can't
    /// be read or doesn't fit.
    pub fn array(&self, root: u64, len: u64) -> Result<Vec<(u64, u64)>, String> {
        let blocks = self.walk(root, (self.blocks as usize).min(1 << 22))?;
        let mut out = Vec::new();
        let mut per: Option<u64> = None;
        let mut seen = HashSet::new();
        for (index, at) in blocks {
            if !seen.insert(at) {
                return Err(format!("array block {at} is used twice"));
            }
            let b = self.block(at)?;
            if checksum(&b[4..], ARRAY_CSUM_XOR) != le32(&b, 0) {
                return Err(format!("array block {at} fails its checksum"));
            }
            if le64(&b, 16) != at {
                return Err(format!("array block {at} says it's block {}", le64(&b, 16)));
            }
            let (max, nr, vsize) = (u64::from(le32(&b, 4)), u64::from(le32(&b, 8)), le32(&b, 12));
            if vsize != 8 || nr > max || max == 0 || max > (BLOCK as u64 - 24) / 8 || *per.get_or_insert(max) != max {
                return Err(format!("array block {at}: {nr} of {max} values of {vsize} bytes"));
            }
            let first = index.checked_mul(max).ok_or("array index overflows")?;
            for i in 0..nr {
                let idx = first + i;
                if idx >= len {
                    break;
                }
                out.push((idx, le64(&b, 24 + 8 * i as usize)));
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_check_value() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
    }
}
