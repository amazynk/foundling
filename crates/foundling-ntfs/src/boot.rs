//! The NTFS boot sector and its backup in the last sector of the volume.
//!
//! NTFS has no checksum over its boot sector. What tells a usable copy from
//! a damaged one is whether its fields are plausible *and* whether the MFT
//! it points to really starts with a `FILE` record.

use foundling_block::diag::{Reason, Rejection};
use foundling_block::{BlockSource, read_vec};

use crate::{le16, le64};

pub const OEM_ID: &[u8; 8] = b"NTFS    ";

/// The parsed boot sector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootSector {
    pub bytes_per_sector: u32,
    pub sectors_per_cluster: u32,
    /// Sectors in the volume, not counting the backup boot sector that
    /// follows it.
    pub total_sectors: u64,
    /// First cluster of `$MFT`.
    pub mft_lcn: u64,
    /// First cluster of `$MFTMirr`.
    pub mftmirr_lcn: u64,
    /// Bytes per MFT record (usually 1024, 4096 on 4K-native drives).
    pub record_size: u32,
    /// Bytes per directory index block.
    pub index_block_size: u32,
    pub serial: u64,
}

/// Why a sector isn't a usable NTFS boot sector.
#[derive(Debug, thiserror::Error)]
pub enum BootError {
    #[error("not an NTFS boot sector")]
    NotNtfs,
    #[error("implausible boot sector field: {0}")]
    BadField(&'static str),
    #[error(transparent)]
    Read(#[from] foundling_block::ReadError),
}

impl BootError {
    /// Why, for the log.
    pub fn rejection(&self) -> Rejection {
        match self {
            Self::NotNtfs => Rejection::new(Reason::BadMagic, "no \"NTFS\" name"),
            Self::BadField("boot signature") => Rejection::new(Reason::BadMagic, "no 55 AA signature"),
            Self::BadField(f) => Rejection::new(Reason::BadField, *f),
            Self::Read(e) => e.into(),
        }
    }
}

/// Decode the "clusters per record" encoding: a positive value counts
/// clusters, a negative one `n` means `2^-n` bytes.
fn clusters_or_shift(raw: u8, cluster_size: u64) -> Option<u64> {
    let v = raw as i8;
    if v > 0 {
        u64::from(v as u8).checked_mul(cluster_size)
    } else {
        let shift = u32::from(v.unsigned_abs());
        (shift < 32).then(|| 1u64 << shift)
    }
}

impl BootSector {
    /// Parse and sanity-check a boot sector. `s` must be at least 512 bytes.
    pub fn parse(s: &[u8]) -> Result<Self, BootError> {
        if s.len() < 512 || &s[3..11] != OEM_ID {
            return Err(BootError::NotNtfs);
        }
        use BootError::BadField;
        if s[510] != 0x55 || s[511] != 0xAA {
            return Err(BadField("boot signature"));
        }
        let bps = u32::from(le16(s, 0x0B).unwrap_or(0));
        if !bps.is_power_of_two() || !(256..=4096).contains(&bps) {
            return Err(BadField("bytes per sector"));
        }
        // 0x01..=0x80 count sectors directly. Larger cluster sizes (Windows
        // 10 allows up to 2 MiB) are stored as a negative power of two.
        let raw_spc = s[0x0D];
        let spc = match raw_spc {
            1..=0x80 => u32::from(raw_spc),
            0xF4..=0xFF => 1u32 << (256 - u32::from(raw_spc)),
            _ => return Err(BadField("sectors per cluster")),
        };
        if !spc.is_power_of_two() {
            return Err(BadField("sectors per cluster"));
        }
        let cluster_size = u64::from(bps) * u64::from(spc);
        if cluster_size > 2 << 20 {
            return Err(BadField("cluster size"));
        }
        // FAT-only fields must be zero on NTFS; this also rules out FAT
        // volumes that happen to carry an "NTFS" OEM string.
        if le16(s, 0x0E) != Some(0) || s[0x10] != 0 || le16(s, 0x11) != Some(0) || le16(s, 0x13) != Some(0) {
            return Err(BadField("FAT fields not zero"));
        }
        let total_sectors = le64(s, 0x28).unwrap_or(0);
        // Bounding the volume to 2^62 bytes keeps every later byte offset
        // (cluster times cluster size) far from overflowing.
        if total_sectors.checked_mul(u64::from(bps)).is_none_or(|b| b > 1 << 62) {
            return Err(BadField("total sectors"));
        }
        let cluster_count = total_sectors / u64::from(spc);
        if cluster_count < 16 {
            return Err(BadField("total sectors"));
        }
        let mft_lcn = le64(s, 0x30).unwrap_or(0);
        let mftmirr_lcn = le64(s, 0x38).unwrap_or(0);
        if mft_lcn >= cluster_count {
            return Err(BadField("MFT cluster"));
        }
        if mftmirr_lcn >= cluster_count {
            return Err(BadField("MFT mirror cluster"));
        }
        let record_size = clusters_or_shift(s[0x40], cluster_size).ok_or(BadField("record size"))?;
        if !record_size.is_power_of_two() || !(512..=65536).contains(&record_size) {
            return Err(BadField("record size"));
        }
        let index_block_size = clusters_or_shift(s[0x44], cluster_size).unwrap_or(4096);
        Ok(Self {
            bytes_per_sector: bps,
            sectors_per_cluster: spc,
            total_sectors,
            mft_lcn,
            mftmirr_lcn,
            record_size: record_size as u32,
            index_block_size: index_block_size.min(u64::from(u32::MAX)) as u32,
            serial: le64(s, 0x48).unwrap_or(0),
        })
    }

    pub fn cluster_size(&self) -> u64 {
        u64::from(self.bytes_per_sector) * u64::from(self.sectors_per_cluster)
    }

    /// Clusters in the volume. They're numbered from 0 (the boot sector's).
    pub fn cluster_count(&self) -> u64 {
        self.total_sectors / u64::from(self.sectors_per_cluster)
    }

    /// The highest valid cluster number.
    pub fn last_cluster(&self) -> u64 {
        self.cluster_count() - 1
    }

    pub fn is_valid_cluster(&self, lcn: u64) -> bool {
        lcn < self.cluster_count()
    }

    /// Bytes covered by the volume's sectors, excluding the backup boot sector.
    pub fn volume_bytes(&self) -> u64 {
        self.total_sectors.saturating_mul(u64::from(self.bytes_per_sector))
    }

    /// Bytes the volume occupies on disk, *including* the backup boot sector
    /// after its last sector. This is the length to give a partition slice.
    pub fn partition_bytes(&self) -> u64 {
        self.volume_bytes().saturating_add(u64::from(self.bytes_per_sector))
    }

    /// Byte offset of the backup boot sector, relative to the volume start.
    pub fn backup_offset(&self) -> u64 {
        self.volume_bytes()
    }

    /// Byte offset of cluster `lcn` within the volume.
    pub fn cluster_offset(&self, lcn: u64) -> Option<u64> {
        self.is_valid_cluster(lcn).then(|| lcn * self.cluster_size())
    }

    /// The cluster containing volume byte `offset`.
    pub fn cluster_at(&self, offset: u64) -> Option<u64> {
        let c = offset / self.cluster_size();
        self.is_valid_cluster(c).then_some(c)
    }
}

/// Which copy of the boot sector was used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootCopy {
    Main,
    /// The copy in the last sector of the volume.
    Backup,
}

/// A boot sector, which copy it came from, and whether the `$MFT` it points
/// to begins with a `FILE` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootRegion {
    pub boot: BootSector,
    pub copy: BootCopy,
    pub mft_found: bool,
}

