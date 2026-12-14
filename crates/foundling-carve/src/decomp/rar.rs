//! RAR's compression, decoded to check a member's checksum: RAR 1.3 and
//! 1.5 (`rars`' Unpack15), 2.0 and 2.6 (`rars`' Unpack20), 2.9 to 4.x
//! (compcol's RAR 3 decoder: LZ, PPMd and the standard VM filters) and 5
//! (compcol's RAR 5 decoder, algorithm version 0).
//!
//! An adapter from those decoders to this module's conventions: what
//! comes out goes to an [`Out`] (a checksum, a counter) and is never
//! kept; the work is bounded by [`Limits`]: at most `max_out` bytes come
//! out of a group, RAR 5's window is at most `max_window`, and since the
//! other decoders take a member's whole packed data at once (and RAR 2.x
//! and 3.x also hand back its whole output), a member they decode may be
//! at most `max_window` bytes, packed and unpacked. Anything bigger is
//! [`Stop::Budget`]: it can't be checked here, which is not the file's
//! fault. Data the decoders refuse (an unknown VM program, RAR 5's ARM
//! filter, PPMd asking for more memory than allowed) is
//! [`Stop::Unsupported`]; data that doesn't decode, or that decodes to
//! other than its recorded size, is [`Stop::Bad`].
//!
//! A solid group (members sharing one history) is decoded in order
//! through one decoder: [`group`] takes its members' packed ranges and
//! sizes and sends their output, one after another, to one [`Out`].
//!
//! compcol's RAR decoders were written without RARLAB's unRAR source
//! (whose licence forbids reusing it), from libarchive's reader (BSD)
//! and the structure of The Unarchiver's and unarr's (LGPL); `rars`'
//! (Apache-2.0) likewise. See `docs/THIRD-PARTY.md`.

use std::io::Write;

use compcol::Decoder as _;

use super::{Limits, Out, Stop};

/// Which decoder a member needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// RAR 1.3's and 1.5's (unpack versions 2 in a RAR 1.3 archive, 15).
    V15,
    /// RAR 2.0's (unpack versions 20 and 26).
    V20,
    /// RAR 2.9's to 4.x's (unpack version 29).
    V29,
    /// RAR 5's (algorithm version 0), with its window in bytes.
    V50 { window: u64 },
}

/// One member of a group: its packed data's place (source offsets) and
/// its unpacked size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Member {
    pub at: u64,
    pub packed: u64,
    pub size: u64,
}

/// Where packed data comes from: the carver's stream or a slice.
pub(crate) trait Source {
    /// `n` bytes from `at`, or `None` if they aren't all there.
    fn get(&self, at: u64, n: usize) -> Option<Vec<u8>>;
}

impl Source for crate::Reader<'_> {
    fn get(&self, at: u64, n: usize) -> Option<Vec<u8>> {
        self.bytes(at, n).filter(|b| b.len() == n)
    }
}

impl Source for [u8] {
    fn get(&self, at: u64, n: usize) -> Option<Vec<u8>> {
        let at = usize::try_from(at).ok()?;
        self.get(at..at.checked_add(n)?).map(<[u8]>::to_vec)
    }
}

/// How much packed data RAR 5's decoder is handed at a time.
const CHUNK: usize = 64 * 1024;

/// Counts what goes to `out` against the group's limit.
struct Bounded<'a> {
    out: &'a mut dyn Out,
    done: u64,
    max: u64,
}

impl Bounded<'_> {
    fn put(&mut self, data: &[u8]) -> Result<(), Stop> {
        self.done = self.done.checked_add(data.len() as u64).ok_or(Stop::Budget)?;
        if self.done > self.max {
            return Err(Stop::Budget);
        }
        self.out.put(data)
    }
}

/// [`Bounded`] as an [`std::io::Write`], for `rars`' decoders: the first
/// stop is kept (an `io::Error` can't carry it).
struct Writer<'a, 'b> {
    out: &'a mut Bounded<'b>,
    stop: Option<Stop>,
}

