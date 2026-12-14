//! Firmware RAID member disks: Intel's IMSM (Matrix Storage / Rapid
//! Storage Technology) and SNIA's DDF, written from the format
//! descriptions independently of `foundling-raid`'s readers. IMSM volumes
//! are laid out with [`crate::raid::layout`] (its fill orders); DDF ones
//! with the DDF specification's own equations for each RAID level and
//! qualifier (section 4.2), so a wrong mapping from DDF qualifiers to md
//! layouts in the reader shows up as a mismatch.

use crate::raid::{MdSpec, Sb, layout};

fn put16le(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}

fn put32le(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes());
}

fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}

fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_be_bytes());
}

// ---------------------------------------------------------------------------
// IMSM

/// One IMSM volume.
#[derive(Debug, Clone)]
pub struct ImsmVolume {
    pub name: String,
    /// 0, 1, 5 or 10.
    pub level: u8,
    /// Disk table indices of its members, in map order.
    pub members: Vec<usize>,
    /// Strip size in bytes.
    pub strip: usize,
    /// What it holds (a whole number of stripes).
    pub data: Vec<u8>,
    /// Where it starts on each member (bytes, a multiple of 512).
    pub start: usize,
    /// `(migr_state, migr_type)`; a second map, the same as the first,
    /// follows when `migr_state` isn't 0.
    pub migration: (u8, u8),
    /// The second map differs from the first (a real migration).
    pub second_map_differs: bool,
    pub map_state: u8,
    /// Map slots flagged as being rebuilt.
    pub rebuilding: Vec<usize>,
    /// Write RAID 10 as level 10 instead of the older "level 1 with four
    /// members".
    pub level_10_field: bool,
}

impl ImsmVolume {
    pub fn new(name: &str, level: u8, members: Vec<usize>, strip: usize, data: Vec<u8>) -> Self {
        Self {
            name: name.into(),
            level,
            members,
            strip,
            data,
            start: 0,
            migration: (0, 0),
            second_map_differs: false,
            map_state: 0,
            rebuilding: Vec::new(),
            level_10_field: false,
        }
    }

    /// The md layout that writes it: RAID 5 is left-asymmetric (parity
    /// from the last disk to the first, data restarting on the first),
    /// RAID 10 two near copies.
    fn md(&self) -> MdSpec {
        let (level, layout) = match self.level {
            0 => (0, 0),
            1 => (1, 0),
            5 => (5, 0),
            10 => (10, 0x102),
            l => panic!("IMSM level {l}"),
        };
        let mut s = MdSpec::new(level, self.members.len(), self.strip, Sb::V12);
        s.layout = layout;
        s
    }

    /// Each member's data area.
    pub fn areas(&self) -> Vec<Vec<u8>> {
        layout(&self.md(), &self.data)
    }
}

/// A set of IMSM disks (one family).
#[derive(Debug, Clone)]
pub struct ImsmSpec {
    pub family: u32,
    pub generation: u32,
    /// One per disk table entry (and per disk written).
    pub serials: Vec<String>,
    pub disk_bytes: usize,
    pub volumes: Vec<ImsmVolume>,
    /// Disk table entries marked failed.
    pub failed: Vec<usize>,
}

