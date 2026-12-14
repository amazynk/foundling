//! Turning catalog records, live and left over, into a [`Listing`].
//!
//! 1. Every node of the catalog, extents overflow and attributes trees is
//!    read. Nodes on the leaf chain (or marked in use) give the live
//!    records; their slack, and free nodes, give leftovers.
//! 2. The journal's buffer is searched, 512 bytes at a time, for copies of
//!    leaf nodes, and their records count as leftovers too.
//! 3. Optionally, free blocks are searched the same way.
//! 4. A leftover file or folder record whose id is still live is an older
//!    copy and is ignored. The others are deleted files and folders: for
//!    each id, the copy changed last is used. Their folders come from the
//!    parent ids in their keys (live folders, deleted folders, or else
//!    "Lost folders").
//! 5. Blocks are given one rightful owner (live files first, then newer
//!    deleted files), and deleted files are classified against the owners
//!    and the allocation bitmap.

use foundling_block::diag::Tally;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::{ControlFlow, Range};

use foundling_core::decmpfs;
use foundling_core::{EntryId, EntryKind, Evidence, Extent, Listing, NewEntry, Origin, Recoverability, push_extent};

use crate::btree::{Descriptor, TreeFile, carve_region, leaf_shape, record_offsets};
use crate::header::{Extent as BlockRun, ForkData};
use crate::records::{
    CatalogKey, CatalogRecord, File, Folder, Limits, ROOT_ID, attr_record, catalog_record, extents_record,
};
use crate::volume::{HfsVolume, ScanOptions, ScanProgress};
use crate::{nfc, time};

/// The hidden folder holding hard-linked files' data, in the root.
const PRIVATE_DATA: &str = "\0\0\0\0HFS+ Private Data";
/// The hidden folder holding hard-linked folders (Time Machine).
const PRIVATE_DIR_DATA: &str = ".HFS+ Private Directory Data\r";
/// Bytes of a tree file or the journal read at a time.
const CHUNK: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeKind {
    Catalog,
    Extents,
    Attributes,
}

/// A catalog record and where it was found.
#[derive(Debug, Clone)]
struct CatHit {
    key: CatalogKey,
    rec: CatalogRecord,
    offset: u64,
}

/// A `com.apple.decmpfs` attribute: its value and where the bytes after
/// its 16-byte header are on the volume.
#[derive(Debug, Clone)]
struct DecmpfsHit {
    header: decmpfs::Header,
    payload: Vec<Extent>,
}

#[derive(Debug, Default)]
struct Gathered {
    live: Vec<CatHit>,
    stale: Vec<CatHit>,
    ext_live: HashMap<(u32, u8, u32), [BlockRun; 8]>,
    ext_stale: HashMap<(u32, u8, u32), [BlockRun; 8]>,
    attr_live: HashMap<u32, DecmpfsHit>,
    attr_stale: HashMap<u32, DecmpfsHit>,
    stopped: bool,
    skipped: Skipped,
}

/// What the tree pass couldn't use, and why (for the log).
#[derive(Debug)]
struct Skipped(Tally);

impl Default for Skipped {
    fn default() -> Self {
        Self(Tally::new(module_path!(), "HFS+: B-tree nodes and records skipped"))
    }
}

fn tree_name(kind: TreeKind) -> &'static str {
    match kind {
        TreeKind::Catalog => "catalog",
        TreeKind::Extents => "extents",
        TreeKind::Attributes => "attributes",
    }
}

/// The volume extents of `len` bytes from node offset `from`, given where
/// each node byte is on the volume.
fn map_run(vol_of: &dyn Fn(usize) -> Option<u64>, from: usize, len: usize) -> Option<Vec<Extent>> {
    let mut out = Vec::new();
    let mut pos = from;
    let end = from + len;
    while pos < end {
        let at = vol_of(pos)?;
        // Stay within a 512-byte step, so a node split over two extents maps right.
        let k = (512 - pos % 512).min(end - pos);
        push_extent(&mut out, Extent { offset: at, len: k as u64 });
        pos += k;
    }
    Some(out)
}

impl Gathered {
    /// Take one record of `kind` at node offset `at` (`live` or a leftover).
    /// Returns its length if it parsed.
    #[allow(clippy::too_many_arguments)]
    fn take(
        &mut self,
        kind: TreeKind,
        lim: &Limits,
        node: &[u8],
        at: usize,
        end: Option<usize>,
        vol_of: &dyn Fn(usize) -> Option<u64>,
        live: bool,
    ) -> Option<usize> {
        let b = node.get(at..end.unwrap_or(node.len()))?;
        match kind {
            TreeKind::Catalog => {
                let (key, rec, len) = catalog_record(b, lim, !live)?;
                let hit = CatHit { key, rec, offset: vol_of(at)? };
                if live {
                    self.live.push(hit)
                } else {
                    self.stale.push(hit)
                }
                Some(len)
            }
            TreeKind::Extents => {
                let (e, len) = extents_record(b, lim)?;
                let k = (e.file_id, e.fork_type, e.start_block);
                if live {
                    self.ext_live.insert(k, e.extents);
                } else {
                    self.ext_stale.entry(k).or_insert(e.extents);
                }
                Some(len)
            }
            TreeKind::Attributes => {
                let (a, len) = attr_record(b)?;
                if let Some(a) = a
                    && String::from_utf16_lossy(&a.name) == decmpfs::XATTR_NAME
                    && let Some(header) = decmpfs::parse_header(&a.value)
                {
                    let payload =
                        map_run(vol_of, at + a.value_at + decmpfs::HEADER_LEN, a.value.len() - decmpfs::HEADER_LEN)?;
                    let hit = DecmpfsHit { header, payload };
                    if live {
                        self.attr_live.insert(a.file_id, hit);
                    } else {
                        self.attr_stale.entry(a.file_id).or_insert(hit);
                    }
                }
                Some(len)
            }
        }
    }

