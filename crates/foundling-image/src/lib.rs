//! The imager: copy a device to an image file once, then recover from the
//! copy.
//!
//! Imaging first protects the data twice over. A failing drive is read
//! once, in the gentlest order, instead of many times by every scan. And an
//! SSD can't TRIM anything away from a copy.
//!
//! The method is GNU ddrescue's, and so is the map format: Foundling and
//! ddrescue can resume each other's work.
//!
//! 1. **Copy.** Read everything not tried yet in large chunks. A chunk that
//!    fails is marked *non-trimmed* (`*`) and skipped. Lingering on bad
//!    areas is the worst thing for a failing drive.
//! 2. **Scrape.** Go back to the failed chunks and read them sector by
//!    sector. Good sectors become *finished* (`+`), bad ones *bad* (`-`).
//! 3. **Retry** bad sectors, if asked.
//!
//! The map is saved every few seconds (after the image data is flushed),
//! so an interrupted copy resumes where it stopped. All-zero chunks are not
//! written to a new image, so blank (trimmed or never used) areas take no
//! disk space.

use std::fs::{File, OpenOptions};
use std::io;
use std::ops::{ControlFlow, Range};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use foundling_block::{BlockSource, BlockState, ReadError, SectorMap, map::Phase};

/// How to image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageOptions {
    /// Read size for the copy pass.
    pub chunk: usize,
    /// Read failed chunks sector by sector after the copy pass.
    pub scrape: bool,
    /// Extra passes over bad sectors.
    pub retries: u32,
}

impl Default for ImageOptions {
    fn default() -> Self {
        Self { chunk: 1 << 20, scrape: true, retries: 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageProgress {
    pub phase: Phase,
    /// Bytes copied successfully so far (including earlier runs).
    pub finished: u64,
    /// Bytes found unreadable so far.
    pub bad: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageReport {
    pub finished: u64,
    /// Bytes in bad sectors (`-`).
    pub bad: u64,
    /// Bytes not read yet, or failed but not scraped (only when cancelled
    /// or with scraping off).
    pub pending: u64,
    pub total: u64,
    /// Bytes actually written to disk (blank chunks are skipped).
    pub written: u64,
    pub cancelled: bool,
}

impl ImageReport {
    pub fn is_complete(&self) -> bool {
        self.pending == 0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Map(#[from] foundling_block::map::MapParseError),
    #[error("{path} already exists but has no map file ({map}); refusing to overwrite or guess its state")]
    ExistsWithoutMap { path: PathBuf, map: PathBuf },
    #[error("the image is {image} bytes but the source is {source_len} bytes; is this the right image?")]
    SizeMismatch { image: u64, source_len: u64 },
    #[error(
        "the source stopped responding at offset {offset}: {source}. The map is saved; run the same command again to resume"
    )]
    SourceGone {
        offset: u64,
        #[source]
        source: io::Error,
    },
}

fn io_err(path: &Path, source: io::Error) -> ImageError {
    ImageError::Io { path: path.to_path_buf(), source }
}

fn reject_symlink(path: &Path) -> Result<(), ImageError> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(m) if m.file_type().is_symlink() || !m.is_file() => Err(io_err(
            path,
            io::Error::new(io::ErrorKind::InvalidInput, "refusing to follow symbolic link or non-file"),
        )),
        Ok(_) => Ok(()),
        Err(e) => Err(io_err(path, e)),
    }
}

/// The default map path for an image: `card.img` → `card.img.map`.
pub fn default_map_path(image: &Path) -> PathBuf {
    let mut s = image.as_os_str().to_owned();
    s.push(".map");
    PathBuf::from(s)
}

struct Out<'a> {
    file: File,
    path: &'a Path,
    map: SectorMap,
    map_path: &'a Path,
    last_save: Instant,
    /// The image was created by this run, so unwritten areas are zeros.
    fresh: bool,
    written: u64,
}

impl Out<'_> {
    fn io(&self, source: io::Error) -> ImageError {
        ImageError::Io { path: self.path.to_path_buf(), source }
    }

