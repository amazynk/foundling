//! Turning file-system tree records into a [`Listing`].
//!
//! 1. Each volume's current tree is walked: the live files and folders.
//! 2. Records that are no longer in it are gathered from snapshots, older
//!    checkpoints, every node the object maps still name, and (with the
//!    orphan scan) tree nodes left in free space. The newest copy of each
//!    record wins.
//! 3. Inodes found there but not in the current tree are deleted files and
//!    folders. Their directory entries give their names and folders; a
//!    folder that can't be found puts them under "Lost folders".
//! 4. A deleted file's blocks are checked against the space manager's
//!    bitmap, the live files and newer deleted files. Blocks a snapshot
//!    still holds for the same file, or a live clone shares, are intact.
//! 5. Files a snapshot holds in another version than the current one are
//!    listed under "Earlier versions/<snapshot>".

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::{ControlFlow, Range};

use foundling_core::decmpfs;
use foundling_core::{EntryId, EntryKind, Evidence, Extent, Listing, NewEntry, Origin, Recoverability, push_extent};

use crate::btree::{Leaf, Node, Walker};
use crate::container::{APFS_FS_ONEKEY, ApfsContainer, Omap, Volume, parse_volume};
use crate::crypto::{EncryptedExtent, aes_unwrap_key, decrypt_xts_block};
use crate::keybag::expand_vek;
use crate::obj::{OBJ_ENCRYPTED, ObjHeader, checksum_ok, ty};
use crate::records::{
    CryptoState, DT_DIR, Drec, FIRST_USER_INO, FileExtent, INODE_CLONED, Inode, ROOT_DIR_INO, Xattr, XattrData, jty,
    key_header,
};
use crate::{le32, le64};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOptions {
    /// Search free space for file-system tree nodes nothing points to any
    /// more. It reads the whole free space, so it's the slow part.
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
    /// Reading trees (current, snapshots, older checkpoints): trees done.
    ReadingRecords { done: u64, total: u64 },
    /// The orphan scan, in blocks.
    OrphanScan { done: u64, total: u64 },
}

/// `INODE_IS_SPARSE`.
const INODE_IS_SPARSE: u64 = 0x200;
/// Blocks read at a time by the orphan scan.
const ORPHAN_CHUNK_BLOCKS: u64 = 256;

#[derive(Debug, Clone)]
struct Seen<T> {
    val: T,
    xid: u64,
    /// The node holding the record.
    paddr: u64,
}

/// Records of one volume, newest copy of each.
#[derive(Debug, Default)]
struct Records {
    inodes: HashMap<u64, Seen<Inode>>,
    drecs: HashMap<(u64, String), Seen<Drec>>,
    /// Stream id → logical offset → extent.
    extents: HashMap<u64, BTreeMap<u64, Seen<FileExtent>>>,
    xattrs: HashMap<(u64, String), Seen<Xattr>>,
    crypto_states: HashMap<u64, Seen<CryptoState>>,
}

fn put<K: std::hash::Hash + Eq, T>(m: &mut HashMap<K, Seen<T>>, k: K, s: Seen<T>) {
    match m.get(&k) {
        Some(old) if old.xid >= s.xid => {}
        _ => {
            m.insert(k, s);
        }
    }
}

impl Records {
    fn add(&mut self, key: &[u8], val: &[u8], paddr: u64, val_off: usize, xid: u64) {
        let Some((id, t)) = key_header(key) else { return };
        match t {
            jty::INODE => {
                if let Some(i) = Inode::parse(id, val) {
                    put(&mut self.inodes, id, Seen { val: i, xid, paddr });
                }
            }
            jty::DIR_REC => {
                if let Some(d) = Drec::parse(id, key, val) {
                    put(&mut self.drecs, (id, d.name.clone()), Seen { val: d, xid, paddr });
                }
            }
            jty::FILE_EXTENT => {
                if let Some(e) = FileExtent::parse(key, val) {
                    let m = self.extents.entry(id).or_default();
                    match m.get(&e.logical) {
                        Some(old) if old.xid >= xid => {}
                        _ => {
                            m.insert(e.logical, Seen { val: e, xid, paddr });
                        }
                    }
                }
            }
            jty::XATTR => {
                if let Some(x) = Xattr::parse(key, val, paddr, val_off) {
                    put(&mut self.xattrs, (id, x.name.clone()), Seen { val: x, xid, paddr });
                }
            }
            jty::CRYPTO_STATE => {
                if let Some(c) = CryptoState::parse(val) {
                    put(&mut self.crypto_states, id, Seen { val: c, xid, paddr });
                }
            }
            _ => {}
        }
    }

    fn add_leaf(&mut self, l: &Leaf<'_>) {
        self.add(l.key, l.val, l.paddr, l.val_off, l.node.header.xid);
    }

    /// Every record of a leaf node block (already checked).
    fn add_node(&mut self, block: &[u8], paddr: u64) {
        let Some(node) = Node::parse(block, None) else { return };
        if !node.is_leaf() {
            return;
        }
        for (k, v) in node.entries() {
            self.add(&block[k], &block[v.clone()], paddr, v.start, node.header.xid);
        }
    }

    fn merge_from(&mut self, other: &Records) {
        for (k, s) in &other.inodes {
            put(&mut self.inodes, *k, s.clone());
        }
        for (k, s) in &other.drecs {
            put(&mut self.drecs, k.clone(), s.clone());
        }
        for (k, s) in &other.xattrs {
            put(&mut self.xattrs, k.clone(), s.clone());
        }
        for (k, s) in &other.crypto_states {
            put(&mut self.crypto_states, *k, s.clone());
        }
        for (id, m) in &other.extents {
            let mine = self.extents.entry(*id).or_default();
            for (l, s) in m {
                match mine.get(l) {
                    Some(old) if old.xid >= s.xid => {}
                    _ => {
                        mine.insert(*l, s.clone());
                    }
                }
            }
        }
    }
}

