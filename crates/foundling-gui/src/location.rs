//! Resolve shortcuts as the signed-in user. Only the drive ID goes to
//! the helper. A deleted file's original path is evidence, not a live path.
use foundling_api::DriveId;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Folder {
    pub label: String,
    pub shortcut: usize,
    relative: String,
    partition: Option<std::ops::Range<u64>>,
}

fn normalize(path: &str) -> String {
    let path = path.trim_matches(['/', '\\']).replace('\\', "/");
    if cfg!(any(windows, target_os = "macos")) { path.to_lowercase() } else { path }
}

impl Folder {
    pub fn new(label: String, shortcut: usize, relative: &str) -> Self {
        Self { label, shortcut, relative: normalize(relative), partition: None }
    }

    pub fn on_volume(&self, offset: Option<u64>) -> bool {
        self.partition.as_ref().is_none_or(|range| offset.is_some_and(|start| range.contains(&start)))
    }

    /// Content matches have no path. Show them separately in the same
    /// view, even when the file system itself could not be identified.
    pub fn includes(&self, item: &foundling_api::FoundItem) -> bool {
        match item.folder.as_deref() {
            Some(path) => self.on_volume(item.volume_offset) && self.matches(Some(path)),
            None => item.volume_offset.is_none() || self.on_volume(item.volume_offset),
        }
    }

    pub fn matches(&self, folder: Option<&str>) -> bool {
        let Some(path) = folder else { return false };
        let path = normalize(path);
        path.strip_prefix(&self.relative).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }
}

pub const NAMES: [&str; 4] = ["Downloads", "Desktop", "Documents", "Pictures"];

fn shortcut_path(index: usize) -> Option<PathBuf> {
    let name = *NAMES.get(index)?;
    #[cfg(windows)]
    {
        let _ = name;
        match index {
            0 => foundling_sys::user_downloads_dir(),
            1 => foundling_sys::user_desktop_dir(),
            _ => foundling_sys::user_library_folder(index == 3),
        }
    }
    #[cfg(not(windows))]
    {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        if cfg!(not(target_os = "macos")) {
            let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
            let key = ["XDG_DOWNLOAD_DIR", "XDG_DESKTOP_DIR", "XDG_DOCUMENTS_DIR", "XDG_PICTURES_DIR"][index];
            if let Ok(text) = std::fs::read_to_string(config.join("user-dirs.dirs"))
                && let Some(path) = crate::helplog::xdg_user_dir(&text, key, &home)
            {
                return (path != home).then_some(path);
            }
        }
        Some(home.join(name))
    }
}

pub fn resolve(index: usize, path: Option<PathBuf>) -> Option<(DriveId, Folder)> {
    let path = path.or_else(|| shortcut_path(index))?;
    let label = path.file_name()?.to_string_lossy().into_owned();
    let location = foundling_session::drives::locate_folder(&path)?;
    let mut folder = Folder::new(label, index, &location.relative);
    folder.partition = location.partition;
    Some((location.drive, folder))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn includes_children_but_never_a_sibling_or_an_unknown_path() {
        let folder = Folder::new("Downloads".into(), 0, "Users/Alex/Downloads");
        assert!(folder.matches(Some(r"Users\Alex\Downloads")));
        assert!(folder.matches(Some("/Users/Alex/Downloads/Travel")));
        assert!(!folder.matches(Some("Archive/2024/Users/Alex/Downloads")));
        assert!(!folder.matches(Some("Backup/Users/Alex/Downloads")));
        assert!(!folder.matches(Some("Users/Alex/Downloads-old")));
        assert!(!folder.matches(Some("Users/Bob/Downloads")));
        assert!(!folder.matches(Some("OtherUsers/Alex/Downloads")));
        assert!(!folder.matches(None));
    }

    #[test]
    fn volume_name_and_partition_are_part_of_the_location() {
        let mut folder = Folder::new("Downloads".into(), 0, "Data/Users/Alex/Downloads");
        folder.partition = Some(1024..8192);
        assert!(folder.matches(Some("/Data/Users/Alex/Downloads/Travel")));
        assert!(!folder.matches(Some("Archive/Users/Alex/Downloads")));
        assert!(folder.on_volume(Some(1024)));
        assert!(folder.on_volume(Some(2048)));
        assert!(!folder.on_volume(Some(8192)));
        assert!(!folder.on_volume(None));
    }
}
