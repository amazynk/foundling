//! The volume header (sector 2) and its alternate copy (1024 bytes before
//! the end of the volume).

use foundling_block::diag::{Reason, Rejection};
use foundling_block::{BlockSource, read_tolerant};

use crate::{be16, be32, be64};

/// One run of allocation blocks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Extent {
    pub start: u32,
    pub count: u32,
}

/// `HFSPlusForkData`: a fork's size and its first eight extents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ForkData {
    pub logical_size: u64,
    pub total_blocks: u32,
    pub extents: [Extent; 8],
}

impl ForkData {
    /// Parse the 80 bytes at `o`.
    pub fn parse(b: &[u8], o: usize) -> Option<Self> {
        let mut extents = [Extent::default(); 8];
        for (i, e) in extents.iter_mut().enumerate() {
            *e = Extent { start: be32(b, o + 16 + 8 * i)?, count: be32(b, o + 20 + 8 * i)? };
        }
        Some(Self { logical_size: be64(b, o)?, total_blocks: be32(b, o + 12)?, extents })
    }

    /// The extents in use, up to the first empty one.
    pub fn used_extents(&self) -> impl Iterator<Item = Extent> + '_ {
        self.extents.iter().copied().take_while(|e| e.count > 0)
    }

    /// Blocks the eight extents cover.
    pub fn covered_blocks(&self) -> u64 {
        self.used_extents().map(|e| u64::from(e.count)).sum()
    }

    /// Whether the fork's numbers fit together and fit a volume of
    /// `total_blocks` blocks of `block_size` bytes.
    pub fn plausible(&self, block_size: u64, total_blocks: u32) -> bool {
        let fits = self.used_extents().all(|e| u64::from(e.start) + u64::from(e.count) <= u64::from(total_blocks));
        let empty_tail = self.extents.iter().skip_while(|e| e.count > 0).all(|e| e.count == 0 && e.start == 0);
        fits && empty_tail
            && self.total_blocks <= total_blocks
            && self.logical_size <= u64::from(self.total_blocks) * block_size
            && self.covered_blocks() <= u64::from(self.total_blocks)
    }
}

/// Which copy of the volume header is in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderCopy {
    Main,
    Alternate,
}

/// The fields of `HFSPlusVolumeHeader` Foundling uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeHeader {
    /// `H+` (HFS+, version 4) or `HX` (HFSX, case-sensitive, version 5).
    pub hfsx: bool,
    pub attributes: u32,
    pub journal_info_block: u32,
    /// Local time, seconds since 1904 (the only date kept as local time).
    pub create_date: u32,
    pub modify_date: u32,
    pub file_count: u32,
    pub folder_count: u32,
    pub block_size: u32,
    pub total_blocks: u32,
    pub free_blocks: u32,
    pub next_catalog_id: u32,
    pub allocation: ForkData,
    pub extents: ForkData,
    pub catalog: ForkData,
    pub attributes_file: ForkData,
}

/// `kHFSVolumeJournaledBit`.
pub const JOURNALED: u32 = 1 << 13;
/// `kHFSCatalogNodeIDsReusedBit`: catalog ids wrapped around and may be reused.
pub const IDS_REUSED: u32 = 1 << 12;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HeaderError {
    /// Why the main copy was rejected.
    #[error("no HFS+ volume header (neither the main nor the alternate copy); main: {0}")]
    NotFound(Rejection),
}

impl HeaderError {
    /// Why, for the log.
    pub fn rejection(&self) -> Rejection {
        match self {
            Self::NotFound(r) => r.clone(),
        }
    }
}

impl VolumeHeader {
    /// Parse 512 bytes of volume header, checking that its numbers make sense.
    pub fn parse(b: &[u8]) -> Option<Self> {
        Self::check(b).ok()
    }

