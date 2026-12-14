//! Records of the catalog, extents overflow and attributes trees.
//!
//! Every parser checks every field it can, because the same parsers judge
//! leftovers found in node slack, free nodes and the journal, where any
//! byte pattern may turn up.

use crate::header::{Extent, ForkData};
use crate::{be16, be32};

/// The first catalog node id for files and folders users make.
pub const FIRST_USER_ID: u32 = 16;
pub const ROOT_ID: u32 = 2;
/// A name is at most 255 UTF-16 units.
pub const MAX_NAME: usize = 255;

/// A catalog key: the parent folder's id and the name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CatalogKey {
    pub parent: u32,
    pub name: Vec<u16>,
}

/// `HFSPlusBSDInfo`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Bsd {
    pub owner: u32,
    pub group: u32,
    pub admin_flags: u8,
    pub owner_flags: u8,
    pub mode: u16,
    /// Link count (inodes), inode number (links) or device.
    pub special: u32,
}

/// Four of the five dates every file and folder record keeps, all but the
/// backup date (seconds since 1904, UTC).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dates {
    pub created: u32,
    pub content_modified: u32,
    pub attributes_modified: u32,
    pub accessed: u32,
}

impl Dates {
    /// The latest change of any kind.
    pub fn latest(&self) -> u32 {
        self.content_modified.max(self.attributes_modified).max(self.created)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub id: u32,
    pub flags: u16,
    pub valence: u32,
    pub dates: Dates,
    pub bsd: Bsd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub id: u32,
    pub flags: u16,
    pub dates: Dates,
    pub bsd: Bsd,
    pub file_type: [u8; 4],
    pub creator: [u8; 4],
    pub data: ForkData,
    pub rsrc: ForkData,
}

impl File {
    /// A file hard link (`hlnk`/`hfs+`): its data is in `iNode<special>`.
    pub fn is_hard_link(&self) -> bool {
        &self.file_type == b"hlnk" && &self.creator == b"hfs+"
    }