/// The MPB, `mpb_size` bytes long (a multiple of 4).
pub fn imsm_mpb(spec: &ImsmSpec) -> Vec<u8> {
    let mut b = vec![0u8; 0xD8];
    b[..24].copy_from_slice(b"Intel Raid ISM Cfg Sig. ");
    b[24..30].copy_from_slice(b"1.3.00");
    put32le(&mut b, 0x28, spec.family);
    put32le(&mut b, 0x2C, spec.generation);
    b[0x38] = spec.serials.len() as u8;
    b[0x39] = spec.volumes.len() as u8;
    put32le(&mut b, 0x40, spec.family);
    let sectors = (spec.disk_bytes / 512) as u64;
    for (i, s) in spec.serials.iter().enumerate() {
        let mut d = [0u8; 48];
        let sb = s.as_bytes();
        let sb = &sb[sb.len().saturating_sub(16)..];
        d[..sb.len()].copy_from_slice(sb);
        put32le(&mut d, 16, sectors as u32);
        put32le(&mut d, 20, i as u32);
        // Configured and usable, or failed.
        put32le(&mut d, 24, if spec.failed.contains(&i) { 0x04 } else { 0x02 | 0x08 });
        put32le(&mut d, 32, (sectors >> 32) as u32);
        b.extend_from_slice(&d);
    }
    for v in &spec.volumes {
        let n = v.members.len();
        let areas = v.areas();
        let per = areas[0].len();
        let mut dev = vec![0u8; 0x50 + 0x20];
        let name = v.name.as_bytes();
        dev[..name.len().min(16)].copy_from_slice(&name[..name.len().min(16)]);
        let size = (v.data.len() / 512) as u64;
        put32le(&mut dev, 0x10, size as u32);
        put32le(&mut dev, 0x14, (size >> 32) as u32);
        dev[0x50 + 8] = v.migration.0;
        dev[0x50 + 9] = v.migration.1;
        b.extend_from_slice(&dev);
        let maps = if v.migration.0 != 0 { 2 } else { 1 };
        for m in 0..maps {
            let mut map = vec![0u8; 0x30 + 4 * n];
            let pba = (v.start / 512) as u64;
            let bpm = (per / 512) as u64;
            let stripes = per.checked_div(v.strip).unwrap_or(0) as u64;
            put32le(&mut map, 0, pba as u32);
            put32le(&mut map, 4, bpm as u32);
            put32le(&mut map, 8, stripes as u32);
            put16le(&mut map, 0x0C, (v.strip / 512) as u16);
            map[0x0E] = if m == 0 { v.map_state } else { 2 };
            map[0x0F] = match v.level {
                10 if !v.level_10_field => 1,
                l => l,
            };
            map[0x10] = n as u8;
            map[0x11] = if v.level == 10 { 2 } else { 1 };
            map[0x12] = 0xff;
            map[0x13] = 1;
            put32le(&mut map, 0x14, (pba >> 32) as u32);
            put32le(&mut map, 0x18, (bpm >> 32) as u32);
            put32le(&mut map, 0x1C, (stripes >> 32) as u32);
            if m == 1 && v.second_map_differs {
                put16le(&mut map, 0x0C, (v.strip / 512 * 2) as u16);
            }
            for (k, &d) in v.members.iter().enumerate() {
                let flag = if m == 0 && v.rebuilding.contains(&k) { 1u32 << 24 } else { 0 };
                put32le(&mut map, 0x30 + 4 * k, d as u32 | flag);
            }
            b.extend_from_slice(&map);
        }
    }
    let size = b.len();
    put32le(&mut b, 0x24, size as u32);
    // The sum of all 32-bit words, the checksum word left out.
    let mut sum = 0u32;
    for (i, w) in b.as_chunks::<4>().0.iter().enumerate() {
        if i != 8 {
            sum = sum.wrapping_add(u32::from_le_bytes(*w));
        }
    }
    put32le(&mut b, 0x20, sum);
    b
}

/// Put an MPB on a disk image: its first 512 bytes in the second-to-last
/// sector, the rest in the sectors just before it.
pub fn place_mpb(disk: &mut [u8], mpb: &[u8]) {
    let len = disk.len();
    let anchor = len - 1024;
    let first = mpb.len().min(512);
    disk[anchor..anchor + 512].fill(0);
    disk[anchor..anchor + first].copy_from_slice(&mpb[..first]);
    if mpb.len() > 512 {
        let rest = &mpb[512..];
        let sectors = rest.len().div_ceil(512);
        let at = anchor - sectors * 512;
        disk[at..at + sectors * 512].fill(0);
        disk[at..at + rest.len()].copy_from_slice(rest);
    }
}

/// The member disks, disk `i` being disk table entry `i`.
pub fn imsm_disks(spec: &ImsmSpec) -> Vec<Vec<u8>> {
    let mpb = imsm_mpb(spec);
    let mut disks = vec![vec![0u8; spec.disk_bytes]; spec.serials.len()];
    for v in &spec.volumes {
        for (k, area) in v.areas().into_iter().enumerate() {
            let d = v.members[k];
            assert!(v.start + area.len() + (1 << 20) <= spec.disk_bytes, "the volume runs into the metadata");
            disks[d][v.start..v.start + area.len()].copy_from_slice(&area);
        }
    }
    for d in &mut disks {
        place_mpb(d, &mpb);
    }
    disks
}

// ---------------------------------------------------------------------------
// DDF

