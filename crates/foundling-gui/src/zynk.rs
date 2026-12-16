//! Pass explicitly selected, saved copies to the Zynk desktop app. Only the
//! interactive picker and share form are used. No daemon, upload or clipboard.
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Send,
    Link,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Selection,
    Unavailable,
    Launch,
}

// No path, query, error text or other input from a recovery goes into a URL.
pub fn website(action: &str) -> Option<&'static str> {
    Some(match action {
        "visit-amazynk" => "https://amazynk.com/",
        "visit-zynk" => "https://zynk.it/",
        "visit-specular" => "https://amazynk.com/specular/",
        "visit-baler" => "https://amazynk.com/baler/",
        "visit-pagebara" => "https://amazynk.com/pagebara/",
        "visit-haul" => "https://amazynk.com/haul/",
        "visit-dozed" if cfg!(target_os = "linux") => "https://amazynk.com/dozed/",
        _ => return None,
    })
}

// The session returns the canonical directory it created. A picker can
// navigate anywhere. Reject the entire selection if even one item is outside
// that directory, a link to somewhere else, a directory or a missing file.
fn copies(root: &Path, paths: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    if paths.is_empty() || !root.is_absolute() || root.parent().is_none() || root.canonicalize()? != root {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    paths
        .iter()
        .map(|path| {
            if !path.is_absolute() || !path.symlink_metadata()?.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let file = path.canonicalize()?;
            if !file.starts_with(root) || !file.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            Ok(file)
        })
        .collect()
}

pub fn open(mode: Mode, root: &Path, selected: &[PathBuf]) -> Result<(), Failure> {
    let files = copies(root, selected).map_err(|_| Failure::Selection)?;
    hand_over(mode, &files).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => Failure::Unavailable,
        _ => Failure::Launch,
    })
}

fn command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    cmd
}

#[cfg(target_os = "macos")]
fn hand_over(mode: Mode, files: &[PathBuf]) -> io::Result<()> {
    // A private pasteboard gives the sandboxed Mac app access to the selected
    // files. Paths are separate arguments, never interpolated into script text.
    const SERVICE: &str = r#"
ObjC.import("AppKit");
function run(args) {
    const url = $.NSWorkspace.sharedWorkspace.URLForApplicationWithBundleIdentifier("it.zynk");
    if (!url || url.isNil()) return "missing";
    const board = $.NSPasteboard.pasteboardWithUniqueName;
    try {
        const files = $.NSMutableArray.alloc.init;
        for (let i = 1; i < args.length; i++) files.addObject($.NSURL.fileURLWithPath(args[i]));
        if (!board.writeObjects(files)) return "failed";
        return $.NSPerformService(args[0], board) ? "ok" : "failed";
    } finally {
        board.releaseGlobally;
    }
}
"#;
    let service = match mode {
        Mode::Send => "Send with Zynk",
        Mode::Link => "Share Link with Zynk",
    };
    let out = command(&foundling_sys::system_tool("osascript"))
        .args(["-l", "JavaScript", "-e", SERVICE, "--", service])
        .args(files)
        .stdout(Stdio::piped())
        .output()?;
    match out.stdout.trim_ascii() {
        b"ok" if out.status.success() => Ok(()),
        b"missing" => Err(io::ErrorKind::NotFound.into()),
        _ => Err(io::Error::other("Zynk service unavailable")),
    }
}

#[cfg(not(target_os = "macos"))]
fn launch(exe: &Path, mode: Mode, files: &[PathBuf]) -> io::Result<()> {
    let mut cmd = command(exe);
    cmd.arg(match mode {
        Mode::Send => "--share",
        Mode::Link => "--web-share",
    });
    for file in files {
        #[cfg(windows)]
        let file = windows_path(file)?;
        cmd.arg(file);
    }
    // Do not pass AppImage location or dynamic library overrides to another app.
    for key in ["APPIMAGE", "APPDIR", "LD_PRELOAD", "LD_LIBRARY_PATH"] {
        cmd.env_remove(key);
    }
    let mut child = cmd.spawn()?;
    for _ in 0..10 {
        if let Some(status) = child.try_wait()? {
            return if status.success() { Ok(()) } else { Err(io::Error::other("Zynk failed to start")) };
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
    }
    std::thread::Builder::new().name("zynk-wait".into()).spawn(move || {
        let _ = child.wait();
    })?;
    Ok(())
}

#[cfg(windows)]
fn windows_path(file: &Path) -> io::Result<String> {
    let path = file.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    Ok(if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(path).to_owned()
    })
}

