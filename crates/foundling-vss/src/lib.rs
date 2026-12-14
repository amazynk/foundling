//! Windows Volume Shadow Copies, read-only.
//!
//! System Restore, Windows Backup and "Previous Versions" ask Windows to
//! keep earlier copies of an NTFS volume. Windows doesn't copy the volume:
//! it keeps a *store* per copy. Whenever a 16 KiB block that was in use
//! when the copy was made is about to be overwritten, its old contents are
//! saved into the newest store first (copy-on-write). The stores are files
//! in "System Volume Information" on the same volume, found through a
//! header at byte 0x1E00 (inside NTFS's boot area) and a catalog.
//!
//! So an earlier copy is the volume as it is now, with blocks put back
//! from the stores: from the copy's own store, then each newer one in
//! turn, newest last. A block no store holds is unchanged since. That is
//! what [`Shadows::view`] reads, block by block, without copying anything.
//! Files deleted since the copy was made, and the earlier contents of
//! files changed since, come back from there even when their blocks have
//! been overwritten on the volume.
//!
//! The layout follows the public description in libyal's *Volume Shadow
//! Snapshot (VSS) format* documentation (no code from it is used):
//!
//! - **Volume header** (0x1E00): the VSS identifier, version 1 or 2,
//!   record type 1, and the catalog's offset (0 when there's no copy).
//! - **Catalog**: 16 KiB blocks, each a 128-byte block header (identifier,
//!   record type 2, next block's offset) and 127 entries of 128 bytes.
//!   Type 2 entries give a copy's volume size, store identifier and
//!   creation time (a FILETIME); type 3 entries the same store
//!   identifier's offsets: block list, store header, current and previous
//!   bitmap.
//! - **Block list** (record type 3): chained 16 KiB blocks of 32-byte
//!   descriptors: original offset, relative offset, offset of the saved
//!   copy on the volume, flags (1 forwarder, 2 overlay, 4 not used) and,
//!   for an overlay, which 512-byte sectors of the block it holds.
//! - **Store bitmaps** (record type 6): a bit per 16 KiB block, set where
//!   the block wasn't in use when the copy was made (Windows doesn't keep
//!   those, and they read as zeros, as libvshadow reads them).
//!
//! Every offset on disk is a claim: it must point inside the volume, every
//! chain is followed at most once per block and for a bounded number of
//! blocks, and at most [`MAX_DESCRIPTORS`] descriptors are held across all
//! the stores read. A store that doesn't hold together makes its copy (and
//! every older one, which reads through it) unavailable; the live volume
//! is never affected.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use foundling_block::{BlockSource, ReadError, SharedSource, check_bounds, read_tolerant};

/// The unit Windows copies in.
pub const BLOCK: u64 = 0x4000;
/// Where the volume header is.
pub const HEADER_OFFSET: u64 = 0x1E00;
/// `{3808876b-c176-4e48-b7ae-04046e6cc752}` as stored (the first three
/// fields little-endian). Every VSS structure starts with it.
pub const IDENTIFIER: [u8; 16] =
    [0x6B, 0x87, 0x08, 0x38, 0x76, 0xC1, 0x48, 0x4E, 0xB7, 0xAE, 0x04, 0x04, 0x6E, 0x6C, 0xC7, 0x52];
/// Block descriptors held at most, across every store read: 64 GiB of
/// saved blocks, about 100 MiB of memory.
pub const MAX_DESCRIPTORS: usize = 4 << 20;

const BLOCK_HEADER: usize = 128;
const CATALOG_ENTRY: usize = 128;
const DESCRIPTOR: usize = 32;
const SECTOR: u64 = 512;
/// 127 entries each; a catalog has a handful of blocks.
const MAX_CATALOG_BLOCKS: usize = 64;

/// Record types in a block header.
mod rt {
    pub const VOLUME_HEADER: u32 = 1;
    pub const CATALOG: u32 = 2;
    pub const BLOCK_LIST: u32 = 3;
    pub const STORE_HEADER: u32 = 4;
    pub const BITMAP: u32 = 6;
}