    /// [`Self::parse`], saying why not.
    pub fn check(b: &[u8]) -> Result<Self, Rejection> {
        let short = || Rejection::new(Reason::Unreadable, "short header");
        let sig = b.get(0..2).ok_or_else(short)?;
        let version = be16(b, 2).ok_or_else(short)?;
        let hfsx = match (sig, version) {
            (b"H+", 4) => false,
            (b"HX", 5) => true,
            (b"H+" | b"HX", v) => return Err(Rejection::new(Reason::Unsupported, format!("header version {v}"))),
            _ => return Err(Rejection::new(Reason::BadMagic, "no H+ or HX signature")),
        };
        let h = Self::fields(b, hfsx).ok_or_else(short)?;
        let bs = u64::from(h.block_size);
        if !h.block_size.is_power_of_two() || !(512..=1 << 20).contains(&h.block_size) {
            return Err(Rejection::new(Reason::BadField, "block size"));
        }
        if h.total_blocks < 4 || h.free_blocks > h.total_blocks {
            return Err(Rejection::new(Reason::BadField, "block counts"));
        }
        if h.catalog.logical_size == 0 || h.catalog.extents[0].count == 0 || h.extents.extents[0].count == 0 {
            return Err(Rejection::new(Reason::BadField, "catalog or extents file empty"));
        }
        if ![&h.allocation, &h.extents, &h.catalog, &h.attributes_file].iter().all(|f| f.plausible(bs, h.total_blocks))
        {
            return Err(Rejection::new(Reason::SizeMismatch, "a special file doesn't fit the volume"));
        }
        Ok(h)
    }

    fn fields(b: &[u8], hfsx: bool) -> Option<Self> {
        Some(Self {
            hfsx,
            attributes: be32(b, 4)?,
            journal_info_block: be32(b, 12)?,
            create_date: be32(b, 16)?,
            modify_date: be32(b, 20)?,
            file_count: be32(b, 32)?,
            folder_count: be32(b, 36)?,
            block_size: be32(b, 40)?,
            total_blocks: be32(b, 44)?,
            free_blocks: be32(b, 48)?,
            next_catalog_id: be32(b, 64)?,
            allocation: ForkData::parse(b, 112)?,
            extents: ForkData::parse(b, 192)?,
            catalog: ForkData::parse(b, 272)?,
            attributes_file: ForkData::parse(b, 352)?,
        })
    }

    pub fn volume_bytes(&self) -> u64 {
        u64::from(self.total_blocks) * u64::from(self.block_size)
    }

    pub fn journaled(&self) -> bool {
        self.attributes & JOURNALED != 0
    }
}

/// A usable volume header and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderRegion {
    pub header: VolumeHeader,
    pub copy: HeaderCopy,
}

fn read_512(src: &dyn BlockSource, at: u64) -> Option<[u8; 512]> {
    let mut b = [0u8; 512];
    read_tolerant(src, at, &mut b).is_complete().then_some(b)
}

/// The main header of a volume starting at `offset`, if it's sound.
pub fn probe(src: &dyn BlockSource, offset: u64) -> Option<VolumeHeader> {
    probe_detailed(src, offset).ok()
}

/// [`probe`], saying why not.
pub fn probe_detailed(src: &dyn BlockSource, offset: u64) -> Result<VolumeHeader, Rejection> {
    let b = offset.checked_add(1024).and_then(|at| read_512(src, at));
    VolumeHeader::check(&b.ok_or_else(|| Rejection::new(Reason::Unreadable, "volume header"))?)
}

/// If the sector at `hit` holds an alternate volume header, where its
/// volume starts (the alternate is 1024 bytes before the volume's end).
pub fn probe_alternate(src: &dyn BlockSource, hit: u64) -> Option<(u64, VolumeHeader)> {
    let h = VolumeHeader::parse(&read_512(src, hit)?)?;
    let start = hit.checked_add(1024)?.checked_sub(h.volume_bytes())?;
    Some((start, h))
}

/// The header of the volume at `offset`: the main copy, or else the
/// alternate one 1024 bytes before the end of `src` or before each of
/// `ends` (possible volume ends, such as a partition's).
pub fn read_header(src: &dyn BlockSource, offset: u64, ends: &[u64]) -> Result<HeaderRegion, HeaderError> {
    let main = match probe_detailed(src, offset) {
        Ok(header) => return Ok(HeaderRegion { header, copy: HeaderCopy::Main }),
        Err(r) => r,
    };
    for end in ends.iter().copied().chain([src.len()]) {
        let Some(at) = end.checked_sub(1024) else { continue };
        if at <= offset {
            continue;
        }
        if let Some((start, header)) = probe_alternate(src, at)
            && start == offset
        {
            log::debug!("HFS+ at {offset}: main volume header rejected ({main}); using the alternate at {at}");
            return Ok(HeaderRegion { header, copy: HeaderCopy::Alternate });
        }
    }
    Err(HeaderError::NotFound(main))
}
