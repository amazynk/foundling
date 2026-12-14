//! Finding Foundling's other programs: the window (`foundling-gui`) from the
//! command line (`foundling --gui`), and the command line from the window
//! (`foundling-gui --cli`).
//!
//! They are installed side by side, except on Linux, where the window lives
//! in `<prefix>/libexec/foundling/` and `<prefix>/bin/` has `foundling` and a
//! link to the window. On Windows the window is `foundling.exe` and the
//! command line `foundling.com`, so that typing `foundling` in a console
//! runs the console program (`PATHEXT` lists `.COM` before `.EXE`), while a
//! double-click opens the window (see `packaging/README.md`). A development
//! build has `foundling.exe` (command line) and `foundling-gui.exe` instead.

use std::path::{Path, PathBuf};

/// Run this program as the window instead of looking for it (development
/// and tests).
pub const GUI_ENV: &str = "FOUNDLING_GUI_PATH";
/// Run this program as the command line instead of looking for it.
pub const CLI_ENV: &str = "FOUNDLING_CLI_PATH";

/// Which of Foundling's programs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    /// The window, `foundling-gui`.
    Window,
    /// The command line, `foundling`.
    CommandLine,
}

/// The install layouts differ by system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    MacOs,
    /// Linux and the other Unix systems.
    Unix,
}

impl Platform {
    /// The system this was built for.
    pub const CURRENT: Platform = if cfg!(windows) {
        Platform::Windows
    } else if cfg!(target_os = "macos") {
        Platform::MacOs
    } else {
        Platform::Unix
    };
}

/// Where to look for `want`, given the running program `exe` (with links
/// resolved), in order. `home` is the person's home folder (macOS's
/// `~/Applications`).
pub fn candidates(want: Program, exe: &Path, platform: Platform, home: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let dir = exe.parent();
    let beside = |out: &mut Vec<PathBuf>, name: &str| {
        if let Some(d) = dir {
            out.push(d.join(name));
        }
    };
    match (want, platform) {
        (Program::Window, Platform::Windows) => {
            // A development build first; then the installed window, which is
            // `foundling.exe` (never this program itself, see `find`).
            beside(&mut out, "foundling-gui.exe");
            beside(&mut out, "foundling.exe");
        }
        (Program::CommandLine, Platform::Windows) => {
            beside(&mut out, "foundling.com");
            beside(&mut out, "foundling.exe");
        }
        (Program::Window, Platform::MacOs) => {
            // Inside Foundling.app both are in Contents/MacOS/.
            beside(&mut out, "foundling-gui");
            for apps in
                [Some(PathBuf::from("/Applications")), home.map(|h| h.join("Applications"))].into_iter().flatten()
            {
                out.push(apps.join("Foundling.app/Contents/MacOS/foundling-gui"));
            }
        }
        (Program::CommandLine, Platform::MacOs) => beside(&mut out, "foundling"),
        (Program::Window, Platform::Unix) => {
            beside(&mut out, "foundling-gui");
            // `<prefix>/bin/foundling` → `<prefix>/libexec/foundling/foundling-gui`
            // (packaging/linux/install.sh with any PREFIX).
            if let Some(d) = dir
                && d.file_name().is_some_and(|n| n == "bin")
                && let Some(prefix) = d.parent()
            {
                out.push(prefix.join("libexec/foundling/foundling-gui"));
            }
            out.push(PathBuf::from("/usr/libexec/foundling/foundling-gui"));
        }
        (Program::CommandLine, Platform::Unix) => {
            beside(&mut out, "foundling");
            // `<prefix>/libexec/foundling/foundling-gui` → `<prefix>/bin/foundling`.
            if let Some(d) = dir
                && d.file_name().is_some_and(|n| n == "foundling")
                && let Some(libexec) = d.parent()
                && libexec.file_name().is_some_and(|n| n == "libexec")
                && let Some(prefix) = libexec.parent()
            {
                out.push(prefix.join("bin/foundling"));
            }
        }
    }
    out.dedup();
    out
}

