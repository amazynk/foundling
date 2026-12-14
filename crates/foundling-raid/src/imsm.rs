//! Intel Matrix Storage / Rapid Storage Technology ("IMSM") firmware RAID
//! metadata: the MPB ("Intel Raid ISM Cfg Sig. ") that Intel's option ROM
//! keeps near the end of every member disk. Only reading.
//!
//! Layout (all little endian): the MPB's first 512 bytes sit in the
//! second-to-last sector of the disk; when the MPB is longer, the rest sits
//! in the sectors just before that one, in order. The MPB is a header
//! (signature and version, checksum, size, family and generation numbers,
//! disk and volume counts), a table of the member disks (serial number,
//! size, status), then one record per volume: its name and size, its
//! migration state, and one map (two during a migration) giving the RAID
//! level, the strip size, where the data starts on each member and the
//! order of the members.
//!
//! The MPB is the same on every member: which disk is which comes from the
//! disks' serial numbers, which the caller supplies.

use foundling_block::{BlockSource, read_vec};

/// The MPB starts with this, followed by a version such as "1.3.00".
pub const SIGNATURE: &[u8; 24] = b"Intel Raid ISM Cfg Sig. ";

/// The longest MPB read (the format allows far less in practice).
pub const MAX_MPB: usize = 1 << 20;

/// Disk table entry status bits.
pub const DISK_SPARE: u32 = 0x01;
pub const DISK_CONFIGURED: u32 = 0x02;
pub const DISK_FAILED: u32 = 0x04;

/// `disk_ord_tbl` flag: the member is being rebuilt.
pub const ORD_REBUILD: u32 = 1 << 24;

/// Migration types (`vol.migr_type`).
pub const MIGR_INIT: u8 = 0;
pub const MIGR_REBUILD: u8 = 1;
pub const MIGR_VERIFY: u8 = 2;
pub const MIGR_GENERAL: u8 = 3;
pub const MIGR_STATE_CHANGE: u8 = 4;
pub const MIGR_REPAIR: u8 = 5;

/// Map states.
pub const MAP_NORMAL: u8 = 0;
pub const MAP_UNINITIALIZED: u8 = 1;
pub const MAP_DEGRADED: u8 = 2;
pub const MAP_FAILED: u8 = 3;

const DISK_TABLE: usize = 0xD8;
const DISK_LEN: usize = 48;
const DEV_HEAD: usize = 0x50;
const VOL_HEAD: usize = 0x20;
const MAP_HEAD: usize = 0x30;

/// One entry of the MPB's disk table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImsmDisk {
    /// As stored (up to 16 characters, the end of the drive's serial).
    pub serial: String,
    /// The disk's size in sectors.
    pub total_blocks: u64,
    pub status: u32,
}

/// One map of a volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImsmMap {
    /// Where the volume's data starts on each member, in sectors.
    pub pba_of_lba0: u64,
    pub blocks_per_member: u64,
    pub num_data_stripes: u64,
    /// Strip size in sectors.
    pub blocks_per_strip: u16,
    pub map_state: u8,
    /// 0, 1 (10 when it has four members), 5, or 10.
    pub raid_level: u8,
    pub num_members: u8,
    pub num_domains: u8,
    /// Per member: index into the disk table (low 24 bits) and flags.
    pub ord: Vec<u32>,
}

impl ImsmMap {
    /// The shape, without the state: two maps with the same shape describe
    /// the same layout.
    pub fn shape(&self) -> (u64, u16, u8, u8, Vec<u32>) {
        (
            self.pba_of_lba0,
            self.blocks_per_strip,
            self.raid_level,
            self.num_members,
            self.ord.iter().map(|o| o & 0x00ff_ffff).collect(),
        )
    }
}

/// One volume (RAID device) of the MPB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImsmVolume {
    pub name: String,
    /// Size in sectors.
    pub size: u64,
    pub status: u32,
    pub migr_state: u8,
    pub migr_type: u8,
    pub dirty: u8,
    /// The current map, and during a migration the one it's moving from.
    pub maps: Vec<ImsmMap>,
}

/// A parsed MPB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mpb {
    /// The version after the signature ("1.3.00").
    pub version: String,
    pub checksum_ok: bool,
    pub size: u32,
    pub family: u32,
    pub generation: u32,
    pub disks: Vec<ImsmDisk>,
    pub volumes: Vec<ImsmVolume>,
}

fn le16(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o.checked_add(2)?)?.try_into().ok()?))
}

fn le32(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o.checked_add(4)?)?.try_into().ok()?))
}

fn text(b: &[u8]) -> String {
    let t: Vec<u8> = b.iter().copied().take_while(|&c| c != 0).collect();
    String::from_utf8_lossy(&t).trim().to_string()
}

/// The MPB checksum: the sum of its little-endian 32-bit words, leaving
/// out the checksum word itself.
pub fn checksum(b: &[u8]) -> u32 {
    let (words, _) = b.as_chunks::<4>();
    let mut sum = 0u32;
    for (i, w) in words.iter().enumerate() {
        if i != 8 {
            sum = sum.wrapping_add(u32::from_le_bytes(*w));
        }
    }
    sum
}

