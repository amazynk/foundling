//! What the window shows about drives and save places: names, kinds,
//! labels, free space. Turns `foundling_sys` devices into [`DriveInfo`].
//!
//! Everything that differs between operating systems (where labels and
//! file system types come from, how free space is measured) lives in
//! `foundling_sys`, so this works the same everywhere.

use std::path::{Path, PathBuf};

use foundling_api::{DriveId, DriveInfo, DriveKind, Message, SaveTarget};
use foundling_engine::triage::MediaFacts;
use foundling_sys::{Device, SameDevice, Transport, Volume};

const GB: u64 = 1_000_000_000;

/// A guess at what the drive is, from how it's attached and what it reports.
pub fn drive_kind(d: &Device) -> DriveKind {
    drive_kind_why(d).0
}

/// [`drive_kind`], with the rule that decided it (for the log).
pub fn drive_kind_why(d: &Device) -> (DriveKind, &'static str) {
    let cardish = looks_like_card_reader(d);
    match d.transport {
        Transport::Mmc => (DriveKind::SdCard, "built-in card reader (MMC)"),
        Transport::Usb => {
            if cardish {
                (DriveKind::SdCard, "USB, and the vendor or model names a card reader")
            } else if d.removable {
                // Some big USB enclosures say "removable" too.
                if d.rotational == Some(true) && d.size_bytes > 2_000 * GB {
                    (DriveKind::ExternalHdd, "USB, removable, but spinning and over 2 TB")
                } else {
                    (DriveKind::UsbStick, "USB and removable")
                }
            } else {
                match d.rotational {
                    Some(false) => (DriveKind::ExternalSsd, "USB, not removable, not rotational"),
                    // No hard drive has been this small for many years:
                    // it's a stick that doesn't say it's removable.
                    _ if d.size_bytes <= 64 * GB => (DriveKind::UsbStick, "USB, not removable, but 64 GB or less"),
                    _ => (DriveKind::ExternalHdd, "USB, not removable, rotational or unknown, over 64 GB"),
                }
            }
        }
        Transport::Nvme => (DriveKind::InternalSsd, "NVMe"),
        Transport::Sata | Transport::Unknown => match d.rotational {
            Some(false) => (DriveKind::InternalSsd, "SATA or unknown bus, not rotational"),
            Some(true) => (DriveKind::InternalHdd, "SATA or unknown bus, rotational"),
            None => (DriveKind::Unknown, "SATA or unknown bus, rotation not reported"),
        },
        Transport::Virtual => (DriveKind::Unknown, "virtual disk"),
    }
}

/// Everything the system said about a device, on one line (for the log).
pub fn describe_device(d: &Device) -> String {
    let parts: Vec<String> = d
        .partitions
        .iter()
        .map(|p| format!("{} {:?} {} bytes mounted at {:?}", p.name, p.path, p.size_bytes, p.mount_points))
        .collect();
    format!(
        "{:?} ({}): vendor {:?}, model {:?}, serial {:?}, {} bytes, sectors {}/{} (logical/physical), transport \
         {:?}, removable {}, rotational {:?}, discard (TRIM) {}, partitions [{}]",
        d.path,
        d.name,
        d.vendor,
        d.model,
        d.serial,
        d.size_bytes,
        d.logical_sector_size,
        d.physical_sector_size,
        d.transport,
        d.removable,
        d.rotational,
        d.supports_discard,
        parts.join("; ")
    )
}

/// Log the raw device facts and how each drive was understood.
pub fn log_listing(devs: &[Device], drives: &[DriveInfo]) {
    for info in drives {
        match devs.iter().find(|d| d.path == info.id.0) {
            Some(d) => {
                let (kind, why) = drive_kind_why(d);
                log::info!("drive {}", describe_device(d));
                log::info!(
                    "  → {kind:?} because {why}; shown as {:?}; labels {:?}; file systems {:?}; system disk {}; \
                     in use {}",
                    info.name,
                    info.labels,
                    info.file_systems,
                    info.system,
                    info.in_use
                );
            }
            None => log::info!("drive {info:?} (no device facts)"),
        }
    }
}