pub const DDF_MAX_PD: u16 = 15;
pub const DDF_MAX_VD: u16 = 15;
pub const DDF_MAX_PARTITIONS: u16 = 3;
pub const DDF_MAX_PE: u16 = 16;
/// Blocks per configuration record: 1 + ROUNDUP(16 × 12 / 512).
pub const DDF_CONFIG_LEN: u16 = 2;

/// One basic virtual disk (or one part of a VD with a secondary level).
#[derive(Debug, Clone)]
pub struct DdfVd {
    pub guid: [u8; 24],
    pub name: String,
    /// Primary RAID level and qualifier (DDF section 4).
    pub prl: u8,
    pub rlq: u8,
    /// Strip size 512 << this.
    pub strip_shift: u8,
    /// Disk indices of its extents, in order.
    pub members: Vec<usize>,
    /// Where each extent starts (blocks).
    pub start: u64,
    pub data: Vec<u8>,
    pub state: u8,
    pub init: u8,
    /// (secondary element count, this one's place, secondary level).
    pub secondary: (u8, u8, u8),
    /// The whole VD's size in blocks (for one with a secondary level:
    /// all its parts); `None`: this part's data.
    pub vd_blocks: Option<u64>,
    /// The record's sequence number.
    pub seq: u32,
}

impl DdfVd {
    pub fn new(guid: [u8; 24], prl: u8, rlq: u8, members: Vec<usize>, strip_shift: u8, data: Vec<u8>) -> Self {
        Self {
            guid,
            name: "Data".into(),
            prl,
            rlq,
            strip_shift,
            members,
            start: 0,
            data,
            state: 0,
            init: 2,
            secondary: (1, 0, 0),
            vd_blocks: None,
            seq: 1,
        }
    }

    pub fn strip(&self) -> usize {
        512 << self.strip_shift
    }

    /// Each extent's contents, by the specification's equations.
    pub fn extents(&self) -> Vec<Vec<u8>> {
        ddf_layout(self.prl, self.rlq, self.members.len(), self.strip(), &self.data)
    }
}

