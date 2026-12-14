//! The item types Foundling reads (Btrfs documentation, "On-disk format":
//! "Item types"), each parsed from its bytes with every field checked.

use foundling_core::Timestamp;

use crate::{Key, le16, le32, le64};

pub mod ty {
    pub const INODE_ITEM: u8 = 1;
    pub const INODE_REF: u8 = 12;
    pub const INODE_EXTREF: u8 = 13;
    pub const DIR_ITEM: u8 = 84;
    pub const DIR_INDEX: u8 = 96;
    pub const EXTENT_DATA: u8 = 108;
    pub const EXTENT_CSUM: u8 = 128;
    pub const ROOT_ITEM: u8 = 132;
    pub const ROOT_BACKREF: u8 = 144;
    pub const ROOT_REF: u8 = 156;
    pub const EXTENT_ITEM: u8 = 168;
    pub const METADATA_ITEM: u8 = 169;
    pub const BLOCK_GROUP_ITEM: u8 = 192;
    pub const DEV_ITEM: u8 = 216;
    pub const CHUNK_ITEM: u8 = 228;
}

pub mod obj {
    /// The chunk tree's device items.
    pub const DEV_ITEMS: u64 = 1;
    pub const ROOT_TREE: u64 = 1;
    pub const EXTENT_TREE: u64 = 2;
    pub const CHUNK_TREE: u64 = 3;
    pub const DEV_TREE: u64 = 4;
    pub const FS_TREE: u64 = 5;
    pub const CSUM_TREE: u64 = 7;
    pub const FIRST_FREE: u64 = 256;
    pub const LAST_FREE: u64 = u64::MAX - 256;
    pub const EXTENT_CSUM: u64 = u64::MAX - 9;
    pub const FIRST_CHUNK_TREE: u64 = 256;
    /// Every subvolume's root folder.
    pub const ROOT_DIR: u64 = 256;
}

/// Whether a tree id is a file-system tree (the top level, a subvolume or
/// a snapshot).
pub fn is_fs_tree(id: u64) -> bool {
    id == obj::FS_TREE || (obj::FIRST_FREE..=obj::LAST_FREE).contains(&id)
}

/// Seconds and nanoseconds since 1970 as a calendar time (UTC).
pub fn timestamp(b: &[u8], o: usize) -> Option<Timestamp> {
    let secs = le64(b, o)? as i64;
    let nsec = le32(b, o + 8)?;
    crate::time::decode(secs, nsec)
}

pub const S_IFMT: u32 = 0o170_000;
pub const S_IFDIR: u32 = 0o040_000;
pub const S_IFREG: u32 = 0o100_000;

/// The inode flag that says the file's data has no checksums.
pub const NODATASUM: u64 = 0x1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InodeItem {
    /// The transaction that created it.
    pub generation: u64,
    /// The last transaction that changed it.
    pub transid: u64,
    pub size: u64,
    pub nlink: u32,
    pub mode: u32,
    pub flags: u64,
    pub atime: Option<Timestamp>,
    pub ctime: Option<Timestamp>,
    pub mtime: Option<Timestamp>,
    pub otime: Option<Timestamp>,
}

impl InodeItem {
    pub const SIZE: usize = 160;

    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < Self::SIZE {
            return None;
        }
        Some(Self {
            generation: le64(b, 0)?,
            transid: le64(b, 8)?,
            size: le64(b, 16)?,
            nlink: le32(b, 40)?,
            mode: le32(b, 52)?,
            flags: le64(b, 64)?,
            atime: timestamp(b, 112),
            ctime: timestamp(b, 124),
            mtime: timestamp(b, 136),
            otime: timestamp(b, 148),
        })
    }

    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        self.mode & S_IFMT == S_IFREG
    }
}

/// A name in a folder: (parent folder, index, name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Name {
    pub parent: u64,
    pub index: u64,
    pub name: Vec<u8>,
}

/// The names in an `INODE_REF` (key offset: the parent).
pub fn inode_refs(parent: u64, b: &[u8]) -> Vec<Name> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while let (Some(index), Some(len)) = (le64(b, p), le16(b, p + 8)) {
        let Some(name) = b.get(p + 10..p + 10 + usize::from(len)) else { break };
        out.push(Name { parent, index, name: name.to_vec() });
        p += 10 + usize::from(len);
    }
    out
}

/// The names in an `INODE_EXTREF` (parent inside each).
pub fn inode_extrefs(b: &[u8]) -> Vec<Name> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while let (Some(parent), Some(index), Some(len)) = (le64(b, p), le64(b, p + 8), le16(b, p + 16)) {
        let Some(name) = b.get(p + 18..p + 18 + usize::from(len)) else { break };
        out.push(Name { parent, index, name: name.to_vec() });
        p += 18 + usize::from(len);
    }
    out
}

