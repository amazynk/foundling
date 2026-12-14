//! Sector maps: which parts of a device have been read, and how well.
//!
//! The on-disk format is GNU ddrescue's mapfile, so Foundling can resume
//! and inspect ddrescue's work and ddrescue can resume Foundling's:
//!
//! ```text
//! # Mapfile. Created by GNU ddrescue version 1.30
//! # current_pos  current_status  current_pass
//! 0x00120000     ?               1
//! #      pos        size  status
//! 0x00000000  0x00117000  +
//! 0x00117000  0x00000200  -
//! ```

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::ops::Range;

use crate::{BlockSource, ReadError, SharedSource, check_bounds};

/// How far a block has got through the rescue process (ddrescue's states).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockState {
    /// `?`: not read yet.
    NonTried,
    /// `*`: failed during a large read; edges not trimmed yet.
    NonTrimmed,
    /// `/`: trimmed; the middle still needs a sector-by-sector scrape.
    NonScraped,
    /// `-`: individual sector reads failed.
    BadSector,
    /// `+`: read successfully.
    Finished,
}

impl BlockState {
    pub fn as_char(self) -> char {
        match self {
            Self::NonTried => '?',
            Self::NonTrimmed => '*',
            Self::NonScraped => '/',
            Self::BadSector => '-',
            Self::Finished => '+',
        }
    }

    pub fn from_char(c: char) -> Option<Self> {
        Some(match c {
            '?' => Self::NonTried,
            '*' => Self::NonTrimmed,
            '/' => Self::NonScraped,
            '-' => Self::BadSector,
            '+' => Self::Finished,
            _ => return None,
        })
    }
}

/// Which phase the rescue is in: ddrescue's "current_status".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Copying,
    Trimming,
    Scraping,
    Retrying,
    Filling,
    Generating,
    Finished,
}

impl Phase {
    fn as_char(self) -> char {
        match self {
            Self::Copying => '?',
            Self::Trimming => '*',
            Self::Scraping => '/',
            Self::Retrying => '-',
            Self::Filling => 'F',
            Self::Generating => 'G',
            Self::Finished => '+',
        }
    }

    fn from_char(c: char) -> Option<Self> {
        Some(match c {
            '?' => Self::Copying,
            '*' => Self::Trimming,
            '/' => Self::Scraping,
            '-' => Self::Retrying,
            'F' => Self::Filling,
            'G' => Self::Generating,
            '+' => Self::Finished,
            _ => return None,
        })
    }
}

/// A problem parsing a mapfile.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("mapfile line {line}: {message}")]
pub struct MapParseError {
    pub line: usize,
    pub message: String,
}

/// A complete map of a device: each byte is in exactly one state.
///
/// Invariants: runs are contiguous, cover `0..len`, and no two neighbours
/// share a state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectorMap {
    len: u64,
    /// start -> (end, state)
    runs: BTreeMap<u64, (u64, BlockState)>,
    pub current_pos: u64,
    pub phase: Phase,
    pub pass: u32,
}

impl SectorMap {
    /// A fresh map: everything not tried yet.
    pub fn new(len: u64) -> Self {
        let mut runs = BTreeMap::new();
        if len > 0 {
            runs.insert(0, (len, BlockState::NonTried));
        }
        Self { len, runs, current_pos: 0, phase: Phase::Copying, pass: 1 }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The state of the byte at `pos`, or `None` if it's out of range.
    pub fn state_at(&self, pos: u64) -> Option<BlockState> {
        if pos >= self.len {
            return None;
        }
        self.runs.range(..=pos).next_back().map(|(_, &(_, state))| state)
    }

    /// Iterate over `(range, state)` runs that intersect `range`, clipped to it.
    pub fn runs_in(&self, range: Range<u64>) -> impl Iterator<Item = (Range<u64>, BlockState)> + '_ {
        let start_key = self.runs.range(..=range.start).next_back().map_or(range.start, |(&k, _)| k);
        self.runs.range(start_key..range.end.max(start_key)).filter_map(move |(&s, &(e, st))| {
            let lo = s.max(range.start);
            let hi = e.min(range.end);
            (lo < hi).then_some((lo..hi, st))
        })
    }

