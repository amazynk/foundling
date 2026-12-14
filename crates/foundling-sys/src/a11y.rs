//! Operating-system accessibility preferences (High Contrast & Reduced Motion).
//!
//! Queries native settings safely without `unsafe` code and allows explicit
//! testing overrides via `FOUNDLING_CONTRAST=high|normal` and
//! `FOUNDLING_REDUCED_MOTION=1|0`.

/// Accessibility display and motion preferences reported by the OS.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Preferences {
    pub high_contrast: bool,
    pub reduced_motion: bool,
}

/// Detect the OS high-contrast and reduced-motion preferences, then apply any
/// `FOUNDLING_CONTRAST` / `FOUNDLING_REDUCED_MOTION` overrides.
pub fn preferences() -> Preferences {
    let mut prefs = detect_platform();
    if let Some(v) = parse_env_contrast(std::env::var("FOUNDLING_CONTRAST").ok().as_deref()) {
        prefs.high_contrast = v;
    }
    if let Some(v) = parse_env_bool(std::env::var("FOUNDLING_REDUCED_MOTION").ok().as_deref()) {
        prefs.reduced_motion = v;
    }
    prefs
}

pub(crate) fn parse_env_contrast(val: Option<&str>) -> Option<bool> {
    let v = val?.trim().to_ascii_lowercase();
    match v.as_str() {
        "high" | "1" | "true" | "yes" | "on" => Some(true),
        "normal" | "standard" | "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub(crate) fn parse_env_bool(val: Option<&str>) -> Option<bool> {
    let v = val?.trim().to_ascii_lowercase();
    match v.as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Parse macOS `defaults read` boolean output (`"1"`, `"0"`, `"true"`, `"false"`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_defaults_bool(out: &str) -> Option<bool> {
    let s = out.trim().to_ascii_lowercase();
    match s.as_str() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

/// Parse XDG Portal `org.freedesktop.appearance contrast` (`uint32 1` => high contrast).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_portal_contrast(out: &str) -> Option<bool> {
    let digits: String = out.split(|c: char| !c.is_ascii_digit()).rfind(|s| !s.is_empty()).map(str::to_string)?;
    match digits.as_str() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// Parse XDG Portal boolean response (`(<false>,)` / `(false,)` / `(<true>,)`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_portal_bool(out: &str) -> Option<bool> {
    let lower = out.to_ascii_lowercase();
    if lower.contains("true") {
        Some(true)
    } else if lower.contains("false") {
        Some(false)
    } else {
        None
    }
}

/// Parse `gtk-enable-animations` from GTK3 `settings.ini` -> reduced motion (`true` if `0`/`false`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_gtk_ini_reduced_motion(ini: &str) -> Option<bool> {
    for line in ini.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = line.split_once('=') else { continue };
        if k.trim().eq_ignore_ascii_case("gtk-enable-animations") {
            let val = v.trim().to_ascii_lowercase();
            return match val.as_str() {
                "0" | "false" | "no" => Some(true),
                "1" | "true" | "yes" => Some(false),
                _ => None,
            };
        }
    }
    None
}

/// Parse PowerShell key-value lines `hc=0|1` and `rm=0|1`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_windows_a11y(out: &str) -> Preferences {
    let mut prefs = Preferences::default();
    for line in out.trim_start_matches('\u{feff}').lines() {
        let Some((k, v)) = line.trim().split_once('=') else { continue };
        let flag = matches!(v.trim(), "1" | "true" | "True");
        match k.trim() {
            "hc" => prefs.high_contrast = flag,
            "rm" => prefs.reduced_motion = flag,
            _ => {}
        }
    }
    prefs
}

#[cfg(target_os = "macos")]
fn detect_platform() -> Preferences {
    let read_ua = |key: &str| -> Option<bool> {
        let out = crate::command("defaults").args(["read", "com.apple.universalaccess", key]).output().ok()?;
        if !out.status.success() {
            return None;
        }
        parse_defaults_bool(&String::from_utf8_lossy(&out.stdout))
    };
    Preferences {
        high_contrast: read_ua("increaseContrast").unwrap_or(false),
        reduced_motion: read_ua("reduceMotion").unwrap_or(false),
    }
}