/// Block descriptor flags.
mod flag {
    pub const FORWARDER: u32 = 0x1;
    pub const OVERLAY: u32 = 0x2;
    pub const NOT_USED: u32 = 0x4;
}

/// Why the shadow copies can't be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VssError {
    #[error("the shadow copy header is damaged: {0}")]
    Header(&'static str),
    #[error("the shadow copy catalog is damaged: {0}")]
    Catalog(String),
    #[error("the newest shadow copy's store is damaged: {0}")]
    Store(String),
}

/// One earlier copy of the volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotInfo {
    /// When Windows made it (a FILETIME: 100 ns since 1601, UTC).
    pub created: u64,
    /// The store's identifier (part of the store file's name).
    pub store_id: [u8; 16],
    /// The shadow copy's own identifier, from the store header, if readable.
    pub shadow_copy_id: Option<[u8; 16]>,
    /// The volume's size when the copy was made, as the catalog says.
    pub volume_size: u64,
}

/// A catalog's pair of entries for one store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogStore {
    pub info: SnapshotInfo,
    pub block_list: u64,
    pub store_header: u64,
    pub bitmap: u64,
    pub previous_bitmap: u64,
}

fn le32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn le64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map_or(0, |s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_le_bytes(a)
    })
}

fn guid(b: &[u8], o: usize) -> [u8; 16] {
    let mut g = [0u8; 16];
    if let Some(s) = b.get(o..o + 16) {
        g.copy_from_slice(s);
    }
    g
}

/// Whether the volume carries a VSS header (it may still hold no copy).
pub fn has_header(src: &dyn BlockSource) -> bool {
    let mut b = [0u8; 512];
    src.read_at(HEADER_OFFSET, &mut b).is_ok() && b[..16] == IDENTIFIER && le32(&b, 20) == rt::VOLUME_HEADER
}

/// One 16 KiB block at `offset`, if it's inside the source and reads.
fn read_block(src: &dyn BlockSource, offset: u64) -> Result<Vec<u8>, String> {
    if offset.checked_add(BLOCK).is_none_or(|e| e > src.len()) {
        return Err(format!("a block at {offset} lies outside the volume"));
    }
    let mut b = vec![0u8; BLOCK as usize];
    let rep = read_tolerant(src, offset, &mut b);
    if !rep.is_complete() {
        return Err(format!("the block at {offset} can't be read"));
    }
    Ok(b)
}

/// Follow a chain of blocks of record type `ty` from `start`, handing each
/// block's body (after its header) to `f`, for at most `max_blocks`.
fn read_chain(
    src: &dyn BlockSource,
    start: u64,
    ty: u32,
    max_blocks: usize,
    f: &mut dyn FnMut(&[u8]) -> Result<bool, String>,
) -> Result<(), String> {
    let mut seen = HashSet::new();
    let mut at = start;
    loop {
        if !seen.insert(at) {
            return Err(format!("the chain of blocks loops back to {at}"));
        }
        if seen.len() > max_blocks {
            return Err(format!("the chain is longer than {max_blocks} blocks"));
        }
        let b = read_block(src, at)?;
        if b[..16] != IDENTIFIER {
            return Err(format!("the block at {at} doesn't start with the VSS identifier"));
        }
        if le32(&b, 20) != ty {
            return Err(format!("the block at {at} is of type {}, not {ty}", le32(&b, 20)));
        }
        if !f(&b[BLOCK_HEADER..])? {
            return Ok(());
        }
        at = le64(&b, 40);
        if at == 0 {
            return Ok(());
        }
    }
}

