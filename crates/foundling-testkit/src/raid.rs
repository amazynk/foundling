//! Linux software RAID (md) members, written from the superblock format
//! descriptions (`md_p.h`, the Linux RAID wiki) and the RAID layouts as
//! people describe them ("parity rotates from the last disk to the first,
//! data starts on the disk after it"), independently of
//! `foundling-raid`'s arithmetic: a misreading in one shows up as a
//! mismatch with the other.

/// Where the superblock goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sb {
    V090,
    V10,
    V11,
    V12,
}

/// What array to write.
#[derive(Debug, Clone)]
pub struct MdSpec {
    /// -1 linear, 0, 1, 4, 5, 6, 10.
    pub level: i32,
    /// RAID 5/6: 0 left-asymmetric, 1 right-asymmetric, 2 left-symmetric,
    /// 3 right-symmetric. RAID 10: near copies | far copies << 8 | offset << 16.
    pub layout: u32,
    pub chunk: usize,
    pub disks: usize,
    pub sb: Sb,
    pub uuid: [u8; 16],
    pub name: String,
    pub events: u64,
}

impl MdSpec {
    pub fn new(level: i32, disks: usize, chunk: usize, sb: Sb) -> Self {
        let layout = match level {
            5 | 6 => 2,
            10 => 2, // near=2
            _ => 0,
        };
        Self { level, layout, chunk, disks, sb, uuid: *b"\x3a\x91NAS-test-array", name: "nas:2".into(), events: 1234 }
    }
}

/// GF(2⁸) multiply, bit by bit (0x11d).
fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1d;
        }
        b >>= 1;
    }
    p
}

fn gpow2(n: usize) -> u8 {
    let mut x = 1u8;
    for _ in 0..n {
        x = gmul(x, 2);
    }
    x
}

/// Per-member data areas for `data` laid out as `spec` says. Returns the
/// data areas and the bytes each holds.
pub fn layout(spec: &MdSpec, data: &[u8]) -> Vec<Vec<u8>> {
    let n = spec.disks;
    let c = spec.chunk;
    let chunks: Vec<&[u8]> = data.chunks(c.max(1)).collect();
    match spec.level {
        1 => vec![data.to_vec(); n],
        0 => {
            assert_eq!(data.len() % (c * n), 0);
            let rows = data.len() / c / n;
            let mut out = vec![vec![0u8; rows * c]; n];
            for (i, ch) in chunks.iter().enumerate() {
                let (disk, row) = (i % n, i / n);
                out[disk][row * c..row * c + c].copy_from_slice(ch);
            }
            out
        }
        -1 => {
            assert_eq!(data.len() % n, 0);
            data.chunks(data.len() / n).map(<[u8]>::to_vec).collect()
        }
        10 => {
            let near = (spec.layout & 0xff) as usize;
            let far = ((spec.layout >> 8) & 0xff) as usize;
            let offset = spec.layout & (1 << 16) != 0;
            if far == 1 {
                // Each chunk written `near` times, the copies filling the
                // disks row by row.
                assert_eq!((chunks.len() * near) % n, 0);
                let rows = chunks.len() * near / n;
                let mut out = vec![vec![0u8; rows * c]; n];
                for (i, ch) in chunks.iter().enumerate() {
                    for j in 0..near {
                        let slot = i * near + j;
                        let (disk, row) = (slot % n, slot / n);
                        out[disk][row * c..row * c + c].copy_from_slice(ch);
                    }
                }
                out
            } else {
                assert_eq!(near, 1, "far/offset copies with near copies too aren't written");
                assert_eq!(chunks.len() % n, 0);
                let rows = chunks.len() / n;
                let mut out = vec![vec![0u8; rows * far * c]; n];
                for (i, ch) in chunks.iter().enumerate() {
                    for f in 0..far {
                        // Each copy on the next disk along; "far" copies in
                        // their own section further in, "offset" copies in
                        // the rows right after.
                        let disk = (i + f) % n;
                        let row = if offset { (i / n) * far + f } else { f * rows + i / n };
                        out[disk][row * c..row * c + c].copy_from_slice(ch);
                    }
                }
                out
            }
        }
        4..=6 => parity_layout(spec, &chunks),
        l => panic!("level {l}"),
    }
}

