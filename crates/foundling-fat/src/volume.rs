use foundling_block::diag::Tally;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::ControlFlow;

use foundling_block::{BlockSource, SharedSource, read_tolerant};
use foundling_core::{
    EntryId, EntryKind, Evidence, Extent, Listing, NewEntry, Origin, Recoverability, Timestamp, push_extent,
};

use crate::boot::{BootCopy, BootError, BootRegion, BootSector, FatType, read_boot_region};
use crate::dir::{self, DirItem, FirstChar, dir_head, has_end_marker, looks_like_dir_cluster, parse_dir};
use crate::signature;
use crate::table::Fat;

/// Why a volume couldn't be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("no usable FAT boot sector: {0}")]
    Boot(#[from] BootError),
}

/// A summary of the volume for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub fat_type: FatType,
    pub label: Option<String>,
    pub serial: Option<u32>,
    pub size_bytes: u64,
    pub cluster_size: u64,
    pub cluster_count: u32,
    pub boot_copy: BootCopy,
    /// Whether the whole FAT could be read (from either copy). Without it,
    /// which clusters are free is unknown.
    pub fat_readable: bool,
    /// FAT32's FSInfo claim of free clusters (a hint, often stale).
    pub fsinfo_free_clusters: Option<u32>,
    /// Bytes that couldn't be read while loading metadata.
    pub unreadable_metadata_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOptions {
    /// Scan every free cluster for leftover folders. This is how folders
    /// from before a quick format are found. It reads the whole free space,
    /// so it's the slow part.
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
    WalkingTree { directories: u64 },
    OrphanScan { done_clusters: u64, total_clusters: u64 },
}

/// An opened FAT12/16/32 volume. `src` must start at the volume's first byte.
#[derive(Debug)]
pub struct FatVolume {
    src: SharedSource,
    region: BootRegion,
    fat: Fat,
    fat_complete: bool,
    label: Option<String>,
    unreadable_metadata_bytes: u64,
}

/// The FAT is loaded whole. FAT32's maximum is 1 GiB; past this size the FAT
/// is skipped and data is assumed contiguous.
const MAX_FAT_BYTES: u64 = 512 << 20;
const ORPHAN_SCAN_CHUNK: u64 = 4 << 20;
/// A directory holds at most 65 536 entries.
const MAX_DIR_BYTES: u64 = 65_536 * dir::ENTRY as u64;

/// Where a directory's entries are.
#[derive(Debug, Clone)]
enum DirLoc {
    /// FAT12/16's root directory, between the FATs and the data region.
    FixedRoot,
    Clusters(Vec<u32>),
}

impl FatVolume {
    pub fn open(src: SharedSource) -> Result<Self, OpenError> {
        let region = read_boot_region(&*src, 0)?;
        let boot = &region.boot;
        let entries = u64::from(boot.cluster_count) + 2;
        let fat_bytes = boot.fat_type.fat_bytes(entries).min(boot.fat_bytes());
        let mut unreadable = 0u64;
        let mut fat_complete = false;
        let raw = if fat_bytes <= MAX_FAT_BYTES {
            // Read the active FAT, and fill any unreadable parts from the
            // other copies: they mirror it.
            let active = boot.active_fat();
            let mut raw = vec![0u8; fat_bytes as usize];
            let rep = read_tolerant(&*src, boot.fat_byte_offset(active), &mut raw);
            let mut missing = rep.missing;
            for n in (0..boot.number_of_fats).filter(|&n| n != active) {
                if missing.is_empty() || boot.ext_flags & 0x80 != 0 {
                    break;
                }
                let base_active = boot.fat_byte_offset(active);
                let base_other = boot.fat_byte_offset(n);
                let mut still = Vec::new();
                for r in missing {
                    let rel = (r.start - base_active) as usize..(r.end - base_active) as usize;
                    let rep2 = read_tolerant(&*src, base_other + rel.start as u64, &mut raw[rel.clone()]);
                    still.extend(
                        rep2.missing
                            .into_iter()
                            .map(|m| m.start - base_other + base_active..m.end - base_other + base_active),
                    );
                }
                missing = still;
            }
            unreadable += missing.iter().map(|r| r.end - r.start).sum::<u64>();
            fat_complete = missing.is_empty();
            raw
        } else {
            Vec::new()
        };
        let fat = Fat::decode(&raw, boot.fat_type, entries as usize);

        let mut vol = Self { src, region, fat, fat_complete, label: None, unreadable_metadata_bytes: unreadable };
        let root = vol.root_loc();
        let (bytes, _, missing) = vol.read_dir(&root);
        vol.unreadable_metadata_bytes += missing;
        vol.label = parse_dir(&bytes, vol.is_fat32()).label.or_else(|| vol.boot().label.clone());
        Ok(vol)
    }

    pub fn boot(&self) -> &BootSector {
        &self.region.boot
    }

    pub fn source(&self) -> &SharedSource {
        &self.src
    }

    fn is_fat32(&self) -> bool {
        self.boot().fat_type == FatType::Fat32
    }

    pub fn info(&self) -> VolumeInfo {
        let b = self.boot();
        VolumeInfo {
            fat_type: b.fat_type,
            label: self.label.clone(),
            serial: b.volume_id,
            size_bytes: b.volume_bytes(),
            cluster_size: b.cluster_size(),
            cluster_count: b.cluster_count,
            boot_copy: self.region.copy,
            fat_readable: self.fat_complete,
            fsinfo_free_clusters: self.region.fsinfo.and_then(|f| f.free_count),
            unreadable_metadata_bytes: self.unreadable_metadata_bytes,
        }
    }

    /// Whether cluster `c` is in use according to the FAT, or `None` if the
    /// FAT couldn't be read whole.
    pub fn is_allocated(&self, c: u32) -> Option<bool> {
        if !self.fat_complete || !self.boot().is_valid_cluster(c) {
            return None;
        }
        self.fat.is_allocated(c)
    }

    fn in_use(&self, c: u32) -> bool {
        self.is_allocated(c) == Some(true)
    }

    fn root_loc(&self) -> DirLoc {
        if self.is_fat32() {
            DirLoc::Clusters(self.fat.chain(self.boot().root_cluster, self.boot().last_cluster()).clusters)
        } else {
            DirLoc::FixedRoot
        }
    }