/// Whether the first record of `$MFT` (or, failing that, `$MFTMirr`) starts
/// with `FILE`, for a volume starting at `offset`.
///
/// This tells a real volume start apart from a stray sector that merely
/// looks like a boot sector.
pub fn has_mft_signature(src: &dyn BlockSource, offset: u64, boot: &BootSector) -> bool {
    [boot.mft_lcn, boot.mftmirr_lcn].iter().any(|&lcn| {
        let Some(at) = boot.cluster_offset(lcn).and_then(|o| o.checked_add(offset)) else {
            return false;
        };
        read_vec(src, at, 4).is_ok_and(|b| b == b"FILE")
    })
}

/// Where the volume starts if `boot` was read from a backup boot sector
/// found at `hit`. Use it on boot-sector search hits.
pub fn volume_start_for_backup(hit: u64, boot: &BootSector) -> Option<u64> {
    hit.checked_sub(boot.backup_offset())
}

/// If the sector at `hit` is an NTFS boot sector read as a *backup* (the
/// copy in a volume's last sector), where that volume starts and its boot
/// region. The volume's `$MFT` must be found, which rules out a main boot
/// sector misread as a backup.
pub fn probe_backup(src: &dyn BlockSource, hit: u64) -> Option<(u64, BootRegion)> {
    let sector = read_vec(src, hit, 512).ok()?;
    let boot = BootSector::parse(&sector).ok()?;
    let start = volume_start_for_backup(hit, &boot)?;
    let region = read_boot_region_with(src, start, &[hit]).ok()?;
    region.mft_found.then_some((start, region))
}

/// Read the boot sector of a volume that starts at `offset` in `src`.
///
/// The backup is looked for where the main sector says it is, and, if the
/// main sector is destroyed, in the last sector of `src` (which is where it
/// is when `src` is exactly the partition). A backup is only accepted if
/// it describes a volume starting at `offset`.
///
/// Preference order: a copy whose MFT is found beats one whose MFT isn't;
/// then the main copy beats the backup.
pub fn read_boot_region(src: &dyn BlockSource, offset: u64) -> Result<BootRegion, BootError> {
    read_boot_region_with(src, offset, &[])
}

