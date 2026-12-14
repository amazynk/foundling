//! Turning inodes and folders into a [`Listing`].
//!
//! 1. Every inode chunk the inode B+trees list is read, allocated and free
//!    slots alike; with the orphan scan, free space is searched for inodes
//!    of chunks freed whole (version 5 inodes name themselves, so only
//!    ones whose number and CRC match where they are found count).
//! 2. Folders are read from the root down. Entries in use are live files;
//!    entries found in unused regions (and short-form leftovers) are
//!    removed names, paired with their inode when the entry still holds
//!    its number and that inode is free.
//! 3. A deleted file's data comes from the extent records left in its
//!    inode. Linux usually empties them; then the name, size and dates are
//!    listed with the reason, and the content search finds the data.
//! 4. A realtime file's extents are on the realtime device (see
//!    [`crate::rt`]); with that device here they are read from it, and
//!    a deleted one's blocks are checked against its group's bitmap.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::ControlFlow;

use foundling_block::read_tolerant;
use foundling_core::{
    EntryId, EntryKind, Evidence, Extent as VExtent, Listing, NewEntry, Origin, Recoverability, push_extent,
};

use crate::be32;
use crate::btree::{Extent, Short, walk_bmap, walk_short};
use crate::dir::{self, LEAF_OFFSET};
use crate::inode::{DIFLAG_REALTIME, Fork, Inode};
use crate::rt::{self, Bitmap, Geometry, Rt, RtDevice};
use crate::volume::{ScanOptions, ScanProgress, XfsVolume};

/// Why a deleted file's data can't be placed.
pub const NAME_ONLY_REASON: &str = "name, size and date found, but where its data was is gone; searching by content \
    may still find it";
/// Folders with more blocks than this are damage.
const MAX_DIR_BLOCKS: u64 = 1 << 20;
/// Files with more extents than this are damage.
const MAX_EXTENTS: usize = 1 << 21;

/// One inode slot as found.
#[derive(Debug, Clone)]
pub(crate) struct Slot {
    inode: Inode,
    allocated: bool,
    at: u64,
}

fn read_inodes(
    v: &XfsVolume,
    opts: ScanOptions,
    progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
) -> BTreeMap<u64, Slot> {
    let sb = &v.sb;
    let src = &**v.source();
    let isz = u64::from(sb.inode_size);
    let mut slots: BTreeMap<u64, Slot> = BTreeMap::new();
    let ags = sb.ag_count.min(1 << 16);
    for agno in 0..ags {
        if progress(ScanProgress::ReadingInodes { done: u64::from(agno), total: u64::from(ags) }).is_break() {
            return slots;
        }
        let Some(agi) = v.ag_header(agno, 2, b"XAGI", 312) else { continue };
        let (Some(root), Some(level)) = (be32(&agi, 20), be32(&agi, 24)) else { continue };
        let mut recs: Vec<(u32, u64, u16)> = Vec::new();
        let sparse = sb.sparse_inodes();
        let w = walk_short(src, sb, Short::Inodes, agno, root, level, &mut |r| {
            let start = be32(r, 0).unwrap_or(0);
            let free = crate::be64(r, 8).unwrap_or(0);
            let holes = if sparse { crate::be16(r, 4).unwrap_or(0) } else { 0 };
            if recs.len() < 1 << 22 {
                recs.push((start, free, holes));
            }
        });
        v.add_unreadable(w.bad * u64::from(sb.block_size));
        for (start, free, holes) in recs {
            let first = sb.ino(agno, start);
            let Some(at) = sb.inode_byte(first) else { continue };
            let mut buf = vec![0u8; (64 * isz) as usize];
            let rep = read_tolerant(src, at, &mut buf);
            for i in 0..64u64 {
                // Each hole-mask bit covers four inodes.
                if holes >> (i / 4) & 1 != 0 {
                    continue;
                }
                let lo = (i * isz) as usize;
                let b = &buf[lo..lo + isz as usize];
                if rep.missing.iter().any(|m| m.start < at + i * isz + isz && m.end > at + i * isz) {
                    continue;
                }
                let ino = first + i;
                if let Some(inode) = Inode::parse(b, ino, sb) {
                    slots.insert(ino, Slot { inode, allocated: free >> i & 1 == 0, at: at + i * isz });
                }
            }
        }
    }
    if opts.orphan_scan {
        orphan_inodes(v, &mut slots, progress);
    }
    slots
}