/// Whether `block` is a checked file-system tree leaf (optionally encrypted).
fn is_fs_leaf_with(block: &[u8], allow_encrypted: bool) -> bool {
    let Some(h) = ObjHeader::parse(block) else { return false };
    (h.kind == ty::BTREE_NODE || h.kind == ty::BTREE)
        && h.subtype == ty::FSTREE
        && (allow_encrypted || h.flags & OBJ_ENCRYPTED == 0)
        && checksum_ok(block)
        && Node::parse(block, None).is_some_and(|n| n.is_leaf())
}

/// Whether `block` is a checked, unencrypted file-system tree leaf.
fn is_fs_leaf(block: &[u8]) -> bool {
    is_fs_leaf_with(block, false)
}

/// Sorted, merged block ranges.
fn merge_ranges(mut v: Vec<Range<u64>>) -> Vec<Range<u64>> {
    v.retain(|r| !r.is_empty());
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

/// Whether block `b` is in the merged ranges `set`.
fn contains(set: &[Range<u64>], b: u64) -> bool {
    let i = set.partition_point(|r| r.end <= b);
    set.get(i).is_some_and(|r| r.start <= b)
}

/// A file's data as the listing needs it.
#[derive(Debug, Default)]
struct Data {
    size: u64,
    extents: Vec<Extent>,
    evidence: Vec<Evidence>,
    /// Blocks it occupies.
    blocks: Vec<Range<u64>>,
    /// The data stream's id, for snapshot checks.
    stream: Option<u64>,
    unsupported: bool,
}

struct Ctx<'a> {
    c: &'a ApfsContainer,
    bs: u64,
}

impl Ctx<'_> {
    /// The extents of stream `id`, `size` bytes, skipping its first `skip`.
    fn stream(&self, recs: &Records, id: u64, size: u64, skip: u64, sparse: bool, d: &mut Data) {
        let bs = self.bs;
        let empty = BTreeMap::new();
        let exts = recs.extents.get(&id).unwrap_or(&empty);
        let mut pos = 0u64;
        let mut damaged = false;
        let hole = |d: &mut Data, offset: u64, len: u64| {
            if offset < skip {
                return;
            }
            let offset = offset - skip;
            match d.evidence.last_mut() {
                Some(Evidence::SparseHole { offset: o, len: n }) if *o + *n == offset => *n += len,
                _ => d.evidence.push(Evidence::SparseHole { offset, len }),
            }
        };
        for (&logical, s) in exts {
            if pos >= size {
                break;
            }
            let e = s.val;
            if logical < pos || e.len == 0 {
                continue;
            }
            if logical > pos {
                if !sparse {
                    damaged = true;
                    break;
                }
                hole(d, pos, (logical - pos).min(size - pos));
                pos = logical;
                if pos >= size {
                    break;
                }
            }
            let len = e.len.min(size - pos);
            if e.phys == 0 {
                hole(d, pos, len);
            } else {
                let nblocks = e.len.div_ceil(bs);
                if e.phys.checked_add(nblocks).is_none_or(|end| end > self.c.block_count) {
                    if !d.evidence.contains(&Evidence::DataOutOfRange) {
                        d.evidence.push(Evidence::DataOutOfRange);
                    }
                    damaged = true;
                    break;
                }
                d.blocks.push(e.phys..e.phys + nblocks);
                let (mut off, mut l) = (e.phys * bs, len);
                if pos < skip {
                    let cut = (skip - pos).min(l);
                    off += cut;
                    l -= cut;
                }
                push_extent(&mut d.extents, Extent { offset: off, len: l });
            }
            pos += e.len;
        }
        if pos < size {
            if sparse && !damaged {
                hole(d, pos, size - pos);
            } else if !d.evidence.iter().any(|e| matches!(e, Evidence::DamagedFrom { .. })) {
                d.evidence.push(Evidence::DamagedFrom { offset: pos.saturating_sub(skip) });
            }
        }
    }

    /// An attribute's bytes, from `skip` on.
    fn xattr_data(&self, recs: &Records, x: &Seen<Xattr>, skip: u64, d: &mut Data) -> u64 {
        match &x.val.data {
            XattrData::Embedded { bytes, node_paddr, node_off } => {
                let len = (bytes.len() as u64).saturating_sub(skip);
                if len > 0 {
                    push_extent(&mut d.extents, Extent { offset: node_paddr * self.bs + *node_off as u64 + skip, len });
                }
                d.blocks.push(*node_paddr..node_paddr + 1);
                len
            }
            XattrData::Stream { id, size } => {
                self.stream(recs, *id, *size, skip, false, d);
                size.saturating_sub(skip)
            }
        }
    }

    /// A regular file's data: its data stream, or its decmpfs stream.
    fn file_data(&self, recs: &Records, ino: &Inode) -> Data {
        let mut d = Data::default();
        let decmp = (ino.bsd_flags & decmpfs::UF_COMPRESSED != 0)
            .then(|| recs.xattrs.get(&(ino.id, decmpfs::XATTR_NAME.to_string())))
            .flatten();
        if let Some(x) = decmp
            && let XattrData::Embedded { bytes, .. } = &x.val.data
            && let Some(h) = decmpfs::parse_header(bytes)
        {
            let t = h.compression_type;
            d.size = h.uncompressed_size;
            if decmpfs::in_resource_fork(t) {
                if let Some(r) = recs.xattrs.get(&(ino.id, decmpfs::RESOURCE_FORK_XATTR.to_string())) {
                    self.xattr_data(recs, r, 0, &mut d);
                } else {
                    d.evidence.push(Evidence::DamagedFrom { offset: 0 });
                }
            } else {
                self.xattr_data(recs, x, decmpfs::HEADER_LEN as u64, &mut d);
            }
            // No compressor gets more than ~1032:1 out of zlib; a bigger
            // claim is damage.
            let stream: u64 = d.extents.iter().map(|e| e.len).sum();
            if d.size > stream.saturating_mul(1032).max(64 << 10) {
                d.size = stream.saturating_mul(1032).max(64 << 10);
                d.evidence.push(Evidence::DamagedFrom { offset: d.size });
            }
            if decmpfs::is_supported(t) {
                d.evidence.push(Evidence::Decmpfs { compression_type: t });
            } else {
                d.unsupported = true;
                d.evidence.push(Evidence::Unsupported { reason: decmpfs::unsupported_reason(t) });
            }
            return d;
        }
        // A size no extent list or container could hold is damage (sparse
        // files may be bigger than the container, up to 16 TiB).
        let sparse = ino.internal_flags & INODE_IS_SPARSE != 0;
        let cap = if sparse { 1 << 44 } else { self.c.block_count.saturating_mul(self.bs) };
        d.size = ino.size.unwrap_or(0).min(cap);
        d.stream = Some(ino.private_id);
        self.stream(recs, ino.private_id, d.size, 0, sparse, &mut d);
        if !d.evidence.iter().any(|e| matches!(e, Evidence::DamagedFrom { .. } | Evidence::DataOutOfRange)) {
            d.evidence.push(Evidence::ChainFollowed);
        }
        d
    }

    /// A resource fork that isn't compressed data.
    fn resource_fork(&self, recs: &Records, ino: &Inode) -> Option<Data> {
        if ino.bsd_flags & decmpfs::UF_COMPRESSED != 0 {
            return None;
        }
        let r = recs.xattrs.get(&(ino.id, decmpfs::RESOURCE_FORK_XATTR.to_string()))?;
        let mut d = Data::default();
        d.size = self.xattr_data(recs, r, 0, &mut d);
        (d.size > 0).then_some(d)
    }
}