/// Find `want` for the running program: `$FOUNDLING_GUI_PATH` /
/// `$FOUNDLING_CLI_PATH` if set (nothing else is tried then), otherwise the
/// first of [`candidates`] that exists and isn't this program itself.
///
/// `Err` has the places looked in, to tell the person.
pub fn find(want: Program) -> Result<PathBuf, Vec<PathBuf>> {
    let env = match want {
        Program::Window => GUI_ENV,
        Program::CommandLine => CLI_ENV,
    };
    if let Some(p) = std::env::var_os(env).filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        return if p.is_file() { Ok(p) } else { Err(vec![p]) };
    }
    let exe = std::env::current_exe().ok();
    // `/usr/bin/foundling-gui` may be a link into `/usr/libexec/foundling/`.
    let me = exe.as_ref().map(|e| e.canonicalize().unwrap_or_else(|_| e.clone()));
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let looked = match &me {
        Some(me) => candidates(want, me, Platform::CURRENT, home.as_deref()),
        None => Vec::new(),
    };
    looked.iter().find(|p| p.is_file() && p.canonicalize().ok() != me).cloned().ok_or(looked)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn linux_install_layout_both_ways() {
        assert_eq!(
            candidates(Program::Window, Path::new("/usr/bin/foundling"), Platform::Unix, None),
            [
                p("/usr/bin/foundling-gui"),
                p("/usr/libexec/foundling/foundling-gui"),
                // The fixed fallback is the same here.
            ]
        );
        assert_eq!(
            candidates(Program::Window, Path::new("/opt/f/bin/foundling"), Platform::Unix, None),
            [
                p("/opt/f/bin/foundling-gui"),
                p("/opt/f/libexec/foundling/foundling-gui"),
                p("/usr/libexec/foundling/foundling-gui")
            ]
        );
        assert_eq!(
            candidates(Program::CommandLine, Path::new("/opt/f/libexec/foundling/foundling-gui"), Platform::Unix, None),
            [p("/opt/f/libexec/foundling/foundling"), p("/opt/f/bin/foundling")]
        );
    }

    #[test]
    fn flatpak_and_development_builds_look_beside() {
        assert_eq!(
            candidates(Program::Window, Path::new("/app/bin/foundling"), Platform::Unix, None)[0],
            p("/app/bin/foundling-gui")
        );
        assert_eq!(
            candidates(Program::CommandLine, Path::new("/src/target/debug/foundling-gui"), Platform::Unix, None),
            [p("/src/target/debug/foundling")]
        );
    }

    #[test]
    fn mac_bundle_then_applications() {
        let exe = Path::new("/Applications/Foundling.app/Contents/MacOS/foundling");
        assert_eq!(
            candidates(Program::Window, exe, Platform::MacOs, Some(Path::new("/Users/me"))),
            [
                p("/Applications/Foundling.app/Contents/MacOS/foundling-gui"),
                p("/Users/me/Applications/Foundling.app/Contents/MacOS/foundling-gui")
            ]
        );
        assert_eq!(
            candidates(
                Program::CommandLine,
                Path::new("/Applications/Foundling.app/Contents/MacOS/foundling-gui"),
                Platform::MacOs,
                None
            ),
            [p("/Applications/Foundling.app/Contents/MacOS/foundling")]
        );
    }

    #[test]
    fn windows_com_beside_exe() {
        // `Path` splits on `/` everywhere, so these work on every system.
        let installed = Path::new("C:/Program Files/Foundling/foundling.com");
        assert_eq!(
            candidates(Program::Window, installed, Platform::Windows, None),
            [p("C:/Program Files/Foundling/foundling-gui.exe"), p("C:/Program Files/Foundling/foundling.exe")]
        );
        let gui = Path::new("C:/Program Files/Foundling/foundling.exe");
        assert_eq!(
            candidates(Program::CommandLine, gui, Platform::Windows, None),
            [p("C:/Program Files/Foundling/foundling.com"), p("C:/Program Files/Foundling/foundling.exe")]
        );
    }

    #[test]
    fn find_never_returns_this_program() {
        // The test binary has no `foundling-gui` beside it, and must not
        // pick itself whatever the candidates are.
        if std::env::var_os(GUI_ENV).is_some() {
            return;
        }
        if let Ok(found) = find(Program::Window) {
            let me = std::env::current_exe().unwrap().canonicalize().unwrap();
            assert_ne!(found.canonicalize().unwrap(), me);
        }
    }
}
