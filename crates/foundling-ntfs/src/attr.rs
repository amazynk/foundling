//! Typed attribute values: `$STANDARD_INFORMATION`, `$FILE_NAME`,
//! `$ATTRIBUTE_LIST` entries and the volume's name and version.

use crate::record::FileRef;
use crate::{le16, le32, le64, utf16_units};

/// File attribute bits shared by `$STANDARD_INFORMATION` and `$FILE_NAME`.
pub mod file_attr {
    pub const SPARSE: u32 = 0x0200;
    pub const REPARSE_POINT: u32 = 0x0400;
    pub const COMPRESSED: u32 = 0x0800;
    pub const ENCRYPTED: u32 = 0x4000;
    /// In `$FILE_NAME` only: the record is a directory.
    pub const DIRECTORY: u32 = 0x1000_0000;
}

/// `$STANDARD_INFORMATION`: times (as FILETIMEs) and attribute bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StandardInfo {
    pub created: u64,
    pub modified: u64,
    pub mft_changed: u64,
    pub accessed: u64,
    pub attributes: u32,
}

impl StandardInfo {
    pub fn parse(v: &[u8]) -> Option<Self> {
        Some(Self {
            created: le64(v, 0x00)?,
            modified: le64(v, 0x08)?,
            mft_changed: le64(v, 0x10)?,
            accessed: le64(v, 0x18)?,
            attributes: le32(v, 0x20)?,
        })
    }
}

/// Which naming rules a `$FILE_NAME` follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Namespace {
    /// Case-sensitive, anything but `/` and NUL (Linux drivers write these).
    Posix,
    /// A long Windows name.
    Win32,
    /// An 8.3 short name, kept alongside a long one.
    Dos,
    /// A name that is valid as both (short enough to need no 8.3 alias).
    Win32AndDos,
}

impl Namespace {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Posix,
            1 => Self::Win32,
            2 => Self::Dos,
            3 => Self::Win32AndDos,
            _ => return None,
        })
    }

    /// How much a name in this namespace is preferred for display. Long
    /// Windows names win; the 8.3 alias is the last resort.
    pub fn preference(self) -> u8 {
        match self {
            Self::Win32 | Self::Win32AndDos => 3,
            Self::Posix => 2,
            Self::Dos => 1,
        }
    }
}

/// `$FILE_NAME`: one link to the file from a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileName {
    pub parent: FileRef,
    pub created: u64,
    pub modified: u64,
    pub mft_changed: u64,
    pub accessed: u64,
    pub allocated_size: u64,
    pub real_size: u64,
    pub flags: u32,
    pub namespace: Namespace,
    pub name: String,
}

impl FileName {
    pub fn parse(v: &[u8]) -> Option<Self> {
        let len = usize::from(*v.get(0x40)?);
        if len == 0 {
            return None;
        }
        let units = utf16_units(v, 0x42, len)?;
        let name = String::from_utf16_lossy(&units);
        // Path separators, NUL and dot names never appear in a real name
        // (the root's own "." is handled by record number). Treat them as
        // damage rather than let them into a restored path.
        if name.contains(['/', '\0']) || name == "." || name == ".." {
            return None;
        }
        Some(Self {
            parent: FileRef::from_u64(le64(v, 0x00)?),
            created: le64(v, 0x08)?,
            modified: le64(v, 0x10)?,
            mft_changed: le64(v, 0x18)?,
            accessed: le64(v, 0x20)?,
            allocated_size: le64(v, 0x28)?,
            real_size: le64(v, 0x30)?,
            flags: le32(v, 0x38)?,
            namespace: Namespace::from_u8(*v.get(0x41)?)?,
            name,
        })
    }

    pub fn is_dir(&self) -> bool {
        self.flags & file_attr::DIRECTORY != 0
    }
}

/// One entry of an `$ATTRIBUTE_LIST`: which record holds which attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttrListEntry {
    pub ty: u32,
    pub start_vcn: u64,
    pub segment: FileRef,
    pub id: u16,
    pub name: String,
}

/// Parse an `$ATTRIBUTE_LIST` value. Parsing stops at the first entry that
/// doesn't make sense; `complete` says whether the whole value was used.
pub fn parse_attribute_list(v: &[u8]) -> (Vec<AttrListEntry>, bool) {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < v.len() {
        let Some(e) = parse_list_entry(v, at) else {
            return (out, false);
        };
        out.push(e.0);
        at += e.1;
    }
    (out, true)
}

