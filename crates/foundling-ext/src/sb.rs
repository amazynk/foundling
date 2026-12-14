//! The superblock: geometry, features and where the backups are.
//!
//! The primary copy sits 1024 bytes into the volume. Copies are kept at the
//! start of block groups 0, 1 and the powers of 3, 5 and 7 (`sparse_super`),
//! or in every group (old ext2), or in the two groups `sparse_super2` names.
//! When the primary is unusable, those are tried. Their places depend on
//! the block size and group size the damaged primary held, so the usual
//! values that `mke2fs` picks are tried.

use foundling_block::diag::{Reason, Rejection};
use foundling_block::{BlockSource, read_tolerant};

use crate::crc::crc32c;
use crate::{le16, le32};

pub const MAGIC: u16 = 0xEF53;
/// Where the primary superblock starts.
pub const PRIMARY_OFFSET: u64 = 1024;
pub const SIZE: usize = 1024;

/// Feature bits this reader cares about.
pub mod feature {
    pub const COMPAT_HAS_JOURNAL: u32 = 0x4;
    pub const COMPAT_DIR_INDEX: u32 = 0x20;
    pub const COMPAT_SPARSE_SUPER2: u32 = 0x200;
    pub const COMPAT_ORPHAN_FILE: u32 = 0x1000;

    pub const INCOMPAT_FILETYPE: u32 = 0x2;
    pub const INCOMPAT_RECOVER: u32 = 0x4;
    pub const INCOMPAT_JOURNAL_DEV: u32 = 0x8;
    pub const INCOMPAT_META_BG: u32 = 0x10;
    pub const INCOMPAT_EXTENTS: u32 = 0x40;
    pub const INCOMPAT_64BIT: u32 = 0x80;
    pub const INCOMPAT_MMP: u32 = 0x100;
    pub const INCOMPAT_FLEX_BG: u32 = 0x200;
    pub const INCOMPAT_EA_INODE: u32 = 0x400;
    pub const INCOMPAT_CSUM_SEED: u32 = 0x2000;
    pub const INCOMPAT_LARGEDIR: u32 = 0x4000;
    pub const INCOMPAT_INLINE_DATA: u32 = 0x8000;
    pub const INCOMPAT_ENCRYPT: u32 = 0x10000;
    pub const INCOMPAT_CASEFOLD: u32 = 0x20000;

    pub const RO_SPARSE_SUPER: u32 = 0x1;
    pub const RO_LARGE_FILE: u32 = 0x2;
    pub const RO_HUGE_FILE: u32 = 0x8;
    pub const RO_GDT_CSUM: u32 = 0x10;
    pub const RO_DIR_NLINK: u32 = 0x20;
    pub const RO_EXTRA_ISIZE: u32 = 0x40;
    pub const RO_BIGALLOC: u32 = 0x200;
    pub const RO_METADATA_CSUM: u32 = 0x400;

    /// Incompatible features whose presence makes a volume ext4 rather
    /// than ext3.
    pub const EXT4_INCOMPAT: u32 = INCOMPAT_EXTENTS
        | INCOMPAT_64BIT
        | INCOMPAT_FLEX_BG
        | INCOMPAT_MMP
        | INCOMPAT_EA_INODE
        | INCOMPAT_CSUM_SEED
        | INCOMPAT_LARGEDIR
        | INCOMPAT_INLINE_DATA
        | INCOMPAT_ENCRYPT
        | INCOMPAT_CASEFOLD;
    pub const EXT4_RO: u32 =
        RO_HUGE_FILE | RO_GDT_CSUM | RO_DIR_NLINK | RO_EXTRA_ISIZE | RO_BIGALLOC | RO_METADATA_CSUM;
}

/// ext2, ext3 or ext4, as Linux would mount it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExtKind {
    Ext2,
    Ext3,
    Ext4,
}

impl std::fmt::Display for ExtKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Ext2 => "ext2",
            Self::Ext3 => "ext3",
            Self::Ext4 => "ext4",
        })
    }
}

/// Why a superblock was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SbError {
    #[error("no ext2/3/4 signature")]
    NoMagic,
    #[error("superblock geometry makes no sense: {0}")]
    Geometry(&'static str),
    #[error("superblock is unreadable")]
    Unreadable,
}

