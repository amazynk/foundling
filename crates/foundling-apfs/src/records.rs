//! File-system tree records (Apple File System Reference, "File-System
//! Objects"): inodes, directory entries, file extents and extended
//! attributes.

use crate::{le16, le32, le64, utf8_name};

/// Record types (the top 4 bits of a key's `obj_id_and_type`).
pub(crate) mod jty {
    pub const INODE: u8 = 3;
    pub const XATTR: u8 = 4;
    pub const CRYPTO_STATE: u8 = 6;
    pub const FILE_EXTENT: u8 = 8;
    pub const DIR_REC: u8 = 9;
    pub const SNAP_METADATA: u8 = 1;
}

const OBJ_ID_MASK: u64 = 0x0FFF_FFFF_FFFF_FFFF;

pub(crate) const ROOT_DIR_INO: u64 = 2;
pub(crate) const FIRST_USER_INO: u64 = 16;

pub(crate) const S_IFMT: u16 = 0o170000;
pub(crate) const S_IFDIR: u16 = 0o040000;
pub(crate) const S_IFREG: u16 = 0o100000;

/// `INODE_WAS_CLONED` and `INODE_WAS_EVER_CLONED`: the file shares blocks
/// with a clone.
pub(crate) const INODE_CLONED: u64 = 0x10 | 0x400;

/// A key's object id and record type.
pub(crate) fn key_header(key: &[u8]) -> Option<(u64, u8)> {
    let h = le64(key, 0)?;
    Some((h & OBJ_ID_MASK, (h >> 60) as u8))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Inode {
    pub id: u64,
    pub parent: u64,
    /// The data stream's id (the key of its file extents).
    pub private_id: u64,
    pub created: u64,
    pub modified: u64,
    pub accessed: u64,
    pub internal_flags: u64,
    pub bsd_flags: u32,
    pub mode: u16,
    /// From the `INO_EXT_TYPE_NAME` field (hard-linked files).
    pub name: Option<String>,
    /// From the `INO_EXT_TYPE_DSTREAM` field.
    pub size: Option<u64>,
}

impl Inode {
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        self.mode & S_IFMT == S_IFREG
    }

    pub fn parse(id: u64, v: &[u8]) -> Option<Self> {
        let mut ino = Self {
            id,
            parent: le64(v, 0)?,
            private_id: le64(v, 8)?,
            created: le64(v, 16)?,
            modified: le64(v, 24)?,
            accessed: le64(v, 40)?,
            internal_flags: le64(v, 48)?,
            bsd_flags: le32(v, 68)?,
            mode: le16(v, 80)?,
            name: None,
            size: None,
        };
        // Extended fields: a count, the bytes used, `x_field_t`s, then
        // each field's data padded to 8 bytes.
        if let (Some(n), Some(_used)) = (le16(v, 92), le16(v, 94)) {
            let n = usize::from(n).min(64);
            let mut data = 96 + 4 * n;
            for i in 0..n {
                let f = 96 + 4 * i;
                let (Some(&t), Some(size)) = (v.get(f), le16(v, f + 2)) else { break };
                let size = usize::from(size);
                let Some(d) = v.get(data..data + size) else { break };
                match t {
                    4 => ino.name = Some(utf8_name(d)),
                    8 => ino.size = le64(d, 0),
                    _ => {}
                }
                data += size.next_multiple_of(8);
            }
        }
        Some(ino)
    }
}

/// A directory entry: `name` in folder `parent` is `file_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Drec {
    pub parent: u64,
    pub name: String,
    pub file_id: u64,
    /// `DT_*` type from the entry's flags.
    pub dtype: u16,
}

impl Drec {
    /// Hashed keys (name length and hash in one `u32`) and plain ones
    /// (a `u16` length) are told apart by the key's own length.
    pub fn parse(parent: u64, key: &[u8], v: &[u8]) -> Option<Self> {
        let name = if let Some(lh) = le32(key, 8)
            && let len = (lh & 0x3FF) as usize
            && key.len() == 12 + len
            && len > 0
        {
            utf8_name(&key[12..])
        } else if let Some(len) = le16(key, 8)
            && key.len() == 10 + usize::from(len)
            && len > 0
        {
            utf8_name(&key[10..])
        } else {
            return None;
        };
        if name.is_empty() || name.contains('/') {
            return None;
        }
        Some(Self { parent, name, file_id: le64(v, 0)?, dtype: le16(v, 16)? & 0xF })
    }
}

