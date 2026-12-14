//! RAR archives: RAR 1.3/1.4 (`RE~^`), RAR 1.5 to 4.x (`Rar!` with
//! version byte 0) and RAR 5 (`Rar!` with version byte 1), self-extracting
//! ones too (their RAR part is found by its signature, see below).
//!
//! A RAR 1.5 to 5 file is a chain of headers, each with a CRC of itself,
//! each followed by the data it describes, up to an end-of-archive header:
//! the end is plainly recorded. Every header's CRC must match and the chain
//! must reach that end header. RAR 1.5 and 2.x archives often have no end
//! header: there the chain ends where the next bytes aren't a header (and
//! if a block boundary lies there, the end is uncertain: the archive may go
//! on in a piece stored elsewhere). RAR 1.3 headers have no CRC and no end
//! marker: the walk follows file headers while they make sense (sizes,
//! method, flags, a printable name) and ends where they stop.
//!
//! Then every member's data is checked, as far as it can be here:
//!
//! - stored data is read and its CRC-32 (RAR 1.5 and later), BLAKE2sp
//!   (RAR 5, when recorded) or 16-bit rolling checksum (RAR 1.3) checked;
//! - compressed data is decoded (see [`crate::decomp::rar`]) and what it
//!   decodes to checked the same way. Nothing decoded is kept. A solid
//!   archive's members share one history: they are decoded in order,
//!   through one decoder, from the first member that doesn't continue
//!   another;
//! - encrypted data (or headers) can't be checked without the password,
//!   nor can a member continued from or into another volume of a
//!   multi-volume set (only the packed CRC-32 of a part continued in the
//!   next volume is checked), one that continues a solid history begun in
//!   another volume, an unknown method, or one too big to decode here
//!   ([`MAX_OUT`] bytes decoded in all, members up to the decoders' memory
//!   bound): inside such data another file's header at a block boundary
//!   (or, in AES-encrypted data, a block of zeros) is where the archive
//!   was overwritten, and the archive is structurally sound at best.
//!
//! Archives whose every member was checked so are verified. A header whose
//! CRC fails makes the archive damaged from that header; a member whose
//! data doesn't decode, from another file's header inside its data
//! (where it was overwritten), or else from its start; a member whose
//! checksum doesn't match, from its start. Archives whose headers are
//! encrypted can't be walked: they're kept, with a guessed length, as
//! structurally sound with an uncertain end.
//!
//! A self-extracting archive is a program with the archive appended: the
//! program is found as a program, damaged from its end with a guessed
//! length (see `exe.rs`), and the archive, when its signature lies on a
//! block boundary (usual: programs are aligned to 512 bytes), as a RAR of
//! its own.
//!
//! Named from the folder all files are in, dated from the newest file.
//! Header layouts and the container walk follow binal's
//! `archive/rar_content.rs`, `archive/rar4_content.rs` and
//! `archive/rar13_content.rs` (MIT OR Apache-2.0), with which bytes RAR
//! 1.5 to 2.9 leave out of a header's CRC as the `rars` crate
//! (Apache-2.0) reads them; see `docs/THIRD-PARTY.md`.

use foundling_core::Timestamp;

use super::cfb::filetime;
use super::sevenzip::common_folder;
use super::{GRID, chain_end_known, damage_in, open_end, timestamp_from_secs};
use crate::decomp::blake2sp::Blake2sp;
use crate::decomp::rar::{self as unrar, Codec};
use crate::decomp::{Limits, Out, Stop};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Rar;

const SIG4: [u8; 7] = *b"Rar!\x1a\x07\x00";
const SIG5: [u8; 8] = *b"Rar!\x1a\x07\x01\x00";
const SIG13: [u8; 4] = *b"RE~^";
const MAX_LEN: u64 = 64 << 30;
const MAX_HEADERS: u64 = 1 << 20;
/// How many bytes after an archive with no end header show that no
/// header follows there (a header's fixed part, with room to spare).
const NEXT_HEAD: u64 = 32;
/// Stored data read to check checksums, at most.
const VERIFY_BUDGET: u64 = 1 << 30;
/// The most bytes decoded from one archive.
pub(crate) const MAX_OUT: u64 = 4 << 30;

