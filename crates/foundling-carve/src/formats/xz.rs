//! xz (`.xz`; one that decodes to a tar archive is named `.tar.xz`).
//!
//! An xz stream is a header, compressed blocks, an index listing every
//! block's size, and a footer that says how long the index is; header,
//! footer, index and every block header carry CRC-32s, and each block
//! ends with a check of its content (CRC-32, CRC-64 or SHA-256, or none).
//!
//! Every block is decoded (LZMA2, through the filters before it if any:
//! the branch converters for x86, ARM, ARM-Thumb, ARM64, PowerPC, SPARC,
//! IA-64 and RISC-V, and delta; see [`crate::decomp`]): its sizes must match its header
//! and the index, its check must match, and the index and footer must
//! follow exactly. That gives the exact end and a verified file. Streams
//! joined end to end (`cat a.xz b.xz`) are followed. Where decoding
//! fails, the file is damaged from there (or from the first block of
//! zeros or another file's header in that block, if earlier); a block
//! whose check doesn't match is damaged from its start.
//!
//! A file that can't be decoded here (more than [`MAX_OUT`] bytes, a
//! dictionary over 64 MiB that's really used, a filter it doesn't know)
//! is judged by its framing alone, as before the decoder: the first
//! footer, on the 4-byte grid, whose CRC matches, whose flags repeat the
//! header's, and whose index (CRC-checked) lists blocks that fill the
//! stream exactly, each starting with a block header whose CRC matches.
//! That is structurally sound; inside the compressed data, a block of
//! zeros or another file's header at a block boundary is where it was
//! overwritten. A check type this doesn't compute (the reserved ones)
//! leaves a decoded file structurally sound, not verified.
//!
//! Field layout follows binal's `compression/xz_content.rs` (MIT OR
//! Apache-2.0, see `docs/THIRD-PARTY.md`); the decoding follows the `.xz`
//! file format specification.

use sha2::{Digest, Sha256};

use super::{GRID, damage_in, name_tar, open_end};
use crate::decomp::bcj::{Kind, through};
use crate::decomp::crc::Crc64;
use crate::decomp::{Count, Head, Input, Keep, Limits, Out, Stop, lzma};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Xz;

const MAGIC: [u8; 6] = [0xFD, b'7', b'z', b'X', b'Z', 0];
const MAX_LEN: u64 = 16 << 30;
const MAX_INDEX: u64 = 64 << 20;
/// The most bytes decoded from one file; past that, the framing alone.
pub(crate) const MAX_OUT: u64 = 4 << 30;

/// xz's variable-length integer.
fn vli(b: &[u8], p: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for i in 0..9 {
        let x = *b.get(*p)?;
        *p += 1;
        v |= u64::from(x & 0x7F) << (7 * i);
        if x & 0x80 == 0 {
            return (i == 0 || x != 0).then_some(v);
        }
    }
    None
}

/// xz's variable-length integer, from the input.
fn read_vli(inp: &mut Input<'_>) -> Result<u64, Stop> {
    let mut v = 0u64;
    for i in 0..9 {
        let x = inp.byte()?;
        v |= u64::from(x & 0x7F) << (7 * i);
        if x & 0x80 == 0 {
            return if i == 0 || x != 0 { Ok(v) } else { Err(Stop::Bad) };
        }
    }
    Err(Stop::Bad)
}

/// The blocks an index lists (unpadded sizes), if it's sound.
fn index(b: &[u8]) -> Option<Vec<u64>> {
    if b.len() < 8 || b[0] != 0 {
        return None;
    }
    let (body, crc) = b.split_at(b.len() - 4);
    if crc32fast::hash(body).to_le_bytes() != crc {
        return None;
    }
    let mut p = 1;
    let n = vli(body, &mut p)?;
    if n > body.len() as u64 {
        return None;
    }
    let mut sizes = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let unpadded = vli(body, &mut p)?;
        vli(body, &mut p)?;
        if unpadded < 5 {
            return None;
        }
        sizes.push(unpadded);
    }
    // Padding to 4 bytes, all zero, and nothing else.
    (p.next_multiple_of(4) == body.len() && body[p..].iter().all(|&x| x == 0)).then_some(sizes)
}

