//! The boot sector and its BIOS Parameter Block (BPB), FAT32's backup boot
//! sector, and FAT32's FSInfo sector.
//!
//! FAT12, FAT16 and FAT32 share the first 36 bytes of the BPB. FAT32 is the
//! layout whose 16-bit FAT size is zero (the 32-bit one at byte 36 is used
//! instead) and whose fixed root directory is empty. Between FAT12 and FAT16
//! the cluster count decides, exactly as the specification and every driver
//! do: fewer than 4085 clusters is FAT12.

use foundling_block::diag::{Reason, Rejection};
use foundling_block::{BlockSource, ReadError, read_vec};

use crate::{u16le, u32le};

/// Which of the three FAT variants a volume uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FatType {
    Fat12,
    Fat16,
    Fat32,
}

impl FatType {
    /// The largest valid cluster number's ceiling: values at or above
    /// `bad()` are the bad-cluster mark and end-of-chain marks.
    pub fn bad(self) -> u32 {
        match self {
            Self::Fat12 => 0xFF7,
            Self::Fat16 => 0xFFF7,
            Self::Fat32 => 0x0FFF_FFF7,
        }
    }

    /// FAT values at or above this end a chain.
    pub fn eoc_min(self) -> u32 {
        self.bad() + 1
    }

    /// Bytes the FAT needs for `entries` entries.
    pub fn fat_bytes(self, entries: u64) -> u64 {
        match self {
            Self::Fat12 => (entries * 3).div_ceil(2),
            Self::Fat16 => entries * 2,
            Self::Fat32 => entries * 4,
        }
    }
}

impl std::fmt::Display for FatType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Fat12 => "FAT12",
            Self::Fat16 => "FAT16",
            Self::Fat32 => "FAT32",
        })
    }
}

/// The parsed (and sanity-checked) boot sector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootSector {
    pub fat_type: FatType,
    pub bytes_per_sector: u16,
    pub sectors_per_cluster: u8,
    pub reserved_sectors: u16,
    pub number_of_fats: u8,
    /// Entries in the fixed root directory (FAT12/16); 0 on FAT32.
    pub root_entries: u16,
    pub total_sectors: u32,
    pub media: u8,
    pub sectors_per_fat: u32,
    /// Sectors before the volume, as recorded (informational only).
    pub hidden_sectors: u32,
    /// FAT32: the root directory's first cluster. 0 on FAT12/16.
    pub root_cluster: u32,
    /// FAT32: the FSInfo sector. 0 on FAT12/16.
    pub fsinfo_sector: u16,
    /// FAT32: the backup boot sector (normally 6). 0 on FAT12/16.
    pub backup_boot_sector: u16,
    /// FAT32: bit 7 set means only FAT number `ext_flags & 0x0F` is active.
    pub ext_flags: u16,
    /// The serial number, when the extended boot signature is present.
    pub volume_id: Option<u32>,
    /// The label stored in the boot sector, if any (the root directory's
    /// label entry is the one Windows shows).
    pub label: Option<String>,
    /// Clusters in the data region, counted from cluster 2.
    pub cluster_count: u32,
}