pub(crate) const DT_DIR: u16 = 4;

/// One file extent: `len` bytes of the stream from `logical` are at
/// physical block `phys` (0 for a hole), with `crypto_id` selecting its key
/// when per-file encryption is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileExtent {
    pub logical: u64,
    pub len: u64,
    pub phys: u64,
    pub crypto_id: u64,
}

impl FileExtent {
    pub fn parse(key: &[u8], v: &[u8]) -> Option<Self> {
        Some(Self {
            logical: le64(key, 8)?,
            len: le64(v, 0)? & 0x00FF_FFFF_FFFF_FFFF,
            phys: le64(v, 8)?,
            crypto_id: le64(v, 16).unwrap_or(0),
        })
    }
}

/// An APFS `j_crypto_val_t` record mapping `crypto_id` to its wrapped per-file key.
#[derive(Clone)]
pub(crate) struct CryptoState {
    pub persistent_key: zeroize::Zeroizing<Vec<u8>>,
}

impl std::fmt::Debug for CryptoState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CryptoState").field("key_len", &self.persistent_key.len()).finish()
    }
}

impl CryptoState {
    pub fn parse(v: &[u8]) -> Option<Self> {
        let key_len = usize::from(crate::le16(v, 22)?);
        if key_len == 0 || key_len > 256 {
            return None;
        }
        let key = v.get(24..24 + key_len)?;
        Some(Self { persistent_key: zeroize::Zeroizing::new(key.to_vec()) })
    }
}

/// An extended attribute's data: in the record, or a data stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum XattrData {
    /// The bytes, and where they start in the node.
    Embedded {
        bytes: Vec<u8>,
        node_paddr: u64,
        node_off: usize,
    },
    Stream {
        id: u64,
        size: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Xattr {
    pub name: String,
    pub data: XattrData,
}

const XATTR_DATA_STREAM: u16 = 1;
const XATTR_DATA_EMBEDDED: u16 = 2;
/// Embedded attribute data is at most this long (`XATTR_MAX_EMBEDDED_SIZE`).
const MAX_EMBEDDED: usize = 3804;

impl Xattr {
    pub fn parse(key: &[u8], v: &[u8], node_paddr: u64, val_off: usize) -> Option<Self> {
        let nlen = usize::from(le16(key, 8)?);
        let name = utf8_name(key.get(10..10 + nlen)?);
        let flags = le16(v, 0)?;
        let xlen = usize::from(le16(v, 2)?);
        let data = if flags & XATTR_DATA_EMBEDDED != 0 {
            if xlen > MAX_EMBEDDED {
                return None;
            }
            XattrData::Embedded { bytes: v.get(4..4 + xlen)?.to_vec(), node_paddr, node_off: val_off + 4 }
        } else if flags & XATTR_DATA_STREAM != 0 {
            XattrData::Stream { id: le64(v, 4)?, size: le64(v, 12)? }
        } else {
            return None;
        };
        Some(Self { name, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drec_keys_hashed_and_plain() {
        let mut v = vec![0u8; 18];
        v[..8].copy_from_slice(&42u64.to_le_bytes());
        v[16] = 8;
        let mut hashed = vec![0u8; 8];
        hashed.extend(((0x1234u32 << 10) | 6).to_le_bytes());
        hashed.extend(b"a.txt\0");
        let d = Drec::parse(2, &hashed, &v).unwrap_or_else(|| panic!("parses"));
        assert_eq!((d.name.as_str(), d.file_id, d.dtype), ("a.txt", 42, 8));
        let mut plain = vec![0u8; 8];
        plain.extend(6u16.to_le_bytes());
        plain.extend(b"b.txt\0");
        assert_eq!(Drec::parse(2, &plain, &v).map(|d| d.name), Some("b.txt".into()));
        assert!(Drec::parse(2, &plain[..12], &v).is_none());
    }
}
