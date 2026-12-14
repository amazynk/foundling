//! A search that didn't finish: kept on disk so it can be carried on after
//! the app was closed or crashed.
//!
//! The window keeps it, not the session: the window runs as the person, so
//! the file is theirs, private (0600 in the 0700 state folder, see
//! `runlog::state_dir`), and the privileged helper never writes anything. It
//! is built from the session's `Checkpoint` events and removed when the
//! search finishes, is stopped, or the person starts over. Legacy checkpoints
//! in `runlog::log_dir` are still read and cleaned up.
//!
//! It holds no file names or contents: the drive's name and fingerprint,
//! the answers, how far the search by content got and where the files it
//! found by content lie (offsets only).

use std::path::{Path, PathBuf};

use foundling_api::{Answers, Checkpoint, DriveFingerprint, DriveId, DriveKind, FoundSpot, Phase, ResumeFrom};
use serde::{Deserialize, Serialize};

/// Bumped when the file's meaning changes; other versions are ignored.
pub const VERSION: u32 = 1;
const FILE: &str = "unfinished-search.json";

/// A search to carry on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub version: u32,
    /// "12 Nov 2026", the day it ran.
    pub day: String,
    pub drive: DriveId,
    pub drive_name: String,
    pub drive_kind: DriveKind,
    pub drive_size: u64,
    pub answers: Answers,
    /// "Copy it first": the copy carries on too.
    pub image_to: Option<PathBuf>,
    pub search_anyway: bool,
    /// Known once the job has opened the drive.
    pub fingerprint: Option<DriveFingerprint>,
    /// Bytes of the search by content done, of `total` (0 before it began).
    pub done: u64,
    pub total: u64,
    pub spots: Vec<FoundSpot>,
    /// Files shown so far, to tell the person.
    pub found: usize,
}

impl Saved {
    /// Fold a checkpoint in. Progress never goes backwards: a carried-on
    /// search reports from where it carries on.
    pub fn apply(&mut self, c: Checkpoint) {
        self.fingerprint = Some(c.fingerprint);
        if c.phase == Phase::ContentSearch {
            self.total = c.total;
            self.done = self.done.max(c.done);
        }
        self.spots.extend(c.spots);
    }

    /// What the next job needs, once the drive was opened at least once.
    pub fn resume_from(&self) -> Option<ResumeFrom> {
        Some(ResumeFrom { fingerprint: self.fingerprint.clone()?, done: self.done, spots: self.spots.clone() })
    }

    /// How far it got, 0–100, for the offer.
    pub fn percent(&self) -> u32 {
        if self.total == 0 { 0 } else { ((self.done as f64 / self.total as f64) * 100.0).floor().min(99.0) as u32 }
    }
}

fn primary_file() -> Option<PathBuf> {
    crate::runlog::state_dir().map(|d| d.join(FILE))
}

fn legacy_file(primary: Option<&Path>) -> Option<PathBuf> {
    crate::runlog::log_dir().map(|d| d.join(FILE)).filter(|p| Some(p.as_path()) != primary)
}

pub fn load() -> Option<Saved> {
    let primary = primary_file();
    let legacy = legacy_file(primary.as_deref());
    load_with(primary.as_deref(), legacy.as_deref())
}

pub(crate) fn load_with(primary: Option<&Path>, legacy: Option<&Path>) -> Option<Saved> {
    primary.and_then(load_from).or_else(|| legacy.and_then(load_from))
}

pub fn load_from(path: &Path) -> Option<Saved> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            log::warn!("couldn't read the unfinished search {}: {e}", path.display());
            return None;
        }
    };
    match serde_json::from_str::<Saved>(&text) {
        Ok(s) if s.version == VERSION => Some(s),
        Ok(s) => {
            log::info!("ignoring an unfinished search saved by another version (file version {})", s.version);
            None
        }
        Err(e) => {
            log::warn!("ignoring the unfinished search {}: it doesn't parse ({e})", path.display());
            None
        }
    }
}

pub fn store(s: &Saved) {
    let primary = primary_file();
    let legacy = legacy_file(primary.as_deref());
    store_with(primary.as_deref(), legacy.as_deref(), s);
}

pub(crate) fn store_with(primary: Option<&Path>, legacy: Option<&Path>, s: &Saved) {
    if let Some(p) = primary {
        store_at(p, s);
    }
    if let Some(l) = legacy.filter(|l| l.exists()) {
        forget_at(l);
    }
}

