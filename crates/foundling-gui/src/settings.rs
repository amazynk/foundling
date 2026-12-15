//! A few things remembered between runs, in `settings.txt` in the config
//! folder (see `runlog::config_dir`), with read fallback to the legacy log
//! folder so existing settings survive the move.

use std::io::Write;
use std::path::{Path, PathBuf};

const FILE: &str = "settings.txt";

fn primary_file() -> Option<PathBuf> {
    crate::runlog::config_dir().map(|d| d.join(FILE))
}

fn legacy_file(primary: Option<&Path>) -> Option<PathBuf> {
    crate::runlog::log_dir().map(|d| d.join(FILE)).filter(|p| Some(p.as_path()) != primary)
}

/// The value of `key` in `text`.
pub fn get<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| l.split_once('=').filter(|(k, _)| k.trim() == key).map(|(_, v)| v.trim()))
}

/// `text` with `key` set to `value` (other lines kept).
pub fn set(text: &str, key: &str, value: &str) -> String {
    let mut out: Vec<String> =
        text.lines().filter(|l| l.split_once('=').is_none_or(|(k, _)| k.trim() != key)).map(str::to_string).collect();
    out.push(format!("{key}={value}"));
    out.join("\n") + "\n"
}

fn read(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            log::warn!("couldn't read the settings {}: {e}", path.display());
            String::new()
        }
    }
}

pub(crate) fn load_with(primary: Option<&Path>, legacy: Option<&Path>, key: &str) -> Option<String> {
    if let Some(p) = primary
        && let Some(v) = get(&read(p), key)
    {
        return Some(v.to_string());
    }
    if let Some(l) = legacy
        && let Some(v) = get(&read(l), key)
    {
        return Some(v.to_string());
    }
    None
}

pub(crate) fn store_with(primary: Option<&Path>, legacy: Option<&Path>, pairs: &[(&str, &str)]) {
    let Some(path) = primary else { return };
    let mut text = if path.exists() {
        read(path)
    } else if let Some(l) = legacy.filter(|l| l.exists()) {
        read(l)
    } else {
        String::new()
    };
    for (key, value) in pairs {
        text = if value.is_empty() { remove(&text, key) } else { set(&text, key, value) };
    }
    if let Some(dir) = path.parent() {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        if let Err(e) = b.create(dir) {
            log::warn!("couldn't make {}: {e}", dir.display());
            return;
        }
    }
    let write = || -> std::io::Result<()> {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        o.open(path)?.write_all(text.as_bytes())
    };
    if let Err(e) = write() {
        log::warn!("couldn't save the settings {}: {e}", path.display());
    }
}

/// The saved value of `key`, if any.
pub fn load(key: &str) -> Option<String> {
    let primary = primary_file();
    let legacy = legacy_file(primary.as_deref());
    load_with(primary.as_deref(), legacy.as_deref(), key)
}

/// Save `pairs` (other keys are kept). An empty value removes the key.
pub fn store(pairs: &[(&str, &str)]) {
    if crate::runlog::get().memory_only() {
        return;
    }
    let primary = primary_file();
    let legacy = legacy_file(primary.as_deref());
    store_with(primary.as_deref(), legacy.as_deref(), pairs);
}

/// `text` without `key`.
pub fn remove(text: &str, key: &str) -> String {
    let out: Vec<&str> = text.lines().filter(|l| l.split_once('=').is_none_or(|(k, _)| k.trim() != key)).collect();
    if out.is_empty() { String::new() } else { out.join("\n") + "\n" }
}

/// The zoom the person chose last time, if any.
pub fn load_zoom() -> Option<f32> {
    let v = load("zoom")?;
    match v.parse::<f32>() {
        Ok(z) => Some(z),
        Err(e) => {
            log::warn!("ignoring the saved zoom {v:?}: {e}");
            None
        }
    }
}

pub fn save_zoom(zoom: f32) {
    store(&[("zoom", &format!("{zoom}"))]);
}

/// Remembered logical window dimensions, screen position and maximize state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowGeometry {
    pub width: u32,
    pub height: u32,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub maximized: bool,
}

const MIN_W: u32 = 760;
const MAX_W: u32 = 3840;
const MIN_H: u32 = 560;
const MAX_H: u32 = 2400;
const MAX_COORD: i32 = 10_000;

