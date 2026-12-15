use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::{Device, DevicePartition, SameDevice, SysError, Transport, Volume};

const SYS_BLOCK: &str = "/sys/block";

fn read_trim(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn read_u64(path: impl AsRef<Path>) -> Option<u64> {
    read_trim(path)?.parse().ok()
}

pub fn list_devices() -> Result<Vec<Device>, SysError> {
    let mounts = mounts();
    let mut out = Vec::new();
    for entry in fs::read_dir(SYS_BLOCK)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // Skip pseudo devices that are never recovery targets.
        if ["loop", "ram", "zram", "dm-", "md", "sr", "fd"].iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let sys = entry.path();
        let sectors = read_u64(sys.join("size")).unwrap_or(0);
        if sectors == 0 {
            continue; // empty card reader slot
        }
        let real = fs::canonicalize(&sys).unwrap_or_else(|_| sys.clone());
        let real_s = real.to_string_lossy();
        let transport = if real_s.contains("/usb") {
            Transport::Usb
        } else if name.starts_with("nvme") {
            Transport::Nvme
        } else if name.starts_with("mmcblk") {
            Transport::Mmc
        } else if real_s.contains("/virtual/") || real_s.contains("virtio") {
            Transport::Virtual
        } else if real_s.contains("/ata") {
            Transport::Sata
        } else {
            Transport::Unknown
        };

        let mut partitions = Vec::new();
        if let Ok(rd) = fs::read_dir(&sys) {
            for p in rd.flatten() {
                let pname = p.file_name().to_string_lossy().into_owned();
                if !p.path().join("partition").exists() {
                    continue;
                }
                let dev = PathBuf::from("/dev").join(&pname);
                partitions.push(DevicePartition {
                    offset: read_u64(p.path().join("start")).and_then(|s| s.checked_mul(512)),
                    mount_points: mounts.iter().filter(|(d, _)| *d == dev).map(|(_, m)| m.clone()).collect(),
                    path: dev,
                    size_bytes: read_u64(p.path().join("size")).unwrap_or(0) * 512,
                    name: pname,
                });
            }
        }
        partitions.sort_by(|a, b| a.name.cmp(&b.name));
        // A filesystem directly on the whole device (no partition table).
        let whole = PathBuf::from("/dev").join(&name);
        let whole_mounts: Vec<PathBuf> = mounts.iter().filter(|(d, _)| *d == whole).map(|(_, m)| m.clone()).collect();
        if !whole_mounts.is_empty() {
            partitions.insert(
                0,
                DevicePartition {
                    offset: Some(0),
                    path: whole.clone(),
                    name: name.clone(),
                    size_bytes: sectors * 512,
                    mount_points: whole_mounts,
                },
            );
        }

        out.push(Device {
            path: whole,
            size_bytes: sectors * 512,
            model: read_trim(sys.join("device/model")),
            vendor: read_trim(sys.join("device/vendor")),
            serial: read_trim(sys.join("device/serial")).or_else(|| read_trim(sys.join("serial"))),
            transport,
            removable: read_trim(sys.join("removable")).as_deref() == Some("1"),
            rotational: read_trim(sys.join("queue/rotational")).map(|v| v == "1"),
            logical_sector_size: read_u64(sys.join("queue/logical_block_size")).unwrap_or(512) as u32,
            physical_sector_size: read_u64(sys.join("queue/physical_block_size")).unwrap_or(512) as u32,
            supports_discard: read_u64(sys.join("queue/discard_max_bytes")).unwrap_or(0) > 0,
            partitions,
            name,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Labels from `/dev/disk/by-label`, file system types from the udev
/// database, for every block device the kernel knows.
pub fn volumes() -> Vec<Volume> {
    let mut labels = std::collections::HashMap::new();
    if let Ok(rd) = fs::read_dir("/dev/disk/by-label") {
        for e in rd.flatten() {
            let Ok(target) = fs::read_link(e.path()) else { continue };
            let Some(dev) = target.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
            labels.insert(dev, decode_udev_escapes(&e.file_name().to_string_lossy()));
        }
    }
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/sys/class/block") else { return out };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let udev = read_trim(e.path().join("dev"))
            .and_then(|d| fs::read_to_string(format!("/run/udev/data/b{d}")).ok())
            .map(|t| parse_udev(&t))
            .unwrap_or_default();
        let label = labels.remove(&name).or(udev.label);
        if label.is_some() || udev.fs_type.is_some() {
            out.push(Volume { on: name, label, fs_type: udev.fs_type });
        }
    }
    out.sort_by(|a, b| a.on.cmp(&b.on));
    out
}

/// md members and LVM PVs from the udev database (`ID_FS_TYPE` and
/// `ID_FS_UUID`), with the disk each is on.
pub fn raid_hints() -> Vec<crate::RaidHint> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/sys/class/block") else { return out };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(text) =
            read_trim(e.path().join("dev")).and_then(|d| fs::read_to_string(format!("/run/udev/data/b{d}")).ok())
        else {
            continue;
        };
        if let Some(h) = parse_raid_hint(&text, &name, &disk_name(&e.path(), &name)) {
            out.push(h);
        }
    }
    out.sort_by(|a, b| a.on.cmp(&b.on));
    out
}

/// The whole disk holding block device `name` (itself, unless it's a partition).
fn disk_name(sys: &Path, name: &str) -> String {
    if sys.join("partition").exists()
        && let Ok(real) = fs::canonicalize(sys)
        && let Some(parent) = real.parent().and_then(Path::file_name)
    {
        return parent.to_string_lossy().into_owned();
    }
    name.to_string()
}

pub(crate) fn parse_raid_hint(text: &str, on: &str, disk: &str) -> Option<crate::RaidHint> {
    let field = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).map(str::trim).filter(|s| !s.is_empty());
    let lvm = match field("E:ID_FS_TYPE=")? {
        "linux_raid_member" => false,
        "LVM2_member" => true,
        _ => return None,
    };
    Some(crate::RaidHint { on: on.into(), disk: disk.into(), lvm, uuid: field("E:ID_FS_UUID=")?.to_string() })
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct UdevFs {
    pub fs_type: Option<String>,
    pub label: Option<String>,
}

/// The file system type and label udev found on a device, from its entry
/// in `/run/udev/data` (`E:ID_FS_TYPE=exfat`, `E:ID_FS_LABEL_ENC=My\x20Card`).
pub(crate) fn parse_udev(text: &str) -> UdevFs {
    let field = |k: &str| {
        text.lines().find_map(|l| l.strip_prefix(k)).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
    };
    UdevFs { fs_type: field("E:ID_FS_TYPE="), label: field("E:ID_FS_LABEL_ENC=").map(|l| decode_udev_escapes(&l)) }
}

/// Decode udev's `\x20`-style escapes in `/dev/disk/by-label` names.
pub(crate) fn decode_udev_escapes(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && b.get(i + 1) == Some(&b'x')
            && let Some(hex) = s.get(i + 2..i + 4)
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// (device, mount point) pairs from /proc/self/mounts.
fn mounts() -> Vec<(PathBuf, PathBuf)> {
    proc_mounts().into_iter().map(|m| (m.device, m.mount_point)).collect()
}

/// One line of /proc/self/mounts for a block device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MountLine {
    /// Canonical device path, e.g. `/dev/dm-0` for `/dev/mapper/x`.
    pub device: PathBuf,
    pub mount_point: PathBuf,
    pub fs_type: String,
    pub read_only: bool,
}

pub(crate) fn proc_mounts() -> Vec<MountLine> {
    let text = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    parse_mounts(&text)
        .into_iter()
        .map(|mut m| {
            if let Ok(c) = fs::canonicalize(&m.device) {
                m.device = c;
            }
            m
        })
        .collect()
}

pub(crate) fn parse_mounts(text: &str) -> Vec<MountLine> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let dev = f.next()?;
            let mnt = f.next()?;
            let fs_type = f.next()?;
            let opts = f.next().unwrap_or("");
            dev.starts_with("/dev/").then(|| MountLine {
                device: unescape_mount(dev).into(),
                mount_point: unescape_mount(mnt).into(),
                fs_type: fs_type.to_string(),
                read_only: opts.split(',').any(|o| o == "ro"),
            })
        })
        .collect()
}

