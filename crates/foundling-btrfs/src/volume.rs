//! Opening a Btrfs volume: superblock, chunks, the root tree and the
//! current extent tree.

use std::collections::{BTreeMap, HashSet};
use std::ops::{ControlFlow, Range};
use std::sync::atomic::{AtomicU64, Ordering};

use foundling_block::diag::{Reason, Rejection};
use foundling_block::{BlockSource, SharedSource};
use foundling_core::Listing;

use crate::chunk::{Chunk, ChunkMap, Slot, bg};
use crate::items::{RootItem, RootRef, extent_generation, obj, ty};
use crate::sb::{self, Superblock};
use crate::tree::{Reader, WalkStats};
use crate::{Key, scan};

/// Why a volume couldn't be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("no Btrfs superblock with a valid checksum ({0})")]
    NoSuperblock(Rejection),
    #[error("the Btrfs chunk tree can't be read, so nothing on the volume can be found")]
    NoChunks,
}

impl OpenError {
    /// Why, for the log.
    pub fn rejection(&self) -> Rejection {
        match self {
            Self::NoSuperblock(r) => r.clone(),
            Self::NoChunks => Rejection::new(Reason::Inconsistent, "no chunk tree copy checks out"),
        }
    }
}

/// A summary of the volume for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub label: Option<String>,
    /// This device's size as the file system has it.
    pub size_bytes: u64,
    pub sector_size: u64,
    pub sector_count: u64,
    pub node_size: u32,
    pub generation: u64,
    pub checksum: &'static str,
    /// How many devices the file system spans (only those in the source are
    /// read).
    pub num_devices: u64,
    pub subvolumes: usize,
    /// Bytes of metadata that couldn't be read.
    pub unreadable_metadata_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOptions {
    /// Also read every block of the metadata area for tree blocks older
    /// generations left behind (what `btrfs-find-root` looks for). Most
    /// deleted files come back this way; it reads the whole metadata area.
    pub orphan_scan: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self { orphan_scan: true }
    }
}

/// Progress reports during a scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanProgress {
    /// Reading the current and older trees: tree blocks read so far.
    ReadingTrees { blocks: u64 },
    /// Searching the metadata area for older tree blocks.
    OrphanScan { done: u64, total: u64 },
}

/// What [`probe_detailed`] found.
#[derive(Debug, Clone)]
pub struct Probe {
    pub sb: Superblock,
    /// The primary copy was damaged and a mirror is used.
    pub from_mirror: bool,
    /// Damage and limits, in plain words.
    pub notes: Vec<String>,
    /// How many bytes from the volume's start it covers: this device, or
    /// every device when they're put one after another (see [`crate::multi`]).
    pub span: u64,
}

/// Whether a Btrfs volume starts at `offset`: a superblock that checks out
/// and a chunk tree that can be read.
pub fn probe_detailed(src: &dyn BlockSource, offset: u64) -> Result<Probe, Rejection> {
    let len = src.len().saturating_sub(offset);
    let (sbs, why) = sb::read_all(src, offset, len);
    let Some(first) = sbs.first() else { return Err(why) };
    let from_mirror = first.at != sb::COPIES[0];
    let shifted = Shifted { src, offset, len };
    let (map, _, notes) = load_devices(&shifted, first).ok_or_else(|| OpenError::NoChunks.rejection())?;
    let mut notes = notes;
    notes.extend(device_notes(first, &map));
    let span = map
        .slots()
        .values()
        .filter(|s| s.present || s.rebuilt)
        .map(|s| s.base.saturating_add(s.len))
        .max()
        .unwrap_or(0)
        .min(len)
        .max(first.dev_total_bytes.min(len));
    Ok(Probe { sb: first.clone(), from_mirror, notes, span })
}

/// [`probe_detailed`], as an option.
pub fn probe(src: &dyn BlockSource, offset: u64) -> Option<Probe> {
    probe_detailed(src, offset).ok()
}