/// Parse saved geometry strings (`window_size`, `window_pos`, `window_max`),
/// clamping sizes to sensible bounds and ignoring corrupt values.
pub fn parse_window_geometry(size: Option<&str>, pos: Option<&str>, max: Option<&str>) -> Option<WindowGeometry> {
    let (w, h) = size?.trim().split_once('x')?;
    let width = w.trim().parse::<u32>().ok()?;
    let height = h.trim().parse::<u32>().ok()?;
    if width < 200 || height < 200 {
        return None;
    }
    let width = width.clamp(MIN_W, MAX_W);
    let height = height.clamp(MIN_H, MAX_H);
    let (x, y) = pos
        .and_then(|p| p.trim().split_once(','))
        .and_then(|(xs, ys)| Some((xs.trim().parse::<i32>().ok()?, ys.trim().parse::<i32>().ok()?)))
        .filter(|&(x, y)| (-MAX_COORD..=MAX_COORD).contains(&x) && (-MAX_COORD..=MAX_COORD).contains(&y))
        .map_or((None, None), |(x, y)| (Some(x), Some(y)));
    let maximized = max.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    Some(WindowGeometry { width, height, x, y, maximized })
}

pub fn load_window_geometry() -> Option<WindowGeometry> {
    parse_window_geometry(load("window_size").as_deref(), load("window_pos").as_deref(), load("window_max").as_deref())
}

pub fn save_window_geometry(g: WindowGeometry) {
    let size = format!("{}x{}", g.width.clamp(MIN_W, MAX_W), g.height.clamp(MIN_H, MAX_H));
    let pos = match (g.x, g.y) {
        (Some(x), Some(y)) if (-MAX_COORD..=MAX_COORD).contains(&x) && (-MAX_COORD..=MAX_COORD).contains(&y) => {
            format!("{x},{y}")
        }
        _ => String::new(),
    };
    let max = if g.maximized { "1" } else { "0" };
    store(&[("window_size", &size), ("window_pos", &pos), ("window_max", max)]);
}

/// Whether completion and attention sound cues are turned on (default: on).
pub fn load_sound_enabled() -> bool {
    !matches!(load("sound").as_deref().map(str::trim), Some("0" | "false" | "off" | "no"))
}

