//! RAID 6 in the "rotating" layouts dm-raid takes from DDF (md's layouts
//! 8, 9 and 10: `raid6_zr`, LVM's default for RAID 6, `raid6_nr` and
//! `raid6_nc`), read-only. They differ from md's own RAID 6 in where P, Q
//! and the data go, and in Q: each data block counts by its disk's place
//! in the stripe (P's and Q's places count too, as zeros), not by its
//! place among the data blocks. Lost blocks are rebuilt with
//! [`crate::parity::rebuild`], handed the stripe in disk order with P and
//! Q's places as zero blocks.
//!
//! The placement follows the kernel's `raid5_compute_sector` as the
//! layouts are described there and in the DDF specification (PRL 6,
//! RLQ 1–3; DDF firmware RAID 6 is read with RLQ 1 and 2, see
//! `fwraid`).
//!
//! The same reader also reads DDF's RAID 5EE (PRL 0x25, DDF 1.2 section
//! 4.2.14–16): RAID 5 with a hot spare strip in every stripe, rotating
//! with the parity (right after it for RLQ 0, right before it for RLQ 2
//! and 3). The spare strip holds nothing and is left out of the parity.

use std::io;

use foundling_block::{BlockSource, ReadError, SharedSource, check_bounds};

use crate::array::ArrayError;
use crate::parity;

/// md's layout numbers.
pub const ZERO_RESTART: u32 = 8;
pub const N_RESTART: u32 = 9;
pub const N_CONTINUE: u32 = 10;

/// What the stripes hold besides data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scheme {
    /// RAID 6, md's layout 8, 9 or 10.
    Raid6(u32),
    /// DDF RAID 5EE with this RLQ (0, 2 or 3).
    Raid5ee(u8),
}

/// A RAID 6 array in one of the rotating layouts (or a DDF RAID 5EE).
#[derive(Debug)]
pub struct Rotating {
    members: Vec<Option<SharedSource>>,
    scheme: Scheme,
    chunk: u64,
    len: u64,
    name: String,
}

impl Rotating {
    /// `members[i]` is image `i`'s data (`None` when missing), each
    /// `dev_bytes` long, in chunks of `chunk` bytes.
    pub fn new(
        layout: u32,
        chunk: u64,
        dev_bytes: u64,
        members: Vec<Option<SharedSource>>,
        name: String,
    ) -> Result<Self, ArrayError> {
        if !(ZERO_RESTART..=N_CONTINUE).contains(&layout) {
            return Err(ArrayError::Unsupported(format!("RAID 6 layout {layout}")));
        }
        Self::build(Scheme::Raid6(layout), chunk, dev_bytes, members, name)
    }

    /// A DDF RAID 5EE basic virtual disk with qualifier `rlq` (0, 2 or 3):
    /// `members[i]` is extent `i` (`None` when missing).
    pub fn raid5ee(
        rlq: u8,
        chunk: u64,
        dev_bytes: u64,
        members: Vec<Option<SharedSource>>,
        name: String,
    ) -> Result<Self, ArrayError> {
        if !matches!(rlq, 0 | 2 | 3) {
            return Err(ArrayError::Unsupported(format!("DDF RAID 5EE qualifier {rlq}")));
        }
        Self::build(Scheme::Raid5ee(rlq), chunk, dev_bytes, members, name)
    }

    fn build(
        scheme: Scheme,
        chunk: u64,
        dev_bytes: u64,
        members: Vec<Option<SharedSource>>,
        name: String,
    ) -> Result<Self, ArrayError> {
        let n = members.len();
        let (min, spare) = match scheme {
            Scheme::Raid6(_) => (4, 2),
            Scheme::Raid5ee(_) => (3, 1),
        };
        if !(min..=64).contains(&n) {
            return Err(ArrayError::Invalid(format!("{} with {n} disks", Self::level_name(scheme))));
        }
        if chunk < 512 || chunk % 512 != 0 || chunk > 1 << 30 {
            return Err(ArrayError::Invalid(format!("chunk size {chunk}")));
        }
        let found = members.iter().flatten().count();
        if found + spare < n {
            return Err(ArrayError::TooFew { found, needed: n - spare });
        }
        let len = (dev_bytes / chunk)
            .checked_mul(chunk)
            .and_then(|b| b.checked_mul(n as u64 - 2))
            .ok_or_else(|| ArrayError::Invalid("size".into()))?;
        Ok(Self { members, scheme, chunk, len, name })
    }

