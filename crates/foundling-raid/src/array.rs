//! An md array read as one disk: linear, RAID 0, 1, 4, 5, 6 and 10, read
//! from its members (each a [`SharedSource`] holding just that member's
//! data area). Missing members, and areas a member can't read, are rebuilt
//! from parity (RAID 4/5/6) or read from another copy (RAID 1/10) on the
//! fly. Nothing is ever written: no resync, no rebuild onto a disk.
//!
//! The mappings follow the kernel's `raid0.c` (`create_strip_zones`,
//! `map_sector`), `raid10.c` (`__raid10_find_phys`, `calc_sectors`) and
//! `raid5.c` (`raid5_compute_sector`, `raid6_idx_to_slot`).

use std::io;

use foundling_block::{BlockSource, ReadError, SharedSource, check_bounds};

use crate::gf;

/// A RAID level md knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// The members one after another ("JBOD").
    Linear,
    Raid0,
    Raid1,
    Raid4,
    Raid5,
    Raid6,
    Raid10,
}

impl Level {
    /// From the superblock's `level` field.
    pub fn from_md(level: i32) -> Option<Self> {
        Some(match level {
            -1 => Self::Linear,
            0 => Self::Raid0,
            1 => Self::Raid1,
            4 => Self::Raid4,
            5 => Self::Raid5,
            6 => Self::Raid6,
            10 => Self::Raid10,
            _ => return None,
        })
    }

    /// The RAID number people know (linear counts as 0: no redundancy).
    pub fn number(self) -> u8 {
        match self {
            Self::Linear | Self::Raid0 => 0,
            Self::Raid1 => 1,
            Self::Raid4 => 4,
            Self::Raid5 => 5,
            Self::Raid6 => 6,
            Self::Raid10 => 10,
        }
    }

    /// How many members may be missing while everything stays readable
    /// (for RAID 10 it depends on which; this is the least).
    pub fn redundancy(self, disks: usize) -> usize {
        match self {
            Self::Linear | Self::Raid0 => 0,
            Self::Raid1 => disks.saturating_sub(1),
            Self::Raid4 | Self::Raid5 | Self::Raid10 => 1,
            Self::Raid6 => 2,
        }
    }
}

impl std::fmt::Display for Level {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Linear => write!(f, "linear"),
            l => write!(f, "RAID {}", l.number()),
        }
    }
}

/// Why an array can't be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArrayError {
    /// Too many members are missing.
    TooFew { found: usize, needed: usize },
    /// A level, layout or state Foundling doesn't read (English, for the log).
    Unsupported(String),
    /// The superblocks don't describe a sensible array.
    Invalid(String),
}

impl std::fmt::Display for ArrayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooFew { found, needed } => write!(f, "only {found} of the {needed} disks it needs are here"),
            Self::Unsupported(s) | Self::Invalid(s) => f.write_str(s),
        }
    }
}

/// The shape of an array, from its superblocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Geometry {
    pub level: Level,
    pub layout: u32,
    /// Bytes (ignored for RAID 1).
    pub chunk: u64,
    pub raid_disks: usize,
    /// Bytes each member contributes (RAID 1, 4, 5, 6, 10).
    pub dev_bytes: u64,
    /// Bytes of data each member holds, by role (linear and RAID 0 use
    /// these: their members may differ in size).
    pub member_bytes: Vec<u64>,
    /// RAID 0 with members of different sizes: the layout field says
    /// which of the two historical layouts (1 original, 2 alternate).
    pub raid0_layout_known: bool,
}

#[derive(Debug, Clone)]
struct Zone {
    start: u64,
    end: u64,
    dev_start: u64,
    devs: Vec<usize>,
}

#[derive(Debug, Clone)]
struct R10 {
    near: usize,
    far: usize,
    offset: bool,
    stride: u64,
    far_set: usize,
}

#[derive(Debug, Clone)]
enum Mapping {
    Concat(Vec<Zone>),
    Striped { zones: Vec<Zone>, absolute: bool },
    Mirror,
    Raid10(R10),
    Parity,
}

