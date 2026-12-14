//! Repairing a movie whose index (`moov`) is lost, with a reference movie
//! from the same camera: the engine side of
//! [`foundling_carve::rebuild`].
//!
//! The broken movie is read either from a found file ([`repair_entry`],
//! through its extents on the drive being recovered, read-only) or from a
//! file on disk ([`repair_file`]). The repaired copy is always a new file:
//! nothing is overwritten, and a copy that couldn't be finished is removed.
//! Where it may be written (never onto the drive being recovered) is the
//! caller's to check, as for saving.

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use foundling_block::{BlockSource, FileSource, ReadError};
use foundling_carve::rebuild::{self, RebuildError, Rebuilt};
pub use foundling_carve::rebuild::{Report, SoundKind, Stop, Timing, VideoCodec};
use foundling_core::Entry;

use crate::restore::{create_unique, sanitize_component};

/// Why a movie couldn't be repaired.
#[derive(Debug, thiserror::Error)]
pub enum RepairError {
    #[error("{0}")]
    Rebuild(#[from] RebuildError),
    #[error("the reference couldn't be opened: {0}")]
    Reference(io::Error),
    #[error("the broken movie couldn't be opened: {0}")]
    Broken(io::Error),
    /// The found file's data is stored in a form that can't be read here
    /// (encrypted, or compressed in a way Foundling doesn't read).
    #[error("the broken movie's data can't be read: {0}")]
    Unreadable(String),
    #[error("writing the repaired copy failed: {0}")]
    Write(io::Error),
}

impl RepairError {
    /// Whether it was stopped on purpose.
    pub fn is_cancelled(&self) -> bool {
        match self {
            Self::Rebuild(RebuildError::Cancelled) => true,
            Self::Write(e) => e.kind() == io::ErrorKind::Interrupted,
            _ => false,
        }
    }
}

/// How far a repair has got: 0 to `total` over reading the broken movie
/// and then writing the copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepairProgress {
    pub done: u64,
    pub total: u64,
}

/// A repaired copy: where it was written, and what was rebuilt.
#[derive(Debug, Clone)]
pub struct Repaired {
    pub path: PathBuf,
    pub report: Report,
}

/// A found file read as a source of its own bytes (in file order).
#[derive(Debug)]
struct EntrySource<'a> {
    volume: &'a dyn BlockSource,
    entry: &'a Entry,
}

impl BlockSource for EntrySource<'_> {
    fn len(&self) -> u64 {
        self.entry.size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        foundling_block::check_bounds(offset, buf.len(), self.entry.size)?;
        let missing = foundling_core::read_at(self.volume, self.entry, offset, buf);
        match missing.first() {
            None => Ok(()),
            Some(r) => Err(ReadError::BadSector { offset: r.start }),
        }
    }

    fn describe(&self) -> String {
        format!("found file ({} bytes)", self.entry.size)
    }
}

/// The name of the repaired copy of `name`: `clip (repaired).mp4`.
pub fn repaired_name(name: &str) -> String {
    let clean = sanitize_component(name);
    match clean.rfind('.') {
        Some(i) if i > 0 => format!("{} (repaired){}", &clean[..i], &clean[i..]),
        _ => format!("{clean} (repaired).mp4"),
    }
}

/// Repair a found movie (`entry` on `volume`) with what `reference` teaches,
/// and write the copy into `folder` (made if needed) under
/// [`repaired_name`], or `… (2)` if that is taken.
pub fn repair_entry(
    volume: &dyn BlockSource,
    entry: &Entry,
    reference: &dyn BlockSource,
    folder: &Path,
    progress: &mut dyn FnMut(RepairProgress) -> ControlFlow<()>,
) -> Result<Repaired, RepairError> {
    if let Some(reason) = entry.unsupported() {
        return Err(RepairError::Unreadable(reason.to_string()));
    }
    let broken = EntrySource { volume, entry };
    let rebuilt = plan(reference, &broken, progress)?;
    fs::create_dir_all(folder).map_err(RepairError::Write)?;
    let (path, file, _) = create_unique(folder, &repaired_name(&entry.name)).map_err(RepairError::Write)?;
    write(&rebuilt, &broken, file, &path, progress)?;
    Ok(Repaired { path, report: rebuilt.report })
}