    /// Read a directory. Returns its bytes, the byte offset its entries are
    /// relative to (only when it's one contiguous run), and how many bytes
    /// couldn't be read.
    fn read_dir(&self, loc: &DirLoc) -> (Vec<u8>, Option<u64>, u64) {
        match loc {
            DirLoc::FixedRoot => {
                let Some((off, len)) = self.boot().fixed_root() else { return (Vec::new(), None, 0) };
                let mut buf = vec![0u8; len as usize];
                let rep = read_tolerant(&*self.src, off, &mut buf);
                (buf, Some(off), rep.missing_bytes())
            }
            DirLoc::Clusters(clusters) => {
                let (bytes, missing) = self.read_clusters(clusters);
                let contiguous = clusters.windows(2).all(|w| w[1] == w[0] + 1);
                let base = clusters.first().and_then(|&c| self.boot().cluster_offset(c)).filter(|_| contiguous);
                (bytes, base, missing)
            }
        }
    }

    /// Read whole clusters, tolerating bad sectors.
    fn read_clusters(&self, clusters: &[u32]) -> (Vec<u8>, u64) {
        let cs = self.boot().cluster_size() as usize;
        let mut out = vec![0u8; clusters.len() * cs];
        let mut missing = 0;
        for (i, &c) in clusters.iter().enumerate() {
            if let Some(off) = self.boot().cluster_offset(c) {
                missing += read_tolerant(&*self.src, off, &mut out[i * cs..(i + 1) * cs]).missing_bytes();
            }
        }
        (out, missing)
    }

    fn read_cluster(&self, c: u32) -> Vec<u8> {
        self.read_clusters(&[c]).0
    }

    fn extents_for(&self, clusters: &[u32]) -> Vec<Extent> {
        let cs = self.boot().cluster_size();
        let mut v = Vec::new();
        for &c in clusters {
            if let Some(off) = self.boot().cluster_offset(c) {
                push_extent(&mut v, Extent { offset: off, len: cs });
            }
        }
        v
    }

    /// The clusters of a live file: its chain, or (if the chain is broken)
    /// a contiguous run from the first cluster, said as much.
    fn live_clusters(&self, first: u32, size: u64) -> (Vec<u32>, Vec<Evidence>) {
        let boot = self.boot();
        let n = size.div_ceil(boot.cluster_size());
        if n == 0 {
            return (Vec::new(), Vec::new());
        }
        if !boot.is_valid_cluster(first) {
            return (Vec::new(), vec![Evidence::DataOutOfRange]);
        }
        let chain = self.fat.chain(first, boot.last_cluster());
        if chain.complete && chain.clusters.len() as u64 == n {
            return (chain.clusters, vec![Evidence::ChainFollowed]);
        }
        self.assumed_clusters(first, size, &|_| true)
    }

    /// `size` bytes from `first`, assumed contiguous. Clusters the FAT shows
    /// in use are skipped unless `take_in_use` says they hold this file's
    /// data anyway (overwritten). The first cluster is always taken.
    fn assumed_clusters(&self, first: u32, size: u64, take_in_use: &dyn Fn(u32) -> bool) -> (Vec<u32>, Vec<Evidence>) {
        let boot = self.boot();
        let n = size.div_ceil(boot.cluster_size());
        if n == 0 {
            return (Vec::new(), Vec::new());
        }
        if !boot.is_valid_cluster(first) {
            return (Vec::new(), vec![Evidence::DataOutOfRange]);
        }
        let mut clusters = Vec::with_capacity(n.min(1 << 20) as usize);
        let mut skipped = 0u64;
        let mut c = first;
        let mut evidence = vec![Evidence::ContiguityAssumed];
        while (clusters.len() as u64) < n {
            if c > boot.last_cluster() {
                evidence.push(Evidence::DataOutOfRange);
                break;
            }
            if c != first && self.in_use(c) && !take_in_use(c) {
                skipped += 1;
            } else {
                clusters.push(c);
            }
            c += 1;
        }
        if skipped > 0 {
            evidence.push(Evidence::SkippedClustersInUse { clusters: skipped });
        }
        (clusters, evidence)
    }

    /// Whether only the low 16 bits of `item`'s first cluster can be trusted.
    ///
    /// Windows (and some cameras) clear the high 16 bits of the first cluster
    /// when they delete something on FAT32. A deleted entry whose high bits
    /// are 0, on a volume with clusters past 65 535, may have been deleted
    /// that way, so where it starts has to be worked out again. Linux, macOS
    /// and mtools keep the bits, and high bits that aren't 0 survived.
    fn low_only(&self, item: &DirItem) -> bool {
        self.is_fat32() && item.deleted && item.first_cluster <= 0xFFFF && self.boot().last_cluster() > 0xFFFF
    }

    /// Every cluster whose low 16 bits are `low` and that has room for `n`
    /// clusters before the end of the volume.
    fn start_candidates(&self, low: u32, n: u64) -> Vec<u32> {
        let last = self.boot().last_cluster();
        (0..=last >> 16)
            .map(|hi| (hi << 16) | (low & 0xFFFF))
            .filter(|&c| self.boot().is_valid_cluster(c) && u64::from(c) + n.max(1) - 1 <= u64::from(last))
            .collect()
    }

    /// Landmarks near which a folder's files were written: the folder's own
    /// clusters and the starts of the files in it whose starts are known
    /// whole. Sorted.
    fn dir_refs(&self, clusters: &[u32], items: &[DirItem]) -> Vec<u32> {
        let mut v = clusters.to_vec();
        v.extend(
            items
                .iter()
                .filter(|it| !self.low_only(it) && self.boot().is_valid_cluster(it.first_cluster))
                .map(|it| it.first_cluster),
        );
        v.sort_unstable();
        v.dedup();
        v
    }

    /// How the start of cluster `c` looks for a file named `.ext`.
    fn content_at(&self, ext: &str, c: u32) -> Content {
        let Some(off) = self.boot().cluster_offset(c) else { return Content::Blank };
        let mut head = vec![0u8; (self.boot().cluster_size() as usize).min(512)];
        read_tolerant(&*self.src, off, &mut head);
        if head.iter().all(|&b| b == 0) {
            return Content::Blank;
        }
        match signature::matches(ext, &head) {
            Some(true) => Content::Fits,
            Some(false) => Content::DoesNotFit,
            None => Content::Unknown,
        }
    }