/// [`read_boot_region`], also trying a backup boot sector at each of
/// `backup_hints` (absolute offsets in `src`). Use it when the volume's end
/// is known some other way: a partition table entry, or a search hit.
pub fn read_boot_region_with(
    src: &dyn BlockSource,
    offset: u64,
    backup_hints: &[u64],
) -> Result<BootRegion, BootError> {
    let mut candidates: Vec<BootRegion> = Vec::new();
    // The main sector's fault is the one worth reporting.
    let mut main_err = BootError::NotNtfs;

    let mut backup_spots: Vec<u64> = Vec::new();
    match read_vec(src, offset, 512).map_err(BootError::from).and_then(|s| BootSector::parse(&s)) {
        Ok(boot) => {
            if let Some(at) = offset.checked_add(boot.backup_offset()) {
                backup_spots.push(at);
            }
            let mft_found = has_mft_signature(src, offset, &boot);
            if !mft_found {
                log::debug!("NTFS at {offset}: no MFT record where the main boot sector says");
            }
            candidates.push(BootRegion { boot, copy: BootCopy::Main, mft_found });
        }
        Err(e) => main_err = e,
    }
    let ends = [512u64, 4096, 1024, 2048].map(|bps| src.len().checked_sub(bps));
    for at in backup_hints.iter().copied().chain(ends.into_iter().flatten()) {
        if at > offset && !backup_spots.contains(&at) {
            backup_spots.push(at);
        }
    }

    for at in backup_spots {
        let sector = match read_vec(src, at, 512) {
            Ok(s) => s,
            Err(e) => {
                log::trace!("NTFS at {offset}: backup boot sector at {at} unreadable: {e}");
                continue;
            }
        };
        match BootSector::parse(&sector) {
            Ok(boot) if volume_start_for_backup(at, &boot) == Some(offset) => {
                if candidates.iter().any(|c| c.boot == boot) {
                    // Identical to the main copy: nothing new to learn.
                    continue;
                }
                let mft_found = has_mft_signature(src, offset, &boot);
                candidates.push(BootRegion { boot, copy: BootCopy::Backup, mft_found });
            }
            Ok(_) => log::trace!("NTFS at {offset}: the boot sector at {at} belongs to a volume elsewhere"),
            Err(e) => log::trace!("NTFS at {offset}: no backup boot sector at {at}: {}", e.rejection()),
        }
    }

    candidates.sort_by_key(|c| (!c.mft_found, c.copy == BootCopy::Backup));
    candidates.into_iter().next().ok_or(main_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sector() -> Vec<u8> {
        let mut s = vec![0u8; 512];
        s[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
        s[3..11].copy_from_slice(OEM_ID);
        s[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        s[0x0D] = 8;
        s[0x15] = 0xF8;
        s[0x28..0x30].copy_from_slice(&16383u64.to_le_bytes());
        s[0x30..0x38].copy_from_slice(&4u64.to_le_bytes());
        s[0x38..0x40].copy_from_slice(&1023u64.to_le_bytes());
        s[0x40] = 0xF6; // 2^10 = 1024
        s[0x44] = 1;
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }

    #[test]
    fn parses_geometry() {
        let b = BootSector::parse(&sector()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(b.cluster_size(), 4096);
        assert_eq!(b.cluster_count(), 2047);
        assert_eq!(b.record_size, 1024);
        assert_eq!(b.index_block_size, 4096);
        assert_eq!(b.backup_offset(), 16383 * 512);
        assert_eq!(b.cluster_offset(2047), None);
        assert_eq!(b.cluster_at(4096 * 3 + 5), Some(3));
    }

    #[test]
    fn large_clusters_use_negative_encoding() {
        let mut s = sector();
        s[0x0D] = 0xF4; // 2^12 sectors = 2 MiB clusters
        s[0x28..0x30].copy_from_slice(&(4096u64 * 2048).to_le_bytes());
        let b = BootSector::parse(&s).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(b.cluster_size(), 2 << 20);
        s[0x0D] = 0xF3; // 4 MiB: too large
        assert!(BootSector::parse(&s).is_err());
    }

    #[test]
    fn rejects_implausible_fields() {
        for (at, val) in [(0x0C, 0u8), (0x0C, 3), (0x0D, 3), (0x0D, 0), (0x40, 0x00), (0x40, 0xE0), (0x1FE, 0)] {
            let mut s = sector();
            s[at] = val;
            assert!(BootSector::parse(&s).is_err(), "byte {at:#x} = {val:#x} accepted");
        }
        let mut s = sector();
        s[0x30..0x38].copy_from_slice(&5000u64.to_le_bytes());
        assert!(BootSector::parse(&s).is_err());
        // A volume too large for byte offsets to stay safe.
        let mut s = sector();
        s[0x28..0x30].copy_from_slice(&(u64::MAX / 256).to_le_bytes());
        assert!(BootSector::parse(&s).is_err());
    }
}
