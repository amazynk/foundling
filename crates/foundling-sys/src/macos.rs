//! macOS: drives from `diskutil list -plist` and `diskutil info -plist`.
//!
//! Whole disks are read through their raw node, `/dev/rdiskN` (unbuffered,
//! and much faster than `/dev/diskN`). `Device::name` is the BSD name
//! (`disk4`), the same identifier `protect_macos` and `diskutil` use.
//!
//! APFS puts its volumes on a *synthesized* disk (`disk3`) that lives inside
//! a partition of the real one (`disk0s2`, its "physical store"). Only real
//! disks are listed; the volumes and mount points of a container are shown
//! on the partition that holds it. Disk images (`hdiutil attach`) are left
//! out, like loop devices on Linux.
//!
//! What `diskutil` doesn't say: the serial number (so a drive is recognised
//! again by model and size), the physical sector size (taken to equal the
//! logical one), and whether TRIM is on (guessed: built-in and SATA/NVMe
//! SSDs are assumed to get TRIM).
//!
//! Parsing is in pure functions, tested on captured output below.
//! Not yet run on a real Mac.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::plist::{self, Value};
use crate::{Device, DevicePartition, SameDevice, SysError, Transport, Volume};

/// Run `diskutil <args>` and parse its property list.
fn diskutil(args: &[&str]) -> Result<Value, SysError> {
    let text = crate::protect::run("diskutil", args)?;
    plist::parse(&text).map_err(|e| SysError::Io(std::io::Error::other(format!("diskutil: {e}"))))
}

pub fn list_devices() -> Result<Vec<Device>, SysError> {
    let list = diskutil(&["list", "-plist"])?;
    let mut infos = HashMap::new();
    for id in real_whole_disks(&list) {
        if let Ok(info) = diskutil(&["info", "-plist", &id]) {
            infos.insert(id, info);
        }
    }
    Ok(devices_from(&list, &infos))
}

pub fn volumes() -> Vec<Volume> {
    let Ok(list) = diskutil(&["list", "-plist"]) else { return Vec::new() };
    let mut infos = HashMap::new();
    for id in plain_volume_ids(&list) {
        if let Ok(info) = diskutil(&["info", "-plist", &id]) {
            infos.insert(id, info);
        }
    }
    volumes_from(&list, &infos)
}

/// `/dev/rdisk2s1` or `/dev/disk2s1` → `disk2s1`.
pub(crate) fn bsd_name(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let id = name.strip_prefix('r').unwrap_or(name);
    is_disk_id(id).then(|| id.to_string())
}

/// `disk4`, `disk4s1`, `disk3s3s1`.
fn is_disk_id(id: &str) -> bool {
    id.strip_prefix("disk")
        .is_some_and(|r| r.split('s').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())))
}

/// The whole disk a BSD name belongs to: `disk10s2` → `disk10`.
pub(crate) fn whole_of(id: &str) -> Option<String> {
    if !is_disk_id(id) {
        return None;
    }
    let digits = id.strip_prefix("disk")?;
    let n: String = digits.chars().take_while(char::is_ascii_digit).collect();
    (!n.is_empty()).then(|| format!("disk{n}"))
}

fn raw_path(id: &str) -> PathBuf {
    PathBuf::from(format!("/dev/r{id}"))
}

/// The number in `diskN`, for sorting `disk10` after `disk2`.
fn disk_number(id: &str) -> u64 {
    id.trim_start_matches("disk").split('s').next().and_then(|n| n.parse().ok()).unwrap_or(u64::MAX)
}

/// APFS containers are synthesized disks that name their physical stores.
fn is_synthesized(entry: &Value) -> bool {
    !entry.array("APFSPhysicalStores").is_empty()
}

/// Whole disks worth a `diskutil info`: everything but APFS containers.
fn real_whole_disks(list: &Value) -> Vec<String> {
    list.array("AllDisksAndPartitions")
        .iter()
        .filter(|e| !is_synthesized(e))
        .filter_map(|e| e.text("DeviceIdentifier"))
        .collect()
}