fn looks_like_card_reader(d: &Device) -> bool {
    let text = format!("{} {}", d.vendor.as_deref().unwrap_or(""), d.model.as_deref().unwrap_or(""));
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| matches!(w, "sd" | "sdhc" | "sdxc" | "microsd" | "mmc" | "card" | "reader" | "cardreader" | "cf"))
}

/// Words for a kind of drive, as in "64 GB memory card".
pub fn kind_words(k: DriveKind) -> &'static str {
    k.english()
}

/// "64 GB", "1.5 TB", "512 MB": decimal units, like on the packaging.
pub fn size_label(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 || v >= 10.0 || (v - v.round()).abs() < 0.05 {
        format!("{} {}", v.round() as u64, UNITS[u])
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Vendor and model, e.g. "SanDisk Extreme". Empty when the drive only
/// reports something generic: the window then names it by its size and kind
/// ("64 GB memory card").
pub fn drive_name(d: &Device) -> String {
    const NOISE: [&str; 6] = ["ata", "generic", "generic-", "usb", "mass", "(standard disk drives)"];
    let clean = |s: Option<&str>| s.unwrap_or("").replace('_', " ").split_whitespace().collect::<Vec<_>>().join(" ");
    let vendor = clean(d.vendor.as_deref());
    let model = clean(d.model.as_deref());
    let vendor = if NOISE.contains(&vendor.to_ascii_lowercase().as_str()) { String::new() } else { vendor };
    let name = if vendor.is_empty() || model.to_ascii_lowercase().starts_with(&vendor.to_ascii_lowercase()) {
        model
    } else if model.is_empty() {
        vendor
    } else {
        format!("{vendor} {model}")
    };
    let name = tidy_brand(&name);
    // A bare part number ("Samsung MZVL22T0HDLB-00BLL") means nothing to
    // people: just the brand. The window adds the size and kind.
    let name = match name.split_once(' ') {
        Some((brand, rest)) if is_part_number(rest) => brand.to_string(),
        None if is_part_number(&name) => String::new(),
        _ => name,
    };
    let lower = name.to_ascii_lowercase();
    let generic = ["storage device", "mass storage", "mass-storage", "sd/mmc", "card reader", "flash disk", "usb disk"]
        .iter()
        .any(|g| lower.contains(g));
    // Nothing useful: the window names it by its size and kind.
    if generic { String::new() } else { name }
}

/// "SAMSUNG" → "Samsung", "WDC" → "WD": brands as people know them.
fn tidy_brand(name: &str) -> String {
    let (first, rest) = name.split_once(' ').unwrap_or((name, ""));
    let brand = match first.to_ascii_uppercase().as_str() {
        "SAMSUNG" => "Samsung",
        "WDC" | "WD" | "WESTERN" => "WD",
        "SEAGATE" | "ST" => "Seagate",
        "TOSHIBA" => "Toshiba",
        "HGST" => "HGST",
        "SANDISK" => "SanDisk",
        "KINGSTON" => "Kingston",
        "CRUCIAL" | "CT" => "Crucial",
        "INTEL" => "Intel",
        "MICRON" => "Micron",
        "LEXAR" => "Lexar",
        "TRANSCEND" => "Transcend",
        "HITACHI" => "Hitachi",
        "APPLE" => "Apple",
        _ => return name.to_string(),
    };
    let rest = rest.strip_prefix("Digital ").or_else(|| rest.strip_prefix("DIGITAL ")).unwrap_or(rest);
    if rest.is_empty() { brand.to_string() } else { format!("{brand} {rest}") }
}

/// One all-capitals token mixing letters and digits, like "MZVL22T0HDLB-00BLL"
/// or "ST2000DM008-2FR102": a part number, not a product name.
fn is_part_number(s: &str) -> bool {
    !s.contains(' ')
        && s.len() >= 8
        && s.chars().any(|c| c.is_ascii_digit())
        && s.chars().any(|c| c.is_ascii_alphabetic())
        && !s.chars().any(|c| c.is_ascii_lowercase())
}

/// Plain name for a file system type as the OS reports it.
pub fn fs_name(t: &str) -> Option<String> {
    Some(
        match t.to_ascii_lowercase().as_str() {
            "" | "swap" | "linux_raid_member" | "lvm2_member" | "unknown" | "raw" => return None,
            "exfat" => "exFAT",
            "vfat" | "msdos" | "fat" | "fat32" => "FAT32",
            "fat16" | "fat12" => "FAT",
            "ntfs" | "ntfs3" => "NTFS",
            "refs" => "ReFS",
            "hfsplus" | "hfs" | "hfs+" => "Mac OS Extended",
            "apfs" => "APFS",
            "ext2" => "ext2",
            "ext3" => "ext3",
            "ext4" => "ext4",
            "btrfs" => "Btrfs",
            "xfs" => "XFS",
            "f2fs" => "F2FS",
            "crypto_luks" => "LUKS",
            "bitlocker" => "BitLocker",
            "iso9660" => "ISO 9660",
            "udf" => "UDF",
            _ => return Some(t.to_string()),
        }
        .to_string(),
    )
}

/// Build the [`DriveInfo`] for one device.
pub fn drive_info(d: &Device, system: bool, labels: Vec<String>, file_systems: Vec<String>) -> DriveInfo {
    let kind = drive_kind(d);
    DriveInfo {
        id: DriveId(d.path.clone()),
        name: drive_name(d),
        kind,
        size: d.size_bytes,
        labels,
        file_systems,
        system,
        in_use: d.is_mounted(),
        group: None,
    }
}

/// Every drive the window can offer, in a stable order.
pub fn list_drives() -> Vec<DriveInfo> {
    list_drives_from(&devices_or_none("listing drives"))
}

/// The devices, or none (with the reason logged).
fn devices_or_none(why: &str) -> Vec<Device> {
    foundling_sys::list_devices().unwrap_or_else(|e| {
        log::warn!("{why}: couldn't list the drives: {e:#} ({e:?})");
        Vec::new()
    })
}

pub fn list_drives_from(devs: &[Device]) -> Vec<DriveInfo> {
    let volumes = foundling_sys::volumes();
    let sets = crate::assembled::listing(devs);
    let mut out: Vec<DriveInfo> = devs
        .iter()
        .map(|d| {
            let (labels, file_systems) = labels_and_file_systems(d, &volumes);
            let mut info = drive_info(d, is_system(d), labels, file_systems);
            info.group = sets
                .members
                .get(&d.path)
                .map(|&(storage, complete)| foundling_api::DriveGroup::Member { storage, complete });
            info
        })
        .collect();
    // NAS storage and LVM volume groups, put together from their disks.
    out.extend(sets.entries.iter().cloned());
    out
}

/// Whether `d` holds the running system. Asking can start a program per
/// drive (PowerShell, `mount`), and the answer doesn't change while the
/// same drive stays plugged in, so it's remembered.
pub(crate) fn is_system(d: &Device) -> bool {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    type Key = (std::path::PathBuf, Option<String>, u64);
    static KNOWN: LazyLock<Mutex<HashMap<Key, bool>>> = LazyLock::new(Mutex::default);
    let key = (d.path.clone(), d.serial.clone(), d.size_bytes);
    if let Some(&known) = crate::control::lock(&KNOWN).get(&key) {
        return known;
    }
    let t = std::time::Instant::now();
    let usage = foundling_sys::protect::usage(&d.path);
    log::debug!("system-disk check of {:?} took {} ms: {usage:?}", d.path, t.elapsed().as_millis());
    if usage.checked {
        crate::control::lock(&KNOWN).insert(key, usage.system);
    } else {
        log::warn!("couldn't tell whether {:?} holds the running system; will ask again", d.path);
    }
    usage.system
}

/// The labels and plain file system names found on a device or its
/// partitions, without repeats.
pub fn labels_and_file_systems(d: &Device, volumes: &[Volume]) -> (Vec<String>, Vec<String>) {
    let mut labels: Vec<String> = Vec::new();
    let mut fss: Vec<String> = Vec::new();
    let names = std::iter::once(d.name.as_str()).chain(d.partitions.iter().map(|p| p.name.as_str()));
    for n in names {
        for v in volumes.iter().filter(|v| v.on == n) {
            if let Some(l) = &v.label
                && !labels.contains(l)
            {
                labels.push(l.clone());
            }
            if let Some(f) = v.fs_type.as_deref().and_then(fs_name)
                && !fss.contains(&f)
            {
                fss.push(f);
            }
        }
    }
    (labels, fss)
}

/// How to recognise a drive again after it's unplugged and plugged back
/// in, possibly under another name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveIdentity {
    pub path: PathBuf,
    pub serial: Option<String>,
    pub model: Option<String>,
    pub size: u64,
}

impl DriveIdentity {
    pub fn of(d: &Device) -> Self {
        Self { path: d.path.clone(), serial: d.serial.clone(), model: d.model.clone(), size: d.size_bytes }
    }

    pub fn matches(&self, d: &Device) -> bool {
        if d.size_bytes != self.size {
            return false;
        }
        match (&self.serial, &d.serial) {
            (Some(a), Some(b)) => a == b,
            _ => self.model == d.model,
        }
    }

    /// Where the drive is now, if it's attached.
    pub fn find_in<'a>(&self, devs: &'a [Device]) -> Option<&'a Device> {
        devs.iter().find(|d| d.path == self.path && self.matches(d)).or_else(|| devs.iter().find(|d| self.matches(d)))
    }
}

