//! SNIA's Common RAID Disk Data Format (DDF), as some motherboard and
//! add-in RAID controllers (LSI/Broadcom MegaRAID, Dell PERC, Adaptec…)
//! store their configuration at the end of every member disk. Only
//! reading. Written from the SNIA DDF specification (revision 1.2; 2.0 is
//! compatible for what's read here).
//!
//! Every structure is big endian and checked by a CRC-32 (ISO 3309,
//! computed with the CRC field set to 0xFFFFFFFF). The anchor header sits
//! in the disk's last block and points at the primary (and optional
//! secondary) header, whose section offsets are counted from the header's
//! own block: physical disk records (every disk of the configuration, by
//! reference number and GUID, with its state), virtual disk records (each
//! VD's GUID, name and state), configuration records (per VD this disk is
//! part of: RAID level and qualifier, strip size, the member disks in
//! order and where each one's extent starts) and the disk's own physical
//! disk data (its GUID and reference number).

use foundling_block::{BlockSource, read_vec};

pub const MAGIC: u32 = 0xDE11_DE11;
pub const PD_RECORDS: u32 = 0x2222_2222;
pub const PD_DATA: u32 = 0x3333_3333;
pub const VD_RECORDS: u32 = 0xDDDD_DDDD;
pub const VD_CONFIG: u32 = 0xEEEE_EEEE;

/// The most any one section is allowed to span (bytes).
pub const MAX_SECTION: u64 = 8 << 20;

/// Physical disk states (`PD_State` bits).
pub const PD_ONLINE: u16 = 1;
pub const PD_FAILED: u16 = 2;
pub const PD_REBUILDING: u16 = 4;
pub const PD_TRANSITION: u16 = 8;
pub const PD_MISSING: u16 = 0x40;

/// Primary RAID levels.
pub const PRL_RAID0: u8 = 0x00;
pub const PRL_RAID1: u8 = 0x01;
pub const PRL_RAID3: u8 = 0x03;
pub const PRL_RAID4: u8 = 0x04;
pub const PRL_RAID5: u8 = 0x05;
pub const PRL_RAID6: u8 = 0x06;
pub const PRL_SINGLE: u8 = 0x0F;
pub const PRL_RAID1E: u8 = 0x11;
pub const PRL_RAID5E: u8 = 0x15;
pub const PRL_CONCAT: u8 = 0x1F;
pub const PRL_RAID5EE: u8 = 0x25;

/// Secondary RAID levels.
pub const SRL_STRIPED: u8 = 0;
pub const SRL_MIRRORED: u8 = 1;
pub const SRL_CONCAT: u8 = 2;
pub const SRL_SPANNED: u8 = 3;

/// A DDF header (anchor, primary or secondary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub guid: [u8; 24],
    pub rev: String,
    pub seq: u32,
    pub open: u8,
    pub header_type: u8,
    pub primary_lba: u64,
    pub secondary_lba: u64,
    pub max_pd: u16,
    pub max_vd: u16,
    pub max_partitions: u16,
    /// Configuration record length, in blocks.
    pub config_len: u16,
    pub max_pe: u16,
    /// (offset, length) in blocks: controller data, physical disk
    /// records, virtual disk records, configuration records, physical
    /// disk data.
    pub sections: [(u32, u32); 5],
}

/// A physical disk entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdEntry {
    pub guid: [u8; 24],
    pub reference: u32,
    pub pd_type: u16,
    pub state: u16,
    pub configured_size: u64,
}

/// A virtual disk entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VdEntry {
    pub guid: [u8; 24],
    pub number: u16,
    pub vd_type: u32,
    /// Bits 0–2: optimal, degraded, deleted, missing, failed, partially
    /// optimal; bit 3: morphing; bit 4: not consistent.
    pub state: u8,
    pub init: u8,
    pub name: String,
}

/// A virtual disk configuration record: one basic VD (BVD).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VdConfig {
    pub vd_guid: [u8; 24],
    pub seq: u32,
    pub prim_count: u16,
    /// Strip size is 512 << this.
    pub strip_shift: u8,
    pub prl: u8,
    pub rlq: u8,
    pub sec_count: u8,
    pub sec_seq: u8,
    pub srl: u8,
    /// Blocks of this disk the BVD uses.
    pub block_count: u64,
    /// Blocks of the whole VD.
    pub vd_size: u64,
    /// Member disks' reference numbers, in order (0xFFFFFFFF: none).
    pub refs: Vec<u32>,
    /// Where each member's extent starts (blocks).
    pub starts: Vec<u64>,
}

