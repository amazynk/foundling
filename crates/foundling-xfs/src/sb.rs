//! The superblock and the geometry it gives (XFS Algorithms & Data
//! Structures, "Allocation Groups": "Superblocks").
//!
//! Every allocation group starts with a copy of the superblock; the one in
//! group 0 is the primary. When it's damaged, the copy in group 1 is
//! searched for: at the primary's group size in blocks, for every block size.

use foundling_block::diag::{Reason, Rejection};
use foundling_block::{BlockSource, read_tolerant};

use crate::{be16, be32, be64, crc};

pub const MAGIC: &[u8; 4] = b"XFSB";

/// `sb_features_incompat` bits (version 5).
pub mod incompat {
    pub const FTYPE: u32 = 1;
    pub const SPINODES: u32 = 2;
    pub const META_UUID: u32 = 4;
    pub const BIGTIME: u32 = 8;
    pub const NREXT64: u32 = 32;
}

/// `sb_features2`: file types in folder entries (version 4).
const VERSION2_FTYPE: u32 = 0x200;
const VERSION_MOREBITS: u16 = 0x8000;

/// The superblock fields Foundling uses, checked against each other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub version: u8,
    pub block_size: u32,
    pub blocks: u64,
    pub uuid: [u8; 16],
    pub meta_uuid: [u8; 16],
    pub log_start: u64,
    pub root_ino: u64,
    /// `sb_rblocks`, `sb_rextents`, `sb_rextsize`: the realtime section's
    /// size in blocks and in realtime extents, and an extent's size in
    /// blocks.
    pub rt_blocks: u64,
    pub rt_extents: u64,
    pub rt_extsize: u32,
    /// Version 5 fields of the metadata directory and realtime groups
    /// ("Superblocks": `sb_metadirino`, `sb_rgcount`, `sb_rgextents`,
    /// `sb_rgblklog`, `sb_rtstart`). Zero when the superblock doesn't have
    /// them; only meaningful once [`crate::rt`] has checked them.
    pub metadir_ino: u64,
    pub rg_count: u32,
    pub rg_extents: u32,
    pub rg_blklog: u8,
    pub rt_start: u64,
    /// `sb_fname` as stored (the realtime superblock repeats it).
    pub fname: [u8; 12],
    pub ag_blocks: u32,
    pub ag_count: u32,
    pub sector_size: u16,
    pub inode_size: u16,
    pub inodes_per_block: u16,
    pub label: String,
    pub block_log: u8,
    pub inode_log: u8,
    pub inopb_log: u8,
    pub agblk_log: u8,
    pub dir_block_log: u8,
    pub incompat: u32,
    /// Folder entries carry the file type.
    pub ftype: bool,
    /// The CRC in this copy matched (version 5 only).
    pub crc_ok: Option<bool>,
}

