//! Starting the system's own tools by their full path.
//!
//! Windows looks for a bare program name in the program's *own folder*
//! before `System32`. A portable copy of Foundling run from Downloads would
//! then start a planted `net.exe` or `powershell.exe` from there, even in the
//! elevated helper. So every Windows tool is named by its full path under
//! `%SystemRoot%`.
//!
//! On Linux and macOS a tool is looked up only in the system's own folders
//! (owned by root), never in `$PATH`, which the person (or anything running
//! as them) controls. A process that isn't root falls back to `$PATH` when
//! a tool isn't in those folders (NixOS, Guix and the like), as before; the
//! privileged helper never does.

use std::path::PathBuf;
#[cfg(unix)]
use std::sync::OnceLock;

/// Where Linux keeps system tools, in the order they're tried. The last two
/// are NixOS's (root-owned too): `pkexec` is the setuid wrapper in
/// `/run/wrappers/bin`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const LINUX_DIRS: &[&str] =
    &["/usr/sbin", "/usr/bin", "/sbin", "/bin", "/run/wrappers/bin", "/run/current-system/sw/bin"];

/// Where macOS keeps its own tools (`diskutil` is in `/usr/sbin`,
/// `osascript` and `id` in `/usr/bin`, `kill` in `/bin`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MACOS_DIRS: &[&str] = &["/usr/bin", "/bin", "/usr/sbin", "/sbin"];

/// The Windows folder used when `%SystemRoot%` is missing or odd.
const DEFAULT_SYSTEM_ROOT: &str = r"C:\Windows";

/// The full path of the system tool `name` (`"powershell"`, `"net"`,
/// `"diskutil"`, `"pkexec"`, …). A name that already contains a path
/// separator is returned unchanged.
///
/// - Windows: `%SystemRoot%\System32\<name>.exe`; PowerShell is
///   `System32\WindowsPowerShell\v1.0\powershell.exe` and Explorer is
///   `%SystemRoot%\explorer.exe`.
/// - Linux: the first of `/usr/sbin`, `/usr/bin`, `/sbin`, `/bin` (and
///   NixOS's two) that has it; macOS: `/usr/bin`, `/bin`, `/usr/sbin`,
///   `/sbin`. If none has it, a process that isn't root gets the bare name
///   (found through `$PATH`, as before) and root gets a path that doesn't
///   exist, so starting it fails with "not found" instead of running
///   whatever `$PATH` offers.
pub fn system_tool(name: &str) -> PathBuf {
    if name.contains('/') || name.contains('\\') {
        return PathBuf::from(name);
    }
    #[cfg(windows)]
    {
        PathBuf::from(windows_tool(&system_root(), name))
    }
    #[cfg(unix)]
    {
        let dirs = if cfg!(target_os = "macos") { MACOS_DIRS } else { LINUX_DIRS };
        if let Some(p) = dirs.iter().map(|d| PathBuf::from(d).join(name)).find(|p| p.is_file()) {
            return p;
        }
        if is_root() {
            log::warn!("{name} isn't in {dirs:?}; not looking for it in PATH while running as root");
            dirs.first().map_or_else(|| PathBuf::from(name), |d| PathBuf::from(d).join(name))
        } else {
            PathBuf::from(name)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        PathBuf::from(name)
    }
}

/// The Windows folder, from `%SystemRoot%` (or `%windir%`) if that is a
/// plain absolute path on a drive letter, else `C:\Windows`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn system_root() -> String {
    let from_env = |k: &str| std::env::var(k).ok().and_then(|v| valid_system_root(&v));
    from_env("SystemRoot").or_else(|| from_env("windir")).unwrap_or_else(|| DEFAULT_SYSTEM_ROOT.to_string())
}

/// `v` without trailing backslashes if it looks like `C:\Windows`: a drive
/// letter, `:\`, then plain folder names (no `.` or `..`, no `/`, no
/// quotes, wildcards, control characters or stream colons). The
/// environment is the person's, so a crafted value must not point the
/// elevated helper anywhere else (`\\attacker\share`, `C:Users\…`,
/// `C:\Windows\..\Users\me`).
pub(crate) fn valid_system_root(v: &str) -> Option<String> {
    let v = v.trim_end_matches('\\');
    let b = v.as_bytes();
    if b.len() < 4 || !b[0].is_ascii_alphabetic() || b[1] != b':' || b[2] != b'\\' {
        return None;
    }
    let rest = &v[3..];
    let bad_char = |c: char| c.is_control() || matches!(c, '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|');
    let ok =
        rest.split('\\').all(|part| !part.is_empty() && part != "." && part != ".." && !part.chars().any(bad_char));
    ok.then(|| v.to_string())
}

