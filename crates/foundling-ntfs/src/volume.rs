use std::ops::{ControlFlow, Range};

use foundling_block::{BlockSource, SharedSource, read_tolerant};

use crate::attr::VolumeInformation;
use crate::boot::{BootCopy, BootError, BootRegion, BootSector, read_boot_region};
use crate::record::{FileRef, Fixups, RecordError, RecordHeader, apply_fixups, ty};
use crate::runlist::Run;
use crate::scan::{Assembled, DataPiece, assemble};

/// Why a volume couldn't be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("no usable NTFS boot sector: {0}")]
    Boot(#[from] BootError),
}

/// Where the map of `$MFT` came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MftSource {
    /// `$MFT`'s own record 0, as it should be.
    Mft,
    /// Record 0 was damaged; its copy in `$MFTMirr` was used.
    Mirror,
    /// Both copies of record 0 were unusable. The MFT is assumed to be one
    /// contiguous run from where the boot sector says it starts, which is
    /// how a freshly formatted volume lays it out.
    Assumed,
}

/// A summary of the volume for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub label: Option<String>,
    pub serial: u64,
    pub size_bytes: u64,
    pub cluster_size: u64,
    pub cluster_count: u64,
    pub record_size: u32,
    pub mft_records: u64,
    /// NTFS version, e.g. `(3, 1)` for every Windows since XP.
    pub version: Option<(u8, u8)>,
    /// The volume wasn't cleanly unmounted (or was hibernated).
    pub dirty: bool,
    pub boot_copy: BootCopy,
    pub mft_source: MftSource,
    pub bitmap_readable: bool,
    /// Bytes that couldn't be read while loading metadata.
    pub unreadable_metadata_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOptions {
    /// Scan every free cluster for MFT records that no longer belong to
    /// `$MFT`. This is how files from before a quick format are found. It
    /// reads the whole free space, so it's the slow part.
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
    ReadingMft { done_records: u64, total_records: u64 },
    OrphanScan { done_clusters: u64, total_clusters: u64 },
}

/// Records `$MFTMirr` keeps a copy of.
pub(crate) const MIRROR_RECORDS: u64 = 4;
/// `$MFT` is loaded in chunks of this many bytes.
pub(crate) const MFT_CHUNK: u64 = 1 << 20;
/// The bitmap is loaded whole; one byte covers 8 clusters, so this allows
/// volumes up to 2^32 clusters (16 TiB at 4 KiB clusters).
const MAX_BITMAP_BYTES: u64 = 512 << 20;

/// Well-known record numbers.
pub(crate) mod rec {
    pub const MFT: u64 = 0;
    pub const VOLUME: u64 = 3;
    pub const ROOT: u64 = 5;
    pub const BITMAP: u64 = 6;
    /// Records below this are reserved for the filesystem itself.
    pub const FIRST_USER: u64 = 16;
}

/// A record-relative byte range and where it lives on the volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Seg {
    pub rec_off: usize,
    pub vol_off: u64,
    pub len: usize,
}

/// A record read from disk with its update sequence applied.
#[derive(Debug, Clone)]
pub(crate) struct LoadedRecord {
    pub number: u64,
    pub buf: Vec<u8>,
    pub fixups: Fixups,
    pub header: RecordHeader,
    /// Where each part of the record is on the volume. A record can span
    /// two runs of a fragmented MFT when clusters are smaller than records.
    pub segs: Vec<Seg>,
    pub from_mirror: bool,
}

impl LoadedRecord {
    /// Apply fixups and parse the header. Bytes listed in `missing` couldn't
    /// be read; the blocks holding them count as torn.
    pub fn parse(number: u64, mut buf: Vec<u8>, segs: Vec<Seg>, missing: &[Range<usize>]) -> Result<Self, RecordError> {
        let mut fixups = apply_fixups(&mut buf)?;
        for m in missing {
            if m.is_empty() {
                continue;
            }
            for block in m.start / crate::record::FIXUP_BLOCK..=(m.end - 1) / crate::record::FIXUP_BLOCK {
                if block == 0 {
                    return Err(RecordError::HeaderTorn);
                }
                if !fixups.torn.contains(&block) {
                    fixups.torn.push(block);
                }
            }
        }
        fixups.torn.sort_unstable();
        let header = RecordHeader::parse(&buf, &fixups)?;
        Ok(Self { number, buf, fixups, header, segs, from_mirror: false })
    }

