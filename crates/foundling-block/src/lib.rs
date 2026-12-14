//! Block sources: the single abstraction every Foundling reader goes through.
//!
//! Every reader in Foundling sees the data through a [`BlockSource`]: a
//! physical disk, an image file, a partition slice, a RAID assembly or a
//! decryption layer. Two rules apply:
//!
//! 1. **Read-only by construction.** There is no write method. Nothing in
//!    the recovery path can modify the media being recovered.
//! 2. **Every read reports a status.** A read either fills the whole buffer
//!    or fails with a [`ReadError`] saying *why*: a bad sector, a region
//!    that hasn't been imaged yet, out of bounds, or a plain I/O error.
//!    [`read_tolerant`] turns that into best-effort reads that zero-fill
//!    failures and report exactly which byte ranges are missing.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

pub mod diag;
mod file;
pub mod map;
mod mem;
pub mod sim;
mod slice;

pub use file::FileSource;
pub use map::{BlockState, MappedImage, SectorMap};
pub use mem::MemSource;
pub use slice::Slice;

/// Why a read failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ReadError {
    #[error("read of {len} bytes at offset {offset} is outside the source ({size} bytes)")]
    OutOfBounds { offset: u64, len: usize, size: u64 },
    #[error("unreadable sector at offset {offset}")]
    BadSector { offset: u64 },
    #[error("offset {offset} has not been imaged yet")]
    NotImaged { offset: u64 },
    #[error("I/O error at offset {offset}: {source}")]
    Io {
        offset: u64,
        #[source]
        source: std::io::Error,
    },
}

impl ReadError {
    /// The byte offset the error refers to.
    pub fn offset(&self) -> u64 {
        match self {
            Self::OutOfBounds { offset, .. }
            | Self::BadSector { offset }
            | Self::NotImaged { offset }
            | Self::Io { offset, .. } => *offset,
        }
    }

    /// Whether retrying smaller reads might recover part of the data.
    pub fn is_media_error(&self) -> bool {
        !matches!(self, Self::OutOfBounds { .. })
    }
}

/// A read-only, random-access source of bytes.
///
/// Implementations must be safe to share between threads, so scans can
/// run in parallel against one source.
pub trait BlockSource: Send + Sync + fmt::Debug {
    /// Total size in bytes.
    fn len(&self) -> u64;

    /// Whether the source is zero bytes long.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The logical sector size: the smallest unit worth retrying on error.
    fn sector_size(&self) -> u32 {
        512
    }

    /// Fill `buf` completely with bytes starting at `offset`, or fail.
    ///
    /// Never returns a short read: either the whole buffer is valid, or an
    /// error says why it isn't.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError>;

    /// A short human-readable description, e.g. `"/dev/sdb"` or `"card.img"`.
    fn describe(&self) -> String;

    /// How many bytes from `offset` (at most `len`) the source knows read as
    /// zeros without reading them: unallocated blocks of a virtual machine
    /// disk or a sparse disk image. `0` when it doesn't know, which is
    /// always safe. Quick blank checks and carving use it to skip holes.
    fn known_zeros(&self, offset: u64, len: u64) -> u64 {
        let _ = (offset, len);
        0
    }
}

/// A shared, dynamically typed block source.
pub type SharedSource = Arc<dyn BlockSource>;

impl<T: BlockSource + ?Sized> BlockSource for Arc<T> {
    fn len(&self) -> u64 {
        (**self).len()
    }
    fn sector_size(&self) -> u32 {
        (**self).sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        (**self).read_at(offset, buf)
    }
    fn describe(&self) -> String {
        (**self).describe()
    }
    fn known_zeros(&self, offset: u64, len: u64) -> u64 {
        (**self).known_zeros(offset, len)
    }
}

/// Check that `offset..offset+len` lies inside a source of `size` bytes.
pub fn check_bounds(offset: u64, len: usize, size: u64) -> Result<(), ReadError> {
    match offset.checked_add(len as u64) {
        Some(end) if end <= size => Ok(()),
        _ => Err(ReadError::OutOfBounds { offset, len, size }),
    }
}

/// Read `len` bytes at `offset` into a new buffer.
pub fn read_vec(src: &dyn BlockSource, offset: u64, len: usize) -> Result<Vec<u8>, ReadError> {
    let mut buf = vec![0; len];
    src.read_at(offset, &mut buf)?;
    Ok(buf)
}

/// The result of a best-effort read.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Tolerant {
    /// Absolute byte ranges that couldn't be read and were zero-filled.
    pub missing: Vec<Range<u64>>,
}

impl Tolerant {
    /// Whether every byte was read successfully.
    pub fn is_complete(&self) -> bool {
        self.missing.is_empty()
    }