/// Read the header and catalog: every store with both of its entries, in
/// catalog order. `Ok(None)` when there's no VSS header.
pub fn read_catalog(src: &dyn BlockSource) -> Result<Option<Vec<CatalogStore>>, VssError> {
    let mut h = [0u8; 512];
    if src.read_at(HEADER_OFFSET, &mut h).is_err() || h[..16] != IDENTIFIER {
        return Ok(None);
    }
    if le32(&h, 20) != rt::VOLUME_HEADER {
        return Err(VssError::Header("not a volume header"));
    }
    if !matches!(le32(&h, 16), 1 | 2) {
        return Err(VssError::Header("unknown version"));
    }
    let catalog = le64(&h, 48);
    if catalog == 0 {
        return Ok(Some(Vec::new()));
    }
    // Store identifier → (type 2 entry, type 3 entry), in order of first sight.
    type Pair = (Option<(u64, u64)>, Option<[u64; 5]>);
    let mut order: Vec<[u8; 16]> = Vec::new();
    let mut pairs: HashMap<[u8; 16], Pair> = HashMap::new();
    read_chain(src, catalog, rt::CATALOG, MAX_CATALOG_BLOCKS, &mut |body| {
        for e in body.as_chunks::<CATALOG_ENTRY>().0 {
            let id = guid(e, 16);
            let p = match le64(e, 0) {
                2 | 3 => pairs.entry(id).or_insert_with(|| {
                    order.push(id);
                    (None, None)
                }),
                _ => continue,
            };
            if le64(e, 0) == 2 {
                p.0.get_or_insert((le64(e, 8), le64(e, 48)));
            } else {
                p.1.get_or_insert([le64(e, 8), le64(e, 32), le64(e, 48), le64(e, 72), 0]);
            }
        }
        Ok(true)
    })
    .map_err(VssError::Catalog)?;
    let mut out = Vec::new();
    for id in order {
        let Some((Some((volume_size, created)), Some([block_list, store_header, bitmap, previous_bitmap, _]))) =
            pairs.get(&id).copied()
        else {
            continue;
        };
        out.push(CatalogStore {
            info: SnapshotInfo { created, store_id: id, shadow_copy_id: None, volume_size },
            block_list,
            store_header,
            bitmap,
            previous_bitmap,
        });
    }
    Ok(Some(out))
}

/// Where a block of a store points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mapped {
    /// Its saved contents are at this volume offset.
    Data(u64),
    /// Read on in the next newer store, at this original offset.
    Forward(u64),
}

/// One store's block map, ready for lookups.
#[derive(Debug, Default)]
struct Store {
    /// By original block offset.
    blocks: Vec<(u64, Mapped)>,
    /// Sectors saved one by one: for each of a block's 32 sectors, the
    /// volume offset of its saved copy, or `u64::MAX`.
    overlays: Vec<(u64, Box<[u64; 32]>)>,
    /// Where forwarders point to (relative offsets).
    reverse: Vec<u64>,
}

impl Store {
    fn get(&self, block: u64) -> Option<Mapped> {
        self.blocks.binary_search_by_key(&block, |b| b.0).ok().map(|i| self.blocks[i].1)
    }

    fn overlay(&self, block: u64) -> Option<&[u64; 32]> {
        self.overlays.binary_search_by_key(&block, |b| b.0).ok().map(|i| &*self.overlays[i].1)
    }

