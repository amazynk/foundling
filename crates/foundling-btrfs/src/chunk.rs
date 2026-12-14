//! Chunks: how Btrfs's logical addresses map to places on the devices
//! (Btrfs documentation, "Chunk tree" and "Block group flags").
//!
//! Every tree block and data extent has a logical address. A chunk maps a
//! range of them onto one or more *stripes* (device, offset):
//!
//! - single: one stripe;
//! - DUP, RAID1, RAID1C3, RAID1C4: every stripe is a full copy;
//! - RAID0: the range is cut into `stripe_len` pieces dealt out to the
//!   stripes in turn;
//! - RAID10: the same over pairs of copies (`sub_stripes`).
//!
//! - RAID5 and RAID6: the range is cut into `stripe_len` pieces dealt out
//!   to the data stripes of each full stripe; P (and Q) take the remaining
//!   stripes, rotating one stripe further each full stripe.
//!
//! A file system may span several devices. The source read is then either
//! one of them (the rest are reported missing, never guessed) or all of
//! them put one after another by [`crate::multi::MultiDevice`], which also
//! rebuilds a missing device's RAID5/6 data from parity. [`Slot`] says
//! where each device is in the source.

use std::collections::BTreeMap;

use crate::{le16, le32, le64};

pub mod bg {
    pub const DATA: u64 = 0x1;
    pub const SYSTEM: u64 = 0x2;
    pub const METADATA: u64 = 0x4;
    pub const RAID0: u64 = 0x8;
    pub const RAID1: u64 = 0x10;
    pub const DUP: u64 = 0x20;
    pub const RAID10: u64 = 0x40;
    pub const RAID5: u64 = 0x80;
    pub const RAID6: u64 = 0x100;
    pub const RAID1C3: u64 = 0x200;
    pub const RAID1C4: u64 = 0x400;
}

/// More stripes than this is damage.
const MAX_STRIPES: u16 = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stripe {
    pub devid: u64,
    pub offset: u64,
}

/// How a chunk lays its range out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Each stripe is a whole copy (single, DUP, RAID1, RAID1C3/4).
    Mirrored,
    Raid0,
    Raid10 {
        sub: u64,
    },
    /// RAID5 (one parity stripe) or RAID6 (two).
    Parity {
        parity: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub logical: u64,
    pub length: u64,
    pub stripe_len: u64,
    pub flags: u64,
    pub kind: Kind,
    pub stripes: Vec<Stripe>,
}

impl Chunk {
    /// Parse a `btrfs_chunk` (with its stripes) for the range at `logical`.
    pub fn parse(logical: u64, b: &[u8]) -> Option<Self> {
        let length = le64(b, 0)?;
        let stripe_len = le64(b, 16)?;
        let flags = le64(b, 24)?;
        let _sector = le32(b, 40)?;
        let n = le16(b, 44)?;
        let sub = le16(b, 46)?;
        if n == 0 || n > MAX_STRIPES || length == 0 || logical.checked_add(length).is_none() {
            return None;
        }
        let stripes: Vec<Stripe> = (0..usize::from(n))
            .map(|i| Some(Stripe { devid: le64(b, 48 + 32 * i)?, offset: le64(b, 56 + 32 * i)? }))
            .collect::<Option<_>>()?;
        let kind = if flags & (bg::RAID5 | bg::RAID6) != 0 {
            let parity = if flags & bg::RAID6 != 0 { 2 } else { 1 };
            if u64::from(n) <= parity || !valid_stripe_len(stripe_len) {
                return None;
            }
            Kind::Parity { parity }
        } else if flags & bg::RAID10 != 0 {
            let sub = u64::from(sub.max(1));
            if u64::from(n) % sub != 0 || !valid_stripe_len(stripe_len) {
                return None;
            }
            Kind::Raid10 { sub }
        } else if flags & bg::RAID0 != 0 {
            if !valid_stripe_len(stripe_len) {
                return None;
            }
            Kind::Raid0
        } else {
            Kind::Mirrored
        };
        Some(Self { logical, length, stripe_len, flags, kind, stripes })
    }