    /// Total number of missing bytes.
    pub fn missing_bytes(&self) -> u64 {
        self.missing.iter().map(|r| r.end - r.start).sum()
    }

    fn push(&mut self, r: Range<u64>) {
        if let Some(last) = self.missing.last_mut()
            && last.end == r.start
        {
            last.end = r.end;
            return;
        }
        self.missing.push(r);
    }
}

/// Read as much of `buf` as possible.
///
/// Tries one large read first. If that fails with a media error, it retries
/// sector by sector and zero-fills each sector that still fails. Bytes past
/// the end of the source are zero-filled and reported as missing.
pub fn read_tolerant(src: &dyn BlockSource, offset: u64, buf: &mut [u8]) -> Tolerant {
    let mut report = Tolerant::default();
    let size = src.len();
    let end = offset.saturating_add(buf.len() as u64);

    // Part of the request that lies beyond the end of the source.
    let in_bounds = if offset >= size { 0 } else { (size.min(end) - offset) as usize };
    buf[in_bounds..].fill(0);

    if in_bounds > 0 {
        match src.read_at(offset, &mut buf[..in_bounds]) {
            Ok(()) => {}
            Err(e) if e.is_media_error() => {
                let tries = read_sector_by_sector(src, offset, &mut buf[..in_bounds], &mut report);
                log::debug!(
                    "read {offset}..{}: failed as a whole ({e}); retried {tries} sectors one by one: {}",
                    offset + in_bounds as u64,
                    if report.is_complete() {
                        "all read after all".to_string()
                    } else {
                        format!(
                            "{} bytes in {} ranges unreadable, zero-filled and skipped",
                            report.missing_bytes(),
                            report.missing.len()
                        )
                    }
                );
            }
            Err(e) => {
                log::debug!("read {offset}..{}: {e}; zero-filled and skipped", offset + in_bounds as u64);
                buf[..in_bounds].fill(0);
                report.push(offset..offset + in_bounds as u64);
            }
        }
    }
    if in_bounds < buf.len() {
        log::trace!(
            "read {offset}..{end}: {} bytes past the end ({size}) zero-filled",
            end - (offset + in_bounds as u64)
        );
        report.push(offset + in_bounds as u64..end);
    }
    report
}

/// Retry `buf` one sector at a time; returns how many reads it took.
fn read_sector_by_sector(src: &dyn BlockSource, offset: u64, buf: &mut [u8], report: &mut Tolerant) -> u64 {
    let sector = u64::from(src.sector_size().max(1));
    let mut pos = 0usize;
    let mut tries = 0;
    while pos < buf.len() {
        tries += 1;
        let abs = offset + pos as u64;
        // Stay sector-aligned so one bad sector doesn't take its neighbours with it.
        let to_boundary = (sector - abs % sector) as usize;
        let n = to_boundary.min(buf.len() - pos);
        let chunk = &mut buf[pos..pos + n];
        if let Err(e) = src.read_at(abs, chunk) {
            log::trace!("read {abs}..{}: sector retry failed: {e}", abs + n as u64);
            chunk.fill(0);
            report.push(abs..abs + n as u64);
        }
        pos += n;
    }
    tries
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::FaultySource;

    #[test]
    fn tolerant_read_isolates_bad_sectors() {
        let data: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8 + 1).collect();
        let src = FaultySource::new(MemSource::new(data.clone()), vec![1024..1536]);
        let mut buf = vec![0xAA; 4096];
        let rep = read_tolerant(&src, 0, &mut buf);
        assert_eq!(rep.missing, vec![1024..1536]);
        assert_eq!(&buf[..1024], &data[..1024]);
        assert!(buf[1024..1536].iter().all(|&b| b == 0));
        assert_eq!(&buf[1536..], &data[1536..]);
    }

    #[test]
    fn tolerant_read_past_end_is_reported() {
        let src = MemSource::new(vec![7; 1000]);
        let mut buf = vec![0xAA; 100];
        let rep = read_tolerant(&src, 950, &mut buf);
        assert_eq!(rep.missing, vec![1000..1050]);
        assert!(buf[..50].iter().all(|&b| b == 7));
        assert!(buf[50..].iter().all(|&b| b == 0));
    }

    #[test]
    fn unaligned_tolerant_read_merges_ranges() {
        let src = FaultySource::new(MemSource::new(vec![1; 4096]), vec![512..1536]);
        let mut buf = vec![0; 2000];
        let rep = read_tolerant(&src, 100, &mut buf);
        assert_eq!(rep.missing, vec![512..1536]);
        assert_eq!(rep.missing_bytes(), 1024);
    }
}