/// What a member's data should come to.
#[derive(Debug, Clone, Copy, Default)]
struct Want {
    /// Unpacked size.
    size: u64,
    crc: Option<u32>,
    blake: Option<[u8; 32]>,
    /// RAR 1.3's 16-bit rolling checksum.
    sum13: Option<u16>,
}

/// How a member's data can be checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    /// As it is.
    Stored,
    /// Decoded.
    Coded(Codec),
    /// Not at all: judged by its framing (`zeros`: the data never holds a
    /// block of zeros, being AES-encrypted).
    Unchecked { zeros: bool },
}

/// One stretch of member (or service) data.
#[derive(Debug, Clone, Copy)]
struct Member {
    /// Where its data starts, relative to the archive's start.
    at: u64,
    packed: u64,
    want: Want,
    how: How,
    /// Continues the previous member's compression history.
    solid: bool,
    /// A file's data (rather than a comment, a recovery record...).
    file: bool,
}

/// What the walk found.
#[derive(Debug, Default)]
struct Walk {
    names: Vec<String>,
    newest: Option<Timestamp>,
    members: Vec<Member>,
    /// Something in it can't be checked here (a member split across
    /// volumes, say), whatever its data does.
    partial: bool,
    /// No end header: where the last header starts (relative), for
    /// [`chain_end_known`].
    no_end_marker: Option<u64>,
}

impl Walk {
    fn date(&mut self, t: Option<Timestamp>) {
        if let Some(t) = t {
            self.newest = Some(self.newest.map_or(t, |n| n.max(t)));
        }
    }
}

/// Why a walk stopped short.
enum End {
    /// Not a RAR file after all.
    NotRar,
    /// Good up to here (relative): the header there is bad, or missing.
    At(u64),
    /// Headers are encrypted from here on (relative).
    Encrypted(u64),
}

impl Format for Rar {
    fn name(&self) -> &'static str {
        "rar"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"R")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // RAR 1.5 to 4's archive header follows the marker at once; RAR
        // 1.3's main header is 7 bytes or more, and its first file header
        // is plausible when it follows at once.
        (h[..7] == SIG4 && h[9] == 0x73)
            || h[..8] == SIG5
            || (h[..4] == SIG13 && {
                let size = u16::from_le_bytes([h[4], h[5]]);
                size >= 7 && (size > 7 || head13(&h[7..]).is_some())
            })
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let mut w = Walk::default();
        let head = r.bytes(start, 8)?;
        let res = if head[..] == SIG5 {
            walk5(r, start, limit, &mut w)
        } else if head[..7] == SIG4 {
            walk4(r, start, limit, &mut w)
        } else {
            walk13(r, start, limit, &mut w)
        };
        let title = common_folder(w.names.iter().map(String::as_str));
        let len = match res {
            Ok(len) => len,
            Err(End::NotRar) => return why::not(why::FAILED_VALIDATION),
            Err(End::At(at)) => {
                let len = open_end(r, start, at, limit);
                let mut c = Carved::new(len, "rar", Category::Archive, Check::DamagedFrom { intact: at });
                c.title = title;
                return Some(c);
            }
            Err(End::Encrypted(at)) => {
                // Can't be walked without the password: kept whole, as far
                // as can be told, with a guessed end.
                let len = open_end(r, start, at, limit);
                let mut c = Carved::new(len, "rar", Category::Archive, Check::StructureOk).end_uncertain_if(true);
                c.title = title;
                return Some(c);
            }
        };
        let check = match check_data(r, start, &w) {
            Ok(true) if !w.partial => Check::Verified,
            Ok(_) => Check::StructureOk,
            Err(intact) => Check::DamagedFrom { intact },
        };
        // With no end header, the end is where the headers stop: certain
        // only if nothing can have cut the archive there: no block
        // boundary at its end or within the bytes that showed no header
        // follows ([`NEXT_HEAD`]), nor, when its last member's data wasn't
        // checked, inside that member.
        let uncertain = w.no_end_marker.is_some_and(|last| {
            let checked = w.members.last().is_some_and(|m| !matches!(m.how, How::Unchecked { .. }));
            let end = start + len;
            end.next_multiple_of(GRID) - end < NEXT_HEAD || !checked && !chain_end_known(start + last, end)
        });
        let mut c = Carved::new(len, "rar", Category::Archive, check).end_uncertain_if(uncertain);
        c.title = title;
        c.taken = w.newest;
        Some(c)
    }
}

