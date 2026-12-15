//! Every command the window sends and every event it gets, summarised for
//! the run's log. Busy events are gathered: found items as counts with the
//! first few names, progress and thumbnails every so often.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use foundling_api::{Command, Event, FoundItem, Phase};

/// Found items, progress and thumbnails are summed up at most this often.
const EVERY: Duration = Duration::from_secs(5);
/// Found items named per summary.
const SAMPLE: usize = 3;

static THUMBS_ASKED: AtomicU64 = AtomicU64::new(0);

fn item(i: &FoundItem) -> String {
    format!(
        "#{} {:?} in {:?} ({:?}, {} bytes, {:?}{})",
        i.id.0,
        i.name,
        i.folder.as_deref().unwrap_or("-"),
        i.kind,
        i.size,
        i.state,
        if i.tiny { ", tiny" } else { "" }
    )
}

/// The log line for a command, if it gets one now.
pub fn command_line(c: &Command) -> Option<String> {
    Some(match c {
        Command::Thumbnail { item, max_side } => {
            let n = THUMBS_ASKED.fetch_add(1, Ordering::Relaxed) + 1;
            if n > 3 && !n.is_multiple_of(100) {
                return None;
            }
            format!("→ thumbnail #{n} asked (item {}, {max_side} px)", item.0)
        }
        Command::Save { items, into } => format!("→ save {} items into {into:?}", items.len()),
        Command::Start(s) => format!("→ start {s:?}"),
        // Paths stay out of the log at this level.
        Command::RepairVideo { item, .. } => format!("→ repair item {} with a reference video", item.0),
        Command::RepairVideoFile { .. } => "→ repair a video file on disk with a reference video".into(),
        Command::Unprotect => "→ undo leftover drive protections".into(),
        other => format!("→ {other:?}"),
    })
}

/// Gathers busy events between summaries. Lives on the event pump thread.
#[derive(Debug)]
pub struct Summary {
    found: u64,
    found_since: u64,
    sample: Vec<String>,
    thumbs: u64,
    thumbs_since: u64,
    thumb_bytes: u64,
    damaged_thumbs: u64,
    /// Text and facts sent for files (documents, videos).
    previews: u64,
    progress: Option<(Phase, u64, u64, Option<u64>)>,
    save_progress: Option<String>,
    last: Instant,
    phase: Option<Phase>,
}

impl Default for Summary {
    fn default() -> Self {
        Self {
            found: 0,
            found_since: 0,
            sample: Vec::new(),
            thumbs: 0,
            thumbs_since: 0,
            thumb_bytes: 0,
            damaged_thumbs: 0,
            previews: 0,
            progress: None,
            save_progress: None,
            last: Instant::now(),
            phase: None,
        }
    }
}