/// The device a path (whole drive or partition) belongs to.
pub fn find_device(path: &Path) -> Option<Device> {
    if !foundling_sys::is_device(path) {
        return None;
    }
    let canon = std::fs::canonicalize(path).unwrap_or_else(|e| {
        log::debug!("can't resolve {path:?} ({e}); using it as is");
        path.to_path_buf()
    });
    let found = devices_or_none("finding a device")
        .into_iter()
        .find(|d| d.path == canon || d.partitions.iter().any(|p| p.path == canon));
    if found.is_none() {
        log::warn!("{path:?} ({canon:?}) is a device but isn't in the drive list");
    }
    found
}

/// What the OS knows about a device, for the planner.
pub fn media_facts(d: &Device) -> MediaFacts {
    MediaFacts {
        supports_discard: Some(d.supports_discard),
        rotational: d.rotational,
        usb: Some(d.transport == Transport::Usb),
        removable: Some(d.removable),
        system_disk: Some(foundling_sys::protect::usage(&d.path).system),
    }
}

/// Free space at `path`, in bytes.
pub fn free_space(path: &Path) -> Option<u64> {
    let free = foundling_sys::free_space(path);
    if free.is_none() {
        log::warn!("couldn't tell the free space at {path:?}");
    }
    free
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).filter(|p| p.is_dir())
}