/// Where an APFS volume is mounted, including the sealed system snapshot
/// that macOS mounts at `/`.
fn apfs_mount_points(vol: &Value) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vol.text("MountPoint").into_iter().map(PathBuf::from).collect();
    for s in vol.array("MountedSnapshots") {
        if let Some(m) = s.text("SnapshotMountPoint") {
            out.push(m.into());
        }
    }
    out
}

/// Physical store partition (`disk0s2`) → the APFS volumes inside it.
fn containers(list: &Value) -> HashMap<String, Vec<&Value>> {
    let mut out: HashMap<String, Vec<&Value>> = HashMap::new();
    for e in list.array("AllDisksAndPartitions").iter().filter(|e| is_synthesized(e)) {
        for store in e.array("APFSPhysicalStores") {
            if let Some(id) = store.text("DeviceIdentifier") {
                out.entry(id).or_default().extend(e.array("APFSVolumes"));
            }
        }
    }
    out
}

fn transport(info: &Value) -> Transport {
    let bus = info.text("BusProtocol").unwrap_or_default().to_ascii_lowercase();
    let internal = info.bool("Internal").unwrap_or(false);
    match bus.as_str() {
        "usb" => Transport::Usb,
        "secure digital" | "sd" => Transport::Mmc,
        "sata" | "ata" | "serial ata" => Transport::Sata,
        // Thunderbolt enclosures show up as PCI-Express but aren't built in.
        "pci-express" | "pci" | "nvme" | "apple fabric" if internal => Transport::Nvme,
        "pci-express" | "pci" | "nvme" | "thunderbolt" => Transport::Usb,
        "disk image" | "virtual interface" => Transport::Virtual,
        _ => Transport::Unknown,
    }
}

/// `IORegistryEntryName` is usually "<vendor> <model> Media": take the
/// vendor from it when the model (`MediaName`) is the tail.
fn vendor(info: &Value, model: Option<&str>) -> Option<String> {
    let reg = info.text("IORegistryEntryName")?;
    let reg = reg.strip_suffix(" Media").unwrap_or(&reg).trim();
    let model = model?;
    let v = reg.strip_suffix(model)?.trim();
    (!v.is_empty()).then(|| v.to_string())
}

/// Build the device list from `diskutil list -plist` and the `diskutil
/// info -plist` of each whole disk (by BSD name).
pub(crate) fn devices_from(list: &Value, infos: &HashMap<String, Value>) -> Vec<Device> {
    let containers = containers(list);
    let empty = Value::Dict(Vec::new());
    let mut out = Vec::new();
    for e in list.array("AllDisksAndPartitions") {
        if is_synthesized(e) {
            continue;
        }
        let Some(id) = e.text("DeviceIdentifier") else { continue };
        let info = infos.get(&id).unwrap_or(&empty);
        let transport = transport(info);
        if transport == Transport::Virtual {
            continue; // a mounted disk image
        }
        let size = info.u64("Size").or_else(|| info.u64("TotalSize")).or_else(|| e.u64("Size")).unwrap_or(0);
        if size == 0 {
            continue; // an empty card reader
        }

        let mut partitions = Vec::new();
        // A file system straight on the disk, with no partition table.
        if let Some(m) = e.text("MountPoint") {
            partitions.push(DevicePartition {
                offset: Some(0),
                path: raw_path(&id),
                name: id.clone(),
                size_bytes: size,
                mount_points: vec![m.into()],
            });
        }
        for p in e.array("Partitions") {
            let Some(pid) = p.text("DeviceIdentifier") else { continue };
            let mut mount_points: Vec<PathBuf> = p.text("MountPoint").into_iter().map(PathBuf::from).collect();
            for v in containers.get(&pid).into_iter().flatten() {
                mount_points.extend(apfs_mount_points(v));
            }
            partitions.push(DevicePartition {
                offset: p.u64("PartitionMapPartitionOffset"),
                path: raw_path(&pid),
                name: pid,
                size_bytes: p.u64("Size").unwrap_or(0),
                mount_points,
            });
        }

        let model = info.text("MediaName");
        let solid = info.bool("SolidState");
        let block =
            info.u64("DeviceBlockSize").and_then(|b| u32::try_from(b).ok()).filter(|&b| b >= 512).unwrap_or(512);
        out.push(Device {
            path: raw_path(&id),
            size_bytes: size,
            vendor: vendor(info, model.as_deref()),
            model,
            serial: None,
            removable: info.bool("RemovableMedia").or_else(|| info.bool("Removable")).unwrap_or(false),
            rotational: solid.map(|s| !s),
            logical_sector_size: block,
            physical_sector_size: block,
            // macOS only TRIMs SSDs it trusts: Apple's own, and others with
            // `trimforce`. Assume a built-in or SATA/NVMe SSD gets TRIM.
            supports_discard: solid == Some(true) && matches!(transport, Transport::Nvme | Transport::Sata),
            transport,
            partitions,
            name: id,
        });
    }
    out.sort_by_key(|d| disk_number(&d.name));
    out
}

