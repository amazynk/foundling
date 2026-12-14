//! Repairing a video whose index is lost, into the save folder.
//!
//! The found movie is read where it lies on the drive (read-only); the
//! reference is a file the person picked and may read. The repaired copy
//! goes into "Foundling/Recovered <date>" like saved files, under the same
//! rules: never onto the drive being recovered, only where the person may
//! write, and handed over to them.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use foundling_api::{Event, ItemId, Message, RepairResult, STANDALONE_REPAIR_ITEM};
use foundling_block::FileSource;
use foundling_carve::rebuild::RebuildError;
use foundling_engine::video::{RepairError, SoundKind, Stop, repair_entry, repair_file_into};
use foundling_sys::SameDevice;

use crate::caller::Caller;
use crate::control::{Events, lock};
use crate::job::Results;
use crate::save::{create_owned_save_folder, plain_reason};

/// Repair `item` with the video at `reference`, into the save folder under
/// `into`. Sends `RepairProgress`… and returns the last event (`Repaired`
/// or `RepairFailed`) for the caller to send once it no longer counts as
/// busy.
pub fn repair(
    item: ItemId,
    reference: &Path,
    into: &Path,
    results: &Mutex<Results>,
    ev: &Events,
    caller: &Caller,
    cancel: &AtomicBool,
) -> Event {
    let t = Instant::now();
    log::info!("repairing item {} with a reference video, for {caller:?}", item.0);
    log::debug!("repair: reference {reference:?}, saving under {into:?}");
    let (res, handed) = repair_inner(item, reference, into, results, ev, caller, cancel);
    let last = match res {
        Ok(result) => Event::Repaired { item, result },
        Err(message) => Event::RepairFailed { item, message },
    };
    if let Some(handed) = handed {
        caller.hand_over(&handed);
    }
    match &last {
        Event::Repaired { result, .. } => log::info!(
            "repair finished in {:.1} s: {} of about {} ms kept, whole {}, silent {}, {} parts left out",
            t.elapsed().as_secs_f64(),
            result.kept_ms,
            result.total_ms,
            result.whole,
            result.silent,
            result.left_out
        ),
        other => log::info!("repair ended after {:.1} s: {other:?}", t.elapsed().as_secs_f64()),
    }
    last
}

fn repair_inner(
    item: ItemId,
    reference: &Path,
    into: &Path,
    results: &Mutex<Results>,
    ev: &Events,
    caller: &Caller,
    cancel: &AtomicBool,
) -> (Result<RepairResult, Message>, Option<std::path::PathBuf>) {
    let (found, source_drive) = {
        let r = lock(results);
        (r.lookup(item), r.source_drives.clone())
    };
    let Some((source, entry)) = found else {
        log::warn!("repair: item {} is unknown (from an earlier job?)", item.0);
        return (Err(Message::SaveFailedOther), None);
    };
    if let Some((_, same)) = source_drive
        .iter()
        .map(|d| (d, foundling_sys::same_device(d, into)))
        .find(|(_, s)| matches!(s, SameDevice::Yes { .. }))
    {
        log::warn!("repair: the save place is on the drive being recovered: {same:?}");
        return (Err(Message::SaveOntoSource), None);
    }
    if foundling_sys::is_device(reference) {
        return (Err(Message::RepairReferenceNotMovie), None);
    }
    let refs = match FileSource::open(reference) {
        Ok(r) => r,
        Err(e) => {
            log::warn!("repair: the reference can't be opened: {}", crate::job::io_detail(&e));
            return (Err(Message::RepairReferenceUnreadable), None);
        }
    };
    let (folder, handed) = match create_owned_save_folder(into, caller) {
        Ok(paths) => paths,
        Err(e) => return (Err(e), None),
    };
    let mut last: Option<Instant> = None;
    let repaired = repair_entry(&*source, &entry, &refs, &folder, &mut |p| {
        if cancel.load(Ordering::SeqCst) {
            return std::ops::ControlFlow::Break(());
        }
        if last.is_none_or(|l| l.elapsed() >= Duration::from_millis(100)) {
            last = Some(Instant::now());
            ev.send(Event::RepairProgress { item, done: p.done, total: p.total });
        }
        std::ops::ControlFlow::Continue(())
    });
    let res = match repaired {
        Ok(r) => {
            let rep = &r.report;
            ev.send(Event::RepairProgress { item, done: 1, total: 1 });
            Ok(RepairResult {
                folder,
                file: r.path,
                kept_ms: rep.kept_ms,
                total_ms: rep.total_ms.max(rep.kept_ms),
                // A recording cut short is kept whole: the rest was never written.
                whole: matches!(rep.stop, Stop::End | Stop::Cut),
                silent: rep.sound == SoundKind::LeftOut,
                left_out: u32::try_from(rep.left_out.len()).unwrap_or(u32::MAX),
            })
        }
        Err(e) => {
            log::warn!("repair: {e}");
            Err(message_for(&e))
        }
    };
    (res, Some(handed))
}