fn entry(parent: EntryId, name: String, kind: EntryKind, origin: Origin, ino: &Inode, bs: u64, paddr: u64) -> NewEntry {
    NewEntry {
        parent: Some(parent),
        name,
        kind,
        origin,
        size: 0,
        extents: Vec::new(),
        created: crate::time::decode(ino.created),
        modified: crate::time::decode(ino.modified),
        accessed: crate::time::decode(ino.accessed),
        recoverability: Recoverability::Full,
        evidence: vec![Evidence::MetadataChecksumValid],
        record_offset: Some(paddr * bs),
    }
}

/// What a volume's scan gathered.
#[derive(Debug, Default)]
struct VolumeRecords {
    live: Records,
    pool: Records,
    /// Each snapshot's records, by snapshot index.
    snaps: Vec<Records>,
    /// Leaf nodes already read, so the omap pass doesn't read them again.
    seen_nodes: HashSet<u64>,
}

impl ApfsContainer {
    /// Find live, deleted and earlier-version files in every volume.
    pub fn scan(
        &self,
        opts: ScanOptions,
        progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
    ) -> foundling_core::Listing {
        let mut per_vol: Vec<VolumeRecords> = self.volumes.iter().map(|_| VolumeRecords::default()).collect();
        let total_trees: u64 =
            self.volumes.iter().map(|v| 1 + v.snapshots.len() as u64).sum::<u64>() + self.older.len() as u64;
        let mut done = 0u64;
        let mut stop = false;
        for (vi, v) in self.volumes.iter().enumerate() {
            if v.locked || stop {
                continue;
            }
            let allow_enc = self.volume_vek(vi).is_some();
            let read = |p: u64| self.read_volume_block(vi, p);
            let vr = &mut per_vol[vi];
            // The current tree.
            let stats = walk_fs(self, &read, v.root_tree_oid, &v.omap, v.xid, v.root_physical, allow_enc, &mut |l| {
                vr.seen_nodes.insert(l.paddr);
                vr.live.add_leaf(l);
            });
            log_walk(stats, log::Level::Info, &format!("volume {}", vi + 1));
            done += 1;
            stop |= progress(ScanProgress::ReadingRecords { done, total: total_trees }).is_break();
            // Snapshots: each one's own volume superblock names its tree,
            // found through the volume's object map as of the snapshot.
            for s in &v.snapshots {
                let mut recs = Records::default();
                if !stop
                    && let Some(b) = read(s.sblock)
                    && let Some(sv) = parse_volume(&read, &b, vi, self.block_count)
                {
                    let stats =
                        walk_fs(self, &read, sv.root_tree_oid, &v.omap, s.xid, sv.root_physical, allow_enc, &mut |l| {
                            vr.seen_nodes.insert(l.paddr);
                            recs.add_leaf(l);
                        });
                    log_walk(stats, log::Level::Debug, &format!("volume {}, snapshot {}", vi + 1, s.xid));
                }
                vr.pool.merge_from(&recs);
                vr.snaps.push(recs);
                done += 1;
                stop |= progress(ScanProgress::ReadingRecords { done, total: total_trees }).is_break();
            }
        }
        // Older checkpoints: each volume's tree as it was then.
        for cp in &self.older {
            if stop {
                break;
            }
            for (vi, _omap_paddr, omap, root) in &cp.volumes {
                let Some(vr) = per_vol.get_mut(*vi) else { continue };
                if self.volumes.get(*vi).is_none_or(|v| v.locked) {
                    continue;
                }
                let allow_enc = self.volume_vek(*vi).is_some();
                let read = |p: u64| self.read_volume_block(*vi, p);
                let phys = self.volumes[*vi].root_physical;
                let stats = walk_fs(self, &read, *root, omap, cp.xid, phys, allow_enc, &mut |l| {
                    vr.seen_nodes.insert(l.paddr);
                    vr.pool.add_leaf(l);
                });
                log_walk(stats, log::Level::Debug, &format!("volume {}, older checkpoint {}", vi + 1, cp.xid));
            }
            done += 1;
            stop |= progress(ScanProgress::ReadingRecords { done, total: total_trees }).is_break();
        }
        // Every node any object map version still names.
        for (vi, v) in self.volumes.iter().enumerate() {
            if v.locked || stop {
                continue;
            }
            let read = |p: u64| self.read_volume_block(vi, p);
            let vr = &mut per_vol[vi];
            let omaps = std::iter::once(&v.omap)
                .chain(self.older.iter().flat_map(|cp| cp.volumes.iter().filter(|x| x.0 == vi).map(|x| &x.2)));
            let mut paddrs: Vec<u64> = omaps.flat_map(|o| o.map.values().map(|x| x.paddr)).collect();
            paddrs.sort_unstable();
            paddrs.dedup();
            for p in paddrs {
                if vr.seen_nodes.contains(&p) {
                    continue;
                }
                if let Some(b) = read(p)
                    && (is_fs_leaf(&b)
                        || (self.volume_vek(vi).is_some()
                            && Node::parse(&b, None).is_some_and(|n| n.is_leaf() && n.header.subtype == ty::FSTREE)))
                {
                    vr.seen_nodes.insert(p);
                    vr.pool.add_node(&b, p);
                }
            }
        }
        if opts.orphan_scan && !stop {
            self.orphan_scan(&mut per_vol, progress);
        }
        self.register_unlocked_extents(&per_vol);
        self.build(per_vol)
    }