/// `data` laid out on `n` extents with strips of `l` bytes, as DDF's
/// section 4.2 writes each level: `virtual_block(x) = extent_block(k, i, j)`.
pub fn ddf_layout(prl: u8, rlq: u8, n: usize, l: usize, data: &[u8]) -> Vec<Vec<u8>> {
    let strips: Vec<&[u8]> = data.chunks(l).collect();
    let put = |out: &mut Vec<Vec<u8>>, i: usize, j: usize, s: &[u8]| {
        if out[i].len() < (j + 1) * l {
            out[i].resize((j + 1) * l, 0);
        }
        out[i][j * l..j * l + s.len()].copy_from_slice(s);
    };
    let mut out = vec![Vec::new(); n];
    match prl {
        // RAID-0: strip C on extent C mod N, stripe C / N.
        0x00 => {
            for (c, s) in strips.iter().enumerate() {
                put(&mut out, c % n, c / n, s);
            }
        }
        // RAID-1: every block on every extent.
        0x01 => out = vec![data.to_vec(); n],
        // RAID-4 (Eq. 6–9) and RAID-5 (Eq. 10–21).
        0x04 | 0x05 => {
            let dd = n - 1;
            assert_eq!(strips.len() % dd, 0);
            for j in 0..strips.len() / dd {
                let p = match (prl, rlq) {
                    (0x04, 0) => 0,
                    (0x04, _) => n - 1,
                    (_, 0) => j % n,
                    _ => (n - 1) - j % n,
                };
                let mut parity = vec![0u8; l];
                for k in 0..dd {
                    let s = strips[j * dd + k];
                    let i = match (prl, rlq) {
                        (0x04, 0) => k + 1,
                        (0x04, _) => k,
                        (_, 3) => (k + p + 1) % n,
                        _ if k < p => k,
                        _ => k + 1,
                    };
                    put(&mut out, i, j, s);
                    for (a, b) in parity.iter_mut().zip(s.iter()) {
                        *a ^= b;
                    }
                }
                put(&mut out, p, j, &parity);
            }
        }
        // RAID-6 rotating parity 0 / N with data restart (Eq. 59–67,
        // 72–79): P the XOR, Q the sum over the extents of GFILOG(i) times
        // extent i's strip (P's and Q's left out).
        0x06 => {
            let dd = n - 2;
            assert_eq!(strips.len() % dd, 0);
            for j in 0..strips.len() / dd {
                let p = match rlq {
                    1 => j % n,
                    2 => (n - 1) - (j + 1) % n,
                    q => panic!("DDF RAID 6 qualifier {q}"),
                };
                let q = (1 + p) % n;
                let mut pb = vec![0u8; l];
                let mut qb = vec![0u8; l];
                for k in 0..dd {
                    let i = if k < p { if p + 2 > n { k + (p + 2) % n } else { k } } else { k + 2 };
                    let s = strips[j * dd + k];
                    put(&mut out, i, j, s);
                    let g = gfilog(i);
                    for (b, &x) in s.iter().enumerate() {
                        pb[b] ^= x;
                        qb[b] ^= gf_mul(g, x);
                    }
                }
                put(&mut out, p, j, &pb);
                put(&mut out, q, j, &qb);
            }
        }
        // RAID-5E (Eq. 22–36): RAID-5 with the same qualifier, then hot
        // space at the end of every extent (junk: nothing reads it).
        0x15 => {
            out = ddf_layout(0x05, rlq, n, l, data);
            let hot = (out[0].len() / (n - 1)).next_multiple_of(l).max(l);
            for (i, e) in out.iter_mut().enumerate() {
                e.extend((0..hot).map(|b| 0xE5 ^ (b as u8) ^ (i as u8)));
            }
        }
        // RAID-5EE (Eq. 37–54 and the errata): N−2 data strips, parity and
        // a hot spare strip in every stripe.
        0x25 => {
            let dd = n - 2;
            assert_eq!(strips.len() % dd, 0);
            for j in 0..strips.len() / dd {
                let (p, h) = match rlq {
                    0 => (j % n, (j % n + 1) % n),
                    2 | 3 => ((n - 1) - j % n, ((n - 1) - j % n + n - 1) % n),
                    q => panic!("DDF RAID 5EE qualifier {q}"),
                };
                let mut pb = vec![0u8; l];
                for k in 0..dd {
                    let i = match rlq {
                        0 if k < p && k < h => k,
                        0 if k < p => k + 1,
                        0 => k + 2,
                        2 if k < h && k < p => k,
                        2 if k < h => k + 1,
                        2 => k + 2,
                        _ => (k + p + 1) % n,
                    };
                    let s = strips[j * dd + k];
                    put(&mut out, i, j, s);
                    for (b, &x) in s.iter().enumerate() {
                        pb[b] ^= x;
                    }
                }
                put(&mut out, p, j, &pb);
                let junk: Vec<u8> = (0..l).map(|b| 0xEE ^ (b as u8) ^ (j as u8)).collect();
                put(&mut out, h, j, &junk);
            }
        }
        // RAID-1E: adjacent (Eq. 55–56) or offset (Eq. 57–58) stripe mirroring.
        0x11 => {
            for (c, s) in strips.iter().enumerate() {
                if rlq == 0 {
                    put(&mut out, (2 * c) % n, (2 * c) / n, s);
                    put(&mut out, (2 * c + 1) % n, (2 * c + 1) / n, s);
                } else {
                    put(&mut out, c % n, (c / n) * 2, s);
                    put(&mut out, (c + 1) % n, (c / n) * 2 + 1, s);
                }
            }
        }
        // Concatenation: head to tail, equal parts.
        0x1F | 0x0F => {
            assert_eq!(data.len() % n, 0);
            out = data.chunks(data.len() / n).map(<[u8]>::to_vec).collect();
        }
        p => panic!("DDF level {p:#x}"),
    }
    let longest = out.iter().map(Vec::len).max().unwrap_or(0);
    for e in &mut out {
        e.resize(longest, 0);
    }
    out
}

/// DDF's GFILOG (section 4.2.19.2.1, Table 10): the field's elements from
/// the polynomial 0x11D, GFILOG(0) = 1.
pub fn gfilog(i: usize) -> u8 {
    GF_TABLES.0[i % 255]
}

/// GFILOG for 0–254, then GFLOG for 0–255 (GFLOG(0), undefined, as 0).
const GF_TABLES: ([u8; 255], [u8; 256]) = {
    let mut ilog = [0u8; 255];
    let mut log = [0u8; 256];
    let mut x = 1u16;
    let mut i = 0;
    while i < 255 {
        ilog[i] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11D;
        }
        i += 1;
    }
    (ilog, log)
};