/// A source seen from `offset` on.
#[derive(Debug)]
struct Shifted<'a> {
    src: &'a dyn BlockSource,
    offset: u64,
    len: u64,
}

impl BlockSource for Shifted<'_> {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), foundling_block::ReadError> {
        foundling_block::check_bounds(offset, buf.len(), self.len)?;
        self.src.read_at(self.offset + offset, buf)
    }
    fn sector_size(&self) -> u32 {
        self.src.sector_size()
    }
    fn describe(&self) -> String {
        format!("{} from byte {}", self.src.describe(), self.offset)
    }
}

/// Notes about devices and profiles the source can't serve.
fn device_notes(sb: &Superblock, map: &ChunkMap) -> Vec<String> {
    let mut notes = Vec::new();
    let slots = map.slots();
    let here = slots.values().filter(|s| s.present).count() as u64;
    if sb.num_devices > here {
        let rebuilt = slots.values().filter(|s| !s.present && s.rebuilt).count();
        let mut n = format!(
            "this Btrfs file system spans {} drives and {here} of them are here; what is stored only on the others \
             can't be read",
            sb.num_devices
        );
        if rebuilt > 0 {
            n.push_str(" (RAID5/6 data on them is rebuilt from parity where enough of each stripe is left)");
        }
        notes.push(n);
    }
    notes
}

/// Btrfs devices put one after another start on a MiB boundary.
const SLOT_ALIGN: u64 = 1 << 20;

/// More devices than this is damage.
const MAX_DEVICES: usize = 256;

/// Where each device is when they're put one after another: the devices
/// that are here first, in the order given (each with its size), then the
/// missing ones by devid. Shared by [`crate::multi::MultiDevice`], which
/// lays them out, and the volume, which finds them again.
pub(crate) fn layout(present: &[(u64, u64)], missing: &[(u64, u64)], src_len: u64) -> BTreeMap<u64, Slot> {
    let mut out = BTreeMap::new();
    let mut base = 0u64;
    let mut missing: Vec<(u64, u64)> = missing.to_vec();
    missing.sort_unstable();
    for (i, &(devid, len)) in present.iter().chain(&missing).enumerate() {
        let here = i < present.len();
        let Some(end) = base.checked_add(len) else { break };
        out.entry(devid).or_insert(Slot { base, len, present: here, rebuilt: !here && end <= src_len });
        let Some(next) = end.checked_next_multiple_of(SLOT_ALIGN) else { break };
        base = next;
    }
    out
}

/// The devices that are here, in the order they follow each other in
/// `src`: (devid, size), starting with the one whose superblock is `sb`.
fn present_devices(src: &dyn BlockSource, sb: &Superblock) -> Vec<(u64, u64)> {
    let len = src.len();
    let size = |s: &Superblock| if s.dev_total_bytes > 0 { s.dev_total_bytes.min(len) } else { len };
    let mut out = vec![(sb.devid, size(sb))];
    if sb.num_devices <= 1 {
        return out;
    }
    let mut end = size(sb);
    while out.len() < MAX_DEVICES {
        let Some(base) = end.checked_next_multiple_of(SLOT_ALIGN) else { break };
        if base >= len {
            break;
        }
        let (sbs, _) = sb::read_all(src, base, len - base);
        let Some(d) = sbs.first() else { break };
        if d.fsid != sb.fsid || out.iter().any(|&(id, _)| id == d.devid) || d.dev_total_bytes == 0 {
            break;
        }
        out.push((d.devid, d.dev_total_bytes));
        let Some(e) = base.checked_add(d.dev_total_bytes) else { break };
        end = e;
    }
    out
}

