use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::ControlFlow;

use foundling_block::{BlockSource, SharedSource, read_tolerant};
use foundling_core::{EntryId, EntryKind, Evidence, Extent, Listing, NewEntry, Origin, Recoverability, push_extent};

use crate::boot::{BootCopy, BootError, BootRegion, read_boot_region};
use crate::dir::{EntrySet, entry_sets, entry_sets_with, may_contain_entry_set, root_specials};
use crate::upcase::{Upcase, name_hash, table_checksum};
use foundling_block::diag::Tally;

/// Why a volume couldn't be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("no usable exFAT boot region: {0}")]
    Boot(#[from] BootError),
}

/// A summary of the volume for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub label: Option<String>,
    pub serial: u32,
    pub size_bytes: u64,
    pub cluster_size: u64,
    pub cluster_count: u32,
    pub boot_copy: BootCopy,
    pub boot_checksum_ok: bool,
    pub bitmap_readable: bool,
    pub upcase_from_volume: bool,
    /// Bytes that couldn't be read while loading metadata.
    pub unreadable_metadata_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOptions {
    /// Scan every free cluster for leftover directory entries. This is how
    /// folders from before a quick format are found. It reads the whole
    /// free space, so it's the slow part.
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

/// An opened exFAT volume. `src` must start at the volume's first byte.
#[derive(Debug)]
pub struct ExfatVolume {
    src: SharedSource,
    region: BootRegion,
    fat: Vec<u32>,
    bitmap: Option<Vec<u8>>,
    upcase: Upcase,
    upcase_from_volume: bool,
    label: Option<String>,
    unreadable_metadata_bytes: u64,
}

/// FAT values at or above this mark the end of a chain.
const FAT_EOC_MIN: u32 = 0xFFFF_FFF8;
/// The FAT is loaded whole. A larger FAT would mean a huge, very finely
/// clustered volume. Past this size the FAT is skipped and chains are
/// assumed contiguous.
const MAX_FAT_BYTES: u64 = 512 << 20;
const ORPHAN_SCAN_CHUNK: u64 = 4 << 20;

impl ExfatVolume {
    pub fn open(src: SharedSource) -> Result<Self, OpenError> {
        let region = read_boot_region(&*src, 0)?;
        let boot = &region.boot;
        let mut unreadable = 0u64;

        let fat_bytes = (u64::from(boot.cluster_count) + 2) * 4;
        let fat = if fat_bytes <= MAX_FAT_BYTES {
            let mut raw = vec![0u8; fat_bytes as usize];
            let rep = read_tolerant(&*src, boot.fat_byte_offset(), &mut raw);
            unreadable += rep.missing_bytes();
            raw.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
        } else {
            Vec::new()
        };

        let mut vol = Self {
            src,
            region,
            fat,
            bitmap: None,
            upcase: Upcase::fallback(),
            upcase_from_volume: false,
            label: None,
            unreadable_metadata_bytes: unreadable,
        };

        let root = vol.chain(vol.boot().first_cluster_of_root);
        let (root_bytes, missing) = vol.read_clusters(&root.clusters);
        vol.unreadable_metadata_bytes += missing;
        let specials = root_specials(&root_bytes);
        vol.label = specials.label;

        if let Some((first, len)) = specials.bitmap
            && vol.boot().is_valid_cluster(first)
            && len >= u64::from(vol.boot().cluster_count).div_ceil(8)
        {
            let bytes = u64::from(vol.boot().cluster_count).div_ceil(8);
            if let Some(off) = vol.boot().cluster_offset(first) {
                let mut bm = vec![0u8; bytes as usize];
                let rep = read_tolerant(&*vol.src, off, &mut bm);
                // A bitmap with holes would make overwritten clusters look free.
                if rep.is_complete() {
                    vol.bitmap = Some(bm);
                } else {
                    vol.unreadable_metadata_bytes += rep.missing_bytes();
                }
            }
        }

        if let Some((checksum, first, len)) = specials.upcase
            && len > 0
            && len <= 128 * 1024
        {
            let clusters = vol.contiguous_or_chain(first, len, false).0;
            let (mut bytes, missing) = vol.read_clusters(&clusters);
            bytes.truncate(len as usize);
            if missing == 0 && table_checksum(&bytes) == checksum {
                vol.upcase = Upcase::from_bytes(&bytes);
                vol.upcase_from_volume = true;
            }
        }
        Ok(vol)
    }

    pub fn boot(&self) -> &crate::BootSector {
        &self.region.boot
    }

    pub fn source(&self) -> &SharedSource {
        &self.src
    }

    pub fn info(&self) -> VolumeInfo {
        VolumeInfo {
            label: self.label.clone(),
            serial: self.boot().volume_serial,
            size_bytes: self.boot().volume_bytes(),
            cluster_size: self.boot().cluster_size(),
            cluster_count: self.boot().cluster_count,
            boot_copy: self.region.copy,
            boot_checksum_ok: self.region.checksum_ok,
            bitmap_readable: self.bitmap.is_some(),
            upcase_from_volume: self.upcase_from_volume,
            unreadable_metadata_bytes: self.unreadable_metadata_bytes,
        }
    }

    /// Whether cluster `c` is allocated in the current bitmap, or `None` if
    /// the bitmap is unavailable.
    pub fn is_allocated(&self, c: u32) -> Option<bool> {
        let bm = self.bitmap.as_ref()?;
        let i = (c.checked_sub(2)?) as usize;
        bm.get(i / 8).map(|b| b & (1 << (i % 8)) != 0)
    }

    fn fat_next(&self, c: u32) -> Option<u32> {
        self.fat.get(c as usize).copied()
    }

    /// Follow a FAT chain from `first`.
    fn chain(&self, first: u32) -> Chain {
        let boot = self.boot();
        let mut clusters = Vec::new();
        let mut seen = HashSet::new();
        let mut c = first;
        let limit = boot.cluster_count as usize;
        loop {
            if !boot.is_valid_cluster(c) || !seen.insert(c) || clusters.len() >= limit {
                return Chain { clusters, complete: false };
            }
            clusters.push(c);
            match self.fat_next(c) {
                Some(n) if n >= FAT_EOC_MIN => return Chain { clusters, complete: true },
                Some(n) => c = n,
                None => return Chain { clusters, complete: false },
            }
        }
    }

    /// The clusters holding `len` bytes starting at `first`, plus evidence
    /// about how sure we are.
    fn contiguous_or_chain(&self, first: u32, len: u64, no_fat_chain: bool) -> (Vec<u32>, Vec<Evidence>) {
        let boot = self.boot();
        let n = len.div_ceil(boot.cluster_size());
        if n == 0 {
            return (Vec::new(), Vec::new());
        }
        if !boot.is_valid_cluster(first) {
            return (Vec::new(), vec![Evidence::DataOutOfRange]);
        }
        let contiguous = |ev: Evidence| {
            let last = u64::from(first) + n - 1;
            let mut evidence = vec![ev];
            let end = if last > u64::from(boot.last_cluster()) {
                evidence.push(Evidence::DataOutOfRange);
                boot.last_cluster()
            } else {
                last as u32
            };
            ((first..=end).collect(), evidence)
        };
        if no_fat_chain {
            return contiguous(Evidence::ContiguousByFlag);
        }
        let chain = self.chain(first);
        if chain.complete && chain.clusters.len() as u64 == n {
            return (chain.clusters, vec![Evidence::ChainFollowed]);
        }
        // Zeroed or reused chain (normal after deletion): the best guess is
        // contiguous data, which is how most files are laid out.
        contiguous(Evidence::ContiguityAssumed)
    }

    /// Read whole clusters, tolerating bad sectors. Returns the bytes and the
    /// number of bytes that couldn't be read.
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

    /// Build the listing entry for an entry set.
    fn make_entry(
        &self,
        set: &EntrySet,
        parent: Option<EntryId>,
        origin: Origin,
        dir_offset: Option<u64>,
    ) -> (NewEntry, Vec<u32>) {
        let mut evidence =
            vec![if set.checksum_ok { Evidence::MetadataChecksumValid } else { Evidence::MetadataChecksumInvalid }];
        if self.upcase_from_volume || set.in_use {
            evidence.push(if name_hash(&self.upcase, &set.name_units) == set.stream.name_hash {
                Evidence::NameHashValid
            } else {
                Evidence::NameHashInvalid
            });
        }
        let (clusters, ev) =
            self.contiguous_or_chain(set.stream.first_cluster, set.stream.data_length, set.no_fat_chain());
        evidence.extend(ev);
        if set.stream.valid_data_length < set.stream.data_length {
            evidence.push(Evidence::ValidDataLength { valid: set.stream.valid_data_length });
        }
        if !set.in_use {
            evidence.push(Evidence::MarkedDeleted);
        }

        // Final verdicts for non-live entries come from `resolve_overlaps`,
        // once every entry is known.
        let recoverability = Recoverability::Full;

        let entry = NewEntry {
            parent,
            name: set.name.clone(),
            kind: if set.is_dir() { EntryKind::Directory } else { EntryKind::File },
            origin,
            size: if set.is_dir() { 0 } else { set.stream.data_length },
            extents: if set.is_dir() { Vec::new() } else { self.extents_for(&clusters) },
            created: set.created,
            modified: set.modified,
            accessed: set.accessed,
            recoverability,
            evidence,
            record_offset: dir_offset.map(|o| o + set.offset as u64),
        };
        (entry, clusters)
    }

    /// Scan the volume: the live tree with deleted entries, then optionally
    /// orphaned folders in free space.
    pub fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
        let mut listing = Listing::default();
        let mut seen_dir_clusters: HashSet<u32> = HashSet::new();

        let root = self.chain(self.boot().first_cluster_of_root);
        seen_dir_clusters.extend(&root.clusters);
        let mut stack: Vec<(Option<EntryId>, Vec<u32>, bool)> = vec![(None, root.clusters, false)];
        let mut dirs = 0u64;
        let walk =
            std::cell::RefCell::new(Tally::new(module_path!(), "exFAT folder walk: entry sets skipped or doubtful"));

        while let Some((parent, clusters, deleted_ctx)) = stack.pop() {
            dirs += 1;
            if progress(ScanProgress::WalkingTree { directories: dirs }).is_break() {
                walk.borrow().log(log::Level::Info);
                return listing;
            }
            let (bytes, missing) = self.read_clusters(&clusters);
            let first = clusters.first().copied().unwrap_or(0);
            if missing > 0 {
                walk.borrow_mut()
                    .note("", "folder partly unreadable", || format!("folder at cluster {first}: {missing} bytes"));
            }
            let dir_offset = clusters.first().and_then(|&c| self.boot().cluster_offset(c));
            // Record offsets are only meaningful when the directory is contiguous.
            let contiguous = clusters.windows(2).all(|w| w[1] == w[0] + 1);
            let sets = entry_sets_with(&bytes, |at, why| {
                walk.borrow_mut().note("", why, || format!("folder at cluster {first}, entry at +{at}"));
            });
            for set in sets {
                // Deleted sets that fail their checksum *and* name hash are
                // probably noise from reused slots, so drop them.
                if !set.in_use && !set.checksum_ok && name_hash(&self.upcase, &set.name_units) != set.stream.name_hash {
                    walk.borrow_mut().note("", "deleted set dropped: checksum and name hash both fail", || {
                        format!("folder at cluster {first}, entry at +{}", set.offset)
                    });
                    continue;
                }
                if set.in_use && !set.checksum_ok {
                    walk.borrow_mut().note("", "checksum failed (kept, marked doubtful)", || {
                        format!("{:?} in folder at cluster {first}", set.name)
                    });
                }
                let origin = if set.in_use && !deleted_ctx { Origin::Live } else { Origin::Deleted };
                let (entry, data_clusters) = self.make_entry(&set, parent, origin, dir_offset.filter(|_| contiguous));
                let is_dir = set.is_dir();
                let id = listing.push(entry);
                if is_dir && !data_clusters.is_empty() && !seen_dir_clusters.contains(&data_clusters[0]) {
                    seen_dir_clusters.extend(&data_clusters);
                    stack.push((Some(id), data_clusters, origin != Origin::Live));
                } else if is_dir {
                    walk.borrow_mut().note("", "folder not opened: no clusters, or already seen", || {
                        format!("{:?} in folder at cluster {first}", set.name)
                    });
                }
            }
        }
        walk.borrow().log(log::Level::Info);

        if opts.orphan_scan {
            self.orphan_scan(&mut listing, &seen_dir_clusters, progress);
        }
        self.resolve_overlaps(&mut listing);
        listing
    }

    /// Give each cluster one rightful owner, and downgrade entries that
    /// lost theirs.
    ///
    /// The current bitmap only knows today's allocations. After a quick
    /// format it's empty, so it can't show that a photo deleted *before*
    /// the format was later overwritten by another one. The entries
    /// themselves can. A record still marked in use (live, or live when
    /// its folder was lost) owns its clusters. Among deleted records, the
    /// more recently modified one wins.
    ///
    /// Deleted records modified at the same time (a camera's burst, or a
    /// clock that only counts seconds) are told apart by the FAT: Windows
    /// leaves a deleted file's chain in place, so a chain that still runs
    /// through the shared clusters is the one written there last. A record
    /// with no chain of its own ("contiguous" flag, or contiguity assumed)
    /// can't say that, so it gives way.
    fn resolve_overlaps(&self, listing: &mut Listing) {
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
        // Rank: in-use records beat deleted ones; then newer beats older;
        // then a surviving chain beats none.
        let rank = |e: &foundling_core::Entry| (!deleted(e), e.modified, e.evidence.contains(&Evidence::ChainFollowed));

        let mut ties = Tally::new(module_path!(), "exFAT: clusters two deleted files claim, settled by the FAT chain");
        let mut owner: HashMap<u32, usize> = HashMap::new();
        for (i, e) in listing.entries.iter().enumerate() {
            if e.is_dir() || e.origin == Origin::Synthetic {
                continue;
            }
            for c in clusters_of(e) {
                let Some(&o) = owner.get(&c) else {
                    owner.insert(c, i);
                    continue;
                };
                let (mine, theirs) = (rank(e), rank(&listing.entries[o]));
                if mine.0 == theirs.0 && mine.1 == theirs.1 && mine.2 != theirs.2 {
                    ties.note("", "same time: the record whose chain survives wins", || {
                        let (w, l) = if mine > theirs { (e, &listing.entries[o]) } else { (&listing.entries[o], e) };
                        format!("{:?} over {:?} at cluster {c}", w.name, l.name)
                    });
                }
                if mine > theirs {
                    owner.insert(c, i);
                }
            }
        }
        ties.log(log::Level::Info);

        for i in 0..listing.entries.len() {
            let e = &listing.entries[i];
            if e.is_dir() || matches!(e.origin, Origin::Live | Origin::Synthetic) {
                continue;
            }
            let clusters = clusters_of(e);
            let total = clusters.len() as u64;
            let mut in_use = 0u64;
            let mut overlapped = 0u64;
            for &c in &clusters {
                let lost_to_other = owner.get(&c).is_some_and(|&o| o != i);
                if lost_to_other {
                    overlapped += 1;
                }
                if lost_to_other || self.is_allocated(c) == Some(true) {
                    in_use += 1;
                }
            }
            let checksum_ok = e.evidence.contains(&Evidence::MetadataChecksumValid);
            let e = &mut listing.entries[i];
            e.evidence.retain(|ev| !matches!(ev, Evidence::ClustersInUse { .. } | Evidence::OverlapsNewerFile { .. }));
            if in_use > 0 {
                e.evidence.push(Evidence::ClustersInUse { in_use, total });
            }
            if overlapped > 0 {
                e.evidence.push(Evidence::OverlapsNewerFile { clusters: overlapped });
            }
            let r = Recoverability::from_reuse(in_use, total);
            e.recoverability = match r {
                // A record failing its checksum has been partly overwritten
                // itself, so its pointers can't be fully trusted.
                Recoverability::Full if !checksum_ok => Recoverability::Partial { intact_percent: 50 },
                other => other,
            };
        }
    }

    /// Find directory clusters that nothing links to any more, and rebuild
    /// their tree.
    fn orphan_scan(
        &self,
        listing: &mut Listing,
        seen: &HashSet<u32>,
        progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
    ) {
        let boot = self.boot();
        let cs = boot.cluster_size();
        let total = u64::from(boot.cluster_count);
        let per_chunk = (ORPHAN_SCAN_CHUNK / cs).max(1);

        // 1. Find candidate clusters: free, not reached by the tree walk, and
        //    holding at least one entry set whose checksum is valid.
        let mut found: BTreeMap<u32, Vec<EntrySet>> = BTreeMap::new();
        let mut buf = vec![0u8; (per_chunk * cs) as usize];
        let mut c = 2u32;
        while u64::from(c) < total + 2 {
            let n = per_chunk.min(total + 2 - u64::from(c)) as u32;
            if progress(ScanProgress::OrphanScan { done_clusters: u64::from(c - 2), total_clusters: total }).is_break()
            {
                return;
            }
            // Read the whole run of candidate clusters in one go.
            let wanted: Vec<u32> =
                (c..c + n).filter(|cl| !seen.contains(cl) && self.is_allocated(*cl) != Some(true)).collect();
            if !wanted.is_empty()
                && let Some(off) = boot.cluster_offset(c)
            {
                let chunk = &mut buf[..(u64::from(n) * cs) as usize];
                read_tolerant(&*self.src, off, chunk);
                for &cl in &wanted {
                    let i = (u64::from(cl - c) * cs) as usize;
                    let data = &chunk[i..i + cs as usize];
                    if !may_contain_entry_set(data) {
                        continue;
                    }
                    let sets: Vec<EntrySet> = entry_sets(data).filter(|s| s.checksum_ok).collect();
                    if !sets.is_empty() {
                        found.insert(cl, sets);
                    }
                }
            }
            c += n;
        }
        if found.is_empty() {
            return;
        }

        // 2. Group clusters into directories. A directory entry found in an
        //    orphan cluster says which clusters its own folder occupies.
        let mut group_of_cluster: HashMap<u32, usize> = HashMap::new();
        let mut groups: Vec<Vec<u32>> = Vec::new();
        let mut group_of_set: HashMap<(u32, usize), usize> = HashMap::new();
        for (&cl, sets) in &found {
            for set in sets.iter().filter(|s| s.is_dir()) {
                let (clusters, _) =
                    self.contiguous_or_chain(set.stream.first_cluster, set.stream.data_length, set.no_fat_chain());
                let members: Vec<u32> = clusters
                    .into_iter()
                    .filter(|m| *m != cl && found.contains_key(m) && !group_of_cluster.contains_key(m))
                    .collect();
                if members.is_empty() {
                    continue;
                }
                let g = groups.len();
                for &m in &members {
                    group_of_cluster.insert(m, g);
                }
                groups.push(members);
                group_of_set.insert((cl, set.offset), g);
            }
        }
        // Clusters no entry claims are the tops of lost trees. A run of them
        // is most likely one multi-cluster folder.
        let mut lost_roots: Vec<usize> = Vec::new();
        for &cl in found.keys() {
            if group_of_cluster.contains_key(&cl) {
                continue;
            }
            let g = match group_of_cluster.get(&(cl.wrapping_sub(1))) {
                Some(&g) if lost_roots.contains(&g) => g,
                _ => {
                    let g = groups.len();
                    groups.push(Vec::new());
                    lost_roots.push(g);
                    g
                }
            };
            groups[g].push(cl);
            group_of_cluster.insert(cl, g);
        }

        // 3. Emit entries, starting from the lost roots and walking down.
        let top = listing.push(NewEntry::synthetic_dir(None, "Lost folders"));
        let mut done: HashSet<usize> = HashSet::new();
        let mut queue: Vec<(usize, EntryId)> = Vec::new();
        for (n, &g) in lost_roots.iter().enumerate() {
            let first = groups[g].first().copied().unwrap_or(0);
            let id = listing.push(NewEntry::synthetic_dir(Some(top), format!("Folder {} (cluster {first})", n + 1)));
            queue.push((g, id));
        }
        loop {
            while let Some((g, parent)) = queue.pop() {
                if !done.insert(g) {
                    continue;
                }
                for &cl in &groups[g] {
                    let dir_offset = boot.cluster_offset(cl);
                    for set in found.get(&cl).into_iter().flatten() {
                        let (entry, _) = self.make_entry(set, Some(parent), Origin::Orphaned, dir_offset);
                        let id = listing.push(entry);
                        if let Some(&child) = group_of_set.get(&(cl, set.offset)) {
                            queue.push((child, id));
                        }
                    }
                }
            }
            // Groups only reachable through a cycle: surface them as lost roots too.
            let Some(g) = (0..groups.len()).find(|g| !done.contains(g)) else {
                break;
            };
            let first = groups[g].first().copied().unwrap_or(0);
            let id = listing.push(NewEntry::synthetic_dir(Some(top), format!("Folder (cluster {first})")));
            queue.push((g, id));
        }
        let _ = progress(ScanProgress::OrphanScan { done_clusters: total, total_clusters: total });
    }
}

#[derive(Debug)]
struct Chain {
    clusters: Vec<u32>,
    complete: bool,
}

/// Quick check: does an exFAT boot region (main or backup) start at `offset`?
pub fn probe(src: &dyn BlockSource, offset: u64) -> Option<BootRegion> {
    read_boot_region(src, offset).ok()
}