/// Repair the movie at `broken` with the reference at `reference`, into a new
/// unique file inside `folder` (created if needed), never overwriting existing
/// files.
pub fn repair_file_into(
    reference: &Path,
    broken: &Path,
    folder: &Path,
    progress: &mut dyn FnMut(RepairProgress) -> ControlFlow<()>,
) -> Result<Repaired, RepairError> {
    let r = FileSource::open(reference).map_err(RepairError::Reference)?;
    let b = FileSource::open(broken).map_err(RepairError::Broken)?;
    let rebuilt = plan(&r, &b, progress)?;
    fs::create_dir_all(folder).map_err(RepairError::Write)?;
    let name = broken.file_name().map_or_else(|| "video.mp4".to_string(), |n| n.to_string_lossy().into_owned());
    let (path, file, _) = create_unique(folder, &repaired_name(&name)).map_err(RepairError::Write)?;
    write(&rebuilt, &b, file, &path, progress)?;
    Ok(Repaired { path, report: rebuilt.report })
}

/// Repair the movie at `broken` with the reference at `reference`, into
/// the new file `out` (which must not exist yet).
pub fn repair_file(
    reference: &Path,
    broken: &Path,
    out: &Path,
    progress: &mut dyn FnMut(RepairProgress) -> ControlFlow<()>,
) -> Result<Report, RepairError> {
    if out.exists() {
        return Err(RepairError::Write(io::Error::new(io::ErrorKind::AlreadyExists, "the output file exists")));
    }
    let r = FileSource::open(reference).map_err(RepairError::Reference)?;
    let b = FileSource::open(broken).map_err(RepairError::Broken)?;
    let rebuilt = plan(&r, &b, progress)?;
    let file = fs::OpenOptions::new().write(true).create_new(true).open(out).map_err(RepairError::Write)?;
    write(&rebuilt, &b, file, out, progress)?;
    Ok(rebuilt.report)
}

fn plan(
    reference: &dyn BlockSource,
    broken: &dyn BlockSource,
    progress: &mut dyn FnMut(RepairProgress) -> ControlFlow<()>,
) -> Result<Rebuilt, RepairError> {
    let rebuilt = rebuild::rebuild(reference, broken, &mut |done, total| {
        progress(RepairProgress { done, total: total.saturating_mul(2) })
    })?;
    let r = &rebuilt.report;
    log::info!(
        "repair: {} pictures ({} keyframes, {} ms) and {} sound frames kept, {} of {} media bytes, stopped: {:?}; \
         sound {:?}, left out {:?}",
        r.pictures,
        r.keyframes,
        r.kept_ms,
        r.sound_frames,
        r.kept_bytes,
        r.media_bytes,
        r.stop,
        r.sound,
        r.left_out
    );
    Ok(rebuilt)
}