    /// Where a deleted file whose first cluster may have lost its high 16
    /// bits really started.
    ///
    /// Every place whose low 16 bits match is scored:
    /// - free: +1 (held by a newer file or a folder, or where another file is
    ///   known to start, earns nothing: it may be the place, overwritten);
    /// - the run fits in free space (at most its first [`MAX_RUN_CHECK`]
    ///   clusters are checked): +1;
    /// - the content starts as the extension says it should: +3; plainly
    ///   doesn't: −2;
    /// - never written (zeros): −4 in place of the three points above,
    ///   since even if it were the place, nothing of the file is left there;
    /// - much nearer the file's folder and its siblings than any other: +1;
    /// - what the entry says as it stands: +1, but only on a volume where
    ///   some deleted entry kept high bits that aren't 0, which shows that
    ///   whatever deleted things here doesn't clear them.
    ///
    /// The best place counts as found only if it beats every other by at
    /// least 2, and, unless it's what the entry says, scores at least 2.
    /// Otherwise it's still used, but reported as uncertain.
    fn resolve_start(
        &self,
        p: &Pending,
        refs: &[u32],
        keeps_high: bool,
        taken: &dyn Fn(u32) -> bool,
    ) -> (u32, Option<Evidence>) {
        let n = p.size.div_ceil(self.boot().cluster_size());
        let cands = self.start_candidates(p.first, n);
        let count = cands.len() as u32;
        match cands[..] {
            [] => return (p.first, None),
            [c] => return (c, (c != p.first).then_some(Evidence::StartLocationRestored { candidates: 1 })),
            _ => {}
        }
        let check = n.min(MAX_RUN_CHECK) as u32;
        let mut scored: Vec<(i32, u32)> = cands
            .iter()
            .map(|&c| {
                let mut s = 0;
                if c == p.first && keeps_high {
                    s += 1;
                }
                let content = self.content_at(&p.ext, c);
                if content == Content::Blank {
                    // Free space that was never written proves nothing.
                    return (s - 4, c);
                }
                if !taken(c) && !self.in_use(c) {
                    s += 1;
                }
                if (c..c.saturating_add(check)).all(|x| !self.in_use(x) && !taken(x)) {
                    s += 1;
                }
                s += match content {
                    Content::Fits => 3,
                    Content::DoesNotFit => -2,
                    Content::Blank | Content::Unknown => 0,
                };
                (s, c)
            })
            .collect();
        if !refs.is_empty() {
            let dist = |c: u32| refs.iter().map(|&r| r.abs_diff(c)).min().unwrap_or(u32::MAX);
            let mut d: Vec<(u32, usize)> = scored.iter().enumerate().map(|(i, &(_, c))| (dist(c), i)).collect();
            d.sort_unstable();
            if d[0].0.saturating_mul(4) < d[1].0 {
                scored[d[0].1].0 += 1;
            }
        }
        // Best score first; on a tie, the entry as it stands, then the lowest.
        scored.sort_by(|a, b| b.0.cmp(&a.0).then((a.1 != p.first).cmp(&(b.1 != p.first))).then(a.1.cmp(&b.1)));
        let (best, c) = scored[0];
        // The entry as it stands needs only to win clearly; a change to it
        // must also have something going for it.
        if best - scored[1].0 >= 2 && (c == p.first || best >= 2) {
            (c, (c != p.first).then_some(Evidence::StartLocationRestored { candidates: count }))
        } else {
            (c, Some(Evidence::StartLocationUncertain { candidates: count }))
        }
    }

    /// Place the data of every record whose chain is gone (deleted, or in
    /// a lost folder), once the live files are known.
    ///
    /// Deleting a file zeroes its chain and a quick format zeroes the whole
    /// FAT, so the data is assumed contiguous from the first cluster. A
    /// cluster the FAT shows in use on the way is skipped when the file was
    /// most likely written around it: its live owner is not newer than the
    /// record, or the owner is unknown.
    /// It's kept, as overwritten, when a newer live file holds it, or when
    /// the first cluster itself is taken (overwritten from the start).
    ///
    /// Records whose first cluster may have lost its high 16 bits get their
    /// start worked out first (see [`Self::resolve_start`]). `dir_clusters`
    /// are clusters known to hold folders.
    fn place_assumed(&self, listing: &mut Listing, place: &Placement, dir_clusters: &HashSet<u32>) {
        if place.pending.is_empty() {
            return;
        }
        let boot = self.boot();
        let cs = boot.cluster_size();
        let mut live_owner: HashMap<u32, Option<Timestamp>> = HashMap::new();
        for e in listing.entries.iter().filter(|e| e.origin == Origin::Live && !e.is_dir()) {
            for x in &e.extents {
                for off in (x.offset..x.end()).step_by(cs as usize) {
                    if let Some(c) = boot.cluster_at(off) {
                        live_owner.insert(c, e.modified);
                    }
                }
            }
        }
        for p in &place.pending {
            let Some(e) = listing.entries.get(p.id.0 as usize) else { continue };
            let mine = e.modified;
            let newer = |c: u32| match (live_owner.get(&c), mine) {
                (Some(Some(t)), Some(m)) => *t > m,
                _ => false,
            };
            let (first, start_ev) = if p.low_only && p.size > 0 {
                let taken = |c: u32| dir_clusters.contains(&c) || place.trusted_starts.contains(&c) || newer(c);
                let refs = place.refs.get(p.refs).map_or(&[][..], |v| &v[..]);
                self.resolve_start(p, refs, place.keeps_high_word, &taken)
            } else {
                (p.first, None)
            };
            let first_taken = self.in_use(first);
            let (clusters, ev) = self.assumed_clusters(first, p.size, &|c| first_taken || newer(c));
            let extents = self.extents_for(&clusters);
            if let Some(e) = listing.entries.get_mut(p.id.0 as usize) {
                e.extents = extents;
                e.evidence.extend(start_ev);
                e.evidence.extend(ev);
            }
        }
    }

    /// The clusters of a folder: its chain when it's live, otherwise its
    /// first cluster (see [`Self::deleted_dir_start`]) plus, while the folder
    /// hasn't ended, the next free clusters that look like directory entries.
    /// `parent` is the cluster of the folder it's listed in (0 for the root).
    /// Folders already in `seen` aren't walked again.
    fn dir_clusters(
        &self,
        item: &DirItem,
        live: bool,
        parent: u32,
        seen: &HashSet<u32>,
    ) -> Option<(Vec<u32>, Option<Evidence>)> {
        let boot = self.boot();
        if live {
            let first = item.first_cluster;
            if !boot.is_valid_cluster(first) || seen.contains(&first) {
                return None;
            }
            let chain = self.fat.chain(first, boot.last_cluster());
            return (!chain.clusters.is_empty()).then_some((chain.clusters, None));
        }
        let (first, ev) = self.deleted_dir_start(item, parent)?;
        if seen.contains(&first) {
            return None;
        }
        let head = self.read_cluster(first);
        let clusters = self.follow_free_dir_clusters(first, &head, &|c| !self.in_use(c), &|c| {
            let b = self.read_cluster(c);
            looks_like_dir_cluster(&b) && dir_head(&b, c, self.is_fat32()).is_none()
        });
        Some((clusters, ev))
    }