    /// The volume offset of record byte `pos`.
    pub fn vol_offset(&self, pos: usize) -> Option<u64> {
        self.segs
            .iter()
            .find(|s| (s.rec_off..s.rec_off + s.len).contains(&pos))
            .map(|s| s.vol_off + (pos - s.rec_off) as u64)
    }
}

/// The map from MFT byte positions to volume clusters.
#[derive(Debug, Clone)]
pub(crate) struct MftMap {
    /// Allocated runs in VCN order. Sparse runs are left out.
    pub runs: Vec<Run>,
    pub records: u64,
    pub source: MftSource,
}

/// An opened NTFS volume. `src` must start at the volume's first byte.
#[derive(Debug)]
pub struct NtfsVolume {
    src: SharedSource,
    region: BootRegion,
    pub(crate) mft: MftMap,
    bitmap: Option<Vec<u8>>,
    label: Option<String>,
    version: Option<VolumeInformation>,
    unreadable_metadata_bytes: u64,
}

impl NtfsVolume {
    pub fn open(src: SharedSource) -> Result<Self, OpenError> {
        let region = read_boot_region(&*src, 0)?;
        let mut vol = Self {
            src,
            region,
            mft: MftMap { runs: Vec::new(), records: 0, source: MftSource::Assumed },
            bitmap: None,
            label: None,
            version: None,
            unreadable_metadata_bytes: 0,
        };
        vol.locate_mft();
        vol.load_bitmap();
        vol.load_volume_record();
        Ok(vol)
    }

    pub fn boot(&self) -> &BootSector {
        &self.region.boot
    }

    pub fn source(&self) -> &SharedSource {
        &self.src
    }

    pub fn info(&self) -> VolumeInfo {
        let b = self.boot();
        VolumeInfo {
            label: self.label.clone(),
            serial: b.serial,
            size_bytes: b.volume_bytes(),
            cluster_size: b.cluster_size(),
            cluster_count: b.cluster_count(),
            record_size: b.record_size,
            mft_records: self.mft.records,
            version: self.version.map(|v| (v.major, v.minor)),
            dirty: self.version.is_some_and(|v| v.flags & VolumeInformation::DIRTY != 0),
            boot_copy: self.region.copy,
            mft_source: self.mft.source,
            bitmap_readable: self.bitmap.is_some(),
            unreadable_metadata_bytes: self.unreadable_metadata_bytes,
        }
    }

    /// Whether cluster `lcn` is allocated in `$Bitmap`, or `None` if the
    /// bitmap is unavailable.
    pub fn is_allocated(&self, lcn: u64) -> Option<bool> {
        let bm = self.bitmap.as_ref()?;
        if !self.boot().is_valid_cluster(lcn) {
            return None;
        }
        bm.get((lcn / 8) as usize).map(|b| b & (1 << (lcn % 8)) != 0)
    }

    /// How many clusters in `lcns` are allocated, or `None` without a bitmap.
    pub fn allocated_in(&self, lcns: Range<u64>) -> Option<u64> {
        let bm = self.bitmap.as_ref()?;
        let end = lcns.end.min(self.boot().cluster_count());
        let mut n = 0u64;
        let mut c = lcns.start;
        while c < end {
            if c % 64 == 0 && c + 64 <= end {
                let i = (c / 8) as usize;
                let mut w = [0u8; 8];
                w.copy_from_slice(bm.get(i..i + 8)?);
                n += u64::from(u64::from_le_bytes(w).count_ones());
                c += 64;
            } else {
                n += u64::from(bm.get((c / 8) as usize)? >> (c % 8) & 1);
                c += 1;
            }
        }
        Some(n)
    }