#[cfg(windows)]
fn hand_over(mode: Mode, files: &[PathBuf]) -> io::Result<()> {
    use std::io::Write;
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    for (var, sub) in [
        ("LOCALAPPDATA", r"Programs\Zynk\Zynk.exe"),
        ("LOCALAPPDATA", r"Zynk\Zynk.exe"),
        ("ProgramFiles", r"Global Zone Limited\Zynk\Zynk.exe"),
        ("ProgramFiles", r"Zynk\Zynk.exe"),
        ("ProgramFiles(x86)", r"Zynk\Zynk.exe"),
    ] {
        if let Some(base) = std::env::var_os(var) {
            let exe = PathBuf::from(base).join(sub);
            if exe.is_absolute() && exe.is_file() {
                return launch(&exe, mode, files);
            }
        }
    }
    // The Microsoft Store app reads NUL-terminated UTF-16 paths from its
    // desktop share pipe. Start it only when explicitly asked to share.
    let packages = local.ok_or(io::ErrorKind::NotFound)?.join("Packages");
    let family = packages
        .read_dir()?
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .find(|s| {
            s.strip_prefix("GlobalZoneLimited.Zynk_")
                .is_some_and(|id| id.len() == 13 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        })
        .ok_or(io::ErrorKind::NotFound)?;
    let name = match mode {
        Mode::Send => r"\\.\pipe\ZynkShare",
        Mode::Link => r"\\.\pipe\ZynkWebShare",
    };
    let mut data = Vec::new();
    for f in files {
        data.extend(windows_path(f)?.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
    }
    for attempt in 0..120 {
        if let Ok(mut pipe) = std::fs::OpenOptions::new().write(true).open(name) {
            pipe.write_all(&data)?;
            return pipe.flush();
        }
        if attempt == 0 {
            command(&foundling_sys::system_tool("explorer"))
                .arg(format!(r"shell:AppsFolder\{family}!zynk"))
                .status()?;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(io::ErrorKind::TimedOut.into())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn hand_over(mode: Mode, files: &[PathBuf]) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // Distinguish the Flutter desktop app from the headless CLI, also named zynk.
    let mut dirs = vec![PathBuf::from("/opt/zynk"), PathBuf::from("/opt/Zynk")];
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path).filter(|p| p.is_absolute()));
    }
    let can_run = |path: &Path| path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    for dir in dirs {
        if let Ok(exe) = dir.join("zynk").canonicalize()
            && can_run(&exe)
            && exe.parent().is_some_and(|d| d.join("lib/libflutter_linux_gtk.so").is_file())
        {
            return launch(&exe, mode, files);
        }
    }
    if let Some(home) = std::env::home_dir() {
        for dir in ["Applications", "AppImages", ".local/bin"] {
            let Ok(entries) = home.join(dir).read_dir() else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if (name == "zynk.appimage" || name.starts_with("zynk-") && name.ends_with(".appimage"))
                    && can_run(&entry.path())
                {
                    return launch(&entry.path(), mode, files);
                }
            }
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_links_only_open_fixed_public_pages() {
        for site in ["specular", "baler", "pagebara", "haul"] {
            let action = format!("visit-{site}");
            assert_eq!(website(&action), Some(format!("https://amazynk.com/{site}/").as_str()));
        }
        assert_eq!(website("visit-dozed"), cfg!(target_os = "linux").then_some("https://amazynk.com/dozed/"));
        assert_eq!(website("visit-zynk"), Some("https://zynk.it/"));
        assert_eq!(website("visit-amazynk"), Some("https://amazynk.com/"));
        assert_eq!(crate::app::DISCORD_INVITE, Some("https://amazynk.com/discord/?source=foundling"));
        assert_eq!(website("visit-zynk?file=private"), None);
    }

    #[test]
    fn only_selected_regular_files_below_the_save_folder_are_eligible() {
        let temp = std::env::temp_dir().join(format!("foundling-share-{}", std::process::id()));
        std::fs::create_dir(&temp).unwrap();
        let temp = temp.canonicalize().unwrap();
        let root = temp.join("Recovered");
        let nested = root.join("Photos");
        std::fs::create_dir_all(&nested).unwrap();
        let photo = nested.join("A quote ' and a space.jpg");
        let other = temp.join("Recovered-old.txt");
        std::fs::write(&photo, b"photo").unwrap();
        std::fs::write(&other, b"other").unwrap();
        assert_eq!(copies(&root, std::slice::from_ref(&photo)).unwrap(), std::slice::from_ref(&photo));
        for paths in [vec![], vec![photo, other.clone()], vec![nested], vec![root.join("gone")]] {
            assert!(copies(&root, &paths).is_err());
        }
        #[cfg(unix)]
        {
            let link = root.join("pointer");
            std::os::unix::fs::symlink(&other, &link).unwrap();
            assert!(copies(&root, &[link]).is_err());
            let link = root.join("elsewhere");
            std::os::unix::fs::symlink(&temp, &link).unwrap();
            assert!(copies(&root, &[link.join("Recovered-old.txt")]).is_err());
        }
        std::fs::remove_dir_all(temp).unwrap();
    }
}