/// The MPB on `src` (a whole disk), if it has one.
pub fn probe(src: &dyn BlockSource) -> Option<Mpb> {
    let ss = u64::from(src.sector_size().max(512));
    let len = src.len();
    let anchor_at = len.checked_sub(ss.checked_mul(2)?)?;
    let first = read_vec(src, anchor_at, 512).ok()?;
    if first.get(..24)? != SIGNATURE {
        return None;
    }
    let size = le32(&first, 0x24)? as usize;
    if !(DISK_TABLE..=MAX_MPB).contains(&size) {
        log::debug!("imsm: an MPB of {size} bytes: ignored");
        return None;
    }
    let mut mpb = first;
    if size > 512 {
        let extra = (size - 512).div_ceil(ss as usize);
        let at = anchor_at.checked_sub((extra as u64).checked_mul(ss)?)?;
        let rest = read_vec(src, at, extra * ss as usize).ok()?;
        mpb.extend_from_slice(&rest);
    }
    mpb.truncate(size);
    parse(&mpb)
}

/// Parse an MPB (its first `mpb_size` bytes, the extended sectors joined on).
pub fn parse(b: &[u8]) -> Option<Mpb> {
    if b.get(..24)? != SIGNATURE {
        return None;
    }
    let size = le32(b, 0x24)? as usize;
    if size < DISK_TABLE || size > b.len() || size > MAX_MPB {
        return None;
    }
    let b = &b[..size];
    let checksum_ok = checksum(b) == le32(b, 0x20)?;
    let version = text(b.get(24..32)?);
    let num_disks = usize::from(*b.get(0x38)?);
    let num_vols = usize::from(*b.get(0x39)?);
    let mut disks = Vec::with_capacity(num_disks);
    for i in 0..num_disks {
        let o = DISK_TABLE + i * DISK_LEN;
        let d = b.get(o..o + DISK_LEN)?;
        let lo = u64::from(le32(d, 16)?);
        let hi = u64::from(le32(d, 32)?);
        disks.push(ImsmDisk { serial: text(&d[..16]), total_blocks: hi << 32 | lo, status: le32(d, 24)? });
    }
    let mut at = DISK_TABLE + num_disks * DISK_LEN;
    let mut volumes = Vec::with_capacity(num_vols);
    for _ in 0..num_vols {
        let dev = b.get(at..at.checked_add(DEV_HEAD + VOL_HEAD)?)?;
        let size = u64::from(le32(dev, 0x14)?) << 32 | u64::from(le32(dev, 0x10)?);
        let vol = &dev[DEV_HEAD..];
        let migr_state = vol[8];
        let mut maps = Vec::new();
        let mut m = at + DEV_HEAD + VOL_HEAD;
        for _ in 0..if migr_state != 0 { 2 } else { 1 } {
            let (map, next) = parse_map(b, m)?;
            maps.push(map);
            m = next;
        }
        volumes.push(ImsmVolume {
            name: text(&dev[..16]),
            size,
            status: le32(dev, 0x18)?,
            migr_state,
            migr_type: vol[9],
            dirty: vol[10],
            maps,
        });
        at = m;
    }
    Some(Mpb {
        version,
        checksum_ok,
        size: size as u32,
        family: le32(b, 0x28)?,
        generation: le32(b, 0x2C)?,
        disks,
        volumes,
    })
}

fn parse_map(b: &[u8], at: usize) -> Option<(ImsmMap, usize)> {
    let h = b.get(at..at.checked_add(MAP_HEAD)?)?;
    let n = usize::from(h[0x10]);
    let end = at + MAP_HEAD + n * 4;
    let tbl = b.get(at + MAP_HEAD..end)?;
    let ord = tbl.as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect();
    let wide = |lo: usize, hi: usize| Some(u64::from(le32(h, hi)?) << 32 | u64::from(le32(h, lo)?));
    Some((
        ImsmMap {
            pba_of_lba0: wide(0, 0x14)?,
            blocks_per_member: wide(4, 0x18)?,
            num_data_stripes: wide(8, 0x1C)?,
            blocks_per_strip: le16(h, 0x0C)?,
            map_state: h[0x0E],
            raid_level: h[0x0F],
            num_members: h[0x10],
            num_domains: h[0x11],
            ord,
        },
        end,
    ))
}

/// Whether the drive serial `serial` (as the system reports it) is the
/// one the disk table stores as `stored`: the table keeps at most the last
/// 16 characters, without surrounding spaces.
pub fn serial_matches(serial: &str, stored: &str) -> bool {
    let stored = stored.trim();
    if stored.is_empty() {
        return false;
    }
    let trimmed = serial.trim();
    let packed: String = serial.chars().filter(|c| !c.is_whitespace()).collect();
    [trimmed, packed.as_str()].iter().any(|s| {
        s.eq_ignore_ascii_case(stored)
            || (s.len() > stored.len()
                && stored.len() >= 16
                && s.is_char_boundary(s.len() - stored.len())
                && s[s.len() - stored.len()..].eq_ignore_ascii_case(stored))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serials() {
        assert!(serial_matches("  WD-WCC4E1234567  ", "WD-WCC4E1234567"));
        assert!(serial_matches("XXXX0123456789ABCDEF", "0123456789ABCDEF"));
        assert!(!serial_matches("XXXX0123456789ABCDEF", "456789ABCDEF"));
        assert!(!serial_matches("ABC", ""));
        assert!(!serial_matches("ABCD", "BCD"));
    }

    #[test]
    fn noise_is_not_an_mpb() {
        assert!(parse(&[0u8; 512]).is_none());
        let mut b = vec![0u8; 512];
        b[..24].copy_from_slice(SIGNATURE);
        b[0x24..0x28].copy_from_slice(&512u32.to_le_bytes());
        b[0x39] = 200;
        assert!(parse(&b).is_none());
    }
}
