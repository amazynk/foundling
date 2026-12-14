use std::io::{self, Write};
use std::ops::Range;

use foundling_block::{BlockSource, read_tolerant};

use crate::Entry;

/// What happened while restoring one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub bytes_written: u64,
    /// File-relative byte ranges that couldn't be read and were zero-filled.
    pub unreadable: Vec<Range<u64>>,
}

#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error("entry is a directory")]
    IsDirectory,
    /// The data is stored in a form Foundling can't decode yet. Nothing
    /// was written.
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("writing output failed: {0}")]
    Write(#[from] io::Error),
}

const CHUNK: usize = 1 << 20;

/// Stream `entry`'s data from `volume` into `out`.
///
/// It reads tolerantly: unreadable sectors become zeros and are listed in
/// the report, so one bad sector costs a few hundred bytes rather than the
/// whole file. Bytes past the valid data length are written as zeros, which
/// is what the filesystem itself would return.
pub fn restore_to(volume: &dyn BlockSource, entry: &Entry, out: &mut dyn Write) -> Result<RestoreReport, RestoreError> {
    if entry.is_dir() {
        return Err(RestoreError::IsDirectory);
    }
    if let Some(reason) = entry.unsupported() {
        return Err(RestoreError::Unsupported(reason.to_string()));
    }
    if let Some(unit) = entry.compression_unit() {
        return restore_compressed(volume, entry, unit, out);
    }
    if entry.pieces().is_some() {
        // Read through `read_at`, 1 MiB at a time.
        return restore_compressed(volume, entry, 1 << 20, out);
    }
    if let Some(t) = entry.decmpfs_type() {
        if !crate::decmpfs::is_supported(t) {
            return Err(RestoreError::Unsupported(crate::decmpfs::unsupported_reason(t)));
        }
        // Read through `read_at`, a whole number of 64 KiB blocks at a time.
        return restore_compressed(volume, entry, 16 * crate::decmpfs::BLOCK, out);
    }
    let mut report = RestoreReport::default();
    let size = entry.size;
    let valid = entry.valid_size();
    let mut file_pos = 0u64;
    let mut buf = vec![0u8; CHUNK];

    'extents: for span in entry.spans() {
        let ext = match span {
            crate::Span::Data(e) => e,
            crate::Span::Zeros(n) => {
                // A sparse hole: zeros, with nothing to read.
                let n = n.min(valid.saturating_sub(file_pos));
                buf.fill(0);
                let mut left = n;
                while left > 0 {
                    let k = left.min(CHUNK as u64) as usize;
                    out.write_all(&buf[..k])?;
                    left -= k as u64;
                }
                file_pos += n;
                if file_pos >= valid {
                    break 'extents;
                }
                continue;
            }
        };
        let mut ext_pos = 0u64;
        while ext_pos < ext.len {
            if file_pos >= valid {
                break 'extents;
            }
            let n = (ext.len - ext_pos).min(valid - file_pos).min(CHUNK as u64) as usize;
            let chunk = &mut buf[..n];
            let rep = read_tolerant(volume, ext.offset + ext_pos, chunk);
            if !rep.is_complete() {
                log::debug!(
                    "restore: extent at {}+{}: {} bytes at file offset {file_pos} unreadable, left as zeros",
                    ext.offset,
                    ext.len,
                    rep.missing_bytes()
                );
            }
            for m in rep.missing {
                let rel = m.start - ext.offset - ext_pos;
                report.unreadable.push(file_pos + rel..file_pos + rel + (m.end - m.start));
            }
            out.write_all(chunk)?;
            ext_pos += n as u64;
            file_pos += n as u64;
        }
    }

    // Valid data the extents don't cover (a truncated chain), plus the
    // zeros past the valid length.
    if file_pos < valid {
        log::debug!(
            "restore: the extents hold {file_pos} of {valid} bytes (a chain cut short?); the rest is left as zeros"
        );
        report.unreadable.push(file_pos..valid);
    }
    buf.fill(0);
    while file_pos < size {
        let n = (size - file_pos).min(CHUNK as u64) as usize;
        out.write_all(&buf[..n])?;
        file_pos += n as u64;
    }
    report.bytes_written = file_pos;
    Ok(report)
}