/// The full path of Windows tool `name` under the Windows folder `root`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_tool(root: &str, name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    match stem {
        "powershell" => format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe"),
        "explorer" => format!(r"{root}\explorer.exe"),
        _ => format!(r"{root}\System32\{stem}.exe"),
    }
}

/// Whether this process runs as root (effective UID 0). Asked once.
#[cfg(unix)]
pub(crate) fn is_root() -> bool {
    euid() == Some(0)
}

/// This process's effective user ID, without `unsafe`: from
/// `/proc/self/status` on Linux, else from `/usr/bin/id -u`. Asked once.
#[cfg(unix)]
pub(crate) fn euid() -> Option<u32> {
    static EUID: OnceLock<Option<u32>> = OnceLock::new();
    *EUID.get_or_init(|| {
        if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
            // The effective UID is the second number on the `Uid:` line.
            return s.lines().find(|l| l.starts_with("Uid:"))?.split_whitespace().nth(2)?.parse().ok();
        }
        let out = std::process::Command::new("/usr/bin/id").arg("-u").output().ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    })
}

/// Whether this process runs with administrator rights (root, or an
/// elevated Windows token). Asked once.
pub(crate) fn privileged() -> bool {
    #[cfg(unix)]
    {
        is_root()
    }
    #[cfg(windows)]
    {
        static ADMIN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ADMIN.get_or_init(crate::can_read_drives)
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_root_must_be_a_plain_drive_path() {
        assert_eq!(valid_system_root(r"C:\Windows").as_deref(), Some(r"C:\Windows"));
        assert_eq!(valid_system_root(r"D:\WINNT\").as_deref(), Some(r"D:\WINNT"));
        assert_eq!(valid_system_root(r"C:\My Windows").as_deref(), Some(r"C:\My Windows"));
        for bad in [
            "",
            "C:",
            r"C:\",
            r"C:Windows",
            r"\\server\share\Windows",
            r"\\?\C:\Windows",
            r"C:\Windows\..\Users\me\Downloads",
            r"C:\.\Windows",
            r"C:\Users\me\Downloads;C:\Windows",
            r"C:\Win*",
            "C:/Windows",
            r"C:\Windows\x:stream",
            r"Windows",
            r"1:\Windows",
            "C:\\Win\ndows",
        ] {
            assert_eq!(valid_system_root(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn windows_tools_live_under_system32() {
        let r = r"C:\Windows";
        assert_eq!(windows_tool(r, "net"), r"C:\Windows\System32\net.exe");
        assert_eq!(windows_tool(r, "fsutil.exe"), r"C:\Windows\System32\fsutil.exe");
        assert_eq!(windows_tool(r, "ICACLS"), r"C:\Windows\System32\icacls.exe");
        assert_eq!(windows_tool(r, "powershell"), r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
        assert_eq!(windows_tool(r, "explorer"), r"C:\Windows\explorer.exe");
    }

    #[test]
    fn full_paths_are_kept() {
        assert_eq!(system_tool("/usr/local/bin/smartctl"), PathBuf::from("/usr/local/bin/smartctl"));
        assert_eq!(system_tool(r"C:\Program Files\x.exe"), PathBuf::from(r"C:\Program Files\x.exe"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_tools_are_absolute() {
        let p = system_tool("net");
        assert!(p.is_absolute(), "{p:?}");
        assert!(p.ends_with(r"System32\net.exe"), "{p:?}");
        // Wine has its own net.exe and cmd.exe there too.
        assert!(system_tool("cmd").is_file(), "{:?}", system_tool("cmd"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_tools_come_from_system_folders() {
        // `id` is in coreutils everywhere this runs.
        let p = system_tool("id");
        assert!(p.is_absolute() && LINUX_DIRS.iter().any(|d| p.starts_with(d)), "{p:?}");
        // Something no system has: the bare name for a normal user, never
        // something from PATH for root.
        let p = system_tool("foundling-no-such-tool");
        if is_root() {
            assert!(p.is_absolute());
        } else {
            assert_eq!(p, PathBuf::from("foundling-no-such-tool"));
        }
        assert!(euid().is_some());
    }
}
