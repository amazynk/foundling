//! Saving chosen files into "Foundling/Recovered <date>" on another drive.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use foundling_api::{Event, ItemId, Message, SaveFailure};
use foundling_block::SharedSource;
use foundling_core::{EntryId, Listing};
use foundling_engine::recover_to_dir;
use foundling_sys::SameDevice;

use crate::caller::Caller;
use crate::control::{Events, lock};
use crate::job::Results;

/// `11 Nov 2026`.
pub fn date_label(year: i64, month: u32, day: u32) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let m = MONTHS.get(month.saturating_sub(1) as usize).copied().unwrap_or("");
    format!("{day} {m} {year}")
}

/// Today's date in the computer's own time zone, on every system: `TZ`
/// or `/etc/localtime` on Linux and macOS, the system's zone on Windows
/// (all read by `jiff`). UTC only if the zone can't be told at all.
pub fn today() -> (i64, u32, u32) {
    date_in(jiff::Timestamp::now(), &jiff::tz::TimeZone::system())
}

/// The calendar date at `t` in `tz`.
fn date_in(t: jiff::Timestamp, tz: &jiff::tz::TimeZone) -> (i64, u32, u32) {
    let d = t.to_zoned(tz.clone()).date();
    (i64::from(d.year()), d.month().unsigned_abs().into(), d.day().unsigned_abs().into())
}

fn save_folder_name() -> String {
    let (y, m, d) = today();
    format!("Recovered {}", date_label(y, m, d))
}

/// The folder a save goes into.
#[cfg(test)]
pub fn save_folder(into: &Path) -> PathBuf {
    into.join("Foundling").join(save_folder_name())
}