    fn level_name(scheme: Scheme) -> &'static str {
        match scheme {
            Scheme::Raid6(_) => "RAID 6",
            Scheme::Raid5ee(_) => "RAID 5EE",
        }
    }

    /// For stripe `s`: (P disk, Q disk or RAID 5EE's spare strip, whether
    /// that one is Q, the disk holding data block `k`).
    fn place(&self, s: u64, k: usize) -> (usize, usize, bool, usize) {
        let n = self.members.len();
        let nn = n as u64;
        match self.scheme {
            Scheme::Raid6(N_CONTINUE) => {
                let p = n - 1 - (s % nn) as usize;
                (p, (p + n - 1) % n, true, (p + 1 + k) % n)
            }
            Scheme::Raid6(l) => {
                let p = if l == ZERO_RESTART { (s % nn) as usize } else { n - 1 - ((s + 1) % nn) as usize };
                if p == n - 1 { (p, 0, true, k + 1) } else { (p, p + 1, true, if k >= p { k + 2 } else { k }) }
            }
            // DDF 1.2 Eq. 37–40: P = j mod N, the spare right after it.
            Scheme::Raid5ee(0) => {
                let p = (s % nn) as usize;
                let h = (p + 1) % n;
                let i = if k < p && k < h {
                    k
                } else if k < p {
                    k + 1
                } else {
                    k + 2
                };
                (p, h, false, i)
            }
            // Eq. 43–46: P = (N−1) − (j mod N), the spare right before it.
            Scheme::Raid5ee(2) => {
                let p = n - 1 - (s % nn) as usize;
                let h = (p + n - 1) % n;
                let i = if k < h && k < p {
                    k
                } else if k < h {
                    k + 1
                } else {
                    k + 2
                };
                (p, h, false, i)
            }
            // Eq. 49–52 (and the errata's Figure 17): data continues after P.
            Scheme::Raid5ee(_) => {
                let p = n - 1 - (s % nn) as usize;
                (p, (p + n - 1) % n, false, (p + 1 + k) % n)
            }
        }
    }

    fn member(&self, i: usize, off: u64, buf: &mut [u8]) -> bool {
        match self.members.get(i) {
            Some(Some(m)) => m.read_at(off, buf).is_ok(),
            _ => false,
        }
    }

    fn unreadable(offset: u64) -> ReadError {
        ReadError::Io {
            offset,
            source: io::Error::new(io::ErrorKind::InvalidData, "not readable from the disks that are here"),
        }
    }

    fn piece(&self, off: u64, buf: &mut [u8]) -> Result<usize, ReadError> {
        let n = self.members.len();
        let c = self.chunk;
        let dd = n as u64 - 2;
        let (chunk, inn) = (off / c, off % c);
        let (s, k) = (chunk / dd, (chunk % dd) as usize);
        let (p, q, is_q, dev) = self.place(s, k);
        let len = buf.len().min((c - inn) as usize);
        let out = &mut buf[..len];
        let moff = s * c + inn;
        if self.member(dev, moff, out) {
            return Ok(len);
        }
        // Rebuild: the stripe in disk order, P's and Q's places zeros.
        let zeros = vec![0u8; len];
        let mut blocks: Vec<Option<Vec<u8>>> = Vec::with_capacity(n);
        for i in 0..n {
            if i == dev || i == p || i == q {
                blocks.push(None);
                continue;
            }
            let mut b = vec![0u8; len];
            blocks.push(self.member(i, moff, &mut b).then_some(b));
        }
        let read = |i: usize| {
            let mut b = vec![0u8; len];
            self.member(i, moff, &mut b).then_some(b)
        };
        // RAID 5EE's spare strip is in no parity: its place counts as zeros.
        let (pb, qb) = (read(p), if is_q { read(q) } else { None });
        let data: Vec<Option<&[u8]>> = blocks
            .iter()
            .enumerate()
            .map(|(i, b)| if i == p || i == q { Some(zeros.as_slice()) } else { b.as_deref() })
            .collect();
        if parity::rebuild(&data, pb.as_deref(), qb.as_deref(), dev, out) {
            Ok(len)
        } else {
            log::trace!("raid6 {}: stripe {s} can't be rebuilt", self.name);
            Err(Self::unreadable(off))
        }
    }
}

impl BlockSource for Rotating {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.members.iter().flatten().map(|m| m.sector_size()).max().unwrap_or(512).max(512)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len)?;
        let mut pos = 0;
        while pos < buf.len() {
            pos += self.piece(offset + pos as u64, &mut buf[pos..])?;
        }
        Ok(())
    }

    fn describe(&self) -> String {
        let missing = self.members.iter().filter(|m| m.is_none()).count();
        format!(
            "{} array {} ({} disks, {missing} missing)",
            Self::level_name(self.scheme),
            self.name,
            self.members.len()
        )
    }
}
