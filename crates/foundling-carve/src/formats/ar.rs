//! Unix archives (`.a`, `ar`) and Debian packages (`.deb`, an `ar`
//! archive of three members).
//!
//! An archive is `!<arch>` and a chain of members, each a 60-byte header
//! (name, time, size in decimal, a closing `` `\n``) and its data padded
//! to an even length. A Debian package is whole when its `debian-binary`,
//! `control.tar.*` and `data.tar.*` members are all there. A plain archive
//! records no end: its chain is followed until a header doesn't check out,
//! and it's whole when it stops cleanly, as a stream is. Member data can
//! be any bytes (compressed tars): an intruder shows only as another
//! file's start at a block boundary (other than a member's own start). Header layout follows binal's
//! `archive/ar.rs` (MIT OR Apache-2.0, see `docs/THIRD-PARTY.md`).

use super::misc::stream_end;
use super::{chain_end_known, foreign_header_except, timestamp_from_secs};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Ar;

const MAX_LEN: u64 = 16 << 30;
const MAX_MEMBERS: u32 = 1 << 20;

/// A decimal field (space-padded).
fn decimal(f: &[u8]) -> Option<u64> {
    let s = std::str::from_utf8(f).ok()?.trim_end_matches(' ');
    (!s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())).then(|| s.parse().ok())?
}

/// A member header: name, time, data size.
fn header(h: &[u8]) -> Option<(String, u64, u64)> {
    if h.get(58..60)? != b"`\n" || !h[..58].iter().all(|&c| (0x20..0x7F).contains(&c)) {
        return None;
    }
    let name = String::from_utf8_lossy(&h[..16]).trim_end().to_string();
    let mtime = decimal(&h[16..28]).unwrap_or(0);
    let size = decimal(&h[48..58])?;
    (!name.is_empty()).then_some((name, mtime, size))
}

impl Format for Ar {
    fn name(&self) -> &'static str {
        "ar"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"!")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h.starts_with(b"!<arch>\n") && h[8..24].iter().all(|&c| (0x20..0x7F).contains(&c))
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let mut pos = 8u64;
        let mut names = Vec::new();
        let mut newest = 0u64;
        let mut last = pos;
        let mut members = Vec::new();
        for _ in 0..MAX_MEMBERS {
            let Some((name, mtime, size)) = r.bytes(start + pos, 60).and_then(|h| header(&h)) else { break };
            last = pos;
            let next = pos + 60 + size.next_multiple_of(2);
            if pos + 60 + size > avail {
                if names.is_empty() {
                    return why::not(why::TRUNCATED);
                }
                return Some(Carved::new(avail, "a", Category::Archive, Check::DamagedFrom { intact: pos }));
            }
            newest = newest.max(mtime);
            members.push(start + pos + 60);
            names.push(name);
            pos = next.min(avail);
            let deb = names.first().is_some_and(|n| n == "debian-binary");
            if deb && names.len() == 3 {
                break;
            }
        }
        if names.is_empty() {
            return why::not(why::FAILED_VALIDATION);
        }
        let deb = names.first().is_some_and(|n| n == "debian-binary");
        let ext = if deb { "deb" } else { "a" };
        let complete =
            !deb || (names.len() == 3 && names[1].starts_with("control.tar") && names[2].starts_with("data.tar"));
        let check = if !complete {
            Check::DamagedFrom { intact: pos }
        } else if let Some(at) = foreign_header_except(r, start + 8, start + pos, &members) {
            Check::DamagedFrom { intact: at - start }
        } else if deb {
            Check::StructureOk
        } else {
            // The chain may have stopped because another file took over.
            stream_end(r, start, last, pos)
        };
        // A plain archive records no end: its chain may go on elsewhere.
        let open = !deb && !chain_end_known(start + last, start + pos);
        let mut c = Carved::new(pos, ext, Category::Archive, check).end_uncertain_if(open);
        c.taken = timestamp_from_secs(newest as i64, 0).filter(|_| newest > 0);
        Some(c)
    }
}