    /// Iterate over all runs.
    pub fn runs(&self) -> impl Iterator<Item = (Range<u64>, BlockState)> + '_ {
        self.runs.iter().map(|(&s, &(e, st))| (s..e, st))
    }

    /// Total bytes in `state`.
    pub fn bytes_in(&self, state: BlockState) -> u64 {
        self.runs().filter(|(_, s)| *s == state).map(|(r, _)| r.end - r.start).sum()
    }

    /// Mark `range` as `state`, merging with neighbours.
    pub fn set(&mut self, range: Range<u64>, state: BlockState) {
        let start = range.start.min(self.len);
        let end = range.end.min(self.len);
        if start >= end {
            return;
        }
        self.split_at(start);
        self.split_at(end);
        let doomed: Vec<u64> = self.runs.range(start..end).map(|(&k, _)| k).collect();
        for k in doomed {
            self.runs.remove(&k);
        }
        self.runs.insert(start, (end, state));
        self.coalesce_around(start);
    }

    /// Make sure a run boundary exists at `pos`.
    fn split_at(&mut self, pos: u64) {
        if pos == 0 || pos >= self.len {
            return;
        }
        let Some((&s, &(e, st))) = self.runs.range(..=pos).next_back() else {
            return;
        };
        if s < pos && pos < e {
            self.runs.insert(s, (pos, st));
            self.runs.insert(pos, (e, st));
        }
    }

    fn coalesce_around(&mut self, start: u64) {
        // Merge with the next run.
        if let Some(&(end, st)) = self.runs.get(&start)
            && let Some(&(next_end, next_st)) = self.runs.get(&end)
            && next_st == st
        {
            self.runs.remove(&end);
            self.runs.insert(start, (next_end, st));
        }
        // Merge with the previous run.
        if let Some(&(end, st)) = self.runs.get(&start)
            && let Some((&prev_start, &(_, prev_st))) = self.runs.range(..start).next_back()
            && prev_st == st
        {
            self.runs.remove(&start);
            self.runs.insert(prev_start, (end, st));
        }
    }

    /// Parse a ddrescue mapfile.
    ///
    /// `device_len` is the size of the device the map describes. Any part
    /// the mapfile doesn't cover is treated as not tried.
    pub fn parse(text: &str, device_len: u64) -> Result<Self, MapParseError> {
        let mut map = Self::new(device_len);
        let mut saw_status = false;
        for (i, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let err = |message: &str| MapParseError { line: i + 1, message: message.to_string() };
            let fields: Vec<&str> = line.split_whitespace().collect();
            if !saw_status {
                saw_status = true;
                let pos = fields.first().ok_or_else(|| err("missing current_pos"))?;
                map.current_pos = parse_num(pos).ok_or_else(|| err("bad current_pos"))?;
                let status =
                    fields.get(1).and_then(|s| s.chars().next()).ok_or_else(|| err("missing current_status"))?;
                map.phase = Phase::from_char(status).ok_or_else(|| err("bad current_status"))?;
                map.pass = match fields.get(2) {
                    Some(p) => p.parse().map_err(|_| err("bad current_pass"))?,
                    None => 1,
                };
                continue;
            }
            let [pos, size, status] = fields[..] else {
                return Err(err("expected `pos size status`"));
            };
            let pos = parse_num(pos).ok_or_else(|| err("bad pos"))?;
            let size = parse_num(size).ok_or_else(|| err("bad size"))?;
            let state = status.chars().next().and_then(BlockState::from_char).ok_or_else(|| err("bad block status"))?;
            map.set(pos..pos.saturating_add(size), state);
        }
        Ok(map)
    }

    /// Serialize as a ddrescue mapfile.
    pub fn to_mapfile(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# Mapfile. Created by Foundling {}", env!("CARGO_PKG_VERSION"));
        let _ = writeln!(out, "# current_pos  current_status  current_pass");
        let _ = writeln!(out, "0x{:08X}     {}               {}", self.current_pos, self.phase.as_char(), self.pass);
        let _ = writeln!(out, "#      pos        size  status");
        for (r, st) in self.runs() {
            let _ = writeln!(out, "0x{:08X}  0x{:08X}  {}", r.start, r.end - r.start, st.as_char());
        }
        out
    }
}

fn parse_num(s: &str) -> Option<u64> {
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    }
}