/// Inodes left in free space (chunks freed whole).
fn orphan_inodes(
    v: &XfsVolume,
    slots: &mut BTreeMap<u64, Slot>,
    progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
) {
    let sb = &v.sb;
    let src = &**v.source();
    let bs = u64::from(sb.block_size);
    let isz = u64::from(sb.inode_size);
    let total: u64 = v.free.iter().flatten().flatten().map(|&(_, c)| u64::from(c)).sum();
    let mut done = 0u64;
    let mut buf = vec![0u8; bs as usize];
    for (agno, f) in v.free.iter().enumerate() {
        let Some(f) = f else { continue };
        for &(s, c) in f {
            for agbno in s..s.saturating_add(c).min(sb.ag_blocks) {
                done += 1;
                if done % 8192 == 0
                    && progress(ScanProgress::OrphanScan { done_blocks: done, total_blocks: total }).is_break()
                {
                    return;
                }
                let Some(at) = sb.ag_byte(agno as u32, agbno) else { continue };
                if !read_tolerant(src, at, &mut buf).is_complete() {
                    continue;
                }
                for i in 0..u64::from(sb.inodes_per_block) {
                    let b = &buf[(i * isz) as usize..((i + 1) * isz) as usize];
                    if b[0..2] != *b"IN" {
                        continue;
                    }
                    let agino = (agbno << sb.inopb_log) | i as u32;
                    let ino = sb.ino(agno as u32, agino);
                    if slots.contains_key(&ino) {
                        continue;
                    }
                    let Some(inode) = Inode::parse(b, ino, sb) else { continue };
                    // Only inodes that are surely where they claim to be.
                    let sure = if sb.has_crc() {
                        inode.crc_ok == Some(true) && !inode.misplaced
                    } else {
                        (inode.is_file() || inode.is_dir()) && matches!(inode.format, 1..=3)
                    };
                    if sure && !inode.is_blank() {
                        slots.insert(ino, Slot { inode, allocated: false, at: at + i * isz });
                    }
                }
            }
        }
    }
}

/// The data-fork extents of an inode as stored: its list, its B+tree, or
/// (when `leftover`) what a freed inode kept. Realtime extents are checked
/// when they are laid out.
fn extents_of(v: &XfsVolume, s: &Slot, leftover: bool) -> (Vec<Extent>, bool) {
    let realtime = s.inode.flags & DIFLAG_REALTIME != 0;
    let mut ext = match &s.inode.fork {
        Fork::Extents(e) => e.clone(),
        Fork::Btree(root) => {
            let (e, w) = walk_bmap(&**v.source(), &v.sb, root, s.inode.ino);
            v.add_unreadable(w.bad * u64::from(v.sb.block_size));
            e
        }
        _ => Vec::new(),
    };
    let mut from_leftover = false;
    if leftover && ext.is_empty() && !s.inode.leftover.is_empty() {
        ext = s.inode.leftover.clone();
        from_leftover = true;
    }
    ext.retain(|e| e.count > 0 && (realtime || v.sb.split_fsb(e.start).is_some()));
    ext.truncate(MAX_EXTENTS);
    ext.sort_by_key(|e| e.offset);
    (ext, from_leftover)
}

