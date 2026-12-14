//! Safe eject and power-off for removable drives after recovery finishes.
//!
//! Never touches system drives or disk images. Uses each platform's own tools
//! so no `unsafe` code is needed:
//! - macOS: `/usr/sbin/diskutil eject <diskN>`
//! - Linux: `udisksctl unmount` + `udisksctl power-off` (with `eject` fallback)
//! - Windows: Win32 `CM_Locate_DevNodeW` + `CM_Get_Parent`/`CM_Get_DevNode_Status`
//!   (`DN_REMOVABLE`) + `CM_Request_Device_EjectW` via hidden PowerShell

use std::fmt;
use std::path::{Path, PathBuf};

/// Why a drive couldn't be ejected cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EjectError {
    NotADevice,
    SystemDrive,
    Unsupported,
    Failed(String),
}

impl fmt::Display for EjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotADevice => write!(f, "not a storage device"),
            Self::SystemDrive => write!(f, "cannot eject the drive this computer is running from"),
            Self::Unsupported => write!(f, "ejecting drives is not implemented on this platform"),
            Self::Failed(reason) => write!(f, "{reason}"),
        }
    }
}

impl std::error::Error for EjectError {}

/// Unmount and safely eject/power off the whole physical drive for `source`.
pub fn eject(source: &Path) -> Result<(), EjectError> {
    if !crate::is_device(source) {
        return Err(EjectError::NotADevice);
    }
    let targets = whole_disk_targets(source)?;
    for target in &targets {
        let usage = crate::protect::usage(target);
        if !usage.checked {
            return Err(EjectError::Failed("could not verify whether the drive is in use".into()));
        }
        if usage.system {
            return Err(EjectError::SystemDrive);
        }
    }
    eject_platform(source, &targets)
}

#[cfg(target_os = "macos")]
fn whole_disk_targets(source: &Path) -> Result<Vec<PathBuf>, EjectError> {
    let whole = macos_whole_disk(source).ok_or(EjectError::NotADevice)?;
    let mut disks = Vec::new();
    if let Some(id) = crate::macos::bsd_name(source) {
        for phys in crate::macos::disks_of_id(&id) {
            let p = PathBuf::from(format!("/dev/{phys}"));
            if !disks.contains(&p) {
                disks.push(p);
            }
        }
    }
    let whole_path = PathBuf::from(format!("/dev/{whole}"));
    if !disks.contains(&whole_path) {
        disks.push(whole_path);
    }
    Ok(disks)
}

#[cfg(target_os = "linux")]
fn whole_disk_targets(source: &Path) -> Result<Vec<PathBuf>, EjectError> {
    let disks = crate::linux::disks_of(source);
    if disks.is_empty() {
        Ok(vec![source.to_path_buf()])
    } else {
        Ok(disks.into_iter().map(|d| PathBuf::from(format!("/dev/{d}"))).collect())
    }
}

