//! Restoring selected entries into a folder, safely.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use foundling_core::{Entry, EntryId, Listing, RestoreError, Timestamp, restore_to};

use foundling_block::BlockSource;
use foundling_block::diag::Tally;

/// What happened during a restore.
#[derive(Debug, Default, Clone)]
pub struct RecoverReport {
    pub files_written: u64,
    pub bytes_written: u64,
    /// Files restored with some unreadable ranges (zero-filled), and how
    /// many bytes were missing.
    pub incomplete: Vec<(PathBuf, u64)>,
    /// Entries that couldn't be written at all, with why. Data stored in a
    /// form Foundling can't decode yet reads `unsupported: <reason>`.
    pub failed: Vec<(PathBuf, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoverProgress {
    pub done_files: u64,
    pub total_files: u64,
    pub done_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum RecoverError {
    #[error("output folder {0} could not be created: {1}")]
    OutputDir(PathBuf, io::Error),
}

/// Check an existing child before descending into a reused recovery tree.
/// The metadata must come from symlink_metadata, so it describes the link
/// itself. A mount point can also change the physical destination.
pub fn plain_subdirectory(parent: &Path, child: &fs::Metadata) -> io::Result<bool> {
    if !child.is_dir() || child.is_symlink() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if child.dev() != parent.metadata()?.dev() {
            return Ok(false);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if child.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(false);
        }
    }
    #[cfg(not(unix))]
    let _ = parent;
    Ok(true)
}

fn descend(dest: &mut PathBuf, name: &str) -> io::Result<()> {
    let child = dest.join(name);
    match fs::create_dir(&child) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if !plain_subdirectory(dest, &child.symlink_metadata()?)? {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Err(e) => return Err(e),
    }
    *dest = child;
    Ok(())
}

/// Restore `ids` (files; folders are recreated as needed) under `out_dir`,
/// keeping their original folder structure.
///
/// - Existing files are never overwritten. A clash gets a ` (2)` suffix.
/// - Names are sanitized for the destination OS.
/// - Modification times are restored where known.
pub fn recover_to_dir(
    source: &dyn BlockSource,
    listing: &Listing,
    ids: &[EntryId],
    out_dir: &Path,
    progress: &mut dyn FnMut(RecoverProgress),
) -> Result<RecoverReport, RecoverError> {
    fs::create_dir_all(out_dir).map_err(|e| RecoverError::OutputDir(out_dir.to_path_buf(), e))?;
    let files: Vec<&Entry> = ids.iter().filter_map(|&id| listing.get(id)).filter(|e| !e.is_dir()).collect();
    let mut p = RecoverProgress {
        done_files: 0,
        total_files: files.len() as u64,
        done_bytes: 0,
        // Sizes from damaged metadata can be huge: saturate.
        total_bytes: files.iter().fold(0u64, |a, e| a.saturating_add(e.size)),
    };
    let mut report = RecoverReport::default();
    let mut notes = RestoreNotes::default();

    for e in files {
        let mut dest = out_dir.to_path_buf();
        // Data Foundling can't decode (Windows' EFS encryption) is refused
        // before any file is created: never a file of zeros or ciphertext.
        if let Some(reason) = e.unsupported() {
            let mut path = dest.clone();
            for part in listing.path(e.id) {
                path.push(sanitize_component(part));
            }
            log::debug!("restore: not saving {path:?}: unsupported: {reason}");
            notes.not_saved.note("", "unsupported", String::new);
            report.failed.push((path, RestoreError::Unsupported(reason.to_string()).to_string()));
            p.done_files += 1;
            p.done_bytes = p.done_bytes.saturating_add(e.size);
            progress(p);
            continue;
        }
        let parts = listing.path(e.id);
        let (name, dirs) = parts.split_last().unwrap_or((&"unnamed", &[]));
        if let Err(err) = dirs.iter().try_for_each(|d| descend(&mut dest, &notes.sanitized(d))) {
            log::warn!("restore: couldn't make a folder to save into: {err} ({:?})", err.kind());
            log::debug!("restore: couldn't make the folder {dest:?}: {err}");
            notes.not_saved.note("", "folder not created", String::new);
            report.failed.push((dest.clone(), err.to_string()));
            continue;
        }
        let safe = notes.sanitized(name);
        let (path, file) = match create_unique(&dest, &safe) {
            Ok((path, file, clashes)) => {
                if clashes > 0 {
                    notes.clashes += 1;
                    log::debug!("restore: {:?} already exists; saving as {path:?}", dest.join(&safe));
                }
                (path, file)
            }
            Err(err) => {
                log::warn!("restore: couldn't create a file to save into: {err} ({:?})", err.kind());
                log::debug!("restore: couldn't create {:?}: {err}", dest.join(&safe));
                notes.not_saved.note("", "file not created", String::new);
                report.failed.push((dest.join(name), err.to_string()));
                continue;
            }
        };
        let mut w = BufWriter::new(file);
        let result = match restore_to(source, e, &mut w) {
            Ok(r) => w.flush().map(|()| r).map_err(|err| ("write failed", err.to_string())),
            Err(err) => Err((
                match err {
                    RestoreError::IsDirectory => "is a folder",
                    RestoreError::Unsupported(_) => "unsupported",
                    RestoreError::Write(_) => "write failed",
                },
                err.to_string(),
            )),
        };
        match result {
            Ok(r) => {
                report.files_written += 1;
                report.bytes_written += r.bytes_written;
                let missing: u64 = r.unreadable.iter().map(|x| x.end - x.start).sum();
                if missing > 0 {
                    notes.partial += 1;
                    notes.partial_bytes += missing;
                    log::debug!(
                        "restore: {path:?} saved partially: {missing} of {} bytes unreadable in {} ranges, left as zeros: \
                         {:?}",
                        e.size,
                        r.unreadable.len(),
                        r.unreadable.iter().take(8).collect::<Vec<_>>()
                    );
                    report.incomplete.push((path.clone(), missing));
                }
                if let Some(t) = e.modified.as_ref().and_then(to_system_time)
                    && let Ok(f) = w.into_inner()
                {
                    let _ = f.set_modified(t);
                }
            }
            Err((why, err)) => {
                log::debug!("restore: {path:?} not saved: {err}");
                notes.not_saved.note("", why, String::new);
                report.failed.push((path, err));
            }
        }
        p.done_files += 1;
        p.done_bytes = p.done_bytes.saturating_add(e.size);
        progress(p);
    }
    notes.log(&report);
    Ok(report)
}

/// What [`recover_to_dir`] noticed, for one summary line in the log.
#[derive(Debug)]
struct RestoreNotes {
    not_saved: Tally,
    partial: u64,
    partial_bytes: u64,
    clashes: u64,
    sanitized: u64,
}

impl Default for RestoreNotes {
    fn default() -> Self {
        Self {
            not_saved: Tally::new(module_path!(), "restore: files not saved"),
            partial: 0,
            partial_bytes: 0,
            clashes: 0,
            sanitized: 0,
        }
    }
}

impl RestoreNotes {
    /// [`sanitize_component`], counting (and at debug, logging) the names it changes.
    fn sanitized(&mut self, name: &str) -> String {
        let s = sanitize_component(name);
        if s != name {
            self.sanitized += 1;
            log::debug!("restore: the name {name:?} can't be used as it is; saving it as {s:?}");
        }
        s
    }

    /// One line: info when something went wrong, debug otherwise.
    fn log(&self, report: &RecoverReport) {
        let level = if report.failed.is_empty() && self.partial == 0 { log::Level::Debug } else { log::Level::Info };
        log::log!(
            level,
            "restore: {} files saved ({} bytes); {} partial ({} bytes unreadable, left as zeros), {} not saved, {} \
             renamed because the name was taken, {} names changed to suit this system",
            report.files_written,
            report.bytes_written,
            self.partial,
            self.partial_bytes,
            report.failed.len(),
            self.clashes,
            self.sanitized
        );
        self.not_saved.log(log::Level::Info);
    }
}

/// Create `dir/name`, or `dir/name (2)`, `(3)`… if it exists. Never truncates.
/// Also says how many names were taken.
pub(crate) fn create_unique(dir: &Path, name: &str) -> io::Result<(PathBuf, File, u32)> {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 1..10_000 {
        let candidate = if n == 1 { name.to_string() } else { format!("{stem} ({n}){ext}") };
        let path = dir.join(&candidate);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => return Ok((path, f, n - 1)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("too many files with the same name"))
}

/// Make a recovered name safe to create on any OS.
///
/// Recovered names come from damaged media and can contain anything,
/// including `..` and path separators.
pub fn sanitize_component(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Windows silently drops trailing dots and spaces.
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
    if s.is_empty() || s == "." || s == ".." {
        s = "_".into();
    }
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        s.insert(0, '_');
    }
    // Most filesystems cap names at 255 bytes. Trim the stem and keep the extension.
    if s.len() > 255 {
        let ext = s.rfind('.').map(|i| s[i..].to_string()).filter(|e| e.len() < 32).unwrap_or_default();
        let mut stem: String = s[..s.len() - ext.len()].to_string();
        while stem.len() + ext.len() > 255 {
            stem.pop();
        }
        s = stem + &ext;
    }
    s
}

/// Convert a filesystem timestamp to `SystemTime`. Without a recorded
/// offset, the local time is treated as UTC.
fn to_system_time(t: &Timestamp) -> Option<SystemTime> {
    let days = days_from_civil(i64::from(t.year), u32::from(t.month), u32::from(t.day));
    let mut secs = days * 86_400 + i64::from(t.hour) * 3600 + i64::from(t.minute) * 60 + i64::from(t.second);
    secs -= i64::from(t.utc_offset_minutes.unwrap_or(0)) * 60;
    let secs = u64::try_from(secs).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs) + Duration::from_millis(u64::from(t.millis)))
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ScanOptions;
    use crate::{DiscoverOptions, discover, open, scan};
    use foundling_block::{MemSource, SharedSource};
    use foundling_core::Origin;
    use foundling_testkit::exfat::{ExfatImage, Layout};
    use foundling_testkit::pattern;
    use std::ops::ControlFlow;
    use std::sync::Arc;