    /// Runs of clusters that `$Bitmap` marks free, as cluster ranges in
    /// ascending order. Without a bitmap every cluster counts as free, so
    /// carving still covers the whole volume.
    ///
    /// This is the search space for carving and the orphan scan. It works
    /// on whole bitmap bytes where it can, so it's fast even on large volumes.
    pub fn free_clusters(&self) -> Vec<Range<u64>> {
        let total = self.boot().cluster_count();
        let Some(bm) = &self.bitmap else {
            return vec![0..total];
        };
        let mut out: Vec<Range<u64>> = Vec::new();
        let mut push = |c: u64, len: u64| match out.last_mut() {
            Some(r) if r.end == c => r.end += len,
            _ => out.push(c..c + len),
        };
        let mut c = 0u64;
        while c < total {
            let byte = bm.get((c / 8) as usize).copied().unwrap_or(0xFF);
            if c % 8 == 0 && byte == 0 && c + 8 <= total {
                push(c, 8);
                c += 8;
            } else if c % 8 == 0 && byte == 0xFF {
                c += 8;
            } else {
                if byte >> (c % 8) & 1 == 0 {
                    push(c, 1);
                }
                c += 1;
            }
        }
        out
    }

    /// Byte ranges of the volume's free clusters (see [`Self::free_clusters`]).
    pub fn free_byte_ranges(&self) -> Vec<Range<u64>> {
        let cs = self.boot().cluster_size();
        self.free_clusters().into_iter().map(|r| r.start * cs..r.end * cs).collect()
    }

    /// Clusters that actually exist in the source. A truncated image (or a
    /// boot sector claiming a huge volume) has fewer than the boot sector
    /// says, and loops over clusters stop here rather than read nothing for
    /// billions of iterations.
    pub fn readable_clusters(&self) -> u64 {
        self.boot().cluster_count().min(self.src.len().div_ceil(self.boot().cluster_size()))
    }

    /// The record size from the boot sector, as a buffer length.
    pub(crate) fn record_size(&self) -> usize {
        self.boot().record_size as usize
    }

    /// Map `len` bytes of the MFT starting at byte `pos` to volume ranges:
    /// `(buffer offset, volume offset or None if unmapped, length)`.
    fn mft_extents(&self, pos: u64, len: usize) -> Vec<(usize, Option<u64>, usize)> {
        let cs = self.boot().cluster_size();
        let mut out = Vec::new();
        let mut done = 0usize;
        while done < len {
            let p = pos + done as u64;
            let vcn = p / cs;
            let i = self.mft.runs.partition_point(|r| r.end_vcn() <= vcn);
            let run = self.mft.runs.get(i).filter(|r| r.vcn <= vcn);
            let (vol, avail) = match run {
                Some(r) => {
                    let lcn = r.lcn.unwrap_or(0) + (vcn - r.vcn);
                    let avail = (r.end_vcn() - vcn) * cs - p % cs;
                    (self.boot().cluster_offset(lcn).map(|o| o + p % cs), avail)
                }
                // A hole in the map: up to the next run (or the end).
                None => {
                    let next = self.mft.runs.get(i).map_or(u64::MAX, |r| r.vcn * cs);
                    (None, next.saturating_sub(p).max(1))
                }
            };
            let n = (len - done).min(avail.min(usize::MAX as u64) as usize);
            out.push((done, vol, n));
            done += n;
        }
        out
    }

    /// Read MFT bytes. Returns the volume segments and the buffer ranges
    /// that couldn't be read (or aren't mapped).
    pub(crate) fn read_mft(&self, pos: u64, buf: &mut [u8]) -> (Vec<Seg>, Vec<Range<usize>>) {
        let mut segs = Vec::new();
        let mut missing = Vec::new();
        for (at, vol, n) in self.mft_extents(pos, buf.len()) {
            let part = &mut buf[at..at + n];
            match vol {
                Some(v) if v.checked_add(n as u64).is_some_and(|e| e <= self.src.len()) => {
                    let rep = read_tolerant(&*self.src, v, part);
                    for m in rep.missing {
                        let s = at + (m.start - v) as usize;
                        missing.push(s..s + (m.end - m.start) as usize);
                    }
                    segs.push(Seg { rec_off: at, vol_off: v, len: n });
                }
                _ => {
                    part.fill(0);
                    missing.push(at..at + n);
                }
            }
        }
        (segs, missing)
    }

    /// Read a record from a contiguous spot on the volume.
    pub(crate) fn read_record_at(&self, vol_off: u64, number: u64) -> Result<LoadedRecord, RecordError> {
        let rs = self.record_size();
        let mut buf = vec![0u8; rs];
        let rep = read_tolerant(&*self.src, vol_off, &mut buf);
        let missing: Vec<Range<usize>> =
            rep.missing.iter().map(|m| (m.start - vol_off) as usize..(m.end - vol_off) as usize).collect();
        LoadedRecord::parse(number, buf, vec![Seg { rec_off: 0, vol_off, len: rs }], &missing)
    }