    fn write(&mut self, off: u64, data: &[u8]) -> Result<(), ImageError> {
        if self.fresh && data.iter().all(|&b| b == 0) {
            return Ok(());
        }
        write_all_at(&self.file, data, off).map_err(|e| self.io(e))?;
        self.written += data.len() as u64;
        Ok(())
    }

    /// Flush the image, then the map, so the map never claims data that
    /// isn't on disk yet.
    fn save(&mut self) -> Result<(), ImageError> {
        use std::io::Write;
        self.file.sync_data().map_err(|e| self.io(e))?;
        let tmp = self.map_path.with_extension("map.tmp");
        let mapio = |source| ImageError::Io { path: self.map_path.to_path_buf(), source };
        match std::fs::symlink_metadata(&tmp) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(m) if !m.file_type().is_symlink() && m.is_file() => {
                std::fs::remove_file(&tmp).map_err(mapio)?;
            }
            Ok(_) => {
                return Err(mapio(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing symbolic link at temp map path",
                )));
            }
            Err(e) => return Err(mapio(e)),
        }
        reject_symlink(self.map_path)?;
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(mapio)?;
        f.write_all(self.map.to_mapfile().as_bytes()).map_err(mapio)?;
        f.sync_data().map_err(mapio)?;
        drop(f);
        std::fs::rename(&tmp, self.map_path).map_err(mapio)?;
        self.last_save = Instant::now();
        Ok(())
    }

    fn maybe_save(&mut self) -> Result<(), ImageError> {
        if self.last_save.elapsed() >= Duration::from_secs(5) { self.save() } else { Ok(()) }
    }

    fn progress(&self) -> ImageProgress {
        ImageProgress {
            phase: self.map.phase,
            finished: self.map.bytes_in(BlockState::Finished),
            bad: self.map.bytes_in(BlockState::BadSector),
            total: self.map.len(),
        }
    }

    fn report(&self, cancelled: bool) -> ImageReport {
        let finished = self.map.bytes_in(BlockState::Finished);
        let bad = self.map.bytes_in(BlockState::BadSector);
        ImageReport {
            finished,
            bad,
            pending: self.map.len() - finished - bad,
            total: self.map.len(),
            written: self.written,
            cancelled,
        }
    }
}