/// A folder's entries (live and removed), with each block's CRC.
fn read_dir(v: &XfsVolume, s: &Slot, deleted: bool) -> (Option<u64>, Vec<(dir::Entry, Option<bool>)>) {
    let sb = &v.sb;
    match &s.inode.fork {
        Fork::Local(_) => {
            // The whole fork, for leftovers past the live entries.
            let core = if s.inode.version == 3 { 176 } else { 100 };
            let mut b = vec![0u8; usize::from(sb.inode_size)];
            if !read_tolerant(&**v.source(), s.at, &mut b).is_complete() {
                return (None, Vec::new());
            }
            let fork = &b[core.min(b.len())..];
            let (parent, entries) =
                dir::shortform(fork, usize::try_from(s.inode.size).unwrap_or(usize::MAX), sb, s.at + core as u64);
            (
                parent,
                entries
                    .into_iter()
                    .map(|mut e| {
                        e.removed |= deleted;
                        (e, s.inode.crc_ok)
                    })
                    .collect(),
            )
        }
        _ => {
            let (ext, _) = extents_of(v, s, deleted);
            let bs = u64::from(sb.block_size);
            let dbs = u64::from(sb.dir_block_size());
            let per = dbs / bs;
            let mut out = Vec::new();
            // Logical fs block → physical byte, for the data area.
            let mut map: BTreeMap<u64, u64> = BTreeMap::new();
            for e in &ext {
                for k in 0..e.count {
                    let lb = e.offset.saturating_add(k);
                    if lb.saturating_mul(bs) >= LEAF_OFFSET || map.len() as u64 > MAX_DIR_BLOCKS {
                        break;
                    }
                    if let Some(p) = v.sb.fsb_byte(e.start.saturating_add(k)) {
                        map.insert(lb, p);
                    }
                }
            }
            let firsts: Vec<u64> = map.keys().copied().filter(|lb| lb % per == 0).collect();
            for lb in firsts {
                let mut buf = vec![0u8; dbs as usize];
                let mut ok = true;
                for k in 0..per {
                    let Some(&p) = map.get(&(lb + k)) else {
                        ok = false;
                        break;
                    };
                    let part = &mut buf[(k * bs) as usize..((k + 1) * bs) as usize];
                    ok &= read_tolerant(&**v.source(), p, part).is_complete();
                }
                if !ok {
                    v.add_unreadable(dbs);
                    continue;
                }
                let at = map.get(&lb).copied().unwrap_or(0);
                let blk = dir::data_block(&buf, sb, at, s.inode.ino);
                for mut e in blk.entries {
                    e.removed |= deleted;
                    out.push((e, blk.crc_ok));
                }
            }
            (None, out)
        }
    }
}

/// A file's data laid out.
#[derive(Debug, Default)]
struct Data {
    extents: Vec<VExtent>,
    evidence: Vec<Evidence>,
    /// Blocks the data takes: (group, block in the group, count), of the
    /// allocation groups or, for a realtime file, the realtime groups.
    blocks: Vec<(u32, u64, u64)>,
    out_of_range: bool,
}

/// An inode of the metadata directory tree, when it checks out (version 5,
/// CRC, its own number, the metadata flag, and a folder or a file).
fn meta_slot(v: &XfsVolume, ino: u64, folder: bool) -> Option<Slot> {
    let at = v.sb.inode_byte(ino)?;
    let mut b = vec![0u8; usize::from(v.sb.inode_size)];
    if !read_tolerant(&**v.source(), at, &mut b).is_complete() {
        v.add_unreadable(u64::from(v.sb.inode_size));
        return None;
    }
    let inode = Inode::parse(&b, ino, &v.sb)?;
    let kind_ok = if folder { inode.is_dir() } else { inode.is_file() };
    (inode.crc_ok == Some(true) && !inode.misplaced && inode.is_metadata() && kind_ok).then_some(Slot {
        inode,
        allocated: true,
        at,
    })
}