    /// Where a deleted folder starts. Its first cluster must be free (else
    /// something newer took it) and still begin with `.` naming that cluster.
    ///
    /// If the high 16 bits of the start may have been cleared, every place
    /// with the right low bits is checked. `.` names its cluster in full and
    /// `..` names the folder above (`parent`), so at most one place should
    /// fit. If several do, none is trusted.
    fn deleted_dir_start(&self, item: &DirItem, parent: u32) -> Option<(u32, Option<Evidence>)> {
        let fat32 = self.is_fat32();
        let head_parent = |c: u32| {
            (self.boot().is_valid_cluster(c) && !self.in_use(c))
                .then(|| dir_head(&self.read_cluster(c), c, fat32))
                .flatten()
        };
        if !self.low_only(item) {
            return head_parent(item.first_cluster).map(|_| (item.first_cluster, None));
        }
        let cands = self.start_candidates(item.first_cluster, 1);
        let heads: Vec<(u32, u32)> = cands.iter().filter_map(|&c| head_parent(c).map(|p| (c, p))).collect();
        let root = self.boot().root_cluster;
        let fits = |p: u32| p == parent || (parent == 0 && p == root);
        let matching: Vec<u32> = heads.iter().filter(|(_, p)| fits(*p)).map(|&(c, _)| c).collect();
        let pick = match (&matching[..], &heads[..]) {
            ([c], _) => *c,
            ([], [(c, _)]) => *c,
            _ => return None,
        };
        let ev =
            (pick != item.first_cluster).then_some(Evidence::StartLocationRestored { candidates: cands.len() as u32 });
        Some((pick, ev))
    }

    /// `[first]`, then the next clusters accepted by `free` and `is_more`,
    /// for as long as the folder hasn't reached its end marker.
    fn follow_free_dir_clusters(
        &self,
        first: u32,
        head: &[u8],
        free: &dyn Fn(u32) -> bool,
        is_more: &dyn Fn(u32) -> bool,
    ) -> Vec<u32> {
        let boot = self.boot();
        let max = (MAX_DIR_BYTES / boot.cluster_size()).max(1) as usize;
        let mut clusters = vec![first];
        let mut ended = has_end_marker(head);
        let mut c = first;
        while !ended && clusters.len() < max {
            c += 1;
            while c <= boot.last_cluster() && !free(c) {
                c += 1;
            }
            if c > boot.last_cluster() || !is_more(c) {
                break;
            }
            clusters.push(c);
            ended = has_end_marker(&self.read_cluster(c));
        }
        clusters
    }

    /// Volume offset of the entry at byte `off` of a directory's bytes.
    fn record_offset(&self, at: &RecordAt<'_>, off: usize) -> Option<u64> {
        match at {
            RecordAt::Fixed(base) => base.map(|b| b + off as u64),
            RecordAt::Clusters(clusters) => {
                let cs = self.boot().cluster_size() as usize;
                let c = *clusters.get(off / cs)?;
                self.boot().cluster_offset(c).map(|o| o + (off % cs) as u64)
            }
        }
    }

    /// Add the listing entry for a directory item. Records whose data must
    /// be placed by assumption are queued in `place` for
    /// [`Self::place_assumed`]; `refs` indexes the landmarks of the folder
    /// the item is in.
    #[allow(clippy::too_many_arguments)]
    fn push_item(
        &self,
        listing: &mut Listing,
        item: &DirItem,
        parent: Option<EntryId>,
        origin: Origin,
        at: &RecordAt<'_>,
        refs: usize,
        place: &mut Placement,
    ) -> EntryId {
        let mut evidence = Vec::new();
        if item.long_name_verified {
            // The long name's parts all carry the short name's checksum.
            evidence.push(Evidence::MetadataChecksumValid);
        }
        if item.first_char == FirstChar::Unknown {
            evidence.push(Evidence::FirstCharacterUnknown { substitute: char::from(dir::SUBSTITUTE) });
        }
        let is_dir = item.is_dir();
        let size = u64::from(item.size);
        let mut extents = Vec::new();
        if !is_dir && origin == Origin::Live {
            let (clusters, ev) = self.live_clusters(item.first_cluster, size);
            evidence.extend(ev);
            extents = self.extents_for(&clusters);
        }
        if item.deleted {
            evidence.push(Evidence::MarkedDeleted);
        }
        let id = listing.push(NewEntry {
            parent,
            name: item.name.clone(),
            kind: if is_dir { EntryKind::Directory } else { EntryKind::File },
            origin,
            size: if is_dir { 0 } else { size },
            extents,
            created: item.created,
            modified: item.modified,
            accessed: item.accessed,
            // Final verdicts for non-live entries come from `resolve_overlaps`.
            recoverability: Recoverability::Full,
            evidence,
            record_offset: self.record_offset(at, item.offset),
        });
        if item.deleted && self.is_fat32() && item.first_cluster > 0xFFFF {
            place.keeps_high_word = true;
        }
        if !is_dir && origin != Origin::Live {
            let low_only = self.low_only(item);
            if !low_only && size > 0 && self.boot().is_valid_cluster(item.first_cluster) {
                place.trusted_starts.insert(item.first_cluster);
            }
            let ext = item.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
            place.pending.push(Pending { id, first: item.first_cluster, size, low_only, ext, refs });
        }
        id
    }

    /// Scan the volume: the live tree with deleted entries and folders, then
    /// optionally lost folders in free space.
    pub fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
        let mut listing = Listing::default();
        let mut seen: HashSet<u32> = HashSet::new();
        let root = self.root_loc();
        if let DirLoc::Clusters(c) = &root {
            seen.extend(c);
        }
        let mut stack: Vec<(Option<EntryId>, DirLoc, bool)> = vec![(None, root, false)];
        let mut dirs = 0u64;
        let mut place = Placement::default();
        let mut open = Vec::new();
        let mut walk = Tally::new(module_path!(), "FAT folder walk: entries skipped");