/// Active swap devices from /proc/swaps, canonicalized.
pub(crate) fn proc_swaps() -> Vec<PathBuf> {
    let text = fs::read_to_string("/proc/swaps").unwrap_or_default();
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let path = f.next()?;
            (f.next()? == "partition").then(|| fs::canonicalize(unescape_mount(path)).unwrap_or_else(|_| path.into()))
        })
        .collect()
}

/// Kernel names of every block device whose data overlaps `name`'s: the
/// device itself, its partitions (or its disk, if it's a partition), and
/// everything stacked on top (LVM, LUKS, RAID), recursively via `holders/`.
pub(crate) fn overlapping(sys: &Path, name: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(node) = fs::canonicalize(sys.join("class/block").join(name)) else {
        return out;
    };
    let mut todo = vec![node.clone()];
    if node.join("partition").exists() {
        // A filesystem on the whole disk would cover this partition too.
        if let Some(n) = node.parent().and_then(Path::file_name) {
            out.insert(n.to_string_lossy().into_owned());
        }
    } else if let Ok(rd) = fs::read_dir(&node) {
        todo.extend(rd.flatten().map(|e| e.path()).filter(|p| p.join("partition").exists()));
    }
    while let Some(n) = todo.pop() {
        let Some(fname) = n.file_name() else { continue };
        if !out.insert(fname.to_string_lossy().into_owned()) && n != node {
            continue;
        }
        if out.len() > 4096 {
            break;
        }
        if let Ok(rd) = fs::read_dir(n.join("holders")) {
            todo.extend(rd.flatten().filter_map(|e| fs::canonicalize(e.path()).ok()));
        }
    }
    out
}