/// [`restore_to`] for compressed data: decoded a whole number of units at
/// a time, the way [`crate::read_at`] reads.
fn restore_compressed(
    volume: &dyn BlockSource,
    entry: &Entry,
    unit: u64,
    out: &mut dyn Write,
) -> Result<RestoreReport, RestoreError> {
    if !crate::read::unit_ok(unit) {
        return Err(RestoreError::Unsupported(
            "compressed in an unusual way Foundling can't read (the compression unit size makes no sense)".into(),
        ));
    }
    let mut report = RestoreReport::default();
    let step = (CHUNK as u64 / unit).max(1) * unit;
    let mut buf = vec![0u8; step as usize];
    let spans = crate::read::positioned(entry);
    let mut pos = 0u64;
    while pos < entry.size {
        let n = (entry.size - pos).min(step) as usize;
        for m in crate::read::read_with(volume, entry, &spans, pos, &mut buf[..n]) {
            match report.unreadable.last_mut() {
                Some(l) if l.end == m.start => l.end = m.end,
                _ => report.unreadable.push(m),
            }
        }
        out.write_all(&buf[..n])?;
        pos += n as u64;
    }
    if !report.unreadable.is_empty() {
        log::debug!(
            "restore: compressed data with {} unreadable ranges ({} bytes of output left as zeros)",
            report.unreadable.len(),
            report.unreadable.iter().map(|r| r.end - r.start).sum::<u64>()
        );
    }
    report.bytes_written = pos;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EntryKind, Evidence, Extent, Listing, NewEntry, Origin, Recoverability};
    use foundling_block::{MemSource, sim::FaultySource};

    fn file(size: u64, extents: Vec<Extent>, evidence: Vec<Evidence>) -> Entry {
        let mut l = Listing::default();
        let id = l.push(NewEntry {
            parent: None,
            name: "f".into(),
            kind: EntryKind::File,
            origin: Origin::Deleted,
            size,
            extents,
            created: None,
            modified: None,
            accessed: None,
            recoverability: Recoverability::Full,
            evidence,
            record_offset: None,
        });
        l.entries.swap_remove(id.0 as usize)
    }

    #[test]
    fn restores_fragmented_file_with_bad_sector() -> Result<(), RestoreError> {
        let data: Vec<u8> = (0..8192u32).map(|i| (i / 512) as u8).collect();
        let vol = FaultySource::new(MemSource::new(data), vec![6144..6656]);
        let e = file(2048, vec![Extent { offset: 1024, len: 1024 }, Extent { offset: 6144, len: 1024 }], vec![]);
        let mut out = Vec::new();
        let rep = restore_to(&vol, &e, &mut out)?;
        assert_eq!(out.len(), 2048);
        assert_eq!(out[0], 2);
        assert_eq!(out[1023], 3);
        assert_eq!(rep.unreadable, vec![1024..1536]);
        assert!(out[1024..1536].iter().all(|&b| b == 0));
        assert_eq!(out[1536], 13);
        Ok(())
    }

    #[test]
    fn sparse_holes_read_as_zeros() -> Result<(), RestoreError> {
        let vol = MemSource::new(vec![0xAB; 4096]);
        let e = file(
            300,
            vec![Extent { offset: 0, len: 100 }, Extent { offset: 1000, len: 100 }],
            vec![Evidence::SparseHole { offset: 100, len: 100 }],
        );
        let mut out = Vec::new();
        let rep = restore_to(&vol, &e, &mut out)?;
        assert_eq!(out.len(), 300);
        assert!(out[..100].iter().all(|&b| b == 0xAB));
        assert!(out[100..200].iter().all(|&b| b == 0));
        assert!(out[200..].iter().all(|&b| b == 0xAB));
        assert!(rep.unreadable.is_empty());
        Ok(())
    }

    #[test]
    fn unsupported_data_is_never_written() {
        let vol = MemSource::new(vec![0xAB; 4096]);
        let reason = "encrypted by Windows (EFS)".to_string();
        let e = file(4096, vec![], vec![Evidence::Unsupported { reason: reason.clone() }]);
        let mut out = Vec::new();
        match restore_to(&vol, &e, &mut out) {
            Err(RestoreError::Unsupported(r)) => assert_eq!(r, reason),
            other => panic!("expected Unsupported, got {other:?}"),
        }
        assert!(out.is_empty());
    }

    #[test]
    fn zero_fills_past_valid_length() -> Result<(), RestoreError> {
        let vol = MemSource::new(vec![0xAB; 4096]);
        let e = file(3000, vec![Extent { offset: 0, len: 4096 }], vec![Evidence::ValidDataLength { valid: 1000 }]);
        let mut out = Vec::new();
        let rep = restore_to(&vol, &e, &mut out)?;
        assert_eq!(out.len(), 3000);
        assert!(out[..1000].iter().all(|&b| b == 0xAB));
        assert!(out[1000..].iter().all(|&b| b == 0));
        assert!(rep.unreadable.is_empty());
        Ok(())
    }
}