/// Each realtime group's bitmap file, from `/rtgroups/<n>.bitmap` in the
/// metadata directory tree (`None` where it isn't there or doesn't check
/// out).
pub(crate) fn rt_bitmaps(v: &XfsVolume, g: &Geometry) -> Vec<Option<Bitmap>> {
    let mut out: Vec<Option<Bitmap>> = vec![None; (g.rg_count as usize).min(rt::MAX_BITMAPS)];
    let Some(root) = meta_slot(v, v.sb.metadir_ino, true) else {
        log::info!("xfs: the metadata directory can't be read");
        return out;
    };
    let (_, ents) = read_dir(v, &root, false);
    let live = |e: &dir::Entry, crc: Option<bool>| !e.removed && crc != Some(false);
    let Some(groups) = ents
        .iter()
        .find(|(e, crc)| live(e, *crc) && e.name == b"rtgroups")
        .and_then(|(e, _)| meta_slot(v, e.ino, true))
    else {
        log::info!("xfs: no readable /rtgroups in the metadata directory");
        return out;
    };
    let (_, ents) = read_dir(v, &groups, false);
    // Extents kept over all bitmaps (more is damage).
    let mut budget = 1usize << 20;
    for (e, crc) in ents {
        if !live(&e, crc) {
            continue;
        }
        let Some(n) = rt::bitmap_group(&e.name).map(|n| n as usize) else { continue };
        if n >= out.len() || out[n].is_some() {
            continue;
        }
        let Some(s) = meta_slot(v, e.ino, false) else { continue };
        let (ext, _) = extents_of(v, &s, false);
        let ext: Vec<(u64, u64, u64)> =
            ext.iter().filter(|x| !x.unwritten).map(|x| (x.offset, x.start, x.count)).take(budget).collect();
        budget -= ext.len();
        out[n] = Some(Bitmap { ino: e.ino, ext });
    }
    out
}

/// A realtime file's data laid out on the realtime device.
fn layout_rt(v: &XfsVolume, d_rt: &RtDevice, ext: &[Extent], size: u64) -> Data {
    let bs = u64::from(v.sb.block_size);
    let mut d = Data::default();
    let mut pos = 0u64;
    let src_len = v.source().len();
    for e in ext {
        let start = e.offset.saturating_mul(bs);
        if start >= size {
            break;
        }
        if start < pos {
            continue; // overlapping records: damage
        }
        if start > pos {
            d.evidence.push(Evidence::SparseHole { offset: pos, len: start - pos });
        }
        let len = e.count.saturating_mul(bs).min(size - start);
        let placed = d_rt.geo.device_block(e.start, e.count).and_then(|b| {
            let at = b.checked_mul(bs)?.checked_add(d_rt.base)?;
            (at.checked_add(len)? <= src_len).then_some(at)
        });
        let (Some(at), Some((rgno, rgbno))) = (placed, d_rt.geo.split(e.start)) else {
            d.out_of_range = true;
            break;
        };
        if e.unwritten {
            d.evidence.push(Evidence::SparseHole { offset: start, len });
        } else {
            push_extent(&mut d.extents, VExtent { offset: at, len });
            d.blocks.push((rgno, rgbno, len.div_ceil(bs)));
        }
        pos = start + len;
    }
    if d.out_of_range {
        d.evidence.push(Evidence::DataOutOfRange);
    } else if pos < size && !ext.is_empty() {
        d.evidence.push(Evidence::SparseHole { offset: pos, len: size - pos });
    }
    d
}