/// Check every member's data. `Ok(true)` when all of it was checked and
/// is right, `Ok(false)` when some couldn't be, `Err(intact)` (relative)
/// where it's damaged.
fn check_data(r: &Reader<'_>, start: u64, w: &Walk) -> Result<bool, u64> {
    let mut all = true;
    let mut stored_budget = VERIFY_BUDGET;
    let mut budget = MAX_OUT;
    // A data range that can't be checked: damaged where another file
    // starts in it (or a block of zeros, in encrypted data).
    let unchecked = |m: &Member, zeros: bool| match damage_in(r, start + m.at, start + m.at + m.packed, zeros) {
        Some(at) => Err(at - start),
        None => Ok(()),
    };
    // The solid group being gathered: its codec and members.
    let mut group: Option<(Codec, Vec<usize>)> = None;
    let mut groups: Vec<(Codec, Vec<usize>)> = Vec::new();
    for (i, m) in w.members.iter().enumerate() {
        match m.how {
            How::Stored => {
                if m.packed != m.want.size {
                    // Stored data that isn't its own size.
                    return Err(m.at / GRID * GRID);
                }
                if m.packed > stored_budget {
                    all = false;
                    unchecked(m, false)?;
                    continue;
                }
                stored_budget -= m.packed;
                let mut sums = Sums::new(std::slice::from_ref(&m.want));
                let mut q = 0u64;
                while q < m.packed {
                    let k = (m.packed - q).min(1 << 20);
                    let data = r.bytes(start + m.at + q, k as usize).ok_or(m.at)?;
                    if sums.put(&data).is_err() {
                        return Err(m.at / GRID * GRID);
                    }
                    q += k;
                }
            }
            How::Coded(codec) if !m.file => groups.push((codec, vec![i])),
            How::Coded(codec) if !m.solid => {
                groups.extend(group.take());
                group = Some((codec, vec![i]));
            }
            How::Coded(codec) => match &mut group {
                Some((c, g)) if *c == codec => g.push(i),
                // Its history began elsewhere (another volume, or a
                // member that can't be decoded).
                _ => {
                    groups.extend(group.take());
                    all = false;
                    unchecked(m, false)?;
                }
            },
            How::Unchecked { zeros } => {
                all = false;
                if m.file && m.solid {
                    groups.extend(group.take());
                }
                unchecked(m, zeros)?;
            }
        }
    }
    groups.extend(group);
    for (codec, g) in groups {
        let wants: Vec<Want> = g.iter().map(|&i| w.members[i].want).collect();
        let packed: Vec<unrar::Member> = g
            .iter()
            .map(|&i| {
                let m = &w.members[i];
                unrar::Member { at: start + m.at, packed: m.packed, size: m.want.size }
            })
            .collect();
        let mut sums = Sums::new(&wants);
        let lim = Limits { max_out: budget, ..Limits::default() };
        let res = unrar::group(r, codec, &packed, &mut sums, &lim);
        budget = budget.saturating_sub(sums.total);
        match res {
            Ok(()) => {}
            Err((stop, k)) => {
                if let Some(j) = sums.mismatch {
                    // Decodes, but to something else: from its start.
                    return Err(w.members[g[j]].at / GRID * GRID);
                }
                let k = k.min(g.len() - 1);
                if stop.is_damage() {
                    // Doesn't decode: where it was overwritten, if that
                    // shows, else from its start.
                    let m = &w.members[g[k]];
                    let at = damage_in(r, start + m.at, start + m.at + m.packed, false).map_or(m.at, |at| at - start);
                    return Err(at / GRID * GRID);
                }
                // Can't be decoded here: the rest of the group is judged
                // by its framing.
                all = false;
                for &i in &g[sums.i.min(k)..] {
                    unchecked(&w.members[i], false)?;
                }
            }
        }
    }
    Ok(all)
}