/// APFS volumes that belong to macOS itself, not to a person.
fn system_volume(name: &str) -> bool {
    ["Preboot", "Recovery", "VM", "Update", "xART", "Hardware", "iSCPreboot"].contains(&name)
        || name.ends_with(" - Data")
}

/// Partition contents that never hold a person's files.
fn plumbing(content: &str) -> bool {
    matches!(content, "EFI" | "Apple_Boot" | "Apple_APFS_ISC" | "Apple_APFS_Recovery" | "Apple_partition_map")
}

/// Partitions (and whole-disk file systems) whose label and type need a
/// `diskutil info`: everything but APFS stores and system plumbing.
fn plain_volume_ids(list: &Value) -> Vec<String> {
    let containers = containers(list);
    let mut out = Vec::new();
    for e in list.array("AllDisksAndPartitions").iter().filter(|e| !is_synthesized(e)) {
        if e.text("MountPoint").is_some() || e.text("VolumeName").is_some() {
            out.extend(e.text("DeviceIdentifier"));
        }
        for p in e.array("Partitions") {
            let Some(id) = p.text("DeviceIdentifier") else { continue };
            let content = p.text("Content").unwrap_or_default();
            if !plumbing(&content) && !containers.contains_key(&id) {
                out.push(id);
            }
        }
    }
    out
}

/// Labels and file system types: APFS volumes from the list, everything
/// else from each volume's `diskutil info -plist` (by BSD name).
pub(crate) fn volumes_from(list: &Value, infos: &HashMap<String, Value>) -> Vec<Volume> {
    let mut out = Vec::new();
    for (store, vols) in containers(list) {
        for v in vols {
            let Some(name) = v.text("VolumeName") else { continue };
            if !system_volume(&name) {
                out.push(Volume { on: store.clone(), label: Some(name), fs_type: Some("apfs".into()) });
            }
        }
    }
    for id in plain_volume_ids(list) {
        let Some(info) = infos.get(&id) else { continue };
        let label = info.text("VolumeName");
        let fs_type = info.text("FilesystemType");
        if label.is_some() || fs_type.is_some() {
            out.push(Volume { on: id, label, fs_type });
        }
    }
    out.sort_by(|a, b| (disk_number(&a.on), &a.on, &a.label).cmp(&(disk_number(&b.on), &b.on, &b.label)));
    out
}

/// The real disks a volume or disk sits on, from its `diskutil info`:
/// APFS volumes resolve through their physical stores.
pub(crate) fn physical_disks(info: &Value) -> Vec<String> {
    let mut out: Vec<String> = info
        .array("APFSPhysicalStores")
        .iter()
        .filter_map(|s| s.text("APFSPhysicalStore").or_else(|| s.text("DeviceIdentifier")))
        .filter_map(|s| whole_of(&s))
        .collect();
    if out.is_empty() {
        out.extend(info.text("ParentWholeDisk").or_else(|| info.text("DeviceIdentifier")).and_then(|d| whole_of(&d)));
    }
    out.sort();
    out.dedup();
    out
}

/// The device node holding `path`, from `df -P <path>`
/// (`/dev/disk3s5  965595304 … /System/Volumes/Data`). `None` for things
/// that aren't disks (network shares, `devfs`).
pub(crate) fn parse_df_device(text: &str) -> Option<String> {
    let line = text.lines().skip(1).find(|l| !l.trim().is_empty())?;
    let dev = line.split_whitespace().next()?;
    bsd_name(Path::new(dev)).filter(|_| dev.starts_with("/dev/"))
}

