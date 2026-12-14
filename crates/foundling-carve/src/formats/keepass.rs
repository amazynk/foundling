//! KeePass password databases: `.kdbx` (KeePass 2) and `.kdb` (KeePass 1).
//!
//! Everything after the header is encrypted. KDBX 4 then stores the data
//! in blocks, each with its length, ending with an empty block: the end is
//! plainly recorded, and the chain must reach it. Encrypted data looks
//! random, so a block of zeros or another file's header at a block
//! boundary inside is where it was overwritten.
//!
//! KDBX 3.1 and KDB 1.x don't record where their encrypted data ends.
//! They're reported damaged, with a guessed length that runs to the first
//! blank block or other file, so nothing that may belong is left out; the
//! password check when opening tells whether it's all there.
//!
//! Header layouts follow binal's `credentials/kdbx_header.rs` and
//! `credentials/kdb_header.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use super::{damage_in, open_end};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct KeePass;

const SIG1: [u8; 4] = [0x03, 0xD9, 0xA2, 0x9A];
const KDBX: [u8; 4] = [0x67, 0xFB, 0x4B, 0xB5];
const KDB: [u8; 4] = [0x65, 0xFB, 0x4B, 0xB5];
const MAX_LEN: u64 = 1 << 30;

impl Format for KeePass {
    fn name(&self) -> &'static str {
        "keepass"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x03])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[..4] == SIG1 && (h[4..8] == KDBX && matches!(h[10], 3 | 4) && h[11] == 0 || h[4..8] == KDB)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let h = r.bytes(start, 12)?;
        let guessed = |ext: &'static str, from: u64| {
            let len = open_end(r, start, from, limit);
            Some(Carved::new(len, ext, Category::Document, Check::DamagedFrom { intact: from.min(len) }))
        };
        if h[4..8] == KDB {
            // Flags, version, seeds, IV, counts, hash, seed, rounds: 124
            // bytes. Exactly one cipher (AES or Twofish), version 3.
            let flags = r.u32le(start + 8)?;
            if (flags & 0x0A).count_ones() != 1 || r.u32le(start + 12)? >> 16 != 3 {
                return why::not(why::FAILED_VALIDATION);
            }
            return guessed("kdb", 124);
        }
        let major = u16::from_le_bytes([h[10], h[11]]);
        // Header fields: id, then a 2-byte (v3) or 4-byte (v4) length.
        let mut pos = 12u64;
        for _ in 0..64 {
            let id = r.u8(start + pos)?;
            let size =
                if major >= 4 { u64::from(r.u32le(start + pos + 1)?) } else { u64::from(r.u16le(start + pos + 1)?) };
            pos += if major >= 4 { 5 } else { 3 } + size;
            if size > 1 << 20 || id > 11 || pos > limit {
                return why::not(why::FAILED_VALIDATION);
            }
            if id == 0 {
                break;
            }
        }
        if major < 4 {
            return guessed("kdbx", pos);
        }
        // KDBX 4: the header's SHA-256 and HMAC, then blocks of HMAC,
        // length and data, ending with an empty one.
        pos += 64;
        let body = pos;
        loop {
            let Some(size) = r.u32le(start + pos + 32).filter(|_| pos + 36 <= limit) else {
                return Some(Carved::new(
                    limit,
                    "kdbx",
                    Category::Document,
                    Check::DamagedFrom { intact: pos.min(limit) },
                ));
            };
            pos += 36 + u64::from(size);
            if pos > limit {
                return Some(Carved::new(limit, "kdbx", Category::Document, Check::DamagedFrom { intact: limit }));
            }
            if size == 0 {
                break;
            }
        }
        if let Some(at) = damage_in(r, start + body, start + pos, true) {
            return Some(Carved::new(pos, "kdbx", Category::Document, Check::DamagedFrom { intact: at - start }));
        }
        Some(Carved::new(pos, "kdbx", Category::Document, Check::StructureOk))
    }
}