/// Checks what members' data comes to, one member after another.
struct Sums<'a> {
    wants: &'a [Want],
    /// The member being summed, and how much of it so far.
    i: usize,
    done: u64,
    crc: crc32fast::Hasher,
    blake: Blake2sp,
    sum13: u16,
    /// A member whose checksum didn't match.
    mismatch: Option<usize>,
    total: u64,
}

impl<'a> Sums<'a> {
    fn new(wants: &'a [Want]) -> Self {
        let mut s = Self {
            wants,
            i: 0,
            done: 0,
            crc: crc32fast::Hasher::new(),
            blake: Blake2sp::default(),
            sum13: 0,
            mismatch: None,
            total: 0,
        };
        // Empty members come to nothing at once.
        let _ = s.close_done();
        s
    }

    /// Close every member that has all its bytes.
    fn close_done(&mut self) -> Result<(), Stop> {
        while let Some(want) = self.wants.get(self.i).filter(|w| w.size == self.done) {
            let crc = std::mem::take(&mut self.crc).finalize();
            let blake = std::mem::take(&mut self.blake).finalize();
            let sum13 = std::mem::take(&mut self.sum13);
            let ok = want.crc.is_none_or(|c| c == crc)
                && want.blake.is_none_or(|b| b == blake)
                && want.sum13.is_none_or(|s| s == sum13);
            if !ok {
                self.mismatch = Some(self.i);
                return Err(Stop::Bad);
            }
            self.i += 1;
            self.done = 0;
        }
        Ok(())
    }
}