    fn register_unlocked_extents(&self, per_vol: &[VolumeRecords]) {
        let Some(view) = &self.view else { return };
        let bs = self.block_size;
        let sectors_per_block = bs / 512;
        let mut batch = Vec::new();
        for (vi, vr) in per_vol.iter().enumerate() {
            let Some(vek) = self.volume_vek(vi) else { continue };
            let Some(vol) = self.volumes.get(vi) else { continue };
            let one_key = vol.fs_flags & APFS_FS_ONEKEY != 0;
            // Collect per-file keys if `crypto_id != 0` and per-file crypto states exist.
            let mut file_keys: HashMap<u64, zeroize::Zeroizing<[u8; 32]>> = HashMap::new();
            let unwrap_key = |cid: u64, recs: &Records| -> Option<zeroize::Zeroizing<[u8; 32]>> {
                let cs = recs.crypto_states.get(&cid)?;
                let unwrapped = aes_unwrap_key(&*vek, &cs.val.persistent_key)
                    .or_else(|| aes_unwrap_key(&vek[..16], &cs.val.persistent_key))?;
                expand_vek(&unwrapped, &vol.vol_uuid).ok()
            };
            let tier_recs: Vec<(u8, &Records)> = std::iter::once((2u8, &vr.live))
                .chain(vr.snaps.iter().map(|s| (1u8, s)))
                .chain(std::iter::once((0u8, &vr.pool)))
                .collect();
            for (tier, recs) in &tier_recs {
                for &cid in recs.crypto_states.keys() {
                    if !file_keys.contains_key(&cid)
                        && let Some(k) = unwrap_key(cid, recs)
                    {
                        file_keys.insert(cid, k);
                    }
                }
                for m in recs.extents.values() {
                    for seen in m.values() {
                        let e = seen.val;
                        if e.phys == 0 || e.len == 0 {
                            continue;
                        }
                        let ext_key = if one_key || e.crypto_id == 0 {
                            vek.clone()
                        } else if let Some(k) = file_keys.get(&e.crypto_id) {
                            k.clone()
                        } else {
                            continue;
                        };
                        let byte_start = e.phys.saturating_mul(bs);
                        let byte_len = e.len.next_multiple_of(512);
                        batch.push(EncryptedExtent {
                            start: byte_start,
                            end: byte_start.saturating_add(byte_len),
                            key: ext_key,
                            base_tweak: e.phys.saturating_mul(sectors_per_block),
                            priority: (*tier, seen.xid),
                        });
                    }
                }
            }
            // Also register leaf blocks carrying embedded xattr payloads (e.g. `decmpfs`)
            // when the on-disk leaf block is encrypted with the volume VEK.
            let mut seen_xattr_blocks: HashSet<u64> = HashSet::new();
            for (tier, recs) in &tier_recs {
                for seen in recs.xattrs.values() {
                    if let XattrData::Embedded { node_paddr, .. } = seen.val.data
                        && node_paddr > 0
                        && seen_xattr_blocks.insert(node_paddr)
                        && self.read_block(node_paddr).is_some_and(|raw| !checksum_ok(&raw))
                    {
                        let byte_start = node_paddr.saturating_mul(bs);
                        batch.push(EncryptedExtent {
                            start: byte_start,
                            end: byte_start.saturating_add(bs),
                            key: vek.clone(),
                            base_tweak: node_paddr.saturating_mul(sectors_per_block),
                            priority: (*tier, seen.xid),
                        });
                    }
                }
            }
        }
        view.register_batch(batch);
    }