impl SbError {
    /// Why, for the log.
    pub fn rejection(&self) -> Rejection {
        match self {
            Self::NoMagic => Rejection::new(Reason::BadMagic, "no 0xEF53 superblock signature"),
            Self::Geometry("primary superblock claims to be a backup") => {
                Rejection::new(Reason::Inconsistent, "primary superblock claims to be a backup")
            }
            Self::Geometry(g) => Rejection::new(Reason::BadField, *g),
            Self::Unreadable => Rejection::new(Reason::Unreadable, "superblock"),
        }
    }
}

/// The parts of the superblock Foundling uses. Everything is checked
/// against the rest before it's trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub inodes_count: u32,
    pub blocks_count: u64,
    pub first_data_block: u32,
    pub log_block_size: u32,
    pub log_cluster_size: u32,
    pub blocks_per_group: u32,
    pub clusters_per_group: u32,
    pub inodes_per_group: u32,
    pub rev_level: u32,
    pub first_ino: u32,
    pub inode_size: u16,
    pub block_group_nr: u16,
    pub compat: u32,
    pub incompat: u32,
    pub ro_compat: u32,
    pub uuid: [u8; 16],
    pub label: Option<String>,
    pub reserved_gdt_blocks: u16,
    pub journal_inum: u32,
    pub last_orphan: u32,
    pub desc_size: u16,
    pub first_meta_bg: u32,
    pub log_groups_per_flex: u8,
    pub backup_bgs: [u32; 2],
    pub checksum_seed: u32,
    pub orphan_file_inum: u32,
    pub state: u16,
    /// Quota inodes (user, group, project), hidden like the other
    /// inodes the file system keeps for itself.
    pub quota_inums: [u32; 3],
    /// `s_checksum` matched (only meaningful with `metadata_csum`).
    pub checksum_ok: Option<bool>,
}