    #[test]
    fn sanitizes_hostile_names() {
        assert_eq!(sanitize_component("../../etc/passwd"), ".._.._etc_passwd");
        assert_eq!(sanitize_component(".."), "_");
        assert_eq!(sanitize_component("con.txt"), "_con.txt");
        assert_eq!(sanitize_component("COM1"), "_COM1");
        assert_eq!(sanitize_component("COMPUTER.txt"), "COMPUTER.txt");
        assert_eq!(sanitize_component("photo. "), "photo");
        assert_eq!(sanitize_component("a\0b"), "a_b");
        let long = format!("{}.jpg", "x".repeat(300));
        let s = sanitize_component(&long);
        assert_eq!(s.len(), 255);
        assert!(s.ends_with(".jpg"));
    }

    #[test]
    fn civil_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(days_from_civil(2024, 6, 1), 19_875);
    }

    #[test]
    fn restores_deleted_tree_without_overwriting() -> Result<(), Box<dyn std::error::Error>> {
        let mut img = ExfatImage::format(16 << 20, 4096, "CARD");
        let dcim = img.mkdir(img.root(), "DCIM", 1);
        let data = pattern::fake_jpeg(5, 33_333);
        let f = img.add_file(dcim, "IMG_0001.JPG", &data, Layout::Contiguous);
        img.delete(f);
        let disk: SharedSource = Arc::new(MemSource::new(img.into_mbr_disk(1 << 20)));
        let d = discover(&disk, DiscoverOptions { deep: false });
        let vol = open(&disk, &d.volumes[0])?;
        let listing = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
        let ids: Vec<_> = listing.entries.iter().filter(|e| e.origin == Origin::Deleted).map(|e| e.id).collect();

        let out = tempfile::tempdir()?;
        let r1 = recover_to_dir(&**vol.source(), &listing, &ids, out.path(), &mut |_| {})?;
        let r2 = recover_to_dir(&**vol.source(), &listing, &ids, out.path(), &mut |_| {})?;
        assert_eq!((r1.files_written, r2.files_written), (1, 1));
        assert_eq!(fs::read(out.path().join("DCIM/IMG_0001.JPG"))?, data);
        assert_eq!(fs::read(out.path().join("DCIM/IMG_0001 (2).JPG"))?, data);
        #[cfg(unix)]
        {
            let elsewhere = tempfile::tempdir()?;
            let reused = tempfile::tempdir()?;
            std::os::unix::fs::symlink(elsewhere.path(), reused.path().join("DCIM"))?;
            let refused = recover_to_dir(&**vol.source(), &listing, &ids, reused.path(), &mut |_| {})?;
            assert_eq!((refused.files_written, refused.failed.len()), (0, 1));
            assert!(elsewhere.path().read_dir()?.next().is_none());
        }
        let mtime = fs::metadata(out.path().join("DCIM/IMG_0001.JPG"))?.modified()?;
        let expected = SystemTime::UNIX_EPOCH + Duration::from_secs(19_875 * 86_400 + 12 * 3600 + 30 * 60 + 10);
        assert_eq!(mtime, expected);
        Ok(())
    }
}