impl Summary {
    /// The log lines for an event: none for a busy event until it's time
    /// to sum up; the summary first, before anything else.
    pub fn event(&mut self, e: &Event) -> Vec<(log::Level, String)> {
        let mut out = Vec::new();
        let busy = matches!(
            e,
            Event::Found { .. }
                | Event::Progress { .. }
                | Event::Thumbnail(_)
                | Event::Preview(_)
                | Event::SaveProgress { .. }
                | Event::RepairProgress { .. }
        );
        match e {
            Event::Found { items } => {
                self.found += items.len() as u64;
                self.found_since += items.len() as u64;
                for i in items.iter().take(SAMPLE.saturating_sub(self.sample.len())) {
                    self.sample.push(item(i));
                }
            }
            Event::Progress { phase, done, total, eta_secs } => {
                self.progress = Some((*phase, *done, *total, *eta_secs));
            }
            Event::Preview(_) => self.previews += 1,
            Event::Thumbnail(t) => {
                self.thumbs += 1;
                self.thumbs_since += 1;
                self.thumb_bytes += t.rgba.len() as u64;
                if t.damaged_from_row.is_some() {
                    self.damaged_thumbs += 1;
                }
            }
            Event::SaveProgress { files_done, files_total, bytes_done, bytes_total } => {
                self.save_progress =
                    Some(format!("saving: {files_done}/{files_total} files, {bytes_done}/{bytes_total} bytes"));
            }
            Event::RepairProgress { item, done, total } => {
                self.save_progress = Some(format!("repairing item {}: {done}/{total}", item.0));
            }
            _ => {}
        }
        if !busy || self.last.elapsed() >= EVERY {
            out.extend(self.flush());
        }
        if busy {
            return out;
        }
        let warn = log::Level::Warn;
        let info = log::Level::Info;
        out.push(match e {
            Event::Hello { version, privileged } => (info, format!("← hello: protocol {version}, privileged {privileged}")),
            Event::Drives { drives } => {
                let list: Vec<String> = drives
                    .iter()
                    .map(|d| {
                        format!(
                            "{:?} {:?} {:?} {} bytes, labels {:?}, file systems {:?}, system {}, in use {}",
                            d.id.0, d.name, d.kind, d.size, d.labels, d.file_systems, d.system, d.in_use
                        )
                    })
                    .collect();
                (info, format!("← {} drives: [{}]", drives.len(), list.join("; ")))
            }
            Event::Phones { phones } => (info, format!("← phones and cameras plugged in by USB: {phones:?}")),
            Event::ImageOpened { drive } => (
                info,
                format!(
                    "← disk image {:?}: {} bytes, labels {:?}, file systems {:?}",
                    drive.id.0, drive.size, drive.labels, drive.file_systems
                ),
            ),
            Event::Checkpoint(c) => (
                info,
                format!(
                    "← checkpoint: {:?} {}/{} bytes searched by content, {} new files found by content; drive {} bytes, head {}",
                    c.phase,
                    c.done,
                    c.total,
                    c.spots.len(),
                    c.fingerprint.size,
                    c.fingerprint.head
                ),
            ),
            Event::Targets { targets } => {
                let list: Vec<String> =
                    targets.iter().map(|t| format!("{:?} {:?} {:?} {} bytes free, home {}", t.name, t.path, t.kind, t.free, t.home)).collect();
                (info, format!("← {} save places: [{}]", targets.len(), list.join("; ")))
            }
            Event::Plan(p) => (
                info,
                format!(
                    "← plan for {:?}: outlook {:?}, proceed {}, file system {:?}, steps {:?}, estimate {} s, headline {:?}",
                    p.drive.0, p.outlook, p.proceed, p.file_system, p.steps, p.estimate_secs, p.headline.english()
                ),
            ),
            Event::Phase { phase } => {
                self.phase = Some(*phase);
                (info, format!("← phase {phase:?}"))
            }
            Event::Protection { lines } => {
                let list: Vec<String> =
                    lines.iter().map(|l| format!("{:?}: {:?} ({:?})", l.text.english(), l.outcome, l.note.as_ref().map(|n| n.english()))).collect();
                (info, format!("← protection: [{}]", list.join("; ")))
            }
            Event::BlankCheck { blank_percent, conclusive, mostly_blank } => (
                info,
                format!("← quick check: {blank_percent}% blank, conclusive {conclusive}, mostly blank {mostly_blank}"),
            ),
            Event::Health(h) => (
                info,
                format!(
                    "← health of {:?}: {:?}, {:?}, details {:?}, advice {:?}",
                    h.drive.0,
                    h.level,
                    h.headline.english(),
                    h.details.iter().map(|d| d.english()).collect::<Vec<_>>(),
                    h.advice.as_ref().map(|a| a.english())
                ),
            ),
            Event::ReadTrouble(t) => (
                warn,
                format!(
                    "← read trouble: {} bytes unreadable in {} areas, {} slow reads, struggling {}",
                    t.unreadable_bytes, t.unreadable_areas, t.slow_reads, t.struggling
                ),
            ),
            Event::DriveGone => (warn, "← the drive went away".into()),
            Event::DriveBack => (info, "← the drive is back".into()),
            Event::Paused => (info, "← paused".into()),
            Event::Resumed => (info, "← resumed".into()),
            Event::Finished { stopped_early } => {
                (info, format!("← finished, stopped early {stopped_early}; {} items found in all", self.found))
            }
            Event::Saved { folder, saved, failed, cancelled } => {
                let list: Vec<String> = failed.iter().take(50).map(|f| format!("{:?}: {}", f.name, f.reason)).collect();
                let level = if failed.is_empty() { info } else { warn };
                (
                    level,
                    format!(
                        "← saved {saved} files into {folder:?}, cancelled {cancelled}, {} failed (first 50: [{}])",
                        failed.len(),
                        list.join("; ")
                    ),
                )
            }
            Event::Released => (info, "← released".into()),
            Event::Locked(l) => (
                info,
                format!("← encrypted volume {}: {} {:?}, {} bytes, asks for {:?}", l.volume, l.scheme, l.label, l.size, l.key),
            ),
            Event::Unlocked { volume, file_systems } => {
                (info, format!("← encrypted volume {volume} unlocked; file systems inside {file_systems:?}"))
            }
            Event::UnlockFailed { volume, message, retry } => {
                (warn, format!("← encrypted volume {volume} not unlocked (retry {retry}): {message}"))
            }
            Event::LeftLocked { volume, message } => (warn, format!("← encrypted volume {volume} left locked: {message}")),
            Event::Error { message } => (warn, format!("← error shown: {message}")),
            Event::Repaired { item, result } => (
                info,
                format!(
                    "← item {} repaired: {} of about {} ms kept, whole {}, silent {}, {} parts left out",
                    item.0, result.kept_ms, result.total_ms, result.whole, result.silent, result.left_out
                ),
            ),
            Event::RepairFailed { item, message } => (warn, format!("← item {} not repaired: {message}", item.0)),
            Event::Ejected { drive } => (info, format!("← ejected {:?}", drive.0)),
            Event::EjectFailed { drive, message } => (warn, format!("← couldn't eject {:?}: {message}", drive.0)),
            Event::Unprotected { restored, failed } => (info, format!("← unprotected: {restored} restored, {failed} failed")),
            Event::Log { .. }
            | Event::Found { .. }
            | Event::Progress { .. }
            | Event::Thumbnail(_)
            | Event::Preview(_)
            | Event::SaveProgress { .. }
            | Event::RepairProgress { .. } => {
                return out;
            }
        });
        out
    }