impl Format for Xz {
    fn name(&self) -> &'static str {
        "xz"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0xFD])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[..6] == MAGIC && h[6] == 0 && h[7] & 0xF0 == 0 && crc32fast::hash(&h[6..8]).to_le_bytes() == h[8..12]
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let mut inp = Input::reader(r, start, start + limit);
        let mut budget = MAX_OUT;
        let mut verified = true;
        let mut head = Head::default();
        loop {
            match stream(r, &mut inp, &mut budget, &mut head) {
                Ok(checked) => verified &= checked,
                Err(Fault { stop, intact }) if stop.is_damage() => {
                    // The length from the framing (or a guess); known good
                    // up to where decoding stopped.
                    let c = structure(r, start)?;
                    let intact = (intact - start) / GRID * GRID;
                    return Some(Carved::new(c.len, "xz", Category::Archive, Check::DamagedFrom { intact }));
                }
                // Too big, or a filter this can't undo: the framing alone.
                Err(_) => return structure(r, start),
            }
            // Another stream may follow at once (`cat a.xz b.xz`).
            let end = inp.pos();
            match r.array::<32>(end).filter(|_| end + 32 <= start + limit) {
                Some(h) if self.matches(&h) => {}
                _ => break,
            }
        }
        let check = if verified { Check::Verified } else { Check::StructureOk };
        let mut c = Carved::new(inp.pos() - start, "xz", Category::Archive, check);
        name_tar(&mut c, &head.0, "tar.xz");
        Some(c)
    }
}

/// Where and why decoding a stream stopped: `intact` is the stream offset
/// up to which it's known good.
#[derive(Debug)]
struct Fault {
    stop: Stop,
    intact: u64,
}

/// The content check a stream's blocks end with, worked out as they're
/// decoded.
enum Sum {
    None,
    Crc32(crc32fast::Hasher),
    Crc64(Crc64),
    Sha256(Box<Sha256>),
    /// A reserved check type: only its length is known.
    Unknown,
}

impl Sum {
    fn new(id: u8) -> Self {
        match id {
            0 => Self::None,
            1 => Self::Crc32(crc32fast::Hasher::new()),
            4 => Self::Crc64(Crc64::default()),
            10 => Self::Sha256(Box::default()),
            _ => Self::Unknown,
        }
    }

    /// The check's length for type `id`.
    fn len(id: u8) -> usize {
        [0, 4, 4, 4, 8, 8, 8, 16, 16, 16, 32, 32, 32, 64, 64, 64][usize::from(id & 0x0F)]
    }

    /// Whether `want` is the check of what was decoded (`None`: can't say).
    fn matches(self, want: &[u8]) -> Option<bool> {
        match self {
            Self::None => Some(true),
            Self::Crc32(h) => Some(h.finalize().to_le_bytes() == want),
            Self::Crc64(h) => Some(h.finish().to_le_bytes() == want),
            Self::Sha256(h) => Some((*h).finalize()[..] == *want),
            Self::Unknown => None,
        }
    }
}

/// The check, and a count of what went into it (and the start of the
/// stream's output).
struct Summed<'h> {
    sum: Sum,
    len: u64,
    head: &'h mut dyn Out,
}

impl Out for Summed<'_> {
    fn put(&mut self, data: &[u8]) -> Result<(), Stop> {
        self.len += data.len() as u64;
        self.head.put(data)?;
        match &mut self.sum {
            Sum::Crc32(h) => h.update(data),
            Sum::Crc64(h) => h.update(data),
            Sum::Sha256(h) => h.update(data),
            Sum::None | Sum::Unknown => {}
        }
        Ok(())
    }
}