/// Kernel name of a device node, e.g. `/dev/mapper/x` → `dm-0`.
pub(crate) fn kernel_name(dev: &Path) -> Option<String> {
    let c = fs::canonicalize(dev).ok()?;
    Some(c.file_name()?.to_string_lossy().into_owned())
}

/// The whole physical disks a device node sits on.
pub(crate) fn disks_of(dev: &Path) -> BTreeSet<String> {
    match fs::metadata(dev) {
        Ok(m) => {
            let (maj, min) = split_dev(m.rdev());
            physical_disks(maj, min)
        }
        Err(_) => BTreeSet::new(),
    }
}

/// /proc/mounts escapes spaces and the like as octal (`\040`).
fn unescape_mount(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Linux `dev_t` to (major, minor).
fn split_dev(dev: u64) -> (u64, u64) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    (major, minor)
}

/// The whole physical disks under the block device `major:minor`. Partitions
/// resolve to their disk; device-mapper and md devices (LVM, LUKS, RAID)
/// resolve through `slaves/`.
fn physical_disks(major: u64, minor: u64) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(real) = fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")) else {
        return out;
    };
    collect_disks(&real, &mut out, 0);
    out
}

fn collect_disks(sys: &Path, out: &mut BTreeSet<String>, depth: u32) {
    if depth > 8 {
        return;
    }
    // A partition: its parent directory is the disk.
    let node = if sys.join("partition").exists() {
        sys.parent().map(Path::to_path_buf).unwrap_or_else(|| sys.to_path_buf())
    } else {
        sys.to_path_buf()
    };
    let slaves: Vec<PathBuf> = fs::read_dir(node.join("slaves"))
        .map(|rd| rd.flatten().filter_map(|e| fs::canonicalize(e.path()).ok()).collect())
        .unwrap_or_default();
    if slaves.is_empty() {
        if let Some(n) = node.file_name() {
            out.insert(n.to_string_lossy().into_owned());
        }
    } else {
        for s in slaves {
            collect_disks(&s, out, depth + 1);
        }
    }
}

