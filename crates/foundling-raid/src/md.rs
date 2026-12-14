//! Linux software RAID (md) superblocks: version 0.90 (at the end of the
//! member, in the byte order of the machine that wrote it) and versions
//! 1.0 (at the end), 1.1 (at the start) and 1.2 (4 KiB in), always little
//! endian. Only reading: nothing here ever writes a superblock back.
//!
//! Layouts as the kernel's `md_p.h` documents them (and the Linux RAID
//! wiki's "RAID superblock formats" page).

use foundling_block::{BlockSource, read_vec};

/// Both superblock families start with this number.
pub const MAGIC: u32 = 0xa92b_4efc;

/// Which superblock format a member carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Version {
    V090,
    V10,
    V11,
    V12,
    /// Not md: Intel firmware RAID (IMSM), read by `fwraid`.
    Imsm,
    /// Not md: SNIA DDF firmware RAID, read by `fwraid`.
    Ddf,
}

impl Version {
    pub fn name(self) -> &'static str {
        match self {
            Self::V090 => "0.90",
            Self::V10 => "1.0",
            Self::V11 => "1.1",
            Self::V12 => "1.2",
            Self::Imsm => "IMSM",
            Self::Ddf => "DDF",
        }
    }
}

/// What this member does in its array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Holds slot `n` (0-based) of the array.
    Active(u32),
    Spare,
    Faulty,
    /// A RAID 4/5/6 write journal, or a replacement still being filled.
    Other,
}

/// One member's superblock, reduced to what assembling needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub version: Version,
    /// The array's UUID, in the order it is stored (as `blkid` prints it).
    pub uuid: [u8; 16],
    /// "homehost:name" for 1.x arrays; empty for 0.90.
    pub name: String,
    /// -1 linear, 0, 1, 4, 5, 6, 10 (-4 multipath).
    pub level: i32,
    pub layout: u32,
    /// Chunk size in bytes (0 for RAID 1).
    pub chunk: u64,
    pub raid_disks: u32,
    /// The size each member contributes, in bytes (`size`), for RAID 1 and up.
    pub dev_bytes: u64,
    /// Where the data starts on this member, in bytes.
    pub data_offset: u64,
    /// How much data this member holds, in bytes.
    pub data_bytes: u64,
    pub events: u64,
    pub utime: u64,
    pub role: Role,
    /// A reshape (changing level, disks or chunk size) was under way.
    pub reshaping: bool,
    /// This member was being rebuilt and only part of it is current.
    pub recovering: bool,
    /// For a member being rebuilt: how many bytes of its data area are
    /// current (1.x `recovery_offset`).
    pub recovery_offset: Option<u64>,
    /// The reshape under way, when `reshaping`.
    pub reshape: Option<Reshape>,
    /// RAID 0: the multi-zone layout is recorded in `layout`.
    pub raid0_layout: bool,
    /// The superblock's own checksum matches.
    pub checksum_ok: bool,
    /// Where on the member the superblock was found, in bytes.
    pub found_at: u64,
}

/// A reshape in progress, as the superblock records it. `level`,
/// `layout`, `chunk` describe the array before it; `raid_disks` is the
/// number of disks after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reshape {
    /// How far it got, in bytes of the array (`reshape_position`).
    pub position: u64,
    pub new_level: i32,
    /// Disks added (negative: removed).
    pub delta_disks: i32,
    pub new_layout: u32,
    /// Bytes.
    pub new_chunk: u64,
    /// Where this member's data starts in the new layout, relative to its
    /// `data_offset`, in bytes (1.x with the new-offset feature; else 0).
    pub new_offset: i64,
    /// The reshape runs from the end towards the start.
    pub backwards: bool,
}

impl Superblock {
    /// The array UUID as lowercase hex, without dashes.
    pub fn uuid_hex(&self) -> String {
        self.uuid.iter().map(|b| format!("{b:02x}")).collect()
    }
}

fn le32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn le64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map_or(0, |s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_le_bytes(a)
    })
}

fn le16(b: &[u8], o: usize) -> u16 {
    b.get(o..o + 2).map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}

/// Every md superblock on `src` (a whole disk or a partition), newest
/// first. Usually there is one; an old one left behind by an earlier array
/// can sit at another position.
pub fn probe(src: &dyn BlockSource) -> Vec<Superblock> {
    let len = src.len();
    let mut out = Vec::new();
    let sectors = len / 512;
    let mut at = vec![(0u64, Version::V11), (4096, Version::V12)];
    if sectors >= 16 {
        at.push((((sectors - 16) & !7) * 512, Version::V10));
    }
    for (off, v) in at {
        if let Some(sb) = read_v1(src, off, v) {
            out.push(sb);
        }
    }
    if sectors >= 256 {
        let off = ((sectors & !127) - 128) * 512;
        if let Some(sb) = read_v090(src, off) {
            out.push(sb);
        }
    }
    out.sort_by(|a, b| b.utime.cmp(&a.utime).then(b.events.cmp(&a.events)));
    out
}