#[cfg(target_os = "linux")]
fn read_portal_setting(namespace: &str, key: &str) -> Option<String> {
    let out = crate::command("gdbus")
        .args([
            "call",
            "--session",
            "--timeout",
            "2",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.Settings.Read",
            namespace,
            key,
        ])
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(target_os = "linux")]
fn detect_platform() -> Preferences {
    let portal_hc =
        read_portal_setting("org.freedesktop.appearance", "contrast").as_deref().and_then(parse_portal_contrast);
    let high_contrast = match portal_hc {
        Some(v) => v,
        None => {
            if let Ok(out) =
                crate::command("gsettings").args(["get", "org.gnome.desktop.a11y.interface", "high-contrast"]).output()
                && out.status.success()
                && String::from_utf8_lossy(&out.stdout).trim() == "true"
            {
                true
            } else {
                crate::command("gsettings")
                    .args(["get", "org.gnome.desktop.interface", "gtk-theme"])
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .is_some_and(|o| String::from_utf8_lossy(&o.stdout).to_ascii_lowercase().contains("highcontrast"))
            }
        }
    };

    let portal_anim =
        read_portal_setting("org.gnome.desktop.interface", "enable-animations").as_deref().and_then(parse_portal_bool);
    let reduced_motion = match portal_anim {
        Some(enabled) => !enabled,
        None => {
            let mut rm = false;
            if let Ok(out) =
                crate::command("gsettings").args(["get", "org.gnome.desktop.interface", "enable-animations"]).output()
                && out.status.success()
            {
                match String::from_utf8_lossy(&out.stdout).trim() {
                    "false" => rm = true,
                    "true" => rm = false,
                    _ => {}
                }
            } else if let Some(cfg) = std::env::var_os("XDG_CONFIG_HOME")
                .map(std::path::PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))
                && let Ok(ini) = std::fs::read_to_string(cfg.join("gtk-3.0").join("settings.ini"))
                && let Some(val) = parse_gtk_ini_reduced_motion(&ini)
            {
                rm = val;
            }
            rm
        }
    };

    Preferences { high_contrast, reduced_motion }
}

#[cfg(windows)]
fn detect_platform() -> Preferences {
    const SCRIPT: &str = r#"$hc = 0
try {
    $v = (Get-ItemProperty -Path 'HKCU:\Control Panel\Accessibility\HighContrast' -Name Flags -ErrorAction Stop).Flags
    if (([int]$v -band 1) -ne 0) { $hc = 1 }
} catch {}
$rm = 0
try {
    [Windows.UI.ViewManagement.UISettings, Windows.UI.ViewManagement, ContentType = WindowsRuntime] | Out-Null
    $ui = [Windows.UI.ViewManagement.UISettings]::new()
    if (-not $ui.AnimationsEnabled) { $rm = 1 }
} catch {}
"hc=$hc"
"rm=$rm""#;
    let Ok(out) = crate::command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", SCRIPT])
        .output()
    else {
        return Preferences::default();
    };
    if !out.status.success() {
        return Preferences::default();
    }
    parse_windows_a11y(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn detect_platform() -> Preferences {
    Preferences::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macos_defaults_booleans() {
        assert_eq!(parse_defaults_bool("1\n"), Some(true));
        assert_eq!(parse_defaults_bool("0\n"), Some(false));
        assert_eq!(parse_defaults_bool("TRUE"), Some(true));
        assert_eq!(parse_defaults_bool("false"), Some(false));
        assert_eq!(parse_defaults_bool(""), None);
    }

    #[test]
    fn parses_xdg_portal_contrast_responses() {
        assert_eq!(parse_portal_contrast("(uint32 1,)\n"), Some(true));
        assert_eq!(parse_portal_contrast("(<uint32 1>,)\n"), Some(true));
        assert_eq!(parse_portal_contrast("(uint32 0,)\n"), Some(false));
        assert_eq!(parse_portal_contrast("error"), None);
        assert_eq!(parse_portal_bool("(<false>,)\n"), Some(false));
        assert_eq!(parse_portal_bool("(true,)\n"), Some(true));
        assert_eq!(parse_portal_bool(""), None);
    }

    #[test]
    fn parses_gtk_settings_ini_reduced_motion() {
        assert_eq!(parse_gtk_ini_reduced_motion("[Settings]\ngtk-enable-animations=0\n"), Some(true));
        assert_eq!(parse_gtk_ini_reduced_motion("[Settings]\ngtk-enable-animations = false\n"), Some(true));
        assert_eq!(parse_gtk_ini_reduced_motion("[Settings]\ngtk-enable-animations = true\n"), Some(false));
        assert_eq!(parse_gtk_ini_reduced_motion("[Settings]\ngtk-theme-name=Adwaita\n"), None);
    }

    #[test]
    fn parses_windows_powershell_output() {
        assert_eq!(
            parse_windows_a11y("\u{feff}hc=1\r\nrm=0\r\n"),
            Preferences { high_contrast: true, reduced_motion: false }
        );
        assert_eq!(parse_windows_a11y("hc=0\nrm=1\n"), Preferences { high_contrast: false, reduced_motion: true });
        assert_eq!(parse_windows_a11y(""), Preferences::default());
    }

    #[test]
    fn parses_env_overrides() {
        assert_eq!(parse_env_contrast(Some("high")), Some(true));
        assert_eq!(parse_env_contrast(Some("normal")), Some(false));
        assert_eq!(parse_env_contrast(Some("bogus")), None);
        assert_eq!(parse_env_bool(Some("1")), Some(true));
        assert_eq!(parse_env_bool(Some("0")), Some(false));
        assert_eq!(parse_env_bool(None), None);
    }
}