impl Out for Sums<'_> {
    fn put(&mut self, mut data: &[u8]) -> Result<(), Stop> {
        self.total += data.len() as u64;
        while !data.is_empty() {
            let want = self.wants.get(self.i).ok_or(Stop::Bad)?;
            let n = (want.size - self.done).min(data.len() as u64) as usize;
            let (now, rest) = data.split_at(n);
            self.crc.update(now);
            if want.blake.is_some() {
                self.blake.update(now);
            }
            if want.sum13.is_some() {
                for &b in now {
                    self.sum13 = self.sum13.wrapping_add(u16::from(b)).rotate_left(1);
                }
            }
            self.done += n as u64;
            data = rest;
            self.close_done()?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- RAR 5

/// RAR 5's variable-length integer: 7 bits a byte, low first.
fn vint(b: &[u8], p: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for i in 0..10 {
        let x = *b.get(*p)?;
        *p += 1;
        v |= u64::from(x & 0x7F) << (7 * i);
        if x & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn walk5(r: &Reader<'_>, start: u64, limit: u64, w: &mut Walk) -> Result<u64, End> {
    let mut pos = 8u64;
    for n in 0..MAX_HEADERS {
        let stop = if n == 0 { End::NotRar } else { End::At(pos) };
        let Some(pre) = r.bytes(start + pos, 7).filter(|_| pos + 7 <= limit) else { return Err(stop) };
        let mut p = 4usize;
        let Some(size) = vint(&pre, &mut p).filter(|&s| (2..=2 << 20).contains(&s)) else { return Err(stop) };
        let hlen = p as u64 + size;
        let Some(h) = r.bytes(start + pos, hlen as usize).filter(|_| pos + hlen <= limit) else { return Err(stop) };
        if crc32fast::hash(&h[4..]) != u32::from_le_bytes([h[0], h[1], h[2], h[3]]) {
            return Err(stop);
        }
        let b = &h[..];
        let field = |p: &mut usize| vint(b, p).ok_or(End::At(pos));
        let ty = field(&mut p)?;
        let flags = field(&mut p)?;
        let extra = if flags & 1 != 0 { field(&mut p)? } else { 0 };
        let dsize = if flags & 2 != 0 { field(&mut p)? } else { 0 };
        let extra_at = usize::try_from(extra).ok().and_then(|e| (hlen as usize).checked_sub(e)).ok_or(End::At(pos))?;
        let data_at = pos + hlen;
        // Continued from the previous volume, or into the next.
        let split = flags & 0x18 != 0;
        match ty {
            // The main archive header (whether solid is per file).
            1 if n == 0 => {}
            2 | 3 => {
                let fflags = field(&mut p)?;
                let size = field(&mut p)?;
                field(&mut p)?; // attributes
                let mut mtime = None;
                if fflags & 2 != 0 {
                    mtime = Some(le32(b, p).ok_or(End::At(pos))?);
                    p += 4;
                }
                let mut crc = None;
                if fflags & 4 != 0 {
                    crc = Some(le32(b, p).ok_or(End::At(pos))?);
                    p += 4;
                }
                let comp = field(&mut p)?;
                field(&mut p)?; // host OS
                let nlen = usize::try_from(field(&mut p)?).map_err(|_| End::At(pos))?;
                let name = b.get(p..p.saturating_add(nlen)).ok_or(End::At(pos))?;
                // Extra records: encryption, a BLAKE2sp hash, times.
                let mut encrypted = false;
                let mut blake = None;
                let mut ftime = mtime.and_then(|t| timestamp_from_secs(i64::from(t), 0));
                let mut q = extra_at;
                while q < hlen as usize {
                    let rs = usize::try_from(field(&mut q)?).map_err(|_| End::At(pos))?;
                    let rec = q;
                    match field(&mut q)? {
                        1 => encrypted = true,
                        2 => {
                            if field(&mut q)? == 0 {
                                blake = b.get(q..q + 32).and_then(|x| <[u8; 32]>::try_from(x).ok());
                            }
                        }
                        // File times: Unix seconds or a Windows FILETIME.
                        3 => {
                            let tf = field(&mut q)?;
                            if tf & 2 != 0 {
                                let t = if tf & 1 != 0 {
                                    le32(b, q).and_then(|t| timestamp_from_secs(i64::from(t), 0))
                                } else {
                                    b.get(q..q + 8).and_then(|t| filetime(u64::from_le_bytes(t.try_into().ok()?)))
                                };
                                if t.is_some() {
                                    ftime = t;
                                }
                            }
                        }
                        _ => {}
                    }
                    q = rec.checked_add(rs).ok_or(End::At(pos))?;
                }
                let file = ty == 2;
                let name = String::from_utf8_lossy(name).into_owned();
                if file {
                    w.names.push(name.clone());
                    w.date(ftime);
                }
                let dir = file && fflags & 1 != 0;
                let solid = comp & 0x40 != 0;
                let method = (comp >> 7) & 7;
                let unknown_size = fflags & 8 != 0;
                if split || encrypted {
                    w.partial |= split;
                }
                let want = Want { size, crc, blake, sum13: None };
                let how = if encrypted {
                    How::Unchecked { zeros: true }
                } else if split {
                    // A part continued in the next volume records its
                    // packed data's CRC-32; the last part, the whole
                    // file's, which this volume can't check.
                    if flags & 0x10 != 0 && crc.is_some() {
                        let want = Want { size: dsize, crc, blake: None, sum13: None };
                        w.members.push(Member { at: data_at, packed: dsize, want, how: How::Stored, solid, file });
                        pos = data_at.checked_add(dsize).ok_or(End::At(pos))?;
                        continue;
                    }
                    How::Unchecked { zeros: false }
                } else if (dir && dsize == 0) || unknown_size || name == "RR" && !file {
                    How::Unchecked { zeros: false }
                } else if method == 0 {
                    How::Stored
                } else if comp & 0x3F == 0 {
                    let window = 1u64.checked_shl(17 + ((comp >> 10) & 0x1F) as u32).unwrap_or(u64::MAX);
                    How::Coded(Codec::V50 { window })
                } else {
                    // Algorithm version 1 (RAR 7's large windows) isn't
                    // decoded here.
                    How::Unchecked { zeros: false }
                };
                if !(dir && dsize == 0) {
                    let solid = file && solid;
                    w.members.push(Member { at: data_at, packed: dsize, want, how, solid, file });
                }
                if (unknown_size || crc.is_none() && blake.is_none()) && file && !dir {
                    w.partial = true;
                }
            }
            4 if n == 0 => return Err(End::Encrypted(data_at)),
            5 => return Ok(data_at + dsize),
            _ if n == 0 => return Err(End::NotRar),
            _ => {}
        }
        pos = data_at.checked_add(dsize).ok_or(End::At(pos))?;
    }
    Err(End::At(pos))
}

// ---------------------------------------------------------------- RAR 1.5 to 4

const MAIN: u8 = 0x73;
const FILE: u8 = 0x74;
const NEWSUB: u8 = 0x7A;
const ENDARC: u8 = 0x7B;

/// How far a RAR 1.5 to 4 header's CRC goes: an old-style comment kept
/// inside the archive or a file header isn't covered (nor is an old
/// comment header's packed comment).
fn crc_end(h: &[u8], ty: u8, flags: u16) -> usize {
    let end = match ty {
        MAIN if flags & 0x02 != 0 => 13,
        0x75 => 13,
        FILE if flags & 0x08 != 0 => {
            let nlen = usize::from(u16::from_le_bytes([h[26], h[27]]));
            32 + if flags & 0x100 != 0 { 8 } else { 0 } + nlen + if flags & 0x400 != 0 { 8 } else { 0 }
        }
        _ => h.len(),
    };
    end.min(h.len())
}

fn walk4(r: &Reader<'_>, start: u64, limit: u64, w: &mut Walk) -> Result<u64, End> {
    let mut pos = 7u64;
    let mut last = pos;
    let mut solid_archive = false;
    // RAR 1.5 records no per-file solid flag: in a solid archive every
    // compressed file after the first continues the one before.
    let mut coded15 = false;
    for n in 0..MAX_HEADERS {
        let stop = if n == 0 { End::NotRar } else { End::At(pos) };
        let pre = r.bytes(start + pos, 7).filter(|_| pos + 7 <= limit);
        let parsed = pre.as_ref().and_then(|pre| {
            let (ty, flags, size) =
                (pre[2], u16::from_le_bytes([pre[3], pre[4]]), u16::from_le_bytes([pre[5], pre[6]]));
            let size = u64::from(size);
            let ok = size >= 7 && (0x73..=0x7B).contains(&ty) && (n == 0) == (ty == MAIN);
            ok.then_some((ty, flags, size))
        });
        let Some((ty, flags, size)) = parsed else {
            // Not a header: the end, for an archive that needn't have an
            // end header.
            if n > 0 {
                w.no_end_marker = Some(last);
                return Ok(pos);
            }
            return Err(stop);
        };
        let Some(h) = r.bytes(start + pos, size as usize).filter(|_| pos + size <= limit) else {
            return Err(stop);
        };
        let crc = (crc32fast::hash(&h[2..crc_end(&h, ty, flags)]) & 0xFFFF) as u16;
        // Old authenticity blocks are known to carry CRCs that don't match.
        if crc != u16::from_le_bytes([h[0], h[1]]) && !matches!(ty, 0x76 | 0x79) {
            return Err(stop);
        }
        let le32 = |o: usize| le32(&h, o).ok_or(End::At(pos));
        let data_at = pos + size;
        let mut dsize = if flags & 0x8000 != 0 || matches!(ty, FILE | NEWSUB) { u64::from(le32(7)?) } else { 0 };
        last = pos;
        match ty {
            MAIN => {
                // Encrypted headers from here on.
                if flags & 0x80 != 0 {
                    return Err(End::Encrypted(data_at));
                }
                solid_archive = flags & 0x08 != 0;
            }
            FILE | NEWSUB => {
                let large = flags & 0x100 != 0;
                if large {
                    dsize |= u64::from(le32(32)?) << 32;
                }
                let mut size = u64::from(le32(11)?);
                if large {
                    size |= u64::from(le32(36)?) << 32;
                }
                let name_at = if large { 40 } else { 32 };
                let nlen = usize::from(u16::from_le_bytes([h[26], h[27]]));
                let name = h.get(name_at..name_at + nlen).ok_or(End::At(pos))?;
                let name = &name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())];
                let name = String::from_utf8_lossy(name).into_owned();
                let (unp_ver, method) = (h[24], h[25]);
                let attr = le32(28)?;
                let file = ty == FILE;
                let dir = file && (flags & 0xE0 == 0xE0 || unp_ver < 20 && attr & 0x10 != 0);
                let (split_before, split_after) = (flags & 0x01 != 0, flags & 0x02 != 0);
                let encrypted = flags & 0x04 != 0;
                let crc = le32(16)?;
                if file {
                    w.names.push(name.clone());
                    w.date(le32(20).ok().and_then(dos_time));
                }
                w.partial |= split_before || split_after;
                let codec = match unp_ver {
                    15 => Some(Codec::V15),
                    20 | 26 => Some(Codec::V20),
                    29 => Some(Codec::V29),
                    _ => None,
                };
                let mut solid = file && flags & 0x10 != 0 && unp_ver >= 20;
                let want = Want { size, crc: Some(crc), blake: None, sum13: None };
                let how = if encrypted {
                    How::Unchecked { zeros: unp_ver >= 29 }
                } else if split_before || split_after {
                    // A part continued in the next volume records its
                    // packed data's CRC-32 (from RAR 2.0 on).
                    if split_after && unp_ver >= 20 && crc != u32::MAX {
                        let want = Want { size: dsize, crc: Some(crc), blake: None, sum13: None };
                        w.members.push(Member { at: data_at, packed: dsize, want, how: How::Stored, solid, file });
                        pos = data_at.checked_add(dsize).ok_or(End::At(pos))?;
                        continue;
                    }
                    How::Unchecked { zeros: false }
                } else if dir || name == "RR" && !file {
                    How::Unchecked { zeros: false }
                } else if method == 0x30 {
                    How::Stored
                } else if let Some(codec) = codec.filter(|_| (0x31..=0x35).contains(&method)) {
                    if codec == Codec::V15 && file {
                        solid = solid_archive && coded15;
                        coded15 = true;
                    }
                    How::Coded(codec)
                } else {
                    How::Unchecked { zeros: false }
                };
                if !(dir && dsize == 0) {
                    w.members.push(Member { at: data_at, packed: dsize, want, how, solid, file });
                }
            }
            ENDARC => return Ok(data_at + dsize),
            _ => {
                if dsize > 0 {
                    let want = Want::default();
                    let how = How::Unchecked { zeros: false };
                    w.members.push(Member { at: data_at, packed: dsize, want, how, solid: false, file: false });
                }
            }
        }
        pos = data_at.checked_add(dsize).ok_or(End::At(pos))?;
        if pos > limit {
            return Err(End::At(last));
        }
    }
    Err(End::At(pos))
}

/// An MS-DOS date and time (local time).
pub(crate) fn dos_time(v: u32) -> Option<Timestamp> {
    let (date, time) = ((v >> 16) as u16, v as u16);
    let t = Timestamp {
        year: 1980 + (date >> 9),
        month: ((date >> 5) & 15) as u8,
        day: (date & 31) as u8,
        hour: (time >> 11) as u8,
        minute: ((time >> 5) & 63) as u8,
        second: ((time & 31) * 2) as u8,
        millis: 0,
        utc_offset_minutes: None,
    };
    ((1990..=2100).contains(&t.year) && (1..=12).contains(&t.month) && (1..=31).contains(&t.day) && t.hour < 24)
        .then_some(t)
}

// ---------------------------------------------------------------- RAR 1.3

/// A RAR 1.3 file header's fixed part.
const HEAD13: usize = 21;

/// A RAR 1.3 file header's fields, if they make sense (its name isn't
/// looked at): (header size, packed size, unpacked size, flags, method).
fn head13(b: &[u8]) -> Option<(u64, u64, u64, u8, u8)> {
    let b = b.get(..HEAD13)?;
    let packed = u64::from(le32(b, 0)?);
    let size = u64::from(le32(b, 4)?);
    let hsize = u64::from(u16::from_le_bytes([b[10], b[11]]));
    let (flags, unp_ver, nlen, method) = (b[17], b[18], b[19], b[20]);
    let ok = nlen > 0
        && hsize >= (HEAD13 as u64) + u64::from(nlen)
        && method <= 5
        && unp_ver <= 20
        && flags & 0xE0 == 0
        // Stored and unencrypted data is its own size.
        && (method != 0 || flags & 0x04 != 0 || packed == size);
    ok.then_some((hsize, packed, size, flags, method))
}

fn walk13(r: &Reader<'_>, start: u64, limit: u64, w: &mut Walk) -> Result<u64, End> {
    let main = r.bytes(start, 7).filter(|_| limit >= 7).ok_or(End::NotRar)?;
    let msize = u64::from(u16::from_le_bytes([main[4], main[5]]));
    let solid = main[6] & 0x08 != 0;
    if msize < 7 || msize > limit {
        return Err(End::NotRar);
    }
    let mut pos = msize;
    let mut last = pos;
    let mut coded = false;
    for n in 0..MAX_HEADERS {
        let fixed = r.bytes(start + pos, HEAD13).filter(|_| pos + HEAD13 as u64 <= limit);
        let Some((hsize, packed, size, flags, method)) = fixed.as_deref().and_then(head13) else {
            if n == 0 {
                return Err(End::NotRar);
            }
            w.no_end_marker = Some(last);
            return Ok(pos);
        };
        let fixed = fixed.unwrap_or_default();
        let nlen = usize::from(fixed[19]);
        let Some(name) = r.bytes(start + pos + HEAD13 as u64, nlen).filter(|_| pos + hsize <= limit) else {
            if n == 0 {
                return Err(End::NotRar);
            }
            return Err(End::At(pos));
        };
        // DOS names: printable, no control characters.
        if name.iter().any(|&c| c < 0x20 || c == 0x7F) {
            if n == 0 {
                return Err(End::NotRar);
            }
            w.no_end_marker = Some(last);
            return Ok(pos);
        }
        let data_at = pos + hsize;
        let end = data_at.checked_add(packed).ok_or(End::At(pos))?;
        if end > limit {
            // A header whose data the input cuts off.
            return Err(End::At(pos));
        }
        last = pos;
        let attr = fixed[16];
        let dir = attr & 0x10 != 0;
        w.names.push(String::from_utf8_lossy(&name).into_owned());
        w.date(le32(&fixed, 12).and_then(dos_time));
        let (split, encrypted) = (flags & 0x03 != 0, flags & 0x04 != 0);
        w.partial |= split;
        let want = Want { size, crc: None, blake: None, sum13: Some(u16::from_le_bytes([fixed[8], fixed[9]])) };
        let how = if split || encrypted {
            How::Unchecked { zeros: false }
        } else if method == 0 {
            How::Stored
        } else {
            How::Coded(Codec::V15)
        };
        let continues = matches!(how, How::Coded(_)) && solid && coded;
        coded |= matches!(how, How::Coded(_));
        if !(dir && packed == 0) {
            w.members.push(Member { at: data_at, packed, want, how, solid: continues, file: true });
        }
        pos = end;
    }
    Err(End::At(pos))
}