fn layout(v: &XfsVolume, ext: &[Extent], size: u64) -> Data {
    let sb = &v.sb;
    let bs = u64::from(sb.block_size);
    let mut d = Data::default();
    let mut pos = 0u64; // file bytes placed
    let src_len = v.source().len();
    for e in ext {
        let start = e.offset.saturating_mul(bs);
        if start >= size {
            break;
        }
        if start < pos {
            continue; // overlapping records: damage
        }
        if start > pos {
            d.evidence.push(Evidence::SparseHole { offset: pos, len: start - pos });
        }
        let len = e.count.saturating_mul(bs).min(size - start);
        let Some((agno, agbno)) = sb.split_fsb(e.start) else {
            d.out_of_range = true;
            break;
        };
        if e.unwritten {
            d.evidence.push(Evidence::SparseHole { offset: start, len });
        } else {
            let Some(at) = sb.fsb_byte(e.start) else {
                d.out_of_range = true;
                break;
            };
            if at.saturating_add(len) > src_len || u64::from(agbno) + e.count > u64::from(sb.ag_blocks) {
                d.out_of_range = true;
                break;
            }
            push_extent(&mut d.extents, VExtent { offset: at, len });
            d.blocks.push((agno, u64::from(agbno), len.div_ceil(bs)));
        }
        pos = start + len;
    }
    if d.out_of_range {
        d.evidence.push(Evidence::DataOutOfRange);
    } else if pos < size && !ext.is_empty() {
        d.evidence.push(Evidence::SparseHole { offset: pos, len: size - pos });
    }
    d
}

#[derive(Debug)]
struct Node {
    parent: Option<u64>,
    name: String,
    dir: bool,
    origin: Origin,
    slot: Option<Slot>,
    /// How the name was found: `None` live; else (crc of its block, matched
    /// by position).
    removed: Option<(Option<bool>, bool)>,
}

fn name_of(b: &[u8]) -> String {
    String::from_utf8_lossy(b).replace('/', "_")
}

pub(crate) fn scan(
    v: &XfsVolume,
    opts: ScanOptions,
    progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
) -> Listing {
    let slots = read_inodes(v, opts, progress);
    let sb = &v.sb;
    let root = sb.root_ino;
    let mut nodes: Vec<Node> = Vec::new();
    // Live dirs: ino → node index (root: none).
    let mut live_dir: HashMap<u64, usize> = HashMap::new();
    let mut deleted_dir: HashMap<u64, usize> = HashMap::new();
    let mut named: HashSet<u64> = HashSet::new();
    let mut seen_names: HashSet<(u64, Vec<u8>, u64)> = HashSet::new();
    let mut queue: VecDeque<(u64, bool)> = VecDeque::new();
    let mut visited: HashSet<u64> = HashSet::new();
    queue.push_back((root, false));
    let mut folders = 0u64;
    while let Some((dino, deleted)) = queue.pop_front() {
        if !visited.insert(dino) || visited.len() > 1 << 24 {
            continue;
        }
        let Some(ds) = slots.get(&dino) else { continue };
        folders += 1;
        if folders % 256 == 0 && progress(ScanProgress::ReadingFolders { folders }).is_break() {
            break;
        }
        let (_, entries) = read_dir(v, ds, deleted);
        for (e, crc_ok) in entries {
            if !seen_names.insert((dino, e.name.clone(), e.ino)) {
                continue;
            }
            if !e.removed {
                // Live entry.
                let Some(s) = slots.get(&e.ino) else { continue };
                if !s.allocated {
                    continue;
                }
                let dir = s.inode.is_dir() || e.ftype == Some(dir::FT_DIR);
                named.insert(e.ino);
                nodes.push(Node {
                    parent: (dino != root).then_some(dino),
                    name: name_of(&e.name),
                    dir,
                    origin: Origin::Live,
                    slot: Some(s.clone()),
                    removed: None,
                });
                if dir {
                    live_dir.entry(e.ino).or_insert(nodes.len() - 1);
                    queue.push_back((e.ino, false));
                }
                continue;
            }
            // A removed name: pair it with its inode if that's free.
            let (ino, by_position) = if e.ino_low_only {
                let low = e.ino & 0xffff_ffff;
                let cands: Vec<u64> =
                    slots.iter().filter(|(i, s)| *i & 0xffff_ffff == low && !s.allocated).map(|(i, _)| *i).collect();
                match cands.as_slice() {
                    [one] => (Some(*one), true),
                    _ => (None, false),
                }
            } else {
                (Some(e.ino), false)
            };
            let slot = ino.and_then(|i| slots.get(&i));
            if slot.is_some_and(|s| s.allocated) {
                // The file lives on under another name (renamed or moved),
                // or the inode was reused: not a deleted file.
                continue;
            }
            let slot = slot.filter(|s| !s.inode.is_blank() || e.ftype.is_some());
            let dir = slot.map_or(e.ftype == Some(dir::FT_DIR), |s| {
                s.inode.is_dir() || (s.inode.mode == 0 && e.ftype == Some(dir::FT_DIR))
            });
            if let Some(i) = ino {
                named.insert(i);
            }
            nodes.push(Node {
                parent: (dino != root).then_some(dino),
                name: name_of(&e.name),
                dir,
                origin: Origin::Deleted,
                slot: slot.cloned(),
                removed: Some((crc_ok, by_position)),
            });
            if dir && let Some(i) = ino {
                deleted_dir.entry(i).or_insert(nodes.len() - 1);
                queue.push_back((i, true));
            }
        }
    }
    // Freed inodes no name was found for, that still say where their
    // data is.
    for (&ino, s) in &slots {
        if s.allocated || named.contains(&ino) || ino == root || !s.inode.is_file() {
            continue;
        }
        let (ext, _) = extents_of(v, s, true);
        if ext.is_empty() {
            continue;
        }
        nodes.push(Node {
            parent: None,
            name: format!("File (inode {ino})"),
            dir: false,
            origin: Origin::Orphaned,
            slot: Some(s.clone()),
            removed: Some((s.inode.crc_ok, false)),
        });
    }
    build(v, nodes, &live_dir, &deleted_dir)
}