        while let Some((parent, loc, deleted_ctx)) = stack.pop() {
            dirs += 1;
            if progress(ScanProgress::WalkingTree { directories: dirs }).is_break() {
                walk.log(log::Level::Info);
                self.place_assumed(&mut listing, &place, &seen);
                return listing;
            }
            let (bytes, base, missing) = self.read_dir(&loc);
            let parsed = parse_dir(&bytes, self.is_fat32());
            let items = parsed.items;
            let clusters: &[u32] = match &loc {
                DirLoc::Clusters(c) => c,
                DirLoc::FixedRoot => &[],
            };
            let folder =
                || clusters.first().map_or("the root folder".to_string(), |c| format!("folder at cluster {c}"));
            if missing > 0 {
                walk.note("", "folder partly unreadable (read as empty there)", || {
                    format!("{}: {missing} bytes", folder())
                });
            }
            for &(off, why) in &parsed.skipped {
                walk.note("", why, || format!("{}, entry at +{off}", folder()));
            }
            let at = if clusters.is_empty() { RecordAt::Fixed(base) } else { RecordAt::Clusters(clusters) };
            // The cluster `..` names in this folder's subfolders (0 for the root).
            let here = if parent.is_none() { 0 } else { clusters.first().copied().unwrap_or(0) };
            let refs = place.refs.len();
            place.refs.push(self.dir_refs(clusters, &items));
            // A deleted folder that hasn't ended may have more parts elsewhere.
            if deleted_ctx
                && let Some(id) = parent
                && !clusters.is_empty()
                && !has_end_marker(&bytes)
            {
                open.push(OpenFolder { id, clusters: clusters.to_vec(), bytes: bytes.clone() });
            }
            for item in &items {
                let origin = if !item.deleted && !deleted_ctx { Origin::Live } else { Origin::Deleted };
                let id = self.push_item(&mut listing, item, parent, origin, &at, refs, &mut place);
                if !item.is_dir() {
                    continue;
                }
                match self.dir_clusters(item, origin == Origin::Live, here, &seen) {
                    Some((dir_clusters, ev)) => {
                        if let Some(e) = listing.entries.get_mut(id.0 as usize) {
                            e.evidence.extend(ev);
                        }
                        seen.extend(&dir_clusters);
                        stack.push((Some(id), DirLoc::Clusters(dir_clusters), origin != Origin::Live));
                    }
                    None => walk.note(
                        "",
                        if origin == Origin::Live {
                            "folder not opened: bad or already seen first cluster"
                        } else {
                            "deleted folder not opened: its start is gone or taken"
                        },
                        || format!("{:?} in {}", item.name, folder()),
                    ),
                }
            }
        }
        walk.log(log::Level::Info);