/// Repair a standalone video file `broken` on disk with `reference`, writing
/// a new copy into the save folder under `into`.
pub fn repair_standalone(
    broken: &Path,
    reference: &Path,
    into: &Path,
    ev: &Events,
    caller: &Caller,
    cancel: &AtomicBool,
) -> Event {
    let t = Instant::now();
    let item = STANDALONE_REPAIR_ITEM;
    log::info!("repairing standalone video {broken:?}, for {caller:?}");
    let (res, handed) = repair_standalone_inner(broken, reference, into, ev, caller, cancel);
    let last = match res {
        Ok(result) => Event::Repaired { item, result },
        Err(message) => Event::RepairFailed { item, message },
    };
    if let Some(handed) = handed {
        caller.hand_over(&handed);
    }
    log::info!("standalone repair ended after {:.1} s", t.elapsed().as_secs_f64());
    last
}

fn repair_standalone_inner(
    broken: &Path,
    reference: &Path,
    into: &Path,
    ev: &Events,
    caller: &Caller,
    cancel: &AtomicBool,
) -> (Result<RepairResult, Message>, Option<std::path::PathBuf>) {
    if foundling_sys::is_device(broken) {
        return (Err(Message::RepairNotMovie), None);
    }
    if foundling_sys::is_device(reference) {
        return (Err(Message::RepairReferenceNotMovie), None);
    }
    if matches!(foundling_sys::same_physical_disk(broken, into), SameDevice::Yes { .. }) {
        return (Err(Message::SaveOntoSource), None);
    }
    repair_standalone_unchecked(broken, reference, into, ev, caller, cancel)
}

fn repair_standalone_unchecked(
    broken: &Path,
    reference: &Path,
    into: &Path,
    ev: &Events,
    caller: &Caller,
    cancel: &AtomicBool,
) -> (Result<RepairResult, Message>, Option<std::path::PathBuf>) {
    let (folder, handed) = match create_owned_save_folder(into, caller) {
        Ok(paths) => paths,
        Err(e) => return (Err(e), None),
    };
    let item = STANDALONE_REPAIR_ITEM;
    let mut last: Option<Instant> = None;
    let repaired = repair_file_into(reference, broken, &folder, &mut |p| {
        if cancel.load(Ordering::SeqCst) {
            return std::ops::ControlFlow::Break(());
        }
        if last.is_none_or(|l| l.elapsed() >= Duration::from_millis(100)) {
            last = Some(Instant::now());
            ev.send(Event::RepairProgress { item, done: p.done, total: p.total });
        }
        std::ops::ControlFlow::Continue(())
    });
    let res = match repaired {
        Ok(r) => {
            let rep = &r.report;
            ev.send(Event::RepairProgress { item, done: 1, total: 1 });
            Ok(RepairResult {
                folder,
                file: r.path,
                kept_ms: rep.kept_ms,
                total_ms: rep.total_ms.max(rep.kept_ms),
                whole: matches!(rep.stop, Stop::End | Stop::Cut),
                silent: rep.sound == SoundKind::LeftOut,
                left_out: u32::try_from(rep.left_out.len()).unwrap_or(u32::MAX),
            })
        }
        Err(e) => {
            log::warn!("standalone repair: {e}");
            Err(message_for(&e))
        }
    };
    (res, Some(handed))
}

/// What to tell the person about a repair that didn't work.
pub fn message_for(e: &RepairError) -> Message {
    if e.is_cancelled() {
        return Message::RepairStopped;
    }
    match e {
        RepairError::Rebuild(r) => match r {
            RebuildError::ReferenceNotMovie | RebuildError::ReferenceNoVideo => Message::RepairReferenceNotMovie,
            RebuildError::ReferenceCodec => Message::RepairReferenceCodec,
            RebuildError::ReferenceUnsupported | RebuildError::TooBig => Message::RepairReferenceUnsupported,
            RebuildError::BrokenNotMovie => Message::RepairNotMovie,
            RebuildError::Mismatch => Message::RepairMismatch,
            RebuildError::NothingFound => Message::RepairNothingFound,
            RebuildError::Cancelled => Message::RepairStopped,
        },
        RepairError::Reference(_) => Message::RepairReferenceUnreadable,
        RepairError::Broken(_) | RepairError::Unreadable(_) => Message::RepairUnreadable,
        RepairError::Write(io) => plain_reason(&io.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_repair_writes_repaired_file_into_owned_folder() {
        use foundling_testkit::camera::{self, Camera};
        let dir = tempfile::tempdir().unwrap();
        let cam = Camera::action();
        let lost = camera::movie(61, cam, 20);
        let broken = dir.path().join("cut.mp4");
        std::fs::write(&broken, lost.without_index(usize::MAX)).unwrap();
        let reference = dir.path().join("ref.mp4");
        std::fs::write(&reference, camera::movie(62, cam, 15).file).unwrap();
        let into = dir.path().join("out");
        std::fs::create_dir(&into).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let ev = Events::new(tx);
        let cancel = AtomicBool::new(false);
        let (res, handed) =
            repair_standalone_unchecked(&broken, &reference, &into, &ev, &Caller::Unrestricted, &cancel);
        let r = res.unwrap();
        assert!(r.file.is_file());
        assert!(r.folder.starts_with(into.canonicalize().unwrap().join("Foundling")));
        assert!(handed.is_some());
        drop(rx);
    }
}