    /// Build the map from a store's descriptors, in list order, as
    /// libvshadow's documentation describes: the first descriptor for a
    /// block wins (later ones save what was written after the copy), "not
    /// used" ones are ignored, forwarders are remembered by where they
    /// point so a block saved there counts for the block forwarded.
    fn load(src: &dyn BlockSource, c: &CatalogStore, budget: &mut usize) -> Result<Self, String> {
        let len = src.len();
        let fits = |o: u64| o.checked_add(BLOCK).is_some_and(|e| e <= len);
        let mut blocks: HashMap<u64, Mapped> = HashMap::new();
        let mut overlays: HashMap<u64, Box<[u64; 32]>> = HashMap::new();
        // Relative offset → original offset of the forwarder pointing there.
        let mut reverse: HashMap<u64, u64> = HashMap::new();
        let mut count = 0usize;
        let max_blocks = (*budget / ((BLOCK as usize - BLOCK_HEADER) / DESCRIPTOR)).saturating_add(1);
        read_chain(src, c.block_list, rt::BLOCK_LIST, max_blocks, &mut |body| {
            for d in body.as_chunks::<DESCRIPTOR>().0 {
                let (orig, rel, data, flags, sectors) = (le64(d, 0), le64(d, 8), le64(d, 16), le32(d, 24), le32(d, 28));
                if orig == 0 && rel == 0 && data == 0 && flags == 0 {
                    continue; // an empty slot
                }
                if flags & flag::NOT_USED != 0 {
                    continue;
                }
                count += 1;
                if count > *budget {
                    return Err(format!("more than {MAX_DESCRIPTORS} block descriptors in all"));
                }
                if orig % BLOCK != 0 || !fits(orig) {
                    return Err(format!("a descriptor names block {orig}, outside the volume"));
                }
                if flags & flag::OVERLAY != 0 {
                    if !fits(data) {
                        return Err(format!("an overlay's data at {data} lies outside the volume"));
                    }
                    let o = overlays.entry(orig).or_insert_with(|| Box::new([u64::MAX; 32]));
                    for (k, slot) in o.iter_mut().enumerate() {
                        if sectors >> k & 1 != 0 && *slot == u64::MAX {
                            *slot = data + k as u64 * SECTOR;
                        }
                    }
                    continue;
                }
                let forwarder = flags & flag::FORWARDER != 0;
                let mut orig = orig;
                if let Some(from) = reverse.remove(&orig) {
                    if forwarder && from == rel {
                        continue; // forwarded back to where it came from
                    }
                    orig = from;
                }
                let mapped = if forwarder {
                    let to = rel - rel % BLOCK;
                    if !fits(to) {
                        return Err(format!("a forwarder points to {rel}, outside the volume"));
                    }
                    reverse.insert(to, orig);
                    Mapped::Forward(to)
                } else {
                    if !fits(data) {
                        return Err(format!("a saved block at {data} lies outside the volume"));
                    }
                    Mapped::Data(data)
                };
                blocks.entry(orig).or_insert(mapped);
            }
            Ok(true)
        })?;
        *budget -= count;
        let mut s = Store {
            blocks: blocks.into_iter().collect(),
            overlays: overlays.into_iter().collect(),
            reverse: reverse.into_keys().collect(),
        };
        s.blocks.sort_unstable_by_key(|b| b.0);
        s.overlays.sort_unstable_by_key(|b| b.0);
        s.reverse.sort_unstable();
        Ok(s)
    }
}

/// A store bitmap: a bit per block, set where the block wasn't in use.
fn read_bitmap(src: &dyn BlockSource, start: u64) -> Option<Vec<u8>> {
    if start == 0 {
        return None;
    }
    let want = src.len().div_ceil(BLOCK).div_ceil(8) as usize;
    let per = BLOCK as usize - BLOCK_HEADER;
    let mut bits = Vec::with_capacity(want.min(64 << 20));
    let r = read_chain(src, start, rt::BITMAP, want / per + 2, &mut |body| {
        let n = (want - bits.len()).min(body.len());
        bits.extend_from_slice(&body[..n]);
        Ok(bits.len() < want)
    });
    match r {
        Ok(()) => Some(bits),
        Err(e) => {
            log::info!(
                "shadow copies: the newest store's bitmap is unusable ({e}); its unused blocks read as they are"
            );
            None
        }
    }
}

fn bit(bits: &[u8], block: u64) -> Option<bool> {
    let i = usize::try_from(block / 8).ok()?;
    bits.get(i).map(|b| b >> (block % 8) & 1 != 0)
}

/// Where a piece of an earlier copy comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// Saved into a store before it was overwritten: these volume bytes.
    Copied(u64),
    /// Not saved, so unchanged since the copy was made (or it was moved
    /// there): these volume bytes, as they are now.
    Unchanged(u64),
    /// Not in use when the copy was made, so Windows didn't keep it. It
    /// reads as zeros in the copy; the bytes at this offset now may still
    /// hold what was there.
    NotInUse(u64),
}

impl Target {
    /// The volume offset the piece maps to.
    pub fn offset(self) -> u64 {
        match self {
            Self::Copied(o) | Self::Unchanged(o) | Self::NotInUse(o) => o,
        }
    }

    fn same_kind(self, other: Self) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }
}

