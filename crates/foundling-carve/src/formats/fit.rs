//! Garmin and other sports devices' activity files (`.fit`, Flexible and
//! Interoperable Data Transfer).
//!
//! A FIT file is a 12- or 14-byte header recording the size of the data
//! that follows, the data records, and a CRC-16 of everything before it.
//! The length is plainly recorded and the CRC covers every byte: a file
//! whose CRC matches is verified. Several FIT files may be chained one
//! after another in one file; they're followed. Written from the FIT
//! protocol's public description (header, record headers, the CRC).
//!
//! Dated from the `file_id` message's `time_created` (seconds since
//! 1989-12-31), named after what the file holds (an activity, a course…).

use super::{damage_in, timestamp_from_secs};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Fit;

/// The longest file followed.
const MAX_LEN: u64 = 256 << 20;
/// FIT time 0 is 1989-12-31 00:00:00 UTC: 7304 days after 1970-01-01.
const FIT_EPOCH_DAYS: i64 = 7304;

/// CRC-16 as FIT uses it (CRC-16/ARC: polynomial 0xA001, reflected).
pub(crate) fn crc16(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc ^= u16::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xA001 } else { crc >> 1 };
        }
    }
    crc
}

/// A header at `h`: its size and the size of the data after it.
fn header(h: &[u8]) -> Option<(u64, u64)> {
    let hs = *h.first()?;
    if !matches!(hs, 12 | 14) || h.get(8..12)? != b".FIT" || !(1..=2).contains(&(h[1] >> 4)) {
        return None;
    }
    let size = u32::from_le_bytes(h[4..8].try_into().ok()?);
    if hs == 14 {
        let stored = u16::from_le_bytes(h[12..14].try_into().ok()?);
        if stored != 0 && stored != crc16(0, &h[..12]) {
            return None;
        }
    }
    (size > 0).then_some((u64::from(hs), u64::from(size)))
}

impl Format for Fit {
    fn name(&self) -> &'static str {
        "fit"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[12, 14])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // The first record is a definition message.
        header(h).is_some_and(|(hs, _)| h[hs as usize] & 0x40 != 0)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let mut pos = 0u64;
        let mut first = None;
        loop {
            let Some((hs, size)) = r.bytes(start + pos, 14).as_deref().and_then(header) else {
                if pos == 0 {
                    return why::not(why::FAILED_VALIDATION);
                }
                break;
            };
            let end = pos + hs + size + 2;
            if end > avail {
                if pos > 0 {
                    break;
                }
                return Some(Carved::new(avail, "fit", Category::Other, Check::DamagedFrom { intact: avail }));
            }
            let data = r.bytes(start + pos, (hs + size) as usize)?;
            let stored = r.u16le(start + pos + hs + size)?;
            if crc16(0, &data) != stored {
                if pos > 0 {
                    break;
                }
                // Where it went wrong, if it shows; otherwise only the
                // header is known good.
                let intact = damage_in(r, start + hs, start + end, false).map_or(hs, |at| at - start);
                return Some(Carved::new(end, "fit", Category::Other, Check::DamagedFrom { intact }));
            }
            if first.is_none() {
                first = Some(data[hs as usize..].to_vec());
            }
            pos = end;
        }
        let mut c = Carved::new(pos, "fit", Category::Other, Check::Verified);
        if let Some((kind, created)) = first.as_deref().and_then(file_id) {
            c.taken = created.and_then(|t| timestamp_from_secs(i64::from(t), FIT_EPOCH_DAYS));
            c.title = kind.map(str::to_string);
        }
        Some(c)
    }
}

/// One field of a definition message: its number and size.
type Field = (u8, u8);

/// A definition message: global number, big-endian, fields, and the bytes
/// of developer fields.
type Definition = (u16, bool, Vec<Field>, usize);

/// The `file_id` message (global number 0): what kind of file it is and
/// when it was made. Walks the records until it's found.
fn file_id(data: &[u8]) -> Option<(Option<&'static str>, Option<u32>)> {
    // Per local message type: global number, big-endian, fields, extra
    // bytes of developer fields.
    let mut defs: [Option<Definition>; 16] = Default::default();
    let mut pos = 0usize;
    for _ in 0..64 {
        let rh = *data.get(pos)?;
        pos += 1;
        if rh & 0x80 != 0 {
            // A compressed-timestamp data message.
            let (_, _, fields, dev) = defs[usize::from((rh >> 5) & 3)].as_ref()?;
            pos += fields.iter().map(|f| usize::from(f.1)).sum::<usize>() + dev;
            continue;
        }
        let local = usize::from(rh & 0x0F);
        if rh & 0x40 != 0 {
            let big = *data.get(pos + 1)? == 1;
            let g = data.get(pos + 2..pos + 4)?;
            let global = if big { u16::from_be_bytes([g[0], g[1]]) } else { u16::from_le_bytes([g[0], g[1]]) };
            let n = usize::from(*data.get(pos + 4)?);
            let mut fields = Vec::with_capacity(n);
            for i in 0..n {
                let f = data.get(pos + 5 + 3 * i..pos + 8 + 3 * i)?;
                fields.push((f[0], f[1]));
            }
            pos += 5 + 3 * n;
            let mut dev = 0;
            if rh & 0x20 != 0 {
                let nd = usize::from(*data.get(pos)?);
                for i in 0..nd {
                    dev += usize::from(*data.get(pos + 2 + 3 * i)?);
                }
                pos += 1 + 3 * nd;
            }
            defs[local] = Some((global, big, fields, dev));
            continue;
        }
        let (global, big, fields, dev) = defs[local].as_ref()?;
        if *global == 0 {
            let mut at = pos;
            let (mut kind, mut created) = (None, None);
            for &(num, size) in fields {
                let v = data.get(at..at + usize::from(size))?;
                match (num, size) {
                    (0, 1) => {
                        kind = match v[0] {
                            4 => Some("Activity"),
                            5 => Some("Workout"),
                            6 => Some("Course"),
                            9 => Some("Weight"),
                            32 => Some("Monitoring"),
                            _ => None,
                        }
                    }
                    (4, 4) => {
                        let b = [v[0], v[1], v[2], v[3]];
                        let t = if *big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) };
                        created = (t != 0 && t != u32::MAX).then_some(t);
                    }
                    _ => {}
                }
                at += usize::from(size);
            }
            return Some((kind, created));
        }
        pos += fields.iter().map(|f| usize::from(f.1)).sum::<usize>() + dev;
    }
    None
}
