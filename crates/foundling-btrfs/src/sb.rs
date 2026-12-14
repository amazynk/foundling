//! The superblock and its copies (Btrfs documentation, "On-disk format":
//! "Superblock").
//!
//! The primary copy is 64 KiB into the device, with copies at 64 MiB and
//! 256 GiB where the device is that large. Each copy carries the four most
//! recent tree roots ("backup roots"), so copies written at different times
//! lead to different older trees.

use foundling_block::diag::{Reason, Rejection};
use foundling_block::{BlockSource, read_tolerant};

use crate::csum::CsumType;
use crate::{Key, le16, le32, le64};

pub const MAGIC: &[u8; 8] = b"_BHRfS_M";
pub const SB_SIZE: usize = 4096;
/// Where the copies are.
pub const COPIES: [u64; 3] = [64 << 10, 64 << 20, 256 << 30];

pub mod incompat {
    pub const COMPRESS_LZO: u64 = 0x8;
    pub const COMPRESS_ZSTD: u64 = 0x10;
    pub const RAID56: u64 = 0x80;
    pub const METADATA_UUID: u64 = 0x400;
}

/// One of the four `btrfs_root_backup` slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupRoot {
    pub tree_root: u64,
    pub tree_root_gen: u64,
    pub chunk_root: u64,
    pub chunk_root_gen: u64,
    pub extent_root: u64,
    pub extent_root_gen: u64,
    pub fs_root: u64,
    pub fs_root_gen: u64,
    pub csum_root: u64,
    pub csum_root_gen: u64,
    pub tree_root_level: u8,
    pub chunk_root_level: u8,
    pub extent_root_level: u8,
    pub fs_root_level: u8,
    pub csum_root_level: u8,
}

impl BackupRoot {
    fn parse(b: &[u8]) -> Option<Self> {
        Some(Self {
            tree_root: le64(b, 0)?,
            tree_root_gen: le64(b, 8)?,
            chunk_root: le64(b, 16)?,
            chunk_root_gen: le64(b, 24)?,
            extent_root: le64(b, 32)?,
            extent_root_gen: le64(b, 40)?,
            fs_root: le64(b, 48)?,
            fs_root_gen: le64(b, 56)?,
            csum_root: le64(b, 80)?,
            csum_root_gen: le64(b, 88)?,
            tree_root_level: *b.get(152)?,
            chunk_root_level: *b.get(153)?,
            extent_root_level: *b.get(154)?,
            fs_root_level: *b.get(155)?,
            csum_root_level: *b.get(157)?,
        })
    }
}

/// The fields of the superblock Foundling uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    /// Where this copy is on the device.
    pub at: u64,
    pub fsid: [u8; 16],
    /// What tree blocks carry as their fsid (the fsid, or the metadata
    /// UUID when it was changed).
    pub metadata_uuid: [u8; 16],
    pub generation: u64,
    pub root: u64,
    pub chunk_root: u64,
    pub total_bytes: u64,
    pub bytes_used: u64,
    pub num_devices: u64,
    pub sectorsize: u32,
    pub nodesize: u32,
    pub sys_chunk_array: Vec<u8>,
    pub chunk_root_generation: u64,
    pub incompat: u64,
    pub csum_type: CsumType,
    pub root_level: u8,
    pub chunk_root_level: u8,
    /// This device's id and size (`dev_item`).
    pub devid: u64,
    pub dev_total_bytes: u64,
    pub label: String,
    pub backups: Vec<BackupRoot>,
}