    /// Record `n` of `$MFT`, falling back to `$MFTMirr` for the first
    /// records when the main copy is damaged or torn.
    pub(crate) fn read_record(&self, n: u64) -> Option<LoadedRecord> {
        if n >= self.mft.records {
            return None;
        }
        let rs = self.record_size();
        let mut buf = vec![0u8; rs];
        let (segs, missing) = self.read_mft(n.checked_mul(rs as u64)?, &mut buf);
        let main = LoadedRecord::parse(n, buf, segs, &missing);
        self.prefer_mirror(n, main).ok()
    }

    /// For records `$MFTMirr` covers, use its copy if the main one is
    /// unusable or torn and the mirror's is better.
    pub(crate) fn prefer_mirror(
        &self,
        n: u64,
        main: Result<LoadedRecord, RecordError>,
    ) -> Result<LoadedRecord, RecordError> {
        if n >= MIRROR_RECORDS || main.as_ref().is_ok_and(|r| r.fixups.is_intact()) {
            return main;
        }
        let rs = self.record_size() as u64;
        let Some(off) = self.boot().cluster_offset(self.boot().mftmirr_lcn) else { return main };
        let Ok(mut mirror) = self.read_record_at(off + n * rs, n) else { return main };
        mirror.from_mirror = true;
        match &main {
            Ok(m) if m.fixups.torn.len() <= mirror.fixups.torn.len() => main,
            _ => Ok(mirror),
        }
    }

    /// Find `$MFT`'s runs from its own record 0, falling back to the mirror
    /// and then to a contiguity assumption.
    fn locate_mft(&mut self) {
        let boot = self.boot().clone();
        let rs = boot.record_size as u64;
        let cs = boot.cluster_size();
        let max_records = self.readable_clusters().saturating_mul(cs) / rs;
        let candidates = [(boot.mft_lcn, MftSource::Mft), (boot.mftmirr_lcn, MftSource::Mirror)];
        for (lcn, source) in candidates {
            let Some(off) = boot.cluster_offset(lcn) else { continue };
            let Ok(rec0) = self.read_record_at(off, rec::MFT) else { continue };
            if !rec0.header.in_use() {
                continue;
            }
            // Record 0 alone is enough to start; its extension records (for a
            // very fragmented MFT) are read through the partial map.
            self.mft = MftMap { runs: Vec::new(), records: 0, source };
            let first = assemble(self, &rec0, &mut |_| None);
            let Some((runs, size)) = mft_runs(&first) else { continue };
            self.mft = MftMap { runs, records: (size / rs).min(max_records), source };
            if first.has_attribute_list {
                // Now that more of the MFT is mapped, read the full list.
                let full = assemble(self, &rec0, &mut |r| self.fetch(r));
                if let Some((runs, size)) = mft_runs(&full) {
                    self.mft = MftMap { runs, records: (size / rs).min(max_records), source };
                }
            }
            if self.mft.records > 0 {
                return;
            }
        }
        self.assume_contiguous_mft(max_records);
    }

    /// Use the boot sector's MFT start and read on while records keep
    /// appearing.
    fn assume_contiguous_mft(&mut self, max_records: u64) {
        let boot = self.boot().clone();
        let rs = boot.record_size as u64;
        let cs = boot.cluster_size();
        let clusters = self.readable_clusters().saturating_sub(boot.mft_lcn).max(1);
        self.mft = MftMap {
            runs: vec![Run { vcn: 0, lcn: Some(boot.mft_lcn), len: clusters }],
            records: 0,
            source: MftSource::Assumed,
        };
        let limit = max_records.min(clusters * cs / rs);
        let per_chunk = (MFT_CHUNK / rs).max(1);
        let mut buf = vec![0u8; (per_chunk * rs) as usize];
        let mut last_seen = None;
        let mut n = 0u64;
        // Stop after this many records in a row without a FILE signature.
        const GAP: u64 = 1024;
        while n < limit && last_seen.map_or(n < GAP, |l: u64| n - l <= GAP) {
            let count = per_chunk.min(limit - n);
            let chunk = &mut buf[..(count * rs) as usize];
            self.read_mft(n * rs, chunk);
            for (i, r) in chunk.chunks_exact(rs as usize).enumerate() {
                if &r[0..4] == crate::record::SIGNATURE {
                    last_seen = Some(n + i as u64);
                }
            }
            n += count;
        }
        self.mft.records = last_seen.map_or(0, |l| l + 1);
    }