    /// Carve leftovers from node bytes `from..to`.
    fn carve(
        &mut self,
        kind: TreeKind,
        lim: &Limits,
        node: &[u8],
        from: usize,
        to: usize,
        vol_of: &dyn Fn(usize) -> Option<u64>,
    ) {
        let check = |b: &[u8]| -> Option<usize> {
            match kind {
                TreeKind::Catalog => catalog_record(b, lim, true).map(|r| r.2),
                TreeKind::Extents => extents_record(b, lim).map(|r| r.1),
                TreeKind::Attributes => attr_record(b).filter(|r| r.0.is_some()).map(|r| r.1),
            }
        };
        for (p, len) in carve_region(node, from, to, &check) {
            self.take(kind, lim, node, p, Some(p + len), vol_of, false);
        }
    }

    /// A node of a tree, live or not.
    fn node(&mut self, kind: TreeKind, lim: &Limits, node: &[u8], live: bool, vol_of: &dyn Fn(usize) -> Option<u64>) {
        let ns = node.len();
        let d = Descriptor::parse(node);
        let offs = d.and_then(|d| record_offsets(node, d.records));
        match (d, offs) {
            (Some(d), Some(offs)) if d.kind == crate::btree::LEAF => {
                let mut clean = true;
                for w in offs.windows(2) {
                    if self.take(kind, lim, node, w[0], Some(w[1]), vol_of, live).is_none() {
                        clean = false;
                        if live {
                            self.skipped.0.note(tree_name(kind), "live record didn't parse", || {
                                format!("record at +{} of a node at {:?}", w[0], vol_of(0))
                            });
                        }
                    }
                }
                let table = ns - 2 * (usize::from(d.records) + 1);
                let slack_from = offs.last().copied().unwrap_or(14);
                self.carve(kind, lim, node, slack_from, table, vol_of);
                if !clean && !live {
                    self.carve(kind, lim, node, 14, slack_from, vol_of);
                }
            }
            (Some(d), _) if live || d.kind == crate::btree::INDEX || d.kind == crate::btree::HEADER => {
                if live && d.kind == crate::btree::LEAF {
                    self.skipped.0.note(tree_name(kind), "live leaf node's record offsets don't make sense", || {
                        format!("node at {:?}", vol_of(0))
                    });
                }
            }
            _ => self.carve(kind, lim, node, 0, ns, vol_of),
        }
    }
}

/// Read every node of `tree`, live ones and free ones.
fn gather_tree(
    vol: &HfsVolume,
    tree: &TreeFile,
    kind: TreeKind,
    g: &mut Gathered,
    done: &mut u64,
    total: u64,
    progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
) {
    let src = &**vol.meta();
    let lim = vol.limits();
    let ns = tree.node_size;
    let chain: HashSet<u32> = tree.leaf_chain(src).into_iter().collect();
    let nodes = tree.total_nodes();
    let per = (CHUNK / ns).max(1) as u32;
    let mut n = 0u32;
    while n < nodes {
        let k = per.min(nodes - n);
        let Some((buf, complete)) = tree.read_tolerant(src, u64::from(n) * ns as u64, k as usize * ns) else {
            g.skipped.0.note(tree_name(kind), "nodes past the end of the tree's extents", || format!("from node {n}"));
            break;
        };
        if !complete {
            g.skipped.0.note(tree_name(kind), "nodes partly unreadable", || format!("nodes {n}..{}", n + k));
        }
        for i in 0..k {
            let num = n + i;
            if num == 0 {
                continue;
            }
            let node = &buf[i as usize * ns..(i as usize + 1) * ns];
            let leaf = Descriptor::parse(node).is_some_and(|d| d.kind == crate::btree::LEAF);
            let live = chain.contains(&num) || (leaf && tree.in_use(num) == Some(true));
            // A node replayed from the journal is really there.
            let vol_of = |at: usize| tree.node_byte_offset(num, at).map(|h| vol.overlay.locate(h));
            g.node(kind, &lim, node, live, &vol_of);
        }
        n += k;
        *done += u64::from(k) * ns as u64;
        if progress(ScanProgress::ReadingCatalog { done: *done, total }).is_break() {
            g.stopped = true;
            return;
        }
    }
}