    /// A folder hard link (Time Machine's `fdrp`/`MACS`).
    pub fn is_folder_link(&self) -> bool {
        &self.file_type == b"fdrp" && &self.creator == b"MACS"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    pub is_folder: bool,
    pub parent: u32,
    pub name: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogRecord {
    Folder(Folder),
    File(File),
    Thread(Thread),
}

/// What a catalog record is checked against.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub block_size: u64,
    pub total_blocks: u32,
}

fn bsd(b: &[u8], o: usize) -> Option<Bsd> {
    Some(Bsd {
        owner: be32(b, o)?,
        group: be32(b, o + 4)?,
        admin_flags: *b.get(o + 8)?,
        owner_flags: *b.get(o + 9)?,
        mode: be16(b, o + 10)?,
        special: be32(b, o + 12)?,
    })
}

fn dates(b: &[u8], o: usize) -> Option<Dates> {
    Some(Dates {
        created: be32(b, o)?,
        content_modified: be32(b, o + 4)?,
        attributes_modified: be32(b, o + 8)?,
        accessed: be32(b, o + 12)?,
    })
}

fn name_units(b: &[u8], o: usize) -> Option<Vec<u16>> {
    let n = usize::from(be16(b, o)?);
    if n > MAX_NAME {
        return None;
    }
    let s = b.get(o + 2..o + 2 + 2 * n)?;
    let v: Vec<u16> = s.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
    // Well-formed UTF-16 only.
    char::decode_utf16(v.iter().copied()).all(|c| c.is_ok()).then_some(v)
}

/// Parse a catalog key at the start of `b`: `(key, bytes it takes)`.
pub fn catalog_key(b: &[u8]) -> Option<(CatalogKey, usize)> {
    let kl = usize::from(be16(b, 0)?);
    if !(6..=6 + 2 * MAX_NAME).contains(&kl) || kl % 2 == 1 {
        return None;
    }
    let parent = be32(b, 2)?;
    let name = name_units(b, 6)?;
    if 6 + 2 * name.len() != kl {
        return None;
    }
    Some((CatalogKey { parent, name }, kl + 2))
}

/// A date that could be real: 0, or between 1970 and 2100.
fn plausible_date(d: u32) -> bool {
    const Y1970: u64 = 2_082_844_800;
    const Y2100: u64 = 2_082_844_800 + 4_102_444_800;
    d == 0 || (Y1970..Y2100).contains(&u64::from(d))
}

/// Parse a whole catalog record (key and data) at the start of `b`.
/// `strict` adds checks for leftovers (plausible dates, forks within the
/// volume, sensible ids): what a live record could get away with, a
/// leftover can't. Returns the record and its length.
pub fn catalog_record(b: &[u8], lim: &Limits, strict: bool) -> Option<(CatalogKey, CatalogRecord, usize)> {
    let (key, kl) = catalog_key(b)?;
    let d = b.get(kl..)?;
    let ty = be16(d, 0)?;
    let ok_id = |id: u32| id == ROOT_ID || (FIRST_USER_ID..0x8000_0000).contains(&id) || !strict && id > 0;
    match ty {
        1 => {
            let f = Folder {
                flags: be16(d, 2)?,
                valence: be32(d, 4)?,
                id: be32(d, 8)?,
                dates: dates(d, 12)?,
                bsd: bsd(d, 32)?,
            };
            d.get(..88)?;
            if !ok_id(f.id) || key.parent == 0 {
                return None;
            }
            if strict
                && (key.name.is_empty()
                    || ![f.dates.created, f.dates.content_modified, f.dates.attributes_modified, f.dates.accessed]
                        .iter()
                        .all(|&x| plausible_date(x)))
            {
                return None;
            }
            Some((key, CatalogRecord::Folder(f), kl + 88))
        }
        2 => {
            d.get(..248)?;
            let mut file_type = [0u8; 4];
            file_type.copy_from_slice(d.get(48..52)?);
            let mut creator = [0u8; 4];
            creator.copy_from_slice(d.get(52..56)?);
            let f = File {
                flags: be16(d, 2)?,
                id: be32(d, 8)?,
                dates: dates(d, 12)?,
                bsd: bsd(d, 32)?,
                file_type,
                creator,
                data: ForkData::parse(d, 88)?,
                rsrc: ForkData::parse(d, 168)?,
            };
            if !ok_id(f.id) || key.parent == 0 {
                return None;
            }
            if strict {
                let forks_ok = [&f.data, &f.rsrc].iter().all(|k| k.plausible(lim.block_size, lim.total_blocks));
                let dates_ok =
                    [f.dates.created, f.dates.content_modified, f.dates.attributes_modified, f.dates.accessed]
                        .iter()
                        .all(|&x| plausible_date(x));
                if key.name.is_empty() || !forks_ok || !dates_ok || f.id == ROOT_ID {
                    return None;
                }
            }
            Some((key, CatalogRecord::File(f), kl + 248))
        }
        3 | 4 => {
            if be16(d, 2)? != 0 || !key.name.is_empty() {
                return None;
            }
            let parent = be32(d, 4)?;
            let name = name_units(d, 8)?;
            if parent == 0 || name.is_empty() && strict || !ok_id(key.parent) {
                return None;
            }
            let len = kl + 10 + 2 * name.len();
            Some((key, CatalogRecord::Thread(Thread { is_folder: ty == 3, parent, name }), len))
        }
        _ => None,
    }
}

/// An extents overflow record: more extents of one fork.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtentsRecord {
    /// 0 for the data fork, 0xFF for the resource fork.
    pub fork_type: u8,
    pub file_id: u32,
    /// The file block these extents start at.
    pub start_block: u32,
    pub extents: [Extent; 8],
}

/// Parse an extents overflow record (key and data); returns its length (76).
pub fn extents_record(b: &[u8], lim: &Limits) -> Option<(ExtentsRecord, usize)> {
    if be16(b, 0)? != 10 || *b.get(3)? != 0 {
        return None;
    }
    let fork_type = *b.get(2)?;
    if fork_type != 0 && fork_type != 0xFF {
        return None;
    }
    let file_id = be32(b, 4)?;
    let start_block = be32(b, 8)?;
    let mut extents = [Extent::default(); 8];
    for (i, e) in extents.iter_mut().enumerate() {
        *e = Extent { start: be32(b, 12 + 8 * i)?, count: be32(b, 16 + 8 * i)? };
    }
    let fits = extents.iter().all(|e| u64::from(e.start) + u64::from(e.count) <= u64::from(lim.total_blocks));
    let packed = extents.iter().skip_while(|e| e.count > 0).all(|e| e.count == 0 && e.start == 0);
    if file_id == 0 || extents[0].count == 0 || !fits || !packed {
        return None;
    }
    Some((ExtentsRecord { fork_type, file_id, start_block, extents }, 76))
}

/// An inline extended attribute (`kHFSPlusAttrInlineData`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineAttr {
    pub file_id: u32,
    pub name: Vec<u16>,
    /// Where the value starts, from the start of the record.
    pub value_at: usize,
    pub value: Vec<u8>,
}

/// The largest inline attribute value.
pub const MAX_INLINE_ATTR: usize = 3802;

/// Parse an attributes-tree record; only inline data is of interest
/// (`com.apple.decmpfs`). Returns the attribute (or `None` for another kind
/// of record) and the record's length.
pub fn attr_record(b: &[u8]) -> Option<(Option<InlineAttr>, usize)> {
    let kl = usize::from(be16(b, 0)?);
    if be16(b, 2)? != 0 {
        return None;
    }
    let file_id = be32(b, 4)?;
    let start_block = be32(b, 8)?;
    let name = name_units(b, 12)?;
    if kl != 12 + 2 * name.len() || name.is_empty() || name.len() > 127 || file_id == 0 {
        return None;
    }
    let d = kl + 2;
    match be32(b, d)? {
        0x10 => {
            let size = be32(b, d + 12)? as usize;
            if size > MAX_INLINE_ATTR || start_block != 0 {
                return None;
            }
            let value_at = d + 16;
            let value = b.get(value_at..value_at + size)?.to_vec();
            Some((Some(InlineAttr { file_id, name, value_at, value }), (value_at + size).next_multiple_of(2)))
        }
        // Fork data (0x20, 88 bytes) and extents (0x30, 72 bytes).
        0x20 => Some((None, d + 88)),
        0x30 => Some((None, d + 72)),
        _ => None,
    }
}
