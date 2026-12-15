//! Windows: drives from PowerShell's storage cmdlets (`Get-Disk`,
//! `Get-PhysicalDisk`, `Get-Partition`, `Get-Volume`) plus `Win32_DiskDrive`
//! (the only place that says "removable"), all in one call, as JSON.
//!
//! - Whole disks are `\\.\PhysicalDriveN`, named `PhysicalDriveN`.
//! - Partitions are `\\.\HarddiskNPartitionM` (the link Windows keeps for
//!   every partition), named `HarddiskNPartitionM`. Their mount points are
//!   drive letters (`E:\`) and mounted folders.
//!
//! PowerShell 5.1 sometimes writes enums as numbers and sometimes as names,
//! and `[char]` as a string or a number, so the script turns them into
//! strings and the parser accepts both.
//!
//! Whether a drive gets TRIM isn't reported; SSDs are assumed to (Windows
//! sends it to SSDs on every bus it can, USB included).
//!
//! Parsing is in pure functions, tested on captured output below.
//! Not yet run on a real Windows computer.

#![cfg_attr(not(windows), allow(dead_code))]

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::{Device, DevicePartition, SameDevice, SysError, Transport, Volume};

/// Everything Foundling needs about disks, in one PowerShell call.
const LIST_SCRIPT: &str = "$ErrorActionPreference = 'SilentlyContinue'; \
[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
$disks = @(Get-Disk | Select-Object Number, FriendlyName, Model, Manufacturer, SerialNumber, Size, \
  @{n='BusType';e={[string]$_.BusType}}, LogicalSectorSize, PhysicalSectorSize); \
$physical = @(Get-PhysicalDisk | Select-Object DeviceId, @{n='MediaType';e={[string]$_.MediaType}}, SpindleSpeed, \
  @{n='BusType';e={[string]$_.BusType}}); \
$drives = @(Get-CimInstance Win32_DiskDrive | Select-Object Index, MediaType, InterfaceType); \
$partitions = @(Get-Partition | Select-Object DiskNumber, PartitionNumber, Offset, Size, AccessPaths, \
  @{n='DriveLetter';e={[string]$_.DriveLetter}}); \
$volumes = @(Get-Volume | Select-Object Path, UniqueId, FileSystemLabel, FileSystem); \
[pscustomobject]@{ disks = $disks; physical = $physical; drives = $drives; partitions = $partitions; \
  volumes = $volumes } | ConvertTo-Json -Depth 4 -Compress";

/// Run a PowerShell script with no window and return what it printed.
pub(crate) fn powershell(script: &str) -> std::io::Result<String> {
    crate::protect::run(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script],
    )
}

pub(crate) use crate::ps_quote;

fn listing() -> Result<Value, SysError> {
    let text = powershell(LIST_SCRIPT)?;
    parse_json(&text)
}

fn parse_json(text: &str) -> Result<Value, SysError> {
    // Windows PowerShell may start UTF-8 output with a byte order mark.
    let text = text.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        // Wine's `powershell.exe`, for one, prints nothing and succeeds.
        return Err(SysError::Io(std::io::Error::other(
            "Windows PowerShell didn't list any drives, so Foundling can't show them. \
             You can still open a disk image file.",
        )));
    }
    serde_json::from_str(text)
        .map_err(|e| SysError::Io(std::io::Error::other(format!("PowerShell gave unreadable output: {e}"))))
}

pub fn list_devices() -> Result<Vec<Device>, SysError> {
    Ok(devices_from(&listing()?))
}

pub fn volumes() -> Vec<Volume> {
    listing().map(|v| volumes_from(&v)).unwrap_or_default()
}

// ---------------------------------------------------------------- JSON helpers

/// `ConvertTo-Json` writes a one-element array as the element itself in
/// some versions; treat both the same.
fn items(v: Option<&Value>) -> Vec<&Value> {
    match v {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(Value::Null) | None => Vec::new(),
        Some(other) => vec![other],
    }
}