pub fn save_sound_enabled(on: bool) {
    store(&[("sound", if on { "1" } else { "0" })]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemePref {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePref {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("light") => Self::Light,
            Some("dark") => Self::Dark,
            _ => Self::System,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub const fn index(self) -> i32 {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }

    pub const fn from_index(i: i32) -> Self {
        match i {
            1 => Self::Light,
            2 => Self::Dark,
            _ => Self::System,
        }
    }
}

pub fn load_theme() -> ThemePref {
    ThemePref::parse(load("theme").as_deref())
}

pub fn save_theme(pref: ThemePref) {
    let val = if pref == ThemePref::System { "" } else { pref.as_str() };
    store(&[("theme", val)]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContrastPref {
    #[default]
    System,
    Standard,
    High,
}

impl ContrastPref {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("off" | "standard" | "0" | "false") => Self::Standard,
            Some("on" | "high" | "1" | "true") => Self::High,
            _ => Self::System,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Standard => "off",
            Self::High => "on",
        }
    }

    pub const fn index(self) -> i32 {
        match self {
            Self::System => 0,
            Self::Standard => 1,
            Self::High => 2,
        }
    }

    pub const fn from_index(i: i32) -> Self {
        match i {
            1 => Self::Standard,
            2 => Self::High,
            _ => Self::System,
        }
    }
}

pub fn load_contrast() -> ContrastPref {
    ContrastPref::parse(load("high_contrast").as_deref())
}

pub fn save_contrast(pref: ContrastPref) {
    let val = if pref == ContrastPref::System { "" } else { pref.as_str() };
    store(&[("high_contrast", val)]);
}

pub fn parse_view_mode(raw: Option<&str>) -> crate::results::ViewMode {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("list") => crate::results::ViewMode::List,
        _ => crate::results::ViewMode::Grid,
    }
}

pub fn load_view_mode() -> crate::results::ViewMode {
    parse_view_mode(load("view_mode").as_deref())
}

pub fn save_view_mode(mode: crate::results::ViewMode) {
    let val = match mode {
        crate::results::ViewMode::Grid => "",
        crate::results::ViewMode::List => "list",
    };
    store(&[("view_mode", val)]);
}

pub fn load_language() -> Option<String> {
    load("lang").map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("system"))
}

pub fn save_language(code: Option<&str>) {
    let val = code.map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("system")).unwrap_or("");
    store(&[("lang", val)]);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn keys_are_replaced_and_others_kept() {
        let t = set("", "zoom", "1.25");
        assert_eq!(get(&t, "zoom"), Some("1.25"));
        let t = set(&format!("other=x\n{t}"), "zoom", "0.9");
        assert_eq!(get(&t, "zoom"), Some("0.9"));
        assert_eq!(get(&t, "other"), Some("x"));
        assert_eq!(t.matches("zoom").count(), 1);
        let t = remove(&t, "zoom");
        assert_eq!(get(&t, "zoom"), None);
        assert_eq!(get(&t, "other"), Some("x"));
        assert_eq!(remove("zoom=1\n", "zoom"), "");
    }

    #[test]
    fn legacy_settings_are_read_and_migrated_to_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("logs").join(FILE);
        let primary = dir.path().join("config").join(FILE);
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "zoom=1.25\nupdate-check=off\n").unwrap();

        assert_eq!(load_with(Some(&primary), Some(&legacy), "zoom").as_deref(), Some("1.25"));

        store_with(Some(&primary), Some(&legacy), &[("zoom", "1.5")]);
        assert!(primary.exists());
        assert_eq!(load_with(Some(&primary), Some(&legacy), "zoom").as_deref(), Some("1.5"));
        assert_eq!(load_with(Some(&primary), Some(&legacy), "update-check").as_deref(), Some("off"));
    }

    #[test]
    fn parses_and_clamps_window_geometry() {
        assert_eq!(
            parse_window_geometry(Some("1280x900"), Some("120,80"), Some("0")),
            Some(WindowGeometry { width: 1280, height: 900, x: Some(120), y: Some(80), maximized: false })
        );
        assert_eq!(
            parse_window_geometry(Some("500x400"), Some("99999,0"), Some("1")),
            Some(WindowGeometry { width: 760, height: 560, x: None, y: None, maximized: true })
        );
        assert_eq!(parse_window_geometry(Some("10x10"), None, None), None);
        assert_eq!(parse_window_geometry(Some("bad"), None, None), None);
        assert_eq!(parse_window_geometry(None, Some("10,20"), None), None);
    }

    #[test]
    fn round_trips_geometry_and_sound_in_settings() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join(FILE);
        let size = "1400x920";
        store_with(
            Some(&primary),
            None,
            &[("window_size", size), ("window_pos", "50,-20"), ("window_max", "0"), ("sound", "0")],
        );
        let g = parse_window_geometry(
            load_with(Some(&primary), None, "window_size").as_deref(),
            load_with(Some(&primary), None, "window_pos").as_deref(),
            load_with(Some(&primary), None, "window_max").as_deref(),
        );
        assert_eq!(g, Some(WindowGeometry { width: 1400, height: 920, x: Some(50), y: Some(-20), maximized: false }));
        assert_eq!(load_with(Some(&primary), None, "sound").as_deref(), Some("0"));
    }

    #[test]
    fn parses_theme_contrast_and_view_mode_preferences() {
        assert_eq!(ThemePref::parse(None), ThemePref::System);
        assert_eq!(ThemePref::parse(Some("light")), ThemePref::Light);
        assert_eq!(ThemePref::parse(Some("DARK")), ThemePref::Dark);
        assert_eq!(ThemePref::parse(Some("bogus")), ThemePref::System);

        assert_eq!(ContrastPref::parse(None), ContrastPref::System);
        assert_eq!(ContrastPref::parse(Some("off")), ContrastPref::Standard);
        assert_eq!(ContrastPref::parse(Some("on")), ContrastPref::High);
        assert_eq!(ContrastPref::parse(Some("weird")), ContrastPref::System);

        assert_eq!(parse_view_mode(None), crate::results::ViewMode::Grid);
        assert_eq!(parse_view_mode(Some("list")), crate::results::ViewMode::List);
        assert_eq!(parse_view_mode(Some("grid")), crate::results::ViewMode::Grid);

        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join(FILE);
        store_with(Some(&primary), None, &[("theme", "dark"), ("high_contrast", "on"), ("lang", "de")]);
        assert_eq!(ThemePref::parse(load_with(Some(&primary), None, "theme").as_deref()), ThemePref::Dark);
        assert_eq!(
            ContrastPref::parse(load_with(Some(&primary), None, "high_contrast").as_deref()),
            ContrastPref::High
        );
        assert_eq!(load_with(Some(&primary), None, "lang").as_deref(), Some("de"));
        store_with(Some(&primary), None, &[("theme", ""), ("lang", "")]);
        assert_eq!(load_with(Some(&primary), None, "theme"), None);
        assert_eq!(load_with(Some(&primary), None, "lang"), None);
    }
}