        if opts.orphan_scan {
            let lost = self.orphan_scan(&mut listing, &seen, open, &mut place, progress);
            seen.extend(lost);
        }
        self.place_assumed(&mut listing, &place, &seen);
        self.resolve_overlaps(&mut listing, &seen);
        listing
    }

    /// Give each cluster one rightful owner, and downgrade entries that
    /// lost theirs.
    ///
    /// The FAT only knows today's allocations. After a quick format it's
    /// empty, so it can't show that a photo deleted *before* the format was
    /// later overwritten by another one. The entries themselves can. A
    /// record still marked in use (live, or live when its folder was lost)
    /// owns its clusters. Among deleted records, the more recently modified
    /// one wins.
    ///
    /// Clusters that hold a folder found by the walk or the lost-folder scan
    /// count as taken too: a deleted folder's entries can sit where an
    /// older deleted file's data was.
    ///
    /// A file whose start couldn't be pinned down is at best "damaged": its
    /// data may be someone else's.
    ///
    /// A run assumed contiguous ends, as far as this file is concerned, where
    /// it reaches the start of another deleted file: a cluster that file's
    /// record names, and whose content begins the way that file's type
    /// does. The file was written around it (two deleted files whose pieces
    /// interleave), so those clusters and everything after them are not
    /// this file's to claim. They count as lost, and the other file keeps
    /// its start whichever of the two is newer.
    fn resolve_overlaps(&self, listing: &mut Listing, dir_clusters: &HashSet<u32>) {
        let boot = self.boot();
        let cs = boot.cluster_size();
        let clusters_of = |e: &foundling_core::Entry| -> Vec<u32> {
            e.extents
                .iter()
                .flat_map(|x| (x.offset..x.end()).step_by(cs as usize))
                .filter_map(|off| boot.cluster_at(off))
                .collect()
        };
        let deleted = |e: &foundling_core::Entry| e.evidence.contains(&Evidence::MarkedDeleted);
        let rank = |e: &foundling_core::Entry| (!deleted(e), e.modified);
        let assumed = |e: &foundling_core::Entry| e.evidence.contains(&Evidence::ContiguityAssumed);

        // Where deleted files are known to start, by their record and their content.
        let mut starts: HashMap<u32, usize> = HashMap::new();
        for (i, e) in listing.entries.iter().enumerate() {
            if e.is_dir()
                || !matches!(e.origin, Origin::Deleted | Origin::Orphaned)
                || !assumed(e)
                || e.evidence.iter().any(|v| matches!(v, Evidence::StartLocationUncertain { .. }))
            {
                continue;
            }
            let Some(c) = e.extents.first().and_then(|x| boot.cluster_at(x.offset)) else { continue };
            let ext = e.name.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
            if !self.in_use(c) && self.content_at(&ext, c) == Content::Fits {
                starts.entry(c).or_insert(i);
            }
        }
        let mut cut_runs = Tally::new(module_path!(), "FAT: assumed runs cut at another deleted file's start");
        // Each entry's clusters: the ones it can claim, and how many past
        // another deleted file's start it can't.
        let claims: Vec<(Vec<u32>, u64)> = listing
            .entries
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let mut clusters = clusters_of(e);
                let mut cut = 0u64;
                if !e.is_dir() && matches!(e.origin, Origin::Deleted | Origin::Orphaned) && assumed(e) {
                    let at = clusters.iter().skip(1).position(|c| starts.get(c).is_some_and(|&o| o != i));
                    if let Some(k) = at {
                        cut = (clusters.len() - (k + 1)) as u64;
                        clusters.truncate(k + 1);
                        cut_runs.note("", "run reaches another deleted file's start", || {
                            format!("{:?}: {cut} clusters from cluster {}", e.name, clusters_of(e)[k + 1])
                        });
                    }
                }
                (clusters, cut)
            })
            .collect();
        cut_runs.log(log::Level::Info);

        let mut owner: HashMap<u32, usize> = HashMap::new();
        for (i, e) in listing.entries.iter().enumerate() {
            if e.is_dir() || e.origin == Origin::Synthetic {
                continue;
            }
            for &c in &claims[i].0 {
                match owner.get(&c) {
                    Some(&o) if rank(&listing.entries[o]) >= rank(e) => {}
                    _ => {
                        owner.insert(c, i);
                    }
                }
            }
        }

        for i in 0..listing.entries.len() {
            let e = &listing.entries[i];
            if e.is_dir() || matches!(e.origin, Origin::Live | Origin::Synthetic) {
                continue;
            }
            let (clusters, cut) = &claims[i];
            let total = clusters.len() as u64 + cut;
            let mut in_use = *cut;
            let mut overlapped = 0u64;
            for &c in clusters {
                let lost_to_other = owner.get(&c).is_some_and(|&o| o != i);
                if lost_to_other {
                    overlapped += 1;
                }
                if lost_to_other || self.in_use(c) || dir_clusters.contains(&c) {
                    in_use += 1;
                }
            }
            let out_of_range = e.evidence.contains(&Evidence::DataOutOfRange);
            let uncertain = e.evidence.iter().any(|v| matches!(v, Evidence::StartLocationUncertain { .. }));
            let e = &mut listing.entries[i];
            e.evidence.retain(|ev| !matches!(ev, Evidence::ClustersInUse { .. } | Evidence::OverlapsNewerFile { .. }));
            if in_use > 0 {
                e.evidence.push(Evidence::ClustersInUse { in_use, total });
            }
            if overlapped > 0 {
                e.evidence.push(Evidence::OverlapsNewerFile { clusters: overlapped });
            }
            e.recoverability = match Recoverability::from_reuse(in_use, total) {
                Recoverability::NameOnly => Recoverability::NameOnly,
                // Data that runs off the end of the volume can't be whole,
                // and data that may start in the wrong place can't be vouched for.
                _ if out_of_range || uncertain => Recoverability::Damaged,
                r => r,
            };
        }
    }

    /// Find folders in free space that nothing links to any more, and
    /// rebuild their tree. Returns the clusters those folders occupy.
    ///
    /// `open` are deleted folders from the walk that hadn't ended where their
    /// clusters ran out: their later parts may be among what's found here.
    fn orphan_scan(
        &self,
        listing: &mut Listing,
        seen: &HashSet<u32>,
        open: Vec<OpenFolder>,
        place: &mut Placement,
        progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
    ) -> HashSet<u32> {
        let boot = self.boot();
        let fat32 = self.is_fat32();
        let cs = boot.cluster_size();
        let total = u64::from(boot.cluster_count);
        let per_chunk = (ORPHAN_SCAN_CHUNK / cs).max(1);
        let candidate = |c: u32| !seen.contains(&c) && !self.in_use(c);

        // 1. Folder heads (`.` pointing at themselves, then `..`) and
        //    clusters that could continue a folder.
        let mut heads: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
        let mut head_parent: HashMap<u32, u32> = HashMap::new();
        let mut more: HashMap<u32, Vec<u8>> = HashMap::new();
        let mut buf = vec![0u8; (per_chunk * cs) as usize];
        let mut c = 2u32;
        while u64::from(c) < total + 2 {
            let n = per_chunk.min(total + 2 - u64::from(c)) as u32;
            if progress(ScanProgress::OrphanScan { done_clusters: u64::from(c - 2), total_clusters: total }).is_break()
            {
                return HashSet::new();
            }
            let wanted: Vec<u32> = (c..c + n).filter(|&cl| candidate(cl)).collect();
            if !wanted.is_empty()
                && let Some(off) = boot.cluster_offset(c)
            {
                let chunk = &mut buf[..(u64::from(n) * cs) as usize];
                read_tolerant(&*self.src, off, chunk);
                for &cl in &wanted {
                    let i = (u64::from(cl - c) * cs) as usize;
                    let data = &chunk[i..i + cs as usize];
                    if let Some(p) = dir_head(data, cl, fat32) {
                        heads.insert(cl, data.to_vec());
                        head_parent.insert(cl, p);
                    } else if looks_like_dir_cluster(data) {
                        more.insert(cl, data.to_vec());
                    }
                }
            }
            c += n;
        }
        if heads.is_empty() && more.is_empty() {
            let _ = progress(ScanProgress::OrphanScan { done_clusters: total, total_clusters: total });
            return HashSet::new();
        }
        let zeros = vec![0u8; cs as usize];
        let data = |c: u32| -> &[u8] { heads.get(&c).or_else(|| more.get(&c)).map_or(&zeros[..], |d| &d[..]) };

        // 2. Each head plus the clusters right after it that continue it.
        let mut claimed: HashSet<u32> = HashSet::new();
        let mut parts: Vec<FolderParts> = Vec::new();
        for (&h, d) in &heads {
            let clusters =
                self.follow_free_dir_clusters(h, d, &candidate, &|c| more.contains_key(&c) && !claimed.contains(&c));
            let bytes: Vec<u8> = clusters.iter().flat_map(|&cl| data(cl).iter().copied()).collect();
            claimed.extend(&clusters);
            parts.push(FolderParts { clusters, bytes, joined: 0, owner: PartsOwner::Head(h) });
        }
        for o in open {
            let len = o.bytes.len();
            parts.push(FolderParts {
                clusters: o.clusters,
                bytes: o.bytes,
                joined: 0,
                owner: PartsOwner::Walk(o.id, len),
            });
        }

        // 3. The other entry clusters, in runs of neighbours. A run ends
        //    where a folder's end marker is.
        let mut rest: Vec<u32> = more.keys().copied().filter(|c| !claimed.contains(c)).collect();
        rest.sort_unstable();
        let mut runs: Vec<Vec<u32>> = Vec::new();
        for c in rest {
            match runs.last_mut() {
                Some(run) if run.last().is_some_and(|&l| l + 1 == c && !has_end_marker(data(l))) => run.push(c),
                _ => runs.push(vec![c]),
            }
        }

        // 4. Join runs back onto the folders they continue, where the
        //    evidence is strong (see `join_parts`).
        let joined = self.join_parts(&mut parts, &runs, &data);
        for (run, &j) in runs.iter().zip(&joined) {
            if j {
                claimed.extend(run);
            }
        }

        // 5. Every folder found here, by its first cluster. Later clusters
        //    of a folder that grew in steps, that nothing could tie back to
        //    their folder, become lost folders of their own.
        let mut folders: BTreeMap<u32, Found> = BTreeMap::new();
        let mut walk_parts: Vec<(EntryId, usize, FolderParts)> = Vec::new();
        for p in parts {
            match p.owner {
                PartsOwner::Head(h) => {
                    let items = parse_dir(&p.bytes, fat32).items;
                    folders.insert(h, Found { items, clusters: p.clusters, joined: p.joined, container: Some(h) });
                }
                PartsOwner::Walk(id, len) if p.joined > 0 => walk_parts.push((id, len, p)),
                PartsOwner::Walk(..) => {}
            }
        }
        for (run, &j) in runs.iter().zip(&joined) {
            if j {
                continue;
            }
            let bytes: Vec<u8> = run.iter().flat_map(|&cl| data(cl).iter().copied()).collect();
            let items = parse_dir(&bytes, fat32).items;
            if !items.is_empty() {
                claimed.extend(run);
                folders.insert(run[0], Found { items, clusters: run.clone(), joined: 0, container: None });
            }
        }

        // 6. Folder entries say which heads are their contents. Heads that
        //    no entry claims are the tops of lost trees.
        let link = |item: &DirItem, container: Option<u32>| self.child_folder(item, container, &folders, &head_parent);
        let mut child_heads: HashSet<u32> = HashSet::new();
        for f in folders.values() {
            child_heads.extend(f.items.iter().filter_map(|it| link(it, f.container)).map(|(c, _)| c));
        }
        let walk_items: Vec<Vec<DirItem>> = walk_parts
            .iter()
            .map(|(_, len, p)| parse_dir(&p.bytes, fat32).items.into_iter().filter(|it| it.offset >= *len).collect())
            .collect();
        for ((_, _, p), items) in walk_parts.iter().zip(&walk_items) {
            child_heads.extend(items.iter().filter_map(|it| link(it, p.clusters.first().copied())).map(|(c, _)| c));
        }
        let lost_roots: Vec<u32> = folders.keys().copied().filter(|h| !child_heads.contains(h)).collect();

        // 7. Emit entries: the new parts of deleted folders from the walk,
        //    then the lost trees from their roots down.
        let mut queue: Vec<(u32, EntryId, Origin)> = Vec::new();
        for ((id, _, p), items) in walk_parts.iter().zip(&walk_items) {
            if let Some(e) = listing.entries.get_mut(id.0 as usize) {
                e.evidence.push(Evidence::FolderPartsJoined { parts: p.joined });
            }
            let refs = place.refs.len();
            place.refs.push(self.dir_refs(&p.clusters, items));
            for item in items {
                let at = RecordAt::Clusters(&p.clusters);
                let child = self.push_item(listing, item, Some(*id), Origin::Deleted, &at, refs, place);
                self.queue_child(listing, &mut queue, child, link(item, p.clusters.first().copied()), Origin::Deleted);
            }
        }
        let mut top = None;
        for (n, &h) in lost_roots.iter().enumerate() {
            let t = *top.get_or_insert_with(|| listing.push(NewEntry::synthetic_dir(None, "Lost folders")));
            let id = listing.push(NewEntry::synthetic_dir(Some(t), format!("Folder {} (cluster {h})", n + 1)));
            queue.push((h, id, Origin::Orphaned));
        }
        let mut done: HashSet<u32> = HashSet::new();
        loop {
            while let Some((h, parent, origin)) = queue.pop() {
                if !done.insert(h) {
                    continue;
                }
                let Some(f) = folders.get(&h) else { continue };
                if f.joined > 0
                    && let Some(e) = listing.entries.get_mut(parent.0 as usize)
                {
                    e.evidence.push(Evidence::FolderPartsJoined { parts: f.joined });
                }
                let refs = place.refs.len();
                place.refs.push(self.dir_refs(&f.clusters, &f.items));
                let at = RecordAt::Clusters(&f.clusters);
                for item in &f.items {
                    let id = self.push_item(listing, item, Some(parent), origin, &at, refs, place);
                    self.queue_child(listing, &mut queue, id, link(item, f.container), origin);
                }
            }
            // Heads only reachable through a cycle: surface them as lost roots too.
            let Some(&h) = folders.keys().find(|h| !done.contains(h)) else { break };
            let t = *top.get_or_insert_with(|| listing.push(NewEntry::synthetic_dir(None, "Lost folders")));
            let id = listing.push(NewEntry::synthetic_dir(Some(t), format!("Folder (cluster {h})")));
            queue.push((h, id, Origin::Orphaned));
        }
        let _ = progress(ScanProgress::OrphanScan { done_clusters: total, total_clusters: total });
        claimed
    }

    /// Queue the folder a folder entry leads to, noting on the entry when
    /// its start had to be worked out again.
    fn queue_child(
        &self,
        listing: &mut Listing,
        queue: &mut Vec<(u32, EntryId, Origin)>,
        id: EntryId,
        link: Option<(u32, bool)>,
        origin: Origin,
    ) {
        let Some((head, restored)) = link else { return };
        if restored && let Some(e) = listing.entries.get_mut(id.0 as usize) {
            let candidates = self.start_candidates(head, 1).len() as u32;
            e.evidence.push(Evidence::StartLocationRestored { candidates });
        }
        queue.push((head, id, origin));
    }

    /// The folder found in free space that a folder entry leads to, and
    /// whether its start had to be worked out again (high 16 bits cleared).
    /// `container` is the first cluster of the folder holding the entry,
    /// when known: a subfolder's `..` must name it.
    fn child_folder(
        &self,
        item: &DirItem,
        container: Option<u32>,
        folders: &BTreeMap<u32, Found>,
        head_parent: &HashMap<u32, u32>,
    ) -> Option<(u32, bool)> {
        if !item.is_dir() {
            return None;
        }
        let fc = item.first_cluster;
        if !self.low_only(item) {
            return (fc != 0 && folders.contains_key(&fc)).then_some((fc, false));
        }
        let cands: Vec<u32> = self.start_candidates(fc, 1).into_iter().filter(|c| folders.contains_key(c)).collect();
        let fit: Vec<u32> = match container {
            Some(p) => cands.iter().copied().filter(|c| head_parent.get(c) == Some(&p)).collect(),
            None => cands,
        };
        match fit[..] {
            [c] => Some((c, c != fc)),
            _ => None,
        }
    }

    /// Join the later parts of folders that grew in steps back onto them.
    ///
    /// A folder gets a new cluster when it fills up, wherever free space is
    /// at that moment: usually just past the files written into it since.
    /// After a delete or a format nothing links the parts, so each part in
    /// `runs` (clusters of entries with no `.`/`..`) is joined to a folder
    /// in `parts` that hasn't ended only on strong evidence:
    ///
    /// - a long name that starts at the end of the folder and finishes at the
    ///   start of the part, with matching checksums (see
    ///   [`dir::long_name_spans`]), or
    /// - every cluster between the folder's end and the part is the data of
    ///   files listed in the folder or the part (or a subfolder's first
    ///   cluster), *and* the part's files were created no earlier than the
    ///   folder's.
    ///
    /// A join must also be the only one possible both ways: one part for the
    /// folder and one folder for the part. Anything less stays apart.
    /// Returns which runs were joined.
    fn join_parts<'d>(
        &self,
        parts: &mut [FolderParts],
        runs: &[Vec<u32>],
        data: &dyn Fn(u32) -> &'d [u8],
    ) -> Vec<bool> {
        let fat32 = self.is_fat32();
        let cs = self.boot().cluster_size() as usize;
        let mut used = vec![false; runs.len()];
        let infos: Vec<RunInfo> = runs
            .iter()
            .map(|r| {
                let bytes: Vec<u8> = r.iter().flat_map(|&cl| data(cl).iter().copied()).collect();
                let contents = parse_dir(&bytes, fat32);
                let min_created = contents.items.iter().filter_map(|i| i.created).min();
                let headless = contents.dot.is_none() && contents.dotdot.is_none() && !contents.items.is_empty();
                RunInfo { bytes, items: contents.items, min_created, headless }
            })
            .collect();
        for _ in 0..=runs.len() {
            let mut pairs: Vec<(usize, usize)> = Vec::new();
            for (t, p) in parts.iter().enumerate() {
                let Some(&last) = p.clusters.last() else { continue };
                if has_end_marker(&p.bytes) || p.bytes.len() < cs {
                    continue;
                }
                let items = parse_dir(&p.bytes, fat32).items;
                let tail = &p.bytes[p.bytes.len() - cs..];
                let max_created = items.iter().filter_map(|i| i.created).max();
                for (r, info) in infos.iter().enumerate() {
                    if !used[r] && info.headless && self.parts_join(&items, last, tail, max_created, &runs[r], info) {
                        pairs.push((t, r));
                    }
                }
            }
            let mut per_part: HashMap<usize, u32> = HashMap::new();
            let mut per_run: HashMap<usize, u32> = HashMap::new();
            for &(t, r) in &pairs {
                *per_part.entry(t).or_default() += 1;
                *per_run.entry(r).or_default() += 1;
            }
            let chosen: Vec<(usize, usize)> =
                pairs.into_iter().filter(|(t, r)| per_part[t] == 1 && per_run[r] == 1).collect();
            if chosen.is_empty() {
                break;
            }
            for (t, r) in chosen {
                parts[t].clusters.extend(&runs[r]);
                parts[t].bytes.extend_from_slice(&infos[r].bytes);
                parts[t].joined += 1;
                used[r] = true;
            }
        }
        used
    }

    /// Whether `run` continues a folder whose `items` end at cluster `last`
    /// (holding `tail`). See [`Self::join_parts`].
    fn parts_join(
        &self,
        items: &[DirItem],
        last: u32,
        tail: &[u8],
        max_created: Option<Timestamp>,
        run: &[u32],
        info: &RunInfo,
    ) -> bool {
        let cs = self.boot().cluster_size();
        let first_part = &info.bytes[..(cs as usize).min(info.bytes.len())];
        if dir::long_name_spans(tail, first_part, self.is_fat32()) {
            return true;
        }
        let start = run[0];
        if start <= last {
            return false;
        }
        match (max_created, info.min_created) {
            (Some(a), Some(b)) if b >= a => {}
            _ => return false,
        }
        let gap = last + 1..start;
        let mut ranges: Vec<(u32, u64)> = Vec::new();
        for it in items.iter().chain(&info.items) {
            let n = if it.is_dir() { 1 } else { u64::from(it.size).div_ceil(cs) };
            if n == 0 {
                continue;
            }
            let begin = if self.low_only(it) {
                // Only a start inside the gap could explain it.
                match self
                    .start_candidates(it.first_cluster, 1)
                    .into_iter()
                    .filter(|c| gap.contains(c))
                    .collect::<Vec<_>>()[..]
                {
                    [c] => c,
                    _ => continue,
                }
            } else {
                it.first_cluster
            };
            let end = u64::from(begin) + n;
            if begin < gap.end && end > u64::from(gap.start) {
                ranges.push((begin, end));
            }
        }
        ranges.sort_unstable();
        let mut at = u64::from(gap.start);
        for (b, e) in ranges {
            if u64::from(b) > at {
                return false;
            }
            at = at.max(e);
        }
        at >= u64::from(gap.end)
    }
}

