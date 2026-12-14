//! Inodes: type, size, times, flags, and where the block map or inline
//! data is.

use foundling_core::Timestamp;

use crate::crc::crc32c;
use crate::sb::Superblock;
use crate::{le16, le32};

/// Inode flags this reader uses.
pub mod flag {
    pub const ENCRYPT: u32 = 0x800;
    pub const INDEX: u32 = 0x1000;
    pub const EXTENTS: u32 = 0x8_0000;
    pub const EA_INODE: u32 = 0x20_0000;
    pub const INLINE_DATA: u32 = 0x1000_0000;
}

/// Offset of `i_block` (the block map, or inline data) inside an inode.
pub const I_BLOCK: usize = 0x28;
pub const I_BLOCK_LEN: usize = 60;
/// The first byte of an inode outside the 128-byte original layout.
const GOOD_OLD_SIZE: usize = 128;

/// Well-known inode numbers.
pub mod ino {
    pub const ROOT: u32 = 2;
    pub const RESIZE: u32 = 7;
    pub const JOURNAL: u32 = 8;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Regular,
    Directory,
    Symlink,
    /// Device nodes, pipes and sockets: no data worth recovering.
    Special,
    Unknown,
}

/// A point in time as ext stores it: seconds since 1970 UTC and nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Time {
    pub secs: i64,
    pub nanos: u32,
}

impl Time {
    /// Decode a 32-bit seconds field and its optional `_extra` field: two
    /// epoch bits that extend the range past 2038, and the nanoseconds.
    pub fn decode(base: u32, extra: Option<u32>) -> Self {
        let mut secs = i64::from(base as i32);
        let mut nanos = 0;
        if let Some(x) = extra {
            secs += i64::from(x & 3) << 32;
            nanos = (x >> 2).min(999_999_999);
        }
        Self { secs, nanos }
    }

    /// As a calendar timestamp, `None` for 0 (never set) and absurd values.
    pub fn timestamp(self) -> Option<Timestamp> {
        if self.secs == 0 && self.nanos == 0 {
            return None;
        }
        let days = self.secs.div_euclid(86_400);
        let rem = self.secs.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        if !(1900..=2500).contains(&year) {
            return None;
        }
        Some(Timestamp {
            year: year as u16,
            month,
            day,
            hour: (rem / 3600) as u8,
            minute: (rem % 3600 / 60) as u8,
            second: (rem % 60) as u8,
            millis: (self.nanos / 1_000_000) as u16,
            utc_offset_minutes: Some(0),
        })
    }
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u8, u8) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A parsed inode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inode {
    pub mode: u16,
    pub size: u64,
    pub atime: Time,
    pub ctime: Time,
    pub mtime: Time,
    pub crtime: Option<Time>,
    pub dtime: u32,
    pub links: u16,
    pub flags: u32,
    pub block: [u8; I_BLOCK_LEN],
    pub generation: u32,
    pub file_acl: u64,
    /// `metadata_csum` result for this inode, `None` without checksums.
    pub checksum_ok: Option<bool>,
    /// Where the inline data that doesn't fit `i_block` is (the
    /// `system.data` extended attribute), as a byte range in the inode.
    pub inline_xattr: Option<(usize, usize)>,
}

impl Inode {
    /// Parse inode number `num` from its on-disk bytes (`sb.inode_size` long).
    pub fn parse(sb: &Superblock, num: u32, raw: &[u8]) -> Option<Self> {
        if raw.len() < GOOD_OLD_SIZE {
            return None;
        }
        let g = |o| le32(raw, o).unwrap_or(0);
        let h = |o| le16(raw, o).unwrap_or(0);
        let extra_isize = if raw.len() > GOOD_OLD_SIZE { usize::from(h(0x80)) } else { 0 };
        let extra_ok = GOOD_OLD_SIZE + extra_isize <= raw.len() && extra_isize % 4 == 0;
        let extra_isize = if extra_ok { extra_isize } else { 0 };
        // A field in the extra part exists when `i_extra_isize` covers it.
        let fits = |o: usize, n: usize| o + n <= GOOD_OLD_SIZE + extra_isize;
        let ex = |o: usize| fits(o, 4).then(|| g(o));
        let mut block = [0u8; I_BLOCK_LEN];
        block.copy_from_slice(&raw[I_BLOCK..I_BLOCK + I_BLOCK_LEN]);
        let size = u64::from(g(0x4)) | u64::from(g(0x6C)) << 32;
        let mut inode = Self {
            mode: h(0x0),
            size,
            atime: Time::decode(g(0x8), ex(0x8C)),
            ctime: Time::decode(g(0xC), ex(0x84)),
            mtime: Time::decode(g(0x10), ex(0x88)),
            crtime: ex(0x90).map(|c| Time::decode(c, ex(0x94))),
            dtime: g(0x14),
            links: h(0x1A),
            flags: g(0x20),
            block,
            generation: g(0x64),
            file_acl: u64::from(g(0x68)) | u64::from(h(0x76)) << 32,
            checksum_ok: None,
            inline_xattr: None,
        };
        if sb.metadata_csum() {
            inode.checksum_ok =
                Some(checksum(sb, num, inode.generation, raw, extra_isize) == stored_checksum(raw, extra_isize));
        }
        if inode.flags & flag::INLINE_DATA != 0 {
            inode.inline_xattr = find_system_data(raw, GOOD_OLD_SIZE + extra_isize);
        }
        Some(inode)
    }