/// A read-only view of an assembled array.
#[derive(Debug)]
pub struct MdArray {
    geo: Geometry,
    members: Vec<Option<SharedSource>>,
    /// Per member: bytes of its data area that are current. A member that
    /// was being rebuilt (md's `recovery_offset`) is good only below its
    /// limit; past it, it counts as missing and is rebuilt from the others.
    limits: Vec<u64>,
    map: Mapping,
    len: u64,
    sector: u32,
    name: String,
    /// RAID 6: whether Q may be used to rebuild (see [`MdArray::without_q`]).
    use_q: bool,
}

/// md's RAID 6 layouts kept from a RAID 5 (`ALGORITHM_*_6`, 16–20): the
/// RAID 5 layout `layout - 16` on the first n−1 disks, Q on the last.
pub const RAID5_PLUS_Q: std::ops::RangeInclusive<u32> = 16..=20;

fn invalid(s: impl Into<String>) -> ArrayError {
    ArrayError::Invalid(s.into())
}

impl MdArray {
    /// Put the array together. `members[i]` is the data area of the member
    /// in role `i`, or `None` when it's missing.
    pub fn new(geo: Geometry, members: Vec<Option<SharedSource>>, name: String) -> Result<Self, ArrayError> {
        let limits = vec![u64::MAX; members.len()];
        Self::with_limits(geo, members, limits, name)
    }