fn parity_layout(spec: &MdSpec, chunks: &[&[u8]]) -> Vec<Vec<u8>> {
    let n = spec.disks;
    let c = spec.chunk;
    let q = usize::from(spec.level == 6);
    let dd = n - 1 - q;
    assert_eq!(chunks.len() % dd, 0);
    let stripes = chunks.len() / dd;
    let mut out = vec![vec![0u8; stripes * c]; n];
    // RAID 6 layouts 16–20 ("RAID 5 with Q on the last device", what md
    // makes of a RAID 5 it takes over as RAID 6): the RAID 5 layout
    // `layout - 16` (20: parity on the first disk) on the first n−1 disks,
    // Q on the last.
    let six = spec.level == 6 && (16..=20).contains(&spec.layout);
    let lay = if six { spec.layout - 16 } else { spec.layout };
    let m = if six { n - 1 } else { n };
    for s in 0..stripes {
        // Where parity goes: "left" layouts start on the last disk and move
        // left, "right" ones start on the first and move right.
        let left = matches!(lay, 0 | 2);
        let symmetric = matches!(lay, 2 | 3);
        let p = if spec.level == 4 {
            n - 1
        } else if six && lay == 4 {
            0
        } else if left {
            m - 1 - (s % m)
        } else {
            s % m
        };
        let qd = if six { n - 1 } else { (p + 1) % n };
        // The disks data fills: symmetric layouts start right after the
        // parity and wrap round; asymmetric ones go from disk 0 up,
        // stepping over parity.
        let order: Vec<usize> = if spec.level == 4 {
            (0..n - 1).collect()
        } else if six && symmetric {
            (1..m).map(|k| (p + k) % m).collect()
        } else if six {
            (0..m).filter(|&d| d != p).collect()
        } else if symmetric {
            (1 + q..n).map(|k| (p + k) % n).collect()
        } else {
            (0..n).filter(|&d| d != p && (q == 0 || d != qd)).collect()
        };
        // Q's coefficients count the data disks from the one after Q.
        let walk: Vec<usize> = (1..=n).map(|k| (qd + k) % n).filter(|&d| d != p && d != qd).collect();
        let mut pbuf = vec![0u8; c];
        let mut qbuf = vec![0u8; c];
        for (k, &disk) in order.iter().enumerate() {
            let ch = chunks[s * dd + k];
            out[disk][s * c..s * c + c].copy_from_slice(ch);
            let g = if q == 1 { gpow2(walk.iter().position(|&d| d == disk).unwrap()) } else { 0 };
            for (i, &b) in ch.iter().enumerate() {
                pbuf[i] ^= b;
                qbuf[i] ^= gmul(b, g);
            }
        }
        out[p][s * c..s * c + c].copy_from_slice(&pbuf);
        if q == 1 {
            out[qd][s * c..s * c + c].copy_from_slice(&qbuf);
        }
    }
    out
}

/// Data offset used for 1.1 and 1.2 members.
pub const DATA_OFFSET: usize = 128 << 10;

/// Whole member devices (data area plus superblock) for `data`.
pub fn members(spec: &MdSpec, data: &[u8]) -> Vec<Vec<u8>> {
    layout(spec, data)
        .into_iter()
        .enumerate()
        .map(|(role, area)| member(spec, role as u32, &area, area.len()))
        .collect()
}

/// One member device holding `area` in place `role`; `dev_bytes` is the
/// size every member contributes.
pub fn member(spec: &MdSpec, role: u32, area: &[u8], dev_bytes: usize) -> Vec<u8> {
    member_with(spec, role, area, dev_bytes, &Extra::default())
}

/// Superblock fields beyond a plain, in-sync member.
#[derive(Debug, Clone, Copy, Default)]
pub struct Extra {
    /// The member is being rebuilt; this many bytes of its data area are
    /// done (1.x only: feature bit 2, `recovery_offset`).
    pub recovery: Option<usize>,
    /// A reshape is under way.
    pub reshape: Option<ReshapeSb>,
}

