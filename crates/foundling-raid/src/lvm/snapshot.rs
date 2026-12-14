//! Old-style (non-thin) LVM snapshots, read-only: dm-snapshot's persistent
//! exception store (the "COW" volume): a header in chunk 0 (`SnAp`, valid,
//! version 1, chunk size), then areas of one metadata chunk (pairs of
//! little-endian 64-bit origin chunk and COW chunk) followed by the data
//! chunks it lists. The snapshot reads as its origin with those chunks
//! replaced.
//!
//! The whole list must be read: a chunk not in a list that's only partly
//! readable might have changed, so a damaged list refuses the snapshot
//! rather than showing today's origin as the snapshot's.
//!
//! As the kernel's `snapshot.rst` describes it.

use std::collections::HashMap;
use std::sync::Arc;

use foundling_block::{BlockSource, ReadError, SharedSource, check_bounds, read_vec};

use super::pdata::{le32, le64};

/// "SnAp", little endian.
pub const MAGIC: u32 = 0x7041_6e53;
/// Most exceptions kept (16 bytes each, plus the map's own).
const MAX_EXCEPTIONS: usize = 1 << 23;

/// The exceptions of a COW store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    /// Chunk size in bytes.
    pub chunk: u64,
    /// Origin chunk → COW chunk.
    pub exceptions: HashMap<u64, u64>,
}

/// Read the exception store on `cow` for a snapshot `len` bytes long.
pub fn read_store(cow: &dyn BlockSource, len: u64) -> Result<Store, String> {
    let h = read_vec(cow, 0, 512).map_err(|e| format!("the snapshot's header can't be read: {e}"))?;
    if le32(&h, 0) != MAGIC {
        return Err("the snapshot has no header".into());
    }
    if le32(&h, 4) == 0 {
        return Err("the snapshot overflowed (ran out of space) and Linux dropped it".into());
    }
    if le32(&h, 8) != 1 {
        return Err(format!("snapshot store version {}", le32(&h, 8)));
    }
    let sectors = u64::from(le32(&h, 12));
    // LVM's largest is 512 KiB.
    if !sectors.is_power_of_two() || sectors > 1024 {
        return Err(format!("snapshot chunks of {sectors} sectors"));
    }
    let chunk = sectors * 512;
    let cow_chunks = cow.len() / chunk;
    let origin_chunks = len.div_ceil(chunk);
    let per_area = chunk / 16;
    let mut exceptions = HashMap::new();
    let mut area = 0u64;
    // Until an area that isn't full, or the store's end.
    while let Some(meta) = area.checked_mul(per_area + 1).and_then(|a| a.checked_add(1)).filter(|&m| m < cow_chunks) {
        let b = read_vec(cow, meta * chunk, chunk as usize)
            .map_err(|e| format!("the snapshot's list of changes can't be read: {e}"))?;
        let mut full = true;
        for e in b.as_chunks::<16>().0 {
            let (old, new) = (le64(e, 0), le64(e, 8));
            if new == 0 {
                full = false;
                break;
            }
            // A data chunk of the store, never its header or a list.
            if new >= cow_chunks || (new - 1) % (per_area + 1) == 0 || old >= origin_chunks {
                return Err(format!("the snapshot's list of changes is damaged ({old} → {new})"));
            }
            exceptions.insert(old, new);
            if exceptions.len() > MAX_EXCEPTIONS {
                return Err("the snapshot lists too many changes".into());
            }
        }
        if !full {
            break;
        }
        area += 1;
    }
    Ok(Store { chunk, exceptions })
}

/// A snapshot: its origin with the store's chunks in place.
#[derive(Debug)]
pub struct SnapshotDev {
    origin: SharedSource,
    cow: SharedSource,
    store: Arc<Store>,
    len: u64,
    name: String,
}

impl SnapshotDev {
    pub fn new(origin: SharedSource, cow: SharedSource, store: Arc<Store>, len: u64, name: String) -> Self {
        Self { origin, cow, store, len, name }
    }

    fn piece(&self, off: u64, buf: &mut [u8]) -> Result<usize, ReadError> {
        let c = self.store.chunk;
        let (chunk, inn) = (off / c, off % c);
        let n = buf.len().min((c - inn) as usize);
        let r = match self.store.exceptions.get(&chunk) {
            // In range: `new` was checked against the store's size.
            Some(&new) => self.cow.read_at(new * c + inn, &mut buf[..n]),
            None => self.origin.read_at(off, &mut buf[..n]),
        };
        r.map_err(|e| super::relocate(e, off))?;
        Ok(n)
    }
}

impl BlockSource for SnapshotDev {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.origin.sector_size().max(self.cow.sector_size()).max(512)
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
        format!("snapshot {}", self.name)
    }
}