    /// Like [`MdArray::new`], with `limits[i]` the bytes of member `i`'s
    /// data area that are current (`u64::MAX`: all of it). A member read
    /// past its limit counts as missing for that read: the bytes come from
    /// parity or another copy, or the read fails. Such a member counts as
    /// present when deciding whether the array can be put together at all,
    /// so parts of the array may be unreadable; those reads fail.
    pub fn with_limits(
        geo: Geometry,
        members: Vec<Option<SharedSource>>,
        limits: Vec<u64>,
        name: String,
    ) -> Result<Self, ArrayError> {
        let n = geo.raid_disks;
        if n == 0 || n > 256 || members.len() != n || limits.len() != n {
            return Err(invalid(format!("{n} disks")));
        }
        let striped = !matches!(geo.level, Level::Raid1);
        let c = geo.chunk;
        if striped && geo.level != Level::Linear && (c < 512 || c % 512 != 0 || c > 1 << 30) {
            return Err(invalid(format!("chunk size {c}")));
        }
        let found = members.iter().filter(|m| m.is_some()).count();
        let present = |i: usize| members.get(i).is_some_and(Option::is_some);
        let too_few = || ArrayError::TooFew { found, needed: n - geo.level.redundancy(n) };
        let (map, len) = match geo.level {
            Level::Linear | Level::Raid0 => {
                if found < n {
                    return Err(too_few());
                }
                if geo.member_bytes.len() != n {
                    return Err(invalid("member sizes"));
                }
                let round = |b: u64| b.checked_div(c).map_or(b / 512 * 512, |q| q * c);
                let sizes: Vec<u64> = geo.member_bytes.iter().map(|&b| round(b)).collect();
                if geo.level == Level::Linear {
                    let mut zones = Vec::new();
                    let mut start = 0u64;
                    for (i, &s) in sizes.iter().enumerate() {
                        let end = start.checked_add(s).ok_or_else(|| invalid("size"))?;
                        zones.push(Zone { start, end, dev_start: 0, devs: vec![i] });
                        start = end;
                    }
                    (Mapping::Concat(zones), start)
                } else {
                    let mut steps: Vec<u64> = sizes.clone();
                    steps.sort_unstable();
                    steps.dedup();
                    let mut zones = Vec::new();
                    let (mut prev, mut start) = (0u64, 0u64);
                    for s in steps {
                        if s == 0 {
                            continue;
                        }
                        let devs: Vec<usize> = (0..n).filter(|&i| sizes[i] >= s).collect();
                        let len = (s - prev).checked_mul(devs.len() as u64).ok_or_else(|| invalid("size"))?;
                        let end = start.checked_add(len).ok_or_else(|| invalid("size"))?;
                        zones.push(Zone { start, end, dev_start: prev, devs });
                        prev = s;
                        start = end;
                    }
                    // Layout 1 is the original multi-zone layout (kernels
                    // before 3.14), 2 the one kernels 3.14 to 5.3 used, and
                    // also the guess when nothing is recorded.
                    let absolute = zones.len() > 1 && geo.raid0_layout_known && geo.layout == 1;
                    if zones.len() > 1 && !geo.raid0_layout_known {
                        log::info!(
                            "md: RAID 0 with disks of different sizes and no recorded layout: assuming the 3.14–5.3 one"
                        );
                    }
                    (Mapping::Striped { zones, absolute }, start)
                }
            }
            Level::Raid1 => {
                if found == 0 {
                    return Err(too_few());
                }
                (Mapping::Mirror, geo.dev_bytes / 512 * 512)
            }
            Level::Raid4 | Level::Raid5 | Level::Raid6 => {
                let parity = if geo.level == Level::Raid6 { 2 } else { 1 };
                if n < parity + 1 || (geo.level == Level::Raid6 && n < 4) {
                    return Err(invalid(format!("{} with {n} disks", geo.level)));
                }
                let known = geo.layout <= 5 || (geo.level == Level::Raid6 && RAID5_PLUS_Q.contains(&geo.layout));
                if geo.level != Level::Raid4 && !known {
                    return Err(ArrayError::Unsupported(format!(
                        "{} layout {} (only left/right symmetric/asymmetric and parity-first/last, and for RAID 6 \
                         those of a RAID 5 with Q on the last disk, are read)",
                        geo.level, geo.layout
                    )));
                }
                if n - found > parity {
                    return Err(too_few());
                }
                let rows = geo.dev_bytes / c;
                let len = rows.checked_mul(c).and_then(|b| b.checked_mul((n - parity) as u64));
                (Mapping::Parity, len.ok_or_else(|| invalid("size"))?)
            }
            Level::Raid10 => {
                let near = (geo.layout & 0xff) as usize;
                let far = ((geo.layout >> 8) & 0xff) as usize;
                let offset = geo.layout & (1 << 16) != 0;
                let far_set = match geo.layout >> 17 {
                    0 => n,
                    2 => far * near,
                    _ => return Err(ArrayError::Unsupported(format!("RAID 10 layout {:#x}", geo.layout))),
                };
                if near == 0 || far == 0 || near * far > n || near * far < 1 || far_set == 0 || far_set > n {
                    return Err(invalid(format!("RAID 10 layout {:#x} on {n} disks", geo.layout)));
                }
                let chunks = geo.dev_bytes / c / far as u64 * n as u64 / near as u64;
                let len = chunks.checked_mul(c).ok_or_else(|| invalid("size"))?;
                let used = (chunks * (near * far) as u64).div_ceil(n as u64);
                let stride = if offset { c } else { used / far as u64 * c };
                let r = R10 { near, far, offset, stride, far_set };
                let a = Self {
                    geo: geo.clone(),
                    members: members.clone(),
                    limits: limits.clone(),
                    map: Mapping::Raid10(r.clone()),
                    len,
                    sector: 512,
                    name: name.clone(),
                    use_q: true,
                };
                // Every chunk needs at least one copy on a disk that's here.
                for chunk in 0..(2 * n * near * far) as u64 {
                    if !a.r10_copies(&r, chunk * c).iter().any(|&(d, _)| present(d)) {
                        return Err(too_few());
                    }
                }
                (Mapping::Raid10(r), len)
            }
        };
        let sector = members.iter().flatten().map(|m| m.sector_size()).max().unwrap_or(512).max(512);
        Ok(Self { geo, members, limits, map, len, sector, name, use_q: true })
    }

    /// The same RAID 6 array, never rebuilding from Q: for a Q that may
    /// not have been computed yet (a RAID 5 just turned into a RAID 6,
    /// whose new Q disk LVM is still filling). It then spares one member,
    /// like a RAID 5; a read that would need Q fails.
    pub fn without_q(mut self) -> Result<Self, ArrayError> {
        let n = self.geo.raid_disks;
        let found = n - self.missing();
        if self.geo.level == Level::Raid6 && found + 1 < n {
            return Err(ArrayError::TooFew { found, needed: n - 1 });
        }
        self.use_q = false;
        Ok(self)
    }