/// DDF's GFLOG (Table 11), the inverse of [`gfilog`].
fn gflog(a: u8) -> usize {
    assert!(a != 0, "GFLOG(0) is undefined");
    usize::from(GF_TABLES.1[usize::from(a)])
}

/// Galois field multiplication as DDF defines it (Eq. 71):
/// GFILOG(MOD(GFLOG(a) + GFLOG(b), 0xFF)), and 0 when either is 0.
pub fn gf_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 { 0 } else { gfilog((gflog(a) + gflog(b)) % 255) }
}

/// The data of a VD whose secondary level is spanned (or striped) split
/// into its basic VDs (DDF 1.2 Eq. 92–97): stripe `j` holds strip `j` of
/// every part that has more than `j` strips, in part order; part `i`'s
/// strips are `parts[i].0` bytes and it has `parts[i].1` of them.
pub fn ddf_spanned_split(parts: &[(usize, usize)], data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = vec![Vec::new(); parts.len()];
    let mut at = 0;
    let most = parts.iter().map(|p| p.1).max().unwrap_or(0);
    for j in 0..most {
        for (i, &(l, strips)) in parts.iter().enumerate() {
            if j < strips {
                out[i].extend_from_slice(&data[at..at + l]);
                at += l;
            }
        }
    }
    assert_eq!(at, data.len(), "the data fills the parts exactly");
    out
}

/// A DDF configuration over several disks.
#[derive(Debug, Clone)]
pub struct DdfSpec {
    /// The configuration's (DDF header) GUID.
    pub guid: [u8; 24],
    /// Header sequence number, per disk.
    pub seq: Vec<u32>,
    pub disk_bytes: usize,
    pub vds: Vec<DdfVd>,
    /// `PD_State` per disk (0x01 online; 0x02 failed, 0x04 rebuilding…).
    pub pd_state: Vec<u16>,
    /// Leave out the secondary header.
    pub no_secondary: bool,
}

impl DdfSpec {
    pub fn new(disks: usize, disk_bytes: usize, vds: Vec<DdfVd>) -> Self {
        let mut guid = [b' '; 24];
        guid[..16].copy_from_slice(b"FOUNDLNGtestcfg1");
        Self { guid, seq: vec![7; disks], disk_bytes, vds, pd_state: vec![1; disks], no_secondary: false }
    }

    pub fn pd_guid(i: usize) -> [u8; 24] {
        let mut g = [b' '; 24];
        g[..3].copy_from_slice(b"ATA");
        let s = format!("SERIAL{i:014}");
        g[4..24].copy_from_slice(s.as_bytes());
        g
    }

    pub fn pd_ref(i: usize) -> u32 {
        0x5100_0000 + i as u32 * 0x111
    }
}

/// Set the CRC of a structure: CRC-32 over it with the CRC field as 0xFFFFFFFF.
pub fn ddf_seal(b: &mut [u8]) {
    b[4..8].fill(0xff);
    let c = crc32fast::hash(b);
    put32(b, 4, c);
}