    pub fn end(&self) -> u64 {
        self.logical + self.length
    }

    /// How many bytes each stripe holds.
    pub fn stripe_bytes(&self) -> u64 {
        let n = self.stripes.len() as u64;
        match self.kind {
            Kind::Mirrored => self.length,
            Kind::Raid0 => self.length.div_ceil(n.max(1)),
            Kind::Raid10 { sub } => self.length.div_ceil((n / sub.max(1)).max(1)),
            Kind::Parity { parity } => self.length.div_ceil(n.saturating_sub(parity).max(1)),
        }
    }

    /// How many copies of each byte there are.
    pub fn copies(&self) -> usize {
        match self.kind {
            Kind::Mirrored => self.stripes.len(),
            Kind::Raid0 | Kind::Parity { .. } => 1,
            Kind::Raid10 { sub } => sub as usize,
        }
    }

    /// Where copy `copy` of logical `addr` (inside this chunk) is, and how
    /// many bytes from there on are contiguous in that stripe.
    pub fn map(&self, addr: u64, copy: usize) -> Option<(Stripe, u64)> {
        let rel = addr.checked_sub(self.logical)?;
        if rel >= self.length {
            return None;
        }
        let left = self.length - rel;
        match self.kind {
            Kind::Parity { parity } => {
                if copy != 0 {
                    return None;
                }
                let n = self.stripes.len() as u64;
                let data = n.checked_sub(parity).filter(|&d| d > 0)?;
                let nr = rel / self.stripe_len;
                let within = rel % self.stripe_len;
                // Data piece `nr` is piece `nr % data` of full stripe
                // `nr / data`, whose pieces start one stripe further on.
                let row = nr / data;
                let idx = (row % n + nr % data) % n;
                let s = self.stripes.get(idx as usize)?;
                let off = s.offset.checked_add(row.checked_mul(self.stripe_len)?)?.checked_add(within)?;
                Some((Stripe { devid: s.devid, offset: off }, (self.stripe_len - within).min(left)))
            }
            Kind::Mirrored => {
                let s = self.stripes.get(copy)?;
                Some((Stripe { devid: s.devid, offset: s.offset.checked_add(rel)? }, left))
            }
            Kind::Raid0 => {
                let n = self.stripes.len() as u64;
                let nr = rel / self.stripe_len;
                let within = rel % self.stripe_len;
                let s = self.stripes.get((nr % n) as usize)?;
                let off = s.offset.checked_add((nr / n).checked_mul(self.stripe_len)?)?.checked_add(within)?;
                Some((Stripe { devid: s.devid, offset: off }, (self.stripe_len - within).min(left)))
            }
            Kind::Raid10 { sub } => {
                if copy as u64 >= sub {
                    return None;
                }
                let n = self.stripes.len() as u64;
                let factor = n / sub;
                let nr = rel / self.stripe_len;
                let within = rel % self.stripe_len;
                let idx = (nr % factor) * sub + copy as u64;
                let s = self.stripes.get(idx as usize)?;
                let off = s.offset.checked_add((nr / factor).checked_mul(self.stripe_len)?)?.checked_add(within)?;
                Some((Stripe { devid: s.devid, offset: off }, (self.stripe_len - within).min(left)))
            }
        }
    }
}

fn valid_stripe_len(l: u64) -> bool {
    l >= 4096 && l.is_power_of_two() && l <= 1 << 30
}

/// A piece of a logical range on this device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Piece {
    /// Device offset, or `None` where this copy isn't on this device (or
    /// no chunk covers it).
    pub physical: Option<u64>,
    pub len: u64,
}

/// Where one device of the file system is in the source read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    /// Its first byte in the source.
    pub base: u64,
    pub len: u64,
    /// Its own bytes are there (else it's missing).
    pub present: bool,
    /// Missing, but inside the source: the source rebuilds what it held
    /// from RAID5/6 parity where enough of each stripe is left.
    pub rebuilt: bool,
}

