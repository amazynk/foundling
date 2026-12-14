//! Block group descriptors: where each group's bitmaps and inode table are.

use crate::crc::{crc16, crc32c};
use crate::sb::{Superblock, feature};
use crate::{le16, le32};

pub const INODE_UNINIT: u16 = 0x1;
pub const BLOCK_UNINIT: u16 = 0x2;
pub const ITABLE_ZEROED: u16 = 0x4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GroupDesc {
    pub block_bitmap: u64,
    pub inode_bitmap: u64,
    pub inode_table: u64,
    pub flags: u16,
    pub itable_unused: u32,
    /// The descriptor's own checksum matched (`None` without checksums).
    pub checksum_ok: Option<bool>,
}

impl GroupDesc {
    /// Parse descriptor `group` from its on-disk bytes.
    pub fn parse(sb: &Superblock, group: u32, d: &[u8]) -> Self {
        let g = |o| u64::from(le32(d, o).unwrap_or(0));
        let h = |o| u32::from(le16(d, o).unwrap_or(0));
        let wide = sb.is_64bit() && d.len() >= 64;
        let hi = |o| if wide { g(o) << 32 } else { 0 };
        let hi16 = |o| if wide { h(o) << 16 } else { 0 };
        Self {
            block_bitmap: g(0x0) | hi(0x20),
            inode_bitmap: g(0x4) | hi(0x24),
            inode_table: g(0x8) | hi(0x28),
            flags: le16(d, 0x12).unwrap_or(0),
            itable_unused: h(0x1C) | hi16(0x32),
            checksum_ok: checksum(sb, group, d).map(|c| Some(c) == le16(d, 0x1E)),
        }
    }

    /// Whether the descriptor's uninit flags can be trusted (they only
    /// mean something with group checksums).
    pub fn flags_meaningful(sb: &Superblock) -> bool {
        sb.metadata_csum() || sb.has_ro(feature::RO_GDT_CSUM)
    }
}

/// The checksum a descriptor should carry, if the volume uses them.
fn checksum(sb: &Superblock, group: u32, d: &[u8]) -> Option<u16> {
    const CSUM_AT: usize = 0x1E;
    if d.len() < 32 {
        return None;
    }
    if sb.metadata_csum() {
        let mut c = crc32c(sb.csum_seed(), &group.to_le_bytes());
        c = crc32c(c, &d[..CSUM_AT]);
        c = crc32c(c, &[0, 0]);
        c = crc32c(c, &d[CSUM_AT + 2..]);
        Some((c & 0xFFFF) as u16)
    } else if sb.has_ro(feature::RO_GDT_CSUM) {
        let mut c = crc16(!0, &sb.uuid);
        c = crc16(c, &group.to_le_bytes());
        c = crc16(c, &d[..CSUM_AT]);
        if d.len() > CSUM_AT + 2 {
            c = crc16(c, &d[CSUM_AT + 2..]);
        }
        Some(c)
    } else {
        None
    }
}

/// The volume blocks holding the group descriptor table, in order, when
/// the superblock in group `sb_group` is used. Backups keep their table
/// right after them; `meta_bg` spreads it over the groups.
pub fn table_blocks(sb: &Superblock, sb_group: u64) -> Vec<u64> {
    let per_block = sb.block_size() / sb.desc_size();
    let count = sb.group_count().div_ceil(per_block.max(1));
    let first = sb.group_first_block(sb_group) + 1;
    // With 1 KiB blocks, the primary superblock is block 1 and its table
    // starts at block 2; group_first_block(0) is already 1.
    let meta = if sb.has_incompat(feature::INCOMPAT_META_BG) { u64::from(sb.first_meta_bg) } else { u64::MAX };
    (0..count)
        .map(|i| {
            if i < meta {
                first + i
            } else {
                // Meta group i's descriptors live in the first group of
                // the meta group (or its backups in the second and last).
                let g = i * per_block;
                let g = match sb_group {
                    0 => g,
                    _ => g + 1,
                };
                sb.group_first_block(g) + u64::from(sb.group_has_super(g))
            }
        })
        .collect()
}
