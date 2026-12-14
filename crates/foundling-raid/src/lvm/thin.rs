//! Thin provisioning (dm-thin), read-only: a thin pool's metadata device
//! (a superblock in block 0; a two-level B-tree from thin device id to a
//! per-device B-tree of virtual block → data block and time) and its data
//! device, giving each thin volume as a disk.
//!
//! A virtual block the tree says isn't provisioned reads as zeros, as it
//! does on Linux, and [`ThinDev::known_zeros`] says so. Where the tree
//! can't be read or fails its checks, those blocks fail to read: they're
//! never passed off as zeros.
//!
//! Layout as the kernel's `thin-provisioning.rst` and the persistent-data
//! on-disk format describe it.

use std::io;
use std::sync::Arc;

use foundling_block::{BlockSource, ReadError, SharedSource, check_bounds};

use super::pdata::{self, BLOCK, Find, Meta, le32, le64};

/// The superblock's magic number.
pub const MAGIC: u64 = 27_022_010;
/// The superblock checksum's XOR.
pub const SB_CSUM_XOR: u32 = 160_774;

/// A thin pool's metadata, checked.
#[derive(Debug)]
pub struct Pool {
    meta: Meta,
    data: SharedSource,
    /// Data block size in bytes.
    chunk: u64,
    mapping_root: u64,
    /// The last committed transaction.
    pub transaction: u64,
}

impl Pool {
    /// Read the pool's superblock from its metadata device `meta`; `data`
    /// is the pool's data device.
    pub fn open(meta: SharedSource, data: SharedSource) -> Result<Self, String> {
        let mut b = vec![0u8; BLOCK];
        meta.read_at(0, &mut b).map_err(|e| format!("the thin pool's metadata can't be read: {e}"))?;
        if le64(&b, 32) != MAGIC {
            return Err("the thin pool's metadata has no superblock".into());
        }
        if pdata::checksum(&b[4..], SB_CSUM_XOR) != le32(&b, 0) || le64(&b, 8) != 0 {
            return Err("the thin pool's metadata superblock is damaged".into());
        }
        if le32(&b, 340) != (BLOCK / 512) as u32 {
            return Err(format!("thin pool metadata blocks of {} sectors", le32(&b, 340)));
        }
        let sectors = u64::from(le32(&b, 336));
        if !(8..=1 << 21).contains(&sectors) {
            return Err(format!("thin pool data blocks of {sectors} sectors"));
        }
        let incompat = le32(&b, 360);
        if incompat != 0 {
            return Err(format!("thin pool metadata with incompatible features {incompat:#x}"));
        }
        let blocks = le64(&b, 344);
        Ok(Self {
            meta: Meta::new(meta, blocks),
            data,
            chunk: sectors * 512,
            mapping_root: le64(&b, 320),
            transaction: le64(&b, 48),
        })
    }

    /// Data block size in bytes.
    pub fn chunk(&self) -> u64 {
        self.chunk
    }

    /// The root of thin device `id`'s mapping tree.
    pub fn device_root(&self, id: u64) -> Result<u64, String> {
        match self.meta.lookup(self.mapping_root, id) {
            Find::Found(root) => Ok(root),
            Find::Hole { .. } => Err(format!("thin device {id} isn't in the pool's metadata")),
            Find::Unknown { .. } => Err("the thin pool's list of volumes is damaged".into()),
        }
    }
}

/// A thin volume.
#[derive(Debug)]
pub struct ThinDev {
    pool: Arc<Pool>,
    root: u64,
    len: u64,
    /// An external origin: what unprovisioned blocks read as instead of
    /// zeros (as far as it reaches).
    origin: Option<SharedSource>,
    name: String,
}

fn damaged(offset: u64) -> ReadError {
    ReadError::Io {
        offset,
        source: io::Error::new(io::ErrorKind::InvalidData, "the thin pool's map of this area is damaged"),
    }
}

impl ThinDev {
    /// Thin device `id` of `pool`, `len` bytes long.
    pub fn new(pool: Arc<Pool>, id: u64, len: u64, origin: Option<SharedSource>, name: String) -> Result<Self, String> {
        let root = pool.device_root(id)?;
        Ok(Self { pool, root, len, origin, name })
    }

    fn piece(&self, off: u64, buf: &mut [u8]) -> Result<usize, ReadError> {
        let c = self.pool.chunk;
        let (vblock, inn) = (off / c, off % c);
        let n = buf.len().min((c - inn) as usize);
        match self.pool.meta.lookup(self.root, vblock) {
            Find::Found(v) => {
                let at = (v >> 24).checked_mul(c).and_then(|a| a.checked_add(inn)).ok_or_else(|| damaged(off))?;
                if check_bounds(at, n, self.pool.data.len()).is_err() {
                    return Err(damaged(off));
                }
                self.pool.data.read_at(at, &mut buf[..n]).map_err(|e| super::relocate(e, off))?;
            }
            Find::Hole { .. } => match &self.origin {
                Some(o) => {
                    let have = o.len().saturating_sub(off).min(n as u64) as usize;
                    if have > 0 {
                        o.read_at(off, &mut buf[..have]).map_err(|e| super::relocate(e, off))?;
                    }
                    buf[have..n].fill(0);
                }
                None => buf[..n].fill(0),
            },
            Find::Unknown { .. } => return Err(damaged(off)),
        }
        Ok(n)
    }
}

impl BlockSource for ThinDev {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.pool.data.sector_size().max(512)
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
        format!("thin volume {}", self.name)
    }

    fn known_zeros(&self, offset: u64, len: u64) -> u64 {
        if self.origin.is_some() || offset >= self.len {
            return 0;
        }
        let end = offset.saturating_add(len).min(self.len);
        let c = self.pool.chunk;
        let mut at = offset;
        // A bounded number of lookups: long runs of holes are one each.
        for _ in 0..4096 {
            if at >= end {
                break;
            }
            match self.pool.meta.lookup(self.root, at / c) {
                Find::Hole { until } => at = until.saturating_mul(c).max(at.saturating_add(1)),
                _ => break,
            }
        }
        at.min(end) - offset
    }
}
