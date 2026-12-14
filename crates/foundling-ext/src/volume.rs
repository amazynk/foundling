//! Opening a volume: superblock, group descriptors and bitmaps.

use std::ops::{ControlFlow, Range};

use foundling_block::diag::{Reason, Rejection};
use foundling_block::{BlockSource, SharedSource, read_tolerant};
use foundling_core::Listing;

use crate::group::{self, BLOCK_UNINIT, GroupDesc, INODE_UNINIT};
use crate::inode::Inode;
use crate::sb::{self, ExtKind, Found as SbFound, SbCopy, SbError, Superblock, feature};

/// Why a volume couldn't be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("no usable ext2/3/4 superblock: {0}")]
    Superblock(#[from] SbError),
    #[error("the group descriptors are unreadable")]
    GroupDescriptors,
}

/// A summary of the volume for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub kind: ExtKind,
    pub label: Option<String>,
    pub size_bytes: u64,
    pub block_size: u64,
    pub block_count: u64,
    pub inode_count: u32,
    pub sb_copy: SbCopy,
    /// The superblock's own checksum (`None` without `metadata_csum`).
    pub sb_checksum_ok: Option<bool>,
    /// Group descriptors whose checksum didn't match.
    pub bad_group_descriptors: u32,
    pub has_journal: bool,
    /// Uses Linux/Android file-based encryption somewhere.
    pub encryption: bool,
    /// Not cleanly unmounted (or the journal still needs replaying).
    pub dirty: bool,
    /// Bytes of metadata that couldn't be read.
    pub unreadable_metadata_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOptions {
    /// Also read every inode slot (including ones a quick format left
    /// behind) and every free block, for folder blocks and extent blocks
    /// nothing points to any more. It reads the free space, so it's the
    /// slow part.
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
    ReadingInodes { done: u64, total: u64 },
    ReadingFolders { folders: u64 },
    ReadingJournal,
    OrphanScan { done_blocks: u64, total_blocks: u64 },
}

/// What [`probe`] found at an offset.
#[derive(Debug, Clone)]
pub struct Probe {
    pub sb: Superblock,
    pub copy: SbCopy,
    /// The group descriptors the superblock leads to make sense.
    pub groups_ok: bool,
}

/// Is there an ext volume at `offset`? Cheap: the superblock (or a
/// backup) and the first group descriptor.
pub fn probe(src: &dyn BlockSource, offset: u64) -> Option<Probe> {
    probe_detailed(src, offset).ok()
}

/// [`probe`], saying why not.
pub fn probe_detailed(src: &dyn BlockSource, offset: u64) -> Result<Probe, Rejection> {
    let SbFound { sb, copy } = sb::read(src, offset).map_err(|e| e.rejection())?;
    let sb_group = match copy {
        SbCopy::Primary => 0,
        SbCopy::Backup { group } => group,
    };
    let no_table = || Rejection::new(Reason::Inconsistent, "group descriptor table is outside the volume");
    let first = group::table_blocks(&sb, sb_group).first().copied().ok_or_else(no_table)?;
    let mut d = vec![0u8; sb.desc_size() as usize];
    let at = first.checked_mul(sb.block_size()).and_then(|b| offset.checked_add(b)).ok_or_else(no_table)?;
    let groups_ok = at + d.len() as u64 <= src.len() && read_tolerant(src, at, &mut d).is_complete() && {
        let g = GroupDesc::parse(&sb, 0, &d);
        let in_vol = |b: u64| b > 0 && b < sb.blocks_count;
        in_vol(g.block_bitmap) && in_vol(g.inode_bitmap) && in_vol(g.inode_table) && g.checksum_ok != Some(false)
    };
    if !groups_ok {
        log::debug!("ext at {offset}: the first group descriptor doesn't make sense (bad checksum or out of range)");
    }
    Ok(Probe { sb, copy, groups_ok })
}

/// An opened ext2/3/4 volume. `src` must start at the volume's first byte.
#[derive(Debug)]
pub struct ExtVolume {
    src: SharedSource,
    pub(crate) sb: Superblock,
    copy: SbCopy,
    pub(crate) groups: Vec<GroupDesc>,
    /// One bit per cluster, for the whole volume.
    block_bitmap: Vec<u8>,
    block_known: Vec<bool>,
    inode_bitmap: Vec<u8>,
    inode_known: Vec<bool>,
    bad_group_descriptors: u32,
    pub(crate) unreadable_metadata_bytes: std::sync::atomic::AtomicU64,
}