/// A filter in front of LZMA2 this can undo.
fn filter(id: u64, props: &[u8]) -> Option<(Kind, u32)> {
    Kind::from_id(&[u8::try_from(id).ok().filter(|&i| i != 0x21)?], props)
}

/// A ZIP member compressed with xz (method 95): one xz stream at stream
/// offsets `at..at + len`, decoding to at most `size` bytes (one more is
/// kept, to tell a longer one). Every block's own check is checked too.
pub(crate) fn zip_member(r: &Reader<'_>, at: u64, len: u64, size: u64) -> Result<Vec<u8>, Stop> {
    let mut inp = Input::reader(r, at, at.saturating_add(len));
    let mut keep = Keep { data: Vec::new(), max: usize::try_from(size).unwrap_or(usize::MAX).saturating_add(1) };
    let mut budget = size.saturating_add(1);
    match stream(r, &mut inp, &mut budget, &mut keep) {
        Ok(_) if inp.pos() == at.saturating_add(len) => Ok(keep.data),
        Ok(_) => Err(Stop::Bad),
        // Longer than recorded is damage, not "too big".
        Err(f) if f.stop == Stop::Budget && keep.data.len() as u64 > size => Err(Stop::Bad),
        Err(f) => Err(f.stop),
    }
}

/// Decode one stream from its header to its footer, leaving `inp` just
/// past it. Returns whether every block's check was worked out and
/// matched (`false`: decoded, but a filter or check type this can't do).
fn stream(r: &Reader<'_>, inp: &mut Input<'_>, budget: &mut u64, head: &mut dyn Out) -> Result<bool, Fault> {
    let start = inp.pos();
    let at = |inp: &Input<'_>, stop: Stop| Fault { stop, intact: inp.pos() };
    let h = inp.take(12).map_err(|s| at(inp, s))?;
    if h[..6] != MAGIC || h[6] != 0 || h[7] & 0xF0 != 0 || crc32fast::hash(&h[6..8]).to_le_bytes() != h[8..12] {
        return Err(Fault { stop: Stop::Bad, intact: start });
    }
    let id = h[7];
    let mut checked = true;
    let mut records: Vec<(u64, u64)> = Vec::new();
    loop {
        let block = inp.pos();
        let bad = |stop| Fault { stop, intact: block };
        let first = inp.byte().map_err(bad)?;
        if first == 0 {
            break;
        }
        let (unpadded, size, ok) = self::block(r, inp, first, id, budget, head)?;
        checked &= ok;
        records.push((unpadded, size));
    }
    // The index: what was decoded, again.
    let index_at = inp.pos() - 1;
    let bad = |stop| Fault { stop, intact: index_at };
    let mut body = vec![0u8];
    let read = |inp: &mut Input<'_>, body: &mut Vec<u8>| -> Result<u64, Stop> {
        let from = inp.pos();
        let v = read_vli(inp)?;
        let n = (inp.pos() - from) as usize;
        inp.seek(from);
        body.extend(inp.take(n)?);
        Ok(v)
    };
    let n = read(inp, &mut body).map_err(bad)?;
    if n != records.len() as u64 {
        return Err(bad(Stop::Bad));
    }
    for &(unpadded, size) in &records {
        let u = read(inp, &mut body).map_err(bad)?;
        let s = read(inp, &mut body).map_err(bad)?;
        if (u, s) != (unpadded, size) {
            return Err(bad(Stop::Bad));
        }
    }
    while body.len() % 4 != 0 {
        let b = inp.byte().map_err(bad)?;
        if b != 0 {
            return Err(bad(Stop::Bad));
        }
        body.push(b);
    }
    let crc = inp.take(4).map_err(bad)?;
    if crc32fast::hash(&body).to_le_bytes()[..] != crc[..] {
        return Err(bad(Stop::Bad));
    }
    // The footer.
    let f = inp.take(12).map_err(bad)?;
    let backward = u32::from_le_bytes([f[4], f[5], f[6], f[7]]);
    let index_len = body.len() as u64 + 4;
    if crc32fast::hash(&f[4..10]).to_le_bytes()[..] != f[..4]
        || u64::from(backward) != index_len / 4 - 1
        || f[8..10] != h[6..8]
        || &f[10..12] != b"YZ"
    {
        return Err(bad(Stop::Bad));
    }
    Ok(checked)
}