/// Search raw bytes (journal, free space) for copies of leaf nodes of any
/// of the trees, starting at every `step` bytes before `limit`. `base` is
/// the volume offset of `buf[0]`; bytes past `limit` only complete nodes
/// that start before it.
fn search_raw(vol: &HfsVolume, buf: &[u8], base: u64, limit: usize, step: usize, g: &mut Gathered) {
    let lim = vol.limits();
    let mut sizes: Vec<(usize, TreeKind)> = vec![(vol.catalog.node_size, TreeKind::Catalog)];
    if let Some(t) = &vol.extents {
        sizes.push((t.node_size, TreeKind::Extents));
    }
    if let Some(t) = &vol.attributes {
        sizes.push((t.node_size, TreeKind::Attributes));
    }
    let mut p = 0usize;
    while p < limit.min(buf.len()) {
        let mut advance = step;
        for &(ns, kind) in &sizes {
            let Some(node) = buf.get(p..p + ns) else { continue };
            let Some(offs) = leaf_shape(node) else { continue };
            // The first record decides which tree the node is from.
            let r = &node[offs[0]..offs[1]];
            let fits = match kind {
                TreeKind::Catalog => catalog_record(r, &lim, false).is_some(),
                TreeKind::Extents => extents_record(r, &lim).is_some(),
                TreeKind::Attributes => attr_record(r).is_some(),
            };
            if fits {
                let vol_of = |at: usize| Some(base + (p + at) as u64);
                g.node(kind, &lim, node, false, &vol_of);
                advance = ns.next_multiple_of(step);
                break;
            }
        }
        p += advance;
    }
}

/// The largest node of the volume's trees.
fn max_node(vol: &HfsVolume) -> usize {
    [Some(&vol.catalog), vol.extents.as_ref(), vol.attributes.as_ref()]
        .into_iter()
        .flatten()
        .map(|t| t.node_size)
        .max()
        .unwrap_or(512)
}

/// Search `range` of the volume, `step` bytes at a time.
fn search_range(
    vol: &HfsVolume,
    range: Range<u64>,
    step: usize,
    g: &mut Gathered,
    report: &mut dyn FnMut(u64) -> ControlFlow<()>,
) {
    let src = &**vol.source();
    let overlap = max_node(vol);
    let mut pos = range.start;
    let mut buf = Vec::new();
    while pos < range.end {
        let searched = ((range.end - pos) as usize).min(CHUNK);
        let n = ((range.end - pos) as usize).min(CHUNK + overlap);
        buf.resize(n, 0);
        foundling_block::read_tolerant(src, pos, &mut buf);
        search_raw(vol, &buf, pos, searched, step, g);
        pos += searched as u64;
        if report(searched as u64).is_break() {
            g.stopped = true;
            return;
        }
    }
}

fn gather_journal(
    vol: &HfsVolume,
    g: &mut Gathered,
    done: &mut u64,
    total: u64,
    progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
) {
    let Some(j) = vol.journal.clone() else { return };
    search_range(vol, j, 512, g, &mut |n| {
        *done += n;
        progress(ScanProgress::ReadingCatalog { done: *done, total })
    });
}

fn gather_free_space(vol: &HfsVolume, g: &mut Gathered, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) {
    let bs = u64::from(vol.header().block_size);
    let mut free = vol.free_byte_ranges();
    // The journal was searched already.
    if let Some(j) = &vol.journal {
        free = free.into_iter().flat_map(|r| subtract_one(r, j)).collect();
    }
    let total: u64 = free.iter().map(|r| (r.end - r.start) / bs).sum();
    let mut done = 0u64;
    for r in free {
        if g.stopped {
            return;
        }
        search_range(vol, r, bs as usize, g, &mut |n| {
            done += n / bs;
            progress(ScanProgress::OrphanScan { done_blocks: done, total_blocks: total })
        });
    }
}

fn subtract_one(r: Range<u64>, cut: &Range<u64>) -> Vec<Range<u64>> {
    let mut out = Vec::new();
    if r.start < cut.start {
        out.push(r.start..r.end.min(cut.start));
    }
    if r.end > cut.end {
        out.push(r.start.max(cut.end)..r.end);
    }
    out.retain(|x| x.start < x.end);
    out
}

pub(crate) fn scan(
    vol: &HfsVolume,
    opts: ScanOptions,
    progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
) -> Listing {
    let mut g = Gathered::default();
    let trees: Vec<(&TreeFile, TreeKind)> = [
        Some((&vol.catalog, TreeKind::Catalog)),
        vol.extents.as_ref().map(|t| (t, TreeKind::Extents)),
        vol.attributes.as_ref().map(|t| (t, TreeKind::Attributes)),
    ]
    .into_iter()
    .flatten()
    .collect();
    let total: u64 = trees.iter().map(|(t, _)| u64::from(t.total_nodes()) * t.node_size as u64).sum::<u64>()
        + vol.journal.as_ref().map_or(0, |j| j.end - j.start);
    let mut done = 0u64;
    // Extents and attributes first, so the catalog pass could use them;
    // the order doesn't matter for the result.
    for (t, kind) in trees.iter().rev() {
        if !g.stopped {
            gather_tree(vol, t, *kind, &mut g, &mut done, total, progress);
        }
    }
    if !g.stopped {
        gather_journal(vol, &mut g, &mut done, total, progress);
    }
    if opts.orphan_scan && !g.stopped {
        gather_free_space(vol, &mut g, progress);
    }
    log::debug!("HFS+: {} live and {} older catalog records found", g.live.len(), g.stale.len());
    g.skipped.0.log(log::Level::Info);
    Builder::new(vol, g).build()
}