/// A run of an earlier copy and where its bytes are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Piece {
    pub target: Target,
    pub len: u64,
}

/// A volume's shadow copies that can be read: the newest ones, up to the
/// number asked for.
#[derive(Debug)]
pub struct Shadows {
    live: SharedSource,
    snaps: Vec<SnapshotInfo>,
    /// One per snapshot, oldest first; the last is the newest store.
    stores: Vec<Store>,
    /// The newest store's current and previous bitmaps.
    current: Option<Vec<u8>>,
    previous: Option<Vec<u8>>,
    skipped: usize,
}

impl Shadows {
    /// Read the catalog and the newest `max` stores of `live` (a volume,
    /// from its first byte). `Ok(None)` when the volume has no shadow copy.
    ///
    /// Stores are read newest first; one that doesn't hold together ends
    /// the list there, since every older copy reads through it.
    pub fn open(live: SharedSource, max: usize) -> Result<Option<Self>, VssError> {
        let Some(mut cat) = read_catalog(&*live)? else { return Ok(None) };
        if cat.is_empty() || max == 0 {
            return Ok(None);
        }
        // Oldest first; the catalog's order breaks ties.
        cat.sort_by_key(|c| c.info.created);
        let total = cat.len();
        let first = total.saturating_sub(max);
        let mut budget = MAX_DESCRIPTORS;
        let mut loaded: Vec<(SnapshotInfo, Store)> = Vec::new();
        for c in cat[first..].iter().rev() {
            match Store::load(&*live, c, &mut budget) {
                Ok(s) => {
                    let mut info = c.info.clone();
                    info.shadow_copy_id = store_header_id(&*live, c.store_header);
                    loaded.push((info, s));
                }
                Err(e) if loaded.is_empty() => return Err(VssError::Store(e)),
                Err(e) => {
                    log::info!("shadow copies: a store is damaged ({e}); it and older copies are left out");
                    break;
                }
            }
        }
        loaded.reverse();
        let newest = &cat[total - 1];
        let current = read_bitmap(&*live, newest.bitmap);
        let previous = current.as_ref().and_then(|_| read_bitmap(&*live, newest.previous_bitmap));
        let skipped = total - loaded.len();
        let (snaps, stores) = loaded.into_iter().unzip();
        Ok(Some(Self { live, snaps, stores, current, previous, skipped }))
    }

    /// The copies that can be read, oldest first.
    pub fn snapshots(&self) -> &[SnapshotInfo] {
        &self.snaps
    }

    /// Older copies left out: past the number asked for, or behind a
    /// damaged store.
    pub fn skipped(&self) -> usize {
        self.skipped
    }

    /// The live volume.
    pub fn source(&self) -> &SharedSource {
        &self.live
    }