#[cfg(windows)]
fn whole_disk_targets(source: &Path) -> Result<Vec<PathBuf>, EjectError> {
    if let Some(n) = crate::windows::disk_number(source) {
        return Ok(vec![PathBuf::from(format!(r"\\.\PhysicalDrive{n}"))]);
    }
    if let Some(letter) = crate::windows::volume_letter(source) {
        let nums = crate::windows::disks_of_letter(letter);
        if !nums.is_empty() {
            return Ok(nums.into_iter().map(|n| PathBuf::from(format!(r"\\.\PhysicalDrive{n}"))).collect());
        }
    }
    Err(EjectError::NotADevice)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn whole_disk_targets(source: &Path) -> Result<Vec<PathBuf>, EjectError> {
    Ok(vec![source.to_path_buf()])
}

/// Extract the whole-disk identifier (`disk4`) from `/dev/rdisk4`,
/// `/dev/disk4s1`, or multi-slice `/dev/disk3s3s1`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_whole_disk(source: &Path) -> Option<String> {
    let name = source.file_name()?.to_str()?;
    let id = name.strip_prefix('r').unwrap_or(name);
    let rest = id.strip_prefix("disk")?;
    let mut parts = rest.split('s');
    let whole = parts.next()?;
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || parts.any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some(format!("disk{whole}"))
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn run_tool(program: &str, args: &[&str]) -> Result<(), String> {
    let out = crate::command(program).args(args).output().map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    Err(if detail.is_empty() { format!("{program} exited with {}", out.status) } else { detail })
}

#[cfg(target_os = "macos")]
fn eject_platform(source: &Path, targets: &[PathBuf]) -> Result<(), EjectError> {
    let disk = targets
        .first()
        .and_then(|p| macos_whole_disk(p))
        .or_else(|| macos_whole_disk(source))
        .ok_or(EjectError::NotADevice)?;
    run_tool("diskutil", &["eject", &disk]).map_err(EjectError::Failed)
}

#[cfg(target_os = "linux")]
fn eject_platform(_source: &Path, targets: &[PathBuf]) -> Result<(), EjectError> {
    let mut mounts = Vec::new();
    for target in targets {
        mounts.extend(crate::protect::usage(target).mounts);
    }
    mounts.sort_by_key(|m| std::cmp::Reverse(m.mount_point.components().count()));
    for m in &mounts {
        if let Some(dev) = m.device.to_str() {
            let _ = run_tool("udisksctl", &["unmount", "--no-user-interaction", "-b", dev]);
        }
    }
    for target in targets {
        let disk = target.to_string_lossy();
        let power_off = run_tool("udisksctl", &["power-off", "--no-user-interaction", "-b", &disk]);
        if power_off.is_err() {
            run_tool("eject", &[&disk]).map_err(|e| {
                EjectError::Failed(match power_off {
                    Err(u) => format!("{u}; {e}"),
                    Ok(()) => e,
                })
            })?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn eject_platform(source: &Path, targets: &[PathBuf]) -> Result<(), EjectError> {
    let mut nums: Vec<u64> = targets.iter().filter_map(|p| crate::windows::disk_number(p)).collect();
    if nums.is_empty()
        && let Some(n) = crate::windows::disk_number(source)
    {
        nums.push(n);
    }
    if nums.is_empty() {
        return Err(EjectError::NotADevice);
    }
    for n in nums {
        let script = format!(
            r#"
$ErrorActionPreference = 'Stop'
$disk = Get-Disk -Number {n} -ErrorAction SilentlyContinue
if ($disk -and ($disk.IsBoot -or $disk.IsSystem)) {{
    [Console]::Error.WriteLine('system disk cannot be ejected')
    exit 2
}}
$wmi = Get-CimInstance Win32_DiskDrive | Where-Object {{ $_.Index -eq {n} }} | Select-Object -First 1
if (-not $wmi -or -not $wmi.PNPDeviceID) {{
    [Console]::Error.WriteLine('device not found')
    exit 1
}}
$sig = @'
[DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
public static extern int CM_Locate_DevNodeW(out uint devInst, string pDeviceID, uint ulFlags);
[DllImport("cfgmgr32.dll")]
public static extern int CM_Get_Parent(out uint dnDevInstParent, uint dnDevInst, uint ulFlags);
[DllImport("cfgmgr32.dll")]
public static extern int CM_Get_DevNode_Status(out uint status, out uint problemNumber, uint dnDevInst, uint ulFlags);
[DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
public static extern int CM_Request_Device_EjectW(uint dnDevInst, out int pVetoType, System.Text.StringBuilder pszVetoName, int ulNameLength, uint ulFlags);
'@
$cm = Add-Type -MemberDefinition $sig -Name 'FoundlingCfgMgr' -Namespace 'Win32' -PassThru
$devInst = [uint32]0
$cr = $cm::CM_Locate_DevNodeW([ref]$devInst, $wmi.PNPDeviceID, 0)
if ($cr -ne 0) {{
    [Console]::Error.WriteLine("CM_Locate_DevNodeW failed: $cr")
    exit 1
}}
$target = $devInst
$cur = $devInst
for ($i = 0; $i -lt 8; $i++) {{
    $status = [uint32]0
    $prob = [uint32]0
    if ($cm::CM_Get_DevNode_Status([ref]$status, [ref]$prob, $cur, 0) -eq 0 -and (($status -band 0x4000) -ne 0)) {{
        $target = $cur
        if ($i -gt 0) {{ break }}
    }}
    $parent = [uint32]0
    if ($cm::CM_Get_Parent([ref]$parent, $cur, 0) -ne 0 -or $parent -eq 0) {{ break }}
    $cur = $parent
}}
$veto = 0
$buf = New-Object System.Text.StringBuilder 260
$cr = $cm::CM_Request_Device_EjectW($target, [ref]$veto, $buf, $buf.Capacity, 0)
if ($cr -eq 0) {{
    exit 0
}}
        $vetoName = $buf.ToString().Trim()
        [Console]::Error.WriteLine("eject failed (code $cr, veto $veto): $vetoName")
        exit 1
        "#
        );
        run_tool("powershell", &["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script])
            .map_err(EjectError::Failed)?;
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn eject_platform(_source: &Path, _targets: &[PathBuf]) -> Result<(), EjectError> {
    Err(EjectError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macos_whole_disk_ids() {
        assert_eq!(macos_whole_disk(Path::new("/dev/rdisk4")).as_deref(), Some("disk4"));
        assert_eq!(macos_whole_disk(Path::new("/dev/disk12s2")).as_deref(), Some("disk12"));
        assert_eq!(macos_whole_disk(Path::new("/dev/rdisk3s1")).as_deref(), Some("disk3"));
        assert_eq!(macos_whole_disk(Path::new("/dev/disk3s3s1")).as_deref(), Some("disk3"));
        assert_eq!(macos_whole_disk(Path::new("/dev/disk3s")), None);
        assert_eq!(macos_whole_disk(Path::new("/dev/disk")), None);
        assert_eq!(macos_whole_disk(Path::new("/dev/sdb")), None);
    }

    #[test]
    fn parses_windows_disk_numbers() {
        assert_eq!(crate::windows::disk_number(Path::new(r"\\.\PhysicalDrive2")), Some(2));
        assert_eq!(crate::windows::disk_number(Path::new(r"\\.\PHYSICALDRIVE10")), Some(10));
        assert_eq!(crate::windows::disk_number(Path::new(r"C:\card.img")), None);
    }

    #[test]
    fn regular_file_refuses_eject() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("disk.img");
        std::fs::write(&file, b"img").unwrap();
        assert_eq!(eject(&file), Err(EjectError::NotADevice));
    }
}