/// One file or folder to list.
#[derive(Debug, Clone)]
struct Item {
    id: u32,
    parent: u32,
    name: String,
    live: bool,
    folder: Option<Folder>,
    file: Option<File>,
    offset: Option<u64>,
}

impl Item {
    fn is_dir(&self) -> bool {
        self.file.is_none()
    }
    fn latest(&self) -> u32 {
        self.file.as_ref().map(|f| f.dates.latest()).or(self.folder.as_ref().map(|f| f.dates.latest())).unwrap_or(0)
    }
}

/// A fork's blocks in file order and where it breaks off, if it does.
#[derive(Debug, Clone, Default)]
struct ForkLayout {
    runs: Vec<Range<u64>>,
    /// The fork's blocks stop here (file block): the rest of its extents
    /// weren't found.
    broken_at: Option<u64>,
    out_of_range: bool,
}

/// What one listing entry claims, for working out owners.
#[derive(Debug, Clone)]
struct Claim {
    entry: EntryId,
    blocks: Vec<Range<u64>>,
    live: bool,
    latest: u32,
    /// Copies of a hard-linked file share its blocks and verdict.
    copy_of: Option<usize>,
    damaged: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Parent {
    Root,
    Item(usize),
    Lost(u32),
}

struct Builder<'a> {
    vol: &'a HfsVolume,
    g: Gathered,
    items: Vec<Item>,
    index: HashMap<u32, usize>,
    claims: Vec<Claim>,
    listing: Listing,
    dir_inodes: HashMap<u32, usize>,
}

impl<'a> Builder<'a> {
    fn new(vol: &'a HfsVolume, g: Gathered) -> Self {
        Self {
            vol,
            g,
            items: Vec::new(),
            index: HashMap::new(),
            claims: Vec::new(),
            listing: Listing::default(),
            dir_inodes: HashMap::new(),
        }
    }

    fn item(hit: &CatHit, live: bool) -> Option<Item> {
        let (id, folder, file) = match &hit.rec {
            CatalogRecord::Folder(f) => (f.id, Some(f.clone()), None),
            CatalogRecord::File(f) => (f.id, None, Some(f.clone())),
            CatalogRecord::Thread(_) => return None,
        };
        let raw = String::from_utf16_lossy(&hit.key.name);
        Some(Item { id, parent: hit.key.parent, name: posix_name(&raw), live, folder, file, offset: Some(hit.offset) })
    }

    fn collect_items(&mut self) {
        let live = std::mem::take(&mut self.g.live);
        let stale = std::mem::take(&mut self.g.stale);
        for h in &live {
            if let Some(it) = Self::item(h, true)
                && it.id != ROOT_ID
                && !self.index.contains_key(&it.id)
            {
                self.index.insert(it.id, self.items.len());
                self.items.push(it);
            }
        }
        // Leftovers whose id isn't live: the copy changed last wins.
        let mut best: BTreeMap<u32, Item> = BTreeMap::new();
        for h in &stale {
            let Some(it) = Self::item(h, false) else { continue };
            if it.id == ROOT_ID || self.index.contains_key(&it.id) {
                continue;
            }
            match best.get(&it.id) {
                Some(b) if (b.latest(), b.file.is_some()) >= (it.latest(), it.file.is_some()) => {}
                _ => {
                    best.insert(it.id, it);
                }
            }
        }
        // Deleted folders known only from a leftover thread record.
        for h in stale.iter().chain(&live) {
            if let CatalogRecord::Thread(t) = &h.rec
                && t.is_folder
                && h.key.parent != ROOT_ID
                && !self.index.contains_key(&h.key.parent)
                && !best.contains_key(&h.key.parent)
            {
                let raw = String::from_utf16_lossy(&t.name);
                best.insert(
                    h.key.parent,
                    Item {
                        id: h.key.parent,
                        parent: t.parent,
                        name: posix_name(&raw),
                        live: false,
                        folder: None,
                        file: None,
                        offset: Some(h.offset),
                    },
                );
            }
        }
        for (id, it) in best {
            self.index.insert(id, self.items.len());
            self.items.push(it);
        }
    }

