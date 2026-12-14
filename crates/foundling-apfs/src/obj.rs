//! Object headers and checksums (Apple File System Reference, "Objects").

use crate::{le32, le64};

/// Object types (the low 16 bits of `o_type`).
pub(crate) mod ty {
    pub const NX_SUPERBLOCK: u32 = 0x01;
    pub const BTREE: u32 = 0x02;
    pub const BTREE_NODE: u32 = 0x03;
    pub const SPACEMAN: u32 = 0x05;
    pub const SPACEMAN_CAB: u32 = 0x06;
    pub const SPACEMAN_CIB: u32 = 0x07;
    pub const OMAP: u32 = 0x0b;
    pub const CHECKPOINT_MAP: u32 = 0x0c;
    pub const FS: u32 = 0x0d;
    pub const FSTREE: u32 = 0x0e;
    pub const SNAPMETATREE: u32 = 0x10;
    pub const OMAP_SNAPSHOT_TREE_SUBTYPE: u32 = 0x13;
    pub const SPACEMAN_FREE_QUEUE: u32 = 0x09;
}

/// `o_type` storage flags.
pub(crate) const OBJ_PHYSICAL: u32 = 0x4000_0000;
pub(crate) const OBJ_ENCRYPTED: u32 = 0x1000_0000;

/// Fletcher-64 as APFS uses it: over 32-bit little-endian words of
/// everything after the 8-byte checksum field, modulo 2^32 - 1, stored so
/// that the whole block sums to zero.
pub fn fletcher64(block: &[u8]) -> u64 {
    const M: u64 = 0xFFFF_FFFF;
    let (mut s1, mut s2) = (0u64, 0u64);
    let data = block.get(8..).unwrap_or(&[]);
    for w in data.as_chunks::<4>().0 {
        s1 = (s1 + u64::from(u32::from_le_bytes(*w))) % M;
        s2 = (s2 + s1) % M;
    }
    let c1 = M - ((s1 + s2) % M);
    let c2 = M - ((s1 + c1) % M);
    (c2 << 32) | c1
}

/// Whether a block's stored checksum is right.
pub(crate) fn checksum_ok(block: &[u8]) -> bool {
    block.len() >= 32 && le64(block, 0) == Some(fletcher64(block))
}

/// An object's header (`obj_phys_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ObjHeader {
    pub oid: u64,
    pub xid: u64,
    /// Low 16 bits of `o_type`.
    pub kind: u32,
    /// High 16 bits of `o_type`: storage and other flags.
    pub flags: u32,
    pub subtype: u32,
}

impl ObjHeader {
    pub fn parse(b: &[u8]) -> Option<Self> {
        let t = le32(b, 24)?;
        Some(Self {
            oid: le64(b, 8)?,
            xid: le64(b, 16)?,
            kind: t & 0xFFFF,
            flags: t & 0xFFFF_0000,
            subtype: le32(b, 28)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_block_never_checks() {
        assert!(!checksum_ok(&[0u8; 4096]));
        let mut b = vec![7u8; 4096];
        let c = fletcher64(&b);
        b[..8].copy_from_slice(&c.to_le_bytes());
        assert!(checksum_ok(&b));
        b[100] ^= 1;
        assert!(!checksum_ok(&b));
    }
}
