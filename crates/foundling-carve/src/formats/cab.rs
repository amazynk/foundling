//! Microsoft cabinet files (`.cab`): installers, drivers, Windows updates.
//!
//! The header records the cabinet's length. Its folders each list a chain
//! of data blocks, and each block may carry a checksum of its (compressed)
//! bytes and records how much it holds once decoded. A compressed folder
//! (MSZIP, LZX or Quantum) is decoded block by block
//! ([`crate::decomp::cab`]): each block must decode to exactly its
//! recorded size, and the folder must hold every file put in it. The
//! cabinet is verified when every block's checksum matches and every
//! folder that can be decoded decodes. A block that doesn't match its
//! checksum, or doesn't decode to its size, is where the cabinet was
//! overwritten (for LZX and Quantum, from the block before: a block that
//! ends early only shows in the next one).
//!
//! Without checksums, a cabinet that decodes cleanly is only taken on its
//! structure, not verified: these codes have no check of their own, and a
//! changed byte often still decodes to the right sizes (a literal for
//! another of the same code length, a match offset's raw bits, an LZX
//! block stored as it is). Measured on the testkit's cabinets, about a
//! third of single-byte changes in an MSZIP block, and over half in an LZX
//! one, decode cleanly. Blocks without a checksum are also judged like
//! other compressed data (another file's header at a block boundary inside
//! means damage).
//!
//! A folder continued from a previous cabinet of a set can't be decoded
//! here (its start is in that cabinet), nor a block split into the next
//! one; nor a folder too large for the work limit: those are checked by
//! their checksums only.
//!
//! Named from the folder its files are in (or its one file), dated from
//! the newest file. The checksum, and the parameters of a Quantum folder,
//! follow binal's `archive/cab_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use foundling_core::Timestamp;

use super::damage_in;
use super::rar::dos_time;
use super::sevenzip::common_folder;
use crate::decomp::cab::{Folder, Method};
use crate::decomp::{Count, Limits};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Cab;

const MAX_BLOCKS: u64 = 1 << 20;

/// The most bytes decoded from one cabinet (a work limit: past it, the
/// folders left are checked by their checksums only).
const MAX_OUT: u64 = 4 << 30;

/// A file's `iFolder` when it is continued from the previous cabinet, into
/// the next, or both.
const FROM_PREV: u16 = 0xFFFD;
const TO_NEXT: u16 = 0xFFFE;
const PREV_AND_NEXT: u16 = 0xFFFF;

/// The cabinet checksum: little-endian words XORed together, the last
/// one to three bytes taken big-endian.
fn checksum(b: &[u8], mut seed: u32) -> u32 {
    let (words, tail) = b.as_chunks::<4>();
    for w in words {
        seed ^= u32::from_le_bytes(*w);
    }
    seed ^ tail.iter().fold(0u32, |t, &x| (t << 8) | u32::from(x))
}

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// One CFFILE entry: its size, where it starts in its folder, the folder.
struct Member {
    size: u64,
    at: u64,
    folder: u16,
}

/// The file table: the members, their names, and the newest date.
fn members(r: &Reader<'_>, start: u64, len: u64, files_at: u64, files: u16) -> Option<Files> {
    let mut list = Vec::new();
    let mut names = Vec::new();
    let mut newest: Option<Timestamp> = None;
    let mut p = 0usize;
    let table = r.bytes(start + files_at, (len - files_at).min(1 << 22) as usize)?;
    for _ in 0..files {
        let f = table.get(p..)?;
        let e = f.get(..16)?;
        let n = f[16..].iter().position(|&b| b == 0)?;
        names.push(String::from_utf8_lossy(&f[16..16 + n]).into_owned());
        if let Some(t) = dos_time((u32::from(le16(e, 10)) << 16) | u32::from(le16(e, 12))) {
            newest = Some(newest.map_or(t, |x| x.max(t)));
        }
        list.push(Member { size: u64::from(le32(e, 0)), at: u64::from(le32(e, 4)), folder: le16(e, 8) });
        p += 16 + n + 1;
    }
    Some(Files { list, names, newest })
}

struct Files {
    list: Vec<Member>,
    names: Vec<String>,
    newest: Option<Timestamp>,
}