    /// Search free space for file-system tree leaves.
    fn orphan_scan(&self, per_vol: &mut [VolumeRecords], progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) {
        let unlocked: Vec<usize> = self.volumes.iter().enumerate().filter(|(_, v)| !v.locked).map(|(i, _)| i).collect();
        if unlocked.is_empty() {
            return;
        }
        // Which volume a node belongs to: the one whose object maps know
        // its id.
        let mut owner: HashMap<u64, usize> = HashMap::new();
        for &vi in &unlocked {
            let v = &self.volumes[vi];
            let omaps = std::iter::once(&v.omap)
                .chain(self.older.iter().flat_map(|cp| cp.volumes.iter().filter(|x| x.0 == vi).map(|x| &x.2)));
            for o in omaps {
                for &(oid, _) in o.map.keys() {
                    owner.entry(oid).or_insert(vi);
                }
            }
        }
        let bs = self.block_size;
        let total = self.block_count;
        let has_veks = unlocked.iter().any(|&vi| self.volume_vek(vi).is_some());
        let mut buf = vec![0u8; (ORPHAN_CHUNK_BLOCKS * bs) as usize];
        let mut b = 1u64;
        while b < total {
            let n = ORPHAN_CHUNK_BLOCKS.min(total - b);
            let free: Vec<u64> = (b..b + n).filter(|&x| self.is_allocated(x) != Some(true)).collect();
            if !free.is_empty() {
                let chunk = &mut buf[..(n * bs) as usize];
                foundling_block::read_tolerant(&**self.source(), b * bs, chunk);
                for x in free {
                    let o = ((x - b) * bs) as usize;
                    let blk = &chunk[o..o + bs as usize];
                    // Cheap checks before the checksum.
                    let kind = le32(blk, 24).map(|t| t & 0xFFFF);
                    if matches!(kind, Some(ty::BTREE_NODE | ty::BTREE))
                        && le32(blk, 28) == Some(ty::FSTREE)
                        && is_fs_leaf(blk)
                    {
                        let oid = le64(blk, 8).unwrap_or(0);
                        let vi = match owner.get(&oid) {
                            Some(&vi) => vi,
                            None => self.guess_volume(blk, per_vol, &unlocked),
                        };
                        if per_vol[vi].seen_nodes.insert(x) {
                            per_vol[vi].pool.add_node(blk, x);
                        }
                    } else if has_veks && blk.len() >= 512 && !blk.iter().all(|&byte| byte == 0) {
                        let sectors_per_block = self.block_size / 512;
                        let tweak = x.saturating_mul(sectors_per_block);
                        for &vi in &unlocked {
                            let Some(vek) = self.volume_vek(vi) else { continue };
                            let mut hdr = [0u8; 512];
                            hdr.copy_from_slice(&blk[..512]);
                            decrypt_xts_block(&vek, &mut hdr, tweak);
                            let hkind = le32(&hdr, 24).map(|t| t & 0xFFFF);
                            if !matches!(hkind, Some(ty::BTREE_NODE | ty::BTREE)) || le32(&hdr, 28) != Some(ty::FSTREE)
                            {
                                continue;
                            }
                            let mut dec = blk.to_vec();
                            decrypt_xts_block(&vek, &mut dec, tweak);
                            if is_fs_leaf_with(&dec, true) {
                                if per_vol[vi].seen_nodes.insert(x) {
                                    per_vol[vi].pool.add_node(&dec, x);
                                }
                                break;
                            }
                        }
                    }
                }
            }
            b += n;
            if progress(ScanProgress::OrphanScan { done: b.min(total), total }).is_break() {
                return;
            }
        }
    }

    /// The volume whose known inodes a node's records mention most.
    fn guess_volume(&self, blk: &[u8], per_vol: &[VolumeRecords], unlocked: &[usize]) -> usize {
        if unlocked.len() == 1 {
            return unlocked[0];
        }
        let Some(node) = Node::parse(blk, None) else { return unlocked[0] };
        let ids: Vec<u64> = node.entries().filter_map(|(k, _)| key_header(&blk[k]).map(|(id, _)| id)).collect();
        unlocked
            .iter()
            .copied()
            .max_by_key(|&vi| {
                let r = &per_vol[vi];
                ids.iter().filter(|id| r.live.inodes.contains_key(id) || r.pool.inodes.contains_key(id)).count()
            })
            .unwrap_or(unlocked[0])
    }

    fn build(&self, per_vol: Vec<VolumeRecords>) -> Listing {
        let mut listing = Listing::default();
        let ctx = Ctx { c: self, bs: self.block_size };
        for (vi, (v, vr)) in self.volumes.iter().zip(per_vol).enumerate() {
            let name = if v.name.is_empty() { format!("Volume {}", vi + 1) } else { v.name.clone() };
            let mut top = NewEntry::synthetic_dir(None, name);
            if v.locked {
                top.evidence.push(Evidence::Unsupported {
                    reason: "encrypted with FileVault; it can only be read with the password or recovery key".into(),
                });
                listing.push(top);
                continue;
            }
            let top = listing.push(top);
            build_volume(&ctx, v, &vr, top, &mut listing);
        }
        listing
    }
}