    /// Fetch an extension record by reference, checking it's the one meant.
    pub(crate) fn fetch(&self, r: FileRef) -> Option<LoadedRecord> {
        let rec = self.read_record(r.record)?;
        r.matches(rec.header.seq, rec.header.in_use()).then_some(rec)
    }

    fn load_bitmap(&mut self) {
        let Some(rec6) = self.read_record(rec::BITMAP) else { return };
        let a = assemble(self, &rec6, &mut |r| self.fetch(r));
        let bytes = self.boot().cluster_count().div_ceil(8);
        if bytes > MAX_BITMAP_BYTES {
            return;
        }
        let Some(DataPiece::NonResident { header, runs, .. }) = a.data.iter().find(|d| d.start_vcn() == 0) else {
            return;
        };
        if header.data_size < bytes || !runs.is_complete() {
            return;
        }
        let cs = self.boot().cluster_size();
        let mut bm = vec![0u8; bytes as usize];
        let mut complete = true;
        let mut missing = 0u64;
        for r in &runs.runs {
            let start = r.vcn * cs;
            if start >= bytes {
                break;
            }
            let n = (r.len * cs).min(bytes - start) as usize;
            let part = &mut bm[start as usize..start as usize + n];
            match r.lcn.and_then(|l| self.boot().cluster_offset(l)) {
                Some(off) => {
                    let rep = read_tolerant(&*self.src, off, part);
                    complete &= rep.is_complete();
                    missing += rep.missing_bytes();
                }
                None => complete = false,
            }
        }
        // Every byte must be covered by the runs.
        complete &= runs.clusters().saturating_mul(cs) >= bytes;
        // A bitmap with holes would make overwritten clusters look free.
        if complete {
            self.bitmap = Some(bm);
        } else {
            self.unreadable_metadata_bytes += missing;
        }
    }

    fn load_volume_record(&mut self) {
        let Some(r) = self.read_record(rec::VOLUME) else { return };
        let a = assemble(self, &r, &mut |_| None);
        for (t, v) in &a.small_values {
            match *t {
                ty::VOLUME_NAME => {
                    let units: Vec<u16> = v.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
                    let name = String::from_utf16_lossy(&units);
                    self.label = (!name.is_empty()).then_some(name);
                }
                ty::VOLUME_INFORMATION => self.version = VolumeInformation::parse(v),
                _ => {}
            }
        }
    }

    /// Clusters of the MFT itself.
    pub(crate) fn mft_runs(&self) -> &[Run] {
        &self.mft.runs
    }

    /// Scan the volume. See [`crate::scan`] for how.
    pub fn scan(
        &self,
        opts: ScanOptions,
        progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
    ) -> foundling_core::Listing {
        self.scan_detailed(opts, progress).listing
    }
}

/// `$MFT`'s allocated runs and data size, if its unnamed `$DATA` is usable.
fn mft_runs(a: &Assembled) -> Option<(Vec<Run>, u64)> {
    let mut pieces: Vec<&DataPiece> = a.data.iter().filter(|d| matches!(d, DataPiece::NonResident { .. })).collect();
    pieces.sort_by_key(|d| d.start_vcn());
    let DataPiece::NonResident { header, .. } = pieces.first().filter(|d| d.start_vcn() == 0)? else {
        return None;
    };
    let size = header.data_size;
    let mut runs = Vec::new();
    let mut expect = 0u64;
    for p in pieces {
        let DataPiece::NonResident { header, runs: rl, .. } = p else { continue };
        if header.start_vcn != expect {
            break;
        }
        for r in &rl.runs {
            if r.lcn.is_some() {
                runs.push(*r);
            }
            expect = r.end_vcn();
        }
        if !rl.is_complete() {
            break;
        }
    }
    (!runs.is_empty()).then_some((runs, size))
}

/// Quick check: does an NTFS boot sector (main, or its backup at the end
/// of `src`) describe a volume starting at `offset`?
pub fn probe(src: &dyn BlockSource, offset: u64) -> Option<BootRegion> {
    read_boot_region(src, offset).ok()
}