    fn fork_layout(&self, id: u32, fork_type: u8, fork: &ForkData) -> ForkLayout {
        let total = u64::from(self.vol.header().total_blocks);
        let mut runs: Vec<BlockRun> = fork.used_extents().collect();
        let mut covered: u64 = fork.covered_blocks();
        let want =
            u64::from(fork.total_blocks).max(fork.logical_size.div_ceil(u64::from(self.vol.header().block_size)));
        let mut broken_at = None;
        let mut guard = 0;
        while covered < want && guard < 1 << 16 {
            guard += 1;
            let Ok(start) = u32::try_from(covered) else { break };
            let key = (id, fork_type, start);
            let Some(more) = self.g.ext_live.get(&key).or_else(|| self.g.ext_stale.get(&key)) else {
                broken_at = Some(covered);
                break;
            };
            let add: u64 = more.iter().take_while(|e| e.count > 0).map(|e| u64::from(e.count)).sum();
            if add == 0 {
                broken_at = Some(covered);
                break;
            }
            runs.extend(more.iter().copied().take_while(|e| e.count > 0));
            covered += add;
        }
        let mut out = ForkLayout { broken_at, ..Default::default() };
        for r in runs {
            let (s, e) = (u64::from(r.start), u64::from(r.start) + u64::from(r.count));
            if e > total {
                out.out_of_range = true;
                if s < total {
                    out.runs.push(s..total);
                }
                break;
            }
            match out.runs.last_mut() {
                Some(l) if l.end == s => l.end = e,
                _ => out.runs.push(s..e),
            }
        }
        out
    }

    /// Byte extents for the first `size` bytes of a fork's blocks.
    fn byte_extents(&self, runs: &[Range<u64>], size: u64) -> (Vec<Extent>, u64) {
        let bs = u64::from(self.vol.header().block_size);
        let mut out = Vec::new();
        let mut left = size;
        for r in runs {
            if left == 0 {
                break;
            }
            let len = ((r.end - r.start) * bs).min(left);
            push_extent(&mut out, Extent { offset: r.start * bs, len });
            left -= len;
        }
        (out, size - left)
    }