    pub fn geometry(&self) -> &Geometry {
        &self.geo
    }

    /// How many members are missing.
    pub fn missing(&self) -> usize {
        self.members.iter().filter(|m| m.is_none()).count()
    }

    /// Whether some member is current only up to a limit.
    pub fn partly_current(&self) -> bool {
        self.limits.iter().any(|&l| l != u64::MAX)
    }

    fn member(&self, i: usize, off: u64, buf: &mut [u8]) -> bool {
        let limit = self.limits.get(i).copied().unwrap_or(0);
        if off.checked_add(buf.len() as u64).is_none_or(|end| end > limit) {
            log::trace!("md {}: member {i} at {off}: past where it is current ({limit})", self.name);
            return false;
        }
        match self.members.get(i) {
            Some(Some(m)) => match m.read_at(off, buf) {
                Ok(()) => true,
                Err(e) => {
                    log::trace!("md {}: member {i} at {off}: {e}", self.name);
                    false
                }
            },
            _ => false,
        }
    }

    fn unreadable(&self, offset: u64) -> ReadError {
        ReadError::Io {
            offset,
            source: io::Error::new(io::ErrorKind::InvalidData, "not readable from the disks that are here"),
        }
    }

    /// Both copies' places for RAID 10: (member, byte offset) for each copy.
    fn r10_copies(&self, r: &R10, off: u64) -> Vec<(usize, u64)> {
        let n = self.geo.raid_disks;
        let c = self.geo.chunk;
        let chunk = off / c * r.near as u64;
        let mut sector = off % c;
        let mut stripe = chunk / n as u64;
        let mut dev = (chunk % n as u64) as usize;
        if r.offset {
            stripe *= r.far as u64;
        }
        sector += stripe * c;
        let last_start = (n / r.far_set - 1) * r.far_set;
        let last_size = r.far_set + n % r.far_set;
        let mut out = Vec::with_capacity(r.near * r.far);
        for _ in 0..r.near {
            let mut d = dev;
            let mut s = sector;
            out.push((d, s));
            for _ in 1..r.far {
                let set = d / r.far_set;
                d += r.near;
                if !n.is_multiple_of(r.far_set) && d > last_start {
                    d -= last_start;
                    d %= last_size;
                    d += last_start;
                } else {
                    d %= r.far_set;
                    d += r.far_set * set;
                }
                s += r.stride;
                out.push((d, s));
            }
            dev += 1;
            if dev >= n {
                dev = 0;
                sector += c;
            }
        }
        out
    }

    /// For RAID 4/5/6 stripe `stripe`: (P member, Q member).
    fn parity_devs(&self, stripe: u64) -> (usize, Option<usize>) {
        let n = self.geo.raid_disks;
        let s2 = (stripe % n as u64) as usize;
        match self.geo.level {
            Level::Raid4 => (n - 1, None),
            Level::Raid5 => {
                let dd = n - 1;
                match self.geo.layout {
                    0 | 2 => (dd - s2, None),
                    1 | 3 => (s2, None),
                    4 => (0, None),
                    _ => (dd, None),
                }
            }
            _ if RAID5_PLUS_Q.contains(&self.geo.layout) => {
                // A RAID 5 layout over the first n−1 disks, Q on the last.
                let m = n - 1;
                let s = (stripe % m as u64) as usize;
                let pd = match self.geo.layout {
                    16 | 18 => m - 1 - s,
                    17 | 19 => s,
                    _ => 0,
                };
                (pd, Some(n - 1))
            }
            _ => {
                let pd = match self.geo.layout {
                    0 | 2 => n - 1 - s2,
                    1 | 3 => s2,
                    4 => 0,
                    _ => n - 2,
                };
                let qd = match self.geo.layout {
                    0 | 1 if pd == n - 1 => 0,
                    0 | 1 => pd + 1,
                    2 | 3 => (pd + 1) % n,
                    4 => 1,
                    _ => n - 1,
                };
                (pd, Some(qd))
            }
        }
    }

