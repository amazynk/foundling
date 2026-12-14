//! Earlier versions of files from the copies Windows keeps of an NTFS
//! volume (Volume Shadow Copies: System Restore, Windows Backup, "Previous
//! Versions").
//!
//! Each copy is read as a volume of its own ([`foundling_vss::Shadows`]),
//! and its MFT is listed the way the live volume's is (no free-space scan:
//! that one is the live volume's job). A file from a copy is offered when
//! the live volume doesn't already give it back as it was:
//!
//! - its MFT record (number and the sequence number it had while it
//!   existed) isn't in the live listing: deleted and the record reused, or
//!   a new file saved in its place;
//! - or it is, but with other contents: changed since, or deleted and
//!   overwritten since. "The same contents" means the same size and the
//!   same bytes on the volume, or, for files up to [`COMPARE_BYTES`], the
//!   same bytes read back (a small file kept inside its MFT record moves
//!   with the record).
//!
//! A version found in several copies is offered once, from the newest.
//! Its extents are translated to the live volume (the blocks Windows saved
//! and those unchanged since), so previews and restores read it like any
//! other file. Entries go under "Earlier versions/<date and time>/…", with
//! [`Evidence::ShadowCopy`].
//!
//! Only the newest [`MAX_SNAPSHOTS`] copies are read: each costs a read of
//! the whole MFT, and older copies mostly repeat newer ones.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::SharedSource;
use foundling_core::{
    Entry, EntryId, Evidence, Extent, Listing, NewEntry, Origin, Recoverability, Timestamp, push_extent, read_at,
};
use foundling_ntfs::{NtfsVolume, RecordId, ScanResult};
use foundling_vss::{Shadows, Target};

/// Copies read at most, newest first.
pub const MAX_SNAPSHOTS: usize = 8;
/// Files up to this size whose bytes on the volume differ are compared by
/// content.
pub const COMPARE_BYTES: u64 = 1 << 20;
/// The folder earlier versions go in.
pub const FOLDER: &str = "Earlier versions";

/// Files Windows rewrites all the time, of no use from an earlier copy.
fn skipped(path: &[&str]) -> bool {
    match path {
        [first, ..] if first.eq_ignore_ascii_case("System Volume Information") => true,
        [name] => ["pagefile.sys", "hiberfil.sys", "swapfile.sys"].iter().any(|n| name.eq_ignore_ascii_case(n)),
        _ => false,
    }
}

fn hash_of(extents: &[Extent]) -> u64 {
    let mut h = DefaultHasher::new();
    extents.hash(&mut h);
    h.finish()
}

/// The folder name for a copy made at `t`: "2026-11-03 14.02.11" (no
/// colons, which Windows doesn't allow in names).
fn folder_name(t: Option<Timestamp>, i: usize) -> String {
    match t {
        Some(t) => format!("{:04}-{:02}-{:02} {:02}.{:02}.{:02}", t.year, t.month, t.day, t.hour, t.minute, t.second),
        None => format!("Copy {}", i + 1),
    }
}

/// An entry's data, translated from a copy to the live volume.
struct Translated {
    extents: Vec<Extent>,
    /// Live byte ranges Windows didn't protect for this file (not in use,
    /// or not saved for a file already deleted in the copy): they may have
    /// been reused since.
    unprotected: Vec<Extent>,
    /// Bytes past the end of the volume (a damaged record).
    short: bool,
}

fn translate(shadows: &Shadows, snap: usize, e: &Entry, deleted_in_copy: bool) -> Translated {
    let mut t = Translated { extents: Vec::new(), unprotected: Vec::new(), short: false };
    for x in &e.extents {
        let pieces = shadows.pieces(snap, x.offset, x.len);
        let got: u64 = pieces.iter().map(|p| p.len).sum();
        t.short |= got < x.len;
        for p in pieces {
            let ext = Extent { offset: p.target.offset(), len: p.len };
            push_extent(&mut t.extents, ext);
            let exposed = match p.target {
                Target::Copied(_) => false,
                Target::NotInUse(_) => true,
                Target::Unchanged(_) => deleted_in_copy,
            };
            if exposed {
                push_extent(&mut t.unprotected, ext);
            }
        }
    }
    t
}

/// Clusters of `ranges` the live volume's bitmap marks in use.
fn reused_clusters(vol: &NtfsVolume, ranges: &[Extent]) -> u64 {
    let cs = vol.boot().cluster_size().max(1);
    ranges.iter().filter_map(|r| vol.allocated_in(r.offset / cs..r.end().div_ceil(cs))).sum()
}