impl Superblock {
    /// Parse and sanity-check a 1024-byte superblock.
    pub fn parse(b: &[u8]) -> Result<Self, SbError> {
        if b.len() < SIZE || le16(b, 0x38) != Some(MAGIC) {
            return Err(SbError::NoMagic);
        }
        let g = |o| le32(b, o).unwrap_or(0);
        let h = |o| le16(b, o).unwrap_or(0);
        let incompat = g(0x60);
        let rev_level = g(0x4C);
        let blocks_hi = if incompat & feature::INCOMPAT_64BIT != 0 { u64::from(g(0x150)) } else { 0 };
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&b[0x68..0x78]);
        let label_bytes = &b[0x78..0x88];
        let end = label_bytes.iter().position(|&c| c == 0).unwrap_or(16);
        let label = String::from_utf8_lossy(&label_bytes[..end]).trim().to_string();
        let ro_compat = g(0x64);
        let sb = Self {
            inodes_count: g(0x0),
            blocks_count: u64::from(g(0x4)) | blocks_hi << 32,
            first_data_block: g(0x14),
            log_block_size: g(0x18),
            log_cluster_size: g(0x1C),
            blocks_per_group: g(0x20),
            clusters_per_group: g(0x24),
            inodes_per_group: g(0x28),
            rev_level,
            first_ino: if rev_level == 0 { 11 } else { g(0x54) },
            inode_size: if rev_level == 0 { 128 } else { h(0x58) },
            block_group_nr: h(0x5A),
            compat: g(0x5C),
            incompat,
            ro_compat,
            uuid,
            label: (!label.is_empty()).then_some(label),
            reserved_gdt_blocks: h(0xCE),
            journal_inum: g(0xE0),
            last_orphan: g(0xE8),
            desc_size: h(0xFE),
            first_meta_bg: g(0x104),
            log_groups_per_flex: b[0x174],
            backup_bgs: [g(0x24C), g(0x250)],
            checksum_seed: g(0x270),
            orphan_file_inum: g(0x280),
            state: h(0x3A),
            quota_inums: [g(0x240), g(0x244), g(0x26C)],
            checksum_ok: (ro_compat & feature::RO_METADATA_CSUM != 0).then(|| crc32c(!0, &b[..0x3FC]) == g(0x3FC)),
        };
        sb.validate()?;
        Ok(sb)
    }

    fn validate(&self) -> Result<(), SbError> {
        use SbError::Geometry as G;
        if self.log_block_size > 6 {
            return Err(G("block size"));
        }
        if self.ro_compat & feature::RO_BIGALLOC != 0
            && (self.log_cluster_size < self.log_block_size || self.log_cluster_size > self.log_block_size + 16)
        {
            return Err(G("cluster size"));
        }
        if self.blocks_count == 0 || self.blocks_per_group == 0 || self.inodes_per_group == 0 {
            return Err(G("empty"));
        }
        // A group's block bitmap is one block: at most 8 bits per byte.
        let max_per_group = self.block_size() * 8;
        if u64::from(self.clusters_per_group()) > max_per_group || u64::from(self.inodes_per_group) > max_per_group {
            return Err(G("group size"));
        }
        if self.first_data_block > 1 || (self.block_size() > 1024 && self.first_data_block != 0) {
            return Err(G("first data block"));
        }
        let isz = u64::from(self.inode_size);
        if !(128..=self.block_size()).contains(&isz) || !isz.is_power_of_two() {
            return Err(G("inode size"));
        }
        if self.is_64bit() && !(64..=1024).contains(&self.desc_size) {
            return Err(G("descriptor size"));
        }
        if u64::from(self.inodes_count) > u64::from(self.inodes_per_group) * self.group_count() {
            return Err(G("inode count"));
        }
        if self.first_ino < 11 && self.rev_level > 0 {
            return Err(G("first inode"));
        }
        Ok(())
    }

    pub fn block_size(&self) -> u64 {
        1024 << self.log_block_size
    }

    /// Allocation unit: the block, or a cluster of blocks with `bigalloc`.
    pub fn cluster_size(&self) -> u64 {
        if self.has_ro(feature::RO_BIGALLOC) { 1024 << self.log_cluster_size } else { self.block_size() }
    }

    /// Blocks per cluster, as a shift.
    pub fn cluster_shift(&self) -> u32 {
        if self.has_ro(feature::RO_BIGALLOC) { self.log_cluster_size - self.log_block_size } else { 0 }
    }

    pub fn clusters_per_group(&self) -> u32 {
        if self.has_ro(feature::RO_BIGALLOC) { self.clusters_per_group } else { self.blocks_per_group }
    }

    pub fn group_count(&self) -> u64 {
        (self.blocks_count.saturating_sub(u64::from(self.first_data_block))).div_ceil(u64::from(self.blocks_per_group))
    }

    pub fn volume_bytes(&self) -> u64 {
        self.blocks_count.saturating_mul(self.block_size())
    }

    pub fn has_compat(&self, f: u32) -> bool {
        self.compat & f != 0
    }
    pub fn has_incompat(&self, f: u32) -> bool {
        self.incompat & f != 0
    }
    pub fn has_ro(&self, f: u32) -> bool {
        self.ro_compat & f != 0
    }

    pub fn is_64bit(&self) -> bool {
        self.has_incompat(feature::INCOMPAT_64BIT)
    }

    pub fn metadata_csum(&self) -> bool {
        self.has_ro(feature::RO_METADATA_CSUM)
    }

    /// Size of one group descriptor on disk.
    pub fn desc_size(&self) -> u64 {
        if self.is_64bit() { u64::from(self.desc_size) } else { 32 }
    }

    /// The seed every `metadata_csum` checksum starts from.
    pub fn csum_seed(&self) -> u32 {
        if self.has_incompat(feature::INCOMPAT_CSUM_SEED) { self.checksum_seed } else { crc32c(!0, &self.uuid) }
    }

    /// What Linux would call this volume.
    pub fn kind(&self) -> ExtKind {
        if self.incompat & feature::EXT4_INCOMPAT != 0 || self.ro_compat & feature::EXT4_RO != 0 {
            ExtKind::Ext4
        } else if self.has_compat(feature::COMPAT_HAS_JOURNAL) {
            ExtKind::Ext3
        } else {
            ExtKind::Ext2
        }
    }

    /// The first block of group `g`.
    pub fn group_first_block(&self, g: u64) -> u64 {
        u64::from(self.first_data_block) + g * u64::from(self.blocks_per_group)
    }

    /// Whether group `g` holds a superblock backup (and the group
    /// descriptors after it).
    pub fn group_has_super(&self, g: u64) -> bool {
        if g == 0 {
            return true;
        }
        if self.has_compat(feature::COMPAT_SPARSE_SUPER2) {
            return self.backup_bgs.iter().any(|&b| u64::from(b) == g);
        }
        if g <= 1 || !self.has_ro(feature::RO_SPARSE_SUPER) {
            return true;
        }
        if g & 1 == 0 {
            return false;
        }
        [3u64, 5, 7].iter().any(|&base| {
            let mut p = base;
            while p < g {
                p *= base;
            }
            p == g
        })
    }
}