fn disks_for_path(path: &Path) -> Result<std::collections::BTreeSet<String>, SameDevice> {
    let mut p = path.to_path_buf();
    let meta = loop {
        match fs::metadata(&p) {
            Ok(m) => break m,
            Err(_) => {
                if !p.pop() {
                    return Err(SameDevice::Unknown);
                }
            }
        }
    };
    let (maj, min) = if crate::is_device(&p) { split_dev(meta.rdev()) } else { split_dev(meta.dev()) };
    let disks = physical_disks(maj, min);
    if disks.is_empty() {
        // e.g. tmpfs, NFS or FUSE, with no block device behind it.
        return Err(if maj == 0 { SameDevice::No } else { SameDevice::Unknown });
    }
    Ok(disks)
}

pub fn same_physical_disk(a: &Path, b: &Path) -> SameDevice {
    let a_disks = match disks_for_path(a) {
        Ok(d) => d,
        Err(res) => return res,
    };
    let b_disks = match disks_for_path(b) {
        Ok(d) => d,
        Err(res) => return res,
    };
    match a_disks.intersection(&b_disks).next() {
        Some(d) => SameDevice::Yes { disk: d.clone() },
        None => SameDevice::No,
    }
}

pub fn same_device(source: &Path, output_dir: &Path) -> SameDevice {
    if fs::metadata(source).is_err() {
        return SameDevice::Unknown;
    }
    if !crate::is_device(source) {
        return SameDevice::No;
    }
    same_physical_disk(source, output_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_split() {
        // 8:17 is /dev/sdb1; 259:3 is a typical NVMe partition (with the
        // extended minor encoding).
        assert_eq!(split_dev((8 << 8) | 17), (8, 17));
        let dev = ((259u64 & 0xfff) << 8) | (3 & 0xff);
        assert_eq!(split_dev(dev), (259, 3));
    }

    #[test]
    fn raid_and_lvm_members_from_udev() {
        let md = "S:disk/by-id/md-uuid-3a914e41:532d7465:73742d61:72726179\nE:ID_FS_VERSION=1.2\n\
                  E:ID_FS_UUID=3a914e41-532d-7465-7374-2d6172726179\nE:ID_FS_LABEL=DiskStation:2\n\
                  E:ID_FS_TYPE=linux_raid_member\n";
        let h = parse_raid_hint(md, "sdb5", "sdb").unwrap();
        assert!(!h.lvm);
        assert_eq!((h.on.as_str(), h.disk.as_str()), ("sdb5", "sdb"));
        assert_eq!(h.uuid, "3a914e41-532d-7465-7374-2d6172726179");
        let pv = "E:ID_FS_UUID=9LBcEB-7PQT-GIlL-I0Kx-rtzr-ynju-SL983W\nE:ID_FS_TYPE=LVM2_member\n";
        assert!(parse_raid_hint(pv, "sdc", "sdc").unwrap().lvm);
        assert!(parse_raid_hint("E:ID_FS_TYPE=ext4\nE:ID_FS_UUID=x\n", "sdd1", "sdd").is_none());
    }

    #[test]
    fn udev_escapes() {
        assert_eq!(decode_udev_escapes(r"My\x20Card"), "My Card");
        assert_eq!(decode_udev_escapes(r"caf\xc3\xa9"), "café");
        assert_eq!(decode_udev_escapes(r"odd\x"), r"odd\x");
    }

    #[test]
    fn udev_data() {
        let t = "S:disk/by-label/My\\x20Card\nE:ID_FS_TYPE=exfat\nE:ID_FS_LABEL=My_Card\n\
                 E:ID_FS_LABEL_ENC=My\\x20Card\nE:ID_FS_USAGE=filesystem\n";
        assert_eq!(parse_udev(t), UdevFs { fs_type: Some("exfat".into()), label: Some("My Card".into()) });
        assert_eq!(parse_udev("E:ID_FS_TYPE=\n"), UdevFs::default());
    }

    #[test]
    fn volumes_do_not_fail() {
        // Smoke test: any Linux, with or without udev.
        for v in volumes() {
            assert!(v.label.is_some() || v.fs_type.is_some());
        }
    }

    #[test]
    fn mount_escapes() {
        assert_eq!(unescape_mount("/media/me/My\\040Card"), "/media/me/My Card");
    }

    #[test]
    fn mount_lines_with_options() {
        let m = parse_mounts(
            "/dev/sdb1 /media/me/My\\040Card exfat ro,nosuid,nodev 0 0\n\
             tmpfs /run tmpfs rw 0 0\n\
             /dev/mapper/vg-home /home ext4 rw,relatime,discard 0 0\n",
        );
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].mount_point, Path::new("/media/me/My Card"));
        assert!(m[0].read_only);
        assert_eq!(m[1].fs_type, "ext4");
        assert!(!m[1].read_only);
    }

    /// A fake sysfs: sdb with partitions sdb1 and sdb2; LVM (dm-0) on sdb1;
    /// LUKS (dm-1) on dm-0; and an unrelated sdc.
    fn fake_sys() -> std::io::Result<tempfile::TempDir> {
        use std::os::unix::fs::symlink;
        let t = tempfile::tempdir()?;
        let dev = t.path().join("devices");
        let class = t.path().join("class/block");
        fs::create_dir_all(&class)?;
        for p in ["sdb/sdb1", "sdb/sdb2"] {
            fs::create_dir_all(dev.join(p).join("holders"))?;
            fs::write(dev.join(p).join("partition"), "1")?;
        }
        for d in ["sdb", "dm-0", "dm-1", "sdc"] {
            fs::create_dir_all(dev.join(d).join("holders"))?;
        }
        symlink(dev.join("dm-0"), dev.join("sdb/sdb1/holders/dm-0"))?;
        symlink(dev.join("dm-1"), dev.join("dm-0/holders/dm-1"))?;
        for (n, p) in [
            ("sdb", "sdb"),
            ("sdb1", "sdb/sdb1"),
            ("sdb2", "sdb/sdb2"),
            ("dm-0", "dm-0"),
            ("dm-1", "dm-1"),
            ("sdc", "sdc"),
        ] {
            symlink(dev.join(p), class.join(n))?;
        }
        Ok(t)
    }

    #[test]
    fn overlap_follows_partitions_and_holders() -> std::io::Result<()> {
        let t = fake_sys()?;
        let set = |n: &str| overlapping(t.path(), n).into_iter().collect::<Vec<_>>();
        // The whole disk: every partition and everything stacked on them.
        assert_eq!(set("sdb"), ["dm-0", "dm-1", "sdb", "sdb1", "sdb2"]);
        // One partition: its stack and the whole disk, but not its sibling.
        assert_eq!(set("sdb1"), ["dm-0", "dm-1", "sdb", "sdb1"]);
        assert_eq!(set("sdb2"), ["sdb", "sdb2"]);
        assert_eq!(set("sdc"), ["sdc"]);
        assert!(set("nope").is_empty());
        Ok(())
    }

    #[test]
    fn image_files_are_never_same_device() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let img = dir.path().join("card.img");
        fs::write(&img, b"x")?;
        assert_eq!(same_device(&img, dir.path()), SameDevice::No);
        // Two paths on the same local disk agree on the underlying disk (unless on tmpfs/overlayfs where maj == 0).
        let copy = dir.path().join("copy.img");
        match same_physical_disk(&img, &copy) {
            SameDevice::Yes { disk } => assert!(!disk.is_empty()),
            SameDevice::No | SameDevice::Unknown => {}
        }
        Ok(())
    }

    #[test]
    fn listing_does_not_fail() {
        // Smoke test: works on any Linux with sysfs, even with no disks.
        if Path::new(SYS_BLOCK).exists() {
            assert!(list_devices().is_ok());
        }
    }
}