/// The chunk map with every device of the file system placed: those the
/// source holds, and the missing ones (from the chunk tree's device items).
pub(crate) fn load_devices(
    src: &dyn BlockSource,
    sb: &Superblock,
) -> Option<(ChunkMap, Option<[u8; 16]>, Vec<String>)> {
    let present = present_devices(src, sb);
    let single = present.len() == 1;
    let slots = |missing: &[(u64, u64)]| {
        let mut l = layout(&present, missing, src.len());
        // A lone device is all of the source, as far as it goes.
        if single && let Some(s) = l.get_mut(&sb.devid) {
            s.len = s.len.max(src.len());
        }
        l
    };
    let first = slots(&[]);
    let mut loaded = load_chunks(src, sb, first.clone())?;
    let mut placed: Vec<(u64, u64)> = Vec::new();
    // Placing the missing devices may let more of the chunk tree be read
    // (what the source rebuilds for them), which may tell more about
    // them: read again until that settles. What is known about a missing
    // device's size only grows, so this can't go back and forth.
    let mut missing: BTreeMap<u64, u64> = BTreeMap::new();
    for _ in 0..4 {
        let (map, _, _, devs) = &loaded;
        for c in map.chunks() {
            for st in &c.stripes {
                if !first.contains_key(&st.devid) {
                    let end = st.offset.saturating_add(c.stripe_bytes());
                    let e = missing.entry(st.devid).or_insert(0);
                    *e = (*e).max(end);
                }
            }
        }
        for (&devid, &total) in devs {
            if !first.contains_key(&devid) && missing.len() < MAX_DEVICES {
                let e = missing.entry(devid).or_insert(0);
                *e = (*e).max(total);
            }
        }
        let now: Vec<(u64, u64)> = missing.iter().map(|(&d, &l)| (d, l)).collect();
        if now == placed {
            break;
        }
        placed = now;
        loaded = load_chunks(src, sb, slots(&placed))?;
    }
    let (map, uuid, notes, _) = loaded;
    Some((map, uuid, notes))
}

/// The chunk map: system chunks from the superblock, then the chunk tree
/// (falling back to older chunk roots in the backup slots).
type Loaded = (ChunkMap, Option<[u8; 16]>, Vec<String>, BTreeMap<u64, u64>);

fn load_chunks(src: &dyn BlockSource, sb: &Superblock, slots: BTreeMap<u64, Slot>) -> Option<Loaded> {
    let mut map = ChunkMap::new(sb.devid, src.len());
    map.set_slots(slots);
    let mut devs: BTreeMap<u64, u64> = BTreeMap::new();
    for (key, item) in sb.sys_chunks() {
        if key.ty == ty::CHUNK_ITEM
            && let Some(c) = Chunk::parse(key.offset, &item)
        {
            map.insert(c);
        }
    }
    if map.is_empty() {
        return None;
    }
    let mut notes = Vec::new();
    let mut roots: Vec<(u64, u64, u8)> = vec![(sb.chunk_root, sb.chunk_root_generation, sb.chunk_root_level)];
    roots.extend(sb.backups.iter().map(|b| (b.chunk_root, b.chunk_root_gen, b.chunk_root_level)));
    for (i, &(root, generation, level)) in roots.iter().enumerate() {
        let reader = Reader {
            src,
            map: &map,
            nodesize: sb.nodesize,
            csum: sb.csum_type,
            fsid: sb.metadata_uuid,
            chunk_uuid: None,
        };
        let Ok(top) = reader.read(root, Some((generation, level))) else { continue };
        let uuid = top.header.chunk_tree_uuid;
        let reader = Reader { chunk_uuid: Some(uuid), ..reader };
        let mut found: Vec<Chunk> = Vec::new();
        let stats = reader.walk(root, Some((generation, level)), &mut HashSet::new(), &mut |b| {
            for it in b.items() {
                if it.key.ty == ty::DEV_ITEM
                    && it.key.objectid == obj::DEV_ITEMS
                    && let Some(total) = crate::le64(b.item_data(&it), 8)
                {
                    devs.insert(it.key.offset, total);
                }
                if it.key.ty == ty::CHUNK_ITEM
                    && it.key.objectid == obj::FIRST_CHUNK_TREE
                    && let Some(c) = Chunk::parse(it.key.offset, b.item_data(&it))
                {
                    found.push(c);
                }
            }
        });
        for c in found {
            map.insert(c);
        }
        if i > 0 {
            notes.push("the newest chunk tree is damaged; an older copy is used".into());
        }
        if stats.skipped() > 0 {
            notes.push("parts of the chunk tree are damaged; some areas may be missing".into());
        }
        return Some((map, Some(uuid), notes, devs));
    }
    notes.push("the chunk tree is damaged; only the system area can be read".into());
    Some((map, None, notes, devs))
}

