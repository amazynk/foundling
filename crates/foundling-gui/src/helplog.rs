//! The log in the "Get help" sheet: show it, copy it, save it, open its
//! folder.
//!
//! "Save log…" asks with the system's own save dialog (`rfd`: the desktop
//! portal on Linux, the native dialogs on macOS and Windows). When no
//! dialog can be shown (no portal and no zenity, or `FOUNDLING_NO_DIALOG`
//! is set), the log is saved into Downloads (or the Desktop, or the home
//! folder) and the sheet says where, with a button to open that folder.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use slint::{ComponentHandle, SharedString};

use crate::runlog::{self, RunLog};
use crate::tr::{tr, trf, trn};
use crate::{AppWindow, Ui};

/// Lines shown in the sheet. More would make it slow to open.
pub const SHOWN_LINES: usize = 2000;

/// What the sheet shows of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogView {
    pub text: String,
    /// "Showing the last 2,000 of 12,345 lines. Foundling keeps it in …".
    pub info: String,
    /// Fewer lines are shown than the log has.
    pub partial: bool,
}

/// `12345` → `12,345` (the local way).
pub fn thousands(n: usize) -> String {
    crate::format::thousands(n as u64)
}

pub fn view(log: &RunLog, max: usize) -> LogView {
    let (text, total) = log.tail(max);
    let shown = text.lines().filter(|l| l.starts_with('[')).count();
    let partial = total > shown;
    let count = if partial {
        trn(
            "Showing the last {shown} of {n} line.",
            "Showing the last {shown} of {n} lines.",
            total,
            &[("shown", &thousands(shown))],
        )
    } else {
        trn("{n} line.", "{n} lines.", total, &[])
    };
    let info = match (log.path(), log.file_error()) {
        (Some(p), _) => trn(
            "{count} Foundling keeps it in {path}, with the log of its last run.",
            "{count} Foundling keeps it in {path}, with the logs of its last {n} runs.",
            runlog::KEEP_RUNS,
            &[("count", &count), ("path", &p.display())],
        ),
        (None, Some(e)) => trf(
            "{count} It couldn't be saved as it went ({error}), so use Save log… to keep it.",
            &[("count", &count), ("error", &e)],
        ),
        (None, None) => count,
    };
    LogView { text, info, partial }
}

/// Fill the sheet's log from the run's log as it is now.
pub fn fill(app: &AppWindow) {
    let v = view(runlog::get(), SHOWN_LINES);
    let ui = app.global::<Ui<'_>>();
    ui.set_help_log(v.text.into());
    ui.set_help_log_info(v.info.into());
    ui.set_help_log_saved(SharedString::new());
}

/// Where to save the log when there's no dialog: Downloads, the Desktop,
/// or the home folder, whichever exists first.
pub fn fallback_folder() -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)?;
    let mut candidates = Vec::new();
    if cfg!(all(unix, not(target_os = "macos"))) {
        let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
        if let Ok(text) = std::fs::read_to_string(config.join("user-dirs.dirs")) {
            candidates.extend(xdg_user_dir(&text, "XDG_DOWNLOAD_DIR", &home));
            candidates.extend(xdg_user_dir(&text, "XDG_DESKTOP_DIR", &home));
        }
    }
    if cfg!(windows) {
        candidates.extend(foundling_sys::user_downloads_dir());
        candidates.extend(foundling_sys::user_desktop_dir());
    }
    candidates.extend([home.join("Downloads"), home.join("Desktop"), home.clone()]);
    candidates.into_iter().find(|p| p.is_dir())
}

/// A folder from `user-dirs.dirs` (`XDG_DOWNLOAD_DIR="$HOME/Downloads"`).
pub fn xdg_user_dir(text: &str, key: &str, home: &Path) -> Option<PathBuf> {
    let line = text.lines().find(|l| l.trim_start().starts_with(key))?;
    let value = line.split_once('=')?.1.trim().trim_matches('"');
    Some(match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(value),
    })
}

/// `foundling-log-2026-11-11_14-02-11.txt`, after the run's start.
pub fn save_name(log: &RunLog) -> String {
    let stem = log
        .path()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| runlog::file_name(SystemTime::now()).trim_end_matches(".log").to_string());
    format!("{}.txt", stem.replacen("foundling-", "foundling-log-", 1))
}

/// Write the whole log to `dest`.
pub fn save_to(log: &RunLog, dest: &Path) -> std::io::Result<()> {
    std::fs::write(dest, log.full_text())
}