/// Decode one block whose header's first byte, `first`, was just read:
/// its unpadded and uncompressed sizes, and whether its check was
/// worked out and matched.
fn block(
    r: &Reader<'_>,
    inp: &mut Input<'_>,
    first: u8,
    id: u8,
    budget: &mut u64,
    head: &mut dyn Out,
) -> Result<(u64, u64, bool), Fault> {
    let block = inp.pos() - 1;
    let fault = |stop| Fault { stop, intact: block };
    // The header.
    let hlen = (usize::from(first) + 1) * 4;
    let mut hb = vec![first];
    hb.extend(inp.take(hlen - 1).map_err(fault)?);
    let (body, crc) = hb.split_at(hlen - 4);
    if crc32fast::hash(body).to_le_bytes()[..] != crc[..] {
        return Err(fault(Stop::Bad));
    }
    let flags = body[1];
    if flags & 0x3C != 0 {
        return Err(fault(Stop::Bad));
    }
    let mut p = 2;
    let field = |p: &mut usize| vli(body, p).ok_or(Stop::Bad);
    let packed = if flags & 0x40 != 0 { Some(field(&mut p).map_err(fault)?) } else { None };
    let size = if flags & 0x80 != 0 { Some(field(&mut p).map_err(fault)?) } else { None };
    let mut filters = Vec::new();
    for _ in 0..=flags & 3 {
        let fid = field(&mut p).map_err(fault)?;
        let n = field(&mut p).map_err(fault)?;
        let props = usize::try_from(n).ok().and_then(|n| body.get(p..p.checked_add(n)?)).ok_or(fault(Stop::Bad))?;
        p += props.len();
        filters.push((fid, props.to_vec()));
    }
    if body[p..].iter().any(|&b| b != 0) {
        return Err(fault(Stop::Bad));
    }
    // The last filter is LZMA2; those before it must be ones this can
    // undo for the check to be worked out.
    let Some((0x21, lp)) = filters.pop() else { return Err(fault(Stop::Unsupported)) };
    let dict = lp.first().copied().and_then(lzma::lzma2_dict).filter(|_| lp.len() == 1).ok_or(fault(Stop::Bad))?;
    let undo: Option<Vec<(Kind, u32)>> = filters.iter().map(|(fid, props)| filter(*fid, props)).collect();
    // The data.
    let data = inp.pos();
    let outer = inp.limit();
    if let Some(n) = packed {
        inp.set_limit(data.saturating_add(n).min(outer));
    }
    let lim = Limits { max_out: *budget, ..Limits::default() };
    let mut sum = Summed { sum: Sum::new(id), len: 0, head };
    let decoded = match undo {
        Some(chain) => through(&chain, &mut sum, &mut |o| lzma::lzma2(inp, dict, o, &lim)),
        None => {
            sum.sum = Sum::Unknown;
            lzma::lzma2(inp, dict, &mut Count::default(), &lim)
        }
    };
    let stopped = inp.pos();
    let n = decoded.map_err(|stop| {
        // Damaged from where it stopped, or an earlier blank block or
        // other file in this block.
        let blank = damage_in(r, data, stopped + 1, true).unwrap_or(u64::MAX);
        Fault { stop, intact: stopped.min(blank) }
    })?;
    inp.set_limit(outer);
    *budget -= n;
    let packed_len = inp.pos() - data;
    if packed.is_some_and(|p| p != packed_len) || size.is_some_and(|s| s != n) {
        return Err(fault(Stop::Bad));
    }
    // Padding to 4 bytes, then the check.
    while (inp.pos() - block) % 4 != 0 {
        if inp.byte().map_err(fault)? != 0 {
            return Err(fault(Stop::Bad));
        }
    }
    let want = inp.take(Sum::len(id)).map_err(fault)?;
    let checked = match sum.sum.matches(&want) {
        Some(true) => true,
        Some(false) => {
            let blank = damage_in(r, data, stopped, true).unwrap_or(u64::MAX);
            return Err(Fault { stop: Stop::Bad, intact: block.min(blank) });
        }
        None => false,
    };
    Ok((hlen as u64 + packed_len + Sum::len(id) as u64, n, checked))
}