fn build(
    v: &XfsVolume,
    nodes: Vec<Node>,
    live_dir: &HashMap<u64, usize>,
    deleted_dir: &HashMap<u64, usize>,
) -> Listing {
    let mut l = Listing::default();
    let mut ids: Vec<EntryId> = Vec::with_capacity(nodes.len());
    for n in &nodes {
        let i = n.slot.as_ref().map(|s| &s.inode);
        let mut e = NewEntry::synthetic_dir(None, n.name.clone());
        e.kind = if n.dir { EntryKind::Directory } else { EntryKind::File };
        e.origin = n.origin;
        e.created = i.and_then(|i| i.crtime);
        e.modified = i.and_then(|i| i.mtime);
        e.accessed = i.and_then(|i| i.atime);
        e.record_offset = n.slot.as_ref().map(|s| s.at);
        let mut ev = Vec::new();
        if let Some((crc_ok, by_position)) = n.removed {
            ev.push(Evidence::MarkedDeleted);
            if let Some(i) = i {
                match i.crc_ok {
                    Some(true) => ev.push(Evidence::MetadataChecksumValid),
                    Some(false) => ev.push(Evidence::MetadataChecksumInvalid),
                    None => {}
                }
            }
            if crc_ok == Some(false) && !ev.contains(&Evidence::MetadataChecksumInvalid) {
                ev.push(Evidence::MetadataChecksumInvalid);
            }
            if by_position {
                ev.push(Evidence::NameMatchedByPosition);
            }
        }
        if !n.dir {
            fill_file(v, n, &mut e, ev);
        } else {
            e.evidence = ev;
        }
        ids.push(l.push(e));
    }
    // Parents.
    let mut lost: Option<EntryId> = None;
    for (k, n) in nodes.iter().enumerate() {
        let parent = match n.parent {
            None if n.origin == Origin::Orphaned => {
                let top = *lost.get_or_insert_with(|| {
                    let t = l.push(NewEntry::synthetic_dir(None, "Lost folders"));
                    l.push(NewEntry::synthetic_dir(Some(t), "Files without a folder"))
                });
                Some(top)
            }
            None => None,
            Some(p) => live_dir.get(&p).or_else(|| deleted_dir.get(&p)).map(|&i| ids[i]),
        };
        set_parent(&mut l, ids[k], parent);
    }
    l
}

