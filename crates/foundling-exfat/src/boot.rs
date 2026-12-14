//! The exFAT boot region: the boot sector plus its checksum, and the backup copy.

use foundling_block::diag::{Reason, Rejection};
use foundling_block::{BlockSource, ReadError, read_vec};

use crate::{u16le, u32le, u64le};

/// The parsed main (or backup) boot sector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootSector {
    /// Start of the volume in sectors, as recorded (informational only).
    pub partition_offset: u64,
    /// Volume length in sectors.
    pub volume_length: u64,
    pub fat_offset: u32,
    pub fat_length: u32,
    pub cluster_heap_offset: u32,
    pub cluster_count: u32,
    pub first_cluster_of_root: u32,
    pub volume_serial: u32,
    pub revision: u16,
    pub volume_flags: u16,
    pub bytes_per_sector_shift: u8,
    pub sectors_per_cluster_shift: u8,
    pub number_of_fats: u8,
    pub percent_in_use: u8,
}

/// Why a sector isn't a usable exFAT boot sector.
#[derive(Debug, thiserror::Error)]
pub enum BootError {
    #[error("not an exFAT boot sector")]
    NotExfat,
    #[error("implausible boot sector field: {0}")]
    BadField(&'static str),
    #[error("boot region checksum mismatch")]
    Checksum,
    #[error(transparent)]
    Read(#[from] ReadError),
}

impl BootError {
    /// Why, for the log.
    pub fn rejection(&self) -> Rejection {
        match self {
            Self::NotExfat => Rejection::new(Reason::BadMagic, "no \"EXFAT\" name"),
            Self::BadField("boot signature") => Rejection::new(Reason::BadMagic, "no 55 AA signature"),
            Self::BadField("sector size mismatch") => {
                Rejection::new(Reason::SizeMismatch, "boot region sector size differs from the boot sector's")
            }
            Self::BadField(f) => Rejection::new(Reason::BadField, *f),
            Self::Checksum => Rejection::new(Reason::BadChecksum, "boot region"),
            Self::Read(e) => e.into(),
        }
    }
}

pub const FS_NAME: &[u8; 8] = b"EXFAT   ";

impl BootSector {
    /// Parse and sanity-check a boot sector. `s` must be at least 512 bytes.
    pub fn parse(s: &[u8]) -> Result<Self, BootError> {
        if s.len() < 512 || &s[3..11] != FS_NAME {
            return Err(BootError::NotExfat);
        }
        if s[510] != 0x55 || s[511] != 0xAA {
            return Err(BootError::BadField("boot signature"));
        }
        if s[11..64].iter().any(|&b| b != 0) {
            return Err(BootError::BadField("MustBeZero region"));
        }
        let b = Self {
            partition_offset: u64le(s, 64),
            volume_length: u64le(s, 72),
            fat_offset: u32le(s, 80),
            fat_length: u32le(s, 84),
            cluster_heap_offset: u32le(s, 88),
            cluster_count: u32le(s, 92),
            first_cluster_of_root: u32le(s, 96),
            volume_serial: u32le(s, 100),
            revision: u16le(s, 104),
            volume_flags: u16le(s, 106),
            bytes_per_sector_shift: s[108],
            sectors_per_cluster_shift: s[109],
            number_of_fats: s[110],
            percent_in_use: s[112],
        };
        b.validate()?;
        Ok(b)
    }

    fn validate(&self) -> Result<(), BootError> {
        use BootError::BadField;
        if !(9..=12).contains(&self.bytes_per_sector_shift) {
            return Err(BadField("BytesPerSectorShift"));
        }
        if u32::from(self.sectors_per_cluster_shift) > 25 - u32::from(self.bytes_per_sector_shift) {
            return Err(BadField("SectorsPerClusterShift"));
        }
        if !(1..=2).contains(&self.number_of_fats) {
            return Err(BadField("NumberOfFats"));
        }
        if self.fat_offset < 24 {
            return Err(BadField("FatOffset"));
        }
        let fats_end = u64::from(self.fat_offset) + u64::from(self.fat_length) * u64::from(self.number_of_fats);
        if u64::from(self.cluster_heap_offset) < fats_end {
            return Err(BadField("ClusterHeapOffset"));
        }
        if self.cluster_count == 0 || self.cluster_count > 0xFFFF_FFF5 {
            return Err(BadField("ClusterCount"));
        }
        // The FAT must have room for every cluster (plus the two reserved entries).
        let fat_bytes = u64::from(self.fat_length) << self.bytes_per_sector_shift;
        if fat_bytes < (u64::from(self.cluster_count) + 2) * 4 {
            return Err(BadField("FatLength"));
        }
        if !self.is_valid_cluster(self.first_cluster_of_root) {
            return Err(BadField("FirstClusterOfRootDirectory"));
        }
        let heap_end =
            u64::from(self.cluster_heap_offset) + (u64::from(self.cluster_count) << self.sectors_per_cluster_shift);
        if heap_end > self.volume_length {
            return Err(BadField("VolumeLength"));
        }
        Ok(())
    }

    pub fn bytes_per_sector(&self) -> u64 {
        1 << self.bytes_per_sector_shift
    }

    pub fn cluster_size(&self) -> u64 {
        1 << (self.bytes_per_sector_shift + self.sectors_per_cluster_shift)
    }

    pub fn volume_bytes(&self) -> u64 {
        self.volume_length << self.bytes_per_sector_shift
    }

    pub fn fat_byte_offset(&self) -> u64 {
        u64::from(self.fat_offset) << self.bytes_per_sector_shift
    }

    pub fn heap_byte_offset(&self) -> u64 {
        u64::from(self.cluster_heap_offset) << self.bytes_per_sector_shift
    }

    /// Clusters are numbered from 2.
    pub fn is_valid_cluster(&self, c: u32) -> bool {
        c >= 2 && u64::from(c) < u64::from(self.cluster_count) + 2
    }

    /// Byte offset of cluster `c` within the volume.
    pub fn cluster_offset(&self, c: u32) -> Option<u64> {
        self.is_valid_cluster(c).then(|| self.heap_byte_offset() + u64::from(c - 2) * self.cluster_size())
    }

    /// The cluster containing volume byte `offset`, if it lies in the heap.
    pub fn cluster_at(&self, offset: u64) -> Option<u32> {
        let rel = offset.checked_sub(self.heap_byte_offset())?;
        let c = rel / self.cluster_size() + 2;
        u32::try_from(c).ok().filter(|&c| self.is_valid_cluster(c))
    }

    /// The highest valid cluster number.
    pub fn last_cluster(&self) -> u32 {
        self.cluster_count + 1
    }
}

/// The boot region checksum over sectors 0–10.
///
/// VolumeFlags (bytes 106–107) and PercentInUse (byte 112) are skipped so
/// they can change without rewriting the checksum.
pub fn boot_checksum(region: &[u8]) -> u32 {
    let mut sum = 0u32;
    for (i, &b) in region.iter().enumerate() {
        if matches!(i, 106 | 107 | 112) {
            continue;
        }
        sum = sum.rotate_right(1).wrapping_add(u32::from(b));
    }
    sum
}

/// Whether the FAT at the place `boot` says it starts (relative to a
/// volume starting at `offset`) begins with the media entries
/// `F8 FF FF FF  FF FF FF FF`.
///
/// This tells a real volume start apart from a backup boot region that
/// merely *looks* like the start of a volume 12 sectors in.
pub fn has_fat_signature(src: &dyn BlockSource, offset: u64, boot: &BootSector) -> bool {
    read_vec(src, offset + boot.fat_byte_offset(), 8)
        .is_ok_and(|b| b == [0xF8, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF])
}

/// Which copy of the boot region was used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootCopy {
    Main,
    Backup,
}

/// A boot sector plus the result of checking its region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootRegion {
    pub boot: BootSector,
    pub copy: BootCopy,
    pub checksum_ok: bool,
}