    fn private_dirs(&self) -> HashSet<usize> {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, it)| {
                it.parent == ROOT_ID && it.is_dir() && (it.name == PRIVATE_DATA || it.name == PRIVATE_DIR_DATA)
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn build(mut self) -> Listing {
        self.collect_items();
        let private = self.private_dirs();
        let private_ids: HashSet<u32> = private.iter().map(|&i| self.items[i].id).collect();
        // Inodes of hard-linked files, by number; live ones first.
        let mut inodes: HashMap<u32, usize> = HashMap::new();
        for (i, it) in self.items.iter().enumerate() {
            if private_ids.contains(&it.parent)
                && let Some(n) = it.name.strip_prefix("iNode").and_then(|n| n.parse::<u32>().ok())
            {
                match inodes.get(&n) {
                    Some(&j) if self.items[j].live || !it.live => {}
                    _ => {
                        inodes.insert(n, i);
                    }
                }
            }
        }
        // Hard-linked folders (Time Machine): `dir_<n>` in the private folder.
        for (i, it) in self.items.iter().enumerate() {
            if private_ids.contains(&it.parent)
                && it.is_dir()
                && let Some(n) = it.name.strip_prefix("dir_").and_then(|n| n.parse::<u32>().ok())
            {
                self.dir_inodes.insert(n, i);
            }
        }
        let parents: Vec<Parent> = (0..self.items.len()).map(|i| self.parent_of(i)).collect();
        let mut children: BTreeMap<Parent, Vec<usize>> = BTreeMap::new();
        for (i, p) in parents.iter().enumerate() {
            children.entry(*p).or_default().push(i);
        }
        // Hidden: the private folders and what's in them, and the journal's files.
        let mut hidden = vec![false; self.items.len()];
        let mut stack: Vec<usize> = private.iter().copied().collect();
        for (i, it) in self.items.iter().enumerate() {
            let journal_file = it.parent == ROOT_ID
                && it.file.as_ref().is_some_and(|f| &f.file_type == b"jrnl" && &f.creator == b"hfs+");
            if journal_file {
                stack.push(i);
            }
        }
        while let Some(i) = stack.pop() {
            if std::mem::replace(&mut hidden[i], true) {
                continue;
            }
            stack.extend(children.get(&Parent::Item(i)).into_iter().flatten());
        }

        let mut emitted = hidden.clone();
        let mut inode_claims: HashMap<usize, usize> = HashMap::new();
        self.emit_under(&children, &mut emitted, Parent::Root, None, &inodes, &mut inode_claims);
        let mut lost_top: Option<EntryId> = None;
        let mut groups = 0usize;
        let lost: Vec<Parent> = children.keys().copied().filter(|k| matches!(k, Parent::Lost(_))).collect();
        for key in lost {
            if children.get(&key).is_none_or(|c| c.iter().all(|&i| emitted[i])) {
                continue;
            }
            let top = *lost_top.get_or_insert_with(|| self.listing.push(NewEntry::synthetic_dir(None, "Lost folders")));
            groups += 1;
            let Parent::Lost(pid) = key else { continue };
            let g = self.listing.push(NewEntry::synthetic_dir(Some(top), format!("Folder {groups} (id {pid})")));
            self.emit_under(&children, &mut emitted, key, Some(g), &inodes, &mut inode_claims);
        }
        // Anything left is only reachable through a parent cycle.
        while let Some(i) = (0..self.items.len()).find(|&i| !emitted[i]) {
            let top = *lost_top.get_or_insert_with(|| self.listing.push(NewEntry::synthetic_dir(None, "Lost folders")));
            let g = self.listing.push(NewEntry::synthetic_dir(Some(top), format!("Folder (id {})", self.items[i].id)));
            self.emit_from(&children, &mut emitted, vec![(i, Some(g))], &inodes, &mut inode_claims);
        }
        self.resolve_overlaps();
        self.listing
    }

    fn parent_of(&self, i: usize) -> Parent {
        let it = &self.items[i];
        if it.parent == ROOT_ID {
            return Parent::Root;
        }
        match self.index.get(&it.parent) {
            Some(&j) if j != i && self.items[j].is_dir() => Parent::Item(j),
            _ => Parent::Lost(it.parent),
        }
    }

    fn emit_under(
        &mut self,
        children: &BTreeMap<Parent, Vec<usize>>,
        emitted: &mut [bool],
        key: Parent,
        parent: Option<EntryId>,
        inodes: &HashMap<u32, usize>,
        inode_claims: &mut HashMap<usize, usize>,
    ) {
        let mut kids: Vec<usize> = children.get(&key).cloned().unwrap_or_default();
        // Folders first, then by name, like Finder.
        kids.sort_by(|&a, &b| {
            let (x, y) = (&self.items[a], &self.items[b]);
            y.is_dir().cmp(&x.is_dir()).then_with(|| x.name.cmp(&y.name)).then(x.live.cmp(&y.live).reverse())
        });
        let start = kids.into_iter().rev().map(|i| (i, parent)).collect();
        self.emit_from(children, emitted, start, inodes, inode_claims);
    }

    /// Emit items and their subtrees, depth first, without recursion.
    fn emit_from(
        &mut self,
        children: &BTreeMap<Parent, Vec<usize>>,
        emitted: &mut [bool],
        mut queue: Vec<(usize, Option<EntryId>)>,
        inodes: &HashMap<u32, usize>,
        inode_claims: &mut HashMap<usize, usize>,
    ) {
        while let Some((i, parent)) = queue.pop() {
            if std::mem::replace(&mut emitted[i], true) {
                continue;
            }
            let id = self.emit(i, parent, inodes, inode_claims);
            if let Some(j) = self.folder_link_target(i) {
                self.emit_linked_folder(j, id, children, inodes, inode_claims);
            } else if self.items[i].is_dir() {
                let mut kids: Vec<usize> = children.get(&Parent::Item(i)).cloned().unwrap_or_default();
                kids.sort_by(|&a, &b| {
                    let (x, y) = (&self.items[a], &self.items[b]);
                    y.is_dir().cmp(&x.is_dir()).then_with(|| x.name.cmp(&y.name))
                });
                queue.extend(kids.into_iter().rev().map(|c| (c, Some(id))));
            }
        }
    }

    /// The private folder a folder hard link points to.
    fn folder_link_target(&self, i: usize) -> Option<usize> {
        let f = self.items[i].file.as_ref().filter(|f| f.is_folder_link())?;
        self.dir_inodes.get(&f.bsd.special).copied()
    }

    /// The contents of the private folder `j`, under the folder link `at`.
    /// A folder can be linked from several places, so this lists its
    /// contents again for each (bounded, and cycles are cut).
    fn emit_linked_folder(
        &mut self,
        j: usize,
        at: EntryId,
        children: &BTreeMap<Parent, Vec<usize>>,
        inodes: &HashMap<u32, usize>,
        inode_claims: &mut HashMap<usize, usize>,
    ) {
        const MAX_COPIED: usize = 100_000;
        let mut copied = 0;
        let mut queue: Vec<(usize, EntryId, Vec<usize>)> = vec![(j, at, vec![j])];
        while let Some((dir, parent, path)) = queue.pop() {
            for &c in children.get(&Parent::Item(dir)).into_iter().flatten() {
                copied += 1;
                if copied > MAX_COPIED {
                    return;
                }
                let id = self.emit(c, Some(parent), inodes, inode_claims);
                let target = self.folder_link_target(c).or(self.items[c].is_dir().then_some(c));
                if let Some(t) = target
                    && !path.contains(&t)
                    && path.len() < 64
                {
                    let mut p = path.clone();
                    p.push(t);
                    queue.push((t, id, p));
                }
            }
        }
    }

    /// Push one item's entry (and its resource fork's).
    fn emit(
        &mut self,
        i: usize,
        parent: Option<EntryId>,
        inodes: &HashMap<u32, usize>,
        inode_claims: &mut HashMap<usize, usize>,
    ) -> EntryId {
        let it = self.items[i].clone();
        let origin = if it.live { Origin::Live } else { Origin::Deleted };
        let mut evidence = Vec::new();
        if !it.live {
            evidence.push(Evidence::MarkedDeleted);
        }
        let folder_link = it.file.as_ref().is_some_and(File::is_folder_link);
        let file = match &it.file {
            Some(f) if !folder_link => f,
            _ => {
                let d = it.folder.as_ref().map(|f| f.dates).or(it.file.as_ref().map(|f| f.dates)).unwrap_or_default();
                return self.listing.push(NewEntry {
                    parent,
                    name: it.name.clone(),
                    kind: EntryKind::Directory,
                    origin,
                    size: 0,
                    extents: Vec::new(),
                    created: time::decode(d.created),
                    modified: time::decode(d.content_modified),
                    accessed: time::decode(d.accessed),
                    recoverability: Recoverability::Full,
                    evidence,
                    record_offset: it.offset,
                });
            }
        };
        // A hard link shows the data of its inode.
        let mut copy_of = None;
        let (data_item, data_file) = if file.is_hard_link() {
            match inodes.get(&file.bsd.special) {
                Some(&j) => {
                    copy_of = inode_claims.get(&j).copied();
                    (Some(j), self.items[j].file.clone().unwrap_or_else(|| file.clone()))
                }
                None => (None, file.clone()),
            }
        } else {
            (Some(i), file.clone())
        };
        let data_id = data_item.map_or(file.id, |j| self.items[j].id);
        let dates = data_file.dates;
        let compressed = data_file.bsd.owner_flags & (decmpfs::UF_COMPRESSED as u8) != 0;
        let rsrc = self.fork_layout(data_id, 0xFF, &data_file.rsrc);
        let mut size;
        let extents;
        let mut blocks;
        let mut damaged = false;
        let mut show_rsrc = data_file.rsrc.logical_size > 0;
        if compressed {
            let hit = self.g.attr_live.get(&data_id).or_else(|| self.g.attr_stale.get(&data_id)).cloned();
            match hit {
                Some(h) => {
                    let t = h.header.compression_type;
                    size = h.header.uncompressed_size;
                    if decmpfs::in_resource_fork(t) {
                        show_rsrc = false;
                        let (e, got) = self.byte_extents(&rsrc.runs, data_file.rsrc.logical_size);
                        extents = e;
                        if got < data_file.rsrc.logical_size || rsrc.broken_at.is_some() {
                            damaged = true;
                            evidence.push(Evidence::DamagedFrom { offset: 0 });
                        }
                    } else {
                        extents = h.payload.clone();
                    }
                    if decmpfs::is_supported(t) {
                        evidence.push(Evidence::Decmpfs { compression_type: t });
                    } else {
                        damaged = true;
                        evidence.push(Evidence::Unsupported { reason: decmpfs::unsupported_reason(t) });
                    }
                }
                None => {
                    size = 0;
                    extents = Vec::new();
                    damaged = true;
                    evidence.push(Evidence::Unsupported {
                        reason: "compressed by macOS, and the record of how it was compressed is gone".into(),
                    });
                }
            }
            blocks = if show_rsrc { Vec::new() } else { rsrc.runs.clone() };
        } else {
            let data = self.fork_layout(data_id, 0, &data_file.data);
            size = data_file.data.logical_size;
            let (e, got) = self.byte_extents(&data.runs, size);
            extents = e;
            blocks = data.runs.clone();
            if data.out_of_range {
                evidence.push(Evidence::DataOutOfRange);
            }
            if got < size {
                damaged = true;
                evidence.push(Evidence::DamagedFrom { offset: got });
            } else {
                evidence.push(Evidence::ChainFollowed);
            }
            if data.out_of_range {
                damaged = true;
            }
        }
        if file.is_hard_link() && data_item.is_none() {
            // The inode is gone: only the name is left.
            size = 0;
            blocks = Vec::new();
        }
        let id = self.listing.push(NewEntry {
            parent,
            name: it.name.clone(),
            kind: EntryKind::File,
            origin,
            size,
            extents,
            created: time::decode(dates.created),
            modified: time::decode(dates.content_modified),
            accessed: time::decode(dates.accessed),
            recoverability: Recoverability::Full,
            evidence: evidence.clone(),
            record_offset: it.offset,
        });
        let claim_index = self.claims.len();
        self.claims.push(Claim {
            entry: id,
            blocks: if copy_of.is_some() { Vec::new() } else { blocks },
            live: it.live,
            latest: dates.latest(),
            copy_of,
            damaged,
        });
        if let Some(j) = data_item
            && file.is_hard_link()
        {
            inode_claims.entry(j).or_insert(claim_index);
        }
        if show_rsrc {
            let (e, got) = self.byte_extents(&rsrc.runs, data_file.rsrc.logical_size);
            let mut ev: Vec<Evidence> =
                evidence.iter().filter(|e| matches!(e, Evidence::MarkedDeleted)).cloned().collect();
            let broken = got < data_file.rsrc.logical_size || rsrc.out_of_range;
            ev.push(if broken { Evidence::DamagedFrom { offset: got } } else { Evidence::ChainFollowed });
            let rid = self.listing.push(NewEntry {
                parent,
                name: format!("{} (resource fork)", it.name),
                kind: EntryKind::File,
                origin,
                size: data_file.rsrc.logical_size,
                extents: e,
                created: time::decode(dates.created),
                modified: time::decode(dates.content_modified),
                accessed: time::decode(dates.accessed),
                recoverability: Recoverability::Full,
                evidence: ev,
                record_offset: it.offset,
            });
            let rcopy = copy_of.map(|c| c + 1);
            self.claims.push(Claim {
                entry: rid,
                blocks: if rcopy.is_some() { Vec::new() } else { rsrc.runs.clone() },
                live: it.live,
                latest: dates.latest(),
                copy_of: rcopy,
                damaged: broken,
            });
        }
        id
    }

    /// Give each block one rightful owner, and work out how much of each
    /// deleted file is still its own.
    fn resolve_overlaps(&mut self) {
        let rank = |c: &Claim| (c.live, c.latest);
        let mut events: Vec<(u64, bool, usize)> = Vec::new();
        for (i, c) in self.claims.iter().enumerate() {
            for r in &c.blocks {
                events.push((r.start, true, i));
                events.push((r.end, false, i));
            }
        }
        events.sort_unstable();
        let mut lost: HashMap<usize, Vec<Range<u64>>> = HashMap::new();
        let mut active: BTreeMap<((bool, u32), usize), u32> = BTreeMap::new();
        let mut k = 0;
        while k < events.len() {
            let pos = events[k].0;
            while k < events.len() && events[k].0 == pos {
                let (_, start, i) = events[k];
                let key = (rank(&self.claims[i]), i);
                if start {
                    *active.entry(key).or_default() += 1;
                } else if let Some(c) = active.get_mut(&key) {
                    *c -= 1;
                    if *c == 0 {
                        active.remove(&key);
                    }
                }
                k += 1;
            }
            let Some(next) = events.get(k).map(|e| e.0) else { break };
            if active.len() > 1
                && let Some((&(_, owner), _)) = active.last_key_value()
            {
                for &(_, i) in active.keys() {
                    if i != owner && !self.claims[i].live {
                        lost.entry(i).or_default().push(pos..next);
                    }
                }
            }
        }
        let mut verdicts: Vec<Option<(Recoverability, Vec<Evidence>)>> = vec![None; self.claims.len()];
        for (i, c) in self.claims.iter().enumerate() {
            if c.copy_of.is_some() {
                continue;
            }
            let Some(e) = self.listing.entries.get(c.entry.0 as usize) else { continue };
            let mut extra = Vec::new();
            let mut r = Recoverability::Full;
            if !c.live {
                let data = merge_ranges(c.blocks.clone());
                let total: u64 = data.iter().map(|r| r.end - r.start).sum();
                let lost_ranges = merge_ranges(lost.remove(&i).unwrap_or_default());
                let overlapped = intersect_len(&data, &lost_ranges);
                let mut in_use = overlapped;
                for r in subtract(data.clone(), &lost_ranges) {
                    in_use += self.vol.allocated_in(r);
                }
                if in_use > 0 {
                    extra.push(Evidence::ClustersInUse { in_use, total });
                }
                if overlapped > 0 {
                    extra.push(Evidence::OverlapsNewerFile { clusters: overlapped });
                }
                r = Recoverability::from_reuse(in_use, total);
                if total == 0 && e.size > 0 && e.extents.is_empty() {
                    r = Recoverability::NameOnly;
                }
            }
            if c.damaged && r != Recoverability::NameOnly {
                r = Recoverability::Damaged;
            }
            verdicts[i] = Some((r, extra));
        }
        for i in 0..self.claims.len() {
            let src = self.claims[i].copy_of.unwrap_or(i);
            let Some((r, extra)) = verdicts.get(src).cloned().flatten() else { continue };
            let id = self.claims[i].entry;
            if let Some(e) = self.listing.entries.get_mut(id.0 as usize) {
                e.recoverability = r;
                e.evidence.extend(extra);
            }
        }
    }
}

/// A catalog name as macOS shows it: composed, and with `/` (which the
/// catalog stores for a `:` typed in Finder's POSIX world) back to `:`.
fn posix_name(raw: &str) -> String {
    nfc::compose(raw).replace('/', ":")
}

fn merge_ranges(mut v: Vec<Range<u64>>) -> Vec<Range<u64>> {
    v.sort_by_key(|r| r.start);
    let mut out: Vec<Range<u64>> = Vec::with_capacity(v.len());
    for r in v {
        match out.last_mut() {
            Some(l) if r.start <= l.end => l.end = l.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

fn subtract(a: Vec<Range<u64>>, b: &[Range<u64>]) -> Vec<Range<u64>> {
    let mut out = Vec::new();
    for r in a {
        let mut pieces = vec![r];
        for cut in b {
            pieces = pieces.into_iter().flat_map(|p| subtract_one(p, cut)).collect();
        }
        out.extend(pieces);
    }
    out
}

fn intersect_len(a: &[Range<u64>], b: &[Range<u64>]) -> u64 {
    let mut n = 0;
    for x in a {
        for y in b {
            let (s, e) = (x.start.max(y.start), x.end.min(y.end));
            if s < e {
                n += e - s;
            }
        }
    }
    n
}