/// Write it whole to a new file and move that into place, so a crash
/// mid-write leaves the previous one.
pub fn store_at(path: &Path, s: &Saved) {
    let Some(dir) = path.parent() else { return };
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    if let Err(e) = b.create(dir) {
        log::warn!("couldn't make {}: {e}", dir.display());
        return;
    }
    let text = match serde_json::to_string(s) {
        Ok(t) => t,
        Err(e) => {
            log::warn!("couldn't write down the unfinished search: {e}");
            return;
        }
    };
    let tmp = path.with_extension("json.new");
    let write = || -> std::io::Result<()> {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        std::io::Write::write_all(&mut o.open(&tmp)?, text.as_bytes())?;
        std::fs::rename(&tmp, path)
    };
    if let Err(e) = write() {
        log::warn!("couldn't save the unfinished search to {}: {e}", path.display());
    }
}

pub fn forget() {
    let primary = primary_file();
    let legacy = legacy_file(primary.as_deref());
    forget_with(primary.as_deref(), legacy.as_deref());
}

pub(crate) fn forget_with(primary: Option<&Path>, legacy: Option<&Path>) {
    if let Some(p) = primary {
        forget_at(p);
    }
    if let Some(l) = legacy.filter(|l| l.exists()) {
        forget_at(l);
    }
}

pub fn forget_at(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => log::info!("forgot the unfinished search"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("couldn't remove {}: {e}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use foundling_api::{FileKind, UsedSince, WhatHappened, WhenHappened};

    pub fn sample() -> Saved {
        Saved {
            version: VERSION,
            day: "12 Nov 2026".into(),
            drive: DriveId("/dev/sdb".into()),
            drive_name: "SanDisk Extreme".into(),
            drive_kind: DriveKind::SdCard,
            drive_size: 64_000_000_000,
            answers: Answers {
                what: WhatHappened::Deleted,
                when: WhenHappened::ThisWeek,
                used_since: UsedSince::No,
                matters: vec![FileKind::Photo],
            },
            image_to: None,
            search_anyway: false,
            fingerprint: None,
            done: 0,
            total: 0,
            spots: vec![],
            found: 0,
        }
    }

    #[test]
    fn checkpoints_add_up_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join(FILE);
        let mut s = sample();
        assert!(s.resume_from().is_none(), "nothing to carry on before the drive was opened");
        let fp = DriveFingerprint { size: 64, serial: None, model: None, head: "00ff".into() };
        let spot = |o| FoundSpot { area: 0, extents: vec![(o, 100)] };
        s.apply(Checkpoint { fingerprint: fp.clone(), phase: Phase::FileSystem, done: 0, total: 0, spots: vec![] });
        s.apply(Checkpoint {
            fingerprint: fp.clone(),
            phase: Phase::ContentSearch,
            done: 40,
            total: 100,
            spots: vec![spot(1)],
        });
        s.apply(Checkpoint {
            fingerprint: fp.clone(),
            phase: Phase::ContentSearch,
            done: 30,
            total: 100,
            spots: vec![spot(2)],
        });
        assert_eq!(s.done, 40);
        assert_eq!(s.percent(), 40);
        let r = s.resume_from().unwrap();
        assert_eq!(r.spots.len(), 2);
        assert_eq!(r.fingerprint, fp);

        store_at(&path, &s);
        assert_eq!(load_from(&path), Some(s.clone()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Another version's file, or a broken one, is ignored.
        store_at(&path, &Saved { version: VERSION + 1, ..s });
        assert_eq!(load_from(&path), None);
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(load_from(&path), None);
        forget_at(&path);
        assert!(!path.exists());
        forget_at(&path);
    }

    #[test]
    fn legacy_checkpoint_loads_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("logs").join(FILE);
        let primary = dir.path().join("state").join(FILE);
        let s = sample();
        store_at(&legacy, &s);

        assert_eq!(load_with(Some(&primary), Some(&legacy)), Some(s.clone()));
        store_with(Some(&primary), Some(&legacy), &s);
        assert!(primary.exists());
        assert!(!legacy.exists());

        store_at(&legacy, &s);
        forget_with(Some(&primary), Some(&legacy));
        assert!(!primary.exists());
        assert!(!legacy.exists());
    }
}