fn fill_file(v: &XfsVolume, n: &Node, e: &mut NewEntry, mut ev: Vec<Evidence>) {
    let Some(s) = &n.slot else {
        // Only the name survives.
        ev.push(Evidence::Unsupported { reason: NAME_ONLY_REASON.into() });
        e.evidence = ev;
        e.recoverability = Recoverability::NameOnly;
        return;
    };
    let i = &s.inode;
    let rt_dev = if i.flags & DIFLAG_REALTIME != 0 {
        match &v.rt {
            Rt::Here(d) => Some(&**d),
            Rt::Missing(m) => {
                e.size = i.size;
                ev.push(Evidence::Unsupported { reason: m.reason().into() });
                e.evidence = ev;
                e.recoverability = Recoverability::Damaged;
                return;
            }
            Rt::None => {
                // The flag without a realtime section: damage.
                e.size = i.size;
                ev.push(Evidence::DataOutOfRange);
                e.evidence = ev;
                e.recoverability = Recoverability::Damaged;
                return;
            }
        }
    } else {
        None
    };
    let live = n.origin == Origin::Live;
    let (ext, from_leftover) = extents_of(v, s, !live);
    let bs = u64::from(v.sb.block_size);
    let mut size = i.size;
    if !live && size == 0 && !ext.is_empty() {
        // The size was cleared: whole blocks up to the last extent.
        size = ext.iter().map(|x| x.offset.saturating_add(x.count)).max().unwrap_or(0).saturating_mul(bs);
    }
    e.size = size;
    if !live && size > 0 && ext.is_empty() {
        ev.push(Evidence::Unsupported { reason: NAME_ONLY_REASON.into() });
        e.evidence = ev;
        e.recoverability = Recoverability::NameOnly;
        return;
    }
    let d = match rt_dev {
        Some(r) => layout_rt(v, r, &ext, size),
        None => layout(v, &ext, size),
    };
    e.extents = d.extents;
    if live {
        e.recoverability = if d.out_of_range { Recoverability::Damaged } else { Recoverability::Full };
        ev.extend(d.evidence);
        e.evidence = ev;
        return;
    }
    // Deleted: blocks in use again count as reused.
    let (mut total, mut in_use, mut unknown) = (0u64, 0u64, false);
    for &(group, first, count) in &d.blocks {
        if let Some(r) = rt_dev {
            let n = count.min(1 << 24);
            let (used, unsure) = r.in_use(&**v.source(), &v.sb, group, first, n);
            total += n;
            in_use += used;
            unknown |= unsure;
            continue;
        }
        for k in 0..count.min(1 << 24) {
            total += 1;
            let b = u32::try_from(first.saturating_add(k)).unwrap_or(u32::MAX);
            match v.block_in_use(group, b) {
                Some(true) => in_use += 1,
                Some(false) => {}
                None => unknown = true,
            }
        }
    }
    if in_use > 0 {
        ev.push(Evidence::ClustersInUse { in_use, total });
    }
    if from_leftover || !ext.is_empty() {
        ev.push(Evidence::ChainFollowed);
    }
    let mut r = Recoverability::from_reuse(in_use, total);
    let doubtful = unknown || d.out_of_range || ev.contains(&Evidence::MetadataChecksumInvalid);
    if r == Recoverability::Full && doubtful && size > 0 {
        r = Recoverability::Damaged;
    }
    ev.extend(d.evidence);
    e.evidence = ev;
    e.recoverability = r;
}

fn set_parent(l: &mut Listing, id: EntryId, parent: Option<EntryId>) {
    let mut cur = parent;
    let mut guard = 0usize;
    while let Some(c) = cur {
        if c == id || guard > l.entries.len() {
            return;
        }
        cur = l.get(c).and_then(|e| e.parent);
        guard += 1;
    }
    l.reparent(id, parent);
}