/// Mount points that belong to the system rather than to a person.
fn system_mount(m: &Path) -> bool {
    // Fedora Silverblue / Atomic external drive mount root is user media,
    // even though `/var` itself holds OS state.
    if m.starts_with("/var/mnt") && m != Path::new("/var/mnt") {
        return false;
    }
    m == Path::new("/")
        // macOS: the system's own APFS volumes. (The home folder, on the
        // Data volume, is offered by itself.)
        || m.starts_with("/System/Volumes")
        || m.starts_with("/private/var")
        || [
            "/boot",
            "/efi",
            "/snap",
            "/var",
            "/usr",
            "/opt",
            "/srv",
            "/tmp",
            "/nix",
            "/proc",
            "/sys",
            "/dev",
            "/run/user",
        ]
        .iter()
        .any(|s| m.starts_with(s))
}

/// Mounted, writable places a person can save into, home folder first.
/// Nothing on the drive being recovered is offered.
/// `home` overrides the home folder (the caller's, when running elevated).
pub fn list_targets(recovering: Option<&DriveId>, home: Option<&Path>) -> Vec<SaveTarget> {
    let devs = devices_or_none("listing save places");
    let volumes = foundling_sys::volumes();
    // Storage made of several disks: nothing goes onto any of them.
    let sources: Vec<PathBuf> = match recovering {
        Some(r) if crate::assembled::is_assembled(&r.0) => crate::assembled::member_disks(&r.0, &devs),
        Some(r) => vec![r.0.clone()],
        None => Vec::new(),
    };
    let on_source = |p: &Path, dev: Option<&Device>| {
        sources.iter().any(|r| {
            dev.is_some_and(|d| d.path == *r) || matches!(foundling_sys::same_device(r, p), SameDevice::Yes { .. })
        })
    };
    // The device holding a path: the one with the longest matching mount point.
    let holder = |p: &Path| -> Option<&Device> {
        devs.iter()
            .flat_map(|d| d.partitions.iter().flat_map(move |part| part.mount_points.iter().map(move |m| (d, m))))
            .filter(|(_, m)| p.starts_with(m))
            .max_by_key(|(_, m)| m.as_os_str().len())
            .map(|(d, _)| d)
    };

    let mut out = Vec::new();
    let home = home.map(Path::to_path_buf).or_else(home_dir);
    if let Some(h) = &home {
        let dev = holder(h);
        if on_source(h, dev) {
            log::info!("not offering the home folder {h:?}: it's on the drive being recovered");
        } else {
            out.push(SaveTarget {
                path: h.clone(),
                name: String::new(),
                kind: dev.map(drive_kind).unwrap_or(DriveKind::Unknown),
                free: free_space(h).unwrap_or(0),
                drive: dev.map(|d| DriveId(d.path.clone())),
                home: true,
            });
        }
    }
    for d in &devs {
        let usage = foundling_sys::protect::usage(&d.path);
        let kind = drive_kind(d);
        for part in &d.partitions {
            let Some(m) = part.mount_points.iter().find(|m| !system_mount(m)) else { continue };
            if home.as_deref().is_some_and(|h| h.starts_with(m)) {
                continue; // that's the home folder's drive, already offered
            }
            if usage.mounts.iter().any(|u| &u.mount_point == m && u.read_only) {
                log::debug!("not offering {m:?}: mounted read-only");
                continue;
            }
            if on_source(m, Some(d)) {
                log::debug!("not offering {m:?}: on the drive being recovered");
                continue;
            }
            let name = volumes
                .iter()
                .find(|v| v.on == part.name && v.label.is_some())
                .and_then(|v| v.label.clone())
                .unwrap_or_else(|| drive_name(d));
            out.push(SaveTarget {
                path: m.clone(),
                name,
                kind,
                free: free_space(m).unwrap_or(0),
                drive: Some(DriveId(d.path.clone())),
                home: false,
            });
        }
    }
    out
}

