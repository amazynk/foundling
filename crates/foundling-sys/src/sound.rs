//! Quiet, native sound cues when a long job finishes or needs attention.
//!
//! Uses each platform's own audio command (never `unsafe` code):
//! - macOS: `/usr/bin/afplay` with system Glass / Basso sounds
//! - Linux: `canberra-gtk-play` with `paplay` freedesktop-stereo fallback
//! - Windows: hidden PowerShell `System.Media.SystemSounds`

use std::path::Path;

/// Which situation the person should hear about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cue {
    Finished,
    Attention,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct CueSpec {
    pub macos_path: &'static str,
    pub canberra_id: &'static str,
    pub freedesktop_paths: &'static [&'static str],
    pub windows_sound: &'static str,
}

pub(crate) const fn spec(cue: Cue) -> CueSpec {
    match cue {
        Cue::Finished => CueSpec {
            macos_path: "/System/Library/Sounds/Glass.aiff",
            canberra_id: "complete",
            freedesktop_paths: &[
                "/usr/share/sounds/freedesktop/stereo/complete.oga",
                "/usr/share/sounds/freedesktop/stereo/message-new-instant.oga",
                "/run/host/usr/share/sounds/freedesktop/stereo/complete.oga",
                "/run/host/usr/share/sounds/freedesktop/stereo/message-new-instant.oga",
            ],
            windows_sound: "Asterisk",
        },
        Cue::Attention => CueSpec {
            macos_path: "/System/Library/Sounds/Basso.aiff",
            canberra_id: "dialog-warning",
            freedesktop_paths: &[
                "/usr/share/sounds/freedesktop/stereo/dialog-warning.oga",
                "/usr/share/sounds/freedesktop/stereo/bell.oga",
                "/run/host/usr/share/sounds/freedesktop/stereo/dialog-warning.oga",
                "/run/host/usr/share/sounds/freedesktop/stereo/bell.oga",
            ],
            windows_sound: "Exclamation",
        },
    }
}

/// Play a short system cue on a background thread so UI callbacks never block.
pub fn play(cue: Cue) {
    if std::env::var_os("FOUNDLING_NO_NOTIFY").is_some_and(|v| !v.is_empty() && v != "0") {
        return;
    }
    let _ = std::thread::Builder::new().name("foundling-sound".into()).spawn(move || play_blocking(cue));
}

/// Play a short system cue synchronously using native OS tools.
pub fn play_blocking(cue: Cue) {
    if std::env::var_os("FOUNDLING_NO_NOTIFY").is_some_and(|v| !v.is_empty() && v != "0") {
        return;
    }
    let s = spec(cue);
    play_platform(s);
}

#[cfg(target_os = "macos")]
fn play_platform(s: CueSpec) {
    if Path::new(s.macos_path).is_file() {
        let _ = crate::command("afplay").arg(s.macos_path).output();
    }
}

#[cfg(target_os = "linux")]
fn play_platform(s: CueSpec) {
    if let Ok(out) = crate::command("canberra-gtk-play").args(["-i", s.canberra_id]).output()
        && out.status.success()
    {
        return;
    }
    for p in s.freedesktop_paths {
        if Path::new(p).is_file() {
            if let Ok(out) = crate::command("paplay").arg(p).output()
                && out.status.success()
            {
                break;
            }
            if let Ok(out) = crate::command("pw-play").arg(p).output()
                && out.status.success()
            {
                break;
            }
        }
    }
}

#[cfg(windows)]
fn play_platform(s: CueSpec) {
    let _ = Path::new("");
    let script = format!("[System.Media.SystemSounds]::{}.Play(); Start-Sleep -Milliseconds 650", s.windows_sound);
    let _ = crate::command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script])
        .output();
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn play_platform(_s: CueSpec) {
    let _ = Path::new("");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cue_specs_are_distinct_and_safe() {
        let f = spec(Cue::Finished);
        let a = spec(Cue::Attention);
        assert_ne!(f.macos_path, a.macos_path);
        assert_ne!(f.canberra_id, a.canberra_id);
        assert_ne!(f.windows_sound, a.windows_sound);
        assert!(f.macos_path.ends_with("Glass.aiff"));
        assert!(a.macos_path.ends_with("Basso.aiff"));
    }
}
