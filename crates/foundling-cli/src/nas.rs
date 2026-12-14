//! Storage made of several disks (a NAS's Linux software RAID, LVM, a PC's
//! firmware RAID), put together read-only by `foundling_raid`, the way the
//! app's session does it.
//!
//! A scan of one member disk (a drive, or a disk image) finds the other
//! disks (the drives connected, or the images in the same folder) and
//! searches the storage they make together. A scan of a folder of disk
//! images puts together everything in it. Nothing is assembled or
//! activated through the system: no `mdadm`, `lvm` or `dmsetup`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use foundling_block::{BlockSource, FileSource, SharedSource};
use foundling_raid::{Disk, Problem, Set};

/// Storage to search instead of the disk named.
pub struct Storage {
    /// "NAS storage: RAID 5, 2 of 3 disks, 1 missing (still readable)".
    pub title: String,
    pub source: SharedSource,
    pub notes: Vec<String>,
    /// The other member drives (device paths, not the one named):
    /// protected, and never written to.
    pub devices: Vec<PathBuf>,
}

/// What putting the disks together gave.
#[derive(Default)]
pub struct Found {
    pub storage: Vec<Storage>,
    /// Why storage the disk belongs to can't be read (English).
    pub problems: Vec<String>,
}

/// Disk images in `folder`: plain files of at least 1 MiB, at most 64,
/// each opened as the disk inside it (VHD, VMDK, E01… as for any image).
pub fn image_disks(folder: &Path) -> Vec<(PathBuf, SharedSource)> {
    let Ok(rd) = std::fs::read_dir(folder) else { return Vec::new() };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && m.len() >= 1 << 20))
        .collect();
    files.sort();
    files.truncate(64);
    let mut out = Vec::new();
    for p in files {
        let src: Option<SharedSource> =
            match foundling_container::open(&p, &foundling_container::OpenOptions::default()) {
                Ok(Some(c)) => Some(c.source),
                Ok(None) => FileSource::open(&p).ok().map(|f| Arc::new(f) as SharedSource),
                Err(e) => {
                    log::debug!("storage: {} not opened: {e}", p.display());
                    None
                }
            };
        if let Some(s) = src {
            out.push((p, s));
        }
    }
    out
}

/// "NAS storage: RAID 5, 2 of 3 disks, 1 missing (still readable)", or the
/// volume group's name for LVM on plain disks.
pub fn describe(set: &Set) -> String {
    let (found, of, stale) = match &set.btrfs {
        Some(b) => (b.found, b.of, b.stale),
        None => set.disk_counts(),
    };
    let mut s = match (set.raid.is_empty(), set.level()) {
        _ if set.key.starts_with("xfs-") => {
            format!("Linux storage (XFS with its realtime device): {} disks", set.disks.len())
        }
        _ if set.btrfs.is_some() => {
            let level = set.btrfs.as_ref().and_then(|b| b.level).map(|l| format!(" ({l})")).unwrap_or_default();
            let mut s = format!("Linux storage (Btrfs{level}): {found} of {of} disks");
            if found < of {
                s.push_str(&format!(", {} missing", of - found));
            }
            s
        }
        (true, _) => match &set.lvm {
            Some(l) => format!("LVM storage \"{}\", {} disk(s)", l.vg, set.disks.len()),
            None => "storage".to_string(),
        },
        (false, Some(level)) => {
            let missing = of.saturating_sub(found);
            let what = if set.firmware.is_some() { "RAID storage" } else { "NAS storage" };
            let mut s = format!("{what}: {level}, {found} of {of} disks");
            if missing > 0 && set.source.is_some() {
                s.push_str(&format!(", {missing} missing (still readable)"));
            } else if missing > 0 {
                s.push_str(&format!(", {missing} missing"));
            }
            s
        }
        (false, None) => "NAS storage".to_string(),
    };
    if stale > 0 {
        s.push_str(&format!("; {stale} out-of-date disk(s) left out"));
    }
    if let Some(l) = &set.lvm
        && !l.skipped.is_empty()
    {
        let names: Vec<String> = l.skipped.iter().map(|(n, why)| format!("{n} ({why})")).collect();
        s.push_str(&format!("; volumes not read: {}", names.join(", ")));
    }
    s
}

fn problem(set: &Set) -> String {
    let p = set.problem.clone().unwrap_or(Problem::Damaged("unknown".into()));
    format!("{} can't be read: {p}", describe(set))
}

fn from_sets(sets: Vec<Set>, mine: impl Fn(&Set) -> bool, devices: &[Option<PathBuf>]) -> Found {
    let mut out = Found::default();
    for set in sets.into_iter().filter(|s| !s.swap && mine(s)) {
        let Some(src) = set.source.clone() else {
            out.problems.push(problem(&set));
            continue;
        };
        out.storage.push(Storage {
            title: describe(&set),
            source: src,
            notes: set.notes.clone(),
            devices: set.disks.iter().filter_map(|&i| devices.get(i).cloned().flatten()).collect(),
        });
    }
    out
}

/// Every set the disk images in `folder` make.
pub fn from_folder(folder: &Path) -> Found {
    let found = image_disks(folder);
    log::info!("storage: {} disk images in the folder", found.len());
    let disks: Vec<Disk> =
        found.iter().map(|(p, s)| Disk { name: p.display().to_string(), source: s.clone() }).collect();
    from_sets(foundling_engine::storage::assemble(&disks), |_| true, &[])
}

/// The storage `path` (a drive or a disk image, already opened as
/// `opened`) is one disk of, put together with the other disks. `None`
/// when it's an ordinary disk.
pub fn for_source(path: &Path, opened: &SharedSource) -> Option<Found> {
    let disk = Disk { name: "source".into(), source: opened.clone() };
    if !foundling_engine::storage::is_member(&disk) {
        return None;
    }
    let alone = foundling_engine::storage::assemble(&[disk]);
    if !alone.is_empty() && alone.iter().all(|s| s.swap) {
        return None;
    }
    if foundling_sys::is_device(path) {
        return Some(for_device(path));
    }
    let folder = path.parent().filter(|f| !f.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let found = image_disks(folder);
    let picked = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let me = found.iter().position(|(p, _)| std::fs::canonicalize(p).is_ok_and(|c| c == picked));
    let Some(me) = me else {
        // Not among the images found (too small, or too many): alone.
        return Some(from_sets(alone, |_| true, &[]));
    };
    let disks: Vec<Disk> =
        found.iter().map(|(p, s)| Disk { name: p.display().to_string(), source: s.clone() }).collect();
    Some(from_sets(foundling_engine::storage::assemble(&disks), |s| s.disks.contains(&me), &[]))
}

fn for_device(path: &Path) -> Found {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let devs = foundling_sys::list_devices().unwrap_or_default();
    let mut disks = Vec::new();
    let mut paths = Vec::new();
    let mut serials = Vec::new();
    let mut me = None;
    for d in devs {
        let Ok(mut f) = FileSource::open(&d.path) else {
            log::debug!("storage: can't open {}", d.path.display());
            continue;
        };
        if f.len() == 0 && d.size_bytes > 0 {
            f = f.with_len(d.size_bytes);
        }
        let mine = d.path == canon || d.partitions.iter().any(|p| p.path == canon);
        if mine {
            me = Some(disks.len());
        }
        disks.push(Disk { name: d.name.clone(), source: Arc::new(f) });
        paths.push((!mine).then(|| d.path.clone()));
        serials.push(d.serial.clone());
    }
    let Some(me) = me else { return Found::default() };
    from_sets(foundling_engine::storage::assemble_with_serials(&disks, &serials), |s| s.disks.contains(&me), &paths)
}