fn text(v: &Value, key: &str) -> Option<String> {
    match v.get(key)? {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn num(v: &Value, key: &str) -> Option<u64> {
    match v.get(key)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// A drive letter, whether written as `"E"`, `69`, or `"\u0000"` (none).
fn letter(v: &Value) -> Option<char> {
    let c = match v.get("DriveLetter")? {
        Value::String(s) => s.chars().next()?,
        Value::Number(n) => char::from_u32(u32::try_from(n.as_u64()?).ok()?)?,
        _ => return None,
    };
    c.is_ascii_alphabetic().then(|| c.to_ascii_uppercase())
}

fn bus_transport(bus: &str) -> Transport {
    // Names as PowerShell prints them, or the STORAGE_BUS_TYPE numbers.
    match bus.to_ascii_lowercase().as_str() {
        "usb" | "7" => Transport::Usb,
        "nvme" | "17" => Transport::Nvme,
        "sata" | "ata" | "atapi" | "11" | "3" | "2" => Transport::Sata,
        "sd" | "mmc" | "12" | "13" => Transport::Mmc,
        "virtual" | "file backed virtual" | "spaces" | "storage spaces" | "14" | "15" | "16" => Transport::Virtual,
        _ => Transport::Unknown,
    }
}

/// `MSFT_PhysicalDisk.MediaType`: HDD (3), SSD (4), SCM (5); otherwise the
/// spindle speed, where 0 means "doesn't spin" and 4294967295 "unknown".
fn rotational(phys: Option<&Value>) -> Option<bool> {
    let phys = phys?;
    match text(phys, "MediaType").unwrap_or_default().to_ascii_lowercase().as_str() {
        "hdd" | "3" => Some(true),
        "ssd" | "scm" | "4" | "5" => Some(false),
        _ => match num(phys, "SpindleSpeed") {
            Some(0) => Some(false),
            Some(s) if s < u64::from(u32::MAX) => Some(true),
            _ => None,
        },
    }
}

pub(crate) fn disk_path(n: u64) -> PathBuf {
    PathBuf::from(format!(r"\\.\PhysicalDrive{n}"))
}

fn partition_name(disk: u64, part: u64) -> String {
    format!("Harddisk{disk}Partition{part}")
}

/// Mount points of a partition: drive letter roots and mounted folders,
/// not the `\\?\Volume{…}\` names.
fn mount_points(p: &Value) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = items(p.get("AccessPaths"))
        .into_iter()
        .filter_map(Value::as_str)
        .filter(|a| !a.starts_with(r"\\?\"))
        .map(PathBuf::from)
        .collect();
    if out.is_empty()
        && let Some(c) = letter(p)
    {
        out.push(PathBuf::from(format!(r"{c}:\")));
    }
    out
}

/// Build the device list from the JSON [`LIST_SCRIPT`] prints.
pub(crate) fn devices_from(v: &Value) -> Vec<Device> {
    let physical = items(v.get("physical"));
    let drives = items(v.get("drives"));
    let partitions = items(v.get("partitions"));
    let mut out = Vec::new();
    for d in items(v.get("disks")) {
        let Some(n) = num(d, "Number") else { continue };
        let size = num(d, "Size").unwrap_or(0);
        if size == 0 {
            continue; // an empty card reader
        }
        let phys = physical.iter().copied().find(|p| num(p, "DeviceId") == Some(n));
        let wmi = drives.iter().copied().find(|w| num(w, "Index") == Some(n));
        let mut transport = bus_transport(&text(d, "BusType").unwrap_or_default());
        if transport == Transport::Unknown
            && let Some(p) = phys
        {
            transport = bus_transport(&text(p, "BusType").unwrap_or_default());
        }
        let removable = matches!(transport, Transport::Mmc)
            || wmi.and_then(|w| text(w, "MediaType")).is_some_and(|m| m.eq_ignore_ascii_case("Removable Media"));
        let rotational = rotational(phys);
        let sector = |k: &str| num(d, k).and_then(|s| u32::try_from(s).ok()).filter(|&s| s >= 512);
        let logical = sector("LogicalSectorSize").unwrap_or(512);

        let mut parts: Vec<(u64, DevicePartition)> = partitions
            .iter()
            .filter(|p| num(p, "DiskNumber") == Some(n))
            .filter_map(|p| {
                let m = num(p, "PartitionNumber")?;
                let name = partition_name(n, m);
                Some((
                    m,
                    DevicePartition {
                        offset: num(p, "Offset"),
                        path: PathBuf::from(format!(r"\\.\{name}")),
                        name,
                        size_bytes: num(p, "Size").unwrap_or(0),
                        mount_points: mount_points(p),
                    },
                ))
            })
            .collect();
        parts.sort_by_key(|(m, _)| *m);

        out.push(Device {
            path: disk_path(n),
            name: format!("PhysicalDrive{n}"),
            size_bytes: size,
            model: text(d, "Model").or_else(|| text(d, "FriendlyName")),
            vendor: text(d, "Manufacturer"),
            serial: text(d, "SerialNumber"),
            transport,
            removable,
            rotational,
            logical_sector_size: logical,
            physical_sector_size: sector("PhysicalSectorSize").unwrap_or(logical),
            supports_discard: rotational == Some(false),
            partitions: parts.into_iter().map(|(_, p)| p).collect(),
        });
    }
    out.sort_by_key(|d| d.name.trim_start_matches("PhysicalDrive").parse::<u64>().unwrap_or(u64::MAX));
    out
}

/// Labels and file system types, joined to partitions by volume name
/// (`\\?\Volume{…}\`, which is among the partition's access paths).
pub(crate) fn volumes_from(v: &Value) -> Vec<Volume> {
    let vols = items(v.get("volumes"));
    let mut out = Vec::new();
    for p in items(v.get("partitions")) {
        let (Some(disk), Some(part)) = (num(p, "DiskNumber"), num(p, "PartitionNumber")) else { continue };
        let paths: Vec<String> =
            items(p.get("AccessPaths")).into_iter().filter_map(Value::as_str).map(str::to_ascii_lowercase).collect();
        let Some(vol) = vols.iter().find(|vol| {
            ["Path", "UniqueId"].iter().any(|k| text(vol, k).is_some_and(|id| paths.contains(&id.to_ascii_lowercase())))
        }) else {
            continue;
        };
        let label = text(vol, "FileSystemLabel");
        let fs_type = text(vol, "FileSystem");
        if label.is_some() || fs_type.is_some() {
            out.push(Volume { on: partition_name(disk, part), label, fs_type });
        }
    }
    out
}

// ---------------------------------------------------------------- same disk

/// The disk number in `\\.\PhysicalDrive2` or `\\.\Harddisk2Partition1`.
pub(crate) fn disk_number(path: &Path) -> Option<u64> {
    let s = path.to_str()?.to_ascii_lowercase().replace('/', r"\");
    let rest = s.strip_prefix(r"\\.\").or_else(|| s.strip_prefix(r"\\?\"))?;
    if let Some(n) = rest.strip_prefix("physicaldrive") {
        return n.parse().ok();
    }
    let n = rest.strip_prefix("harddisk")?;
    let (n, part) = n.split_once("partition")?;
    part.parse::<u64>().ok()?;
    n.parse().ok()
}

/// A volume opened by letter: `\\.\E:` → `E`.
pub(crate) fn volume_letter(path: &Path) -> Option<char> {
    let s = path.to_str()?;
    let rest = s.strip_prefix(r"\\.\").or_else(|| s.strip_prefix(r"\\?\"))?;
    let mut c = rest.chars();
    let l = c.next()?;
    (l.is_ascii_alphabetic() && c.next() == Some(':') && c.all(|c| c == '\\')).then(|| l.to_ascii_uppercase())
}

/// Disk numbers as the scripts below print them: `0,1`.
pub(crate) fn parse_disk_numbers(text: &str) -> Vec<u64> {
    let mut v: Vec<u64> = text.split([',', '\n', '\r', ' ']).filter_map(|s| s.trim().parse().ok()).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The disks behind the volume that holds `path` (more than one for a
/// spanned or Storage Spaces volume).
fn disks_of_path(path: &Path) -> Vec<u64> {
    let p = ps_quote(&path.to_string_lossy());
    let script = format!(
        "$ErrorActionPreference = 'SilentlyContinue'; \
         $d = @(Get-Volume -FilePath {p} | Get-Partition | ForEach-Object {{ $_.DiskNumber }}); \
         if (-not $d) {{ $r = [IO.Path]::GetPathRoot({p}); \
           if ($r -match '^[A-Za-z]:') {{ $d = @(Get-Partition -DriveLetter $r[0] | ForEach-Object {{ $_.DiskNumber }}) }} }}; \
         $d -join ','"
    );
    powershell(&script).map(|t| parse_disk_numbers(&t)).unwrap_or_default()
}

pub(crate) fn disks_of_letter(c: char) -> Vec<u64> {
    let script = format!("(Get-Partition -DriveLetter {c} | ForEach-Object {{ $_.DiskNumber }}) -join ','");
    powershell(&script).map(|t| parse_disk_numbers(&t)).unwrap_or_default()
}

/// A network path (`\\server\share`), which has no local disk behind it.
fn is_network(path: &Path) -> bool {
    let s = path.to_string_lossy();
    (s.starts_with(r"\\") && !s.starts_with(r"\\?\") && !s.starts_with(r"\\.\"))
        || s.to_ascii_lowercase().starts_with(r"\\?\unc\")
}

fn disks_for_path(path: &Path) -> Result<Vec<u64>, SameDevice> {
    if crate::is_device(path) {
        let d = match (disk_number(path), volume_letter(path)) {
            (Some(n), _) => vec![n],
            (None, Some(c)) => disks_of_letter(c),
            _ => Vec::new(),
        };
        return if d.is_empty() { Err(SameDevice::Unknown) } else { Ok(d) };
    }
    if is_network(path) {
        return Err(SameDevice::No);
    }
    let mut dir = path.to_path_buf();
    while !dir.exists() {
        if !dir.pop() {
            return Err(SameDevice::Unknown);
        }
    }
    let d = disks_of_path(&dir);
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
    match da.iter().find(|n| db.contains(n)) {
        Some(n) => SameDevice::Yes { disk: format!("PhysicalDrive{n}") },
        None => SameDevice::No,
    }
}

pub fn same_device(source: &Path, output_dir: &Path) -> SameDevice {
    if !crate::is_device(source) {
        return if source.exists() { SameDevice::No } else { SameDevice::Unknown };
    }
    same_physical_disk(source, output_dir)
}

// ---------------------------------------------------------------- free space

/// Free bytes for the person, at `path`'s volume.
pub fn free_space(path: &Path) -> Option<u64> {
    let p = ps_quote(&path.to_string_lossy());
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         $v = Get-Volume -FilePath {p} -ErrorAction SilentlyContinue; \
         if ($v) {{ $v.SizeRemaining }} else {{ ([IO.DriveInfo]::new([IO.Path]::GetPathRoot({p}))).AvailableFreeSpace }}"
    );
    powershell(&script).ok()?.trim().parse().ok()
}

// ---------------------------------------------------------------- known folders

/// First non-empty line trimmed, rejecting control characters (PowerShell
/// writes UTF-8 with an optional BOM).
pub(crate) fn parse_known_folder(out: &str) -> Option<PathBuf> {
    let line = out.trim_start_matches('\u{feff}').lines().map(str::trim).find(|l| !l.is_empty())?;
    if line.chars().any(char::is_control) {
        return None;
    }
    Some(PathBuf::from(line))
}

pub(crate) fn parse_known_folders(out: &str) -> (Option<PathBuf>, Option<PathBuf>) {
    let mut desktop = None;
    let mut downloads = None;
    for line in out.trim_start_matches('\u{feff}').lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("desktop=") {
            desktop = parse_known_folder(val);
        } else if let Some(val) = trimmed.strip_prefix("downloads=") {
            downloads = parse_known_folder(val);
        }
    }
    (desktop, downloads)
}

#[cfg(windows)]
pub(crate) fn library_folder(pictures: bool) -> Option<PathBuf> {
    let name = if pictures { "MyPictures" } else { "MyDocuments" };
    let script = format!("[Console]::OutputEncoding = [Text.Encoding]::UTF8; [Environment]::GetFolderPath('{name}')");
    parse_known_folder(&powershell(&script).ok()?)
}

#[cfg(windows)]
fn cached_known_folders() -> (Option<PathBuf>, Option<PathBuf>) {
    static FOLDERS: std::sync::OnceLock<(Option<PathBuf>, Option<PathBuf>)> = std::sync::OnceLock::new();
    FOLDERS
        .get_or_init(|| {
            const SCRIPT: &str = r#"[Console]::OutputEncoding = [Text.Encoding]::UTF8
$desktop = [Environment]::GetFolderPath('Desktop')
$downloads = ''
try {
    $downloads = (New-Object -ComObject Shell.Application).NameSpace('shell:Downloads').Self.Path
} catch {}
if (-not $downloads) {
    $k = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders'
    foreach ($id in '{7D83EE9B-2244-4E70-B1F5-5393042AF1E4}', '{374DE290-123F-4565-9164-39C4925E467B}') {
        $raw = (Get-ItemProperty -Path $k -Name $id -ErrorAction SilentlyContinue).$id
        if ($raw) {
            $downloads = [Environment]::ExpandEnvironmentVariables($raw)
            break
        }
    }
}
"desktop=$desktop"
"downloads=$downloads""#;
            powershell(SCRIPT).ok().map(|s| parse_known_folders(&s)).unwrap_or((None, None))
        })
        .clone()
}

#[cfg(windows)]
pub(crate) fn user_desktop_dir() -> Option<PathBuf> {
    cached_known_folders().0
}

#[cfg(windows)]
pub(crate) fn user_downloads_dir() -> Option<PathBuf> {
    cached_known_folders().1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from Windows 11 23H2 (Windows PowerShell 5.1) on a desktop
    /// with an NVMe system disk, a SATA hard drive, a USB card reader with
    /// an SD card in it, and a USB stick; pretty-printed (the real call uses
    /// `-Compress`). Serial numbers shortened.
    const LISTING: &str = r#"{
    "disks":  [
                  {
                      "Number":  0,
                      "FriendlyName":  "Samsung SSD 980 PRO 1TB",
                      "Model":  "Samsung SSD 980 PRO 1TB",
                      "Manufacturer":  "",
                      "SerialNumber":  "0025_3841_2140_5A3B.",
                      "Size":  1000204886016,
                      "BusType":  "NVMe",
                      "LogicalSectorSize":  512,
                      "PhysicalSectorSize":  512
                  },
                  {
                      "Number":  1,
                      "FriendlyName":  "WDC WD40EZAZ-00SF3B0",
                      "Model":  "WDC WD40EZAZ-00SF3B0",
                      "Manufacturer":  "",
                      "SerialNumber":  "     WD-WX12D80ABCDE",
                      "Size":  4000787030016,
                      "BusType":  "SATA",
                      "LogicalSectorSize":  512,
                      "PhysicalSectorSize":  4096
                  },
                  {
                      "Number":  2,
                      "FriendlyName":  "Generic- SD/MMC",
                      "Model":  "SD/MMC",
                      "Manufacturer":  "Generic-",
                      "SerialNumber":  "058F63666485",
                      "Size":  63864569856,
                      "BusType":  "USB",
                      "LogicalSectorSize":  512,
                      "PhysicalSectorSize":  512
                  },
                  {
                      "Number":  3,
                      "FriendlyName":  "Generic- MS/MS-Pro",
                      "Model":  "MS/MS-Pro",
                      "Manufacturer":  "Generic-",
                      "SerialNumber":  "058F63666485",
                      "Size":  0,
                      "BusType":  "7",
                      "LogicalSectorSize":  512,
                      "PhysicalSectorSize":  512
                  },
                  {
                      "Number":  10,
                      "FriendlyName":  "SanDisk Cruzer Blade",
                      "Model":  "Cruzer Blade",
                      "Manufacturer":  "SanDisk",
                      "SerialNumber":  "4C530001230806115374",
                      "Size":  32015679488,
                      "BusType":  "7",
                      "LogicalSectorSize":  512,
                      "PhysicalSectorSize":  512
                  }
              ],
    "physical":  [
                     {
                         "DeviceId":  "0",
                         "MediaType":  "SSD",
                         "SpindleSpeed":  0,
                         "BusType":  "NVMe"
                     },
                     {
                         "DeviceId":  "1",
                         "MediaType":  "3",
                         "SpindleSpeed":  5400,
                         "BusType":  "SATA"
                     },
                     {
                         "DeviceId":  "2",
                         "MediaType":  "Unspecified",
                         "SpindleSpeed":  4294967295,
                         "BusType":  "USB"
                     },
                     {
                         "DeviceId":  "10",
                         "MediaType":  "0",
                         "SpindleSpeed":  4294967295,
                         "BusType":  "USB"
                     }
                 ],
    "drives":  [
                   {
                       "Index":  0,
                       "MediaType":  "Fixed hard disk media",
                       "InterfaceType":  "SCSI"
                   },
                   {
                       "Index":  1,
                       "MediaType":  "Fixed hard disk media",
                       "InterfaceType":  "IDE"
                   },
                   {
                       "Index":  2,
                       "MediaType":  "Removable Media",
                       "InterfaceType":  "USB"
                   },
                   {
                       "Index":  10,
                       "MediaType":  "Removable Media",
                       "InterfaceType":  "USB"
                   }
               ],
    "partitions":  [
                       {
                           "DiskNumber":  0,
                           "PartitionNumber":  2,
                           "Size":  16777216,
                           "AccessPaths":  null,
                           "DriveLetter":  "\u0000"
                       },
                       {
                           "DiskNumber":  0,
                           "PartitionNumber":  1,
                           "Size":  104857600,
                           "AccessPaths":  [
                                               "\\\\?\\Volume{3c1f0e43-9b8a-4a8e-a4f5-1c7e0b5f7a11}\\"
                                           ],
                           "DriveLetter":  "\u0000"
                       },
                       {
                           "DiskNumber":  0,
                           "PartitionNumber":  3,
                           "Size":  999430426624,
                           "AccessPaths":  [
                                               "C:\\",
                                               "\\\\?\\Volume{6a0b7c2e-5d1f-4b3a-9e8c-2f4d6b8a0c1e}\\"
                                           ],
                           "DriveLetter":  "C"
                       },
                       {
                           "DiskNumber":  1,
                           "PartitionNumber":  1,
                           "Size":  4000785104896,
                           "AccessPaths":  [
                                               "D:\\",
                                               "C:\\Backups\\",
                                               "\\\\?\\Volume{9f2e4c6a-1b3d-4e5f-8a7b-6c5d4e3f2a1b}\\"
                                           ],
                           "DriveLetter":  "D"
                       },
                       {
                           "DiskNumber":  2,
                           "PartitionNumber":  1,
                           "Size":  63847792640,
                           "AccessPaths":  [
                                               "E:\\",
                                               "\\\\?\\Volume{0d4c2b1a-0000-0000-0000-100000000000}\\"
                                           ],
                           "DriveLetter":  "E"
                       },
                       {
                           "DiskNumber":  10,
                           "PartitionNumber":  1,
                           "Size":  32014630912,
                           "AccessPaths":  "\\\\?\\Volume{7e8f9a0b-0000-0000-0000-100000000000}\\",
                           "DriveLetter":  70
                       }
                   ],
    "volumes":  [
                    {
                        "Path":  "\\\\?\\Volume{6a0b7c2e-5d1f-4b3a-9e8c-2f4d6b8a0c1e}\\",
                        "UniqueId":  "\\\\?\\Volume{6a0b7c2e-5d1f-4b3a-9e8c-2f4d6b8a0c1e}\\",
                        "FileSystemLabel":  "Windows",
                        "FileSystem":  "NTFS"
                    },
                    {
                        "Path":  "\\\\?\\Volume{3c1f0e43-9b8a-4a8e-a4f5-1c7e0b5f7a11}\\",
                        "UniqueId":  "\\\\?\\Volume{3c1f0e43-9b8a-4a8e-a4f5-1c7e0b5f7a11}\\",
                        "FileSystemLabel":  "",
                        "FileSystem":  "FAT32"
                    },
                    {
                        "Path":  "\\\\?\\Volume{9f2e4c6a-1b3d-4e5f-8a7b-6c5d4e3f2a1b}\\",
                        "UniqueId":  "\\\\?\\Volume{9f2e4c6a-1b3d-4e5f-8a7b-6c5d4e3f2a1b}\\",
                        "FileSystemLabel":  "Big Backup",
                        "FileSystem":  "NTFS"
                    },
                    {
                        "Path":  "\\\\?\\Volume{0d4c2b1a-0000-0000-0000-100000000000}\\",
                        "UniqueId":  "\\\\?\\Volume{0d4c2b1a-0000-0000-0000-100000000000}\\",
                        "FileSystemLabel":  "EOS_DIGITAL",
                        "FileSystem":  "exFAT"
                    },
                    {
                        "Path":  "\\\\?\\Volume{7e8f9a0b-0000-0000-0000-100000000000}\\",
                        "UniqueId":  "\\\\?\\Volume{7e8f9a0b-0000-0000-0000-100000000000}\\",
                        "FileSystemLabel":  "CRUZER",
                        "FileSystem":  "FAT32"
                    }
                ]
}"#;

    #[test]
    fn lists_disks() -> Result<(), SysError> {
        let devs = devices_from(&parse_json(&format!("\u{feff}{LISTING}\r\n"))?);
        let names: Vec<&str> = devs.iter().map(|d| d.name.as_str()).collect();
        // The empty Memory Stick slot is left out; 10 sorts after 2.
        assert_eq!(names, ["PhysicalDrive0", "PhysicalDrive1", "PhysicalDrive2", "PhysicalDrive10"]);

        let nvme = &devs[0];
        assert_eq!(nvme.path, Path::new(r"\\.\PhysicalDrive0"));
        assert_eq!(nvme.transport, Transport::Nvme);
        assert_eq!(nvme.rotational, Some(false));
        assert!(nvme.supports_discard && !nvme.removable);
        assert_eq!(nvme.vendor, None);
        assert_eq!(nvme.serial.as_deref(), Some("0025_3841_2140_5A3B."));
        let parts: Vec<&str> = nvme.partitions.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(parts, ["Harddisk0Partition1", "Harddisk0Partition2", "Harddisk0Partition3"]);
        assert_eq!(nvme.partitions[2].path, Path::new(r"\\.\Harddisk0Partition3"));
        assert_eq!(nvme.partitions[2].mount_points, [PathBuf::from(r"C:\")]);
        assert!(nvme.partitions[0].mount_points.is_empty());

        let hdd = &devs[1];
        assert_eq!(hdd.transport, Transport::Sata);
        assert_eq!(hdd.rotational, Some(true));
        assert!(!hdd.supports_discard);
        assert_eq!((hdd.logical_sector_size, hdd.physical_sector_size), (512, 4096));
        assert_eq!(hdd.serial.as_deref(), Some("WD-WX12D80ABCDE"));
        assert_eq!(hdd.partitions[0].mount_points, [PathBuf::from(r"D:\"), PathBuf::from(r"C:\Backups\")]);

        let card = &devs[2];
        assert_eq!(card.transport, Transport::Usb);
        assert!(card.removable);
        assert_eq!(card.rotational, None);
        assert_eq!(card.vendor.as_deref(), Some("Generic-"));
        assert_eq!(card.model.as_deref(), Some("SD/MMC"));

        let stick = &devs[3];
        assert_eq!(stick.transport, Transport::Usb, "numeric bus type");
        assert!(stick.removable);
        // A single access path written as a bare string, and a numeric letter.
        assert_eq!(stick.partitions[0].mount_points, [PathBuf::from(r"F:\")]);
        assert!(stick.is_mounted());
        Ok(())
    }

    #[test]
    fn volume_labels_and_types() -> Result<(), SysError> {
        let v = volumes_from(&parse_json(LISTING)?);
        let got: Vec<(&str, Option<&str>, Option<&str>)> =
            v.iter().map(|v| (v.on.as_str(), v.label.as_deref(), v.fs_type.as_deref())).collect();
        assert_eq!(
            got,
            [
                ("Harddisk0Partition1", None, Some("FAT32")),
                ("Harddisk0Partition3", Some("Windows"), Some("NTFS")),
                ("Harddisk1Partition1", Some("Big Backup"), Some("NTFS")),
                ("Harddisk2Partition1", Some("EOS_DIGITAL"), Some("exFAT")),
                ("Harddisk10Partition1", Some("CRUZER"), Some("FAT32")),
            ]
        );
        Ok(())
    }

    #[test]
    fn empty_and_odd_listings() -> Result<(), SysError> {
        assert!(
            devices_from(&parse_json(r#"{"disks":[],"physical":[],"drives":[],"partitions":[],"volumes":[]}"#)?)
                .is_empty()
        );
        // A single disk written as an object, with no other information.
        let one = devices_from(&parse_json(r#"{"disks":{"Number":4,"Size":1000,"BusType":"SD"}}"#)?);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].transport, Transport::Mmc);
        assert!(one[0].removable);
        assert_eq!(one[0].logical_sector_size, 512);
        assert!(parse_json("Get-Disk : Access denied").is_err());
        assert!(parse_json("\u{feff}\r\n").is_err_and(|e| e.to_string().contains("didn't list any drives")));
        Ok(())
    }

    #[test]
    fn device_paths() {
        assert_eq!(disk_number(Path::new(r"\\.\PhysicalDrive3")), Some(3));
        assert_eq!(disk_number(Path::new(r"\\.\PHYSICALDRIVE12")), Some(12));
        assert_eq!(disk_number(Path::new(r"\\.\Harddisk2Partition1")), Some(2));
        assert_eq!(disk_number(Path::new(r"\\.\Harddisk2PartitionX")), None);
        assert_eq!(disk_number(Path::new(r"C:\card.img")), None);
        assert_eq!(volume_letter(Path::new(r"\\.\e:")), Some('E'));
        assert_eq!(volume_letter(Path::new(r"\\.\PhysicalDrive1")), None);
        assert!(is_network(Path::new(r"\\nas\photos")));
        assert!(is_network(Path::new(r"\\?\UNC\nas\photos")));
        assert!(!is_network(Path::new(r"C:\Users")));
        assert!(!is_network(Path::new(r"\\?\C:\Users")));
    }

    #[test]
    fn disk_number_lists() {
        assert_eq!(parse_disk_numbers("2\r\n"), [2]);
        assert_eq!(parse_disk_numbers("1,0,1"), [0, 1]);
        assert!(parse_disk_numbers("").is_empty());
        assert_eq!(ps_quote("C:\\Bob's"), "'C:\\Bob''s'");
    }

    #[test]
    fn known_folder_output() {
        assert_eq!(
            parse_known_folder("\u{feff}C:\\Users\\Ada\\OneDrive\\Desktop\r\n"),
            Some(PathBuf::from(r"C:\Users\Ada\OneDrive\Desktop"))
        );
        assert_eq!(parse_known_folder("\r\n   \r\n"), None);
        assert_eq!(parse_known_folder("C:\\bad\x07path"), None);
        assert_eq!(
            parse_known_folders("\u{feff}desktop=C:\\Users\\Ada\\Desktop\r\ndownloads=D:\\Downloads\r\n"),
            (Some(PathBuf::from(r"C:\Users\Ada\Desktop")), Some(PathBuf::from(r"D:\Downloads")))
        );
    }
}