/// Btrfs never makes an extent longer than this.
const MAX_EXTENT: u64 = 128 << 20;

/// An allocated range from the current extent tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Alloc {
    pub start: u64,
    pub len: u64,
    /// The extent's generation (data extents; 0 for tree blocks).
    pub generation: u64,
}

/// An opened Btrfs volume (one device of it, or several put one after
/// another by [`crate::multi`]).
#[derive(Debug)]
pub struct BtrfsVolume {
    src: SharedSource,
    pub(crate) sb: Superblock,
    pub(crate) sbs: Vec<Superblock>,
    pub(crate) map: ChunkMap,
    pub(crate) chunk_uuid: Option<[u8; 16]>,
    /// The current root tree: tree id → its root item (newest key offset).
    pub(crate) roots: BTreeMap<u64, RootItem>,
    /// (parent tree, child tree) → where the child sits.
    pub(crate) root_refs: BTreeMap<(u64, u64), RootRef>,
    /// Allocated ranges (logical), sorted; `None` if the extent tree
    /// couldn't be read at all.
    pub(crate) alloc: Option<Vec<Alloc>>,
    /// Whether all of the extent tree could be read.
    pub(crate) alloc_complete: bool,
    pub(crate) notes: Vec<String>,
    unreadable: AtomicU64,
}

impl BtrfsVolume {
    pub fn open(src: SharedSource) -> Result<Self, OpenError> {
        let len = src.len();
        let (sbs, why) = sb::read_all(&*src, 0, len);
        let Some(sb) = sbs.first().cloned() else { return Err(OpenError::NoSuperblock(why)) };
        let (map, chunk_uuid, mut notes) = load_devices(&*src, &sb).ok_or(OpenError::NoChunks)?;
        if sb.at != sb::COPIES[0] {
            notes.push("the main superblock is damaged; a copy is used".into());
        }
        notes.extend(device_notes(&sb, &map));
        let mut v = Self {
            src,
            sb,
            sbs,
            map,
            chunk_uuid,
            roots: BTreeMap::new(),
            root_refs: BTreeMap::new(),
            alloc: None,
            alloc_complete: false,
            notes,
            unreadable: AtomicU64::new(0),
        };
        v.load_root_tree();
        v.load_extent_tree();
        Ok(v)
    }

