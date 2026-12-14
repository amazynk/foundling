//! Turning the current and older trees into a [`Listing`].
//!
//! 1. The current file-system trees (the top level, subvolumes and
//!    snapshots) are walked: their inodes are the live files.
//! 2. Older trees are read: the roots kept in the superblock copies' backup
//!    slots, the root items those older root trees list, and (with the
//!    orphan scan) every tree block left in the metadata area whose
//!    checksum, fsid, chunk-tree UUID and own address check out.
//! 3. An inode found in an older tree but not in the current one (or there
//!    with a different creation generation: the number was reused) is a
//!    deleted file. Its name and folder come from the older trees'
//!    `INODE_REF` and `DIR_INDEX` items, its data from their
//!    `EXTENT_DATA` items, newest first.
//! 4. A deleted file is called whole only when no extent overlaps space the
//!    current extent tree shows in use (except the very same extent, still
//!    held by a snapshot or clone) and the data checksums from the older
//!    checksum trees, where found, match what is on the disk now.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::ControlFlow;

use foundling_block::diag::Tally;
use foundling_block::read_tolerant;
use foundling_core::pieces::{Codec, Piece};
use foundling_core::{EntryId, EntryKind, Evidence, Extent, Listing, NewEntry, Origin, Recoverability, push_extent};

use crate::chunk::bg;
use crate::items::{
    self, DirEntry, ExtentKind, FileExtent, InodeItem, NODATASUM, Name, RootItem, RootRef, is_fs_tree, obj, ty,
};
use crate::tree::{Block, Reader};
use crate::volume::{BtrfsVolume, ScanOptions, ScanProgress};

/// Why an encrypted or otherwise encoded file can't be restored.
pub const ENCODED_REASON: &str = "stored by Linux (Btrfs) in an encoded form Foundling doesn't know";
/// More versions than this of one inode are damage or noise.
const MAX_VERSIONS: usize = 64;
/// More extent records than this for one file are damage.
const MAX_EXTENTS: usize = 1 << 20;

/// An item as found in one tree block.
#[derive(Debug, Clone)]
struct Rec<T> {
    v: T,
    /// The generation of the block it was found in.
    generation: u64,
    current: bool,
    /// Where the block is on the device.
    block: u64,
}

/// A file extent item: file offset, the item, and where its inline data
/// is on the device.
type Ext = (u64, FileExtent, u64);

#[derive(Debug, Default)]
struct TreeRecs {
    inodes: BTreeMap<u64, Vec<Rec<InodeItem>>>,
    names: BTreeMap<u64, Vec<Rec<Name>>>,
    extents: BTreeMap<u64, Vec<Rec<Ext>>>,
    /// Folder entries for subvolumes: (folder, name, tree id).
    subvols: Vec<Rec<(u64, Vec<u8>, u64)>>,
}

/// Where a run of checksums may be found: a leaf of a checksum tree, or
/// the root of an older checksum tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CsumSource {
    Leaf { addr: u64, first: u64, last: u64 },
    Root { addr: u64, level: u8 },
}

#[derive(Debug, Default)]
struct Pool {
    trees: BTreeMap<u64, TreeRecs>,
    /// Older root items: tree id → (root item, generation of the block).
    old_roots: Vec<(u64, RootItem, u64)>,
    old_refs: BTreeMap<(u64, u64), (RootRef, u64)>,
    /// Checksum sources by generation.
    csums: Vec<(u64, CsumSource)>,
    /// Blocks already read (any tree).
    seen: HashSet<u64>,
    blocks: u64,
}

impl Pool {
    fn tree(&mut self, id: u64) -> &mut TreeRecs {
        self.trees.entry(id).or_default()
    }