    /// Sum up the busy events since the last summary.
    pub fn flush(&mut self) -> Vec<(log::Level, String)> {
        let mut out = Vec::new();
        let info = log::Level::Info;
        if self.found_since > 0 {
            out.push((
                info,
                format!(
                    "← found {} more items ({} in all), e.g. [{}]",
                    self.found_since,
                    self.found,
                    self.sample.join("; ")
                ),
            ));
            self.found_since = 0;
            self.sample.clear();
        }
        if let Some((phase, done, total, eta)) = self.progress.take() {
            let pct = if total > 0 { done as f64 * 100.0 / total as f64 } else { 0.0 };
            out.push((info, format!("← progress {phase:?}: {done}/{total} ({pct:.1}%), {eta:?} s left")));
        }
        if self.thumbs_since > 0 {
            out.push((
                info,
                format!(
                    "← {} more thumbnails ({} in all, {} bytes of pixels, {} damaged; {} text/fact previews in all)",
                    self.thumbs_since, self.thumbs, self.thumb_bytes, self.damaged_thumbs, self.previews
                ),
            ));
            self.thumbs_since = 0;
        }
        if let Some(s) = self.save_progress.take() {
            out.push((info, format!("← {s}")));
        }
        self.last = Instant::now();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundling_api::{FileKind, ItemId, ItemState};

    fn found(id: u32) -> FoundItem {
        FoundItem {
            volume_offset: None,
            id: ItemId(id),
            kind: FileKind::Photo,
            name: format!("IMG_{id}.JPG"),
            folder: Some("DCIM".into()),
            size: 100,
            state: ItemState::Complete,
            date: None,
            camera: None,
            tiny: false,
            reassembled: false,
            pieces: 0,
            name_guessed: false,
            repairable: false,
            earlier_version: None,
            name_only: false,
        }
    }

    #[test]
    fn found_items_are_counted_with_a_sample() {
        let mut s = Summary::default();
        let items: Vec<FoundItem> = (0..1000).map(found).collect();
        assert!(s.event(&Event::Found { items }).is_empty());
        assert!(s.event(&Event::Progress { phase: Phase::FileSystem, done: 5, total: 10, eta_secs: None }).is_empty());
        let lines = s.event(&Event::Finished { stopped_early: false });
        let text: Vec<&str> = lines.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(lines.len(), 3, "{text:?}");
        assert!(text[0].contains("found 1000 more items (1000 in all)"), "{text:?}");
        assert!(text[0].contains("IMG_2.JPG") && !text[0].contains("IMG_3.JPG"), "{text:?}");
        assert!(text[1].contains("50.0%"), "{text:?}");
        assert!(text[2].contains("finished"), "{text:?}");
    }

    #[test]
    fn errors_are_warnings_and_commands_are_logged() {
        let mut s = Summary::default();
        let l = s.event(&Event::Error { message: foundling_api::Message::DriveGone });
        assert_eq!(l[0].0, log::Level::Warn);
        assert!(command_line(&Command::ListDrives).is_some_and(|l| l.contains("ListDrives")));
        let saves = command_line(&Command::Save { items: vec![ItemId(1), ItemId(2)], into: "/media/b".into() });
        assert!(saves.is_some_and(|l| l.contains("save 2 items")));
    }
}
