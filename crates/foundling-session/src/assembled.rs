//! Storage made of several disks: a NAS's Linux software RAID (md, with or
//! without LVM on it), LVM volume groups, Btrfs file systems spread over
//! several disks, a PC's firmware RAID and XFS with its realtime device on
//! another disk, put together read-only by `foundling_engine::storage` and
//! offered as drives of their own.
//!
//! Such a drive's id isn't a path but `foundling-assembled:<key>` (from the
//! drives connected) or `foundling-assembled:<key>@<folder>` (from disk
//! images in a folder). Opening one finds the disks again and puts them
//! together again, so the privileged helper, which never saw the window's
//! list, can open it from the id alone.
//!
//! Foundling reads the member disks itself and never asks the system to
//! assemble or activate anything. When the system already has the array
//! or volume group running, protecting each member disk (as for any drive)
//! closes whatever is open on top of it, so nothing writes through it
//! while the search runs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use foundling_api::{DriveGroup, DriveId, DriveInfo, DriveKind, Message, Storage};
use foundling_block::{BlockSource, FileSource, SharedSource};
use foundling_engine::{DiscoverOptions, discover};
use foundling_raid::{Disk, Problem, Set};
use foundling_sys::Device;

use crate::Caller;
use crate::control::lock;
use crate::drives;

pub const PREFIX: &str = "foundling-assembled:";

/// A parsed id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Id {
    pub key: String,
    /// Disk images in this folder; else the drives connected.
    pub folder: Option<PathBuf>,
}