/// Why a sector isn't a usable FAT boot sector.
#[derive(Debug, thiserror::Error)]
pub enum BootError {
    #[error("not a FAT boot sector")]
    NotFat,
    #[error("implausible boot sector field: {0}")]
    BadField(&'static str),
    #[error(transparent)]
    Read(#[from] ReadError),
}

impl BootError {
    /// Why, for the log.
    pub fn rejection(&self) -> Rejection {
        match self {
            Self::NotFat => Rejection::new(Reason::BadMagic, "no jump instruction or 55 AA signature"),
            Self::BadField("FSVersion") => Rejection::new(Reason::Unsupported, "FAT32 version"),
            Self::BadField("backup boot sector") => {
                Rejection::new(Reason::Inconsistent, "backup boot sector doesn't fit where it is")
            }
            Self::BadField(f) => Rejection::new(Reason::BadField, *f),
            Self::Read(e) => e.into(),
        }
    }
}

impl BootSector {
    /// Parse and sanity-check a boot sector. `s` must be at least 512 bytes.
    pub fn parse(s: &[u8]) -> Result<Self, BootError> {
        use BootError::BadField;
        if s.len() < 512 {
            return Err(BootError::NotFat);
        }
        // A boot sector has a jump instruction or the 55 AA signature (most
        // have both). Drivers check neither, but requiring one keeps random
        // sectors from passing as a volume.
        let jump = (s[0] == 0xEB && s[2] == 0x90) || s[0] == 0xE9;
        if !jump && (s[510] != 0x55 || s[511] != 0xAA) {
            return Err(BootError::NotFat);
        }
        let bps = u16le(s, 11);
        if !matches!(bps, 512 | 1024 | 2048 | 4096) {
            return Err(BadField("BytesPerSector"));
        }
        let spc = s[13];
        if spc == 0 || !spc.is_power_of_two() {
            return Err(BadField("SectorsPerCluster"));
        }
        let reserved = u16le(s, 14);
        if reserved == 0 {
            return Err(BadField("ReservedSectors"));
        }
        let fats = s[16];
        if !(1..=4).contains(&fats) {
            return Err(BadField("NumberOfFats"));
        }
        let root_entries = u16le(s, 17);
        let media = s[21];
        if media != 0xF0 && media < 0xF8 {
            return Err(BadField("Media"));
        }
        let total = match u16le(s, 19) {
            0 => u32le(s, 32),
            n => u32::from(n),
        };
        if total == 0 {
            return Err(BadField("TotalSectors"));
        }
        let fat16_size = u16le(s, 22);
        let fat32_layout = fat16_size == 0;
        let spf = if fat32_layout { u32le(s, 36) } else { u32::from(fat16_size) };
        if spf == 0 {
            return Err(BadField("SectorsPerFat"));
        }
        if fat32_layout && root_entries != 0 {
            return Err(BadField("RootEntryCount"));
        }
        if !fat32_layout && root_entries == 0 {
            return Err(BadField("RootEntryCount"));
        }
        if fat32_layout && u16le(s, 42) != 0 {
            return Err(BadField("FSVersion"));
        }

        let root_dir_sectors = (u32::from(root_entries) * 32).div_ceil(u32::from(bps));
        let first_data = u64::from(reserved) + u64::from(fats) * u64::from(spf) + u64::from(root_dir_sectors);
        if first_data >= u64::from(total) {
            return Err(BadField("TotalSectors"));
        }
        let cluster_count = ((u64::from(total) - first_data) / u64::from(spc)) as u32;
        if cluster_count == 0 {
            return Err(BadField("ClusterCount"));
        }
        let fat_type = if fat32_layout {
            FatType::Fat32
        } else if cluster_count < 4085 {
            FatType::Fat12
        } else {
            FatType::Fat16
        };
        // Every cluster number must stay below the bad-cluster mark, and the
        // FAT must have an entry for each (plus the two reserved ones).
        if u64::from(cluster_count) + 2 > u64::from(fat_type.bad()) {
            return Err(BadField("ClusterCount"));
        }
        if fat_type.fat_bytes(u64::from(cluster_count) + 2) > u64::from(spf) * u64::from(bps) {
            return Err(BadField("SectorsPerFat"));
        }

        let (root_cluster, fsinfo_sector, backup_boot_sector, ext_flags, ext) =
            if fat32_layout { (u32le(s, 44), u16le(s, 48), u16le(s, 50), u16le(s, 40), 64) } else { (0, 0, 0, 0, 36) };
        let sig = s[ext + 2];
        let volume_id = matches!(sig, 0x28 | 0x29).then(|| u32le(s, ext + 3));
        let label = (sig == 0x29).then(|| crate::dir::oem_string(&s[ext + 7..ext + 18])).filter(|l| l != "NO NAME");

        let b = Self {
            fat_type,
            bytes_per_sector: bps,
            sectors_per_cluster: spc,
            reserved_sectors: reserved,
            number_of_fats: fats,
            root_entries,
            total_sectors: total,
            media,
            sectors_per_fat: spf,
            hidden_sectors: u32le(s, 28),
            root_cluster,
            fsinfo_sector,
            backup_boot_sector,
            ext_flags,
            volume_id,
            label,
            cluster_count,
        };
        if fat32_layout && !b.is_valid_cluster(root_cluster) {
            return Err(BadField("RootCluster"));
        }
        Ok(b)
    }

    pub fn bytes_per_sector(&self) -> u64 {
        u64::from(self.bytes_per_sector)
    }

    pub fn cluster_size(&self) -> u64 {
        u64::from(self.sectors_per_cluster) * self.bytes_per_sector()
    }

    pub fn volume_bytes(&self) -> u64 {
        u64::from(self.total_sectors) * self.bytes_per_sector()
    }

    /// Byte offset of FAT number `n` (0-based).
    pub fn fat_byte_offset(&self, n: u8) -> u64 {
        (u64::from(self.reserved_sectors) + u64::from(n) * u64::from(self.sectors_per_fat)) * self.bytes_per_sector()
    }

    pub fn fat_bytes(&self) -> u64 {
        u64::from(self.sectors_per_fat) * self.bytes_per_sector()
    }

    /// The FAT copy a driver reads: FAT32 can disable mirroring and name one.
    pub fn active_fat(&self) -> u8 {
        if self.fat_type == FatType::Fat32 && self.ext_flags & 0x80 != 0 {
            let n = (self.ext_flags & 0x0F) as u8;
            if n < self.number_of_fats {
                return n;
            }
        }
        0
    }

    /// The fixed root directory of FAT12/16: `(byte offset, byte length)`.
    pub fn fixed_root(&self) -> Option<(u64, u64)> {
        (self.fat_type != FatType::Fat32).then(|| {
            let off = self.fat_byte_offset(self.number_of_fats);
            let len = (u64::from(self.root_entries) * 32).div_ceil(self.bytes_per_sector()) * self.bytes_per_sector();
            (off, len)
        })
    }

    /// Byte offset of cluster 2, where the data region starts.
    pub fn data_byte_offset(&self) -> u64 {
        let root = self.fixed_root().map_or(0, |(_, len)| len);
        self.fat_byte_offset(self.number_of_fats) + root
    }

    /// Clusters are numbered from 2.
    pub fn is_valid_cluster(&self, c: u32) -> bool {
        c >= 2 && u64::from(c) < u64::from(self.cluster_count) + 2
    }

    /// Byte offset of cluster `c` within the volume.
    pub fn cluster_offset(&self, c: u32) -> Option<u64> {
        self.is_valid_cluster(c).then(|| self.data_byte_offset() + u64::from(c - 2) * self.cluster_size())
    }

    /// The cluster containing volume byte `offset`, if it lies in the data region.
    pub fn cluster_at(&self, offset: u64) -> Option<u32> {
        let rel = offset.checked_sub(self.data_byte_offset())?;
        let c = rel / self.cluster_size() + 2;
        u32::try_from(c).ok().filter(|&c| self.is_valid_cluster(c))
    }

    /// The highest valid cluster number.
    pub fn last_cluster(&self) -> u32 {
        self.cluster_count + 1
    }
}

/// FAT32's FSInfo sector: the driver's hints about free space. They are
/// only hints (often stale), so nothing depends on them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsInfo {
    pub free_count: Option<u32>,
    pub next_free: Option<u32>,
}

impl FsInfo {
    /// Parse an FSInfo sector, checking its three signatures.
    pub fn parse(s: &[u8]) -> Option<Self> {
        if s.len() < 512 || u32le(s, 0) != 0x4161_5252 || u32le(s, 484) != 0x6141_7272 || u32le(s, 508) != 0xAA55_0000 {
            return None;
        }
        let known = |v: u32| (v != 0xFFFF_FFFF).then_some(v);
        Some(Self { free_count: known(u32le(s, 488)), next_free: known(u32le(s, 492)) })
    }
}

/// Whether FAT number `n` of a volume starting at `offset` begins with the
/// media entry: the media byte, then all ones (FAT32 keeps the top four
/// bits reserved).
///
/// This tells a real volume start apart from a backup boot sector that
/// merely *looks* like the start of a volume 6 sectors in.
pub fn has_fat_signature(src: &dyn BlockSource, offset: u64, boot: &BootSector) -> bool {
    (0..boot.number_of_fats.min(2)).any(|n| {
        read_vec(src, offset + boot.fat_byte_offset(n), 4).is_ok_and(|b| {
            b[0] == boot.media
                && b[1] == 0xFF
                && match boot.fat_type {
                    FatType::Fat12 => true,
                    FatType::Fat16 => true,
                    FatType::Fat32 => b[2] == 0xFF && b[3] & 0x0F == 0x0F,
                }
        })
    })
}

/// Which copy of the boot sector was used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootCopy {
    Main,
    /// FAT32's backup at sector 6.
    Backup,
}