/// The member disks.
pub fn ddf_disks(spec: &DdfSpec) -> Vec<Vec<u8>> {
    let n = spec.seq.len();
    let blocks = (spec.disk_bytes / 512) as u64;
    let primary = blocks - 64;
    let secondary = blocks - 32;
    // Section offsets from a header: controller 1, PD records 2 (2 blocks),
    // VD records 4 (2), configuration records 6 (2 × 4), PD data 14 (1).
    let sections: [(u32, u32); 5] =
        [(1, 1), (2, 2), (4, 2), (6, u32::from(DDF_CONFIG_LEN) * (u32::from(DDF_MAX_PARTITIONS) + 1)), (14, 1)];
    let mut disks = vec![vec![0u8; spec.disk_bytes]; n];
    // Data.
    for vd in &spec.vds {
        for (k, e) in vd.extents().into_iter().enumerate() {
            let d = vd.members[k];
            let at = vd.start as usize * 512;
            assert!(at + e.len() <= (primary as usize) * 512, "the data runs into the DDF area");
            disks[d][at..at + e.len()].copy_from_slice(&e);
        }
    }
    for (d, disk) in disks.iter_mut().enumerate() {
        let header = |ty: u8, lba: u64| {
            let mut h = vec![0xffu8; 512];
            put32(&mut h, 0, 0xDE11_DE11);
            h[8..32].copy_from_slice(&spec.guid);
            h[0x20..0x28].copy_from_slice(b"01.02.00");
            put32(&mut h, 0x28, if ty == 0 { u32::MAX } else { spec.seq[d] });
            put32(&mut h, 0x2C, 0x2000_0000);
            h[0x30] = if ty == 0 { 0xff } else { 0 };
            h[0x31] = 0;
            h[0x32] = 0;
            put64(&mut h, 0x60, primary);
            put64(&mut h, 0x68, if spec.no_secondary { u64::MAX } else { secondary });
            h[0x70] = ty;
            put32(&mut h, 0x74, 32768);
            put64(&mut h, 0x78, primary.saturating_sub(32768));
            put16(&mut h, 0x80, DDF_MAX_PD);
            put16(&mut h, 0x82, DDF_MAX_VD);
            put16(&mut h, 0x84, DDF_MAX_PARTITIONS);
            put16(&mut h, 0x86, DDF_CONFIG_LEN);
            put16(&mut h, 0x88, DDF_MAX_PE);
            for (i, (o, l)) in sections.iter().enumerate() {
                put32(&mut h, 0xC0 + i * 8, *o);
                put32(&mut h, 0xC4 + i * 8, *l);
            }
            for i in 5..8 {
                put32(&mut h, 0xC0 + i * 8, u32::MAX);
                put32(&mut h, 0xC4 + i * 8, 0);
            }
            let _ = lba;
            ddf_seal(&mut h);
            h
        };
        // Controller data.
        let mut ctl = vec![0xffu8; 512];
        put32(&mut ctl, 0, 0xAD11_1111);
        ctl[8..32].copy_from_slice(b"FOUNDLNG    testctrl0001");
        ddf_seal(&mut ctl);
        // Physical disk records.
        let mut pdr = vec![0xffu8; 1024];
        put32(&mut pdr, 0, 0x2222_2222);
        put16(&mut pdr, 8, n as u16);
        put16(&mut pdr, 10, DDF_MAX_PD);
        for (i, &state) in spec.pd_state.iter().enumerate().take(n) {
            let e = 64 + i * 64;
            pdr[e..e + 24].copy_from_slice(&DdfSpec::pd_guid(i));
            put32(&mut pdr, e + 24, DdfSpec::pd_ref(i));
            put16(&mut pdr, e + 28, 0x3002); // SATA, in a VD
            put16(&mut pdr, e + 30, state);
            put64(&mut pdr, e + 32, primary.saturating_sub(32768));
            pdr[e + 40..e + 58].fill(0);
        }
        ddf_seal(&mut pdr);
        // Virtual disk records.
        let mut vdr = vec![0xffu8; 1024];
        put32(&mut vdr, 0, 0xDDDD_DDDD);
        let mut listed: Vec<[u8; 24]> = Vec::new();
        for vd in &spec.vds {
            if !listed.contains(&vd.guid) {
                listed.push(vd.guid);
            }
        }
        put16(&mut vdr, 8, listed.len() as u16);
        put16(&mut vdr, 10, DDF_MAX_VD);
        for (i, g) in listed.iter().enumerate() {
            let vd = spec.vds.iter().find(|v| v.guid == *g).expect("vd");
            let e = 64 + i * 64;
            vdr[e..e + 24].copy_from_slice(g);
            put16(&mut vdr, e + 24, i as u16);
            put32(&mut vdr, e + 28, 0);
            vdr[e + 32] = vd.state;
            vdr[e + 33] = vd.init;
            vdr[e + 48..e + 64].fill(0);
            let name = vd.name.as_bytes();
            vdr[e + 48..e + 48 + name.len().min(16)].copy_from_slice(&name[..name.len().min(16)]);
        }
        ddf_seal(&mut vdr);
        // Configuration records: one per VD part this disk is in.
        let rec = usize::from(DDF_CONFIG_LEN) * 512;
        let mut cfg = vec![0xffu8; rec * (usize::from(DDF_MAX_PARTITIONS) + 1)];
        for (slot, vd) in spec.vds.iter().filter(|v| v.members.contains(&d)).enumerate() {
            let r = &mut cfg[slot * rec..(slot + 1) * rec];
            put32(r, 0, 0xEEEE_EEEE);
            r[8..32].copy_from_slice(&vd.guid);
            put32(r, 0x20, 0x2000_0000);
            put32(r, 0x24, vd.seq);
            put16(r, 0x40, vd.members.len() as u16);
            r[0x42] = vd.strip_shift;
            r[0x43] = vd.prl;
            r[0x44] = vd.rlq;
            r[0x45] = vd.secondary.0;
            r[0x46] = vd.secondary.1;
            r[0x47] = vd.secondary.2;
            let ext = vd.extents()[0].len() as u64 / 512;
            put64(r, 0x48, ext);
            put64(r, 0x50, vd.vd_blocks.unwrap_or(vd.data.len() as u64 / 512));
            let pe = usize::from(DDF_MAX_PE);
            for (k, &m) in vd.members.iter().enumerate() {
                put32(r, 0x200 + k * 4, DdfSpec::pd_ref(m));
                put64(r, 0x200 + pe * 4 + k * 8, vd.start);
            }
            ddf_seal(r);
        }
        // Physical disk data.
        let mut pdd = vec![0xffu8; 512];
        put32(&mut pdd, 0, 0x3333_3333);
        pdd[8..32].copy_from_slice(&DdfSpec::pd_guid(d));
        put32(&mut pdd, 0x20, DdfSpec::pd_ref(d));
        pdd[0x24] = 0;
        pdd[0x25] = 0;
        ddf_seal(&mut pdd);

        let mut write = |lba: u64, b: &[u8]| {
            let at = lba as usize * 512;
            disk[at..at + b.len()].copy_from_slice(b);
        };
        let heads: Vec<(u8, u64)> =
            if spec.no_secondary { vec![(1, primary)] } else { vec![(1, primary), (2, secondary)] };
        for (ty, base) in heads {
            write(base, &header(ty, base));
            write(base + u64::from(sections[0].0), &ctl);
            write(base + u64::from(sections[1].0), &pdr);
            write(base + u64::from(sections[2].0), &vdr);
            write(base + u64::from(sections[3].0), &cfg);
            write(base + u64::from(sections[4].0), &pdd);
        }
        write(blocks - 1, &header(0, blocks - 1));
    }
    disks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddf_raid5_qualifiers_follow_the_equations() {
        // Rotating parity N with data continuation on 3 extents, strips of
        // one byte: stripe 0 parity on extent 2, data on 0, 1; stripe 1
        // parity on 1, data continues on 2 then 0.
        let e = ddf_layout(0x05, 3, 3, 1, &[1, 2, 3, 4]);
        assert_eq!(e[2][0], 1 ^ 2);
        assert_eq!((e[0][0], e[1][0]), (1, 2));
        assert_eq!((e[2][1], e[0][1], e[1][1]), (3, 4, 3 ^ 4));
        // Rotating parity 0 with data restart: stripe 0 parity on extent 0.
        let e = ddf_layout(0x05, 0, 3, 1, &[1, 2, 3, 4]);
        assert_eq!((e[0][0], e[1][0], e[2][0]), (1 ^ 2, 1, 2));
        assert_eq!((e[0][1], e[1][1], e[2][1]), (3, 3 ^ 4, 4));
    }

    #[test]
    fn ddf_galois_field_matches_the_tables() {
        // Table 10 and 11's examples, and Eq. 71's.
        assert_eq!((gfilog(0x8C), gfilog(0x21), gfilog(8)), (0x84, 0x27, 0x1D));
        assert_eq!((gflog(0x01), gflog(0xF9), gflog(0x94)), (0, 0xD6, 0x26));
        assert_eq!((gf_mul(0x33, 0x44), gf_mul(0x08, 0x54)), (0x90, 0x9A));
    }

    #[test]
    fn ddf_raid5ee_follows_the_errata_figure() {
        // Figure 17 (as corrected): 5 extents, RLQ 3; stripe 0 data on
        // 0, 1, 2, spare on 3, parity on 4; stripe 1 data on 4, 0, 1.
        let data: Vec<u8> = (1..=6).collect();
        let e = ddf_layout(0x25, 3, 5, 1, &data);
        assert_eq!((e[0][0], e[1][0], e[2][0], e[4][0]), (1, 2, 3, 1 ^ 2 ^ 3));
        assert_eq!((e[4][1], e[0][1], e[1][1], e[3][1]), (4, 5, 6, 4 ^ 5 ^ 6));
    }
}