/// What one disk's DDF structure says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DdfDisk {
    pub header: Header,
    /// Bytes per block.
    pub block: u64,
    /// This disk's own GUID and reference number.
    pub pd_guid: [u8; 24],
    pub pd_ref: u32,
    pub pds: Vec<PdEntry>,
    pub vds: Vec<VdEntry>,
    pub configs: Vec<VdConfig>,
}

fn be16(b: &[u8], o: usize) -> u16 {
    b.get(o..o + 2).map_or(0, |s| u16::from_be_bytes([s[0], s[1]]))
}

fn be32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map_or(0, |s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn be64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map_or(0, |s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_be_bytes(a)
    })
}

fn guid(b: &[u8], o: usize) -> Option<[u8; 24]> {
    b.get(o..o + 24)?.try_into().ok()
}

/// The CRC of a structure: CRC-32 with its CRC field (bytes 4–7) taken as
/// 0xFFFFFFFF.
pub fn crc(b: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(b.get(..4).unwrap_or(b));
    if b.len() >= 8 {
        h.update(&[0xff; 4]);
        h.update(&b[8..]);
    }
    h.finalize()
}

/// Whether `b` starts with `magic` and its CRC holds.
pub fn checked(b: &[u8], magic: u32) -> bool {
    b.len() >= 8 && be32(b, 0) == magic && crc(b) == be32(b, 4)
}

/// Parse a 512-byte header (signature and CRC checked).
pub fn parse_header(b: &[u8]) -> Option<Header> {
    let b = b.get(..512)?;
    if !checked(b, MAGIC) {
        return None;
    }
    let mut sections = [(0u32, 0u32); 5];
    for (i, s) in sections.iter_mut().enumerate() {
        *s = (be32(b, 0xC0 + i * 8), be32(b, 0xC4 + i * 8));
    }
    // The order in the header: controller data, PD records, VD records,
    // configuration records, PD data.
    let rev: Vec<u8> = b[0x20..0x28].iter().copied().take_while(|&c| c != 0).collect();
    Some(Header {
        guid: guid(b, 8)?,
        rev: String::from_utf8_lossy(&rev).into_owned(),
        seq: be32(b, 0x28),
        open: b[0x30],
        header_type: b[0x70],
        primary_lba: be64(b, 0x60),
        secondary_lba: be64(b, 0x68),
        max_pd: be16(b, 0x80),
        max_vd: be16(b, 0x82),
        max_partitions: be16(b, 0x84),
        config_len: be16(b, 0x86),
        max_pe: be16(b, 0x88),
        sections,
    })
}

/// The DDF structure on `src` (a whole disk), if it has one.
pub fn probe(src: &dyn BlockSource) -> Option<DdfDisk> {
    let bs = u64::from(src.sector_size().max(512));
    let len = src.len();
    let anchor_at = len.checked_sub(bs)?;
    let anchor = parse_header(&read_vec(src, anchor_at, 512).ok()?)?;
    if anchor.header_type != 0 {
        return None;
    }
    let last = anchor_at / bs;
    let mut best: Option<(u64, Header)> = None;
    for (lba, ty) in [(anchor.primary_lba, 1u8), (anchor.secondary_lba, 2)] {
        if lba >= last {
            continue;
        }
        let Some(at) = lba.checked_mul(bs) else { continue };
        let Some(h) = read_vec(src, at, 512).ok().and_then(|b| parse_header(&b)) else {
            log::debug!("ddf: header {ty} at block {lba} unreadable or damaged");
            continue;
        };
        if h.header_type != ty || h.guid != anchor.guid {
            continue;
        }
        if best.as_ref().is_none_or(|(_, b)| h.seq > b.seq) {
            best = Some((lba, h));
        }
    }
    let (lba, header) = best?;
    read_structure(src, lba, header, bs)
}