/// What's at a possible start of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Content {
    /// Starts the way the file's type does.
    Fits,
    /// The type is known, and this isn't how it starts.
    DoesNotFit,
    /// Zeros: never written.
    Blank,
    /// The extension says nothing about the content.
    Unknown,
}

/// Clusters checked for being free when scoring a possible start.
const MAX_RUN_CHECK: u64 = 1 << 16;

/// A record whose data must be placed by assumption once every live file is
/// known.
struct Pending {
    id: EntryId,
    first: u32,
    size: u64,
    /// Only the low 16 bits of `first` may be right (see `FatVolume::low_only`).
    low_only: bool,
    /// The extension, lowercased, for checking content.
    ext: String,
    /// Index into [`Placement::refs`].
    refs: usize,
}

/// What [`FatVolume::place_assumed`] works from.
#[derive(Default)]
struct Placement {
    pending: Vec<Pending>,
    /// Per folder: its clusters and the starts of its files that are known
    /// whole (see `FatVolume::dir_refs`).
    refs: Vec<Vec<u32>>,
    /// Where files not in doubt start: no other file starts there.
    trusted_starts: HashSet<u32>,
    /// Some deleted entry's first cluster has high bits that aren't 0, so
    /// whatever deleted things on this volume kept them.
    keeps_high_word: bool,
}