    /// The member holding data chunk `k` of a stripe whose parity is on `pd`/`qd`.
    fn data_dev(&self, k: usize, pd: usize, qd: Option<usize>) -> usize {
        let n = self.geo.raid_disks;
        match (self.geo.level, self.geo.layout, qd) {
            (Level::Raid4, ..) => k,
            (Level::Raid5, 0 | 1, _) => {
                if k >= pd {
                    k + 1
                } else {
                    k
                }
            }
            (Level::Raid5, 2 | 3, _) => (pd + 1 + k) % n,
            (Level::Raid5, 4, _) => k + 1,
            (Level::Raid5, ..) => k,
            (_, 16 | 17, _) => {
                if k >= pd {
                    k + 1
                } else {
                    k
                }
            }
            (_, 18 | 19, _) => (pd + 1 + k) % (n - 1),
            (_, 20, _) => k + 1,
            (_, 0 | 1, Some(q)) => {
                if pd == n - 1 && q == 0 {
                    k + 1
                } else if k >= pd {
                    k + 2
                } else {
                    k
                }
            }
            (_, 2 | 3, _) => (pd + 2 + k) % n,
            (_, 4, _) => k + 2,
            _ => k,
        }
    }

    /// Q coefficients' exponents: walking the members from the one after
    /// Q, the data members are numbered 0, 1, 2… (`raid6_idx_to_slot`).
    fn q_slot(&self, dev: usize, pd: usize, qd: usize) -> usize {
        let n = self.geo.raid_disks;
        let d0 = (qd + 1) % n;
        let mut slot = 0;
        let mut i = d0;
        for _ in 0..n {
            if i == dev {
                return slot;
            }
            if i != pd && i != qd {
                slot += 1;
            }
            i = (i + 1) % n;
        }
        slot
    }

    /// Rebuild what member `x` holds at `moff` from the rest of its stripe.
    fn rebuild(&self, x: usize, pd: usize, qd: Option<usize>, moff: u64, out: &mut [u8]) -> bool {
        let n = self.geo.raid_disks;
        let len = out.len();
        let mut bufs: Vec<Option<Vec<u8>>> = Vec::with_capacity(n);
        for i in 0..n {
            if i == x {
                bufs.push(None);
                continue;
            }
            let mut b = vec![0u8; len];
            bufs.push(self.member(i, moff, &mut b).then_some(b));
        }
        let data: Vec<usize> = (0..n).filter(|&i| i != pd && Some(i) != qd).collect();
        let bad_data: Vec<usize> = data.iter().copied().filter(|&i| i == x || bufs[i].is_none()).collect();
        let p_ok = bufs[pd].is_some();
        let q_ok = qd.is_some_and(|q| bufs[q].is_some());
        if x == pd || Some(x) == qd {
            return false; // never asked for: parity isn't data
        }
        // One data chunk gone, P here: XOR.
        if bad_data.len() == 1 && p_ok {
            out.fill(0);
            for i in data.iter().copied().filter(|&i| i != x).chain([pd]) {
                if let Some(b) = &bufs[i] {
                    gf::mul_acc(out, b, 1);
                }
            }
            return true;
        }
        let Some(q) = qd.filter(|_| self.use_q) else { return false };
        if !q_ok {
            return false;
        }
        // Q minus every good data chunk times its coefficient.
        let mut qx = bufs[q].clone().unwrap_or_default();
        for &i in &data {
            if let Some(b) = &bufs[i] {
                gf::mul_acc(&mut qx, b, gf::pow2(self.q_slot(i, pd, q)));
            }
        }
        let gx = gf::pow2(self.q_slot(x, pd, q));
        if bad_data.len() == 1 {
            // P is gone too: D = Q' / gˣ.
            gf::scale(&mut qx, gf::inv(gx));
            out.copy_from_slice(&qx);
            return true;
        }
        if bad_data.len() == 2 && p_ok {
            let Some(&y) = bad_data.iter().find(|&&i| i != x) else { return false };
            let gy = gf::pow2(self.q_slot(y, pd, q));
            // P' = Dx + Dy, Q' = gˣDx + gʸDy  ⇒  Dx = (Q' + gʸP') / (gˣ + gʸ).
            let mut px = bufs[pd].clone().unwrap_or_default();
            for &i in &data {
                if let Some(b) = &bufs[i] {
                    gf::mul_acc(&mut px, b, 1);
                }
            }
            gf::mul_acc(&mut qx, &px, gy);
            gf::scale(&mut qx, gf::inv(gx ^ gy));
            out.copy_from_slice(&qx);
            return true;
        }
        false
    }