/// The bitmaps are loaded whole: one bit per cluster. This allows 2^35
/// clusters (128 TiB at 4 KiB).
const MAX_BITMAP_BYTES: u64 = 4 << 30;

impl ExtVolume {
    pub fn open(src: SharedSource) -> Result<Self, OpenError> {
        let SbFound { sb, copy } = sb::read(&*src, 0)?;
        let mut vol = Self {
            src,
            sb,
            copy,
            groups: Vec::new(),
            block_bitmap: Vec::new(),
            block_known: Vec::new(),
            inode_bitmap: Vec::new(),
            inode_known: Vec::new(),
            bad_group_descriptors: 0,
            unreadable_metadata_bytes: 0.into(),
        };
        vol.load_groups()?;
        vol.load_bitmaps();
        Ok(vol)
    }

    pub fn source(&self) -> &SharedSource {
        &self.src
    }

    pub fn superblock(&self) -> &Superblock {
        &self.sb
    }

    pub fn info(&self) -> VolumeInfo {
        let sb = &self.sb;
        VolumeInfo {
            kind: sb.kind(),
            label: sb.label.clone(),
            size_bytes: sb.volume_bytes(),
            block_size: sb.block_size(),
            block_count: sb.blocks_count,
            inode_count: sb.inodes_count,
            sb_copy: self.copy,
            sb_checksum_ok: sb.checksum_ok,
            bad_group_descriptors: self.bad_group_descriptors,
            has_journal: sb.has_compat(feature::COMPAT_HAS_JOURNAL),
            encryption: sb.has_incompat(feature::INCOMPAT_ENCRYPT),
            dirty: sb.state & 1 == 0 || sb.has_incompat(feature::INCOMPAT_RECOVER),
            unreadable_metadata_bytes: self.unreadable_metadata_bytes.load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// Scan the volume (see [`crate::ScanResult`] for the details).
    pub fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
        self.scan_detailed(opts, progress).listing
    }

    pub(crate) fn note_unreadable(&self, bytes: u64) {
        self.unreadable_metadata_bytes.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// Read `buf.len()` bytes at volume offset `at`. Unreadable parts are
    /// zeros; returns whether everything was read.
    pub(crate) fn read_into(&self, at: u64, buf: &mut [u8]) -> bool {
        if at.saturating_add(buf.len() as u64) > self.src.len() {
            let avail = self.src.len().saturating_sub(at).min(buf.len() as u64) as usize;
            buf[avail..].fill(0);
            if avail > 0 {
                read_tolerant(&*self.src, at, &mut buf[..avail]);
            }
            return false;
        }
        let t = read_tolerant(&*self.src, at, buf);
        if !t.is_complete() {
            self.note_unreadable(t.missing_bytes());
        }
        t.is_complete()
    }

    /// A whole block, or `None` if any of it is unreadable.
    pub(crate) fn read_block(&self, block: u64) -> Option<Vec<u8>> {
        if block >= self.sb.blocks_count {
            return None;
        }
        let bs = self.sb.block_size();
        let mut b = vec![0u8; bs as usize];
        self.read_into(block * bs, &mut b).then_some(b)
    }

    fn load_groups(&mut self) -> Result<(), OpenError> {
        let sb = &self.sb;
        let bs = sb.block_size();
        let ds = sb.desc_size() as usize;
        let count = sb.group_count();
        let per_block = (bs as usize / ds).max(1);
        let sb_group = match self.copy {
            SbCopy::Primary => 0,
            SbCopy::Backup { group } => group,
        };
        let primary = group::table_blocks(sb, sb_group);
        // Backup tables (groups 1, 3, …) for blocks the first table lost.
        let backups: Vec<Vec<u64>> = (1..count.min(50))
            .filter(|&g| g != sb_group && sb.group_has_super(g))
            .take(3)
            .map(|g| group::table_blocks(sb, g))
            .collect();
        let mut groups = Vec::with_capacity(count as usize);
        let mut readable_any = false;
        for (i, &blk) in primary.iter().enumerate() {
            let tables = std::iter::once(blk).chain(backups.iter().filter_map(|t| t.get(i).copied()));
            let mut chosen: Option<Vec<GroupDesc>> = None;
            for b in tables {
                let Some(data) = self.read_block(b) else { continue };
                let descs: Vec<GroupDesc> = (0..per_block)
                    .map(|k| (i * per_block + k) as u32)
                    .take_while(|&g| u64::from(g) < count)
                    .map(|g| {
                        let o = (g as usize % per_block) * ds;
                        GroupDesc::parse(sb, g, &data[o..o + ds])
                    })
                    .collect();
                let bad = descs.iter().filter(|d| d.checksum_ok == Some(false)).count();
                let better = match &chosen {
                    None => true,
                    Some(c) => bad < c.iter().filter(|d| d.checksum_ok == Some(false)).count(),
                };
                if better {
                    chosen = Some(descs);
                }
                if bad == 0 {
                    break;
                }
            }
            match chosen {
                Some(d) => {
                    readable_any = true;
                    groups.extend(d);
                }
                None => {
                    let start = i * per_block;
                    let n = per_block.min(count as usize - start.min(count as usize));
                    groups.extend(std::iter::repeat_n(GroupDesc::default(), n));
                }
            }
        }
        if !readable_any {
            return Err(OpenError::GroupDescriptors);
        }
        self.bad_group_descriptors = groups.iter().filter(|g| g.checksum_ok == Some(false)).count() as u32;
        self.groups = groups;
        Ok(())
    }

    fn load_bitmaps(&mut self) {
        let sb = self.sb.clone();
        let bs = sb.block_size();
        let cpg = u64::from(sb.clusters_per_group());
        let ipg = u64::from(sb.inodes_per_group);
        let clusters = sb.blocks_count.div_ceil(1 << sb.cluster_shift());
        let flags_ok = GroupDesc::flags_meaningful(&sb);
        if clusters / 8 > MAX_BITMAP_BYTES {
            self.block_known = vec![false; self.groups.len()];
            self.inode_known = vec![false; self.groups.len()];
            return;
        }
        let groups = self.groups.len() as u64;
        self.block_bitmap = vec![0u8; (groups * cpg).div_ceil(8) as usize];
        self.inode_bitmap = vec![0u8; (groups * ipg).div_ceil(8) as usize];
        self.block_known = vec![false; groups as usize];
        self.inode_known = vec![false; groups as usize];
        let in_vol = |b: u64| b > 0 && b < sb.blocks_count;
        for g in 0..groups {
            let d = self.groups[g as usize];
            let bstart = (g * cpg / 8) as usize;
            let blen = (cpg / 8) as usize;
            if flags_ok && d.flags & BLOCK_UNINIT != 0 {
                self.block_known[g as usize] = true; // free, apart from metadata (below)
            } else if in_vol(d.block_bitmap)
                && let Some(b) = self.read_block(d.block_bitmap)
                && bstart + blen <= self.block_bitmap.len()
            {
                self.block_bitmap[bstart..bstart + blen].copy_from_slice(&b[..blen.min(bs as usize)]);
                self.block_known[g as usize] = true;
            }
            let istart = (g * ipg / 8) as usize;
            let ilen = (ipg / 8) as usize;
            if flags_ok && d.flags & INODE_UNINIT != 0 {
                self.inode_known[g as usize] = true;
            } else if in_vol(d.inode_bitmap)
                && let Some(b) = self.read_block(d.inode_bitmap)
                && istart + ilen <= self.inode_bitmap.len()
            {
                self.inode_bitmap[istart..istart + ilen].copy_from_slice(&b[..ilen.min(bs as usize)]);
                self.inode_known[g as usize] = true;
            }
        }
        // Metadata is always in use, whatever an uninitialised bitmap says.
        for r in self.metadata_blocks() {
            for b in r {
                self.set_block(b);
            }
        }
    }

    fn set_block(&mut self, b: u64) {
        let c = b >> self.sb.cluster_shift();
        let rel = c.saturating_sub(u64::from(self.sb.first_data_block) >> self.sb.cluster_shift());
        if let Some(byte) = self.block_bitmap.get_mut((rel / 8) as usize) {
            *byte |= 1 << (rel % 8);
        }
    }

    /// Blocks the file system itself uses: superblocks and descriptor
    /// tables, bitmaps and inode tables.
    pub(crate) fn metadata_blocks(&self) -> Vec<Range<u64>> {
        let sb = &self.sb;
        let mut out = Vec::new();
        let itb = self.inode_table_blocks();
        let gdt = group::table_blocks(sb, 0).len() as u64 + u64::from(sb.reserved_gdt_blocks);
        for (g, d) in self.groups.iter().enumerate() {
            let g = g as u64;
            if sb.group_has_super(g) {
                let first = sb.group_first_block(g);
                out.push(first..first + 1 + gdt);
            }
            for r in [
                d.block_bitmap..d.block_bitmap + 1,
                d.inode_bitmap..d.inode_bitmap + 1,
                d.inode_table..d.inode_table + itb,
            ] {
                if r.start > 0 && r.end <= sb.blocks_count {
                    out.push(r);
                }
            }
        }
        out
    }

    pub(crate) fn inode_table_blocks(&self) -> u64 {
        (u64::from(self.sb.inodes_per_group) * u64::from(self.sb.inode_size)).div_ceil(self.sb.block_size())
    }

    /// Whether `block` is in use according to the block bitmap.
    pub fn block_allocated(&self, block: u64) -> Option<bool> {
        let sb = &self.sb;
        if block >= sb.blocks_count || block < u64::from(sb.first_data_block) {
            return None;
        }
        let rel = (block - u64::from(sb.first_data_block)) >> sb.cluster_shift();
        let g = rel / u64::from(sb.clusters_per_group());
        if !*self.block_known.get(g as usize)? {
            return None;
        }
        let byte = self.block_bitmap.get((rel / 8) as usize)?;
        Some(byte & (1 << (rel % 8)) != 0)
    }

    /// Whether inode `n` is in use according to the inode bitmap.
    pub fn inode_allocated(&self, n: u32) -> Option<bool> {
        if n == 0 || n > self.sb.inodes_count {
            return None;
        }
        let rel = u64::from(n - 1);
        let g = rel / u64::from(self.sb.inodes_per_group);
        if !*self.inode_known.get(g as usize)? {
            return None;
        }
        let byte = self.inode_bitmap.get((rel / 8) as usize)?;
        Some(byte & (1 << (rel % 8)) != 0)
    }

    /// The volume offset of inode `n`.
    pub(crate) fn inode_offset(&self, n: u32) -> Option<u64> {
        if n == 0 || n > self.sb.inodes_count {
            return None;
        }
        let rel = u64::from(n - 1);
        let ipg = u64::from(self.sb.inodes_per_group);
        let d = self.groups.get((rel / ipg) as usize)?;
        if d.inode_table == 0 || d.inode_table + self.inode_table_blocks() > self.sb.blocks_count {
            return None;
        }
        Some(d.inode_table * self.sb.block_size() + (rel % ipg) * u64::from(self.sb.inode_size))
    }

    /// Read inode `n` as it is on disk now.
    pub(crate) fn read_inode(&self, n: u32) -> Option<(Inode, u64)> {
        let at = self.inode_offset(n)?;
        let mut raw = vec![0u8; usize::from(self.sb.inode_size)];
        if !self.read_into(at, &mut raw) {
            return None;
        }
        Inode::parse(&self.sb, n, &raw).map(|i| (i, at))
    }

    /// If `block` lies in an inode table, the number of the first inode it holds.
    pub(crate) fn first_inode_in(&self, block: u64) -> Option<u32> {
        let itb = self.inode_table_blocks();
        let per_block = self.sb.block_size() / u64::from(self.sb.inode_size);
        for (g, d) in self.groups.iter().enumerate() {
            if d.inode_table != 0 && (d.inode_table..d.inode_table + itb).contains(&block) {
                let n = g as u64 * u64::from(self.sb.inodes_per_group) + (block - d.inode_table) * per_block + 1;
                return u32::try_from(n).ok();
            }
        }
        None
    }

    /// Free space as merged byte ranges: what carving searches. Only what
    /// the source holds: a volume cut short (a truncated image) claims
    /// blocks past its end, which hold nothing to find.
    pub fn free_byte_ranges(&self) -> Vec<Range<u64>> {
        let bs = self.sb.block_size();
        let cs = self.sb.cluster_size();
        let shift = self.sb.cluster_shift();
        let mut out: Vec<Range<u64>> = Vec::new();
        let first = u64::from(self.sb.first_data_block);
        let held = self.sb.volume_bytes().min(self.src.len());
        let mut b = first;
        while b < self.sb.blocks_count && b * bs < held {
            if self.block_allocated(b) != Some(true) {
                let start = b * bs;
                let end = (start + cs).min(held);
                match out.last_mut() {
                    Some(r) if r.end == start => r.end = end,
                    _ => out.push(start..end),
                }
            }
            b += 1 << shift;
        }
        out
    }
}
