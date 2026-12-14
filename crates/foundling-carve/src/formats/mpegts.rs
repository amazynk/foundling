//! MPEG transport streams: TV recordings and HDV camcorder video (188-byte
//! packets, named `.m2t`, since `.ts` is just as often TypeScript source),
//! and AVCHD/Blu-ray camcorder video (`.mts`/`.m2ts`, each packet led by a
//! 4-byte arrival time stamp).
//!
//! A stream is a run of packets each starting with the sync byte `0x47`.
//! It must start with a table (PAT, SDT or SIT), as recorders write them,
//! and hold at least 64 packets in a row. There is no end marker, so the run
//! ends where the sync bytes stop. A `.mts` is always a whole number of
//! 6144-byte aligned units, so one that stops elsewhere was cut off; and
//! either kind that stops at a block boundary where another file starts was
//! overwritten there.
//!
//! Packet framing follows binal's `mpeg_ts_content.rs` (MIT OR Apache-2.0,
//! see `docs/THIRD-PARTY.md`).

use super::{chain_end_known, stops_at_other_file};
use crate::{Carved, Category, Check, Format, Reader, why};

const MAX_LEN: u64 = 8 << 30;
const MIN_PACKETS: u64 = 64;
const ALIGNED_UNIT: u64 = 6144;

/// `.m2t`: 188-byte packets.
#[derive(Debug)]
pub struct MpegTs;

/// `.mts`/`.m2ts`: 192-byte packets. The time stamp in front can start
/// with any byte, so this format is asked at every block.
#[derive(Debug)]
pub struct M2ts;

/// A packet that starts a table section recorders put first.
fn table_packet(p: &[u8]) -> bool {
    let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
    let table = match pid {
        0 => 0x00,
        0x11 => 0x42,
        0x1F => 0x7F,
        _ => return false,
    };
    // No error, unit start, payload only, pointer field 0, section syntax.
    p[0] == 0x47 && p[1] & 0xC0 == 0x40 && p[3] & 0x30 == 0x10 && p[4] == 0 && p[5] == table && p[6] & 0x80 != 0
}

impl Format for MpegTs {
    fn name(&self) -> &'static str {
        "mpeg-ts"
    }

    fn interior_matches(&self) -> bool {
        true
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x47])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        table_packet(h)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        walk(r, start, 188, 0, "m2t")
    }
}

impl Format for M2ts {
    fn name(&self) -> &'static str {
        "m2ts"
    }

    fn interior_matches(&self) -> bool {
        true
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        table_packet(&h[4..])
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        walk(r, start, 192, 4, "mts")
    }
}

fn walk(r: &Reader<'_>, start: u64, step: u64, sync: u64, ext: &'static str) -> Option<Carved> {
    const CHUNK: u64 = 1 << 20;
    let limit = (r.len() - start).min(MAX_LEN);
    let chunk = CHUNK / step * step;
    let mut len = 0u64;
    let mut ran_out = false;
    'outer: loop {
        let n = chunk.min(limit - len);
        let buf = r.bytes(start + len, n as usize)?;
        let mut i = 0usize;
        while i as u64 + step <= n {
            if buf[i + sync as usize] != 0x47 || buf[i + sync as usize + 1] & 0x80 != 0 {
                break 'outer;
            }
            i += step as usize;
            len += step;
        }
        if n < chunk || len + step > limit {
            ran_out = len + step > limit;
            break;
        }
    }
    if len < MIN_PACKETS * step {
        return why::not(why::TOO_SMALL);
    }
    let other = stops_at_other_file(r, start + len - step, start + len);
    let check = match (ran_out || (sync > 0 && !len.is_multiple_of(ALIGNED_UNIT)), other) {
        (_, Some(at)) => Check::DamagedFrom { intact: at - start },
        (true, None) => Check::DamagedFrom { intact: len },
        (false, None) => Check::StructureOk,
    };
    Some(
        Carved::new(len, ext, Category::Video, check)
            .end_uncertain_if(!chain_end_known(start + len - step, start + len)),
    )
}