fn total_clusters(vol: &NtfsVolume, extents: &[Extent]) -> u64 {
    let cs = vol.boot().cluster_size().max(1);
    extents.iter().map(|r| r.end().div_ceil(cs) - r.offset / cs).sum()
}

/// Whether two entries read back the same bytes.
fn same_bytes(src: &SharedSource, a: &Entry, b: &Entry) -> bool {
    if a.size != b.size || a.size > COMPARE_BYTES {
        return false;
    }
    let n = a.size as usize;
    let (mut x, mut y) = (vec![0u8; n], vec![0u8; n]);
    read_at(&**src, a, 0, &mut x).is_empty() && read_at(&**src, b, 0, &mut y).is_empty() && x == y
}

/// The live listing's files, by MFT record and life.
struct LiveIndex<'a> {
    listing: &'a Listing,
    by_record: HashMap<(u64, u16), Vec<EntryId>>,
}

impl<'a> LiveIndex<'a> {
    fn new(res: &'a ScanResult) -> Self {
        let mut by_record: HashMap<(u64, u16), Vec<EntryId>> = HashMap::new();
        for (id, r) in &res.records {
            if res.listing.get(*id).is_some_and(|e| !e.is_dir()) {
                by_record.entry((r.number, r.life())).or_default().push(*id);
            }
        }
        Self { listing: &res.listing, by_record }
    }

    /// Whether the live listing already has this version of the file.
    fn has(&self, src: &SharedSource, r: RecordId, candidate: &Entry) -> bool {
        let Some(ids) = self.by_record.get(&(r.number, r.life())) else { return false };
        ids.iter()
            .filter_map(|id| self.listing.get(*id))
            .any(|l| l.size == candidate.size && (l.extents == candidate.extents || same_bytes(src, l, candidate)))
    }
}

/// Folders made under "Earlier versions", by parent and name.
struct Folders {
    made: HashMap<(Option<EntryId>, String), EntryId>,
}

impl Folders {
    fn get(&mut self, listing: &mut Listing, parent: Option<EntryId>, name: &str) -> EntryId {
        *self
            .made
            .entry((parent, name.to_string()))
            .or_insert_with(|| listing.push(NewEntry::synthetic_dir(parent, name)))
    }
}