fn parse_list_entry(v: &[u8], at: usize) -> Option<(AttrListEntry, usize)> {
    let ty = le32(v, at)?;
    let rec_len = usize::from(le16(v, at + 4)?);
    if rec_len < 0x1A || at + rec_len > v.len() {
        return None;
    }
    let entry = v.get(at..at + rec_len)?;
    let name_len = usize::from(*entry.get(6)?);
    let name_off = usize::from(*entry.get(7)?);
    let name =
        if name_len == 0 { String::new() } else { String::from_utf16_lossy(&utf16_units(entry, name_off, name_len)?) };
    Some((
        AttrListEntry {
            ty,
            start_vcn: le64(entry, 0x08)?,
            segment: FileRef::from_u64(le64(entry, 0x10)?),
            id: le16(entry, 0x18)?,
            name,
        },
        rec_len,
    ))
}

/// `$VOLUME_INFORMATION`: NTFS version and volume flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeInformation {
    pub major: u8,
    pub minor: u8,
    pub flags: u16,
}

impl VolumeInformation {
    pub const DIRTY: u16 = 0x0001;

    pub fn parse(v: &[u8]) -> Option<Self> {
        Some(Self { major: *v.get(8)?, minor: *v.get(9)?, flags: le16(v, 10)? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_name(name: &str, ns: u8) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut v = vec![0u8; 0x42 + units.len() * 2];
        v[0..8].copy_from_slice(&(0x0003_0000_0000_0005u64).to_le_bytes());
        v[0x30..0x38].copy_from_slice(&1234u64.to_le_bytes());
        v[0x40] = units.len() as u8;
        v[0x41] = ns;
        for (i, u) in units.iter().enumerate() {
            v[0x42 + 2 * i..0x44 + 2 * i].copy_from_slice(&u.to_le_bytes());
        }
        v
    }

    #[test]
    fn parses_file_names() {
        let f = FileName::parse(&file_name("Ünïcode name.txt", 1)).unwrap_or_else(|| panic!("parse"));
        assert_eq!(f.name, "Ünïcode name.txt");
        assert_eq!(f.parent, FileRef { record: 5, seq: 3 });
        assert_eq!(f.real_size, 1234);
        assert_eq!(f.namespace, Namespace::Win32);
        assert!(FileName::parse(&file_name("a/b", 1)).is_none());
        assert!(FileName::parse(&file_name("x", 9)).is_none());
        let mut short = file_name("abc", 0);
        short.truncate(0x44);
        assert!(FileName::parse(&short).is_none());
    }

    #[test]
    fn parses_attribute_lists() {
        let mut v = vec![0u8; 0x20 + 0x28];
        v[0..4].copy_from_slice(&0x80u32.to_le_bytes());
        v[4..6].copy_from_slice(&0x20u16.to_le_bytes());
        v[7] = 0x1A;
        v[8..16].copy_from_slice(&100u64.to_le_bytes());
        v[16..24].copy_from_slice(&(0x0002_0000_0000_0041u64).to_le_bytes());
        v[24..26].copy_from_slice(&3u16.to_le_bytes());
        // A named entry: "$I30".
        let b = 0x20;
        v[b..b + 4].copy_from_slice(&0xA0u32.to_le_bytes());
        v[b + 4..b + 6].copy_from_slice(&0x28u16.to_le_bytes());
        v[b + 6] = 4;
        v[b + 7] = 0x1A;
        for (i, u) in "$I30".encode_utf16().enumerate() {
            v[b + 0x1A + 2 * i..b + 0x1C + 2 * i].copy_from_slice(&u.to_le_bytes());
        }
        let (entries, complete) = parse_attribute_list(&v);
        assert!(complete);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].segment, FileRef { record: 0x41, seq: 2 });
        assert_eq!((entries[0].start_vcn, entries[0].id), (100, 3));
        assert_eq!(entries[1].name, "$I30");
        // A zero length can't loop forever.
        v[4] = 0;
        assert_eq!(parse_attribute_list(&v), (Vec::new(), false));
    }
}