/// An image file paired with its sector map.
///
/// Reads of `Finished` regions succeed. Reads touching bad sectors fail with
/// [`ReadError::BadSector`], and regions not imaged yet fail with
/// [`ReadError::NotImaged`]. So a partial image can never pass zeros off as
/// real data.
#[derive(Debug)]
pub struct MappedImage {
    image: SharedSource,
    map: SectorMap,
}

impl MappedImage {
    pub fn new(image: SharedSource, map: SectorMap) -> Self {
        Self { image, map }
    }

    pub fn map(&self) -> &SectorMap {
        &self.map
    }
}

impl BlockSource for MappedImage {
    fn len(&self) -> u64 {
        self.map.len().min(self.image.len())
    }

    fn sector_size(&self) -> u32 {
        self.image.sector_size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len())?;
        let end = offset + buf.len() as u64;
        for (r, st) in self.map.runs_in(offset..end) {
            match st {
                BlockState::Finished => {}
                BlockState::BadSector => return Err(ReadError::BadSector { offset: r.start }),
                _ => return Err(ReadError::NotImaged { offset: r.start }),
            }
        }
        self.image.read_at(offset, buf)
    }

    fn describe(&self) -> String {
        format!("{} (mapped)", self.image.describe())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MemSource, read_tolerant};
    use std::sync::Arc;

    fn runs(m: &SectorMap) -> Vec<(u64, u64, char)> {
        m.runs().map(|(r, s)| (r.start, r.end, s.as_char())).collect()
    }

    #[test]
    fn set_splits_and_coalesces() {
        let mut m = SectorMap::new(1000);
        m.set(100..200, BlockState::Finished);
        m.set(200..300, BlockState::Finished);
        assert_eq!(runs(&m), vec![(0, 100, '?'), (100, 300, '+'), (300, 1000, '?')]);
        m.set(150..160, BlockState::BadSector);
        assert_eq!(runs(&m), vec![(0, 100, '?'), (100, 150, '+'), (150, 160, '-'), (160, 300, '+'), (300, 1000, '?')]);
        m.set(150..160, BlockState::Finished);
        assert_eq!(runs(&m), vec![(0, 100, '?'), (100, 300, '+'), (300, 1000, '?')]);
        m.set(0..1000, BlockState::Finished);
        assert_eq!(runs(&m), vec![(0, 1000, '+')]);
    }

    #[test]
    fn mapfile_round_trip() -> Result<(), MapParseError> {
        let text = "# Mapfile. Created by GNU ddrescue version 1.30\n\
                    # Command line: ddrescue /dev/sdb sdb.img sdb.map\n\
                    # current_pos  current_status  current_pass\n\
                    0x00120000     *               2\n\
                    #      pos        size  status\n\
                    0x00000000  0x00117000  +\n\
                    0x00117000  0x00000200  -\n\
                    0x00117200  0x00008E00  /\n";
        let m = SectorMap::parse(text, 0x00120000)?;
        assert_eq!(m.current_pos, 0x120000);
        assert_eq!(m.phase, Phase::Trimming);
        assert_eq!(m.pass, 2);
        assert_eq!(m.state_at(0x117000), Some(BlockState::BadSector));
        assert_eq!(m.bytes_in(BlockState::Finished), 0x117000);
        let again = SectorMap::parse(&m.to_mapfile(), m.len())?;
        assert_eq!(m, again);
        Ok(())
    }

    #[test]
    fn mapped_image_refuses_unread_regions() {
        let mut m = SectorMap::new(4096);
        m.set(0..2048, BlockState::Finished);
        m.set(2048..2560, BlockState::BadSector);
        let img = MappedImage::new(Arc::new(MemSource::new(vec![9u8; 4096])), m);
        let mut buf = [0u8; 512];
        assert!(img.read_at(0, &mut buf).is_ok());
        assert!(matches!(img.read_at(2048, &mut buf), Err(ReadError::BadSector { offset: 2048 })));
        assert!(matches!(img.read_at(3000, &mut buf), Err(ReadError::NotImaged { offset: 3000 })));
        let mut big = vec![0u8; 4096];
        let rep = read_tolerant(&img, 0, &mut big);
        assert_eq!(rep.missing, vec![2048..4096]);
    }
}