/// The live volume's listing, with the earlier versions its shadow copies
/// hold added. Without copies (or with a damaged catalog), the live
/// listing as it is.
pub(crate) fn with_earlier_versions(
    vol: &NtfsVolume,
    live: ScanResult,
    progress: &mut dyn FnMut(foundling_ntfs::ScanProgress) -> ControlFlow<()>,
) -> Listing {
    let src = vol.source().clone();
    let shadows = match Shadows::open(src.clone(), MAX_SNAPSHOTS) {
        Ok(Some(s)) => Arc::new(s),
        Ok(None) => return live.listing,
        Err(e) => {
            log::info!("NTFS: the earlier copies Windows kept can't be read ({e}); the drive is read as it is");
            return live.listing;
        }
    };
    let n = shadows.snapshots().len();
    log::info!(
        "NTFS: Windows kept {} earlier copies of this volume (shadow copies); reading the newest {n}",
        n + shadows.skipped()
    );
    // Built apart and appended at the end, so the live listing isn't copied.
    let mut out = Listing::default();
    let index = LiveIndex::new(&live);
    let mut seen: HashSet<(u64, u16, u64, u64)> = HashSet::new();
    let mut folders = Folders { made: HashMap::new() };
    let mut top: Option<EntryId> = None;
    let mut names: HashSet<String> = HashSet::new();

    for snap in (0..n).rev() {
        let info = &shadows.snapshots()[snap];
        let taken = foundling_ntfs::time::decode(info.created);
        let view: SharedSource = Arc::new(shadows.view(snap));
        let copy = match NtfsVolume::open(view) {
            Ok(v) => v,
            Err(e) => {
                log::info!("NTFS: earlier copy {}: no NTFS volume in it ({e})", snap + 1);
                continue;
            }
        };
        let mut stopped = false;
        let res = copy.scan_detailed(foundling_ntfs::ScanOptions { orphan_scan: false }, &mut |p| {
            let f = progress(p);
            stopped |= f.is_break();
            f
        });
        if stopped {
            break;
        }
        let records: HashMap<EntryId, RecordId> = res.records.iter().copied().collect();
        let mut snap_dir: Option<EntryId> = None;
        let (mut offered, mut same, mut skipped_files) = (0u64, 0u64, 0u64);
        for e in &res.listing.entries {
            if e.is_dir() || e.recoverability == Recoverability::NameOnly {
                continue;
            }
            let Some(&r) = records.get(&e.id) else { continue };
            let path = res.listing.path(e.id);
            if skipped(&path) {
                skipped_files += 1;
                continue;
            }
            let deleted_in_copy = e.origin != Origin::Live;
            let t = translate(&shadows, snap, e, deleted_in_copy);
            let mut cand = e.clone();
            cand.extents = t.extents;
            cand.record_offset = e.record_offset.and_then(|o| shadows.locate(snap, o)).map(|p| p.target.offset());
            if !seen.insert((r.number, r.life(), cand.size, hash_of(&cand.extents))) || index.has(&src, r, &cand) {
                same += 1;
                continue;
            }
            offered += 1;
            log::debug!("NTFS: earlier copy {}: {} differs from the drive", snap + 1, path.join("/"));

            // Where it goes: Earlier versions/<when>/<its folders>.
            let top = *top.get_or_insert_with(|| out.push(NewEntry::synthetic_dir(None, FOLDER)));
            let dir = *snap_dir.get_or_insert_with(|| {
                let base = folder_name(taken, snap);
                let mut name = base.clone();
                let mut k = 2;
                while !names.insert(name.clone()) {
                    name = format!("{base} ({k})");
                    k += 1;
                }
                folders.get(&mut out, Some(top), &name)
            });
            let mut parent = dir;
            for part in &path[..path.len().saturating_sub(1)] {
                parent = folders.get(&mut out, Some(parent), part);
            }

            let mut evidence = cand.evidence.clone();
            let mut recoverability = cand.recoverability;
            let reused = reused_clusters(vol, &t.unprotected);
            if reused > 0 {
                let total = total_clusters(vol, &cand.extents);
                let before = evidence.iter().find_map(|v| match v {
                    Evidence::ClustersInUse { in_use, .. } => Some(*in_use),
                    _ => None,
                });
                evidence.retain(|v| !matches!(v, Evidence::ClustersInUse { .. }));
                let in_use = before.unwrap_or(0).saturating_add(reused).min(total);
                evidence.push(Evidence::ClustersInUse { in_use, total });
                if recoverability != Recoverability::Damaged {
                    recoverability = Recoverability::from_reuse(in_use, total);
                }
            }
            if t.short {
                evidence.push(Evidence::DataOutOfRange);
                if recoverability == Recoverability::Full {
                    recoverability = Recoverability::Damaged;
                }
            }
            if recoverability == Recoverability::NameOnly {
                continue; // nothing of it is left
            }
            evidence.push(Evidence::ShadowCopy { taken });
            out.push(NewEntry {
                parent: Some(parent),
                name: cand.name.clone(),
                kind: cand.kind,
                origin: Origin::Deleted,
                size: cand.size,
                extents: cand.extents,
                created: cand.created,
                modified: cand.modified,
                accessed: cand.accessed,
                recoverability,
                evidence,
                record_offset: cand.record_offset,
            });
        }
        log::info!(
            "NTFS: earlier copy {} ({}): {offered} files deleted or changed since, {same} the same as on the drive or \
             in a newer copy, {skipped_files} system files left out",
            snap + 1,
            taken.map_or_else(|| "date unknown".to_string(), |t| t.to_string())
        );
    }
    drop(index);
    let mut listing = live.listing;
    let base = listing.entries.len() as u32;
    for e in out.entries {
        listing.push(NewEntry {
            parent: e.parent.map(|p| EntryId(p.0 + base)),
            name: e.name,
            kind: e.kind,
            origin: e.origin,
            size: e.size,
            extents: e.extents,
            created: e.created,
            modified: e.modified,
            accessed: e.accessed,
            recoverability: e.recoverability,
            evidence: e.evidence,
            record_offset: e.record_offset,
        });
    }
    listing
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names_have_no_colons() {
        let t = foundling_ntfs::time::decode(foundling_testkit::ntfs::BASE_TIME);
        assert_eq!(folder_name(t, 0), "2024-06-01 12.00.00");
        assert_eq!(folder_name(None, 2), "Copy 3");
    }

    #[test]
    fn system_files_are_left_out() {
        assert!(skipped(&["System Volume Information", "x"]));
        assert!(skipped(&["pagefile.sys"]));
        assert!(!skipped(&["Users", "pagefile.sys"]));
        assert!(!skipped(&["report.docx"]));
    }
}