/// A version 1.x superblock at byte `off`.
pub fn read_v1(src: &dyn BlockSource, off: u64, version: Version) -> Option<Superblock> {
    let len = src.len();
    let n = (len.checked_sub(off)?).min(4096) as usize;
    if n < 256 {
        return None;
    }
    let b = read_vec(src, off, n).ok()?;
    parse_v1(&b, off, len, version)
}

/// Parse a version 1.x superblock read from byte `off` of a member `len` bytes long.
pub fn parse_v1(b: &[u8], off: u64, len: u64, version: Version) -> Option<Superblock> {
    if le32(b, 0) != MAGIC || le32(b, 4) != 1 {
        return None;
    }
    // The superblock says where it is: that tells 1.0, 1.1 and 1.2 apart,
    // and a copy found elsewhere (inside another array's data) is refused.
    if le64(b, 0x90).checked_mul(512)? != off {
        log::debug!("md: a 1.x superblock at {off} says it lives at sector {}", le64(b, 0x90));
        return None;
    }
    let feature = le32(b, 8);
    let max_dev = le32(b, 0xDC) as usize;
    if max_dev > 1920 {
        return None;
    }
    let csum_len = 256 + max_dev * 2;
    let checksum_ok = b.len() >= csum_len && v1_checksum(&b[..csum_len]) == le32(b, 0xD8);
    let dev_number = le32(b, 0xA0) as usize;
    let role = if dev_number < max_dev {
        match le16(b, 256 + dev_number * 2) {
            0xffff => Role::Spare,
            0xfffe => Role::Faulty,
            r if r >= 0xff00 => Role::Other,
            r => Role::Active(u32::from(r)),
        }
    } else {
        Role::Other
    };
    // MD_FEATURE_REPLACEMENT (per-device feature bit 16): this member is
    // replacing an active disk with the same role and isn't a full copy yet.
    let role = if feature & 16 != 0 { Role::Other } else { role };
    let data_offset = le64(b, 0x80).checked_mul(512)?;
    let data_bytes = le64(b, 0x88).checked_mul(512)?;
    if data_offset >= len {
        return None;
    }
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(b.get(16..32)?);
    let name: Vec<u8> = b.get(32..64)?.iter().copied().take_while(|&c| c != 0).collect();
    let mut sb = Superblock {
        version,
        uuid,
        name: String::from_utf8_lossy(&name).into_owned(),
        level: le32(b, 0x48) as i32,
        layout: le32(b, 0x4C),
        chunk: u64::from(le32(b, 0x58)) * 512,
        raid_disks: le32(b, 0x5C),
        dev_bytes: le64(b, 0x50).checked_mul(512)?,
        data_offset,
        data_bytes,
        events: le64(b, 0xC8),
        utime: le64(b, 0xC0) & 0xff_ffff_ffff,
        role,
        reshaping: feature & 4 != 0,
        recovering: feature & 2 != 0,
        recovery_offset: (feature & 2 != 0).then(|| le64(b, 0x98).saturating_mul(512)),
        reshape: (feature & 4 != 0).then(|| Reshape {
            position: le64(b, 0x68).saturating_mul(512),
            new_level: le32(b, 0x64) as i32,
            delta_disks: le32(b, 0x70) as i32,
            new_layout: le32(b, 0x74),
            new_chunk: u64::from(le32(b, 0x78)) * 512,
            new_offset: if feature & 64 != 0 { i64::from(le32(b, 0x7C) as i32) * 512 } else { 0 },
            backwards: feature & 32 != 0,
        }),
        raid0_layout: feature & 4096 != 0,
        checksum_ok,
        found_at: off,
    };
    sb.version = match off {
        0 => Version::V11,
        4096 => Version::V12,
        _ => Version::V10,
    };
    Some(sb)
}

/// The 1.x checksum: the sum of the little-endian 32-bit words (with the
/// checksum itself as zero), folded once.
pub fn v1_checksum(b: &[u8]) -> u32 {
    let mut sum: u64 = 0;
    let (words, rest) = b.as_chunks::<4>();
    for (i, w) in words.iter().enumerate() {
        if i * 4 != 0xD8 {
            sum += u64::from(u32::from_le_bytes(*w));
        }
    }
    if rest.len() >= 2 {
        sum += u64::from(u16::from_le_bytes([rest[0], rest[1]]));
    }
    ((sum & 0xffff_ffff) + (sum >> 32)) as u32
}

/// A version 0.90 superblock at byte `off` (64 KiB-aligned, 64 KiB before the end).
pub fn read_v090(src: &dyn BlockSource, off: u64) -> Option<Superblock> {
    let b = read_vec(src, off, 4096).ok()?;
    parse_v090(&b, off)
}