impl Write for Writer<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self.out.put(buf) {
            Ok(()) => Ok(buf.len()),
            Err(s) => {
                self.stop.get_or_insert(s);
                Err(std::io::Error::other("stopped"))
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn from_compcol(e: compcol::Error) -> Stop {
    match e {
        compcol::Error::Unsupported => Stop::Unsupported,
        compcol::Error::OutputLimitExceeded => Stop::Budget,
        _ => Stop::Bad,
    }
}

fn from_rars(e: &rars::codec::Error) -> Stop {
    match e {
        rars::codec::Error::WorkspaceLimitExceeded(_) => Stop::Budget,
        _ => Stop::Bad,
    }
}

/// The decoder of one group, its history kept from member to member.
enum State {
    V15(Box<rars::codec::rar13::Unpack15>),
    V20(Box<rars::codec::rar20::Unpack20>),
    V29(Option<Box<compcol::rar3::Decoder>>),
}

/// Decode a group of `members` (one, or a solid group) with `codec`,
/// their output in order to `out`. On failure, the stop and the index of
/// the member being decoded when it happened.
pub(crate) fn group<S: Source + ?Sized>(
    src: &S,
    codec: Codec,
    members: &[Member],
    out: &mut dyn Out,
    lim: &Limits,
) -> Result<(), (Stop, usize)> {
    let mut out = Bounded { out, done: 0, max: lim.max_out };
    if let Codec::V50 { window } = codec {
        return group5(src, window, members, &mut out, lim);
    }
    let cap = lim.max_window as u64;
    let mut state = match codec {
        Codec::V15 => State::V15(Box::new(rars::codec::rar13::Unpack15::new())),
        Codec::V20 => State::V20(Box::new(rars::codec::rar20::Unpack20::new())),
        _ => State::V29(None),
    };
    let solid = members.len() > 1;
    for (i, m) in members.iter().enumerate() {
        let fail = |s: Stop| (s, i);
        if m.packed > cap || m.size > cap {
            return Err(fail(Stop::Budget));
        }
        if out.done.saturating_add(m.size) > out.max {
            return Err(fail(Stop::Budget));
        }
        // Both fit in `usize`: they're at most `max_window`.
        let size = m.size as usize;
        let data = src.get(m.at, m.packed as usize).ok_or(fail(Stop::Truncated))?;
        let before = out.done;
        match &mut state {
            State::V15(d) => {
                let mut w = Writer { out: &mut out, stop: None };
                let r = d.decode_member_to(&data, size, i > 0, &mut w);
                if let Err(e) = r {
                    return Err(fail(w.stop.unwrap_or_else(|| from_rars(&e))));
                }
            }
            State::V20(d) => {
                let mut w = Writer { out: &mut out, stop: None };
                let r = d.decode_member_to(&data, size, &mut w);
                if let Err(e) = r {
                    return Err(fail(w.stop.unwrap_or_else(|| from_rars(&e))));
                }
            }
            State::V29(d) => {
                let dec = match d {
                    Some(dec) => {
                        dec.begin_solid_member(m.size).map_err(|e| fail(from_compcol(e)))?;
                        dec
                    }
                    None => {
                        let ppmd = u32::try_from(lim.max_window).unwrap_or(u32::MAX);
                        let mut dec = compcol::rar3::Decoder::with_unpack_size(m.size).with_max_ppmd_memory_bytes(ppmd);
                        if solid {
                            dec = dec.with_solid();
                        }
                        d.insert(Box::new(dec))
                    }
                };
                drain3(dec, &data, &mut out).map_err(fail)?;
            }
        }
        if out.done - before != m.size {
            return Err(fail(Stop::Bad));
        }
    }
    Ok(())
}

/// One member through RAR 3's decoder, which takes its packed data whole
/// and then hands back its output.
fn drain3(dec: &mut compcol::rar3::Decoder, data: &[u8], out: &mut Bounded<'_>) -> Result<(), Stop> {
    let (p, _) = dec.decode(data, &mut []).map_err(from_compcol)?;
    if p.consumed != data.len() {
        return Err(Stop::Bad);
    }
    let mut buf = vec![0u8; CHUNK];
    loop {
        let (p, status) = dec.finish(&mut buf).map_err(from_compcol)?;
        out.put(&buf[..p.written])?;
        if status == compcol::Status::StreamEnd {
            return Ok(());
        }
        if p.written == 0 {
            return Err(Stop::Bad);
        }
    }
}

/// A RAR 5 group: one stream of all its members' packed data, decoded a
/// block at a time.
fn group5<S: Source + ?Sized>(
    src: &S,
    window: u64,
    members: &[Member],
    out: &mut Bounded<'_>,
    lim: &Limits,
) -> Result<(), (Stop, usize)> {
    let last = members.len().saturating_sub(1);
    if window > lim.max_window as u64 || !window.is_power_of_two() {
        return Err((Stop::Budget, 0));
    }
    let mut total = 0u64;
    let mut starts = Vec::with_capacity(members.len());
    for m in members {
        starts.push(total);
        total = total.checked_add(m.size).ok_or((Stop::Budget, last))?;
    }
    if total > out.max {
        return Err((Stop::Budget, 0));
    }
    // A window of at least 128 KiB (what the format's smallest is) and,
    // here, at most `max_window`: it fits in `usize`.
    let mut dec = compcol::rar5::Decoder::with_unpack_size_window_and_version(total, window as usize, 0);
    for &s in &starts {
        dec.add_file_boundary(s);
    }
    // Whose output is coming out (for blame): the last member that
    // starts at or before what's out so far.
    let blame = |done: u64| starts.iter().rposition(|&s| s <= done).unwrap_or(0).min(last);
    let mut buf = vec![0u8; CHUNK];
    let mut ended = false;
    for (i, m) in members.iter().enumerate() {
        let mut q = 0u64;
        while q < m.packed {
            let n = (m.packed - q).min(CHUNK as u64) as usize;
            let data = src.get(m.at + q, n).ok_or((Stop::Truncated, i))?;
            let mut used = 0usize;
            // Hand it over, then take all it gives before the next piece
            // (so decoded bytes don't pile up inside).
            loop {
                if ended {
                    if used < data.len() {
                        // The stream ended before its packed data did.
                        return Err((Stop::Bad, i));
                    }
                    break;
                }
                let (p, status) = dec.decode(&data[used..], &mut buf).map_err(|e| (from_compcol(e), i))?;
                out.put(&buf[..p.written]).map_err(|s| (s, blame(out.done)))?;
                used += p.consumed;
                ended = status == compcol::Status::StreamEnd;
                if used == data.len() && p.written == 0 {
                    break;
                }
                if p.consumed == 0 && p.written == 0 && !ended {
                    return Err((Stop::Bad, i));
                }
            }
            q += n as u64;
        }
    }
    while !ended {
        let (p, status) = dec.finish(&mut buf).map_err(|e| (from_compcol(e), last))?;
        out.put(&buf[..p.written]).map_err(|s| (s, blame(out.done)))?;
        ended = status == compcol::Status::StreamEnd;
        if p.written == 0 && !ended {
            return Err((Stop::Bad, last));
        }
    }
    if out.done != total {
        return Err((Stop::Bad, last));
    }
    Ok(())
}
