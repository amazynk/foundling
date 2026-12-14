//! Reading an entry's bytes, with every gap accounted for.

use foundling_block::BlockSource;
use foundling_core::Entry;

/// Random access to bytes, relative to some base (a file, or a TIFF block
/// inside one). Out-of-range requests return `None`.
pub(crate) trait Bytes {
    fn len(&self) -> u64;
    fn bytes(&self, off: u64, len: usize) -> Option<Vec<u8>>;
}

impl Bytes for [u8] {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }
    fn bytes(&self, off: u64, len: usize) -> Option<Vec<u8>> {
        let start = usize::try_from(off).ok()?;
        let end = start.checked_add(len)?;
        self.get(start..end).map(<[u8]>::to_vec)
    }
}

/// Bytes read from a file, plus where the first byte that couldn't be
/// read sits (as an offset into `data`).
#[derive(Debug)]
pub(crate) struct Chunk {
    pub data: Vec<u8>,
    pub first_missing: Option<usize>,
}

/// One file on a volume, seen through its extents.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FileView<'a> {
    volume: &'a dyn BlockSource,
    entry: &'a Entry,
    size: u64,
}

impl<'a> FileView<'a> {
    pub fn new(volume: &'a dyn BlockSource, entry: &'a Entry) -> Option<Self> {
        // Data stored in a form Foundling can't decode (Windows
        // encryption) would preview as garbage.
        if entry.is_dir() || entry.size == 0 || entry.unsupported().is_some() {
            return None;
        }
        Some(Self { volume, entry, size: entry.size })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Read `len` bytes at file offset `off` (clamped to the file size).
    /// Bytes that aren't on the volume (unreadable sectors, extents that
    /// stop short of the valid length) come back as zeros and are reported.
    /// Bytes past the valid data length are legitimately zero.
    pub fn read(&self, off: u64, len: usize) -> Chunk {
        let end = off.saturating_add(len as u64).min(self.size);
        let n = usize::try_from(end.saturating_sub(off)).unwrap_or(0);
        let mut data = vec![0u8; n];
        // Core reads every layout the same way, decompressing NTFS-compressed
        // files as it goes.
        let missing = foundling_core::read_at(self.volume, self.entry, off, &mut data);
        let first_missing = missing.first().map(|m| (m.start - off) as usize);
        Chunk { data, first_missing }
    }
}

impl Bytes for FileView<'_> {
    fn len(&self) -> u64 {
        self.size
    }
    fn bytes(&self, off: u64, len: usize) -> Option<Vec<u8>> {
        if off.checked_add(len as u64)? > self.size {
            return None;
        }
        let c = self.read(off, len);
        // Metadata from unreadable sectors is no metadata.
        c.first_missing.is_none().then_some(c.data)
    }
}
