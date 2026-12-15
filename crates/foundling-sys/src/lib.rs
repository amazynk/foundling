//! Platform-specific pieces: listing storage devices, making sure recovered
//! files are never written to the device being recovered, and keeping the
//! OS from TRIMming or writing to the source while Foundling works
//! ([`protect`]).
//!
//! This is the only crate allowed to contain `unsafe` code, and so far it
//! needs none. Everything comes from the system's own tools and files:
//!
//! | | Linux | macOS | Windows |
//! |---|---|---|---|
//! | Drives | sysfs, `/proc/self/mounts` | `diskutil list/info -plist` | PowerShell `Get-Disk`, `Get-PhysicalDisk`, `Get-Partition`, `Get-Volume` |
//! | Labels, file systems | `/dev/disk/by-label`, udev database | `diskutil info -plist` | `Get-Volume` |
//! | Same disk? | sysfs `slaves/` | `df` + `diskutil info` (APFS physical stores) | `Get-Volume -FilePath` + `Get-Partition` |
//! | Free space | `df -Pk` | `df -Pk` | `Get-Volume` / `DriveInfo` |
//!
//! Device paths are what `foundling_block::FileSource` opens: `/dev/sdb`,
//! `/dev/rdisk4` (the raw, unbuffered node), `\\.\PhysicalDrive2`.
//!
//! The macOS and Windows parsers are tested on captured output, but haven't
//! been run on real machines yet.

use std::path::{Path, PathBuf};

use serde::Serialize;

pub mod a11y;
pub mod awake;
pub mod eject;
pub mod health;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(target_os = "macos", test))]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::folder_volume;
pub mod notify;
#[cfg(any(target_os = "macos", test))]
mod plist;
pub mod programs;
pub mod protect;
pub mod sound;
pub mod taskbar;
mod tools;
mod trust;
#[cfg(any(windows, test))]
mod windows;

pub use tools::system_tool;

/// How a device is attached, as far as the OS can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Usb,
    Sata,
    Nvme,
    /// Built-in SD/MMC card reader.
    Mmc,
    Virtual,
    Unknown,
}

/// A whole storage device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Device {
    /// Path to open, e.g. `/dev/sdb`.
    pub path: PathBuf,
    /// Kernel name, e.g. `sdb`.
    pub name: String,
    pub size_bytes: u64,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub serial: Option<String>,
    pub transport: Transport,
    pub removable: bool,
    /// `Some(false)` for SSDs and flash, `Some(true)` for spinning disks.
    pub rotational: Option<bool>,
    pub logical_sector_size: u32,
    pub physical_sector_size: u32,
    /// Whether the device advertises discard (TRIM/UNMAP). If it does,
    /// deleted data may already be gone.
    pub supports_discard: bool,
    pub partitions: Vec<DevicePartition>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DevicePartition {
    /// Byte offset from the start of the physical disk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    pub path: PathBuf,
    pub name: String,
    pub size_bytes: u64,
    pub mount_points: Vec<PathBuf>,
}

impl Device {
    /// A plain description for beginners, such as "USB stick or card reader".
    pub fn friendly_kind(&self) -> &'static str {
        match (self.transport, self.removable, self.rotational) {
            (Transport::Mmc, ..) => "Memory card",
            (Transport::Usb, _, Some(true)) => "External hard drive",
            (Transport::Usb, true, _) => "USB stick or card reader",
            (Transport::Usb, ..) => "External drive",
            (Transport::Nvme, ..) => "Internal SSD (NVMe)",
            (_, _, Some(false)) => "SSD",
            (_, _, Some(true)) => "Hard drive",
            (Transport::Virtual, ..) => "Virtual disk",
            _ => "Disk",
        }
    }

    /// Whether any partition of this device is mounted.
    pub fn is_mounted(&self) -> bool {
        self.partitions.iter().any(|p| !p.mount_points.is_empty())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SysError {
    #[error("device listing is not implemented on this platform yet")]
    Unsupported,
    /// Shown as the underlying error's own message, once (with `{:#}`, a
    /// prefixed message would print it twice).
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// List whole storage devices.
pub fn list_devices() -> Result<Vec<Device>, SysError> {
    #[cfg(target_os = "linux")]
    {
        linux::list_devices()
    }
    #[cfg(target_os = "macos")]
    {
        macos::list_devices()
    }
    #[cfg(windows)]
    {
        windows::list_devices()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Err(SysError::Unsupported)
    }
}

/// A cheap snapshot of which drives are attached, for deciding whether the
/// full (slow) [`list_devices`] is worth running again. `None` where the
/// full listing is already cheap (Linux) or no quick check exists.
///
/// On Windows the full listing starts PowerShell and on macOS `diskutil`.
/// This only looks at which device nodes and drive letters exist, never at
/// the media in them. On macOS a card put into a reader that was already
/// plugged in shows up as new partition nodes. On Windows it usually
/// doesn't: an empty reader slot already has its `PhysicalDriveN` and its
/// drive letter. So callers must still refresh fully now and then
/// (`foundling-session` does every 30 s); that's how a card in an existing
/// reader is noticed there.
pub fn drives_snapshot() -> Option<Vec<String>> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let mut seen = Vec::new();
        for n in 0..64 {
            let path = format!(r"\\.\PhysicalDrive{n}");
            // No read or write access asked: allowed without admin rights,
            // and it doesn't touch the disk.
            let opened = std::fs::OpenOptions::new().access_mode(0).share_mode(7).open(&path);
            if opened.is_ok() {
                seen.push(path);
            }
        }
        for letter in b'A'..=b'Z' {
            // The volume device `\\.\X:` itself, again with no access
            // asked. Looking at `X:\` (as `Path::exists` did) makes Windows
            // mount the file system on it; with an empty card reader that
            // fails with "no media", and Windows shows its modal "There is no
            // disk in the drive" box (the project forbids the `unsafe` that
            // `SetErrorMode` would need). Opening the volume device with no
            // read, write or execute access is a "direct device open": the
            // I/O manager doesn't mount anything for it and no driver touches
            // the media, so there's nothing to fail and nothing to show. It
            // succeeds whether a card is in or not, which is why a card put
            // into a reader already there is left to the full refresh.
            let path = format!(r"\\.\{}:", letter as char);
            if std::fs::OpenOptions::new().access_mode(0).share_mode(7).open(&path).is_ok() {
                seen.push(path);
            }
        }
        Some(seen)
    }
    #[cfg(target_os = "macos")]
    {
        let mut seen: Vec<String> = std::fs::read_dir("/dev")
            .ok()?
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with("disk"))
            .collect();
        seen.sort();
        Some(seen)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        None
    }
}

