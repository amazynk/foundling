//! On-disk inodes (XFS Algorithms & Data Structures, "On-disk Inode").

use foundling_core::Timestamp;

use crate::btree::Extent;
use crate::sb::Superblock;
use crate::{be16, be32, be64, crc, time};

pub const S_IFMT: u16 = 0o170_000;
pub const S_IFDIR: u16 = 0o040_000;
pub const S_IFREG: u16 = 0o100_000;

/// `di_format`.
pub mod format {
    pub const LOCAL: u8 = 1;
    pub const EXTENTS: u8 = 2;
    pub const BTREE: u8 = 3;
}

/// `di_flags`: the data is on the realtime device.
pub const DIFLAG_REALTIME: u16 = 0x1;
/// `di_flags2`: timestamps are 64-bit nanosecond counts.
const DIFLAG2_BIGTIME: u64 = 0x8;
/// `di_flags2`: the extent counters are 64 bits wide.
const DIFLAG2_NREXT64: u64 = 0x10;
/// `di_flags2`: a file of the metadata directory tree (the high bit: the
/// book's "Metadata Directory Example" shows `v3.flags2 =
/// 0x8000000000000018` with `bigtime` 0x8 and `nrext64` 0x10 also set).
pub const DIFLAG2_METADATA: u64 = 1 << 63;

/// The data fork, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fork {
    /// Short-form folder (or symlink) bytes, `di_size` long.
    Local(Vec<u8>),
    /// The extent list (records up to `nextents`).
    Extents(Vec<Extent>),
    /// A B+tree root (the fork's bytes).
    Btree(Vec<u8>),
    /// Anything else (devices, damage).
    Other,
}

/// What an inode says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inode {
    pub ino: u64,
    pub mode: u16,
    pub version: u8,
    pub format: u8,
    pub nlink: u32,
    pub size: u64,
    pub nblocks: u64,
    pub nextents: u64,
    pub flags: u16,
    /// `di_flags2` (version 3 inodes; 0 otherwise).
    pub flags2: u64,
    pub atime: Option<Timestamp>,
    pub mtime: Option<Timestamp>,
    pub ctime: Option<Timestamp>,
    pub crtime: Option<Timestamp>,
    pub fork: Fork,
    /// Extent records still in the data fork past `nextents` (or with
    /// `nextents` zeroed): what a freed inode may keep.
    pub leftover: Vec<Extent>,
    /// The CRC matched (version 3 inodes only).
    pub crc_ok: Option<bool>,
    /// A version 3 inode's own number didn't match where it is.
    pub misplaced: bool,
}

impl Inode {
    /// Parse the inode `b` (`inodesize` bytes) that should be number `ino`.
    /// `None` if it isn't an inode at all (no magic, impossible version).
    pub fn parse(b: &[u8], ino: u64, sb: &Superblock) -> Option<Self> {
        if b.get(0..2)? != b"IN" {
            return None;
        }
        let version = *b.get(4)?;
        if !matches!(version, 1..=3) || (version == 3) != sb.has_crc() {
            return None;
        }
        let mode = be16(b, 2)?;
        let fmt = *b.get(5)?;
        let flags2 = if version == 3 { be64(b, 120)? } else { 0 };
        let bigtime = flags2 & DIFLAG2_BIGTIME != 0;
        let nlink = if version == 1 { u32::from(be16(b, 6)?) } else { be32(b, 16)? };
        let nextents = if flags2 & DIFLAG2_NREXT64 != 0 { be64(b, 24)? } else { u64::from(be32(b, 76)?) };
        let size = be64(b, 56)?;
        let core = if version == 3 { 176 } else { 100 };
        let forkoff = usize::from(*b.get(82)?) * 8;
        let fork_len = if forkoff != 0 { forkoff } else { b.len().checked_sub(core)? };
        let fork_bytes = b.get(core..core.checked_add(fork_len)?.min(b.len()))?;
        let (crc_ok, misplaced) =
            if version == 3 { (crc::verify(b, 100), be64(b, 152) != Some(ino)) } else { (None, false) };
        let max_recs = fork_bytes.len() / 16;
        let mut fork = Fork::Other;
        let mut leftover = Vec::new();
        match fmt {
            format::LOCAL => {
                let n = usize::try_from(size).unwrap_or(usize::MAX).min(fork_bytes.len());
                fork = Fork::Local(fork_bytes[..n].to_vec());
            }
            format::EXTENTS => {
                let n = usize::try_from(nextents).unwrap_or(usize::MAX).min(max_recs);
                let recs: Vec<Extent> = (0..n).filter_map(|i| Extent::parse(&fork_bytes[16 * i..])).collect();
                for i in n..max_recs {
                    let r = &fork_bytes[16 * i..16 * i + 16];
                    if r.iter().all(|&x| x == 0) {
                        break;
                    }
                    if let Some(e) = Extent::parse(r) {
                        leftover.push(e);
                    }
                }
                fork = Fork::Extents(recs);
            }
            format::BTREE => fork = Fork::Btree(fork_bytes.to_vec()),
            _ => {}
        }
        let ts = |o: usize| b.get(o..o + 8).and_then(|t| time::decode(t, bigtime));
        Some(Self {
            ino,
            mode,
            version,
            format: fmt,
            nlink,
            size,
            nblocks: be64(b, 64)?,
            nextents,
            flags: be16(b, 90)?,
            flags2,
            atime: ts(32),
            mtime: ts(40),
            ctime: ts(48),
            crtime: if version == 3 { ts(144) } else { None },
            fork,
            leftover,
            crc_ok,
            misplaced,
        })
    }

    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        self.mode & S_IFMT == S_IFREG
    }

    /// A file or folder of the metadata directory tree.
    pub fn is_metadata(&self) -> bool {
        self.flags2 & DIFLAG2_METADATA != 0
    }

    /// Never used, or freed with nothing left to say.
    pub fn is_blank(&self) -> bool {
        self.mode == 0 && self.size == 0 && self.leftover.is_empty() && self.mtime.is_none()
    }
}