/// Which superblock copy was used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SbCopy {
    Primary,
    /// The copy at the start of this block group.
    Backup {
        group: u64,
    },
}

/// A superblock and where it was found.
#[derive(Debug, Clone)]
pub struct Found {
    pub sb: Superblock,
    pub copy: SbCopy,
}

/// Read the superblock of a volume starting at `offset`: the primary if
/// it's usable, otherwise a backup.
pub fn read(src: &dyn BlockSource, offset: u64) -> Result<Found, SbError> {
    let mut buf = vec![0u8; SIZE];
    let primary_err = match read_at(src, offset + PRIMARY_OFFSET, &mut buf) {
        Some(()) => match Superblock::parse(&buf) {
            Ok(sb) if sb.block_group_nr == 0 || sb.block_group_nr == u16::MAX => {
                return Ok(Found { sb, copy: SbCopy::Primary });
            }
            Ok(_) => SbError::Geometry("primary superblock claims to be a backup"),
            Err(e) => e,
        },
        None => SbError::Unreadable,
    };
    let found = find_backup(src, offset);
    if let Some(f) = &found {
        log::debug!(
            "ext at {offset}: primary superblock rejected ({}); using the backup {:?}",
            primary_err.rejection(),
            f.copy
        );
    }
    found.ok_or(primary_err)
}

fn read_at(src: &dyn BlockSource, offset: u64, buf: &mut [u8]) -> Option<()> {
    if offset.checked_add(buf.len() as u64)? > src.len() {
        return None;
    }
    read_tolerant(src, offset, buf).is_complete().then_some(())
}

/// Look for a backup superblock where the usual geometries put one: the
/// first few backups (groups 1, 3, 5, 7, 9, 25, 27) for block sizes 1 to 64 KiB,
/// with the default group size (8 × the block size in blocks) or smaller
/// power-of-two group sizes (down to 1024 blocks) when `mke2fs -g` chose fewer.
pub fn find_backup(src: &dyn BlockSource, offset: u64) -> Option<Found> {
    let mut buf = vec![0u8; SIZE];
    for log in [2u32, 0, 1, 3, 4, 5, 6] {
        let bs = 1024u64 << log;
        let first_data = u64::from(bs == 1024);
        // mke2fs defaults to 8 × block size blocks per group, though `-g` can
        // pick a smaller power of two (including 4096/2048/1024 on 1 KiB volumes).
        for bpg in
            std::iter::once(bs * 8).chain([32768, 16384, 8192, 4096, 2048, 1024].into_iter().filter(|&b| b < bs * 8))
        {
            for g in [1u64, 3, 5, 7, 9, 25, 27] {
                let at = offset + (first_data + g * bpg) * bs;
                if read_at(src, at, &mut buf).is_none() {
                    break;
                }
                let Ok(sb) = Superblock::parse(&buf) else { continue };
                if sb.block_size() == bs
                    && u64::from(sb.blocks_per_group) == bpg
                    && u64::from(sb.block_group_nr) == g
                    && sb.group_has_super(g)
                {
                    return Some(Found { sb, copy: SbCopy::Backup { group: g } });
                }
            }
        }
    }
    None
}

/// Whether 512 bytes at a superblock position (1024 bytes into a volume,
/// or the start of a backup's block) look like an ext superblock: a cheap
/// test for searching a whole drive. The full check is [`Superblock::parse`].
pub fn looks_like_superblock(s: &[u8; 512]) -> bool {
    le16(s, 0x38) == Some(MAGIC)
        && le32(s, 0x18).is_some_and(|l| l <= 6)
        && le32(s, 0x20).is_some_and(|n| n > 0)
        && le32(s, 0x28).is_some_and(|n| n > 0)
        && le32(s, 0x4C).is_some_and(|r| r <= 1)
        && le32(s, 0x14).is_some_and(|f| f <= 1)
}

