//! What the log says first: which Foundling, on what, drawn how.

use slint::ComponentHandle;

use crate::{AppWindow, Theme};

/// `PRETTY_NAME` from `/etc/os-release`.
pub fn os_release_name(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map(|v| v.trim().trim_matches('"').to_string())
        .filter(|v| !v.is_empty())
}

/// The system's name and version, as well as it can be told.
fn os_version() -> String {
    let run = |prog: &str, args: &[&str]| -> Option<String> {
        // By full path (`/usr/bin/sw_vers`, `System32\cmd.exe`), with no
        // console window.
        match foundling_sys::command(prog).args(args).output() {
            Ok(o) if o.status.success() => Some(String::from_utf8_lossy(&o.stdout).trim().to_string()),
            Ok(o) => {
                log::debug!("{prog} {args:?} failed: {}", o.status);
                None
            }
            Err(e) => {
                log::debug!("{prog} couldn't run: {e}");
                None
            }
        }
    };
    if cfg!(target_os = "linux") {
        let name = std::fs::read_to_string("/etc/os-release").ok().and_then(|t| os_release_name(&t));
        let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").map(|k| k.trim().to_string()).ok();
        format!("{}, kernel {}", name.as_deref().unwrap_or("Linux"), kernel.as_deref().unwrap_or("unknown"))
    } else if cfg!(target_os = "macos") {
        format!("macOS {}", run("sw_vers", &["-productVersion"]).unwrap_or_else(|| "(unknown version)".into()))
    } else if cfg!(windows) {
        run("cmd", &["/c", "ver"]).unwrap_or_else(|| "Windows (unknown version)".into())
    } else {
        std::env::consts::OS.to_string()
    }
}

fn env(k: &str) -> String {
    std::env::var(k).map(|v| format!("{v:?}")).unwrap_or_else(|_| "-".into())
}

/// Log the facts about this run that don't need the window shown.
pub fn log_facts(window: &AppWindow, demo: bool) {
    log::info!(
        "Foundling {} (commit {}), {} build, {} {}{}",
        env!("CARGO_PKG_VERSION"),
        env!("FOUNDLING_GIT"),
        if cfg!(debug_assertions) { "debug" } else { "release" },
        std::env::consts::OS,
        std::env::consts::ARCH,
        if demo { ", demo mode (pretend drives)" } else { "" }
    );
    log::info!("command line: {:?}; program {:?}", std::env::args().collect::<Vec<_>>(), std::env::current_exe());
    log::info!(
        "log file {:?}{}",
        crate::runlog::get().path(),
        crate::runlog::get().file_error().map(|e| format!(" ({e})")).unwrap_or_default()
    );
    log::info!(
        "CPUs: {}; privileged (can read drives itself): {}; pid {}",
        std::thread::available_parallelism().map_or(0, |n| n.get()),
        foundling_session::is_privileged(),
        std::process::id()
    );
    log::info!(
        "display: XDG_SESSION_TYPE {}, WAYLAND_DISPLAY {}, DISPLAY {}; SLINT_BACKEND {}, SLINT_SCALE_FACTOR {}; \
         locale LC_ALL {}, LC_MESSAGES {}, LANG {}",
        env("XDG_SESSION_TYPE"),
        env("WAYLAND_DISPLAY"),
        env("DISPLAY"),
        env("SLINT_BACKEND"),
        env("SLINT_SCALE_FACTOR"),
        env("LC_ALL"),
        env("LC_MESSAGES"),
        env("LANG")
    );
    let theme = window.global::<Theme<'_>>();
    log::info!(
        "theme: {} ({}), high_contrast: {}, reduced_motion: {}; FOUNDLING_THEME {}, FOUNDLING_WINDOW {}",
        if theme.get_dark() { "dark" } else { "light" },
        match theme.get_force() {
            1 => "forced light",
            2 => "forced dark",
            _ => "following the system",
        },
        theme.get_high_contrast(),
        theme.get_reduced_motion(),
        env("FOUNDLING_THEME"),
        env("FOUNDLING_WINDOW")
    );
    // Starting `sw_vers` or `cmd` takes a moment: not on the way to the
    // first frame.
    std::thread::spawn(|| log::info!("system: {}", os_version()));
}

/// Log what's only known once the window is on screen.
pub fn log_first_frame(window: &AppWindow) {
    let w = window.window();
    let size = w.size();
    log::info!(
        "first frame: {}x{} physical pixels, scale factor {}, theme {}",
        size.width,
        size.height,
        w.scale_factor(),
        if window.global::<Theme<'_>>().get_dark() { "dark" } else { "light" }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_release() {
        let t = "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 26.04 LTS\"\nID=ubuntu\n";
        assert_eq!(os_release_name(t).as_deref(), Some("Ubuntu 26.04 LTS"));
        assert_eq!(os_release_name("ID=x\n"), None);
    }
}