/// Walk a file-system tree whose nodes are found through `omap` as of
/// `xid` (or are physical).
#[allow(clippy::too_many_arguments)]
fn walk_fs(
    c: &ApfsContainer,
    read: &dyn Fn(u64) -> Option<Vec<u8>>,
    root: u64,
    omap: &Omap,
    xid: u64,
    physical: bool,
    allow_encrypted: bool,
    f: &mut dyn FnMut(&Leaf<'_>),
) -> crate::btree::WalkStats {
    let resolve = |oid: u64| -> Option<u64> {
        if physical {
            return Some(oid);
        }
        let v = omap.lookup(oid, xid)?;
        (allow_encrypted || v.flags & 0x4 == 0).then_some(v.paddr)
    };
    let w = Walker { read, resolve: &resolve, subtype: Some(ty::FSTREE), allow_encrypted, max_nodes: c.block_count };
    w.walk(root, &mut |l| {
        f(l);
        ControlFlow::Continue(())
    })
}

/// One line about a tree walk: at `level` when nodes were skipped.
fn log_walk(stats: crate::btree::WalkStats, level: log::Level, what: &str) {
    if stats.bad_nodes > 0 {
        log::log!(level, "APFS: {what}: {} of {} tree nodes skipped: {}", stats.bad_nodes, stats.nodes, stats.why());
    } else {
        log::debug!("APFS: {what}: {} tree nodes read", stats.nodes);
    }
}

/// Folders a volume's listing builds on demand.
struct Folders {
    top: EntryId,
    /// Directory inode → its entry.
    dirs: HashMap<u64, EntryId>,
    lost: Option<EntryId>,
    lost_dirs: HashMap<u64, EntryId>,
}

fn build_volume(ctx: &Ctx<'_>, v: &Volume, vr: &VolumeRecords, top: EntryId, listing: &mut Listing) {
    let bs = ctx.bs;
    let live = &vr.live;
    let mut f = Folders { top, dirs: HashMap::new(), lost: None, lost_dirs: HashMap::new() };
    f.dirs.insert(ROOT_DIR_INO, top);

    // Live tree, breadth first from the root.
    let mut kids: HashMap<u64, Vec<&Drec>> = HashMap::new();
    for s in live.drecs.values() {
        kids.entry(s.val.parent).or_default().push(&s.val);
    }
    for k in kids.values_mut() {
        k.sort_by(|a, b| a.name.cmp(&b.name));
    }
    let mut live_blocks: Vec<Range<u64>> = Vec::new();
    let mut cloned_blocks: Vec<Range<u64>> = Vec::new();
    let mut claimed: HashSet<u64> = HashSet::new();
    let mut queue = std::collections::VecDeque::from([ROOT_DIR_INO]);
    let mut visited: HashSet<u64> = HashSet::from([ROOT_DIR_INO]);
    while let Some(dir) = queue.pop_front() {
        let Some(&parent) = f.dirs.get(&dir) else { continue };
        let mut placed: HashSet<u64> = HashSet::new();
        for d in kids.get(&dir).map(Vec::as_slice).unwrap_or(&[]) {
            let Some(s) = live.inodes.get(&d.file_id) else { continue };
            let ino = &s.val;
            if ino.is_dir() {
                if !visited.insert(ino.id) {
                    continue;
                }
                let id =
                    listing.push(entry(parent, d.name.clone(), EntryKind::Directory, Origin::Live, ino, bs, s.paddr));
                f.dirs.insert(ino.id, id);
                queue.push_back(ino.id);
            } else if ino.is_file() {
                // A second name for the same file in one folder isn't listed.
                if !placed.insert(ino.id) {
                    continue;
                }
                let data = ctx.file_data(live, ino);
                if claimed.insert(ino.id) {
                    live_blocks.extend(data.blocks.iter().cloned());
                    if ino.internal_flags & INODE_CLONED != 0 {
                        cloned_blocks.extend(data.blocks.iter().cloned());
                    }
                }
                push_file(listing, parent, d.name.clone(), Origin::Live, ino, s.paddr, bs, data, None);
                if let Some(r) = ctx.resource_fork(live, ino) {
                    live_blocks.extend(r.blocks.iter().cloned());
                    push_file(
                        listing,
                        parent,
                        format!("{} (resource fork)", d.name),
                        Origin::Live,
                        ino,
                        s.paddr,
                        bs,
                        r,
                        None,
                    );
                }
            }
        }
    }
    let live_blocks = merge_ranges(live_blocks);
    let cloned_blocks = merge_ranges(cloned_blocks);

    // Deleted: inodes the current tree no longer has.
    let pool = &vr.pool;
    let mut names: HashMap<u64, Vec<&Seen<Drec>>> = HashMap::new();
    for s in pool.drecs.values() {
        if !live.inodes.contains_key(&s.val.file_id) {
            names.entry(s.val.file_id).or_default().push(s);
        }
    }
    for n in names.values_mut() {
        n.sort_by(|a, b| b.xid.cmp(&a.xid).then(a.val.name.cmp(&b.val.name)));
    }
    let mut deleted: Vec<&Seen<Inode>> =
        pool.inodes.values().filter(|s| s.val.id >= FIRST_USER_INO && !live.inodes.contains_key(&s.val.id)).collect();
    // Newest first: they claim blocks before older ones.
    deleted.sort_by(|a, b| b.val.modified.cmp(&a.val.modified).then(b.xid.cmp(&a.xid)).then(a.val.id.cmp(&b.val.id)));
    let mut newer_claims: Vec<Range<u64>> = Vec::new();
    let mut place = Placer { pool, names: &names, live, bs, visiting: HashSet::new() };
    let earlier = earlier_versions(ctx, v, vr, top, listing);
    for s in &deleted {
        let ino = &s.val;
        if earlier.contains(&ino.id) {
            continue;
        }
        if ino.is_dir() {
            place.dir(listing, &mut f, ino.id);
            continue;
        }
        if !ino.is_file() {
            continue;
        }
        // One entry per folder it had a name in.
        let mut links: Vec<(u64, String)> = Vec::new();
        for n in names.get(&ino.id).map(Vec::as_slice).unwrap_or(&[]) {
            if !links.iter().any(|(p, _)| *p == n.val.parent) {
                links.push((n.val.parent, n.val.name.clone()));
            }
        }
        if links.is_empty() {
            links.push((ino.parent, ino.name.clone().unwrap_or_else(|| format!("File {}", ino.id))));
        }
        let data = ctx.file_data(pool, ino);
        let verdict = deleted_verdict(ctx, vr, &data, &live_blocks, &cloned_blocks, &newer_claims);
        newer_claims = merge_ranges(newer_claims.into_iter().chain(data.blocks.iter().cloned()).collect());
        let rsrc = ctx.resource_fork(pool, ino);
        for (parent, name) in links {
            let parent_entry = place.folder(listing, &mut f, parent);
            let data_i = Data {
                size: data.size,
                extents: data.extents.clone(),
                evidence: data.evidence.clone(),
                blocks: Vec::new(),
                stream: data.stream,
                unsupported: data.unsupported,
            };
            push_file(
                listing,
                parent_entry,
                name.clone(),
                Origin::Deleted,
                ino,
                s.paddr,
                bs,
                data_i,
                Some(verdict.clone()),
            );
            if let Some(r) = &rsrc {
                let rd =
                    Data { size: r.size, extents: r.extents.clone(), evidence: r.evidence.clone(), ..Data::default() };
                let rv = deleted_verdict(ctx, vr, r, &live_blocks, &cloned_blocks, &[]);
                push_file(
                    listing,
                    parent_entry,
                    format!("{name} (resource fork)"),
                    Origin::Deleted,
                    ino,
                    s.paddr,
                    bs,
                    rd,
                    Some(rv),
                );
            }
        }
    }
    // Folders named only by directory entries (their own inode is gone).
    let mut orphan_dirs: Vec<u64> = names
        .iter()
        .filter(|(id, n)| !pool.inodes.contains_key(id) && n.iter().any(|d| d.val.dtype == DT_DIR))
        .map(|(id, _)| *id)
        .collect();
    orphan_dirs.sort_unstable();
    for id in orphan_dirs {
        place.dir(listing, &mut f, id);
    }
}

/// Evidence and verdict for a deleted file's data.
fn deleted_verdict(
    ctx: &Ctx<'_>,
    vr: &VolumeRecords,
    data: &Data,
    live_blocks: &[Range<u64>],
    cloned_blocks: &[Range<u64>],
    newer: &[Range<u64>],
) -> (Vec<Evidence>, Recoverability) {
    let mut ev = vec![Evidence::MarkedDeleted];
    // Blocks a snapshot holds for this very stream stay as they were.
    let mut held: Vec<Range<u64>> = Vec::new();
    if let Some(sid) = data.stream {
        for s in &vr.snaps {
            if let Some(m) = s.extents.get(&sid) {
                held.extend(
                    m.values().filter(|e| e.val.phys != 0).map(|e| e.val.phys..e.val.phys + e.val.len.div_ceil(ctx.bs)),
                );
            }
        }
    }
    let held = merge_ranges(held);
    let (mut total, mut in_use, mut overlap) = (0u64, 0u64, 0u64);
    for r in merge_ranges(data.blocks.clone()) {
        for b in r {
            total += 1;
            if contains(&held, b) || contains(cloned_blocks, b) {
                continue;
            }
            let over = contains(live_blocks, b) || contains(newer, b);
            let used = match ctx.c.is_allocated(b) {
                Some(a) => a || over,
                None => over,
            };
            in_use += u64::from(used);
            overlap += u64::from(over);
        }
    }
    if in_use > 0 {
        ev.push(Evidence::ClustersInUse { in_use, total });
    }
    if overlap > 0 {
        ev.push(Evidence::OverlapsNewerFile { clusters: overlap });
    }
    let mut verdict = Recoverability::from_reuse(in_use, total);
    if data.size > 0
        && data.extents.is_empty()
        && !data.evidence.iter().any(|e| matches!(e, Evidence::SparseHole { .. }))
    {
        verdict = Recoverability::NameOnly;
    } else if data.unsupported
        || (verdict == Recoverability::Full
            && data.evidence.iter().any(|e| matches!(e, Evidence::DamagedFrom { .. } | Evidence::DataOutOfRange)))
    {
        verdict = Recoverability::Damaged;
    }
    (ev, verdict)
}

#[allow(clippy::too_many_arguments)]
fn push_file(
    listing: &mut Listing,
    parent: EntryId,
    name: String,
    origin: Origin,
    ino: &Inode,
    paddr: u64,
    bs: u64,
    data: Data,
    deleted: Option<(Vec<Evidence>, Recoverability)>,
) -> EntryId {
    let mut e = entry(parent, name, EntryKind::File, origin, ino, bs, paddr);
    e.size = data.size;
    e.extents = data.extents;
    let mut ev = data.evidence;
    match deleted {
        Some((dev, verdict)) => {
            e.evidence.extend(dev);
            e.recoverability = verdict;
        }
        None => {
            if data.unsupported
                || ev.iter().any(|x| matches!(x, Evidence::DamagedFrom { .. } | Evidence::DataOutOfRange))
            {
                e.recoverability = Recoverability::Damaged;
            }
        }
    }
    e.evidence.append(&mut ev);
    listing.push(e)
}

/// Places deleted things in folders, creating deleted and lost folders on
/// demand.
struct Placer<'a> {
    pool: &'a Records,
    names: &'a HashMap<u64, Vec<&'a Seen<Drec>>>,
    live: &'a Records,
    bs: u64,
    visiting: HashSet<u64>,
}