/// Where the volume starts if `at` holds a superblock (primary or backup).
pub fn volume_start_of(src: &dyn BlockSource, at: u64) -> Option<u64> {
    let mut buf = vec![0u8; SIZE];
    read_at(src, at, &mut buf)?;
    let sb = Superblock::parse(&buf).ok()?;
    let g = u64::from(sb.block_group_nr);
    if g == 0 {
        return at.checked_sub(PRIMARY_OFFSET);
    }
    if !sb.group_has_super(g) {
        return None;
    }
    at.checked_sub(sb.group_first_block(g).checked_mul(sb.block_size())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sb_bytes() -> Vec<u8> {
        let mut b = vec![0u8; SIZE];
        let put32 = |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        put32(&mut b, 0x0, 2048);
        put32(&mut b, 0x4, 8192);
        put32(&mut b, 0x18, 2);
        put32(&mut b, 0x1C, 2);
        put32(&mut b, 0x20, 32768);
        put32(&mut b, 0x24, 32768);
        put32(&mut b, 0x28, 2048);
        put32(&mut b, 0x4C, 1);
        put32(&mut b, 0x54, 11);
        b[0x58..0x5A].copy_from_slice(&256u16.to_le_bytes());
        b[0x38..0x3A].copy_from_slice(&MAGIC.to_le_bytes());
        b[0x78..0x7D].copy_from_slice(b"CARD\0");
        b
    }

    #[test]
    fn parses_and_names() {
        let sb = Superblock::parse(&sb_bytes()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(sb.block_size(), 4096);
        assert_eq!(sb.group_count(), 1);
        assert_eq!(sb.label.as_deref(), Some("CARD"));
        assert_eq!(sb.kind(), ExtKind::Ext2);
    }

    #[test]
    fn rejects_nonsense() {
        let mut b = sb_bytes();
        b[0x18] = 9;
        assert!(Superblock::parse(&b).is_err());
        let mut b = sb_bytes();
        b[0x28..0x2C].copy_from_slice(&0u32.to_le_bytes());
        assert!(Superblock::parse(&b).is_err());
    }

    #[test]
    fn sparse_super_groups() {
        let mut sb = Superblock::parse(&sb_bytes()).unwrap_or_else(|e| panic!("{e}"));
        sb.ro_compat |= feature::RO_SPARSE_SUPER;
        let with: Vec<u64> = (0..50).filter(|&g| sb.group_has_super(g)).collect();
        assert_eq!(with, [0, 1, 3, 5, 7, 9, 25, 27, 49]);
    }

    #[test]
    fn finds_1k_backup_with_fewer_blocks_per_group() {
        use foundling_block::MemSource;
        let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let mut sb = vec![0u8; SIZE];
        put32(&mut sb, 0x0, 5000);
        put32(&mut sb, 0x4, 16384);
        put32(&mut sb, 0x14, 1); // first_data_block = 1 for 1 KiB blocks
        put32(&mut sb, 0x18, 0); // 1 KiB blocks
        put32(&mut sb, 0x1C, 0);
        put32(&mut sb, 0x20, 4096); // blocks_per_group = 4096 (< 8192)
        put32(&mut sb, 0x24, 4096);
        put32(&mut sb, 0x28, 1250);
        put32(&mut sb, 0x4C, 1);
        put32(&mut sb, 0x54, 11);
        sb[0x58..0x5A].copy_from_slice(&128u16.to_le_bytes());
        sb[0x5A..0x5C].copy_from_slice(&1u16.to_le_bytes()); // block_group_nr = 1
        sb[0x38..0x3A].copy_from_slice(&MAGIC.to_le_bytes());

        // Group 1 backup sits at block (1 + 1 * 4096) = 4097 for 1 KiB blocks.
        let mut disk = vec![0u8; 8 << 20];
        let at = (1 + 4096) * 1024;
        disk[at..at + SIZE].copy_from_slice(&sb);
        let found = find_backup(&MemSource::new(disk), 0).expect("1 KiB backup found");
        assert_eq!(found.copy, SbCopy::Backup { group: 1 });
        assert_eq!(found.sb.block_size(), 1024);
        assert_eq!(found.sb.blocks_per_group, 4096);
    }
}