/// Every chunk, by logical start.
#[derive(Debug, Clone, Default)]
pub struct ChunkMap {
    chunks: BTreeMap<u64, Chunk>,
    /// The id of the device the source starts with.
    pub devid: u64,
    /// That device's length, to keep reads inside it.
    pub dev_len: u64,
    /// Every device known: devid → where it is.
    slots: BTreeMap<u64, Slot>,
}

impl ChunkMap {
    /// A map for a source that is the one device `devid`.
    pub fn new(devid: u64, dev_len: u64) -> Self {
        let slots = BTreeMap::from([(devid, Slot { base: 0, len: dev_len, present: true, rebuilt: false })]);
        Self { chunks: BTreeMap::new(), devid, dev_len, slots }
    }

    /// Where every device is (replacing what was known).
    pub fn set_slots(&mut self, slots: BTreeMap<u64, Slot>) {
        self.slots = slots;
    }

    pub fn slots(&self) -> &BTreeMap<u64, Slot> {
        &self.slots
    }

    /// How many stripes of `c` are on devices that aren't here.
    fn missing_stripes(&self, c: &Chunk) -> u64 {
        c.stripes.iter().filter(|s| !self.slots.get(&s.devid).is_some_and(|d| d.present)).count() as u64
    }

    /// Where `n` bytes at `s` (a stripe position of chunk `c`) are in the
    /// source, if they can be read there.
    fn locate(&self, c: &Chunk, s: Stripe, n: u64) -> Option<u64> {
        let slot = self.slots.get(&s.devid)?;
        if s.offset.checked_add(n)? > slot.len {
            return None;
        }
        let readable = slot.present
            || (slot.rebuilt && matches!(c.kind, Kind::Parity { parity } if self.missing_stripes(c) <= parity));
        readable.then(|| slot.base.checked_add(s.offset)).flatten()
    }

    /// Add a chunk unless it overlaps one already known.
    pub fn insert(&mut self, c: Chunk) -> bool {
        if self.find(c.logical).is_some() || self.chunks.range(c.logical..c.end()).next().is_some() {
            return false;
        }
        self.chunks.insert(c.logical, c);
        true
    }

    pub fn find(&self, addr: u64) -> Option<&Chunk> {
        let (_, c) = self.chunks.range(..=addr).next_back()?;
        (addr < c.end()).then_some(c)
    }

    pub fn chunks(&self) -> impl Iterator<Item = &Chunk> {
        self.chunks.values()
    }

    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// How many copies the chunk holding `addr` keeps (at least 1).
    pub fn copies(&self, addr: u64) -> usize {
        self.find(addr).map_or(1, |c| c.copies().max(1))
    }

    /// Copy `copy` of logical `addr..addr+len`, as pieces on this device.
    pub fn map_range(&self, addr: u64, len: u64, copy: usize) -> Vec<Piece> {
        let mut out: Vec<Piece> = Vec::new();
        let mut pos = addr;
        let Some(end) = addr.checked_add(len) else {
            return vec![Piece { physical: None, len }];
        };
        let mut guard = 0u32;
        while pos < end {
            guard += 1;
            let left = end - pos;
            let piece = match self.find(pos).and_then(|c| c.map(pos, copy).map(|m| (c, m))) {
                Some((c, (s, run))) => {
                    let n = run.min(left).max(1);
                    Piece { physical: self.locate(c, s, n), len: n }
                }
                None => {
                    // To the next chunk, or the end.
                    let next = self.chunks.range(pos.saturating_add(1)..).next().map_or(end, |(&s, _)| s.min(end));
                    Piece { physical: None, len: (next - pos).max(1).min(left) }
                }
            };
            match out.last_mut() {
                Some(l) if l.physical.is_none() && piece.physical.is_none() => l.len += piece.len,
                Some(l) if l.physical.is_some_and(|p| Some(p + l.len) == piece.physical) => l.len += piece.len,
                _ => out.push(piece),
            }
            pos += piece.len;
            if guard > 1 << 20 {
                out.push(Piece { physical: None, len: end - pos });
                break;
            }
        }
        out
    }