impl Placer<'_> {
    /// The entry for folder `id`: live, deleted (recreated), or lost.
    fn folder(&mut self, listing: &mut Listing, f: &mut Folders, id: u64) -> EntryId {
        if let Some(&e) = f.dirs.get(&id) {
            return e;
        }
        if !self.live.inodes.contains_key(&id)
            && (self.pool.inodes.get(&id).is_some_and(|s| s.val.is_dir()) || self.names.contains_key(&id))
            && let Some(e) = self.dir(listing, f, id)
        {
            return e;
        }
        self.lost(listing, f, id)
    }

    fn lost(&mut self, listing: &mut Listing, f: &mut Folders, id: u64) -> EntryId {
        if let Some(&e) = f.lost_dirs.get(&id) {
            return e;
        }
        let top = *f.lost.get_or_insert_with(|| listing.push(NewEntry::synthetic_dir(Some(f.top), "Lost folders")));
        let e = listing.push(NewEntry::synthetic_dir(Some(top), format!("Folder {id}")));
        f.lost_dirs.insert(id, e);
        e
    }

    /// Recreate deleted folder `id` (and the folders above it).
    fn dir(&mut self, listing: &mut Listing, f: &mut Folders, id: u64) -> Option<EntryId> {
        if let Some(&e) = f.dirs.get(&id) {
            return Some(e);
        }
        if !self.visiting.insert(id) {
            return None; // a cycle: the caller makes it a lost folder
        }
        let ino = self.pool.inodes.get(&id);
        let drec = self.names.get(&id).and_then(|n| n.first());
        let (parent, name) = match (drec, ino) {
            (Some(d), _) => (d.val.parent, d.val.name.clone()),
            (None, Some(i)) => (i.val.parent, i.val.name.clone().unwrap_or_else(|| format!("Folder {id}"))),
            (None, None) => {
                self.visiting.remove(&id);
                return None;
            }
        };
        let parent_entry = self.folder(listing, f, parent);
        let mut e = match ino {
            Some(s) => entry(parent_entry, name, EntryKind::Directory, Origin::Deleted, &s.val, self.bs, s.paddr),
            None => {
                let mut e = NewEntry::synthetic_dir(Some(parent_entry), name);
                e.origin = Origin::Deleted;
                e.record_offset = drec.map(|d| d.paddr * self.bs);
                e
            }
        };
        e.evidence.push(Evidence::MarkedDeleted);
        let eid = listing.push(e);
        f.dirs.insert(id, eid);
        self.visiting.remove(&id);
        Some(eid)
    }
}