fn ensure_owned_subdir(parent_real: &Path, name: &str, caller: &Caller) -> Result<(PathBuf, bool), Message> {
    let child = parent_real.join(name);
    for _ in 0..2 {
        match std::fs::symlink_metadata(&child) {
            Ok(m) => {
                if !foundling_engine::plain_subdirectory(parent_real, &m).unwrap_or(false) {
                    log::warn!("save: {child:?} is a link or not a plain folder; refusing");
                    return Err(crate::caller::NOT_YOURS_TO_WRITE);
                }
                let Ok(child_real) = child.canonicalize() else {
                    return Err(Message::SaveCantMakeFolder);
                };
                if child_real.parent() != Some(parent_real) {
                    log::warn!("save: {child:?} resolves to {child_real:?}, outside {parent_real:?}; refusing");
                    return Err(crate::caller::NOT_YOURS_TO_WRITE);
                }
                if !caller.owns_path(&child) {
                    log::warn!("save: existing folder {child:?} does not belong to {caller:?}; refusing");
                    return Err(crate::caller::NOT_YOURS_TO_WRITE);
                }
                return Ok((child_real, true));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match std::fs::create_dir(&child) {
                Ok(()) => {
                    let Ok(child_real) = child.canonicalize() else {
                        return Err(Message::SaveCantMakeFolder);
                    };
                    if child_real.parent() != Some(parent_real) {
                        log::warn!("save: {child:?} resolves to {child_real:?}, outside {parent_real:?}; refusing");
                        return Err(crate::caller::NOT_YOURS_TO_WRITE);
                    }
                    return Ok((child_real, false));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    log::warn!("save: can't make {child:?}: {}", crate::job::io_detail(&e));
                    return Err(match e.kind() {
                        std::io::ErrorKind::PermissionDenied => Message::SaveNotAllowed,
                        _ => Message::SaveCantMakeFolder,
                    });
                }
            },
            Err(e) => {
                log::warn!("save: can't make {child:?}: {}", crate::job::io_detail(&e));
                return Err(match e.kind() {
                    std::io::ErrorKind::PermissionDenied => Message::SaveNotAllowed,
                    _ => Message::SaveCantMakeFolder,
                });
            }
        }
    }
    Err(Message::SaveCantMakeFolder)
}

/// Create `into/Foundling/Recovered <date>` safely without following symlinks or
/// junctions, returning `(save_folder, hand_over_target)`.
pub(crate) fn create_owned_save_folder(into: &Path, caller: &Caller) -> Result<(PathBuf, PathBuf), Message> {
    let Ok(into_real) = into.canonicalize() else {
        return Err(Message::SaveCantMakeFolder);
    };
    let (top_real, existed_top) = ensure_owned_subdir(&into_real, "Foundling", caller)?;
    let day = save_folder_name();
    let (folder_real, _existed_day) = ensure_owned_subdir(&top_real, &day, caller)?;
    let hand_over = if existed_top { folder_real.clone() } else { top_real };
    Ok((folder_real, hand_over))
}

/// Why a file couldn't be saved, for the person (the engine's reason is
/// logged).
pub fn plain_reason(err: &str) -> Message {
    // Data Foundling can't decode: Windows' EFS encryption, or a kind of
    // compression it doesn't read. Nothing was written.
    if let Some(reason) = err.strip_prefix("unsupported: ") {
        return if reason.contains("(EFS)") { Message::NotSavedEncrypted } else { Message::NotSavedCompressed };
    }
    let e = err.to_ascii_lowercase();
    if e.contains("no space") {
        Message::SaveFailedNoRoom
    } else if e.contains("permission denied") || e.contains("access is denied") {
        Message::SaveFailedNotAllowed
    } else if e.contains("read-only") {
        Message::SaveFailedReadOnly
    } else if e.contains("unreadable") || e.contains("outside") || e.contains("read") {
        Message::SaveFailedUnreadable
    } else {
        Message::SaveFailedOther
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Save `items` under `into`. Sends `SaveProgress`…, then `Saved` (or `Error`).
/// Everything created is handed over to `caller`, even after a failure.
/// Returns the last event (`Saved` or `Error`) for the caller to send once
/// it no longer counts as saving.
pub fn save(
    items: &[ItemId],
    into: &Path,
    results: &Mutex<Results>,
    ev: &Events,
    caller: &Caller,
    cancel: &AtomicBool,
) -> Event {
    let t = Instant::now();
    log::info!(
        "saving {} items into {into:?}: free there {:?} bytes, for {caller:?}",
        items.len(),
        crate::drives::free_space(into)
    );
    let (last, handed) = save_inner(items, into, results, ev, caller, cancel);
    if let Some(handed) = handed {
        log::info!("handing {handed:?} over to {caller:?}");
        caller.hand_over(&handed);
    }
    match &last {
        Event::Saved { folder, saved, failed, cancelled } => log::info!(
            "save finished in {:.1} s: {saved} saved, {} not (fully) saved, cancelled {cancelled}, into {folder:?}; \
             free there now {:?} bytes",
            t.elapsed().as_secs_f64(),
            failed.len(),
            crate::drives::free_space(into)
        ),
        other => log::warn!("save ended after {:.1} s with {other:?}", t.elapsed().as_secs_f64()),
    }
    last
}

/// Startup-drive searches must positively identify a separate disk, even
/// if the source was unplugged or the system no longer lists it.
pub(crate) fn safe_destination(sources: &[PathBuf], into: &Path, system: bool) -> bool {
    let checks = sources.iter().map(|source| foundling_sys::same_device(source, into));
    let allowed = destination_allowed(checks, system);
    if !allowed {
        log::warn!("cannot safely save into {into:?} while reading {sources:?}");
    }
    allowed
}

fn destination_allowed(checks: impl Iterator<Item = SameDevice>, system: bool) -> bool {
    let mut checked = false;
    for same in checks {
        if matches!(same, SameDevice::Yes { .. }) || (system && same == SameDevice::Unknown) {
            return false;
        }
        checked = true;
    }
    checked || !system
}

fn save_inner(
    items: &[ItemId],
    into: &Path,
    results: &Mutex<Results>,
    ev: &Events,
    caller: &Caller,
    cancel: &AtomicBool,
) -> (Event, Option<PathBuf>) {
    // Copy out what's needed, so a running search isn't held up.
    let (groups, source_drive, reading_system) = {
        let r = lock(results);
        let mut groups: Vec<(usize, SharedSource, Listing, Vec<EntryId>)> = Vec::new();
        for &id in items {
            let Some((s, e)) = r.get(id) else {
                log::warn!("save: item {} is unknown (from an earlier job?); skipped", id.0);
                continue;
            };
            match groups.iter_mut().find(|g| g.0 == s) {
                Some(g) => g.3.push(e),
                None => {
                    let Some(sec) = r.sections.get(s) else { continue };
                    groups.push((s, sec.source.clone(), sec.listing.clone(), vec![e]));
                }
            }
        }
        (groups, r.source_drives.clone(), r.reading_system)
    };
    if !safe_destination(&source_drive, into, reading_system) {
        return (Event::Error { message: Message::SaveOntoSource }, None);
    }
    let (folder, handed) = match create_owned_save_folder(into, caller) {
        Ok(paths) => paths,
        Err(message) => return (Event::Error { message }, None),
    };

    let files: Vec<u64> = groups
        .iter()
        .flat_map(|(_, _, l, ids)| ids.iter().filter_map(|&i| l.get(i)).filter(|e| !e.is_dir()).map(|e| e.size))
        .collect();
    let files_total = files.len() as u32;
    let bytes_total: u64 = files.iter().copied().fold(0u64, u64::saturating_add);
    let (mut files_before, mut bytes_before) = (0u32, 0u64);
    let mut last: Option<Instant> = None;
    let mut saved = 0u32;
    let mut failed = Vec::new();
    ev.send(Event::SaveProgress { files_done: 0, files_total, bytes_done: 0, bytes_total });
    let mut cancelled = false;
    // One file at a time, so a cancel takes effect after the current file.
    'groups: for (_, source, listing, ids) in &groups {
        for one in ids.chunks(1) {
            if cancel.load(Ordering::SeqCst) {
                log::info!("save cancelled after {files_before} of {files_total} files");
                cancelled = true;
                break 'groups;
            }
            let ids = one;
            let report = recover_to_dir(&**source, listing, ids, &folder, &mut |p| {
                if last.is_none_or(|l| l.elapsed() >= Duration::from_millis(100)) {
                    last = Some(Instant::now());
                    ev.send(Event::SaveProgress {
                        files_done: files_before + p.done_files as u32,
                        files_total,
                        bytes_done: bytes_before + p.done_bytes,
                        bytes_total,
                    });
                }
            });
            let report = match report {
                Ok(r) => r,
                Err(e) => {
                    log::warn!("save: recovering into {folder:?} failed: {e} ({e:?})");
                    return (Event::Error { message: Message::SaveCantMakeFolder }, Some(handed));
                }
            };
            let in_group = ids.iter().filter_map(|&i| listing.get(i)).filter(|e| !e.is_dir());
            files_before += in_group.clone().count() as u32;
            // Sizes from damaged metadata can be huge: saturate.
            bytes_before = in_group.fold(bytes_before, |a, e| a.saturating_add(e.size));
            saved += report.files_written as u32;
            for (p, why) in &report.incomplete {
                log::warn!("saved with gaps: {why} bytes couldn't be read and are left blank");
                log::debug!("saved with gaps: {p:?}");
                failed.push(SaveFailure { name: file_name(p), reason: Message::SavedWithGaps });
            }
            for (p, err) in &report.failed {
                log::warn!("not saved: {err}");
                log::debug!("not saved: {p:?}");
                failed.push(SaveFailure { name: file_name(p), reason: plain_reason(err) });
            }
        }
    }
    if !cancelled {
        ev.send(Event::SaveProgress { files_done: files_total, files_total, bytes_done: bytes_total, bytes_total });
    }
    (Event::Saved { folder, saved, failed, cancelled }, Some(handed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_saves_and_repairs_require_a_confirmed_separate_destination() {
        let same = SameDevice::Yes { disk: "source".into() };
        assert!(!destination_allowed([same.clone()].into_iter(), true));
        assert!(!destination_allowed([SameDevice::No, same].into_iter(), false));
        assert!(!destination_allowed([SameDevice::Unknown].into_iter(), true));
        assert!(!destination_allowed(std::iter::empty(), true));
        assert!(destination_allowed([SameDevice::No].into_iter(), true));
        assert!(destination_allowed(std::iter::empty(), false)); // a disk image
    }

    #[test]
    fn dates() {
        assert_eq!(date_label(2026, 11, 11), "11 Nov 2026");
        assert_eq!(date_label(2026, 1, 3), "3 Jan 2026");
    }

    /// Late in the evening of 10 Nov in UTC, it's already 11 Nov in New
    /// Zealand and still 10 Nov in California: the folder takes the date
    /// where the person is, not UTC's.
    #[test]
    fn the_date_is_the_local_one() -> Result<(), jiff::Error> {
        use jiff::tz::{Offset, TimeZone};
        let t: jiff::Timestamp = "2026-11-10T23:30:00Z".parse()?;
        assert_eq!(date_in(t, &TimeZone::UTC), (2026, 11, 10));
        assert_eq!(date_in(t, &TimeZone::fixed(Offset::constant(13))), (2026, 11, 11));
        assert_eq!(date_in(t, &TimeZone::fixed(Offset::constant(-8))), (2026, 11, 10));
        // Just after midnight UTC on New Year's Day, it's still the old year west of Greenwich.
        let t: jiff::Timestamp = "2027-01-01T00:10:00Z".parse()?;
        assert_eq!(date_in(t, &TimeZone::fixed(Offset::constant(-5))), (2026, 12, 31));
        // A real zone with daylight saving (NZDT, +13, in November), where
        // the system has the time zone database.
        if let Ok(nz) = TimeZone::get("Pacific/Auckland") {
            assert_eq!(date_in("2026-11-10T11:30:00Z".parse()?, &nz), (2026, 11, 11));
            assert_eq!(date_in("2026-11-10T10:30:00Z".parse()?, &nz), (2026, 11, 10));
        }
        // `today` is the system zone's date, which is within a day of UTC's.
        let (y, m, d) = today();
        let local = jiff::civil::date(y as i16, m as i8, d as i8);
        let utc = jiff::Timestamp::now().to_zoned(TimeZone::UTC).date();
        assert!((local - utc).get_days().abs() <= 1, "{local} vs {utc}");
        assert_eq!(
            save_folder(Path::new("x")),
            Path::new("x/Foundling").join(format!("Recovered {}", date_label(y, m, d)))
        );
        Ok(())
    }

    #[test]
    fn reasons() {
        assert_eq!(
            plain_reason("No space left on device (os error 28)").to_string(),
            "There's no room left where you're saving."
        );
        assert_eq!(plain_reason("Permission denied (os error 13)"), Message::SaveFailedNotAllowed);
        assert_eq!(plain_reason("weird"), Message::SaveFailedOther);
        assert_eq!(
            plain_reason(
                "unsupported: encrypted by Windows (EFS); it can only be opened on the Windows account that encrypted it"
            ),
            Message::NotSavedEncrypted
        );
        assert_eq!(plain_reason("unsupported: compressed by macOS with LZFSE"), Message::NotSavedCompressed);
    }

    #[cfg(unix)]
    #[test]
    fn preplanted_symlink_save_folder_is_refused() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let into = dir.path().join("into");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&into)?;
        std::fs::create_dir(&outside)?;
        std::os::unix::fs::symlink(&outside, into.join("Foundling"))?;
        let res = create_owned_save_folder(&into, &Caller::Unrestricted);
        assert_eq!(res, Err(crate::caller::NOT_YOURS_TO_WRITE));
        assert_eq!(std::fs::read_dir(&outside)?.count(), 0);
        Ok(())
    }
}
