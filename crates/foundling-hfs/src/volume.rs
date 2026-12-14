use std::ops::{ControlFlow, Range};

use std::sync::Arc;

use foundling_block::{BlockSource, SharedSource, read_tolerant};

use crate::btree::{Descriptor, TreeFile, record_offsets};
use crate::header::{Extent, HeaderCopy, HeaderError, HeaderRegion, VolumeHeader, read_header};
use crate::records::{CatalogRecord, ExtentsRecord, Limits, catalog_record, extents_record};
use crate::{be32, be64};

/// Why a volume couldn't be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Header(#[from] HeaderError),
    #[error("the catalog (the HFS+ table of files and folders) can't be read")]
    Catalog,
}

impl OpenError {
    /// Why, for the log.
    pub fn rejection(&self) -> foundling_block::diag::Rejection {
        use foundling_block::diag::{Reason, Rejection};
        match self {
            Self::Header(h) => h.rejection(),
            Self::Catalog => Rejection::new(Reason::Inconsistent, "the catalog can't be read"),
        }
    }
}

/// A summary of the volume for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub label: Option<String>,
    /// HFSX: the case-sensitive variant.
    pub hfsx: bool,
    pub size_bytes: u64,
    pub block_size: u64,
    pub block_count: u64,
    pub journaled: bool,
    pub header_copy: HeaderCopy,
    pub bitmap_readable: bool,
    /// Metadata blocks taken from journal transactions that were never
    /// written home (the drive wasn't ejected): macOS would replay them too.
    pub replayed_journal_blocks: u64,
    /// Bytes of metadata that couldn't be read while opening.
    pub unreadable_metadata_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOptions {
    /// Also search free space for catalog nodes nothing points to any more
    /// (left from an older catalog, for example after the volume was
    /// erased and formatted again). It reads the whole free space.
    pub orphan_scan: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self { orphan_scan: true }
    }
}

/// Progress reports during a scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanProgress {
    /// Catalog nodes (then journal blocks) read so far.
    ReadingCatalog { done: u64, total: u64 },
    /// Free blocks searched for old catalog nodes.
    OrphanScan { done_blocks: u64, total_blocks: u64 },
}

/// The bitmap is loaded whole; one byte covers 8 blocks.
const MAX_BITMAP_BYTES: u64 = 512 << 20;
/// A journal larger than this is damage.
const MAX_JOURNAL: u64 = 2 << 30;

/// Overflow extents of special files.
pub(crate) const CATALOG_FILE_ID: u32 = 4;
pub(crate) const ALLOCATION_FILE_ID: u32 = 6;
pub(crate) const ATTRIBUTES_FILE_ID: u32 = 8;

/// An opened HFS+ or HFSX volume. `src` must start at the volume's first byte.
#[derive(Debug)]
pub struct HfsVolume {
    src: SharedSource,
    /// What metadata is read from: `src` with any replayed journal blocks over it.
    meta: SharedSource,
    pub(crate) overlay: crate::journal::Overlay,
    replayed_blocks: u64,
    pub(crate) region: HeaderRegion,
    pub(crate) catalog: TreeFile,
    pub(crate) extents: Option<TreeFile>,
    pub(crate) attributes: Option<TreeFile>,
    bitmap: Option<Vec<u8>>,
    /// The journal's buffer on the volume, if the journal is in it.
    pub(crate) journal: Option<Range<u64>>,
    label: Option<String>,
    unreadable_metadata_bytes: u64,
}

impl HfsVolume {
    pub fn open(src: SharedSource) -> Result<Self, OpenError> {
        Self::open_with(src, &[])
    }