/// The id, if `path` names assembled storage.
pub fn parse(path: &Path) -> Option<Id> {
    let rest = path.to_str()?.strip_prefix(PREFIX)?;
    let (key, folder) = match rest.split_once('@') {
        Some((k, f)) => (k, Some(PathBuf::from(f))),
        None => (rest, None),
    };
    (!key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then(|| Id { key: key.to_string(), folder })
}

pub fn is_assembled(path: &Path) -> bool {
    parse(path).is_some()
}

pub fn drive_id(key: &str, folder: Option<&Path>) -> DriveId {
    DriveId(PathBuf::from(match folder {
        Some(f) => format!("{PREFIX}{key}@{}", f.display()),
        None => format!("{PREFIX}{key}"),
    }))
}

/// The key a set is listed under: its md array (the same whether or not
/// Foundling could read the disks yet), else its first PV, else its own key.
fn public_key(set: &Set) -> String {
    let all = || std::iter::once(&set.key).chain(&set.aliases);
    all()
        .filter(|k| k.starts_with("md-"))
        .min()
        .or_else(|| all().filter(|k| k.starts_with("pv-")).min())
        .unwrap_or(&set.key)
        .clone()
}

/// Lowercase hex digits and letters only: how keys spell UUIDs.
fn plain(uuid: &str) -> String {
    uuid.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect()
}

fn group(set: &Set) -> DriveGroup {
    if let Some(b) = &set.btrfs {
        // The level only while everything is still there to read.
        let spare = match b.level {
            Some(foundling_raid::Level::Raid6) => 2,
            Some(foundling_raid::Level::Raid1 | foundling_raid::Level::Raid5 | foundling_raid::Level::Raid10) => 1,
            _ => 0,
        };
        let missing = b.of.saturating_sub(b.found);
        return DriveGroup::Assembled {
            storage: Storage::Btrfs,
            level: b.level.filter(|_| missing <= spare).map(foundling_raid::Level::number),
            found: b.found as u32,
            of: b.of as u32,
            stale: b.stale as u32,
        };
    }
    let (found, of, stale) = match &set.lvm {
        // An XFS data device and its realtime device: only put together
        // when both are here.
        _ if storage_of(set) == Storage::Xfs => (set.disks.len(), set.disks.len(), 0),
        Some(l) if set.raid.is_empty() => (set.disks.len(), set.disks.len() + l.missing_pvs, 0),
        _ => set.disk_counts(),
    };
    DriveGroup::Assembled {
        storage: storage_of(set),
        level: set.level().map(foundling_raid::Level::number),
        found: found as u32,
        of: of as u32,
        stale: stale as u32,
    }
}

fn storage_of(set: &Set) -> Storage {
    if set.btrfs.is_some() {
        Storage::Btrfs
    } else if set.key.starts_with("xfs-") {
        // foundling_engine::storage's XFS with its realtime device.
        Storage::Xfs
    } else if set.firmware.is_some() && set.lvm.is_none() {
        Storage::Raid
    } else if set.raid.is_empty() {
        Storage::Lvm
    } else {
        Storage::Nas
    }
}

/// The message for a set that can't be read.
pub fn problem_message(p: &Problem) -> Message {
    match p {
        Problem::TooFew { found, needed } => Message::StorageTooFew { found: *found as u32, needed: *needed as u32 },
        Problem::Unsupported(_) => Message::StorageUnsupported,
        Problem::Conflict(_) | Problem::Damaged(_) => Message::StorageDisagree,
    }
}

/// Labels and file system names found on a set (a quick look).
fn volumes_of(src: &SharedSource) -> (Vec<String>, Vec<String>) {
    let d = discover(src, DiscoverOptions { deep: false });
    let mut labels: Vec<String> = Vec::new();
    let mut fss: Vec<String> = Vec::new();
    for v in &d.volumes {
        let n = drives::fs_name(&v.fs.to_string()).unwrap_or_else(|| v.fs.to_string());
        if !fss.contains(&n) {
            fss.push(n);
        }
        if let Some(l) = v.label.as_ref().filter(|l| !l.trim().is_empty())
            && !labels.contains(l)
        {
            labels.push(l.clone());
        }
    }
    for l in &d.locked {
        let n = l.scheme.to_string();
        if !fss.contains(&n) {
            fss.push(n);
        }
    }
    (labels, fss)
}

/// What the drive list adds for storage made of several disks.
#[derive(Debug, Default)]
pub struct Listing {
    /// Entries for the storage itself.
    pub entries: Vec<DriveInfo>,
    /// Member disks (device path): which storage, and whether it's listed.
    pub members: BTreeMap<PathBuf, (Storage, bool)>,
    /// Each entry's member disks (by public key).
    pub disks: BTreeMap<String, Vec<PathBuf>>,
}

type Fingerprint = Vec<(PathBuf, Option<String>, u64)>;
type Cached = Option<(Fingerprint, Arc<Listing>)>;

/// Reading every disk's partition tables and superblocks takes a moment
/// and wakes sleeping NAS disks: done again only when the drives change.
static CACHE: LazyLock<Mutex<Cached>> = LazyLock::new(Mutex::default);

/// The storage made of several disks among `devs`.
pub fn listing(devs: &[Device]) -> Arc<Listing> {
    let fp: Fingerprint = devs.iter().map(|d| (d.path.clone(), d.serial.clone(), d.size_bytes)).collect();
    if let Some((old, l)) = lock(&CACHE).as_ref()
        && *old == fp
    {
        return l.clone();
    }
    let t = std::time::Instant::now();
    let l = Arc::new(compute(devs));
    log::info!(
        "storage made of several disks: {} entries, {} member disks, looked in {} ms",
        l.entries.len(),
        l.members.len(),
        t.elapsed().as_millis()
    );
    *lock(&CACHE) = Some((fp, l.clone()));
    l
}

fn compute(devs: &[Device]) -> Listing {
    let mut out = Listing::default();
    let mut opened: Vec<&Device> = Vec::new();
    let mut disks: Vec<Disk> = Vec::new();
    let mut denied = false;
    for d in devs {
        match drives::open_device(d) {
            Ok(f) => {
                opened.push(d);
                disks.push(Disk { name: d.name.clone(), source: Arc::new(f) });
            }
            Err(e) => {
                denied |= e.kind() == std::io::ErrorKind::PermissionDenied;
                log::debug!("storage check: can't open {:?}: {e}", d.path);
            }
        }
    }
    let serials: Vec<Option<String>> = opened.iter().map(|d| d.serial.clone()).collect();
    for set in foundling_engine::storage::assemble_with_serials(&disks, &serials) {
        if set.swap {
            log::info!("storage {}: only swap space; not listed", set.key);
            continue;
        }
        let members: Vec<&Device> = set.disks.iter().filter_map(|&i| opened.get(i).copied()).collect();
        let complete = set.source.is_some();
        for m in &members {
            out.members.entry(m.path.clone()).or_insert((storage_of(&set), complete));
        }
        let Some(src) = &set.source else {
            log::info!("storage {}: can't be read: {:?}", set.key, set.problem);
            continue;
        };
        let (labels, file_systems) = volumes_of(src);
        let key = public_key(&set);
        out.entries.push(DriveInfo {
            id: drive_id(&key, None),
            name: String::new(),
            kind: members.first().map_or(DriveKind::Unknown, |d| drives::drive_kind(d)),
            size: src.len(),
            labels,
            file_systems,
            system: members.iter().any(|d| drives::is_system(d)),
            in_use: members.iter().any(|d| foundling_sys::protect::usage(&d.path).in_use()),
            group: Some(group(&set)),
        });
        out.disks.insert(key, members.iter().map(|d| d.path.clone()).collect());
    }
    if denied {
        hints(devs, &mut out);
    }
    out
}

/// Without the rights to read the disks, what the system recognised on
/// them: md members by array, LVM physical volumes one by one.
fn hints(devs: &[Device], out: &mut Listing) {
    let mut by: BTreeMap<String, (bool, Vec<&Device>)> = BTreeMap::new();
    for h in foundling_sys::raid_hints() {
        let Some(d) = devs.iter().find(|d| d.name == h.disk) else { continue };
        let key = format!("{}-{}", if h.lvm { "pv" } else { "md" }, plain(&h.uuid));
        let e = by.entry(key).or_insert((h.lvm, Vec::new()));
        if !e.1.iter().any(|x| x.path == d.path) {
            e.1.push(d);
        }
    }
    for (key, (lvm, members)) in by {
        let id = drive_id(&key, None);
        if out.entries.iter().any(|e| e.id == id) || members.iter().any(|m| out.members.contains_key(&m.path)) {
            continue;
        }
        let storage = if lvm { Storage::Lvm } else { Storage::Nas };
        for m in &members {
            out.members.insert(m.path.clone(), (storage, true));
        }
        out.entries.push(DriveInfo {
            id,
            name: String::new(),
            kind: members.first().map_or(DriveKind::Unknown, |d| drives::drive_kind(d)),
            size: 0,
            labels: Vec::new(),
            file_systems: Vec::new(),
            system: members.iter().any(|d| drives::is_system(d)),
            in_use: members.iter().any(|d| d.is_mounted()),
            group: Some(DriveGroup::Assembled { storage, level: None, found: members.len() as u32, of: 0, stale: 0 }),
        });
        out.disks.insert(key, members.iter().map(|d| d.path.clone()).collect());
    }
}

/// The member disks of an entry among `devs` (to keep saves off them).
pub fn member_disks(id: &Path, devs: &[Device]) -> Vec<PathBuf> {
    let Some(id) = parse(id) else { return Vec::new() };
    listing(devs).disks.get(&id.key).cloned().unwrap_or_default()
}

/// Storage put together again from its id, ready to read.
#[derive(Debug)]
pub struct Resolved {
    pub source: SharedSource,
    /// The member drives (device paths); empty for disk images.
    pub devices: Vec<Device>,
    pub kind: DriveKind,
}

/// Find the disks again and put them together.
pub fn resolve(path: &Path, caller: &Caller) -> Result<Resolved, Message> {
    resolve_with(path, caller, None)
}

/// A drive opened as one disk of the storage, and how to read it
/// (`wrap` may put it behind a reconnecting source).
pub type Wrap<'a> = &'a dyn Fn(&Device, SharedSource) -> SharedSource;

/// [`resolve`], with each drive (not disk image) read through `wrap`.
pub fn resolve_with(path: &Path, caller: &Caller, wrap: Option<Wrap<'_>>) -> Result<Resolved, Message> {
    let id = parse(path).ok_or(Message::DriveGone)?;
    let mut devices: Vec<Device> = Vec::new();
    let mut disks: Vec<Disk> = Vec::new();
    match &id.folder {
        None => {
            let devs = foundling_sys::list_devices().unwrap_or_default();
            let mut denied = false;
            for d in devs {
                if caller.may_read(&d.path).is_err() {
                    continue;
                }
                match drives::open_device(&d) {
                    Ok(f) => {
                        disks.push(Disk { name: d.name.clone(), source: Arc::new(f) });
                        devices.push(d);
                    }
                    Err(e) => denied |= e.kind() == std::io::ErrorKind::PermissionDenied,
                }
            }
            if let Some(wrap) = wrap {
                // Put together first (reading every drive once), then read
                // the members through `wrap`: only those, so a drive that
                // isn't part of the storage isn't watched.
                let serials: Vec<Option<String>> = devices.iter().map(|d| d.serial.clone()).collect();
                let sets = foundling_engine::storage::assemble_with_serials(&disks, &serials);
                if let Some(set) = sets.iter().find(|s| s.answers_to(&id.key)) {
                    for &i in &set.disks {
                        if let (Some(d), Some(disk)) = (devices.get(i), disks.get_mut(i)) {
                            disk.source = wrap(d, disk.source.clone());
                        }
                    }
                }
            }
            if disks.is_empty() && denied {
                return Err(Message::NeedsAdminToRead);
            }
        }
        Some(folder) => {
            caller.may_read_dir(folder)?;
            for (p, s) in image_disks(folder, caller) {
                disks.push(Disk {
                    name: p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    source: s,
                });
            }
        }
    }
    let serials: Vec<Option<String>> = devices.iter().map(|d| d.serial.clone()).collect();
    let sets = foundling_engine::storage::assemble_with_serials(&disks, &serials);
    let Some(set) = sets.into_iter().find(|s| s.answers_to(&id.key)) else {
        log::warn!("storage {}: its disks aren't connected (any more)", id.key);
        return Err(Message::DriveGone);
    };
    let members: Vec<Device> = set.disks.iter().filter_map(|&i| devices.get(i).cloned()).collect();
    match set.source.clone() {
        Some(source) => {
            log::info!(
                "storage {}: put together from {} disks: {} bytes; {:?}; notes {:?}",
                id.key,
                set.disks.len(),
                source.len(),
                group(&set),
                set.notes
            );
            let kind = match (&id.folder, members.first()) {
                (Some(_), _) => DriveKind::Image,
                (None, Some(d)) => drives::drive_kind(d),
                (None, None) => DriveKind::Unknown,
            };
            Ok(Resolved { source, devices: members, kind })
        }
        None => {
            let p = set.problem.unwrap_or(Problem::Damaged("unknown".into()));
            log::warn!("storage {}: can't be read: {p}", id.key);
            Err(problem_message(&p))
        }
    }
}

/// Disk images in `folder` the caller may read: plain files of at least
/// 1 MiB, at most 64, each opened as the disk inside it.
fn image_disks(folder: &Path, caller: &Caller) -> Vec<(PathBuf, SharedSource)> {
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
        if caller.may_read(&p).is_err() {
            continue;
        }
        let check = |q: &Path| caller.may_read(q).map_err(|m| m.english());
        let opts = foundling_container::OpenOptions { check: Some(&check) };
        let src: Option<SharedSource> = match foundling_container::open(&p, &opts) {
            Ok(Some(c)) => Some(c.source),
            Ok(None) => FileSource::open(&p).ok().map(|f| Arc::new(f) as SharedSource),
            Err(_) => None,
        };
        if let Some(s) = src {
            out.push((p, s));
        }
    }
    out
}