/// Check a 12-sector boot region: parse sector 0, then verify sector 11's checksum.
fn check_region(region: &[u8], bps: usize) -> Result<(BootSector, bool), BootError> {
    let boot = BootSector::parse(&region[..512])?;
    if boot.bytes_per_sector() as usize != bps {
        return Err(BootError::BadField("sector size mismatch"));
    }
    let sum = boot_checksum(&region[..11 * bps]);
    let ok = region[11 * bps..12 * bps].as_chunks::<4>().0.iter().all(|c| u32le(c, 0) == sum);
    Ok((boot, ok))
}

/// Read the boot region of a volume that starts at `offset` in `src`.
///
/// Preference order: main region with a valid checksum; backup region with
/// a valid checksum; main region that parses but fails its checksum; backup
/// region that parses but fails its checksum.
pub fn read_boot_region(src: &dyn BlockSource, offset: u64) -> Result<BootRegion, BootError> {
    let first = read_vec(src, offset, 512)?;
    let mut candidates: Vec<BootRegion> = Vec::new();
    // The main region's fault is the one worth reporting.
    let mut main_err: Option<BootError> = None;

    // If the main boot sector parses, it tells us the sector size. If it's
    // destroyed, try each possible sector size for the backup.
    let sizes: Vec<usize> = match BootSector::parse(&first) {
        Ok(b) => vec![b.bytes_per_sector() as usize],
        Err(_) => vec![512, 4096, 1024, 2048],
    };

    for bps in sizes {
        for copy in [BootCopy::Main, BootCopy::Backup] {
            let start = offset + if copy == BootCopy::Main { 0 } else { 12 * bps as u64 };
            let checked = read_vec(src, start, 12 * bps).map_err(BootError::from).and_then(|r| check_region(&r, bps));
            match checked {
                Ok((boot, checksum_ok)) => {
                    if !checksum_ok {
                        log::debug!("exFAT at {offset}: {copy:?} boot region: checksum failed");
                    }
                    candidates.push(BootRegion { boot, copy, checksum_ok })
                }
                Err(e) => {
                    log::trace!("exFAT at {offset}: {copy:?} boot region ({bps}-byte sectors): {}", e.rejection());
                    if main_err.is_none() {
                        main_err = Some(e);
                    }
                }
            }
        }
        if !candidates.is_empty() {
            break;
        }
    }

    candidates.sort_by_key(|c| (!c.checksum_ok, c.copy == BootCopy::Backup));
    candidates.into_iter().next().ok_or(main_err.unwrap_or(BootError::NotExfat))
}