    /// Open, trying the alternate header 1024 bytes before each of `ends`
    /// (volume-relative) if the main one is damaged.
    pub fn open_with(raw: SharedSource, ends: &[u64]) -> Result<Self, OpenError> {
        let mut region = read_header(&*raw, 0, ends)?;
        // Transactions never written home are replayed (read-only), as
        // macOS does when it mounts the volume.
        let journal = journal_buffer(&*raw, &region.header);
        let overlay = journal.clone().map(|j| crate::journal::pending(&*raw, j)).unwrap_or_default();
        let replayed = overlay.len();
        let src: SharedSource = if overlay.is_empty() {
            raw.clone()
        } else {
            Arc::new(crate::journal::Replayed { inner: raw.clone(), overlay: overlay.clone() })
        };
        if replayed > 0
            && let Ok(r) = read_header(&*src, 0, ends)
        {
            region = r;
        }
        let h = &region.header;
        let bs = u64::from(h.block_size);
        let lim = Limits { block_size: bs, total_blocks: h.total_blocks };
        let extents = TreeFile::open(&*src, bs, &h.extents, &[]);
        let overflow = |file_id: u32| -> Vec<Extent> {
            let Some(t) = &extents else { return Vec::new() };
            let mut recs: Vec<ExtentsRecord> = Vec::new();
            for n in t.leaf_chain(&*src) {
                let Some((node, _)) = t.read_node(&*src, n) else { continue };
                for (r, _) in live_records(&node) {
                    if let Some((e, _)) = extents_record(r, &lim)
                        && e.file_id == file_id
                        && e.fork_type == 0
                    {
                        recs.push(e);
                    }
                }
            }
            recs.sort_by_key(|e| e.start_block);
            recs.iter().flat_map(|e| e.extents.iter().copied().take_while(|x| x.count > 0)).collect()
        };
        let catalog = TreeFile::open(&*src, bs, &h.catalog, &overflow(CATALOG_FILE_ID)).ok_or(OpenError::Catalog)?;
        let attributes = (h.attributes_file.logical_size > 0)
            .then(|| TreeFile::open(&*src, bs, &h.attributes_file, &overflow(ATTRIBUTES_FILE_ID)))
            .flatten();
        let alloc: Vec<Extent> = h.allocation.used_extents().chain(overflow(ALLOCATION_FILE_ID)).collect();
        let mut vol = Self {
            region: region.clone(),
            catalog,
            extents,
            attributes,
            bitmap: None,
            journal,
            label: None,
            unreadable_metadata_bytes: 0,
            src: raw,
            meta: src,
            overlay,
            replayed_blocks: replayed as u64,
        };
        vol.load_bitmap(&alloc);
        vol.load_label(&lim);
        vol.unreadable_metadata_bytes += vol.catalog.unreadable
            + vol.extents.as_ref().map_or(0, |t| t.unreadable)
            + vol.attributes.as_ref().map_or(0, |t| t.unreadable);
        Ok(vol)
    }

    fn load_bitmap(&mut self, alloc: &[Extent]) {
        let h = &self.region.header;
        let bs = u64::from(h.block_size);
        let need = u64::from(h.total_blocks).div_ceil(8);
        if need > MAX_BITMAP_BYTES {
            return;
        }
        let mut bm = Vec::with_capacity(need as usize);
        for e in alloc {
            if bm.len() as u64 >= need {
                break;
            }
            let len = (u64::from(e.count) * bs).min(need - bm.len() as u64) as usize;
            let at = bm.len();
            bm.resize(at + len, 0);
            let rep = read_tolerant(&*self.meta, u64::from(e.start) * bs, &mut bm[at..]);
            if !rep.is_complete() {
                self.unreadable_metadata_bytes += rep.missing_bytes();
                return;
            }
        }
        if bm.len() as u64 == need {
            self.bitmap = Some(bm);
        }
    }

    fn load_label(&mut self, lim: &Limits) {
        // The root folder's record (parent 1) sorts first in the catalog.
        let first = self.catalog.header.first_leaf;
        let Some((node, _)) = self.catalog.read_node(&*self.meta, first) else { return };
        for (r, _) in live_records(&node) {
            if let Some((k, CatalogRecord::Folder(f), _)) = catalog_record(r, lim, false)
                && k.parent == 1
                && f.id == crate::records::ROOT_ID
            {
                self.label = Some(crate::nfc::compose(&String::from_utf16_lossy(&k.name)));
                return;
            }
        }
    }

    pub fn header(&self) -> &VolumeHeader {
        &self.region.header
    }

    pub fn source(&self) -> &SharedSource {
        &self.src
    }

    /// The source metadata is read from (journal replayed).
    pub(crate) fn meta(&self) -> &SharedSource {
        &self.meta
    }