/// A disk image the person opened that is one disk of a NAS or LVM set:
/// put it together with the other images in its folder. Returns entries
/// for the storage it belongs to (none when it's an ordinary image), or
/// why it can't be read.
pub fn for_image(path: &Path, opened: &SharedSource, caller: &Caller) -> Result<Vec<DriveInfo>, Message> {
    if !foundling_engine::storage::is_member(&Disk { name: "picked".into(), source: opened.clone() }) {
        return Ok(Vec::new());
    }
    let Some(folder) = path.parent().filter(|f| !f.as_os_str().is_empty()) else { return Ok(Vec::new()) };
    let found = image_disks(folder, caller);
    let picked = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Some(me) = found.iter().position(|(p, _)| std::fs::canonicalize(p).is_ok_and(|c| c == picked)) else {
        return Ok(Vec::new());
    };
    let disks: Vec<Disk> =
        found.iter().map(|(p, s)| Disk { name: p.display().to_string(), source: s.clone() }).collect();
    let mut out = Vec::new();
    let mut problem = None;
    for set in foundling_engine::storage::assemble(&disks).into_iter().filter(|s| s.disks.contains(&me) && !s.swap) {
        let Some(src) = &set.source else {
            problem = set.problem.clone();
            continue;
        };
        let (labels, file_systems) = volumes_of(src);
        log::info!("image is one disk of storage {} ({} images): {:?}", set.key, set.disks.len(), group(&set));
        out.push(DriveInfo {
            id: drive_id(&public_key(&set), Some(folder)),
            name: String::new(),
            kind: DriveKind::Image,
            size: src.len(),
            labels,
            file_systems,
            system: false,
            in_use: false,
            group: Some(group(&set)),
        });
    }
    match (out.is_empty(), problem) {
        (true, Some(p)) => Err(problem_message(&p)),
        _ => Ok(out),
    }
}