/// The stream's end found from its framing alone (without decoding): the
/// first footer that fits.
fn structure(r: &Reader<'_>, start: u64) -> Option<Carved> {
    let limit = (r.len() - start).min(MAX_LEN);
    let flags = r.bytes(start + 6, 2)?;
    // The first block's header must check out.
    block_header(r, start + 12)?;
    let mut from = 12u64;
    loop {
        let Some(at) = r.find(start + from, limit.saturating_sub(from), b"YZ").map(|a| a - start) else {
            // No footer: cut off.
            let len = open_end(r, start, from.max(12), limit);
            return Some(Carved::new(len, "xz", Category::Archive, Check::DamagedFrom { intact: 12 }));
        };
        from = at + 1;
        if (at + 2) % 4 != 0 || at < 12 + 10 {
            continue;
        }
        let foot = r.bytes(start + at - 10, 12)?;
        if crc32fast::hash(&foot[4..10]).to_le_bytes() != foot[..4] || foot[8..10] != flags[..] {
            continue;
        }
        let index_len = (u64::from(u32::from_le_bytes(foot[4..8].try_into().ok()?)) + 1) * 4;
        let footer_at = at - 10;
        if index_len > MAX_INDEX || index_len + 12 > footer_at {
            continue;
        }
        let index_at = footer_at - index_len;
        let Some(sizes) = r.bytes(start + index_at, index_len as usize).and_then(|b| index(&b)) else { continue };
        // The blocks fill the space before the index exactly.
        let blocks: u64 = sizes.iter().map(|s| s.next_multiple_of(4)).sum();
        if 12 + blocks != index_at {
            continue;
        }
        let len = at + 2;
        let damaged = |intact: u64| Some(Carved::new(len, "xz", Category::Archive, Check::DamagedFrom { intact }));
        let mut p = 12u64;
        for s in &sizes {
            if block_header(r, start + p).is_none() {
                return damaged(p / 512 * 512);
            }
            p += s.next_multiple_of(4);
        }
        let (a, b) = (start + 12, start + index_at);
        if let Some(x) = damage_in(r, a, b, true) {
            return damaged(x - start);
        }
        return Some(Carved::new(len, "xz", Category::Archive, Check::StructureOk));
    }
}

/// A block header at `at`: its length, if its CRC matches.
fn block_header(r: &Reader<'_>, at: u64) -> Option<u64> {
    let n = u64::from(r.u8(at)?);
    if n == 0 {
        return why::not(why::FAILED_VALIDATION);
    }
    let len = (n + 1) * 4;
    let b = r.bytes(at, len as usize)?;
    let (body, crc) = b.split_at(b.len() - 4);
    // Flags: 1–4 filters, reserved bits clear.
    (crc32fast::hash(body).to_le_bytes() == crc && body[1] & 0x3C == 0).then_some(len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        let mut p = 0;
        assert_eq!(vli(&[0x80, 0x01], &mut p), Some(128));
        let mut p = 0;
        assert_eq!(vli(&[0x80, 0x00], &mut p), None);
    }
}