/// Whether this process can open drives for reading: running as root or
/// administrator. Answered without starting any program where possible.
pub fn can_read_drives() -> bool {
    #[cfg(target_os = "linux")]
    {
        // The effective UID is the second number on the `Uid:` line.
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| s.lines().find(|l| l.starts_with("Uid:")).map(|l| l.split_whitespace().nth(2) == Some("0")))
            .unwrap_or(false)
    }
    #[cfg(target_os = "macos")]
    {
        // Raw disk nodes are root-only (root:operator, 0640).
        match std::fs::File::open("/dev/rdisk0") {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => false,
            Err(_) => command("id")
                .arg("-u")
                .output()
                .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "0"),
        }
    }
    #[cfg(windows)]
    {
        // Reading a physical drive needs an elevated token.
        match std::fs::File::open(r"\\.\PhysicalDrive0") {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => false,
            Err(_) => command("net").arg("session").output().is_ok_and(|o| o.status.success()),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        false
    }
}

/// A file system the OS has recognised on a device or partition, found
/// without reading the device ourselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Volume {
    /// The [`Device::name`] or [`DevicePartition::name`] it lives on. An
    /// APFS container's volumes all show on the partition holding it.
    pub on: String,
    /// The name the person gave it ("EOS_DIGITAL", "My Backup").
    pub label: Option<String>,
    /// The type as the OS names it: `exfat`, `vfat`, `ntfs` (Linux);
    /// `exfat`, `msdos`, `apfs`, `hfs` (macOS); `exFAT`, `FAT32`, `NTFS`,
    /// `ReFS` (Windows).
    pub fs_type: Option<String>,
}

/// Labels and file system types of every volume the OS knows about.
/// Empty where the platform can't tell.
pub fn volumes() -> Vec<Volume> {
    #[cfg(target_os = "linux")]
    {
        linux::volumes()
    }
    #[cfg(target_os = "macos")]
    {
        macos::volumes()
    }
    #[cfg(windows)]
    {
        windows::volumes()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Vec::new()
    }
}