/// Put together any multi-disk NAS / RAID / LVM storage found across disk
/// images in `folder`.
pub fn for_folder(folder: &Path, caller: &Caller) -> Result<Vec<DriveInfo>, Message> {
    caller.may_read_dir(folder)?;
    let found = image_disks(folder, caller);
    if found.is_empty() {
        return Err(Message::FolderNoDiskImages);
    }
    let disks: Vec<Disk> =
        found.iter().map(|(p, s)| Disk { name: p.display().to_string(), source: s.clone() }).collect();
    let mut out = Vec::new();
    let mut problem = None;
    for set in foundling_engine::storage::assemble(&disks).into_iter().filter(|s| !s.swap) {
        let Some(src) = &set.source else {
            problem = set.problem.clone();
            continue;
        };
        let (labels, file_systems) = volumes_of(src);
        log::info!(
            "folder {:?}: assembled storage {} ({} images): {:?}",
            folder,
            set.key,
            set.disks.len(),
            group(&set)
        );
        out.push(DriveInfo {
            id: drive_id(&public_key(&set), Some(folder)),
            name: String::new(),
            kind: DriveKind::Image,
            size: src.len(),
            labels,
            file_systems,
            system: false,
            in_use: false,
            group: Some(group(&set)),
        });
    }
    if out.is_empty() {
        return Err(problem.as_ref().map_or(Message::FolderNoDiskImages, problem_message));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip() {
        let id = drive_id("md-3a91", None);
        assert_eq!(parse(&id.0), Some(Id { key: "md-3a91".into(), folder: None }));
        let id = drive_id("lvm-abc", Some(Path::new("/home/me/NAS disks")));
        assert_eq!(parse(&id.0), Some(Id { key: "lvm-abc".into(), folder: Some("/home/me/NAS disks".into()) }));
        assert_eq!(parse(Path::new("/dev/sdb")), None);
        assert_eq!(parse(Path::new("foundling-assembled:../x")), None);
        assert_eq!(plain("3a914e41-532d-7465-7374-2d6172726179"), "3a914e41532d746573742d6172726179");
    }

    #[test]
    fn empty_folder_reports_no_disk_images() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(for_folder(dir.path(), &Caller::Unrestricted), Err(Message::FolderNoDiskImages));
    }
}