#[derive(Debug)]
pub struct FolderLocation {
    pub drive: DriveId,
    pub relative: String,
    pub partition: Option<std::ops::Range<u64>>,
}

/// Resolve an existing folder as the signed-in user. Only OS metadata is
/// needed here. Neither the folder nor the file picker confers raw access.
pub fn locate_folder(path: &Path) -> Option<FolderLocation> {
    use std::path::Component;
    if !path.is_absolute() || !path.is_dir() {
        return None;
    }
    let canonical = path.canonicalize().ok()?;
    // Windows canonical paths use the verbatim prefix, mount points don't.
    #[cfg(windows)]
    let canonical = PathBuf::from(canonical.to_str()?.strip_prefix(r"\\?\").unwrap_or(canonical.to_str()?));
    let devices = foundling_sys::list_devices().ok()?;
    let mut matches =
        devices.iter().filter(|d| matches!(foundling_sys::same_device(&d.path, &canonical), SameDevice::Yes { .. }));
    let device = matches.next()?;
    if matches.next().is_some() {
        return None; // spanned storage can't be searched as a single disk
    }
    let mount = device
        .partitions
        .iter()
        .flat_map(|p| p.mount_points.iter().map(move |m| (p, m)))
        .filter_map(|(p, m)| canonical.strip_prefix(m).ok().map(|relative| (p, relative)))
        .min_by_key(|(_, relative)| relative.components().count());
    let relative = mount.map_or(canonical.as_path(), |(_, path)| path);
    let folder = relative
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_str()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?
        .join("/");
    if folder.is_empty() {
        return None;
    }
    let mut partition = None;
    let mut relative = folder;
    if let Some((part, _)) = mount {
        #[cfg(target_os = "macos")]
        let (offset, prefix) = foundling_sys::folder_volume(&canonical, part);
        #[cfg(not(target_os = "macos"))]
        let (offset, prefix) = (part.offset, None::<String>);
        if let Some(start) = offset
            && part.size_bytes > 0
        {
            partition = Some(start..start.checked_add(part.size_bytes)?);
        }
        if let Some(name) = prefix {
            relative = format!("{name}/{relative}");
        }
    }
    Some(FolderLocation { drive: DriveId(device.path.clone()), relative, partition })
}

/// Open a drive or image for reading. For a listed drive, the size and
/// sector size come from the system's device list when the file itself
/// can't tell: raw disks on macOS and Windows report a size of 0, and Apple
/// SSDs use 4096-byte sectors where 512 would be guessed.
pub fn open_source(path: &Path) -> std::io::Result<foundling_block::FileSource> {
    if foundling_sys::is_device(path)
        && let Some(d) = find_device(path)
    {
        return open_device_at(path, &d);
    }
    foundling_block::FileSource::open(path)
}

/// Open a listed drive, with its size and sector size from the list.
pub fn open_device(d: &Device) -> std::io::Result<foundling_block::FileSource> {
    open_device_at(&d.path, d)
}

fn open_device_at(path: &Path, d: &Device) -> std::io::Result<foundling_block::FileSource> {
    use foundling_block::BlockSource;
    let mut f = foundling_block::FileSource::open(path)?;
    if f.len() == 0 && d.size_bytes > 0 {
        f = f.with_len(d.size_bytes);
    }
    if !cfg!(target_os = "linux") && d.logical_sector_size > 0 {
        f = f.with_sector_size(d.logical_sector_size);
    }
    Ok(f)
}

/// Open a drive or image for reading, as [`open_source`] does; an image
/// that is a virtual machine disk or a disk image container (VHD, VMDK,
/// E01, DMG, split raw, …) opens as the disk inside it. Every other file it
/// needs (segments, parents) must pass `caller`'s read check too. Errors are
/// worded for the person.
pub fn open_any(path: &Path, caller: &crate::Caller) -> Result<foundling_block::SharedSource, Message> {
    if crate::assembled::is_assembled(path) {
        return crate::assembled::resolve(path, caller).map(|r| r.source);
    }
    if !foundling_sys::is_device(path) {
        let check = |p: &Path| caller.may_read(p).map_err(|m| m.english());
        let opts = foundling_container::OpenOptions { check: Some(&check) };
        match foundling_container::open(path, &opts) {
            Ok(Some(c)) => {
                log::info!("{path:?} is a {}: {:?}", c.info.summary(), c.info.files);
                return Ok(c.source);
            }
            Ok(None) => {}
            Err(e) => {
                log::warn!("can't open {path:?} as a container ({}): {e}", e.reason());
                return Err(container_error(path, &e));
            }
        }
    }
    match open_source(path) {
        Ok(f) => Ok(std::sync::Arc::new(f)),
        Err(e) => {
            log::warn!("can't open {path:?}: {}", crate::job::io_detail(&e));
            Err(crate::job::open_error(&e))
        }
    }
}

/// Why a disk image can't be opened, for the person. The details (which
/// feature, which version) are in the log.
fn container_error(path: &Path, e: &foundling_container::Error) -> Message {
    use foundling_container::Error as E;
    let file = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
    match e {
        E::Missing { missing, .. } => Message::ImageMissingPart { file, missing: missing.clone() },
        E::NotAllowed(_) => Message::NotYoursToRead,
        E::Damaged(_) => Message::ImageDamaged { file },
        E::Io { .. } => Message::ImageUnreadable { file },
        _ => Message::ImageUnsupported { file },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(transport: Transport, removable: bool, rotational: Option<bool>, size: u64, model: &str) -> Device {
        Device {
            path: "/dev/sdx".into(),
            name: "sdx".into(),
            size_bytes: size,
            model: Some(model.into()),
            vendor: None,
            serial: None,
            transport,
            removable,
            rotational,
            logical_sector_size: 512,
            physical_sector_size: 512,
            supports_discard: false,
            partitions: Vec::new(),
        }
    }

    #[test]
    fn kinds() {
        assert_eq!(drive_kind(&dev(Transport::Mmc, false, Some(false), 64 * GB, "SC64G")), DriveKind::SdCard);
        assert_eq!(drive_kind(&dev(Transport::Usb, true, Some(true), 32 * GB, "Cruzer Blade")), DriveKind::UsbStick);
        assert_eq!(drive_kind(&dev(Transport::Usb, true, Some(true), 64 * GB, "SD/MMC")), DriveKind::SdCard);
        assert_eq!(drive_kind(&dev(Transport::Usb, false, Some(true), 2000 * GB, "Expansion")), DriveKind::ExternalHdd);
        assert_eq!(drive_kind(&dev(Transport::Usb, false, Some(false), 1000 * GB, "T7")), DriveKind::ExternalSsd);
        assert_eq!(drive_kind(&dev(Transport::Usb, false, Some(true), 16 * GB, "Flash")), DriveKind::UsbStick);
        assert_eq!(drive_kind(&dev(Transport::Nvme, false, Some(false), 512 * GB, "PM9A1")), DriveKind::InternalSsd);
        assert_eq!(drive_kind(&dev(Transport::Sata, false, Some(true), 4000 * GB, "WD40")), DriveKind::InternalHdd);
        // "SSD" contains "sd", but it's not a card reader.
        assert_eq!(
            drive_kind(&dev(Transport::Usb, false, Some(false), 500 * GB, "Portable SSD")),
            DriveKind::ExternalSsd
        );
    }

    #[test]
    fn names() {
        let mut d = dev(Transport::Usb, true, Some(true), 64 * GB, "Extreme");
        d.vendor = Some("SanDisk ".into());
        assert_eq!(drive_name(&d), "SanDisk Extreme");
        d.vendor = Some("ATA".into());
        d.model = Some("Samsung SSD 870".into());
        assert_eq!(drive_name(&d), "Samsung SSD 870");
        d.vendor = Some("Generic-".into());
        d.model = Some("SD/MMC".into());
        assert_eq!(drive_name(&d), "");
        d.vendor = None;
        d.model = None;
        assert_eq!(drive_name(&d), "");
        d.model = Some("SAMSUNG MZVL22T0HDLB-00BLL".into());
        d.size_bytes = 2_000 * GB;
        assert_eq!(drive_name(&d), "Samsung");
        d.model = Some("WDC WD40EFRX-68N32N0".into());
        assert_eq!(drive_name(&d), "WD");
        d.model = Some("ST2000DM008-2FR102".into());
        assert_eq!(drive_name(&d), "");
        d.model = Some("SAMSUNG SSD 870 EVO".into());
        assert_eq!(drive_name(&d), "Samsung SSD 870 EVO");
    }

    #[test]
    fn sizes() {
        assert_eq!(size_label(64 * GB), "64 GB");
        assert_eq!(size_label(1_500 * GB), "1.5 TB");
        assert_eq!(size_label(2_000 * GB), "2 TB");
        assert_eq!(size_label(500), "500 bytes");
        assert_eq!(size_label(31_914_983_424), "32 GB");
    }

    #[test]
    fn info_carries_labels_and_system_flag() {
        let mut d = dev(Transport::Mmc, false, Some(false), 32 * GB, "SL32G");
        d.partitions.push(foundling_sys::DevicePartition {
            offset: None,
            path: "/dev/sdx1".into(),
            name: "sdx1".into(),
            size_bytes: 32 * GB,
            mount_points: vec!["/media/me/EOS_DIGITAL".into()],
        });
        let i = drive_info(&d, false, vec!["EOS_DIGITAL".into()], vec!["exFAT".into()]);
        assert_eq!(i.kind, DriveKind::SdCard);
        assert!(i.in_use && !i.system);
        assert_eq!(i.labels, ["EOS_DIGITAL"]);
        assert_eq!(i.name, "SL32G");
    }

    #[test]
    fn identity_survives_a_new_name() {
        let mut a = dev(Transport::Usb, true, Some(true), 32 * GB, "Cruzer");
        a.serial = Some("4C53".into());
        let id = DriveIdentity::of(&a);
        let mut b = a.clone();
        b.path = "/dev/sdy".into();
        assert!(id.matches(&b));
        assert_eq!(id.find_in(std::slice::from_ref(&b)).map(|d| d.path.clone()), Some("/dev/sdy".into()));
        b.serial = Some("other".into());
        assert!(!id.matches(&b));
    }

    #[test]
    fn labels_from_volumes() {
        let mut d = dev(Transport::Usb, false, Some(true), 2000 * GB, "Expansion");
        for n in ["sdx1", "sdx2"] {
            d.partitions.push(foundling_sys::DevicePartition {
                offset: None,
                path: format!("/dev/{n}").into(),
                name: n.into(),
                size_bytes: GB,
                mount_points: Vec::new(),
            });
        }
        let vol = |on: &str, label: Option<&str>, fs: &str| Volume {
            on: on.into(),
            label: label.map(Into::into),
            fs_type: Some(fs.into()),
        };
        let volumes = [
            vol("sdx1", Some("Photos"), "exfat"),
            vol("sdx2", Some("Backup"), "NTFS"),
            vol("sdy1", Some("Other drive"), "ext4"),
            vol("sdx2", None, "swap"),
        ];
        let (labels, fss) = labels_and_file_systems(&d, &volumes);
        assert_eq!(labels, ["Photos", "Backup"]);
        assert_eq!(fss, ["exFAT", "NTFS"]);
    }

    #[test]
    fn file_system_names() {
        assert_eq!(fs_name("exfat").as_deref(), Some("exFAT"));
        assert_eq!(fs_name("vfat").as_deref(), Some("FAT32"));
        assert_eq!(fs_name("swap"), None);
        assert_eq!(fs_name("FAT32").as_deref(), Some("FAT32"));
        assert_eq!(fs_name("ReFS").as_deref(), Some("ReFS"));
        assert_eq!(fs_name("hfs").as_deref(), Some("Mac OS Extended"));
        // The engine's names for what it reads.
        assert_eq!(fs_name("HFS+").as_deref(), Some("Mac OS Extended"));
        assert_eq!(fs_name("APFS").as_deref(), Some("APFS"));
        assert_eq!(fs_name("ext4").as_deref(), Some("ext4"));
        assert_eq!(fs_name("zfs_member").as_deref(), Some("zfs_member"));
    }

    #[test]
    fn system_mounts_are_not_offered() {
        assert!(system_mount(Path::new("/")));
        assert!(system_mount(Path::new("/boot/efi")));
        assert!(!system_mount(Path::new("/media/me/Backup")));
        assert!(!system_mount(Path::new("/run/media/me/Backup")));
        assert!(system_mount(Path::new("/System/Volumes/Preboot")));
        assert!(system_mount(Path::new("/System/Volumes/Data")));
        assert!(system_mount(Path::new("/var/log")));
        assert!(system_mount(Path::new("/private/var/vm")));
        assert!(!system_mount(Path::new("/var/mnt/usb")));
        assert!(!system_mount(Path::new("/Volumes/EOS_DIGITAL")));
    }
}