    /// `addr..addr+len` from the first copy, with each part that copy can't
    /// give taken from another copy where one can (a mirror on a device
    /// that's here).
    pub fn map_range_any(&self, addr: u64, len: u64) -> Vec<Piece> {
        let mut out: Vec<Piece> = Vec::new();
        let mut pos = addr;
        for p in self.map_range(addr, len, 0) {
            let mut got = vec![p];
            if p.physical.is_none() {
                for copy in 1..self.copies(pos) {
                    let alt = self.map_range(pos, p.len, copy);
                    if alt.iter().all(|a| a.physical.is_some()) {
                        got = alt;
                        break;
                    }
                }
            }
            for g in got {
                match out.last_mut() {
                    Some(l) if l.physical.is_none() && g.physical.is_none() => l.len += g.len,
                    Some(l) if l.physical.is_some_and(|ph| Some(ph + l.len) == g.physical) => l.len += g.len,
                    _ => out.push(g),
                }
            }
            pos = pos.saturating_add(p.len);
        }
        out
    }

    /// The single device offset of `addr..addr+len` in copy `copy`, if it
    /// is all on this device in one run.
    pub fn physical(&self, addr: u64, len: u64, copy: usize) -> Option<u64> {
        match self.map_range(addr, len, copy).as_slice() {
            [Piece { physical: Some(p), len: l }] if *l == len => Some(*p),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(flags: u64, stripe_len: u64, sub: u16, stripes: &[(u64, u64)]) -> Vec<u8> {
        let mut b = vec![0u8; 48];
        b[0..8].copy_from_slice(&(8u64 << 20).to_le_bytes());
        b[16..24].copy_from_slice(&stripe_len.to_le_bytes());
        b[24..32].copy_from_slice(&flags.to_le_bytes());
        b[44..46].copy_from_slice(&(stripes.len() as u16).to_le_bytes());
        b[46..48].copy_from_slice(&sub.to_le_bytes());
        for &(dev, off) in stripes {
            b.extend(dev.to_le_bytes());
            b.extend(off.to_le_bytes());
            b.extend([0u8; 16]);
        }
        b
    }

    #[test]
    fn raid0_and_raid10_layouts() {
        let c = Chunk::parse(1 << 30, &chunk(bg::DATA | bg::RAID0, 65536, 0, &[(1, 0x100000), (1, 0x900000)])).unwrap();
        assert_eq!(
            c.map((1 << 30) + 70000, 0),
            Some((Stripe { devid: 1, offset: 0x900000 + 70000 - 65536 }, 131072 - 70000))
        );
        assert_eq!(c.map((1 << 30) + 131072, 0).unwrap().0.offset, 0x100000 + 65536);
        let c = Chunk::parse(
            0,
            &chunk(bg::DATA | bg::RAID10, 65536, 2, &[(1, 0), (1, 1 << 20), (1, 2 << 20), (1, 3 << 20)]),
        )
        .unwrap();
        assert_eq!(c.map(65536, 1).unwrap().0.offset, 3 << 20);
        assert_eq!(c.map(131072, 0).unwrap().0.offset, 65536);
        assert_eq!(c.copies(), 2);
        let mut m = ChunkMap::new(1, 64 << 20);
        let dup =
            Chunk::parse(4 << 20, &chunk(bg::METADATA | bg::DUP, 65536, 0, &[(1, 8 << 20), (1, 16 << 20)])).unwrap();
        assert!(m.insert(dup.clone()));
        assert!(!m.insert(dup));
        assert_eq!(m.physical((4 << 20) + 4096, 4096, 1), Some((16 << 20) + 4096));
        // A stripe on another device can't be read.
        let mut m2 = ChunkMap::new(2, 64 << 20);
        m2.insert(Chunk::parse(0, &chunk(bg::DATA, 65536, 0, &[(1, 0)])).unwrap());
        assert_eq!(m2.map_range(0, 100, 0), vec![Piece { physical: None, len: 100 }]);
    }
}