/// The reshape fields of a superblock (`md_p.h`: `new_level`,
/// `reshape_position`, `delta_disks`, `new_layout`, `new_chunk`,
/// `new_offset`; the 0.90 "minor 91" words).
#[derive(Debug, Clone, Copy)]
pub struct ReshapeSb {
    /// Bytes of the array.
    pub position: usize,
    pub new_level: i32,
    pub delta_disks: i32,
    pub new_layout: u32,
    /// Bytes.
    pub new_chunk: usize,
    /// Bytes, from the data offset (1.x only).
    pub new_offset: i64,
    pub backwards: bool,
}

/// [`member`] with extra superblock fields.
pub fn member_with(spec: &MdSpec, role: u32, area: &[u8], dev_bytes: usize, extra: &Extra) -> Vec<u8> {
    match spec.sb {
        Sb::V11 | Sb::V12 => {
            let mut dev = vec![0u8; DATA_OFFSET + area.len() + 4096];
            dev[DATA_OFFSET..DATA_OFFSET + area.len()].copy_from_slice(area);
            let at = if spec.sb == Sb::V11 { 0 } else { 4096 };
            let sb = v1(spec, role, DATA_OFFSET, area.len(), at, dev_bytes, extra);
            dev[at..at + sb.len()].copy_from_slice(&sb);
            dev
        }
        Sb::V10 => {
            let len = (area.len() + (64 << 10)).next_multiple_of(4096);
            let mut dev = vec![0u8; len];
            dev[..area.len()].copy_from_slice(area);
            let at = ((len / 512 - 16) & !7) * 512;
            let sb = v1(spec, role, 0, area.len(), at, dev_bytes, extra);
            dev[at..at + sb.len()].copy_from_slice(&sb);
            dev
        }
        Sb::V090 => {
            let len = area.len().next_multiple_of(64 << 10) + (64 << 10);
            let mut dev = vec![0u8; len];
            dev[..area.len()].copy_from_slice(area);
            let at = ((len / 512) & !127) * 512 - (64 << 10);
            let sb = v090(spec, role, dev_bytes, extra);
            dev[at..at + 4096].copy_from_slice(&sb);
            dev
        }
    }
}

fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

/// A 1.x superblock.
fn v1(
    spec: &MdSpec,
    role: u32,
    data_offset: usize,
    data: usize,
    at: usize,
    dev_bytes: usize,
    extra: &Extra,
) -> Vec<u8> {
    // While shrinking, the disks leaving keep places past the new count.
    let places = (spec.disks as i64 - extra.reshape.map_or(0, |r| i64::from(r.delta_disks.min(0)))) as usize;
    let max_dev = places.max(4);
    let mut b = vec![0u8; 256 + max_dev * 2];
    put32(&mut b, 0, 0xa92b_4efc);
    put32(&mut b, 4, 1);
    b[16..32].copy_from_slice(&spec.uuid);
    let name = spec.name.as_bytes();
    b[32..32 + name.len().min(32)].copy_from_slice(&name[..name.len().min(32)]);
    put64(&mut b, 64, 1_700_000_000);
    put32(&mut b, 72, spec.level as u32);
    put32(&mut b, 76, spec.layout);
    put64(&mut b, 80, (dev_bytes / 512) as u64);
    put32(&mut b, 88, (spec.chunk / 512) as u32);
    put32(&mut b, 92, spec.disks as u32);
    put64(&mut b, 128, (data_offset / 512) as u64);
    put64(&mut b, 136, (data / 512) as u64);
    put64(&mut b, 144, (at / 512) as u64);
    put32(&mut b, 160, role);
    put64(&mut b, 192, 1_700_000_100 + spec.events);
    put64(&mut b, 200, spec.events);
    put32(&mut b, 220, max_dev as u32);
    // Feature map (offset 8): 2 recovery offset, 4 reshape active,
    // 32 reshape backwards, 64 new offset.
    let mut feature = 0u32;
    if let Some(r) = extra.recovery {
        feature |= 2;
        put64(&mut b, 0x98, (r / 512) as u64);
    }
    if let Some(r) = extra.reshape {
        feature |= 4;
        put32(&mut b, 0x64, r.new_level as u32);
        put64(&mut b, 0x68, (r.position / 512) as u64);
        put32(&mut b, 0x70, r.delta_disks as u32);
        put32(&mut b, 0x74, r.new_layout);
        put32(&mut b, 0x78, (r.new_chunk / 512) as u32);
        if r.new_offset != 0 {
            feature |= 64;
            put32(&mut b, 0x7C, (r.new_offset / 512) as i32 as u32);
        }
        if r.backwards {
            feature |= 32;
        }
    }
    put32(&mut b, 8, feature);
    for i in 0..max_dev {
        let r: u16 = if i < places { i as u16 } else { 0xffff };
        b[256 + i * 2..258 + i * 2].copy_from_slice(&r.to_le_bytes());
    }
    // The sum of the little-endian words, folded once.
    let mut sum: u64 = 0;
    for w in b.chunks(4) {
        sum += u64::from(if w.len() == 4 {
            u32::from_le_bytes([w[0], w[1], w[2], w[3]])
        } else {
            u32::from(u16::from_le_bytes([w[0], w[1]]))
        });
    }
    let csum = ((sum & 0xffff_ffff) + (sum >> 32)) as u32;
    put32(&mut b, 216, csum);
    b
}