    /// Read from `off` up to the next chunk (or zone) boundary; returns how
    /// many bytes of `buf` were filled.
    fn piece(&self, off: u64, buf: &mut [u8]) -> Result<usize, ReadError> {
        let c = self.geo.chunk;
        match &self.map {
            Mapping::Concat(zones) => {
                let z = zones.iter().find(|z| z.start <= off && off < z.end).ok_or_else(|| self.unreadable(off))?;
                let n = buf.len().min((z.end - off) as usize);
                if self.member(z.devs[0], off - z.start, &mut buf[..n]) { Ok(n) } else { Err(self.unreadable(off)) }
            }
            Mapping::Striped { zones, absolute } => {
                let z = zones.iter().find(|z| z.start <= off && off < z.end).ok_or_else(|| self.unreadable(off))?;
                let zoff = off - z.start;
                let nb = z.devs.len() as u64;
                let pick = if *absolute { off } else { zoff };
                let inn = pick % c;
                let dev = z.devs[((pick / c) % nb) as usize];
                let row = zoff / (nb * c);
                let n = buf.len().min((c - inn) as usize);
                let moff = z.dev_start + row * c + inn;
                if self.member(dev, moff, &mut buf[..n]) { Ok(n) } else { Err(self.unreadable(off)) }
            }
            Mapping::Mirror => {
                // Stop at the next place a member stops being current, so
                // a copy that is good up to there is used up to there.
                let next = self.limits.iter().filter(|&&l| l > off).map(|&l| l - off).min().unwrap_or(u64::MAX);
                let n = buf.len().min(usize::try_from(next).unwrap_or(usize::MAX));
                let buf = &mut buf[..n];
                for i in 0..self.members.len() {
                    if self.member(i, off, buf) {
                        return Ok(n);
                    }
                }
                Err(self.unreadable(off))
            }
            Mapping::Raid10(r) => {
                let inn = off % c;
                let n = buf.len().min((c - inn) as usize);
                for (d, s) in self.r10_copies(r, off) {
                    if self.member(d, s, &mut buf[..n]) {
                        return Ok(n);
                    }
                }
                Err(self.unreadable(off))
            }
            Mapping::Parity => {
                let parity = if self.geo.level == Level::Raid6 { 2 } else { 1 };
                let dd = (self.geo.raid_disks - parity) as u64;
                let chunk = off / c;
                let inn = off % c;
                let (stripe, k) = (chunk / dd, (chunk % dd) as usize);
                let (pd, qd) = self.parity_devs(stripe);
                let dev = self.data_dev(k, pd, qd);
                let n = buf.len().min((c - inn) as usize);
                let moff = stripe * c + inn;
                if self.member(dev, moff, &mut buf[..n]) || self.rebuild(dev, pd, qd, moff, &mut buf[..n]) {
                    Ok(n)
                } else {
                    Err(self.unreadable(off))
                }
            }
        }
    }
}

impl BlockSource for MdArray {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len)?;
        let mut pos = 0;
        while pos < buf.len() {
            let off = offset + pos as u64;
            let n = self.piece(off, &mut buf[pos..])?;
            if n == 0 {
                return Err(self.unreadable(off));
            }
            pos += n;
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("{} array {} ({} disks, {} missing)", self.geo.level, self.name, self.geo.raid_disks, self.missing())
    }
}