    /// Take a file-system tree leaf's items.
    fn ingest_fs(&mut self, tree: u64, b: &Block, current: bool) {
        let generation = b.header.generation;
        let block = b.physical;
        let t = self.tree(tree);
        fn rec<T>(v: T, generation: u64, current: bool, block: u64) -> Rec<T> {
            Rec { v, generation, current, block }
        }
        for it in b.items() {
            let d = b.item_data(&it);
            let k = it.key;
            if k.objectid < obj::FIRST_FREE || k.objectid > obj::LAST_FREE {
                continue;
            }
            match k.ty {
                ty::INODE_ITEM => {
                    if let Some(i) = InodeItem::parse(d) {
                        let v = t.inodes.entry(k.objectid).or_default();
                        if v.len() < MAX_VERSIONS {
                            v.push(rec(i, generation, current, block));
                        }
                    }
                }
                ty::INODE_REF => {
                    for n in items::inode_refs(k.offset, d) {
                        push_name(t, k.objectid, rec(n, generation, current, block));
                    }
                }
                ty::INODE_EXTREF => {
                    for n in items::inode_extrefs(d) {
                        push_name(t, k.objectid, rec(n, generation, current, block));
                    }
                }
                ty::DIR_INDEX | ty::DIR_ITEM => {
                    for DirEntry { location, name, .. } in items::dir_entries(d) {
                        let index = if k.ty == ty::DIR_INDEX { k.offset } else { 0 };
                        if location.ty == ty::INODE_ITEM {
                            push_name(
                                t,
                                location.objectid,
                                rec(Name { parent: k.objectid, index, name }, generation, current, block),
                            );
                        } else if location.ty == ty::ROOT_ITEM
                            && is_fs_tree(location.objectid)
                            && t.subvols.len() < 1 << 16
                        {
                            t.subvols.push(rec((k.objectid, name, location.objectid), generation, current, block));
                        }
                    }
                }
                ty::EXTENT_DATA => {
                    if let Some(fe) = FileExtent::parse(d) {
                        let at = (it.at as u64).saturating_add(21);
                        let v = t.extents.entry(k.objectid).or_default();
                        if v.len() < MAX_EXTENTS {
                            v.push(rec((k.offset, fe, block.saturating_add(at)), generation, current, block));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Take an older root tree leaf's root items and refs.
    fn ingest_root_tree(&mut self, b: &Block) {
        let g = b.header.generation;
        for it in b.items() {
            let d = b.item_data(&it);
            match it.key.ty {
                ty::ROOT_ITEM => {
                    if let Some(r) = RootItem::parse(d)
                        && self.old_roots.len() < 1 << 16
                    {
                        self.old_roots.push((it.key.objectid, r, g));
                    }
                }
                ty::ROOT_REF => {
                    if let Some(r) = RootRef::parse(d) {
                        let e = self.old_refs.entry((it.key.objectid, it.key.offset)).or_insert((r.clone(), g));
                        if g > e.1 {
                            *e = (r, g);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn ingest_csum_leaf(&mut self, b: &Block) {
        let items = b.items();
        let (Some(f), Some(l)) = (items.first(), items.last()) else { return };
        if self.csums.len() < 1 << 22 {
            self.csums.push((
                b.header.generation,
                CsumSource::Leaf { addr: b.header.bytenr, first: f.key.offset, last: l.key.offset },
            ));
        }
    }

    /// Take any leaf found by the orphan scan or an older root.
    fn ingest_any(&mut self, b: &Block) {
        let owner = b.header.owner;
        if is_fs_tree(owner) {
            self.ingest_fs(owner, b, false);
        } else if owner == obj::ROOT_TREE {
            self.ingest_root_tree(b);
        } else if owner == obj::CSUM_TREE {
            self.ingest_csum_leaf(b);
        }
    }
}

fn push_name(t: &mut TreeRecs, ino: u64, r: Rec<Name>) {
    let v = t.names.entry(ino).or_default();
    // A DIR_ITEM and DIR_INDEX and INODE_REF all name the same link.
    if let Some(same) = v.iter_mut().find(|o| o.v.parent == r.v.parent && o.v.name == r.v.name) {
        if r.generation > same.generation || (r.current && !same.current) {
            let index = if r.v.index != 0 { r.v.index } else { same.v.index };
            *same = Rec { v: Name { index, ..r.v }, ..r };
        }
        return;
    }
    if v.len() < MAX_VERSIONS {
        v.push(r);
    }
}

/// Read everything: current trees, older roots and (optionally) leftover
/// blocks.
fn collect(v: &BtrfsVolume, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Pool {
    let reader = v.reader();
    let mut pool = Pool::default();
    // 1. Current trees, each with its own `seen` (snapshots share blocks).
    let mut current_blocks: HashSet<u64> = HashSet::new();
    for (id, r) in v.fs_roots() {
        let mut seen = HashSet::new();
        let stats =
            reader.walk(r.bytenr, Some((r.generation, r.level)), &mut seen, &mut |b| pool.ingest_fs(id, b, true));
        v.note_unreadable(&stats);
        current_blocks.extend(seen);
        pool.blocks += stats.blocks;
        if progress(ScanProgress::ReadingTrees { blocks: pool.blocks }).is_break() {
            return pool;
        }
    }
    pool.seen = current_blocks;
    // The current csum tree, for live data; older ones for deleted data.
    if let Some(r) = v.roots.get(&obj::CSUM_TREE) {
        pool.csums.push((r.generation, CsumSource::Root { addr: r.bytenr, level: r.level }));
    }
    // 2. Older roots from every superblock copy's backup slots.
    let mut root_trees: Vec<(u64, u64, u8)> = Vec::new();
    for s in &v.sbs {
        for b in &s.backups {
            if b.tree_root != 0 && b.tree_root != v.sb.root {
                root_trees.push((b.tree_root, b.tree_root_gen, b.tree_root_level));
            }
            if b.csum_root != 0 {
                pool.csums.push((b.csum_root_gen, CsumSource::Root { addr: b.csum_root, level: b.csum_root_level }));
            }
            if b.fs_root != 0 {
                pool.old_roots.push((
                    obj::FS_TREE,
                    RootItem {
                        generation: b.fs_root_gen,
                        bytenr: b.fs_root,
                        level: b.fs_root_level,
                        flags: 0,
                        otime: None,
                    },
                    b.fs_root_gen,
                ));
            }
        }
    }
    root_trees.sort_unstable();
    root_trees.dedup();
    for (root, generation, level) in root_trees {
        let mut seen = std::mem::take(&mut pool.seen);
        let stats = reader.walk(root, Some((generation, level)), &mut seen, &mut |b| pool.ingest_root_tree(b));
        pool.seen = seen;
        pool.blocks += stats.blocks;
    }
    walk_old_roots(&reader, &mut pool, 0);
    if progress(ScanProgress::ReadingTrees { blocks: pool.blocks }).is_break() {
        return pool;
    }
    // 3. Every block of the metadata area.
    if opts.orphan_scan {
        let n = u64::from(v.sb.nodesize);
        let areas: Vec<(u64, u64)> = v
            .map
            .chunks()
            .filter(|c| c.flags & (bg::METADATA | bg::SYSTEM) != 0)
            .map(|c| (c.logical, c.length))
            .collect();
        let total: u64 = areas.iter().map(|a| a.1 / n).sum();
        let mut done = 0u64;
        let before = pool.old_roots.len();
        for (start, len) in areas {
            let mut addr = start.next_multiple_of(n);
            while addr.saturating_add(n) <= start.saturating_add(len) {
                if !pool.seen.contains(&addr)
                    && let Ok(b) = reader.read(addr, None)
                {
                    pool.seen.insert(addr);
                    if b.header.level == 0 {
                        pool.ingest_any(&b);
                    }
                }
                done += 1;
                if done % 4096 == 0 && progress(ScanProgress::OrphanScan { done, total }).is_break() {
                    return pool;
                }
                addr = addr.saturating_add(n);
            }
        }
        // Roots named by leftover root-tree leaves lead to whatever of
        // those trees is still intact.
        walk_old_roots(&reader, &mut pool, before);
        let _ = progress(ScanProgress::OrphanScan { done: total, total });
    }
    pool
}

/// Walk the older file-system and checksum trees in `pool.old_roots[from..]`.
fn walk_old_roots(reader: &Reader<'_>, pool: &mut Pool, from: usize) {
    let roots: Vec<(u64, RootItem)> = pool.old_roots[from..].iter().map(|&(id, r, _)| (id, r)).collect();
    for (id, r) in roots {
        if id == obj::CSUM_TREE {
            pool.csums.push((r.generation, CsumSource::Root { addr: r.bytenr, level: r.level }));
            continue;
        }
        if !is_fs_tree(id) {
            continue;
        }
        let mut seen = std::mem::take(&mut pool.seen);
        let stats =
            reader.walk(r.bytenr, Some((r.generation, r.level)), &mut seen, &mut |b| pool.ingest_fs(id, b, false));
        pool.seen = seen;
        pool.blocks += stats.blocks;
    }
}

/// Checksum lookups in older checksum trees and leaves.
struct Csums<'a> {
    reader: Reader<'a>,
    /// Sources, oldest generation first.
    sources: Vec<(u64, CsumSource)>,
    size: usize,
    sector: u64,
    cache: std::cell::RefCell<HashMap<u64, Option<Block>>>,
}

impl Csums<'_> {
    fn block(&self, addr: u64, expect: Option<(u64, u8)>) -> Option<Block> {
        let mut c = self.cache.borrow_mut();
        if c.len() > 256 {
            c.clear();
        }
        c.entry(addr).or_insert_with(|| self.reader.read(addr, expect).ok()).clone()
    }

    /// The checksum of each sector of logical `start..start + n × sector`,
    /// from the oldest source at or after `min_gen` that has it.
    fn lookup(&self, start: u64, n: u64, min_gen: u64) -> Vec<Option<Vec<u8>>> {
        let mut out: Vec<Option<Vec<u8>>> = vec![None; n.min(1 << 16) as usize];
        let n = out.len() as u64;
        let end = start.saturating_add(n.saturating_mul(self.sector));
        for &(g, src) in &self.sources {
            if g < min_gen {
                continue;
            }
            if out.iter().all(Option::is_some) {
                break;
            }
            match src {
                CsumSource::Leaf { addr, first, last } => {
                    // An item starting before `end` may cover the range;
                    // items can start well before `start`.
                    if first >= end || last.saturating_add(1 << 30) < start {
                        continue;
                    }
                    if let Some(b) = self.block(addr, Some((g, 0))) {
                        self.fill(&b, start, end, &mut out);
                    }
                }
                CsumSource::Root { addr, level } => {
                    let mut pos = start;
                    let mut guard = 0;
                    while pos < end && guard < 64 {
                        guard += 1;
                        let i = ((pos - start) / self.sector) as usize;
                        if out.get(i).is_some_and(Option::is_some) {
                            pos += self.sector;
                            continue;
                        }
                        let key = BtrfsVolume::csum_key(pos);
                        let Some((b, _)) = self.reader.search(addr, Some((g, level)), key) else { break };
                        let before = out.iter().filter(|o| o.is_some()).count();
                        self.fill(&b, start, end, &mut out);
                        if out.iter().filter(|o| o.is_some()).count() == before {
                            pos += self.sector;
                        }
                    }
                }
            }
        }
        out
    }

    fn fill(&self, b: &Block, start: u64, end: u64, out: &mut [Option<Vec<u8>>]) {
        for it in b.items() {
            if it.key.objectid != obj::EXTENT_CSUM || it.key.ty != ty::EXTENT_CSUM {
                continue;
            }
            let d = b.item_data(&it);
            let count = (d.len() / self.size) as u64;
            let s = it.key.offset;
            let e = s.saturating_add(count.saturating_mul(self.sector));
            if e <= start || s >= end {
                continue;
            }
            let mut pos = s.max(start).next_multiple_of(self.sector);
            while pos < e.min(end) {
                let src_i = ((pos - s) / self.sector) as usize * self.size;
                let dst_i = ((pos - start) / self.sector) as usize;
                if let (Some(slot), Some(c)) = (out.get_mut(dst_i), d.get(src_i..src_i + self.size))
                    && slot.is_none()
                {
                    *slot = Some(c.to_vec());
                }
                pos += self.sector;
            }
        }
    }
}

/// A file's data, laid out.
#[derive(Debug, Default)]
struct Data {
    extents: Vec<Extent>,
    evidence: Vec<Evidence>,
    unsupported: Option<&'static str>,
    /// Regular extents: (disk logical, disk length, generation).
    disk: Vec<(u64, u64, u64)>,
    /// Bytes no copy on this device holds.
    not_here: bool,
}

/// Where the chosen extent items put the file's bytes.
fn paint(recs: &[&Rec<Ext>], size: u64) -> Vec<(u64, u64, Ext)> {
    // Newest block first: its items win where they overlap older ones.
    let mut order: Vec<&&Rec<Ext>> = recs.iter().collect();
    order.sort_by_key(|r| (std::cmp::Reverse(r.generation), r.v.0));
    let mut out: Vec<(u64, u64, Ext)> = Vec::new();
    for r in order {
        let (off, fe, _) = r.v;
        let len = fe.file_len();
        let (s, e) = (off, off.saturating_add(len).min(size.max(off)));
        if s >= e {
            continue;
        }
        // The parts of s..e not yet painted.
        let mut gaps = vec![(s, e)];
        for &(a, b, _) in &out {
            gaps = gaps
                .into_iter()
                .flat_map(|(x, y)| {
                    if b <= x || a >= y {
                        vec![(x, y)]
                    } else {
                        let mut v = Vec::new();
                        if a > x {
                            v.push((x, a));
                        }
                        if b < y {
                            v.push((b, y));
                        }
                        v
                    }
                })
                .collect();
            if gaps.is_empty() {
                break;
            }
        }
        out.extend(gaps.into_iter().map(|(x, y)| (x, y, r.v)));
        if out.len() > MAX_EXTENTS {
            break;
        }
    }
    out.sort_by_key(|p| p.0);
    out
}

fn layout(v: &BtrfsVolume, painted: &[(u64, u64, Ext)], size: u64) -> Data {
    let mut d = Data::default();
    let mut pieces: Vec<Piece> = Vec::new();
    let mut need_pieces = false;
    for &(s, e, (off, fe, inline_at)) in painted {
        let len = e - s;
        let into = s - off;
        if fe.encryption != 0 || fe.other_encoding != 0 {
            d.unsupported = Some(ENCODED_REASON);
        }
        let codec = match fe.compression {
            0 => Codec::Plain,
            1 => Codec::Zlib,
            3 => Codec::Zstd,
            2 => Codec::Lzo { sector: v.sb.sectorsize },
            _ => {
                d.unsupported = Some(ENCODED_REASON);
                Codec::Plain
            }
        };
        if codec != Codec::Plain {
            need_pieces = true;
        }
        match fe.kind {
            ExtentKind::Inline { len: ilen, .. } => {
                let stored_len = ilen as u64;
                let (stored, skip) = if codec == Codec::Plain {
                    (
                        vec![Extent {
                            offset: inline_at.saturating_add(into),
                            len: len.min(stored_len.saturating_sub(into)),
                        }],
                        0,
                    )
                } else {
                    (vec![Extent { offset: inline_at, len: stored_len }], into)
                };
                let decoded_len = if codec == Codec::Plain { stored[0].len } else { fe.ram_bytes };
                pieces.push(Piece { file_offset: s, len, codec, stored, skip, decoded_len });
            }
            ExtentKind::Prealloc { .. } => {}
            ExtentKind::Regular { disk_bytenr, disk_num_bytes, offset, .. } => {
                if disk_bytenr == 0 {
                    continue; // a hole
                }
                d.disk.push((disk_bytenr, disk_num_bytes, fe.generation));
                let (from, n, skip, decoded_len) = if codec == Codec::Plain {
                    (disk_bytenr.saturating_add(offset).saturating_add(into), len, 0, len)
                } else {
                    (disk_bytenr, disk_num_bytes, offset.saturating_add(into), fe.ram_bytes)
                };
                let mut stored = Vec::new();
                for p in v.map.map_range_any(from, n) {
                    match p.physical {
                        Some(ph) => push_extent(&mut stored, Extent { offset: ph, len: p.len }),
                        None => {
                            d.not_here = true;
                            need_pieces = true;
                        }
                    }
                }
                if d.not_here && codec == Codec::Plain {
                    // Keep file positions right: a plain piece per run, with
                    // the parts not on this device left out (reported missing).
                    let mut pos = s;
                    for p in v.map.map_range_any(from, n) {
                        let st = p.physical.map(|ph| vec![Extent { offset: ph, len: p.len }]).unwrap_or_default();
                        pieces.push(Piece {
                            file_offset: pos,
                            len: p.len,
                            codec,
                            stored: st,
                            skip: 0,
                            decoded_len: p.len,
                        });
                        pos = pos.saturating_add(p.len);
                    }
                    continue;
                }
                pieces.push(Piece { file_offset: s, len, codec, stored, skip, decoded_len });
            }
        }
    }
    if need_pieces {
        for p in &pieces {
            for e in &p.stored {
                push_extent(&mut d.extents, *e);
            }
        }
        if d.not_here {
            d.evidence.push(Evidence::DataOutOfRange);
        }
        d.evidence.push(Evidence::Pieces { pieces });
    } else {
        // Plain: extents in file order, holes as sparse holes.
        let mut pos = 0u64;
        for p in pieces {
            if p.file_offset > pos {
                d.evidence.push(Evidence::SparseHole { offset: pos, len: p.file_offset - pos });
            }
            for e in p.stored {
                push_extent(&mut d.extents, e);
            }
            pos = p.file_offset.saturating_add(p.len);
        }
        if pos < size {
            d.evidence.push(Evidence::SparseHole { offset: pos, len: size - pos });
        }
    }
    d
}

/// Evidence and verdict for a deleted file's data.
fn deleted_verdict(v: &BtrfsVolume, csums: &Csums<'_>, d: &Data, flags: u64) -> (Vec<Evidence>, Recoverability) {
    let mut ev = vec![Evidence::MarkedDeleted, Evidence::MetadataChecksumValid];
    let sector = u64::from(v.sb.sectorsize);
    let (mut total, mut bad, mut checked, mut matched) = (0u64, 0u64, 0u64, 0u64);
    let mut reuse_unknown = false;
    let src = &**v.source();
    for &(start, len, generation) in &d.disk {
        let n = len.div_ceil(sector).min(1 << 16);
        total += n;
        // Sectors the current extent tree shows in use (not by this very
        // extent, which a snapshot or clone may still hold).
        let mut used = vec![false; n as usize];
        if v.alloc.is_none() || !v.alloc_complete {
            reuse_unknown = true;
        }
        for a in v.allocs(start, len) {
            if a.start == start && a.len == len && a.generation == generation {
                continue;
            }
            let (s, e) = (a.start.max(start), a.start.saturating_add(a.len).min(start.saturating_add(len)));
            let mut p = s;
            while p < e {
                if let Some(u) = used.get_mut(((p - start) / sector) as usize) {
                    *u = true;
                }
                p += sector;
            }
        }
        // Checksums, for the sectors not reused, against each copy.
        let want = flags & NODATASUM == 0;
        let sums = if want { csums.lookup(start, n, generation) } else { Vec::new() };
        let mut best: Option<Vec<Option<bool>>> = None;
        for copy in 0..v.map.copies(start) {
            let mut res: Vec<Option<bool>> = vec![None; n as usize];
            for (i, s) in sums.iter().enumerate() {
                let Some(s) = s else { continue };
                let at = start + i as u64 * sector;
                let Some(ph) = v.map.physical(at, sector, copy) else { continue };
                let mut buf = vec![0u8; sector as usize];
                if !read_tolerant(src, ph, &mut buf).is_complete() {
                    res[i] = Some(false);
                    continue;
                }
                res[i] = Some(v.sb.csum_type.matches(&buf, s));
            }
            let good = |r: &Vec<Option<bool>>| r.iter().filter(|x| **x == Some(true)).count();
            if best.as_ref().is_none_or(|b| good(&res) > good(b)) {
                best = Some(res);
            }
        }
        let res = best.unwrap_or_else(|| vec![None; n as usize]);
        for (i, &u) in used.iter().enumerate() {
            let r = res.get(i).copied().flatten();
            if r.is_some() {
                checked += 1;
            }
            if r == Some(true) {
                matched += 1;
            }
            if u || r == Some(false) {
                bad += 1;
            }
        }
    }
    if bad > 0 {
        ev.push(Evidence::ClustersInUse { in_use: bad, total });
    }
    let all_verified = total > 0 && checked == total && matched == total;
    if all_verified {
        // Every sector's checksum from the time the file was written
        // matches what is on the disk now.
        ev.push(Evidence::StructureValid);
    }
    ev.push(Evidence::ChainFollowed);
    let mut verdict = Recoverability::from_reuse(bad, total);
    if verdict == Recoverability::Full && reuse_unknown && !all_verified && total > 0 {
        // Nothing says whether the space was reused.
        verdict = Recoverability::Damaged;
    }
    if d.not_here && verdict == Recoverability::Full {
        verdict = Recoverability::Damaged;
    }
    if d.unsupported.is_some() && verdict == Recoverability::Full {
        verdict = Recoverability::Damaged;
    }
    (ev, verdict)
}

/// A node of the listing being built.
#[derive(Debug)]
struct Node {
    tree: u64,
    ino: u64,
    parent: u64,
    name: String,
    dir: bool,
    origin: Origin,
    inode: Option<InodeItem>,
    block: u64,
    /// For files: the chosen extent items.
    painted: Vec<(u64, u64, Ext)>,
}

fn name_of(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(b).into_owned();
    if s.is_empty() || s == "." || s == ".." { "(no name)".into() } else { s.replace('/', "_") }
}

pub(crate) fn scan(
    v: &BtrfsVolume,
    opts: ScanOptions,
    progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
) -> Listing {
    let mut pool = collect(v, opts, progress);
    let mut skipped = Tally::new(module_path!(), "btrfs: older records not used");
    pool.csums.sort_by_key(|&(g, s)| (g, matches!(s, CsumSource::Root { .. })));
    pool.csums.dedup();
    let csums = Csums {
        reader: v.reader(),
        sources: std::mem::take(&mut pool.csums),
        size: v.sb.csum_type.size(),
        sector: u64::from(v.sb.sectorsize),
        cache: Default::default(),
    };
    let current_trees: HashSet<u64> = v.fs_roots().into_iter().map(|(id, _)| id).collect();

    // Nodes: live ones from the current trees, then deleted ones.
    let mut nodes: Vec<Node> = Vec::new();
    for (&tree, t) in &pool.trees {
        for (&ino, versions) in &t.inodes {
            let cur = versions.iter().find(|r| r.current);
            // Live.
            if let Some(c) = cur {
                if ino == obj::ROOT_DIR {
                    continue;
                }
                let names: Vec<&Rec<Name>> =
                    t.names.get(&ino).map(|n| n.iter().filter(|r| r.current).collect()).unwrap_or_default();
                let painted = if c.v.is_file() {
                    let recs: Vec<&Rec<Ext>> =
                        t.extents.get(&ino).map(|e| e.iter().filter(|r| r.current).collect()).unwrap_or_default();
                    paint(&recs, c.v.size)
                } else {
                    Vec::new()
                };
                if names.is_empty() {
                    // Linked from nowhere (being deleted when the volume was
                    // last written): listed under lost folders.
                    nodes.push(node(tree, ino, u64::MAX, format!("File (inode {ino})"), c, Origin::Live, painted));
                    continue;
                }
                for n in names {
                    nodes.push(node(tree, ino, n.v.parent, name_of(&n.v.name), c, Origin::Live, painted.clone()));
                }
            }
            // Deleted: older versions created at a generation the current
            // inode (if any) wasn't.
            let mut groups: BTreeMap<u64, &Rec<InodeItem>> = BTreeMap::new();
            for r in versions.iter().filter(|r| !r.current) {
                if cur.is_some_and(|c| c.v.generation == r.v.generation) {
                    continue;
                }
                let best = groups.entry(r.v.generation).or_insert(r);
                if (r.v.transid, r.generation) > (best.v.transid, best.generation) {
                    *best = r;
                }
            }
            for (_, r) in groups {
                if ino == obj::ROOT_DIR && current_trees.contains(&tree) {
                    continue;
                }
                if !(r.v.is_dir() || r.v.is_file()) {
                    skipped.note("", "not a file or folder", || format!("inode {ino} of tree {tree}"));
                    continue;
                }
                let born = r.v.generation;
                let name = t.names.get(&ino).and_then(|n| {
                    n.iter()
                        .filter(|x| !x.current && x.generation >= born && x.generation <= r.generation.max(born))
                        .max_by_key(|x| x.generation)
                        .or_else(|| {
                            n.iter().filter(|x| !x.current && x.generation >= born).max_by_key(|x| x.generation)
                        })
                });
                let painted = if r.v.is_file() {
                    let recs: Vec<&Rec<Ext>> = t
                        .extents
                        .get(&ino)
                        .map(|e| {
                            e.iter()
                                .filter(|x| {
                                    !x.current
                                        && x.v.1.generation >= born
                                        && x.v.1.generation <= r.v.transid.max(born)
                                        && x.generation >= born
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    paint(&recs, r.v.size)
                } else {
                    Vec::new()
                };
                let (parent, nm) = match name {
                    Some(n) => (n.v.parent, name_of(&n.v.name)),
                    None => (u64::MAX, format!("File (inode {ino})")),
                };
                nodes.push(node(tree, ino, parent, nm, r, Origin::Deleted, painted));
            }
        }
    }
    if !skipped.is_empty() {
        skipped.log(log::Level::Debug);
    }
    build(v, &pool, &csums, &current_trees, nodes)
}

fn node(
    tree: u64,
    ino: u64,
    parent: u64,
    name: String,
    r: &Rec<InodeItem>,
    origin: Origin,
    painted: Vec<(u64, u64, Ext)>,
) -> Node {
    Node { tree, ino, parent, name, dir: r.v.is_dir(), origin, inode: Some(r.v.clone()), block: r.block, painted }
}

/// Push the nodes into a listing, folders first, and place each.
fn build(v: &BtrfsVolume, pool: &Pool, csums: &Csums<'_>, current_trees: &HashSet<u64>, nodes: Vec<Node>) -> Listing {
    let mut l = Listing::default();
    // Subvolume folders: every tree other than the top level.
    let mut tree_ids: Vec<u64> = pool.trees.keys().copied().filter(|&t| t != obj::FS_TREE).collect();
    tree_ids.extend(current_trees.iter().copied().filter(|&t| t != obj::FS_TREE));
    tree_ids.sort_unstable();
    tree_ids.dedup();
    let mut tree_folder: HashMap<u64, EntryId> = HashMap::new();
    // (tree, parent tree, folder in it)
    let mut tree_place: Vec<(u64, u64, u64)> = Vec::new();
    for &t in &tree_ids {
        let live = current_trees.contains(&t);
        let r = v
            .root_refs
            .iter()
            .find(|((_, c), _)| *c == t)
            .map(|(&(p, _), r)| (p, r.clone()))
            .or_else(|| pool.old_refs.iter().find(|((_, c), _)| *c == t).map(|(&(p, _), (r, _))| (p, r.clone())));
        // Fall back to a folder entry naming the subvolume.
        let r = r.or_else(|| {
            pool.trees.iter().find_map(|(&p, tr)| {
                tr.subvols
                    .iter()
                    .filter(|s| s.v.2 == t)
                    .max_by_key(|s| (s.current, s.generation))
                    .map(|s| (p, RootRef { dirid: s.v.0, sequence: 0, name: s.v.1.clone() }))
            })
        });
        let (name, place) = match r {
            Some((p, rr)) => (name_of(&rr.name), Some((p, rr.dirid))),
            None => (format!("Subvolume {t}"), None),
        };
        let mut e = NewEntry::synthetic_dir(None, name);
        e.origin = if live { Origin::Live } else { Origin::Deleted };
        if !live {
            e.evidence = vec![Evidence::MarkedDeleted];
        }
        let id = l.push(e);
        tree_folder.insert(t, id);
        if let Some((p, d)) = place {
            tree_place.push((t, p, d));
        }
    }
    // Folders, then files.
    let mut dir_entry: HashMap<(u64, u64), EntryId> = HashMap::new();
    let mut deleted_dir: HashMap<(u64, u64), EntryId> = HashMap::new();
    let mut placed: Vec<(EntryId, u64, u64)> = Vec::new();
    for n in nodes.iter().filter(|n| n.dir) {
        let i = n.inode.as_ref();
        let mut e = NewEntry::synthetic_dir(None, n.name.clone());
        e.origin = n.origin;
        e.created = i.and_then(|i| i.otime);
        e.modified = i.and_then(|i| i.mtime);
        e.accessed = i.and_then(|i| i.atime);
        e.record_offset = Some(n.block);
        if n.origin == Origin::Deleted {
            e.evidence = vec![Evidence::MarkedDeleted, Evidence::MetadataChecksumValid];
        }
        let id = l.push(e);
        if n.origin == Origin::Live {
            dir_entry.entry((n.tree, n.ino)).or_insert(id);
        } else {
            deleted_dir.entry((n.tree, n.ino)).or_insert(id);
        }
        placed.push((id, n.tree, n.parent));
    }
    for n in nodes.iter().filter(|n| !n.dir) {
        let i = n.inode.as_ref();
        let size = i.map_or(0, |i| i.size);
        let d = layout(v, &n.painted, size);
        let (mut evidence, recoverability) = if n.origin == Origin::Deleted {
            let (ev, r) = deleted_verdict(v, csums, &d, i.map_or(0, |i| i.flags));
            (ev, r)
        } else {
            let r = if d.unsupported.is_some() || d.not_here { Recoverability::Damaged } else { Recoverability::Full };
            (Vec::new(), r)
        };
        evidence.extend(d.evidence);
        if let Some(reason) = d.unsupported {
            evidence.push(Evidence::Unsupported { reason: reason.into() });
        }
        let id = l.push(NewEntry {
            parent: None,
            name: n.name.clone(),
            kind: EntryKind::File,
            origin: n.origin,
            size,
            extents: d.extents,
            created: i.and_then(|i| i.otime),
            modified: i.and_then(|i| i.mtime),
            accessed: i.and_then(|i| i.atime),
            recoverability,
            evidence,
            record_offset: Some(n.block),
        });
        placed.push((id, n.tree, n.parent));
    }
    // Where a folder inode is: its tree's folder for the root, else the
    // live folder, else a deleted one.
    let mut lost_top: Option<EntryId> = None;
    let mut lost: HashMap<(u64, u64), EntryId> = HashMap::new();
    let mut resolve = |l: &mut Listing, tree: u64, dir: u64| -> Option<EntryId> {
        if dir == obj::ROOT_DIR {
            return tree_folder.get(&tree).copied();
        }
        if let Some(&id) = dir_entry.get(&(tree, dir)).or_else(|| deleted_dir.get(&(tree, dir))) {
            return Some(id);
        }
        let top = *lost_top.get_or_insert_with(|| l.push(NewEntry::synthetic_dir(None, "Lost folders")));
        let name = if dir == u64::MAX {
            if tree == obj::FS_TREE {
                "Files without a folder".to_string()
            } else {
                format!("Files without a folder (subvolume {tree})")
            }
        } else if tree == obj::FS_TREE {
            format!("Folder (inode {dir})")
        } else {
            format!("Folder (inode {dir} in subvolume {tree})")
        };
        Some(*lost.entry((tree, dir)).or_insert_with(|| l.push(NewEntry::synthetic_dir(Some(top), name))))
    };
    for (t, p, d) in tree_place {
        let parent = resolve(&mut l, p, d);
        if let Some(&id) = tree_folder.get(&t) {
            set_parent(&mut l, id, parent);
        }
    }
    for (id, tree, parent) in placed {
        let p = resolve(&mut l, tree, parent);
        set_parent(&mut l, id, p);
    }
    // Empty subvolume folders of deleted trees stay listed.
    l
}

/// Make `parent` the parent of `id` unless that would make a loop.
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