/// A boot sector plus where it came from and the FSInfo sector, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootRegion {
    pub boot: BootSector,
    pub copy: BootCopy,
    pub fsinfo: Option<FsInfo>,
}

/// Where FAT32 keeps the backup boot sector. The BPB records it too, but
/// with the main sector gone there's nothing to read that from, and every
/// formatter uses 6.
pub const BACKUP_BOOT_SECTOR: u64 = 6;

/// Read the boot sector of a volume that starts at `offset` in `src`,
/// falling back to FAT32's backup at sector 6 when the main one fails.
pub fn read_boot_region(src: &dyn BlockSource, offset: u64) -> Result<BootRegion, BootError> {
    let first = read_vec(src, offset, 512);
    let (boot, copy) = match first.map_err(BootError::from).and_then(|s| BootSector::parse(&s)) {
        Ok(b) => (b, BootCopy::Main),
        Err(e) => {
            // When no backup works either, the main sector's fault is the
            // one worth reporting.
            let main_err = e;
            let mut last_err = None;
            let mut found = None;
            for bps in [512u64, 4096, 1024, 2048] {
                let s = match read_vec(src, offset + BACKUP_BOOT_SECTOR * bps, 512) {
                    Ok(s) => s,
                    Err(e) => {
                        last_err = Some(e.into());
                        continue;
                    }
                };
                match BootSector::parse(&s) {
                    Ok(b)
                        if b.fat_type == FatType::Fat32
                            && b.bytes_per_sector() == bps
                            && u64::from(b.backup_boot_sector) == BACKUP_BOOT_SECTOR =>
                    {
                        found = Some(b);
                        break;
                    }
                    Ok(_) => last_err = Some(BootError::BadField("backup boot sector")),
                    Err(e) => last_err = Some(e),
                }
            }
            match found {
                Some(b) => {
                    log::debug!(
                        "FAT at {offset}: main boot sector rejected ({}); using the backup",
                        main_err.rejection()
                    );
                    (b, BootCopy::Backup)
                }
                None => {
                    if let Some(e) = last_err {
                        log::trace!("FAT at {offset}: no usable backup boot sector either: {}", e.rejection());
                    }
                    return Err(main_err);
                }
            }
        }
    };
    let fsinfo =
        (boot.fat_type == FatType::Fat32 && boot.fsinfo_sector != 0 && boot.fsinfo_sector < boot.reserved_sectors)
            .then(|| read_vec(src, offset + u64::from(boot.fsinfo_sector) * boot.bytes_per_sector(), 512).ok())
            .flatten()
            .and_then(|s| FsInfo::parse(&s));
    Ok(BootRegion { boot, copy, fsinfo })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fat16_sector() -> Vec<u8> {
        let mut s = vec![0u8; 512];
        s[0..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
        s[11..13].copy_from_slice(&512u16.to_le_bytes());
        s[13] = 4;
        s[14..16].copy_from_slice(&1u16.to_le_bytes());
        s[16] = 2;
        s[17..19].copy_from_slice(&512u16.to_le_bytes());
        s[19..21].copy_from_slice(&40_000u16.to_le_bytes());
        s[21] = 0xF8;
        s[22..24].copy_from_slice(&40u16.to_le_bytes());
        s[38] = 0x29;
        s[39..43].copy_from_slice(&0xCAFE_F00Du32.to_le_bytes());
        s[43..54].copy_from_slice(b"MY CARD    ");
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }

    #[test]
    fn parses_fat16() {
        let b = BootSector::parse(&fat16_sector()).unwrap();
        assert_eq!(b.fat_type, FatType::Fat16);
        assert_eq!(b.label.as_deref(), Some("MY CARD"));
        assert_eq!(b.volume_id, Some(0xCAFE_F00D));
        assert_eq!(b.cluster_size(), 2048);
        assert_eq!(b.fixed_root(), Some((81 * 512, 32 * 512)));
        assert_eq!(b.data_byte_offset(), 113 * 512);
        assert_eq!(b.cluster_count, (40_000 - 113) / 4);
    }

    #[test]
    fn small_volumes_are_fat12() {
        let mut s = fat16_sector();
        s[19..21].copy_from_slice(&8_000u16.to_le_bytes());
        s[22..24].copy_from_slice(&6u16.to_le_bytes());
        assert_eq!(BootSector::parse(&s).unwrap().fat_type, FatType::Fat12);
    }

    #[test]
    fn rejects_garbage_and_other_filesystems() {
        assert!(BootSector::parse(&[0u8; 512]).is_err());
        let mut ntfs = fat16_sector();
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        ntfs[14..17].fill(0); // NTFS: no reserved sectors, no FATs
        assert!(BootSector::parse(&ntfs).is_err());
        let mut tiny_fat = fat16_sector();
        tiny_fat[22..24].copy_from_slice(&1u16.to_le_bytes()); // FAT too small for the clusters
        assert!(BootSector::parse(&tiny_fat).is_err());
        let mut odd = fat16_sector();
        odd[13] = 3;
        assert!(BootSector::parse(&odd).is_err());
        for len in [0usize, 100, 511] {
            assert!(BootSector::parse(&vec![0xFF; len]).is_err());
        }
    }

    #[test]
    fn fsinfo_signatures() {
        let mut s = vec![0u8; 512];
        s[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
        s[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
        s[488..492].copy_from_slice(&1234u32.to_le_bytes());
        s[492..496].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        s[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
        assert_eq!(FsInfo::parse(&s), Some(FsInfo { free_count: Some(1234), next_free: None }));
        s[0] = 0;
        assert_eq!(FsInfo::parse(&s), None);
    }
}