/// Bytes free for the person at `path` (which must exist).
pub fn free_space(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        let out = command("df").arg("-Pk").arg(path).output().ok()?;
        if !out.status.success() {
            return None;
        }
        parse_df(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(windows)]
    {
        windows::free_space(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// Free bytes from the output of `df -Pk <path>`.
pub fn parse_df(text: &str) -> Option<u64> {
    let line = text.lines().skip(1).filter(|l| !l.trim().is_empty()).last()?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    // Device names and mount points can contain spaces; the capacity
    // column ("42%") is the anchor. Available is the field before it.
    let cap = fields.iter().position(|f| f.ends_with('%') && f[..f.len() - 1].chars().all(|c| c.is_ascii_digit()))?;
    let kib: u64 = fields.get(cap.checked_sub(1)?)?.parse().ok()?;
    kib.checked_mul(1024)
}

/// A [`std::process::Command`] for a system tool, started by its full path
/// ([`system_tool`]), so that nothing planted next to Foundling or in `PATH`
/// runs instead. On Windows it runs without a console window, so nothing
/// flashes up in front of the app. Use `.output()` so that its output is
/// captured, never inherited (the helper's stdout may be its channel to the
/// window).
pub fn command(program: &str) -> std::process::Command {
    #[allow(unused_mut)]
    let mut c = std::process::Command::new(system_tool(program));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// `CREATE_NO_WINDOW` from the Win32 process creation flags.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// Quote a string as a PowerShell literal (single quotes: no expansion).
///
/// PowerShell also takes the typographic quotes `‘ ’ ‚ ‛` as single quotes,
/// so each of them is doubled too. Otherwise a file named `Bob’s.img`
/// would end the literal early, and a crafted name could run commands
/// (as administrator, in the helper).
pub fn ps_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// Whether writing into `output_dir` would touch the physical disk that
/// `source` lives on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SameDevice {
    /// They share at least one physical disk; refuse to recover.
    Yes {
        disk: String,
    },
    No,
    /// The platform can't tell. Warn and ask.
    Unknown,
}

/// Check whether recovering from `source` into `output_dir` would write to
/// the source's own physical disk.
///
/// Only block devices count as sources here. Recovering *from an image
/// file* onto the disk holding that image is fine, because the image is
/// the copy.
pub fn same_device(source: &Path, output_dir: &Path) -> SameDevice {
    #[cfg(target_os = "linux")]
    {
        linux::same_device(source, output_dir)
    }
    #[cfg(target_os = "macos")]
    {
        macos::same_device(source, output_dir)
    }
    #[cfg(windows)]
    {
        windows::same_device(source, output_dir)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (source, output_dir);
        SameDevice::Unknown
    }
}

/// Whether paths `a` and `b` (files, folders, or block devices) sit on the same
/// physical drive. Used by standalone video repair to refuse writing onto the
/// disk holding the broken recording.
pub fn same_physical_disk(a: &Path, b: &Path) -> SameDevice {
    #[cfg(target_os = "linux")]
    {
        linux::same_physical_disk(a, b)
    }
    #[cfg(target_os = "macos")]
    {
        macos::same_physical_disk(a, b)
    }
    #[cfg(windows)]
    {
        windows::same_physical_disk(a, b)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (a, b);
        SameDevice::Unknown
    }
}

/// Whether `path` is a block or character device rather than a regular file.
///
/// On Windows: a device namespace path such as `\\.\PhysicalDrive2`,
/// `\\.\Harddisk2Partition1` or `\\.\E:` (not `\\?\C:\…`, which is
/// an ordinary file path).
pub fn is_device(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device() || m.file_type().is_char_device())
    }
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        s.starts_with(r"\\.\") || s.starts_with("//./")
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        false
    }
}

/// A disk or partition the system recognised as part of Linux software
/// RAID (md) or as an LVM physical volume, found without reading it
/// ourselves (so also without administrator rights).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RaidHint {
    /// The kernel name of the disk or partition (`sdb3`).
    pub on: String,
    /// The whole disk it's on (`sdb`).
    pub disk: String,
    /// An LVM physical volume (else an md member).
    pub lvm: bool,
    /// The array's UUID (md) or the PV's (LVM), as the system prints it.
    pub uuid: String,
}

/// md members and LVM physical volumes the system knows of. Linux only
/// (udev's database); empty elsewhere.
pub fn raid_hints() -> Vec<RaidHint> {
    #[cfg(target_os = "linux")]
    {
        linux::raid_hints()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// The person's Downloads folder resolved via Windows Known Folders (follows
/// OneDrive redirection and moved library folders). Returns `None` elsewhere.
pub fn user_downloads_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        windows::user_downloads_dir()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Windows Known Folders, including redirected Documents and Pictures.
#[cfg(windows)]
pub fn user_library_folder(pictures: bool) -> Option<PathBuf> {
    windows::library_folder(pictures)
}

/// The person's Desktop folder resolved via Windows Known Folders. Returns
/// `None` elsewhere.
pub fn user_desktop_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        windows::user_desktop_dir()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn df_output() {
        let text = "Filesystem     1024-blocks      Used Available Capacity Mounted on\n\
                    /dev/sdb1         30535680  10000000  20535680      33% /media/me/My Backup\n";
        assert_eq!(parse_df(text), Some(20_535_680 * 1024));
        let odd = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                   //server/my share 100 50 50 50% /mnt/x\n";
        assert_eq!(parse_df(odd), Some(50 * 1024));
        assert_eq!(parse_df("Filesystem\n"), None);
        assert_eq!(parse_df(""), None);
    }

    #[test]
    fn powershell_quoting() {
        assert_eq!(ps_quote(r"C:\Bob's"), r"'C:\Bob''s'");
        assert_eq!(ps_quote("a\u{2019};x;\u{2018}b"), "'a\u{2019}\u{2019};x;\u{2018}\u{2018}b'");
        assert_eq!(ps_quote(""), "''");
    }

    /// The system drive is seen as its volume device, `\\.\C:`, without
    /// looking at the media of any drive.
    #[cfg(windows)]
    #[test]
    fn snapshot_sees_the_system_drive() {
        let snap = drives_snapshot().unwrap_or_default();
        let sys = tools::system_root();
        let letter = sys.chars().next().unwrap_or('C').to_ascii_uppercase();
        assert!(snap.iter().any(|d| *d == format!(r"\\.\{letter}:")), "{snap:?}");
        assert!(!snap.iter().any(|d| d.ends_with('\\')), "{snap:?}");
    }
}