/// Whether a read error means "this spot is bad" (keep going) or "the
/// device is gone" (stop, keep the map).
fn classify(e: ReadError) -> Result<(), ImageError> {
    match e {
        ReadError::Io { offset, source } => {
            // ENXIO, ENODEV, ENOMEDIUM: unplugged, or the card was pulled.
            if matches!(source.raw_os_error(), Some(6 | 19 | 123)) || source.kind() == io::ErrorKind::NotFound {
                Err(ImageError::SourceGone { offset, source })
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

fn runs(map: &SectorMap, states: &[BlockState]) -> Vec<Range<u64>> {
    map.runs().filter(|(_, s)| states.contains(s)).map(|(r, _)| r).collect()
}

/// Copy `src` into `dest`, recording progress in `map_path`. If both exist
/// from an earlier run, it resumes.
///
/// `progress` is called after every read; return `Break` to stop cleanly
/// (the map is saved, and running again resumes).
pub fn image(
    src: &dyn BlockSource,
    dest: &Path,
    map_path: &Path,
    opts: ImageOptions,
    progress: &mut dyn FnMut(ImageProgress) -> ControlFlow<()>,
) -> Result<ImageReport, ImageError> {
    let len = src.len();
    reject_symlink(dest)?;
    reject_symlink(map_path)?;
    reject_symlink(&map_path.with_extension("map.tmp"))?;
    let existing = std::fs::metadata(dest).map(|m| m.len()).ok();
    let map_text = match std::fs::read_to_string(map_path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_err(map_path, e)),
    };
    let fresh = existing.unwrap_or(0) == 0 && map_text.is_none();
    if existing.is_some_and(|l| l > 0) && map_text.is_none() {
        return Err(ImageError::ExistsWithoutMap { path: dest.into(), map: map_path.into() });
    }
    if let Some(l) = existing
        && l > 0
        && l != len
    {
        return Err(ImageError::SizeMismatch { image: l, source_len: len });
    }
    let map = match &map_text {
        Some(t) => SectorMap::parse(t, len)?,
        None => SectorMap::new(len),
    };
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dest)
        .map_err(|e| io_err(dest, e))?;
    file.set_len(len).map_err(|e| io_err(dest, e))?;
    let mut out = Out { file, path: dest, map, map_path, last_save: Instant::now(), fresh, written: 0 };
    out.save()?;

    let sector = u64::from(src.sector_size().max(512));
    let chunk = (opts.chunk.max(sector as usize) as u64) / sector * sector;
    let mut buf = vec![0u8; chunk as usize];

    // 1. Copy.
    out.map.phase = Phase::Copying;
    for r in runs(&out.map, &[BlockState::NonTried]) {
        let mut pos = r.start;
        while pos < r.end {
            // Align to chunk boundaries so a resumed run reads the same chunks.
            let n = (chunk - pos % chunk).min(r.end - pos);
            let b = &mut buf[..n as usize];
            out.map.current_pos = pos;
            match src.read_at(pos, b) {
                Ok(()) => {
                    out.write(pos, b)?;
                    out.map.set(pos..pos + n, BlockState::Finished);
                }
                Err(e) => {
                    classify(e).inspect_err(|_| {
                        let _ = out.save();
                    })?;
                    out.map.set(pos..pos + n, BlockState::NonTrimmed);
                }
            }
            pos += n;
            out.maybe_save()?;
            if progress(out.progress()).is_break() {
                out.save()?;
                return Ok(out.report(true));
            }
        }
    }

    // 2. Scrape, 3. retry: sector by sector.
    let mut passes: Vec<(Phase, Vec<BlockState>)> = Vec::new();
    if opts.scrape {
        passes.push((Phase::Scraping, vec![BlockState::NonTrimmed, BlockState::NonScraped]));
        for _ in 0..opts.retries {
            passes.push((Phase::Retrying, vec![BlockState::BadSector]));
        }
    }
    for (pass_no, (phase, states)) in passes.into_iter().enumerate() {
        out.map.phase = phase;
        out.map.pass = pass_no as u32 + 1;
        for r in runs(&out.map, &states) {
            let mut pos = r.start;
            while pos < r.end {
                let n = (sector - pos % sector).min(r.end - pos);
                let b = &mut buf[..n as usize];
                out.map.current_pos = pos;
                match src.read_at(pos, b) {
                    Ok(()) => {
                        out.write(pos, b)?;
                        out.map.set(pos..pos + n, BlockState::Finished);
                    }
                    Err(e) => {
                        classify(e).inspect_err(|_| {
                            let _ = out.save();
                        })?;
                        out.map.set(pos..pos + n, BlockState::BadSector);
                    }
                }
                pos += n;
                out.maybe_save()?;
                if progress(out.progress()).is_break() {
                    out.save()?;
                    return Ok(out.report(true));
                }
            }
        }
    }

    if opts.scrape {
        out.map.phase = Phase::Finished;
    }
    out.save()?;
    Ok(out.report(false))
}

#[cfg(unix)]
fn write_all_at(file: &File, data: &[u8], off: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(data, off)
}

#[cfg(windows)]
fn write_all_at(file: &File, mut data: &[u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        match file.seek_write(data, off) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                data = &data[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use foundling_block::MemSource;

    #[test]
    fn refuses_symlinks_at_map_and_temp_map_paths() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"untouched")?;
        let src = MemSource::new(vec![0xAB; 4096]);

        let img1 = dir.path().join("one.img");
        let map1 = default_map_path(&img1);
        std::os::unix::fs::symlink(&victim, &map1)?;
        assert!(image(&src, &img1, &map1, ImageOptions::default(), &mut |_| ControlFlow::Continue(())).is_err());
        assert_eq!(std::fs::read(&victim)?, b"untouched");

        let img2 = dir.path().join("two.img");
        let map2 = default_map_path(&img2);
        std::os::unix::fs::symlink(&victim, map2.with_extension("map.tmp"))?;
        assert!(image(&src, &img2, &map2, ImageOptions::default(), &mut |_| ControlFlow::Continue(())).is_err());
        assert_eq!(std::fs::read(&victim)?, b"untouched");
        Ok(())
    }
}