pub(crate) fn disks_of_id(id: &str) -> Vec<String> {
    diskutil(&["info", "-plist", id]).map(|i| physical_disks(&i)).unwrap_or_default()
}

/// The APFS reader puts each volume under its own name. Ask about the
/// actual mount containing the folder, including firmlinks under /Users.
/// Look up partition offsets here, outside the periodic device poll.
pub fn folder_volume(path: &Path, part: &DevicePartition) -> (Option<u64>, Option<String>) {
    let offset =
        part.offset.or_else(|| diskutil(&["info", "-plist", &part.name]).ok()?.u64("PartitionMapPartitionOffset"));
    let name = crate::protect::run("df", &["-P", &path.to_string_lossy()])
        .ok()
        .and_then(|df| parse_df_device(&df))
        .and_then(|id| diskutil(&["info", "-plist", &id]).ok())
        .filter(|i| !i.array("APFSPhysicalStores").is_empty())
        .and_then(|i| i.text("VolumeName"));
    (offset, name)
}

fn disks_for_path(path: &Path) -> Result<Vec<String>, SameDevice> {
    let mut p = path.to_path_buf();
    while std::fs::metadata(&p).is_err() {
        if !p.pop() {
            return Err(SameDevice::Unknown);
        }
    }
    if crate::is_device(&p) {
        let Some(id) = bsd_name(&p) else { return Err(SameDevice::Unknown) };
        let d = disks_of_id(&id);
        return if d.is_empty() { Err(SameDevice::Unknown) } else { Ok(d) };
    }
    let Ok(df) = crate::protect::run("df", &["-P", &p.to_string_lossy()]) else { return Err(SameDevice::Unknown) };
    let Some(id) = parse_df_device(&df) else {
        return Err(SameDevice::No); // a network share or similar: no disk behind it
    };
    let d = disks_of_id(&id);
    if d.is_empty() { Err(SameDevice::Unknown) } else { Ok(d) }
}

pub fn same_physical_disk(a: &Path, b: &Path) -> SameDevice {
    let da = match disks_for_path(a) {
        Ok(d) => d,
        Err(res) => return res,
    };
    let db = match disks_for_path(b) {
        Ok(d) => d,
        Err(res) => return res,
    };
    match da.iter().find(|d| db.contains(d)) {
        Some(d) => SameDevice::Yes { disk: d.clone() },
        None => SameDevice::No,
    }
}