/// A folder entry (`DIR_ITEM` or `DIR_INDEX`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// What it points to: an inode (`INODE_ITEM`) or a subvolume
    /// (`ROOT_ITEM`).
    pub location: Key,
    pub transid: u64,
    pub kind: u8,
    pub name: Vec<u8>,
}

pub const FT_REG: u8 = 1;
pub const FT_DIR: u8 = 2;

/// The entries in a `DIR_ITEM`/`DIR_INDEX` item.
pub fn dir_entries(b: &[u8]) -> Vec<DirEntry> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while let Some(location) = Key::parse(b, p) {
        let (Some(transid), Some(data_len), Some(name_len), Some(&kind)) =
            (le64(b, p + 17), le16(b, p + 25), le16(b, p + 27), b.get(p + 29))
        else {
            break;
        };
        let start = p + 30;
        let Some(name) = b.get(start..start + usize::from(name_len)) else { break };
        out.push(DirEntry { location, transid, kind, name: name.to_vec() });
        p = start + usize::from(name_len) + usize::from(data_len);
    }
    out
}

/// How an extent's bytes are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtentKind {
    /// In the item itself, from this offset into the item.
    Inline { at: usize, len: usize },
    /// In a data extent.
    Regular { disk_bytenr: u64, disk_num_bytes: u64, offset: u64, num_bytes: u64 },
    /// Allocated but never written: reads as zeros.
    Prealloc { num_bytes: u64 },
}

/// An `EXTENT_DATA` item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileExtent {
    pub generation: u64,
    pub ram_bytes: u64,
    pub compression: u8,
    pub encryption: u8,
    pub other_encoding: u16,
    pub kind: ExtentKind,
}

impl FileExtent {
    pub fn parse(b: &[u8]) -> Option<Self> {
        let generation = le64(b, 0)?;
        let ram_bytes = le64(b, 8)?;
        let compression = *b.get(16)?;
        let encryption = *b.get(17)?;
        let other_encoding = le16(b, 18)?;
        let kind = match *b.get(20)? {
            0 => ExtentKind::Inline { at: 21, len: b.len().checked_sub(21)? },
            1 => ExtentKind::Regular {
                disk_bytenr: le64(b, 21)?,
                disk_num_bytes: le64(b, 29)?,
                offset: le64(b, 37)?,
                num_bytes: le64(b, 45)?,
            },
            2 => ExtentKind::Prealloc { num_bytes: le64(b, 45)? },
            _ => return None,
        };
        Some(Self { generation, ram_bytes, compression, encryption, other_encoding, kind })
    }

    /// How many bytes of the file this extent covers (inline: its
    /// uncompressed length).
    pub fn file_len(&self) -> u64 {
        match self.kind {
            ExtentKind::Inline { len, .. } => {
                if self.compression == 0 {
                    len as u64
                } else {
                    self.ram_bytes
                }
            }
            ExtentKind::Regular { num_bytes, .. } | ExtentKind::Prealloc { num_bytes } => num_bytes,
        }
    }
}

/// The parts of a `ROOT_ITEM` Foundling uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootItem {
    pub generation: u64,
    pub bytenr: u64,
    pub level: u8,
    pub flags: u64,
    pub otime: Option<Timestamp>,
}

impl RootItem {
    pub fn parse(b: &[u8]) -> Option<Self> {
        Some(Self {
            generation: le64(b, 160)?,
            bytenr: le64(b, 176)?,
            flags: le64(b, 208)?,
            level: *b.get(238)?,
            otime: if b.len() >= 351 { timestamp(b, 339) } else { None },
        })
    }
}

/// A `ROOT_REF`: where a subvolume sits in its parent (key offset: the
/// subvolume's tree id, key objectid: the parent tree).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootRef {
    pub dirid: u64,
    pub sequence: u64,
    pub name: Vec<u8>,
}

impl RootRef {
    pub fn parse(b: &[u8]) -> Option<Self> {
        let len = usize::from(le16(b, 16)?);
        Some(Self { dirid: le64(b, 0)?, sequence: le64(b, 8)?, name: b.get(18..18 + len)?.to_vec() })
    }
}

/// An `EXTENT_ITEM`'s generation (`btrfs_extent_item`: refs, generation,
/// flags).
pub fn extent_generation(b: &[u8]) -> Option<u64> {
    le64(b, 8)
}