/// Parse a 0.90 superblock (4096 bytes) found at byte `off`.
pub fn parse_v090(b: &[u8], off: u64) -> Option<Superblock> {
    if b.len() < 4096 {
        return None;
    }
    let big = match (le32(b, 0), u32::from_be_bytes([b[0], b[1], b[2], b[3]])) {
        (MAGIC, _) => false,
        (_, MAGIC) => true,
        _ => return None,
    };
    let w = |i: usize| {
        let s = [b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]];
        if big { u32::from_be_bytes(s) } else { u32::from_le_bytes(s) }
    };
    if w(1) != 0 || !matches!(w(2), 90 | 91) {
        return None;
    }
    // Events: words 39 and 40 hold its halves in the writer's byte order,
    // so the 64-bit value read in that order is the count.
    let mut e = [0u8; 8];
    e.copy_from_slice(&b[39 * 4..41 * 4]);
    let events = if big { u64::from_be_bytes(e) } else { u64::from_le_bytes(e) };
    let mut sum: u64 = 0;
    for i in 0..1024 {
        if i != 38 {
            sum += u64::from(w(i));
        }
    }
    let checksum_ok = ((sum & 0xffff_ffff) + (sum >> 32)) as u32 == w(38);
    let mut uuid = [0u8; 16];
    uuid[..4].copy_from_slice(&b[5 * 4..6 * 4]);
    uuid[4..].copy_from_slice(&b[13 * 4..16 * 4]);
    let raid_disks = w(10);
    // This member's own descriptor: number, major, minor, raid_disk, state.
    let raid_disk = w(992 + 3);
    let state = w(992 + 4);
    // While a reshape (minor 91) removes disks, raid_disks is already the
    // new count; the disks leaving keep their places past it.
    let removing = if w(2) == 91 { (w(47) as i32).min(0).unsigned_abs() } else { 0 };
    let role = if state & 1 != 0 {
        Role::Faulty
    } else if state & 0b110 == 0b110 && raid_disk < raid_disks.saturating_add(removing) {
        Role::Active(raid_disk)
    } else {
        Role::Spare
    };
    let mut pos = [0u8; 8];
    pos.copy_from_slice(&b[44 * 4..46 * 4]);
    let position = if big { u64::from_be_bytes(pos) } else { u64::from_le_bytes(pos) };
    let reshape = (w(2) == 91).then(|| Reshape {
        position: position.saturating_mul(512),
        new_level: w(46) as i32,
        delta_disks: w(47) as i32,
        new_layout: w(48),
        new_chunk: u64::from(w(49)),
        new_offset: 0,
        backwards: false,
    });
    Some(Superblock {
        version: Version::V090,
        uuid,
        name: String::new(),
        level: w(7) as i32,
        layout: w(64),
        chunk: u64::from(w(65)),
        raid_disks,
        dev_bytes: u64::from(w(8)) * 1024,
        data_offset: 0,
        // The data runs up to the superblock.
        data_bytes: off,
        events,
        utime: u64::from(w(32)),
        role,
        // Minor version 91 is written while a reshape runs.
        reshaping: w(2) == 91,
        recovering: false,
        recovery_offset: None,
        reshape,
        raid0_layout: false,
        checksum_ok,
        found_at: off,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_noise() {
        assert!(parse_v1(&[0u8; 512], 0, 1 << 20, Version::V11).is_none());
        assert!(parse_v090(&[0xffu8; 4096], 0).is_none());
        assert!(parse_v090(&[0u8; 100], 0).is_none());
    }

    fn sample_v12(feature: u32, devflags: u8, dev_number: u32, role_slot: u16) -> Superblock {
        let max_dev = 6usize;
        let mut b = vec![0u8; 256 + max_dev * 2];
        let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let put64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
        put32(&mut b, 0, MAGIC);
        put32(&mut b, 4, 1);
        put32(&mut b, 8, feature);
        put32(&mut b, 0x48, 5);
        put32(&mut b, 0x58, 128);
        put32(&mut b, 0x5C, 4);
        put64(&mut b, 0x80, 2048);
        put64(&mut b, 0x88, 4096);
        put64(&mut b, 0x90, 4096 / 512);
        put32(&mut b, 0xA0, dev_number);
        b[0xB8] = devflags;
        put32(&mut b, 0xDC, max_dev as u32);
        for i in 0..max_dev {
            let r = if i == dev_number as usize { role_slot } else { i as u16 };
            b[256 + i * 2..258 + i * 2].copy_from_slice(&r.to_le_bytes());
        }
        let csum = v1_checksum(&b);
        put32(&mut b, 0xD8, csum);
        parse_v1(&b, 4096, 16 << 20, Version::V12).expect("valid v1.2 superblock")
    }

    #[test]
    fn replacement_feature_sets_role_other_without_failfast() {
        let repl = sample_v12(16, 0, 4, 0);
        assert!(repl.checksum_ok);
        assert_eq!(repl.role, Role::Other);

        let failfast_active = sample_v12(0, 2, 1, 1);
        assert!(failfast_active.checksum_ok);
        assert_eq!(failfast_active.role, Role::Active(1));
    }
}