pub fn same_device(source: &Path, output_dir: &Path) -> SameDevice {
    if std::fs::metadata(source).is_err() {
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

    /// `diskutil list -plist` on an Apple Silicon MacBook Pro (macOS 14)
    /// with a camera card in the built-in reader, a USB stick formatted
    /// without a partition table, and a mounted disk image. Trimmed of
    /// keys Foundling doesn't read (DiskUUID, VolumeUUID, CapacityInUse…).
    pub(crate) const LIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AllDisks</key>
	<array>
		<string>disk0</string>
		<string>disk0s1</string>
		<string>disk0s2</string>
		<string>disk0s3</string>
		<string>disk1</string>
		<string>disk1s1</string>
		<string>disk3</string>
		<string>disk3s1</string>
		<string>disk3s2</string>
		<string>disk3s3</string>
		<string>disk3s3s1</string>
		<string>disk3s5</string>
		<string>disk3s6</string>
		<string>disk4</string>
		<string>disk4s1</string>
		<string>disk5</string>
		<string>disk6</string>
		<string>disk6s1</string>
	</array>
	<key>AllDisksAndPartitions</key>
	<array>
		<dict>
			<key>Content</key>
			<string>GUID_partition_scheme</string>
			<key>DeviceIdentifier</key>
			<string>disk0</string>
			<key>OSInternal</key>
			<false/>
			<key>Partitions</key>
			<array>
				<dict>
					<key>Content</key>
					<string>Apple_APFS_ISC</string>
					<key>DeviceIdentifier</key>
					<string>disk0s1</string>
					<key>Size</key>
					<integer>524288000</integer>
				</dict>
				<dict>
					<key>Content</key>
					<string>Apple_APFS</string>
					<key>DeviceIdentifier</key>
					<string>disk0s2</string>
					<key>Size</key>
					<integer>494384795648</integer>
				</dict>
				<dict>
					<key>Content</key>
					<string>Apple_APFS_Recovery</string>
					<key>DeviceIdentifier</key>
					<string>disk0s3</string>
					<key>Size</key>
					<integer>5368664064</integer>
				</dict>
			</array>
			<key>Size</key>
			<integer>500277790720</integer>
		</dict>
		<dict>
			<key>APFSPhysicalStores</key>
			<array>
				<dict>
					<key>DeviceIdentifier</key>
					<string>disk0s1</string>
				</dict>
			</array>
			<key>APFSVolumes</key>
			<array>
				<dict>
					<key>DeviceIdentifier</key>
					<string>disk1s1</string>
					<key>MountPoint</key>
					<string>/System/Volumes/iSCPreboot</string>
					<key>OSInternal</key>
					<false/>
					<key>Size</key>
					<integer>524288000</integer>
					<key>VolumeName</key>
					<string>iSCPreboot</string>
				</dict>
			</array>
			<key>Content</key>
			<string>EF57347C-0000-11AA-AA11-00306543ECAC</string>
			<key>DeviceIdentifier</key>
			<string>disk1</string>
			<key>OSInternal</key>
			<false/>
			<key>Partitions</key>
			<array/>
			<key>Size</key>
			<integer>524288000</integer>
		</dict>
		<dict>
			<key>APFSPhysicalStores</key>
			<array>
				<dict>
					<key>DeviceIdentifier</key>
					<string>disk0s2</string>
				</dict>
			</array>
			<key>APFSVolumes</key>
			<array>
				<dict>
					<key>DeviceIdentifier</key>
					<string>disk3s1</string>
					<key>MountPoint</key>
					<string>/System/Volumes/Data</string>
					<key>OSInternal</key>
					<false/>
					<key>Size</key>
					<integer>494384795648</integer>
					<key>VolumeName</key>
					<string>Macintosh HD - Data</string>
				</dict>
				<dict>
					<key>DeviceIdentifier</key>
					<string>disk3s2</string>
					<key>MountPoint</key>
					<string>/System/Volumes/Preboot</string>
					<key>OSInternal</key>
					<false/>
					<key>Size</key>
					<integer>494384795648</integer>
					<key>VolumeName</key>
					<string>Preboot</string>
				</dict>
				<dict>
					<key>DeviceIdentifier</key>
					<string>disk3s3</string>
					<key>MountedSnapshots</key>
					<array>
						<dict>
							<key>Sealed</key>
							<string>Yes</string>
							<key>SnapshotBSD</key>
							<string>disk3s3s1</string>
							<key>SnapshotMountPoint</key>
							<string>/</string>
							<key>SnapshotName</key>
							<string>com.apple.os.update-6C1E1A0B</string>
						</dict>
					</array>
					<key>OSInternal</key>
					<false/>
					<key>Size</key>
					<integer>494384795648</integer>
					<key>VolumeName</key>
					<string>Macintosh HD</string>
				</dict>
				<dict>
					<key>DeviceIdentifier</key>
					<string>disk3s6</string>
					<key>MountPoint</key>
					<string>/System/Volumes/VM</string>
					<key>OSInternal</key>
					<false/>
					<key>Size</key>
					<integer>494384795648</integer>
					<key>VolumeName</key>
					<string>VM</string>
				</dict>
			</array>
			<key>Content</key>
			<string>EF57347C-0000-11AA-AA11-00306543ECAC</string>
			<key>DeviceIdentifier</key>
			<string>disk3</string>
			<key>OSInternal</key>
			<false/>
			<key>Partitions</key>
			<array/>
			<key>Size</key>
			<integer>494384795648</integer>
		</dict>
		<dict>
			<key>Content</key>
			<string>FDisk_partition_scheme</string>
			<key>DeviceIdentifier</key>
			<string>disk4</string>
			<key>OSInternal</key>
			<false/>
			<key>Partitions</key>
			<array>
				<dict>
					<key>Content</key>
					<string>Windows_NTFS</string>
					<key>DeviceIdentifier</key>
					<string>disk4s1</string>
					<key>MountPoint</key>
					<string>/Volumes/EOS_DIGITAL</string>
					<key>Size</key>
					<integer>63847792640</integer>
					<key>VolumeName</key>
					<string>EOS_DIGITAL</string>
				</dict>
			</array>
			<key>Size</key>
			<integer>63864569856</integer>
		</dict>
		<dict>
			<key>Content</key>
			<string></string>
			<key>DeviceIdentifier</key>
			<string>disk5</string>
			<key>MountPoint</key>
			<string>/Volumes/NO NAME</string>
			<key>OSInternal</key>
			<false/>
			<key>Size</key>
			<integer>15938355200</integer>
			<key>VolumeName</key>
			<string>NO NAME</string>
		</dict>
		<dict>
			<key>Content</key>
			<string>GUID_partition_scheme</string>
			<key>DeviceIdentifier</key>
			<string>disk6</string>
			<key>OSInternal</key>
			<false/>
			<key>Partitions</key>
			<array>
				<dict>
					<key>Content</key>
					<string>Apple_HFS</string>
					<key>DeviceIdentifier</key>
					<string>disk6s1</string>
					<key>MountPoint</key>
					<string>/Volumes/Firefox</string>
					<key>Size</key>
					<integer>209715200</integer>
					<key>VolumeName</key>
					<string>Firefox</string>
				</dict>
			</array>
			<key>Size</key>
			<integer>209756160</integer>
		</dict>
	</array>
	<key>VolumesFromDisks</key>
	<array>
		<string>Macintosh HD - Data</string>
		<string>EOS_DIGITAL</string>
		<string>NO NAME</string>
		<string>Firefox</string>
	</array>
	<key>WholeDisks</key>
	<array>
		<string>disk0</string>
		<string>disk1</string>
		<string>disk3</string>
		<string>disk4</string>
		<string>disk5</string>
		<string>disk6</string>
	</array>
</dict>
</plist>
"#;

    /// `diskutil info -plist <disk>`, trimmed to the keys that matter plus
    /// a few neighbours, as printed by macOS 14.
    fn info(bus: &str, media: &str, reg: &str, extra: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AESHardware</key>
	<false/>
	<key>Bootable</key>
	<false/>
	<key>BusProtocol</key>
	<string>{bus}</string>
	<key>CanBeMadeBootable</key>
	<false/>
	<key>IORegistryEntryName</key>
	<string>{reg}</string>
	<key>MediaName</key>
	<string>{media}</string>
	<key>MediaType</key>
	<string>Generic</string>
	<key>MountPoint</key>
	<string></string>
	<key>SMARTStatus</key>
	<string>Not Supported</string>
	<key>VirtualOrPhysical</key>
	<string>Physical</string>
	<key>WholeDisk</key>
	<true/>
	<key>Writable</key>
	<true/>
{extra}
</dict>
</plist>
"#
        )
    }

    fn infos() -> Result<HashMap<String, Value>, String> {
        let mut m = HashMap::new();
        m.insert(
            "disk0".to_string(),
            plist::parse(&info(
                "Apple Fabric",
                "APPLE SSD AP0512Z",
                "APPLE SSD AP0512Z Media",
                "\t<key>DeviceBlockSize</key>\n\t<integer>4096</integer>\n\
                 \t<key>Internal</key>\n\t<true/>\n\
                 \t<key>Removable</key>\n\t<false/>\n\t<key>RemovableMedia</key>\n\t<false/>\n\
                 \t<key>Size</key>\n\t<integer>500277790720</integer>\n\
                 \t<key>SolidState</key>\n\t<true/>\n\
                 \t<key>TotalSize</key>\n\t<integer>500277790720</integer>",
            ))?,
        );
        m.insert(
            "disk4".to_string(),
            plist::parse(&info(
                "Secure Digital",
                "SDXC Reader",
                "SDXC Reader Media",
                "\t<key>DeviceBlockSize</key>\n\t<integer>512</integer>\n\
                 \t<key>Ejectable</key>\n\t<true/>\n\
                 \t<key>Internal</key>\n\t<true/>\n\
                 \t<key>Removable</key>\n\t<true/>\n\t<key>RemovableMedia</key>\n\t<true/>\n\
                 \t<key>Size</key>\n\t<integer>63864569856</integer>",
            ))?,
        );
        m.insert(
            "disk5".to_string(),
            plist::parse(&info(
                "USB",
                "Ultra Fit",
                "SanDisk Ultra Fit Media",
                "\t<key>DeviceBlockSize</key>\n\t<integer>512</integer>\n\
                 \t<key>Ejectable</key>\n\t<true/>\n\
                 \t<key>Internal</key>\n\t<false/>\n\
                 \t<key>Removable</key>\n\t<true/>\n\t<key>RemovableMedia</key>\n\t<true/>\n\
                 \t<key>Size</key>\n\t<integer>15938355200</integer>",
            ))?,
        );
        m.insert(
            "disk6".to_string(),
            plist::parse(&info(
                "Disk Image",
                "Disk Image",
                "Apple Disk Image Media",
                "\t<key>DeviceBlockSize</key>\n\t<integer>512</integer>\n\
                 \t<key>Internal</key>\n\t<false/>\n\
                 \t<key>Size</key>\n\t<integer>209756160</integer>",
            ))?,
        );
        Ok(m)
    }

    #[test]
    fn lists_real_disks_only() -> Result<(), String> {
        let list = plist::parse(LIST)?;
        assert_eq!(real_whole_disks(&list), ["disk0", "disk4", "disk5", "disk6"]);
        let devs = devices_from(&list, &infos()?);
        let names: Vec<&str> = devs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["disk0", "disk4", "disk5"], "APFS containers and the disk image are left out");

        let ssd = &devs[0];
        assert_eq!(ssd.path, Path::new("/dev/rdisk0"));
        assert_eq!(ssd.transport, Transport::Nvme);
        assert_eq!(ssd.rotational, Some(false));
        assert!(ssd.supports_discard && !ssd.removable);
        assert_eq!(ssd.logical_sector_size, 4096);
        assert_eq!(ssd.model.as_deref(), Some("APPLE SSD AP0512Z"));
        assert_eq!(ssd.vendor, None);
        assert_eq!(ssd.partitions.len(), 3);
        // The APFS container's mount points show on its physical store.
        assert_eq!(ssd.partitions[1].name, "disk0s2");
        assert_eq!(ssd.partitions[1].path, Path::new("/dev/rdisk0s2"));
        assert!(ssd.partitions[1].mount_points.contains(&PathBuf::from("/")));
        assert!(ssd.partitions[1].mount_points.contains(&PathBuf::from("/System/Volumes/Data")));
        assert!(ssd.is_mounted());

        let card = &devs[1];
        assert_eq!(card.transport, Transport::Mmc);
        assert!(card.removable && !card.supports_discard);
        assert_eq!(card.rotational, None);
        assert_eq!(card.size_bytes, 63_864_569_856);
        assert_eq!(card.partitions[0].mount_points, [PathBuf::from("/Volumes/EOS_DIGITAL")]);

        let stick = &devs[2];
        assert_eq!(stick.transport, Transport::Usb);
        assert_eq!(stick.vendor.as_deref(), Some("SanDisk"));
        assert_eq!(stick.model.as_deref(), Some("Ultra Fit"));
        // No partition table: the whole disk is the volume.
        assert_eq!(stick.partitions.len(), 1);
        assert_eq!(stick.partitions[0].name, "disk5");
        assert_eq!(stick.partitions[0].mount_points, [PathBuf::from("/Volumes/NO NAME")]);
        Ok(())
    }

    #[test]
    fn missing_info_still_lists_the_disk() -> Result<(), String> {
        let list = plist::parse(LIST)?;
        let devs = devices_from(&list, &HashMap::new());
        // Without `diskutil info` the image can't be told apart; that's fine.
        assert_eq!(devs.len(), 4);
        assert!(devs.iter().all(|d| d.transport == Transport::Unknown && d.logical_sector_size == 512));
        Ok(())
    }

    #[test]
    fn volume_labels_and_types() -> Result<(), String> {
        let list = plist::parse(LIST)?;
        assert_eq!(plain_volume_ids(&list), ["disk4s1", "disk5", "disk6s1"]);
        let vol_info = |label: &str, fs: &str| {
            plist::parse(&format!(
                "<plist version=\"1.0\"><dict><key>FilesystemName</key><string>x</string>\
                 <key>FilesystemType</key><string>{fs}</string>\
                 <key>VolumeName</key><string>{label}</string></dict></plist>"
            ))
        };
        let mut infos = HashMap::new();
        infos.insert("disk4s1".to_string(), vol_info("EOS_DIGITAL", "exfat")?);
        infos.insert("disk5".to_string(), vol_info("NO NAME", "msdos")?);
        let v = volumes_from(&list, &infos);
        let got: Vec<(&str, Option<&str>, Option<&str>)> =
            v.iter().map(|v| (v.on.as_str(), v.label.as_deref(), v.fs_type.as_deref())).collect();
        assert_eq!(
            got,
            [
                ("disk0s2", Some("Macintosh HD"), Some("apfs")),
                ("disk4s1", Some("EOS_DIGITAL"), Some("exfat")),
                ("disk5", Some("NO NAME"), Some("msdos")),
            ]
        );
        Ok(())
    }

    #[test]
    fn names_and_paths() {
        assert_eq!(bsd_name(Path::new("/dev/rdisk2s1")).as_deref(), Some("disk2s1"));
        assert_eq!(bsd_name(Path::new("/dev/disk10")).as_deref(), Some("disk10"));
        assert_eq!(bsd_name(Path::new("/Users/me/card.img")), None);
        assert_eq!(bsd_name(Path::new("/dev/diskette")), None);
        assert_eq!(whole_of("disk10s2").as_deref(), Some("disk10"));
        assert_eq!(whole_of("disk3s3s1").as_deref(), Some("disk3"));
        assert_eq!(whole_of("disk3s"), None);
        assert_eq!(whole_of("disk3foo"), None);
        assert_eq!(whole_of("nope"), None);
        assert!(disk_number("disk2") < disk_number("disk10"));
    }

    // This integration test queries the host with df and diskutil. The
    // captured-output tests in this module run on every platform.
    #[cfg(target_os = "macos")]
    #[test]
    fn same_physical_disk_detects_files_on_same_disk() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("broken.mp4");
        let b = dir.path().join("repaired.mp4");
        std::fs::write(&a, b"x")?;
        assert_eq!(same_device(&a, dir.path()), SameDevice::No);
        assert!(matches!(same_physical_disk(&a, &b), SameDevice::Yes { .. }));
        Ok(())
    }

    #[test]
    fn physical_disks_through_apfs() -> Result<(), String> {
        // `diskutil info -plist disk3s1` (the Data volume), trimmed.
        let data = plist::parse(
            "<plist version=\"1.0\"><dict>\
             <key>APFSContainerReference</key><string>disk3</string>\
             <key>APFSPhysicalStores</key><array><dict>\
             <key>APFSPhysicalStore</key><string>disk0s2</string></dict></array>\
             <key>DeviceIdentifier</key><string>disk3s1</string>\
             <key>ParentWholeDisk</key><string>disk3</string>\
             </dict></plist>",
        )?;
        assert_eq!(physical_disks(&data), ["disk0"]);
        let card = plist::parse(
            "<plist version=\"1.0\"><dict>\
             <key>DeviceIdentifier</key><string>disk4s1</string>\
             <key>ParentWholeDisk</key><string>disk4</string>\
             </dict></plist>",
        )?;
        assert_eq!(physical_disks(&card), ["disk4"]);
        Ok(())
    }

    #[test]
    fn df_device() {
        let t = "Filesystem   512-blocks      Used Available Capacity  Mounted on\n\
                 /dev/disk3s5  965595304 412345678 553249626    43%    /System/Volumes/Data\n";
        assert_eq!(parse_df_device(t).as_deref(), Some("disk3s5"));
        let share = "Filesystem 512-blocks Used Available Capacity Mounted on\n\
                     //me@nas/photos 100 50 50 50% /Volumes/photos\n";
        assert_eq!(parse_df_device(share), None);
        let home = "Filesystem 512-blocks Used Available Capacity Mounted on\nmap auto_home 0 0 0 100% /System/Volumes/Data/home\n";
        assert_eq!(parse_df_device(home), None);
    }
}