impl Superblock {
    pub fn parse(b: &[u8]) -> Result<Self, Rejection> {
        if b.get(0..4) != Some(&MAGIC[..]) {
            return Err(Rejection::new(Reason::BadMagic, "no XFSB"));
        }
        let short = || Rejection::new(Reason::SizeMismatch, "superblock cut short");
        let versionnum = be16(b, 100).ok_or_else(short)?;
        let version = (versionnum & 0xf) as u8;
        if !matches!(version, 4 | 5) {
            return Err(Rejection::new(Reason::Unsupported, "XFS version other than 4 or 5"));
        }
        let block_size = be32(b, 4).ok_or_else(short)?;
        let sector_size = be16(b, 102).ok_or_else(short)?;
        let inode_size = be16(b, 104).ok_or_else(short)?;
        let inodes_per_block = be16(b, 106).ok_or_else(short)?;
        let block_log = *b.get(120).ok_or_else(short)?;
        let inode_log = *b.get(122).ok_or_else(short)?;
        let inopb_log = *b.get(123).ok_or_else(short)?;
        let agblk_log = *b.get(124).ok_or_else(short)?;
        let dir_block_log = *b.get(192).ok_or_else(short)?;
        let ag_blocks = be32(b, 84).ok_or_else(short)?;
        let ag_count = be32(b, 88).ok_or_else(short)?;
        let bad = |what: &'static str| Err(Rejection::new(Reason::BadField, what));
        if !(512..=65536).contains(&block_size)
            || !block_size.is_power_of_two()
            || 1u32.checked_shl(u32::from(block_log)) != Some(block_size)
        {
            return bad("block size");
        }
        if !(512..=32768).contains(&sector_size) || !sector_size.is_power_of_two() {
            return bad("sector size");
        }
        if !(256..=2048).contains(&inode_size)
            || !inode_size.is_power_of_two()
            || 1u16.checked_shl(u32::from(inode_log)) != Some(inode_size)
            || u32::from(inode_size) > block_size
        {
            return bad("inode size");
        }
        if u32::from(inodes_per_block) != block_size / u32::from(inode_size)
            || 1u16.checked_shl(u32::from(inopb_log)) != Some(inodes_per_block)
        {
            return bad("inodes per block");
        }
        if ag_blocks < 16 || ag_count == 0 || ag_count > 1 << 20 {
            return bad("allocation groups");
        }
        // agblklog is log2 of agblocks rounded up.
        if agblk_log > 31
            || u64::from(ag_blocks) > 1u64 << agblk_log
            || (agblk_log > 0 && u64::from(ag_blocks) <= 1u64 << (agblk_log - 1))
        {
            return bad("allocation group size log");
        }
        if u32::from(agblk_log) + u32::from(inopb_log) > 32 {
            return bad("inode number layout");
        }
        if dir_block_log > 8 || block_size << dir_block_log > 65536 {
            return bad("folder block size");
        }
        let blocks = be64(b, 8).ok_or_else(short)?;
        if blocks == 0 || blocks > u64::from(ag_blocks) * u64::from(ag_count) {
            return bad("block count");
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(b.get(32..48).ok_or_else(short)?);
        let features2 = if versionnum & VERSION_MOREBITS != 0 { be32(b, 200).unwrap_or(0) } else { 0 };
        let (incompat, crc_ok, meta_uuid) = if version == 5 {
            let inc = be32(b, 216).ok_or_else(short)?;
            let ok = crc::verify(&b[..usize::from(sector_size).min(b.len())], 224);
            let mut m = uuid;
            if inc & incompat::META_UUID != 0 {
                m.copy_from_slice(b.get(248..264).ok_or_else(short)?);
            }
            (inc, ok, m)
        } else {
            (0, None, uuid)
        };
        let ftype = if version == 5 { incompat & incompat::FTYPE != 0 } else { features2 & VERSION2_FTYPE != 0 };
        let label_raw = b.get(108..120).ok_or_else(short)?;
        let mut fname = [0u8; 12];
        fname.copy_from_slice(label_raw);
        // Fields past the version 4 layout: read on version 5 only.
        fn v5<T: Default>(version: u8, v: Option<T>) -> T {
            if version == 5 { v.unwrap_or_default() } else { T::default() }
        }
        let end = label_raw.iter().position(|&c| c == 0).unwrap_or(label_raw.len());
        Ok(Self {
            version,
            block_size,
            blocks,
            uuid,
            meta_uuid,
            log_start: be64(b, 48).ok_or_else(short)?,
            root_ino: be64(b, 56).ok_or_else(short)?,
            rt_blocks: be64(b, 16).ok_or_else(short)?,
            rt_extents: be64(b, 24).ok_or_else(short)?,
            rt_extsize: be32(b, 80).ok_or_else(short)?,
            metadir_ino: v5(version, be64(b, 264)),
            rg_count: v5(version, be32(b, 272)),
            rg_extents: v5(version, be32(b, 276)),
            rg_blklog: v5(version, b.get(280).copied()),
            rt_start: v5(version, be64(b, 288)),
            fname,
            ag_blocks,
            ag_count,
            sector_size,
            inode_size,
            inodes_per_block,
            label: String::from_utf8_lossy(&label_raw[..end]).trim().to_string(),
            block_log,
            inode_log,
            inopb_log,
            agblk_log,
            dir_block_log,
            incompat,
            ftype,
            crc_ok,
        })
    }

    pub fn has_crc(&self) -> bool {
        self.version == 5
    }

    pub fn bigtime(&self) -> bool {
        self.incompat & incompat::BIGTIME != 0
    }

    pub fn sparse_inodes(&self) -> bool {
        self.incompat & incompat::SPINODES != 0
    }

    /// The volume's size in bytes.
    pub fn volume_bytes(&self) -> u64 {
        self.blocks.saturating_mul(u64::from(self.block_size))
    }

    pub fn dir_block_size(&self) -> u32 {
        self.block_size << self.dir_block_log
    }

    /// Byte offset of block `agbno` of group `agno`.
    pub fn ag_byte(&self, agno: u32, agbno: u32) -> Option<u64> {
        if agno >= self.ag_count || agbno >= self.ag_blocks {
            return None;
        }
        let b = u64::from(agno) * u64::from(self.ag_blocks) + u64::from(agbno);
        (b < self.blocks).then(|| b << self.block_log)
    }

    /// Split a file-system block number (`agno << agblklog | agbno`).
    pub fn split_fsb(&self, fsb: u64) -> Option<(u32, u32)> {
        let agno = fsb >> self.agblk_log;
        let agbno = fsb & ((1u64 << self.agblk_log) - 1);
        (agno < u64::from(self.ag_count) && agbno < u64::from(self.ag_blocks)).then_some((agno as u32, agbno as u32))
    }

    /// Byte offset of a file-system block number.
    pub fn fsb_byte(&self, fsb: u64) -> Option<u64> {
        let (agno, agbno) = self.split_fsb(fsb)?;
        self.ag_byte(agno, agbno)
    }

    /// The block number (`agno × agblocks + agbno`) of a file-system block
    /// number, for linear math.
    pub fn fsb_linear(&self, fsb: u64) -> Option<u64> {
        let (agno, agbno) = self.split_fsb(fsb)?;
        Some(u64::from(agno) * u64::from(self.ag_blocks) + u64::from(agbno))
    }

    /// Bits of an inode number below the group number.
    pub fn agino_log(&self) -> u32 {
        u32::from(self.agblk_log) + u32::from(self.inopb_log)
    }

    /// Byte offset of inode `ino`.
    pub fn inode_byte(&self, ino: u64) -> Option<u64> {
        let agno = ino >> self.agino_log();
        let agino = ino & ((1u64 << self.agino_log()) - 1);
        let agbno = agino >> self.inopb_log;
        let idx = agino & ((1u64 << self.inopb_log) - 1);
        let agno = u32::try_from(agno).ok()?;
        let block = self.ag_byte(agno, u32::try_from(agbno).ok()?)?;
        Some(block + (idx << self.inode_log))
    }

    /// The inode number of AG-relative inode `agino` in group `agno`.
    pub fn ino(&self, agno: u32, agino: u32) -> u64 {
        (u64::from(agno) << self.agino_log()) | u64::from(agino)
    }

    /// The largest inode number the volume can have.
    pub fn max_ino(&self) -> u64 {
        self.ino(self.ag_count - 1, u32::MAX >> (32 - self.agino_log().min(32)))
    }
}

/// The primary superblock at `offset`, else the copy in group 1 if it
/// checks out (searched for at every block size from 512 bytes to 64 KiB).
/// Returns the copy and whether it's a secondary.
pub fn read_any(src: &dyn BlockSource, offset: u64) -> Result<(Superblock, bool), Rejection> {
    let mut b = vec![0u8; 512];
    if !read_tolerant(src, offset, &mut b).is_complete() {
        return Err(Rejection::new(Reason::Unreadable, "superblock unreadable"));
    }
    let primary = read_full(src, offset, &b);
    let why = match primary {
        Ok(sb) if sb.crc_ok != Some(false) => return Ok((sb, false)),
        Ok(_) => Rejection::new(Reason::BadChecksum, "superblock CRC"),
        Err(r) => r,
    };
    // Group 1 starts at agblocks × blocksize. With the primary damaged
    // that's unknown, so try every block size with the primary's agblocks;
    // only a primary that still has its magic is worth the search.
    if b.get(0..4) != Some(&MAGIC[..]) {
        return Err(why);
    }
    for bs_log in 9..=16u32 {
        let Some(agb) = be32(&b, 84) else { break };
        let at = offset.saturating_add(u64::from(agb) << bs_log);
        let mut c = vec![0u8; 512];
        if at.saturating_add(512) > src.len() || !read_tolerant(src, at, &mut c).is_complete() {
            continue;
        }
        if let Ok(sb) = read_full(src, at, &c)
            && sb.crc_ok != Some(false)
            && sb.block_log as u32 == bs_log
        {
            return Ok((sb, true));
        }
    }
    Err(why)
}

/// Parse a copy, reading its whole sector for the CRC.
fn read_full(src: &dyn BlockSource, at: u64, first: &[u8]) -> Result<Superblock, Rejection> {
    let sb = Superblock::parse(first)?;
    if sb.sector_size as usize > first.len() && sb.has_crc() {
        let mut b = vec![0u8; usize::from(sb.sector_size)];
        if read_tolerant(src, at, &mut b).is_complete() {
            return Superblock::parse(&b);
        }
    }
    Ok(sb)
}

/// Whether a sector looks like an XFS superblock (for the boot-sector
/// search).
pub fn looks_like_superblock(s: &[u8]) -> bool {
    s.get(0..4) == Some(&MAGIC[..]) && s.get(101).is_some_and(|v| matches!(v & 0xf, 4 | 5))
}