    pub(crate) fn reader(&self) -> Reader<'_> {
        Reader {
            src: &*self.src,
            map: &self.map,
            nodesize: self.sb.nodesize,
            csum: self.sb.csum_type,
            fsid: self.sb.metadata_uuid,
            chunk_uuid: self.chunk_uuid,
        }
    }

    pub(crate) fn note_unreadable(&self, stats: &WalkStats) {
        let n = (stats.unreadable + stats.invalid + stats.not_here).saturating_mul(u64::from(self.sb.nodesize));
        self.unreadable.fetch_add(n, Ordering::Relaxed);
    }

    /// The current root tree, else the newest backup root that reads.
    fn load_root_tree(&mut self) {
        let mut tries: Vec<(u64, u64, u8)> = vec![(self.sb.root, self.sb.generation, self.sb.root_level)];
        let mut backups = self.sb.backups.clone();
        backups.sort_by_key(|b| std::cmp::Reverse(b.tree_root_gen));
        tries.extend(backups.iter().map(|b| (b.tree_root, b.tree_root_gen, b.tree_root_level)));
        for (i, (root, generation, level)) in tries.into_iter().enumerate() {
            if root == 0 {
                continue;
            }
            let mut roots = BTreeMap::new();
            let mut refs = BTreeMap::new();
            let stats = self.reader().walk(root, Some((generation, level)), &mut HashSet::new(), &mut |b| {
                for it in b.items() {
                    let d = b.item_data(&it);
                    match it.key.ty {
                        ty::ROOT_ITEM => {
                            if let Some(r) = RootItem::parse(d) {
                                // The newest key offset wins (a snapshot's
                                // item is keyed by when it was taken).
                                roots.insert(it.key.objectid, r);
                            }
                        }
                        ty::ROOT_REF => {
                            if let Some(r) = RootRef::parse(d) {
                                refs.insert((it.key.objectid, it.key.offset), r);
                            }
                        }
                        _ => {}
                    }
                }
            });
            if stats.blocks == 0 {
                continue;
            }
            self.note_unreadable(&stats);
            if i > 0 {
                self.notes.push("the newest root tree is damaged; an older one is used".into());
            }
            if stats.skipped() > 0 {
                self.notes.push("parts of the root tree are damaged".into());
            }
            self.roots = roots;
            self.root_refs = refs;
            return;
        }
        self.notes.push("the root tree is damaged; files can only come back from older copies".into());
    }

    /// Allocated ranges from the current extent tree.
    fn load_extent_tree(&mut self) {
        let Some(r) = self.roots.get(&obj::EXTENT_TREE).copied() else {
            self.notes.push("the extent tree can't be found, so reuse of deleted files' space can't be told".into());
            return;
        };
        let nodesize = u64::from(self.sb.nodesize);
        let mut alloc = Vec::new();
        let stats = self.reader().walk(r.bytenr, Some((r.generation, r.level)), &mut HashSet::new(), &mut |b| {
            for it in b.items() {
                match it.key.ty {
                    ty::EXTENT_ITEM => alloc.push(Alloc {
                        start: it.key.objectid,
                        // Longer claims are damage.
                        len: it.key.offset.min(MAX_EXTENT),
                        generation: extent_generation(b.item_data(&it)).unwrap_or(0),
                    }),
                    ty::METADATA_ITEM => alloc.push(Alloc { start: it.key.objectid, len: nodesize, generation: 0 }),
                    _ => {}
                }
            }
        });
        self.note_unreadable(&stats);
        if stats.blocks == 0 {
            self.notes.push("the extent tree is damaged, so reuse of deleted files' space can't be told".into());
            return;
        }
        alloc.sort_unstable();
        self.alloc_complete = stats.skipped() == 0;
        self.alloc = Some(alloc);
    }

    pub fn source(&self) -> &SharedSource {
        &self.src
    }

    pub fn superblock(&self) -> &Superblock {
        &self.sb
    }

    /// Damage and limits noticed while opening, in plain words.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    pub fn info(&self) -> VolumeInfo {
        let size = self.sb.dev_total_bytes.min(self.src.len());
        let ss = u64::from(self.sb.sectorsize);
        VolumeInfo {
            label: (!self.sb.label.is_empty()).then(|| self.sb.label.clone()),
            size_bytes: size,
            sector_size: ss,
            sector_count: size / ss,
            node_size: self.sb.nodesize,
            generation: self.sb.generation,
            checksum: self.sb.csum_type.name(),
            num_devices: self.sb.num_devices,
            subvolumes: self.roots.keys().filter(|&&id| id != obj::FS_TREE && crate::items::is_fs_tree(id)).count(),
            unreadable_metadata_bytes: self.unreadable.load(Ordering::Relaxed),
        }
    }

    /// Find live and deleted files. See the crate docs.
    pub fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
        scan::scan(self, opts, progress)
    }

    /// Whether logical `addr..addr+len` overlaps anything the current
    /// extent tree holds; `None` if that isn't known.
    pub fn logical_allocated(&self, addr: u64, len: u64) -> Option<bool> {
        self.alloc.as_ref()?;
        let hit = self.allocs(addr, len).iter().any(|a| a.start.saturating_add(a.len) > addr);
        if hit || self.alloc_complete { Some(hit) } else { None }
    }

    /// The current allocations overlapping logical `addr..addr+len`.
    pub(crate) fn allocs(&self, addr: u64, len: u64) -> &[Alloc] {
        let Some(alloc) = self.alloc.as_ref() else { return &[] };
        let end = addr.saturating_add(len);
        // Extents are at most 128 MiB: look back that far for ones that
        // start before `addr`.
        let lo = alloc.partition_point(|a| a.start.saturating_add(MAX_EXTENT) <= addr);
        let hi = alloc.partition_point(|a| a.start < end);
        &alloc[lo.min(hi)..hi]
    }

    /// Byte ranges of the devices here no live file or tree block holds: where
    /// deleted data may survive, and what carving searches. With the
    /// extent tree unreadable, everything outside the metadata chunks.
    pub fn free_byte_ranges(&self) -> Vec<Range<u64>> {
        let len = self.src.len();
        let mut used: Vec<Range<u64>> = Vec::new();
        // Only the devices that are here: what lies between and after them
        // (a missing device's place) isn't searched.
        let mut here: Vec<Range<u64>> = self
            .map
            .slots()
            .values()
            .filter(|s| s.present)
            .map(|s| s.base.min(len)..s.base.saturating_add(s.len).min(len))
            .collect();
        here.sort_by_key(|r| r.start);
        let mut pos = 0u64;
        for r in &here {
            if r.start > pos {
                used.push(pos..r.start);
            }
            pos = pos.max(r.end);
        }
        used.push(pos..len);
        for r in &here {
            // The first MiB of each is never used for data (boot area,
            // superblock).
            used.push(r.start..r.start.saturating_add(1 << 20).min(r.end));
            for at in sb::COPIES {
                let at = r.start.saturating_add(at);
                used.push(at.min(r.end)..at.saturating_add(sb::SB_SIZE as u64).min(r.end));
            }
        }
        for s in &self.sbs {
            used.push(s.at..s.at.saturating_add(sb::SB_SIZE as u64).min(len));
        }
        let add_logical = |used: &mut Vec<Range<u64>>, start: u64, l: u64, copies: usize| {
            for copy in 0..copies {
                for p in self.map.map_range(start, l, copy) {
                    if let Some(ph) = p.physical {
                        used.push(ph.min(len)..ph.saturating_add(p.len).min(len));
                    }
                }
            }
        };
        match &self.alloc {
            Some(alloc) => {
                for a in alloc {
                    add_logical(&mut used, a.start, a.len, self.map.copies(a.start));
                }
                if !self.alloc_complete {
                    // Unknown parts of the metadata area count as used.
                    for c in self.map.chunks().filter(|c| c.flags & (bg::METADATA | bg::SYSTEM) != 0) {
                        add_logical(&mut used, c.logical, c.length, c.copies());
                    }
                }
            }
            None => {
                for c in self.map.chunks().filter(|c| c.flags & (bg::METADATA | bg::SYSTEM) != 0) {
                    add_logical(&mut used, c.logical, c.length, c.copies());
                }
            }
        }
        used.retain(|r| r.start < r.end);
        used.sort_by_key(|r| r.start);
        let mut free = Vec::new();
        let mut pos = 0u64;
        for r in used {
            if r.start > pos {
                free.push(pos..r.start);
            }
            pos = pos.max(r.end);
        }
        if pos < len {
            free.push(pos..len);
        }
        free
    }

    /// The tree id → root of every file-system tree in the current root
    /// tree.
    pub(crate) fn fs_roots(&self) -> Vec<(u64, RootItem)> {
        self.roots.iter().filter(|(id, _)| crate::items::is_fs_tree(**id)).map(|(&id, &r)| (id, r)).collect()
    }

    /// The first key with this objectid and type, for searches.
    pub(crate) fn csum_key(addr: u64) -> Key {
        Key { objectid: obj::EXTENT_CSUM, ty: ty::EXTENT_CSUM, offset: addr }
    }
}