impl Format for Cab {
    fn name(&self) -> &'static str {
        "cab"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"M")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let le32 = |o: usize| u32::from_le_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]);
        &h[..4] == b"MSCF" && le32(4) == 0 && h[24] == 3 && h[25] == 1 && le32(16) < le32(8) && le32(16) >= 36
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let h = r.bytes(start, 36)?;
        let len = u64::from(le32(&h, 8));
        let files_at = u64::from(le32(&h, 16));
        let (folders, files, flags) = (le16(&h, 26), le16(&h, 28), le16(&h, 30));
        if folders == 0 || files == 0 {
            return why::not(why::FAILED_VALIDATION);
        }
        if len > avail {
            return Some(Carved::new(avail, "cab", Category::Archive, Check::DamagedFrom { intact: avail }));
        }
        let head = r.bytes(start, files_at.min(len) as usize)?;
        let mut pos = 36usize;
        let (mut folder_reserve, mut data_reserve) = (0usize, 0usize);
        if flags & 4 != 0 {
            let r = head.get(36..40)?;
            pos += 4 + usize::from(le16(r, 0));
            folder_reserve = usize::from(r[2]);
            data_reserve = usize::from(r[3]);
        }
        // Names of the previous and next cabinet in a set.
        for bit in [1u16, 2] {
            if flags & bit != 0 {
                for _ in 0..2 {
                    pos += head.get(pos..)?.iter().position(|&b| b == 0)? + 1;
                }
            }
        }
        let mut table = Vec::with_capacity(usize::from(folders));
        for _ in 0..folders {
            let f = head.get(pos..pos + 8)?;
            pos += 8 + folder_reserve;
            let Some(method) = Method::parse(le16(f, 6)) else {
                return why::not(why::FAILED_VALIDATION);
            };
            table.push((u64::from(le32(f, 0)), le16(f, 4), method));
        }
        // The files (read before the data, but only required after it, as
        // they always were), and which folders go on in another cabinet.
        let parsed = members(r, start, len, files_at, files);
        let (from_prev, to_next) = match &parsed {
            Some(f) => (
                f.list.iter().any(|m| matches!(m.folder, FROM_PREV | PREV_AND_NEXT)),
                f.list.iter().any(|m| matches!(m.folder, TO_NEXT | PREV_AND_NEXT)),
            ),
            None => (flags & 1 != 0, flags & 2 != 0),
        };
        let damaged = |at: u64| Some(Carved::new(len, "cab", Category::Archive, Check::DamagedFrom { intact: at }));
        let mut every_sum = true;
        let mut budget = MAX_OUT;
        let mut blocks = 0u64;
        // Each folder's recorded size, and where its last block starts.
        let mut sizes = Vec::with_capacity(table.len());
        for (i, &(first, count, method)) in table.iter().enumerate() {
            let continued_from = i == 0 && from_prev;
            let continued_to = i + 1 == table.len() && to_next;
            // The chain's framing first: the folder's recorded size, and
            // the first block that doesn't fit, if one doesn't.
            let mut at = first;
            let mut total = 0u64;
            let mut starts = Vec::new();
            let mut broken = None;
            for _ in 0..count {
                blocks += 1;
                if blocks > MAX_BLOCKS || at + 8 > len {
                    broken = Some(at.min(len) / 512 * 512);
                    break;
                }
                let d = r.bytes(start + at, 8)?;
                let (size, uncomp) = (u64::from(le16(&d, 4)), le16(&d, 6));
                let data_at = at + 8 + data_reserve as u64;
                if data_at + size > len || size == 0 {
                    broken = Some(at / 512 * 512);
                    break;
                }
                starts.push(at);
                total += u64::from(uncomp);
                at = data_at + size;
            }
            sizes.push((total, starts.last().copied().unwrap_or(first.min(len))));
            // A block split into the next cabinet (recorded as holding
            // nothing) can't be decoded.
            let mut decode = starts.len();
            if continued_to && broken.is_none() {
                let split = match starts.last() {
                    Some(&a) => le16(&r.bytes(start + a + 6, 2)?, 0) == 0,
                    None => false,
                };
                if split {
                    decode -= 1;
                }
            }
            let lim = Limits { max_out: budget, ..Limits::default() };
            let mut folder = match method {
                _ if continued_from => None,
                Method::Stored => None,
                m => Folder::new(m, total, &lim).ok(),
            };
            if folder.is_some() {
                budget -= total;
            }
            let mut out = Count::default();
            for (k, &at) in starts.iter().enumerate() {
                let d = r.bytes(start + at, 8)?;
                let (sum, size, uncomp) = (le32(&d, 0), le16(&d, 4), le16(&d, 6));
                let data = r.bytes(start + at + 8 + data_reserve as u64, usize::from(size))?;
                // Decode first: an LZX or Quantum block is decoded once the
                // next one is there, and it comes first.
                if k < decode
                    && let Some(f) = &mut folder
                    && let Err(e) = f.push(&data, uncomp, &mut out)
                {
                    if e.is_damage() {
                        return damaged(starts.get(f.suspect() as usize).copied().unwrap_or(at) / 512 * 512);
                    }
                    folder = None;
                }
                if sum != 0 {
                    if checksum(&d[4..8], checksum(&data, 0)) != sum {
                        return damaged(at / 512 * 512);
                    }
                } else {
                    every_sum = false;
                    if method != Method::Stored {
                        let a = start + at + 8 + data_reserve as u64;
                        if let Some(x) = damage_in(r, a, a + u64::from(size), false) {
                            return damaged(x - start);
                        }
                    }
                }
            }
            if let Some(f) = &mut folder {
                match f.finish(&mut out) {
                    Ok(()) => {}
                    Err(e) if e.is_damage() => {
                        let at = starts.get(f.suspect() as usize).or(starts.last()).copied().unwrap_or(first);
                        return damaged(at / 512 * 512);
                    }
                    Err(_) => {}
                }
            }
            if let Some(at) = broken {
                return damaged(at);
            }
        }
        let files = parsed?;
        // Every file must lie within its folder (those going on in another
        // cabinet can't be checked here).
        for m in &files.list {
            let f = match m.folder {
                FROM_PREV | TO_NEXT | PREV_AND_NEXT => continue,
                f => usize::from(f),
            };
            let Some(&(total, last)) = sizes.get(f) else { return damaged(0) };
            if (f == 0 && from_prev) || (f + 1 == sizes.len() && to_next) {
                continue;
            }
            if m.at.checked_add(m.size).is_none_or(|end| end > total) {
                return damaged(last / 512 * 512);
            }
        }
        let check = if every_sum { Check::Verified } else { Check::StructureOk };
        let mut c = Carved::new(len, "cab", Category::Archive, check);
        c.title = common_folder(files.names.iter().map(String::as_str));
        c.taken = files.newest;
        Some(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums() {
        assert_eq!(checksum(&[1, 0, 0, 0, 2, 0, 0, 0], 0), 3);
        assert_eq!(checksum(&[1, 2, 3], 0), 0x0001_0203);
    }
}