/// The sections a header at block `lba` points at.
fn read_structure(src: &dyn BlockSource, lba: u64, header: Header, bs: u64) -> Option<DdfDisk> {
    let section = |i: usize| -> Option<Vec<u8>> {
        let (off, n) = header.sections[i];
        if n == 0 || off == u32::MAX {
            return None;
        }
        let bytes = u64::from(n).checked_mul(bs)?;
        if bytes > MAX_SECTION {
            return None;
        }
        let at = lba.checked_add(u64::from(off))?.checked_mul(bs)?;
        read_vec(src, at, bytes as usize).ok()
    };
    // Physical disk data: who this disk is.
    let pdd = section(4)?;
    if !checked(&pdd, PD_DATA) {
        log::debug!("ddf: the physical disk data section fails its check");
        return None;
    }
    let pd_guid = guid(&pdd, 8)?;
    let pd_ref = be32(&pdd, 0x20);

    let mut pds = Vec::new();
    if let Some(s) = section(1).filter(|s| checked(s, PD_RECORDS)) {
        let n = usize::from(header.max_pd).min(s.len().saturating_sub(64) / 64);
        for i in 0..n {
            let e = &s[64 + i * 64..128 + i * 64];
            if e[..24].iter().all(|&c| c == 0xff) {
                continue;
            }
            pds.push(PdEntry {
                guid: guid(e, 0)?,
                reference: be32(e, 24),
                pd_type: be16(e, 28),
                state: be16(e, 30),
                configured_size: be64(e, 32),
            });
        }
    } else {
        log::debug!("ddf: the physical disk records fail their check");
        return None;
    }
    let mut vds = Vec::new();
    if let Some(s) = section(2).filter(|s| checked(s, VD_RECORDS)) {
        let n = usize::from(header.max_vd).min(s.len().saturating_sub(64) / 64);
        for i in 0..n {
            let e = &s[64 + i * 64..128 + i * 64];
            if e[..24].iter().all(|&c| c == 0xff) {
                continue;
            }
            let name: Vec<u8> = e[48..64].iter().copied().take_while(|&c| c != 0).collect();
            vds.push(VdEntry {
                guid: guid(e, 0)?,
                number: be16(e, 24),
                vd_type: be32(e, 28),
                state: e[32],
                init: e[33],
                name: String::from_utf8_lossy(&name).trim().to_string(),
            });
        }
    } else {
        log::debug!("ddf: the virtual disk records fail their check");
        return None;
    }
    let mut configs = Vec::new();
    let rec = usize::from(header.config_len).checked_mul(bs as usize)?;
    let max_pe = usize::from(header.max_pe);
    if let Some(s) = section(3)
        && rec >= 512
    {
        for r in s.chunks_exact(rec) {
            if be32(r, 0) != VD_CONFIG {
                continue;
            }
            if !checked(r, VD_CONFIG) {
                log::debug!("ddf: a configuration record fails its check");
                continue;
            }
            let refs_end = 0x200 + max_pe * 4;
            let starts_end = refs_end + max_pe * 8;
            if starts_end > r.len() {
                continue;
            }
            let refs: Vec<u32> = (0..max_pe).map(|i| be32(r, 0x200 + i * 4)).collect();
            let starts: Vec<u64> = (0..max_pe).map(|i| be64(r, refs_end + i * 8)).collect();
            configs.push(VdConfig {
                vd_guid: guid(r, 8)?,
                seq: be32(r, 0x24),
                prim_count: be16(r, 0x40),
                strip_shift: r[0x42],
                prl: r[0x43],
                rlq: r[0x44],
                sec_count: r[0x45],
                sec_seq: r[0x46],
                srl: r[0x47],
                block_count: be64(r, 0x48),
                vd_size: be64(r, 0x50),
                refs,
                starts,
            });
        }
    }
    Some(DdfDisk { header, block: bs, pd_guid, pd_ref, pds, vds, configs })
}

/// GUID bytes as lowercase hex.
pub fn guid_hex(g: &[u8; 24]) -> String {
    g.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_is_not_a_header() {
        assert!(parse_header(&[0u8; 512]).is_none());
        let mut b = vec![0xffu8; 512];
        b[..4].copy_from_slice(&MAGIC.to_be_bytes());
        assert!(parse_header(&b).is_none(), "bad CRC");
        let c = crc(&b);
        b[4..8].copy_from_slice(&c.to_be_bytes());
        assert!(parse_header(&b).is_some());
        assert!(parse_header(&b[..100]).is_none());
    }
}