    pub(crate) fn limits(&self) -> Limits {
        Limits { block_size: u64::from(self.region.header.block_size), total_blocks: self.region.header.total_blocks }
    }

    pub fn info(&self) -> VolumeInfo {
        let h = &self.region.header;
        VolumeInfo {
            label: self.label.clone(),
            hfsx: h.hfsx,
            size_bytes: h.volume_bytes(),
            block_size: u64::from(h.block_size),
            block_count: u64::from(h.total_blocks),
            journaled: h.journaled(),
            header_copy: self.region.copy,
            bitmap_readable: self.bitmap.is_some(),
            replayed_journal_blocks: self.replayed_blocks,
            unreadable_metadata_bytes: self.unreadable_metadata_bytes,
        }
    }

    /// Whether block `b` is in use, if the bitmap says.
    pub fn is_allocated(&self, b: u32) -> Option<bool> {
        if b >= self.region.header.total_blocks {
            return None;
        }
        let bm = self.bitmap.as_ref()?;
        Some(bm.get((b / 8) as usize)? & (0x80 >> (b % 8)) != 0)
    }

    /// How many blocks of `blocks` the bitmap shows in use (all of them if
    /// it's unreadable).
    pub(crate) fn allocated_in(&self, blocks: Range<u64>) -> u64 {
        let total = u64::from(self.region.header.total_blocks);
        let Some(bm) = &self.bitmap else { return blocks.end - blocks.start };
        let mut n = 0;
        for b in blocks {
            if b >= total {
                n += 1;
                continue;
            }
            if bm.get((b / 8) as usize).is_some_and(|x| x & (0x80 >> (b % 8)) != 0) {
                n += 1;
            }
        }
        n
    }

    /// Free blocks as merged byte ranges (every block if the bitmap is
    /// unreadable), as far as the source goes: a volume cut short (a
    /// truncated image) claims blocks past its end, which hold nothing.
    pub fn free_byte_ranges(&self) -> Vec<Range<u64>> {
        let h = &self.region.header;
        let bs = u64::from(h.block_size);
        let held = self.source().len();
        let mut out: Vec<Range<u64>> = Vec::new();
        for b in 0..h.total_blocks {
            let off = u64::from(b) * bs;
            if off >= held {
                break;
            }
            if self.is_allocated(b) == Some(true) {
                continue;
            }
            let end = (off + bs).min(held);
            match out.last_mut() {
                Some(r) if r.end == off => r.end = end,
                _ => out.push(off..end),
            }
        }
        out
    }

    /// Find live, deleted and (optionally) orphaned files and folders.
    pub fn scan(
        &self,
        opts: ScanOptions,
        progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
    ) -> foundling_core::Listing {
        crate::scan::scan(self, opts, progress)
    }
}

/// The live records of a node: `(record bytes, node offset)`. Nothing if
/// its offsets don't hold together.
pub(crate) fn live_records(node: &[u8]) -> Vec<(&[u8], usize)> {
    let Some(d) = Descriptor::parse(node) else { return Vec::new() };
    let Some(offs) = record_offsets(node, d.records) else { return Vec::new() };
    offs.windows(2).filter_map(|w| node.get(w[0]..w[1]).map(|r| (r, w[0]))).collect()
}

/// The journal's buffer on the volume, if the journal is in it.
fn journal_buffer(src: &dyn BlockSource, h: &VolumeHeader) -> Option<Range<u64>> {
    if !h.journaled() || h.journal_info_block == 0 || h.journal_info_block >= h.total_blocks {
        return None;
    }
    let bs = u64::from(h.block_size);
    let mut b = [0u8; 52];
    if !read_tolerant(src, u64::from(h.journal_info_block) * bs, &mut b).is_complete() {
        return None;
    }
    let (flags, off, size) = (be32(&b, 0)?, be64(&b, 36)?, be64(&b, 44)?);
    // In this volume (bit 0), not on another device (bit 1).
    if flags & 1 == 0 || flags & 2 != 0 || size == 0 || size > MAX_JOURNAL {
        return None;
    }
    off.checked_add(size).is_some_and(|e| e <= h.volume_bytes()).then_some(off..off + size)
}