impl Superblock {
    /// Parse and check a superblock copy read from `at`.
    pub fn parse(b: &[u8], at: u64) -> Result<Self, Rejection> {
        if b.len() < SB_SIZE || &b[0x40..0x48] != MAGIC {
            return Err(Rejection::new(Reason::BadMagic, "no _BHRfS_M"));
        }
        let field = |r: Option<u64>| r.ok_or_else(|| Rejection::new(Reason::SizeMismatch, "superblock cut short"));
        let csum_raw = le16(b, 0xc4).unwrap_or(u16::MAX);
        let csum_type =
            CsumType::from_raw(csum_raw).ok_or_else(|| Rejection::new(Reason::Unsupported, "unknown checksum type"))?;
        if !csum_type.matches(&b[0x20..SB_SIZE], &b[..32]) {
            return Err(Rejection::new(Reason::BadChecksum, "superblock checksum"));
        }
        if field(le64(b, 0x30))? != at {
            return Err(Rejection::new(Reason::Inconsistent, "superblock copy says it is elsewhere"));
        }
        let sectorsize = field(le32(b, 0x90).map(u64::from))? as u32;
        let nodesize = field(le32(b, 0x94).map(u64::from))? as u32;
        if !(4096..=65536).contains(&sectorsize) || !sectorsize.is_power_of_two() {
            return Err(Rejection::new(Reason::BadField, "sector size"));
        }
        if !(sectorsize..=65536).contains(&nodesize) || !nodesize.is_power_of_two() {
            return Err(Rejection::new(Reason::BadField, "node size"));
        }
        let sys_len = field(le32(b, 0xa0).map(u64::from))? as usize;
        if sys_len > 2048 {
            return Err(Rejection::new(Reason::BadField, "system chunk array size"));
        }
        let mut fsid = [0u8; 16];
        fsid.copy_from_slice(&b[0x20..0x30]);
        let incompat = field(le64(b, 0xbc))?;
        let mut metadata_uuid = fsid;
        if incompat & incompat::METADATA_UUID != 0 {
            metadata_uuid.copy_from_slice(&b[0x23b..0x24b]);
        }
        let label_raw = &b[0x12b..0x22b];
        let end = label_raw.iter().position(|&c| c == 0).unwrap_or(label_raw.len());
        let label = String::from_utf8_lossy(&label_raw[..end]).trim().to_string();
        let backups = (0..4).filter_map(|i| BackupRoot::parse(&b[0xb2b + i * 168..0xb2b + (i + 1) * 168])).collect();
        Ok(Self {
            at,
            fsid,
            metadata_uuid,
            generation: field(le64(b, 0x48))?,
            root: field(le64(b, 0x50))?,
            chunk_root: field(le64(b, 0x58))?,
            total_bytes: field(le64(b, 0x70))?,
            bytes_used: field(le64(b, 0x78))?,
            num_devices: field(le64(b, 0x88))?,
            sectorsize,
            nodesize,
            sys_chunk_array: b[0x32b..0x32b + sys_len].to_vec(),
            chunk_root_generation: field(le64(b, 0xa4))?,
            incompat,
            csum_type,
            root_level: b[0xc6],
            chunk_root_level: b[0xc7],
            devid: field(le64(b, 0xc9))?,
            dev_total_bytes: field(le64(b, 0xc9 + 8))?,
            label,
            backups,
        })
    }

    /// The parts of the sys_chunk_array: (key, chunk item bytes).
    pub fn sys_chunks(&self) -> Vec<(Key, Vec<u8>)> {
        let mut out = Vec::new();
        let a = &self.sys_chunk_array;
        let mut p = 0usize;
        while let Some(key) = Key::parse(a, p) {
            p += Key::SIZE;
            let Some(n) = le16(a, p + 44) else { break };
            let len = 48 + 32 * usize::from(n);
            let Some(item) = a.get(p..p + len) else { break };
            out.push((key, item.to_vec()));
            p += len;
        }
        out
    }
}

/// Every superblock copy on `src` (offset `base`) that checks out, primary
/// first.
pub fn read_all(src: &dyn BlockSource, base: u64, len: u64) -> (Vec<Superblock>, Rejection) {
    let mut found = Vec::new();
    let mut why = Rejection::new(Reason::Unreadable, "no superblock copy inside the source");
    for at in COPIES {
        if at.saturating_add(SB_SIZE as u64) > len {
            continue;
        }
        let mut b = vec![0u8; SB_SIZE];
        if !read_tolerant(src, base + at, &mut b).is_complete() {
            why = Rejection::new(Reason::Unreadable, "superblock unreadable");
            continue;
        }
        match Superblock::parse(&b, at) {
            Ok(sb) => found.push(sb),
            Err(r) => {
                if found.is_empty() {
                    why = r;
                }
            }
        }
    }
    (found, why)
}

/// Whether a 512-byte sector at 64 KiB into a volume looks like a Btrfs
/// superblock (for the boot-sector search).
pub fn looks_like_superblock(s: &[u8]) -> bool {
    s.get(0x40..0x48) == Some(&MAGIC[..])
}