    pub fn file_type(&self) -> FileType {
        match self.mode & 0xF000 {
            0x8000 => FileType::Regular,
            0x4000 => FileType::Directory,
            0xA000 => FileType::Symlink,
            0x1000 | 0x2000 | 0x6000 | 0xC000 => FileType::Special,
            _ => FileType::Unknown,
        }
    }

    pub fn has_flag(&self, f: u32) -> bool {
        self.flags & f != 0
    }

    pub fn uses_extents(&self) -> bool {
        self.has_flag(flag::EXTENTS)
    }

    pub fn has_inline_data(&self) -> bool {
        self.has_flag(flag::INLINE_DATA)
    }

    /// A symlink whose target is kept in `i_block` rather than in a block.
    pub fn is_fast_symlink(&self) -> bool {
        self.file_type() == FileType::Symlink && !self.uses_extents() && !self.has_inline_data() && self.size < 60
    }

    /// Whether `i_block` holds anything that could point at data: a
    /// non-empty extent tree or any block pointer.
    pub fn has_block_map(&self) -> bool {
        if self.has_inline_data() || self.is_fast_symlink() {
            return false;
        }
        if self.uses_extents() {
            // Header: magic, entries.
            return le16(&self.block, 0) == Some(crate::extent::MAGIC) && le16(&self.block, 2).is_some_and(|n| n > 0);
        }
        self.block.iter().any(|&b| b != 0)
    }

    /// Whether the inode looks like a file or folder that was really
    /// used: a regular file, a folder or a symlink.
    pub fn plausible(&self) -> bool {
        matches!(self.file_type(), FileType::Regular | FileType::Directory | FileType::Symlink)
    }
}

fn stored_checksum(raw: &[u8], extra_isize: usize) -> u32 {
    let lo = u32::from(le16(raw, 0x7C).unwrap_or(0));
    let hi = if extra_isize >= 4 { u32::from(le16(raw, 0x82).unwrap_or(0)) } else { 0 };
    lo | hi << 16
}

/// `metadata_csum` checksum of an inode: seeded with the inode number and
/// generation, over the whole inode with the checksum fields as zeros.
fn checksum(sb: &Superblock, num: u32, generation: u32, raw: &[u8], extra_isize: usize) -> u32 {
    let mut c = crc32c(sb.csum_seed(), &num.to_le_bytes());
    c = crc32c(c, &generation.to_le_bytes());
    c = crc32c(c, &raw[..0x7C]);
    c = crc32c(c, &[0, 0]);
    c = crc32c(c, &raw[0x7E..GOOD_OLD_SIZE]);
    if raw.len() > GOOD_OLD_SIZE {
        c = crc32c(c, &raw[GOOD_OLD_SIZE..0x82]);
        let mut rest = 0x82;
        if extra_isize >= 4 {
            c = crc32c(c, &[0, 0]);
            rest = 0x84;
        }
        c = crc32c(c, &raw[rest..]);
    }
    if extra_isize >= 4 { c } else { c & 0xFFFF }
}

/// The `system.data` extended attribute in the inode's own space (where
/// inline data continues past `i_block`), as a range of the inode.
fn find_system_data(raw: &[u8], start: usize) -> Option<(usize, usize)> {
    const IBODY_MAGIC: u32 = 0xEA02_0000;
    const INDEX_SYSTEM: u8 = 7;
    if le32(raw, start)? != IBODY_MAGIC {
        return None;
    }
    let first = start + 4;
    let mut pos = first;
    while pos + 16 <= raw.len() {
        if le32(raw, pos)? == 0 {
            return None; // end of entries
        }
        let name_len = usize::from(raw[pos]);
        let index = raw[pos + 1];
        let value_offs = usize::from(le16(raw, pos + 2)?);
        let value_inum = le32(raw, pos + 4)?;
        let value_size = le32(raw, pos + 8)? as usize;
        let name = raw.get(pos + 16..pos + 16 + name_len)?;
        if index == INDEX_SYSTEM && name == b"data" && value_inum == 0 {
            let at = first.checked_add(value_offs)?;
            let end = at.checked_add(value_size)?;
            return (end <= raw.len()).then_some((at, value_size));
        }
        pos += (16 + name_len + 3) & !3;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_with_epoch_bits_and_nanoseconds() {
        // 2024-05-06 07:08:09.123456789 UTC
        let t = Time::decode(1_714_979_289, Some(123_456_789 << 2));
        let ts = t.timestamp().unwrap_or_else(|| panic!("decodes"));
        assert_eq!((ts.year, ts.month, ts.day, ts.hour, ts.minute, ts.second, ts.millis), (2024, 5, 6, 7, 8, 9, 123));
        assert_eq!(t.nanos, 123_456_789);
        // Past 2038: the epoch bits carry it.
        let late = Time::decode(0x1000_0000, Some(1));
        assert_eq!(late.secs, 0x1_1000_0000);
        assert_eq!(late.timestamp().map(|t| t.year), Some(2114));
        // Before 1970: the base is signed.
        let early = Time::decode((-86_400i32) as u32, Some(0));
        assert_eq!(early.timestamp().map(|t| (t.year, t.month, t.day)), Some((1969, 12, 31)));
        assert_eq!(Time::decode(0, None).timestamp(), None);
    }
}