/// Where a directory's entries sit on the volume, to give each entry's
/// offset.
enum RecordAt<'a> {
    Fixed(Option<u64>),
    Clusters(&'a [u32]),
}

/// A deleted folder from the walk that hadn't ended where its clusters ran
/// out.
struct OpenFolder {
    id: EntryId,
    clusters: Vec<u32>,
    bytes: Vec<u8>,
}

/// Who a folder's parts belong to.
enum PartsOwner {
    /// A folder head found in free space, by its cluster.
    Head(u32),
    /// A deleted folder from the walk, and how many of its bytes the walk
    /// already listed.
    Walk(EntryId, usize),
}

/// A folder's clusters so far, and how many later parts were joined on.
struct FolderParts {
    clusters: Vec<u32>,
    bytes: Vec<u8>,
    joined: u32,
    owner: PartsOwner,
}

/// A run of entry clusters with no folder to go with yet.
struct RunInfo {
    bytes: Vec<u8>,
    items: Vec<DirItem>,
    min_created: Option<Timestamp>,
    /// No `.`/`..`, and at least one entry.
    headless: bool,
}

/// A folder found in free space.
struct Found {
    items: Vec<DirItem>,
    clusters: Vec<u32>,
    joined: u32,
    /// The first cluster that the `..` of its subfolders names, when known.
    container: Option<u32>,
}

/// Quick check: does a FAT boot sector (main or FAT32 backup) start at `offset`?
pub fn probe(src: &dyn BlockSource, offset: u64) -> Option<BootRegion> {
    read_boot_region(src, offset).ok()
}