/// Files whose content in a snapshot differs from the current one.
///
/// A file counts as changed when the same inode now has other data, or
/// when another file now has its name in the same folder (a new version
/// saved in its place). Returns the inodes listed, so the deleted-file
/// pass doesn't list them a second time.
fn earlier_versions(
    ctx: &Ctx<'_>,
    v: &Volume,
    vr: &VolumeRecords,
    top: EntryId,
    listing: &mut Listing,
) -> HashSet<u64> {
    let bs = ctx.bs;
    let mut root: Option<EntryId> = None;
    let mut listed = HashSet::new();
    for (snap, recs) in v.snapshots.iter().zip(&vr.snaps) {
        let replaced: HashSet<u64> = recs
            .drecs
            .values()
            .filter(|d| {
                vr.live.drecs.get(&(d.val.parent, d.val.name.clone())).is_some_and(|l| l.val.file_id != d.val.file_id)
            })
            .map(|d| d.val.file_id)
            .collect();
        let mut changed: Vec<&Seen<Inode>> = recs
            .inodes
            .values()
            .filter(|s| s.val.is_file())
            .filter(|s| match vr.live.inodes.get(&s.val.id) {
                Some(cur) => {
                    let old = recs.extents.get(&s.val.private_id);
                    let new = vr.live.extents.get(&cur.val.private_id);
                    let key = |m: Option<&BTreeMap<u64, Seen<FileExtent>>>| -> Vec<FileExtent> {
                        m.map(|m| m.values().map(|e| e.val).collect()).unwrap_or_default()
                    };
                    cur.val.size != s.val.size || key(old) != key(new)
                }
                None => replaced.contains(&s.val.id),
            })
            .collect();
        if changed.is_empty() {
            continue;
        }
        changed.sort_by_key(|s| s.val.id);
        let r = *root.get_or_insert_with(|| listing.push(NewEntry::synthetic_dir(Some(top), "Earlier versions")));
        let snap_dir = listing.push(NewEntry::synthetic_dir(Some(r), snap.name.clone()));
        // The snapshot's own folders, recreated as needed.
        let mut name_of: HashMap<u64, &Drec> = HashMap::new();
        for s in recs.drecs.values() {
            name_of.entry(s.val.file_id).or_insert(&s.val);
        }
        let mut dirs: HashMap<u64, EntryId> = HashMap::from([(ROOT_DIR_INO, snap_dir)]);
        for s in changed {
            listed.insert(s.val.id);
            let mut chain: Vec<(u64, String)> = Vec::new();
            let Some(d) = name_of.get(&s.val.id) else { continue };
            let name = d.name.clone();
            let mut p = d.parent;
            while !dirs.contains_key(&p) && chain.len() < 256 {
                let Some(pd) = name_of.get(&p) else { break };
                chain.push((p, pd.name.clone()));
                p = pd.parent;
            }
            let mut parent = dirs.get(&p).copied().unwrap_or(snap_dir);
            for (id, n) in chain.into_iter().rev() {
                parent = *dirs.entry(id).or_insert_with(|| listing.push(NewEntry::synthetic_dir(Some(parent), n)));
            }
            let data = ctx.file_data(recs, &s.val);
            let damaged = data.unsupported
                || data.evidence.iter().any(|e| matches!(e, Evidence::DamagedFrom { .. } | Evidence::DataOutOfRange));
            let verdict = if damaged { Recoverability::Damaged } else { Recoverability::Full };
            push_file(listing, parent, name, Origin::Deleted, &s.val, s.paddr, bs, data, Some((Vec::new(), verdict)));
        }
    }
    listed
}