/// A 0.90 superblock (little endian, as x86 and ARM machines write it).
fn v090(spec: &MdSpec, role: u32, dev_bytes: usize, extra: &Extra) -> Vec<u8> {
    let mut w = [0u32; 1024];
    w[0] = 0xa92b_4efc;
    w[1] = 0;
    w[2] = 90;
    w[5] = u32::from_le_bytes(spec.uuid[0..4].try_into().unwrap());
    w[6] = 1_700_000_000;
    w[7] = spec.level as u32;
    w[8] = (dev_bytes / 1024) as u32;
    w[9] = spec.disks as u32;
    w[10] = spec.disks as u32;
    w[13] = u32::from_le_bytes(spec.uuid[4..8].try_into().unwrap());
    w[14] = u32::from_le_bytes(spec.uuid[8..12].try_into().unwrap());
    w[15] = u32::from_le_bytes(spec.uuid[12..16].try_into().unwrap());
    w[32] = 1_700_000_100;
    w[39] = spec.events as u32; // events_lo
    w[40] = (spec.events >> 32) as u32;
    w[64] = spec.layout;
    w[65] = spec.chunk as u32;
    let places = (spec.disks as i64 - extra.reshape.map_or(0, |r| i64::from(r.delta_disks.min(0)))) as usize;
    for i in 0..places {
        let d = 128 + i * 32;
        w[d] = i as u32;
        w[d + 3] = i as u32;
        w[d + 4] = 0b110; // active, in sync
    }
    if let Some(r) = extra.reshape {
        // Minor version 91: reshape_position (a 64-bit number in words 44
        // and 45, in the writer's byte order), new_level, delta_disks,
        // new_layout, new_chunk (bytes).
        w[2] = 91;
        let pos = (r.position / 512) as u64;
        w[44] = pos as u32;
        w[45] = (pos >> 32) as u32;
        w[46] = r.new_level as u32;
        w[47] = r.delta_disks as u32;
        w[48] = r.new_layout;
        w[49] = r.new_chunk as u32;
    }
    w[992] = role;
    w[992 + 3] = role;
    w[992 + 4] = 0b110;
    let sum: u64 = w.iter().map(|&x| u64::from(x)).sum();
    w[38] = ((sum & 0xffff_ffff) + (sum >> 32)) as u32;
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// A RAID 4/5/6 being grown by `delta` disks, caught part way.
#[derive(Debug, Clone, Copy)]
pub struct Grow {
    pub delta: usize,
    pub new_chunk: usize,
    pub new_layout: u32,
    /// Bytes of the array moved so far: from the start, or (going
    /// backwards) everything from here to the end.
    pub position: usize,
    /// Where the new layout starts on each member, relative to the old
    /// data offset (bytes; 1.x only, 0 for a reshape in place).
    pub new_offset: i64,
    pub backwards: bool,
}

/// Any reshape of a RAID 4/5/6 within its level: to `new_disks` disks
/// (more, fewer or as many), a new chunk size and layout.
#[derive(Debug, Clone, Copy)]
pub struct ReshapeTo {
    pub new_disks: usize,
    pub new_chunk: usize,
    pub new_layout: u32,
    /// Bytes of the array moved so far: from the start, or (going
    /// backwards) everything from here to the end.
    pub position: usize,
    /// Where the new layout starts on each member, relative to the old
    /// data offset (bytes; 1.x only, 0 for a reshape in place).
    pub new_offset: i64,
    /// Written as the backwards feature bit (1.x); a reshape to fewer
    /// disks runs backwards whatever this says.
    pub backwards: bool,
}

/// Members of `old` (its level, layout, chunk and disks) holding `data`
/// part way through growing it as `g` says (see [`reshape_members`]).
pub fn reshaping_members(old: &MdSpec, g: &Grow, data: &[u8]) -> Vec<Vec<u8>> {
    let r = ReshapeTo {
        new_disks: old.disks + g.delta,
        new_chunk: g.new_chunk,
        new_layout: g.new_layout,
        position: g.position,
        new_offset: g.new_offset,
        backwards: g.backwards,
    };
    reshape_members(old, &r, data)
}

/// Members of `old` holding `data` part way through reshaping it as `r`
/// says, written the way the kernel leaves them: the stripes already
/// moved are in the new layout (another number of disks, perhaps a new
/// chunk size, layout and data offset), the rest still in the old one.
/// `data` is the array while it reshapes: as big as the smaller layout
/// (shrinking, the array was made smaller first; what the old layout
/// holds past that is junk). Every byte of the old layout that is still
/// needed is checked not to have been overwritten by the new one; a
/// reshape that would do that panics (the kernel never does it). While
/// shrinking, the superblocks' disk count is already the new one and the
/// disks leaving keep places past it.
pub fn reshape_members(old: &MdSpec, r: &ReshapeTo, data: &[u8]) -> Vec<Vec<u8>> {
    let q = usize::from(old.level == 6);
    let (n_old, n_new) = (old.disks, r.new_disks);
    let backwards = r.backwards || n_new < n_old;
    let (dd_old, dd_new) = (n_old - 1 - q, n_new - 1 - q);
    let (c_old, c_new) = (old.chunk, r.new_chunk);
    let (stride_old, stride_new) = (c_old * dd_old, c_new * dd_new);
    assert_eq!(r.position % stride_old, 0, "position on an old stripe boundary");
    assert_eq!(r.position % stride_new, 0, "position on a new stripe boundary");
    let dev = data.len() / dd_old.min(dd_new);
    assert_eq!(data.len() % dd_old.min(dd_new), 0);
    assert_eq!(dev % c_old, 0);
    assert_eq!(dev % c_new, 0);
    // The old layout: the array, then junk up to its own size.
    let mut old_data = data.to_vec();
    let junk = pattern(dev * dd_old, 0x0dd);
    old_data.extend_from_slice(&junk[data.len().min(junk.len())..]);
    let old_areas = layout(old, &old_data);
    let mut new_spec = old.clone();
    new_spec.disks = n_new;
    new_spec.chunk = c_new;
    new_spec.layout = r.new_layout;
    let mut padded = data.to_vec();
    padded.resize(dev * dd_new, 0);
    let new_areas = layout(&new_spec, &padded);
    let old_off = match old.sb {
        Sb::V11 | Sb::V12 => DATA_OFFSET,
        _ => 0,
    };
    assert!(old.sb != Sb::V090 || r.new_offset == 0, "0.90 reshapes in place");
    let new_off = usize::try_from(old_off as i64 + r.new_offset).expect("new data offset");
    if matches!(old.sb, Sb::V11 | Sb::V12) {
        assert!(new_off >= 8192, "the new layout would run into the superblock");
    }
    let new_len = new_areas[0].len();
    let area_len = (old_off + dev).max(new_off + new_len);
    let rows_old_moved = r.position / stride_old;
    let rows_new_moved = r.position / stride_new;
    let mut out = Vec::new();
    for i in 0..n_old.max(n_new) {
        // The member's whole space from its start, then cut into a data area.
        let mut space = vec![0u8; area_len];
        let mut needed = vec![false; area_len];
        if i < n_old {
            for row in 0..dev / c_old {
                let at = old_off + row * c_old;
                space[at..at + c_old].copy_from_slice(&old_areas[i][row * c_old..(row + 1) * c_old]);
                let moved = if backwards { row >= rows_old_moved } else { row < rows_old_moved };
                if !moved && row * stride_old < data.len() {
                    needed[at..at + c_old].fill(true);
                }
            }
        }
        if i < n_new {
            for row in 0..new_len / c_new {
                let moved = if backwards { row * stride_new >= r.position } else { row < rows_new_moved };
                if !moved || row * stride_new >= data.len() {
                    continue;
                }
                let at = new_off + row * c_new;
                assert!(!needed[at..at + c_new].iter().any(|&b| b), "the new layout overwrote data still needed");
                space[at..at + c_new].copy_from_slice(&new_areas[i][row * c_new..(row + 1) * c_new]);
            }
        }
        let extra = Extra {
            recovery: None,
            reshape: Some(ReshapeSb {
                position: r.position,
                new_level: old.level,
                delta_disks: n_new as i32 - n_old as i32,
                new_layout: r.new_layout,
                new_chunk: c_new,
                new_offset: r.new_offset,
                backwards: r.backwards,
            }),
        };
        let mut sb_spec = old.clone();
        sb_spec.disks = n_new;
        let dev_img = match old.sb {
            Sb::V11 | Sb::V12 => {
                let mut d = space;
                d.resize(area_len + 4096, 0);
                let at = if old.sb == Sb::V11 { 0 } else { 4096 };
                let sb = v1(&sb_spec, i as u32, old_off, dev, at, dev, &extra);
                d[at..at + sb.len()].copy_from_slice(&sb);
                d
            }
            Sb::V10 => {
                let len = (area_len + (64 << 10)).next_multiple_of(4096);
                let mut d = space;
                d.resize(len, 0);
                let at = ((len / 512 - 16) & !7) * 512;
                let sb = v1(&sb_spec, i as u32, 0, dev, at, dev, &extra);
                d[at..at + sb.len()].copy_from_slice(&sb);
                d
            }
            Sb::V090 => {
                let len = area_len.next_multiple_of(64 << 10) + (64 << 10);
                let mut d = space;
                d.resize(len, 0);
                let at = ((len / 512) & !127) * 512 - (64 << 10);
                let sb = v090(&sb_spec, i as u32, dev, &extra);
                d[at..at + 4096].copy_from_slice(&sb);
                d
            }
        };
        out.push(dev_img);
    }
    out
}

/// A disk with one MBR partition (type `ty`) at 1 MiB holding `part`.
pub fn mbr_disk(part: &[u8], ty: u8) -> Vec<u8> {
    let start = 1usize << 20;
    let mut d = vec![0u8; start + part.len().next_multiple_of(512)];
    d[start..start + part.len()].copy_from_slice(part);
    d[446 + 4] = ty;
    d[446 + 8..446 + 12].copy_from_slice(&((start / 512) as u32).to_le_bytes());
    d[446 + 12..446 + 16].copy_from_slice(&((part.len().div_ceil(512)) as u32).to_le_bytes());
    d[510] = 0x55;
    d[511] = 0xAA;
    d
}

/// Recognisable bytes: no two 512-byte sectors alike.
pub fn pattern(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn galois_field_basics() {
        assert_eq!(gmul(0x80, 2), 0x1d);
        assert_eq!(gpow2(8), 0x1d);
        assert_eq!(gmul(7, 1), 7);
    }
}
