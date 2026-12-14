//! LVM cache volumes (dm-cache), read-only: the cache's metadata (a
//! superblock; the mapping array, cache block → origin block and flags;
//! in format 2 a separate dirty bitset) tells which origin blocks the fast
//! cache device holds. The volume reads as its origin with those blocks
//! read from the cache, where a block written but not yet copied back
//! lives. A cached block that can't be read falls back to the origin only
//! when the metadata says it's clean (the same bytes are there).
//!
//! If the metadata can't be read whole, the caller reads the origin alone
//! and says so: it's the volume as it was last written back.
//!
//! As the kernel's `cache.rst` and the persistent-data on-disk format
//! describe it.

use std::collections::HashMap;
use std::io;

use foundling_block::{BlockSource, ReadError, SharedSource, check_bounds};

use super::pdata::{self, BLOCK, Meta, le32, le64};

/// The superblock's magic number (`06142003`, octal in the kernel's source).
pub const MAGIC: u64 = 0o6142003;
/// The superblock checksum's XOR.
pub const SB_CSUM_XOR: u32 = 9_031_977;
/// Mapping flags.
pub const M_VALID: u64 = 1;
pub const M_DIRTY: u64 = 2;
/// Most cache blocks read (LVM keeps pools under a million).
pub const MAX_CACHE_BLOCKS: u64 = 1 << 22;

/// Whether a cached block holds changes the origin doesn't have yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dirty {
    No,
    Yes,
    /// The dirty bitset couldn't be read.
    Unknown,
}

/// What the cache holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Map {
    /// Cache block size in bytes.
    pub block: u64,
    /// Origin block → (cache block, dirty).
    pub blocks: HashMap<u64, (u64, Dirty)>,
    /// How many are dirty (or may be).
    pub dirty: usize,
}

/// Read the cache metadata on `meta`, for a cache device `cache_len` bytes long.
pub fn read_map(meta: SharedSource, cache_len: u64) -> Result<Map, String> {
    let mut b = vec![0u8; BLOCK];
    meta.read_at(0, &mut b).map_err(|e| format!("the cache's metadata can't be read: {e}"))?;
    if le64(&b, 32) != MAGIC {
        return Err("the cache's metadata has no superblock".into());
    }
    if pdata::checksum(&b[4..], SB_CSUM_XOR) != le32(&b, 0) || le64(&b, 8) != 0 {
        return Err("the cache's metadata superblock is damaged".into());
    }
    let version = le32(&b, 40);
    if !(1..=2).contains(&version) {
        return Err(format!("cache metadata version {version}"));
    }
    if le32(&b, 236) != (BLOCK / 512) as u32 {
        return Err(format!("cache metadata blocks of {} sectors", le32(&b, 236)));
    }
    if le32(&b, 252) != 0 {
        return Err(format!("cache metadata with incompatible features {:#x}", le32(&b, 252)));
    }
    let sectors = u64::from(le32(&b, 232));
    if !(64..=1 << 21).contains(&sectors) {
        return Err(format!("cache blocks of {sectors} sectors"));
    }
    let block = sectors * 512;
    let n = u64::from(le32(&b, 240));
    if n > cache_len / block || n > MAX_CACHE_BLOCKS {
        return Err(format!("{n} cache blocks don't fit the cache"));
    }
    let (mapping_root, dirty_root) = (le64(&b, 192), le64(&b, 284));
    // The metadata device's size is the bound: the superblock's own count
    // lives in its space map root, which isn't needed here.
    let m = Meta::new(meta.clone(), meta.len() / BLOCK as u64);
    let mapping = m.array(mapping_root, n).map_err(|e| format!("the cache's map: {e}"))?;
    let dirty_bits = if version >= 2 && n > 0 {
        match m.array(dirty_root, n.div_ceil(64)) {
            Ok(w) => Some(w.into_iter().collect::<HashMap<u64, u64>>()),
            Err(e) => {
                log::debug!("lvm cache: dirty bitset: {e}");
                None
            }
        }
    } else {
        None
    };
    let mut blocks = HashMap::new();
    let mut dirty = 0;
    for (cblock, v) in mapping {
        let flags = v & 0xffff;
        if flags & M_VALID == 0 {
            continue;
        }
        let oblock = v >> 16;
        let d = if version == 1 {
            if flags & M_DIRTY != 0 { Dirty::Yes } else { Dirty::No }
        } else {
            match &dirty_bits {
                Some(w) => match w.get(&(cblock / 64)) {
                    Some(word) if word >> (cblock % 64) & 1 != 0 => Dirty::Yes,
                    Some(_) => Dirty::No,
                    None => Dirty::Unknown,
                },
                None => Dirty::Unknown,
            }
        };
        if d != Dirty::No {
            dirty += 1;
        }
        if blocks.insert(oblock, (cblock, d)).is_some() {
            return Err(format!("the cache's map gives origin block {oblock} twice"));
        }
    }
    Ok(Map { block, blocks, dirty })
}

/// A cached volume: its origin, with the blocks the cache holds read from it.
#[derive(Debug)]
pub struct CacheDev {
    origin: SharedSource,
    cache: SharedSource,
    map: Map,
    len: u64,
    name: String,
}

impl CacheDev {
    pub fn new(origin: SharedSource, cache: SharedSource, map: Map, len: u64, name: String) -> Self {
        Self { origin, cache, map, len, name }
    }

    fn piece(&self, off: u64, buf: &mut [u8]) -> Result<usize, ReadError> {
        let c = self.map.block;
        let (oblock, inn) = (off / c, off % c);
        let n = buf.len().min((c - inn) as usize);
        let buf = &mut buf[..n];
        let Some(&(cblock, dirty)) = self.map.blocks.get(&oblock) else {
            self.origin.read_at(off, buf).map_err(|e| super::relocate(e, off))?;
            return Ok(n);
        };
        let at = cblock.checked_mul(c).and_then(|a| a.checked_add(inn));
        let r = match at {
            Some(at) => self.cache.read_at(at, buf),
            None => Err(ReadError::Io { offset: off, source: io::Error::other("cache block out of range") }),
        };
        match r {
            Ok(()) => Ok(n),
            Err(_) if dirty == Dirty::No => {
                self.origin.read_at(off, buf).map_err(|e| super::relocate(e, off))?;
                Ok(n)
            }
            Err(e) => Err(super::relocate(e, off)),
        }
    }
}

impl BlockSource for CacheDev {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.origin.sector_size().max(self.cache.sector_size()).max(512)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len)?;
        let mut pos = 0;
        while pos < buf.len() {
            pos += self.piece(offset + pos as u64, &mut buf[pos..])?;
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("cached volume {}", self.name)
    }
}