    /// Size of each copy, as read here: the live volume's.
    pub fn len(&self) -> u64 {
        self.live.len()
    }

    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }

    fn not_in_use(&self, block: u64) -> bool {
        let n = block / BLOCK;
        let Some(cur) = &self.current else { return false };
        bit(cur, n) == Some(true) && self.previous.as_ref().is_none_or(|p| bit(p, n) == Some(true))
    }

    /// Where byte `offset` of copy `snap` comes from, and for how many
    /// bytes from there the answer holds.
    pub fn locate(&self, snap: usize, offset: u64) -> Option<Piece> {
        if snap >= self.stores.len() || offset >= self.len() {
            return None;
        }
        let block = offset - offset % BLOCK;
        let within = offset - block;
        let mut len = BLOCK - within;
        if let Some(ov) = self.stores[snap].overlay(block) {
            len = SECTOR - within % SECTOR;
            let d = ov[(within / SECTOR) as usize];
            if d != u64::MAX {
                return Some(Piece { target: Target::Copied(d + within % SECTOR), len: len.min(self.len() - offset) });
            }
        }
        let last = self.stores.len() - 1;
        let mut s = snap;
        let mut b = block;
        let target = loop {
            match self.stores[s].get(b) {
                Some(Mapped::Data(d)) => break Target::Copied(d + within),
                Some(Mapped::Forward(to)) if s < last => {
                    s += 1;
                    b = to;
                }
                Some(Mapped::Forward(to)) => break Target::Unchanged(to + within),
                None if s < last => s += 1,
                None if self.stores[s].reverse.binary_search(&b).is_ok() => break Target::Unchanged(b + within),
                None if self.not_in_use(b) => break Target::NotInUse(b + within),
                None => break Target::Unchanged(b + within),
            }
        };
        Some(Piece { target, len: len.min(self.len() - offset) })
    }

    /// Where `len` bytes of copy `snap` from `offset` come from, in order,
    /// with neighbouring pieces of one kind merged. Bytes past the end of
    /// the volume are left out.
    pub fn pieces(&self, snap: usize, offset: u64, len: u64) -> Vec<Piece> {
        let mut out: Vec<Piece> = Vec::new();
        let mut pos = 0u64;
        while pos < len {
            let Some(at) = offset.checked_add(pos) else { break };
            let Some(p) = self.locate(snap, at) else { break };
            let n = p.len.min(len - pos);
            match out.last_mut() {
                Some(l)
                    if l.target.same_kind(p.target)
                        && l.target.offset().checked_add(l.len) == Some(p.target.offset()) =>
                {
                    l.len += n;
                }
                _ => out.push(Piece { target: p.target, len: n }),
            }
            pos += n;
        }
        out
    }

    /// Copy `snap` as a read-only block source over the live volume.
    pub fn view(self: &Arc<Self>, snap: usize) -> SnapshotView {
        SnapshotView { shadows: self.clone(), snap }
    }
}

/// The shadow copy's own identifier from its store header.
fn store_header_id(src: &dyn BlockSource, at: u64) -> Option<[u8; 16]> {
    if at == 0 {
        return None;
    }
    let mut id = None;
    read_chain(src, at, rt::STORE_HEADER, 1, &mut |body| {
        id = Some(guid(body, 16));
        Ok(false)
    })
    .ok()?;
    id
}

/// One earlier copy of the volume, read through the live volume. It has
/// the live volume's size.
#[derive(Debug, Clone)]
pub struct SnapshotView {
    shadows: Arc<Shadows>,
    snap: usize,
}

impl SnapshotView {
    pub fn info(&self) -> Option<&SnapshotInfo> {
        self.shadows.snaps.get(self.snap)
    }

    /// Where `len` bytes from `offset` come from (see [`Shadows::pieces`]).
    pub fn pieces(&self, offset: u64, len: u64) -> Vec<Piece> {
        self.shadows.pieces(self.snap, offset, len)
    }
}

impl BlockSource for SnapshotView {
    fn len(&self) -> u64 {
        self.shadows.len()
    }

    fn sector_size(&self) -> u32 {
        self.shadows.live.sector_size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len())?;
        let mut pos = 0usize;
        for p in self.pieces(offset, buf.len() as u64) {
            let n = p.len as usize;
            let part = &mut buf[pos..pos + n];
            let here = offset + pos as u64;
            match p.target {
                Target::NotInUse(_) => part.fill(0),
                Target::Copied(o) | Target::Unchanged(o) => {
                    self.shadows.live.read_at(o, part).map_err(|e| {
                        // In this copy's coordinates.
                        let at = here + e.offset().saturating_sub(o).min(p.len.saturating_sub(1));
                        match e {
                            ReadError::BadSector { .. } => ReadError::BadSector { offset: at },
                            ReadError::NotImaged { .. } => ReadError::NotImaged { offset: at },
                            ReadError::Io { source, .. } => ReadError::Io { offset: at, source },
                            ReadError::OutOfBounds { .. } => ReadError::Io {
                                offset: at,
                                source: std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    "a shadow copy points past the end of the volume",
                                ),
                            },
                            other => other,
                        }
                    })?;
                }
            }
            pos += n;
        }
        if pos < buf.len() {
            return Err(ReadError::OutOfBounds { offset, len: buf.len(), size: self.len() });
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("{} (earlier copy {})", self.shadows.live.describe(), self.snap + 1)
    }
}

#[cfg(test)]
mod tests;