/// Save without a dialog. Returns where it went.
fn save_fallback(log: &RunLog) -> Result<PathBuf, String> {
    let dir = fallback_folder().ok_or_else(|| tr("there's no Downloads, Desktop or home folder").to_string())?;
    let dest = dir.join(save_name(log));
    save_to(log, &dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    Ok(dest)
}

/// "Save log…": ask where, then save. `toast` shows a short message.
pub fn save(app: slint::Weak<AppWindow>, toast: impl Fn(String) + 'static) {
    let log = runlog::get();
    let fallback = move |app: &slint::Weak<AppWindow>, toast: &dyn Fn(String)| match save_fallback(log) {
        Ok(p) => {
            log::info!("saved the log without a dialog to {}", p.display());
            if let Some(a) = app.upgrade() {
                a.global::<Ui<'_>>().set_help_log_saved(p.display().to_string().into());
            }
            toast(tr("Log saved").into());
        }
        Err(e) => {
            log::warn!("couldn't save the log: {e}");
            toast(trf("Couldn't save the log: {error}", &[("error", &e)]));
        }
    };
    if std::env::var_os("FOUNDLING_NO_DIALOG").is_some_and(|v| !v.is_empty() && v != "0") {
        fallback(&app, &toast);
        return;
    }
    let before = log.dialog_errors();
    let mut dialog = rfd::AsyncFileDialog::new()
        .set_title(tr("Save Foundling's log"))
        .set_file_name(save_name(log))
        .add_filter(tr("Text"), &["txt", "log"]);
    if let Some(dir) = fallback_folder() {
        dialog = dialog.set_directory(dir);
    }
    log::info!("asking where to save the log (save dialog)");
    let pending = dialog.save_file();
    let r = slint::spawn_local(async move {
        match pending.await {
            Some(h) => {
                let dest = h.path().to_path_buf();
                match save_to(log, &dest) {
                    Ok(()) => {
                        log::info!("saved the log to {}", dest.display());
                        toast(tr("Log saved").into());
                    }
                    Err(e) => {
                        log::warn!("couldn't save the log to {}: {e}", dest.display());
                        toast(trf("Couldn't save the log there: {error}", &[("error", &e)]));
                    }
                }
            }
            // The dialog library said it couldn't show one.
            None if log.dialog_errors() > before => {
                log::warn!("no save dialog could be shown; saving the log next to the person's files instead");
                fallback(&app, &toast);
            }
            None => log::info!("saving the log was cancelled"),
        }
    });
    if let Err(e) = r {
        log::warn!("couldn't wait for the save dialog: {e}");
    }
}

fn spawn_reaped(mut cmd: std::process::Command) -> std::io::Result<()> {
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Open a folder or web link with the system's default app.
pub fn open_external(target: &str) {
    let prog = if cfg!(target_os = "windows") {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut cmd = std::process::Command::new(foundling_sys::system_tool(prog));
    if cfg!(target_os = "macos")
        && !target.starts_with("http://")
        && !target.starts_with("https://")
        && !target.starts_with("x-apple.")
    {
        cmd.arg("--");
    }
    cmd.arg(target);
    // By full path, so a planted `explorer.exe` next to Foundling never runs.
    if let Err(e) = spawn_reaped(cmd) {
        log::warn!("couldn't open {target} with {prog}: {e}");
    }
}

/// Reveal a saved file in the system's file manager (`open -R` on macOS,
/// `explorer /select,` on Windows, `org.freedesktop.FileManager1.ShowItems`
/// on Linux with fallback to opening its parent folder).
pub fn reveal_external(path: &Path) {
    if !path.exists() {
        if let Some(dir) = path.parent() {
            open_external(&dir.display().to_string());
        }
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new(foundling_sys::system_tool("open"));
        cmd.arg("-R").arg(path);
        if let Err(e) = spawn_reaped(cmd) {
            log::warn!("couldn't reveal {}: {e}", path.display());
            if let Some(dir) = path.parent() {
                open_external(&dir.display().to_string());
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let path_str = path.to_string_lossy();
        let res = if path_str.contains('"') {
            Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains quote"))
        } else {
            let mut cmd = std::process::Command::new(foundling_sys::system_tool("explorer"));
            cmd.raw_arg(format!("/select,\"{path_str}\""));
            spawn_reaped(cmd)
        };
        if let Err(e) = res {
            log::warn!("couldn't reveal {}: {e}", path.display());
            if let Some(dir) = path.parent() {
                open_external(&dir.display().to_string());
            }
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let fallback = path.parent().unwrap_or(path).display().to_string();
        let uri = file_uri(path);
        std::thread::spawn(move || {
            let shown = uri.is_some_and(|u| {
                let list = format!("['{u}']");
                foundling_sys::command("gdbus")
                    .args([
                        "call",
                        "--session",
                        "--dest",
                        "org.freedesktop.FileManager1",
                        "--object-path",
                        "/org/freedesktop/FileManager1",
                        "--method",
                        "org.freedesktop.FileManager1.ShowItems",
                        &list,
                        "",
                    ])
                    .output()
                    .is_ok_and(|o| o.status.success())
            });
            if !shown {
                open_external(&fallback);
            }
        });
    }
}

/// Format an absolute Unix path as a safe `file://` URI (percent-encoding all
/// bytes other than ASCII alphanumerics and `/-._~`).
#[cfg_attr(any(target_os = "macos", windows), allow(dead_code))]
pub(crate) fn file_uri(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    #[cfg(not(unix))]
    let owned = path.to_string_lossy().into_owned();
    #[cfg(not(unix))]
    let bytes = owned.as_bytes();
    let mut out = String::from("file://");
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    Some(out)
}

/// The log's own actions. Returns the toast to show, if handled.
pub fn act(app: &AppWindow, name: &str) -> Option<Option<String>> {
    match name {
        "log-copied" => {
            let v = view(runlog::get(), SHOWN_LINES);
            Some(Some(if v.partial {
                trn(
                    "Copied the last {n} line. Save log… keeps all of them.",
                    "Copied the last {n} lines. Save log… keeps all of them.",
                    SHOWN_LINES,
                    &[],
                )
            } else {
                tr("Log copied").into()
            }))
        }
        "open-log-folder" => {
            let dir = runlog::get().path().and_then(|p| p.parent().map(Path::to_path_buf)).or_else(runlog::log_dir);
            match dir {
                Some(d) => {
                    open_external(&d.display().to_string());
                    Some(None)
                }
                None => Some(Some(tr("There is no log folder on this computer.").into())),
            }
        }
        "open-saved-log-folder" => {
            let saved = app.global::<Ui<'_>>().get_help_log_saved().to_string();
            if !saved.is_empty() {
                reveal_external(Path::new(&saved));
            }
            Some(None)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use foundling_api::LogLevel;

    #[test]
    fn numbers_get_separators() {
        assert_eq!(thousands(7), "7");
        assert_eq!(thousands(2000), "2,000");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn the_sheet_shows_the_newest_lines_and_says_how_many_there_are() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(Some(dir.path()), false);
        for i in 0..30 {
            log.add(LogLevel::Info, "gui::app", &format!("line {i}"));
        }
        log.add(LogLevel::Error, "panic", "PANIC: boom\n   0: backtrace");
        let v = view(&log, 10);
        assert!(v.partial);
        assert!(v.text.contains("PANIC: boom") && v.text.contains("line 29") && !v.text.contains("line 5\n"));
        assert!(v.info.starts_with("Showing the last 10 of 31 lines."), "{}", v.info);
        assert!(v.info.contains(&log.path().unwrap().display().to_string()), "{}", v.info);
        let all = view(&log, SHOWN_LINES);
        assert!(!all.partial);
        assert!(all.info.starts_with("31 lines."), "{}", all.info);

        // Saving writes the whole file, under a name after the run.
        let name = save_name(&log);
        assert!(name.starts_with("foundling-log-") && name.ends_with(".txt"), "{name}");
        let dest = dir.path().join(name);
        save_to(&log, &dest).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap().lines().filter(|l| l.starts_with('[')).count(), 31);
    }

    #[test]
    fn without_a_file_the_sheet_says_so() {
        let log = RunLog::new(None, false);
        log.add(LogLevel::Info, "gui", "hello");
        let v = view(&log, 10);
        assert!(v.info.contains("couldn't be saved as it went"), "{}", v.info);
    }

    #[test]
    fn user_dirs() {
        let text = "# comment\nXDG_DESKTOP_DIR=\"$HOME/Schreibtisch\"\nXDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n";
        let home = Path::new("/home/ana");
        assert_eq!(xdg_user_dir(text, "XDG_DOWNLOAD_DIR", home), Some(PathBuf::from("/home/ana/Downloads")));
        assert_eq!(xdg_user_dir(text, "XDG_DESKTOP_DIR", home), Some(PathBuf::from("/home/ana/Schreibtisch")));
        assert_eq!(xdg_user_dir(text, "XDG_MUSIC_DIR", home), None);
    }

    #[test]
    fn file_uris_percent_encode_reserved_and_spaces() {
        assert_eq!(file_uri(Path::new("relative/file.txt")), None);
        assert_eq!(
            file_uri(Path::new("/tmp/My Photos/shot #'1?.jpg")).as_deref(),
            Some("file:///tmp/My%20Photos/shot%20%23%271%3F.jpg")
        );
    }
}