/// Write the copy into `file` (just created at `path`); remove it if that
/// doesn't work out.
fn write(
    rebuilt: &Rebuilt,
    broken: &dyn BlockSource,
    file: File,
    path: &Path,
    progress: &mut dyn FnMut(RepairProgress) -> ControlFlow<()>,
) -> Result<(), RepairError> {
    let walk = rebuilt.report.media_bytes.max(1);
    let len = rebuilt.len().max(1);
    let mut out = BufWriter::with_capacity(1 << 20, file);
    let written = rebuilt
        .write_to(broken, &mut out, &mut |done, _| {
            let scaled = u64::try_from(u128::from(done) * u128::from(walk) / u128::from(len)).unwrap_or(walk);
            progress(RepairProgress { done: walk + scaled, total: walk * 2 })
        })
        .and_then(|_| out.flush())
        .and_then(|()| out.get_ref().sync_all());
    if let Err(e) = written {
        drop(out);
        if let Err(rm) = fs::remove_file(path) {
            log::warn!("repair: couldn't remove the unfinished copy: {rm}");
        }
        return Err(RepairError::Write(e));
    }
    log::debug!("repair: wrote {path:?}");
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use foundling_block::MemSource;
    use foundling_core::{EntryKind, Evidence, Extent, Listing, NewEntry, Origin, Recoverability};
    use foundling_testkit::camera::{self, Camera};

    #[test]
    fn names() {
        assert_eq!(repaired_name("GOPR0042.MP4"), "GOPR0042 (repaired).MP4");
        assert_eq!(repaired_name("a/b.mov"), "a_b (repaired).mov");
        assert_eq!(repaired_name("clip"), "clip (repaired).mp4");
    }

    #[test]
    fn a_found_movie_is_repaired_into_a_new_file_and_files_on_disk_too() {
        let cam = Camera::phone();
        let reference = camera::movie(1, cam, 60);
        let lost = camera::movie(2, cam, 90);
        let broken = lost.without_index(usize::MAX);
        // On a "drive": the broken movie in two pieces.
        let half = broken.len() / 2;
        let mut disk = vec![0u8; 4096];
        disk.extend(&broken[half..]);
        disk.resize(disk.len().next_multiple_of(4096) + 4096, 0);
        let second = disk.len() as u64;
        disk.extend(&broken[..half]);
        let mut listing = Listing::default();
        let id = listing.push(NewEntry {
            parent: None,
            name: "VID_0001.mp4".into(),
            kind: EntryKind::File,
            origin: Origin::Carved,
            size: broken.len() as u64,
            extents: vec![
                Extent { offset: second, len: half as u64 },
                Extent { offset: 4096, len: (broken.len() - half) as u64 },
            ],
            created: None,
            modified: None,
            accessed: None,
            recoverability: Recoverability::Damaged,
            evidence: vec![Evidence::DecodeFailed],
            record_offset: None,
        });
        let volume = MemSource::new(disk);
        let refs = MemSource::new(reference.file.clone());
        let dir = tempfile::tempdir().unwrap();
        let mut last = RepairProgress { done: 0, total: 0 };
        let entry = listing.get(id).unwrap();
        let r = repair_entry(&volume, entry, &refs, dir.path(), &mut |p| {
            assert!(p.done <= p.total);
            last = p;
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(last.done, last.total);
        assert_eq!(r.path, dir.path().join("VID_0001 (repaired).mp4"));
        assert_eq!(r.report.pictures, 90);
        let first = fs::read(&r.path).unwrap();
        assert_eq!(first.len() as u64, r.report.len);
        // Again: a new name, the first copy untouched.
        let again = repair_entry(&volume, entry, &refs, dir.path(), &mut |_| ControlFlow::Continue(())).unwrap();
        assert_eq!(again.path, dir.path().join("VID_0001 (repaired) (2).mp4"));
        assert_eq!(fs::read(&again.path).unwrap(), first);

        // From files on disk; an existing output is never overwritten.
        let rp = dir.path().join("ref.mp4");
        let bp = dir.path().join("broken.mp4");
        fs::write(&rp, &reference.file).unwrap();
        fs::write(&bp, &broken).unwrap();
        let out = dir.path().join("fixed.mp4");
        let rep = repair_file(&rp, &bp, &out, &mut |_| ControlFlow::Continue(())).unwrap();
        assert_eq!(rep.pictures, 90);
        assert_eq!(fs::read(&out).unwrap(), first);
        let e = repair_file(&rp, &bp, &out, &mut |_| ControlFlow::Continue(())).unwrap_err();
        assert!(matches!(e, RepairError::Write(ref io) if io.kind() == io::ErrorKind::AlreadyExists), "{e}");

        // repair_file_into chooses a unique file name inside `folder`.
        let into_dir = dir.path().join("into");
        let rep1 = repair_file_into(&rp, &bp, &into_dir, &mut |_| ControlFlow::Continue(())).unwrap();
        assert_eq!(rep1.path, into_dir.join("broken (repaired).mp4"));
        let rep2 = repair_file_into(&rp, &bp, &into_dir, &mut |_| ControlFlow::Continue(())).unwrap();
        assert_eq!(rep2.path, into_dir.join("broken (repaired) (2).mp4"));
        // Stopped while writing: nothing is left behind.
        let out2 = dir.path().join("stopped.mp4");
        let mut calls = 0;
        let e = repair_file(&rp, &bp, &out2, &mut |p| {
            calls += 1;
            if p.done > p.total / 2 { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        })
        .unwrap_err();
        assert!(e.is_cancelled(), "{e}");
        assert!(!out2.exists());
        // A mismatched reference: refused, nothing written.
        let other = camera::movie(3, Camera::dslr(), 30);
        fs::write(&rp, &other.file).unwrap();
        let out3 = dir.path().join("mismatch.mp4");
        let e = repair_file(&rp, &bp, &out3, &mut |_| ControlFlow::Continue(())).unwrap_err();
        assert!(matches!(e, RepairError::Rebuild(RebuildError::Mismatch)), "{e}");
        assert!(!out3.exists());
    }
}
