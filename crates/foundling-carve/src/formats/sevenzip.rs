//! 7-Zip archives (`.7z`).
//!
//! A 7z file starts with a 32-byte signature header that records, with
//! CRCs, where its own header lies at the end of the file and how long it
//! is: so the length is plainly recorded. Checks: the start header's CRC,
//! the end header's CRC, and that the packed streams it lists fill the
//! space between exactly.
//!
//! Then the data. Stored (Copy) streams are read and their CRCs checked.
//! A folder is decoded as the graph of coders its header lists (see
//! [`crate::decomp`]): LZMA, LZMA2, bzip2, Deflate, Deflate64 or PPMd
//! reading a packed stream, the branch filters (x86, ARM, ARM-Thumb,
//! ARM64, PowerPC, SPARC, IA-64, RISC-V) and delta on top, in any chain,
//! and BCJ2 putting its four streams back together. Every file's CRC is
//! checked. Whole archives whose every stream was checked so are
//! verified. Where decoding fails, the archive is damaged from there (or
//! from another file's header in that stream or, in LZMA data, the first
//! block of zeros, if earlier); a CRC that doesn't match makes it damaged
//! from the start of that stream. AES-encrypted data and streams too big
//! to decode (over [`MAX_OUT`] bytes in all) can't be checked: inside
//! them another file's header at a block boundary (or, in LZMA or
//! encrypted data, a block of zeros) is where the archive was
//! overwritten, and the archive is structurally sound.
//!
//! Most archives compress their own header too (an "encoded header",
//! nearly always LZMA): it is decoded, its CRC checked, and then read
//! like a plain one. A header names the archive from the folder all
//! files are in, and dates it from the newest file. An encrypted header
//! can't be read: then the archive isn't named.
//!
//! The header's property layout follows binal's
//! `archive/sevenzip_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`), corrected: 7z's "defined" vectors are packed
//! bits, not a byte per item.

use foundling_core::Timestamp;

use super::cfb::filetime;
use super::{damage_in, foreign_header};
use crate::decomp::bcj::{Filter, Kind};
use crate::decomp::bcj2::Bcj2;
use crate::decomp::{self, Input, Keep, Limits, Out, Stop, inflate, lzma};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct SevenZip;

const SIG: [u8; 6] = [b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C];
const MAX_LEN: u64 = 64 << 30;
const MAX_HEADER: u64 = 64 << 20;
const MAX_ITEMS: u64 = 1 << 20;
/// Stored data read to check CRCs, at most.
const VERIFY_BUDGET: u64 = 1 << 30;
/// The most bytes decoded from one archive.
pub(crate) const MAX_OUT: u64 = 4 << 30;

struct Cursor<'a> {
    b: &'a [u8],
    p: usize,
}

impl Cursor<'_> {
    fn byte(&mut self) -> Option<u8> {
        let v = *self.b.get(self.p)?;
        self.p += 1;
        Some(v)
    }
    fn take(&mut self, n: u64) -> Option<&[u8]> {
        let n = usize::try_from(n).ok()?;
        let s = self.b.get(self.p..self.p.checked_add(n)?)?;
        self.p += n;
        Some(s)
    }
    /// 7z's variable-length number: the first byte's leading one bits say
    /// how many more bytes follow.
    fn num(&mut self) -> Option<u64> {
        let first = self.byte()?;
        let mut mask = 0x80u8;
        let mut v = 0u64;
        for i in 0..8 {
            if first & mask == 0 {
                let high = u64::from(first & mask.wrapping_sub(1));
                return Some(v | (high << (8 * i)));
            }
            v |= u64::from(self.byte()?) << (8 * i);
            mask >>= 1;
        }
        Some(v)
    }
    fn count(&mut self) -> Option<u64> {
        self.num().filter(|&n| n <= MAX_ITEMS)
    }
    /// A packed bit vector of `n` items, most significant bit first.
    fn bits(&mut self, n: u64) -> Option<Vec<bool>> {
        let bytes = self.take(n.div_ceil(8))?;
        Some((0..n as usize).map(|i| bytes[i / 8] & (0x80 >> (i % 8)) != 0).collect())
    }
    /// An "all defined" byte, then a bit vector if not.
    fn defined(&mut self, n: u64) -> Option<Vec<bool>> {
        if self.byte()? != 0 { Some(vec![true; n as usize]) } else { self.bits(n) }
    }
    fn digests(&mut self, n: u64) -> Option<Vec<Option<u32>>> {
        let def = self.defined(n)?;
        def.iter()
            .map(
                |&d| {
                    if d {
                        self.take(4).map(|b| Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]])))
                    } else {
                        Some(None)
                    }
                },
            )
            .collect()
    }
}

/// One coder of a folder: its method and properties, and its number of
/// input and output streams.
#[derive(Debug, Default)]
struct Coder {
    id: Vec<u8>,
    props: Vec<u8>,
    ins: u64,
    outs: u64,
}

#[derive(Debug, Default)]
struct Folder {
    coders: Vec<Coder>,
    /// (input, output): one coder's output feeds another's input.
    binds: Vec<(u64, u64)>,
    /// The inputs the packed streams feed.
    packed_in: Vec<u64>,
    /// Every coder output's size.
    sizes: Vec<u64>,
    /// A single Copy coder: the data is stored.
    stored: bool,
    /// Every coder is LZMA, LZMA2, BCJ2 or AES: the data never holds a
    /// block of zeros.
    range_coded: bool,
    packed: u64,
    unpack: u64,
    crc: Option<u32>,
}

#[derive(Debug, Default)]
struct Streams {
    pack_pos: u64,
    pack_sizes: Vec<u64>,
    folders: Vec<Folder>,
    /// Per folder, its files' sizes and CRCs.
    subs: Vec<Vec<(u64, Option<u32>)>>,
}

fn pack_info(c: &mut Cursor<'_>, s: &mut Streams) -> Option<()> {
    s.pack_pos = c.num()?;
    let n = c.count()?;
    loop {
        match c.num()? {
            0 => return Some(()),
            0x09 => s.pack_sizes = (0..n).map(|_| c.num()).collect::<Option<_>>()?,
            0x0A => {
                c.digests(n)?;
            }
            _ => return None,
        }
    }
}

fn unpack_info(c: &mut Cursor<'_>, s: &mut Streams) -> Option<()> {
    if c.num()? != 0x0B {
        return None;
    }
    let n = c.count()?;
    if c.byte()? != 0 {
        return None; // external
    }
    let mut outs = Vec::new();
    for _ in 0..n {
        let ncoders = c.num().filter(|&k| (1..=64).contains(&k))?;
        let (mut ins, mut out) = (0u64, 0u64);
        let mut f = Folder { stored: ncoders == 1, range_coded: true, ..Folder::default() };
        for _ in 0..ncoders {
            let flags = c.byte()?;
            if flags & 0xC0 != 0 {
                return None;
            }
            let id = c.take(u64::from(flags & 0x0F))?.to_vec();
            f.stored &= id == [0];
            f.range_coded &= matches!(id.as_slice(), [3, 1, 1] | [0x21] | [6, 0xF1, 7, 1] | [3, 3, 1, 0x1B]);
            let (i, o) = if flags & 0x10 != 0 { (c.num()?, c.num()?) } else { (1, 1) };
            if i == 0 || o == 0 || i > 64 || o > 64 {
                return None;
            }
            ins += i;
            out += o;
            let props = if flags & 0x20 != 0 {
                let len = c.num()?;
                c.take(len)?.to_vec()
            } else {
                Vec::new()
            };
            f.coders.push(Coder { id, props, ins: i, outs: o });
        }
        let binds = out - 1;
        for _ in 0..binds {
            let i = c.num()?;
            let o = c.num()?;
            f.binds.push((i, o));
        }
        let packed = ins.checked_sub(binds).filter(|&p| p >= 1)?;
        if packed > 1 {
            for _ in 0..packed {
                f.packed_in.push(c.num()?);
            }
        } else {
            // The one input nothing is bound to.
            f.packed_in.push((0..ins).find(|i| !f.binds.iter().any(|b| b.0 == *i))?);
        }
        // The folder's result is the one output nothing else reads.
        let main = (0..out).find(|o| !f.binds.iter().any(|b| b.1 == *o))?;
        outs.push((out, main));
        f.packed = packed;
        s.folders.push(f);
    }
    if c.num()? != 0x0C {
        return None;
    }
    for (f, &(out, main)) in s.folders.iter_mut().zip(&outs) {
        for o in 0..out {
            let size = c.num()?;
            f.sizes.push(size);
            if o == main {
                f.unpack = size;
            }
        }
    }
    loop {
        match c.num()? {
            0 => return Some(()),
            0x0A => {
                let d = c.digests(n)?;
                for (f, crc) in s.folders.iter_mut().zip(d) {
                    f.crc = crc;
                }
            }
            _ => return None,
        }
    }
}

fn sub_streams(c: &mut Cursor<'_>, s: &mut Streams) -> Option<()> {
    let mut counts: Vec<u64> = vec![1; s.folders.len()];
    let mut id = c.num()?;
    if id == 0x0D {
        for k in &mut counts {
            *k = c.count()?;
        }
        id = c.num()?;
    }
    let mut sizes: Vec<Vec<u64>> = Vec::new();
    for (f, &k) in s.folders.iter().zip(&counts) {
        let mut v = Vec::new();
        if k > 0 {
            let mut sum = 0u64;
            if id == 0x09 {
                for _ in 1..k {
                    let x = c.num()?;
                    sum = sum.checked_add(x)?;
                    v.push(x);
                }
            }
            v.push(f.unpack.checked_sub(sum)?);
        }
        sizes.push(v);
    }
    if id == 0x09 {
        id = c.num()?;
    }
    // CRCs for files whose folder doesn't already give one.
    let unknown: u64 =
        s.folders.iter().zip(&counts).filter(|(f, k)| !(**k == 1 && f.crc.is_some())).map(|(_, k)| k).sum();
    let mut digests = Vec::new();
    loop {
        match id {
            0 => break,
            0x0A => digests = c.digests(unknown)?,
            _ => return None,
        }
        id = c.num()?;
    }
    let mut d = digests.into_iter();
    for (f, (v, &k)) in s.folders.iter().zip(sizes.into_iter().zip(&counts)) {
        let given = k == 1 && f.crc.is_some();
        s.subs.push(v.into_iter().map(|size| (size, if given { f.crc } else { d.next().flatten() })).collect());
    }
    Some(())
}

fn streams_info(c: &mut Cursor<'_>) -> Option<Streams> {
    let mut s = Streams::default();
    loop {
        match c.num()? {
            0 => break,
            0x06 => pack_info(c, &mut s)?,
            0x07 => unpack_info(c, &mut s)?,
            0x08 => sub_streams(c, &mut s)?,
            _ => return None,
        }
    }
    if s.subs.is_empty() {
        s.subs = s.folders.iter().map(|f| vec![(f.unpack, f.crc)]).collect();
    }
    Some(s)
}

#[derive(Debug, Default)]
struct Files {
    names: Vec<String>,
    newest: Option<u64>,
}

fn files_info(c: &mut Cursor<'_>) -> Option<Files> {
    let n = c.count()?;
    let mut f = Files::default();
    loop {
        let ty = c.num()?;
        if ty == 0 {
            return Some(f);
        }
        let size = c.num()?;
        let data = c.take(size)?;
        let mut d = Cursor { b: data, p: 0 };
        match ty {
            0x11 if d.byte()? == 0 => {
                let units: Vec<u16> = data[1..].as_chunks::<2>().0.iter().map(|u| u16::from_le_bytes(*u)).collect();
                f.names = units.split(|&u| u == 0).take(n as usize).map(String::from_utf16_lossy).collect();
            }
            0x14 => {
                let def = d.defined(n)?;
                if d.byte()? == 0 {
                    for _ in def.iter().filter(|&&x| x) {
                        let t = d.take(8)?;
                        let t = u64::from_le_bytes(t.try_into().ok()?);
                        f.newest = Some(f.newest.unwrap_or(0).max(t));
                    }
                }
            }
            _ => {}
        }
    }
}

/// A plain header (`0x01` already read): the main streams and the files.
fn plain_header(c: &mut Cursor<'_>) -> Option<(Streams, Files)> {
    let mut streams = Streams::default();
    let mut files = Files::default();
    loop {
        match c.num()? {
            0 => break,
            0x02 => loop {
                let ty = c.num()?;
                if ty == 0 {
                    break;
                }
                let n = c.num()?;
                c.take(n)?;
            },
            0x03 => {
                streams_info(c)?;
            }
            0x04 => streams = streams_info(c)?,
            0x05 => files = files_info(c)?,
            _ => return None,
        }
    }
    Some((streams, files))
}

/// The folder every name is in, if they share one.
pub(crate) fn common_folder<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<String> {
    // The first part of every path (a lone file names itself).
    let mut common: Option<String> = None;
    for n in names {
        let n = n.trim_start_matches("./");
        let top = n.split(['/', '\\']).next().unwrap_or("").trim();
        if top.is_empty() || common.as_deref().is_some_and(|c| c != top) {
            return None;
        }
        common = Some(top.to_string());
    }
    common
}

/// Where a coder's input comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The folder's packed stream with this index.
    Packed(usize),
    /// Another coder's output (a folder-wide output index).
    Coded(u64),
}

/// What a coder does.
#[derive(Debug, Clone, Copy)]
enum Method {
    Copy,
    Lzma(lzma::Props),
    Lzma2(u32),
    Bzip2,
    Deflate,
    Deflate64,
    Ppmd { order: u32, mem: u32 },
    Filter(Kind, u32),
    Bcj2,
}

impl Method {
    fn of(c: &Coder) -> Option<Self> {
        Some(match c.id.as_slice() {
            [0] => Self::Copy,
            [3, 1, 1] => Self::Lzma(lzma::Props::parse(&c.props)?),
            [0x21] => Self::Lzma2(lzma::lzma2_dict(*c.props.first()?)?),
            [4, 2, 2] => Self::Bzip2,
            [4, 1, 8] => Self::Deflate,
            [4, 1, 9] => Self::Deflate64,
            [3, 4, 1] => match c.props.as_slice() {
                [o, a, b, cc, d] => Self::Ppmd { order: u32::from(*o), mem: u32::from_le_bytes([*a, *b, *cc, *d]) },
                _ => return None,
            },
            [3, 3, 1, 0x1B] => Self::Bcj2,
            id => {
                let (k, s) = Kind::from_id(id, &c.props)?;
                Self::Filter(k, s)
            }
        })
    }
}

/// A folder laid out for decoding: each coder's method and first input
/// and output index, and where each packed stream lies.
struct Graph<'f> {
    f: &'f Folder,
    coders: Vec<(Method, u64, u64)>,
    /// Per packed stream: its stream offset and length.
    packed: Vec<(u64, u64)>,
}

impl Graph<'_> {
    /// The coder that writes output `o`.
    fn writer(&self, o: u64) -> Option<usize> {
        self.coders.iter().position(|&(_, _, first)| first == o)
    }

    /// Where input `i` comes from.
    fn source(&self, i: u64) -> Option<Source> {
        if let Some(&(_, o)) = self.f.binds.iter().find(|b| b.0 == i) {
            return Some(Source::Coded(o));
        }
        self.f.packed_in.iter().position(|&p| p == i).map(Source::Packed)
    }

    fn size(&self, o: u64) -> Option<u64> {
        self.f.sizes.get(usize::try_from(o).ok()?).copied()
    }

    fn first(&self) -> u64 {
        self.packed.first().map_or(0, |p| p.0)
    }
}

/// Damage in a folder: why decoding stopped, and the stream offset up to
/// which the folder is known good.
type Fail = (Stop, u64);

/// The most a BCJ2 call or jump stream may hold in memory (each address
/// is 4 bytes).
const MAX_BCJ2_SIDE: u64 = 64 << 20;

/// Decode one folder, whose packed streams are `packed` (stream offsets
/// and lengths), through `out`.
fn decode(r: &Reader<'_>, f: &Folder, packed: &[(u64, u64)], out: &mut dyn Out, budget: &mut u64) -> Result<(), Fail> {
    let first = packed.first().map_or(0, |p| p.0);
    let unsupported = Err((Stop::Unsupported, first));
    if packed.len() as u64 != f.packed || f.coders.len() > 8 {
        return unsupported;
    }
    let mut coders = Vec::new();
    let (mut i, mut o) = (0u64, 0u64);
    for c in &f.coders {
        let Some(m) = Method::of(c) else { return unsupported };
        // BCJ2 has four inputs and one output; everything else one each.
        let shape = if matches!(m, Method::Bcj2) { (4, 1) } else { (1, 1) };
        if (c.ins, c.outs) != shape {
            return unsupported;
        }
        coders.push((m, i, o));
        i += c.ins;
        o += c.outs;
    }
    let g = Graph { f, coders, packed: packed.to_vec() };
    // The folder's result: the output nothing reads.
    let Some(main) = (0..o).find(|o| !f.binds.iter().any(|b| b.1 == *o)) else { return unsupported };
    let lim = Limits { max_out: *budget, ..Limits::default() };
    let n = produce(r, &g, main, out, &lim, 0)?;
    *budget -= n.min(*budget);
    if Some(n) != g.size(main) {
        return Err((Stop::Bad, first));
    }
    Ok(())
}

/// Write output `o` of the folder to `out`: the bytes written.
fn produce(r: &Reader<'_>, g: &Graph<'_>, o: u64, out: &mut dyn Out, lim: &Limits, depth: u32) -> Result<u64, Fail> {
    let first = g.first();
    let k = g.writer(o).filter(|_| depth < 8).ok_or((Stop::Unsupported, first))?;
    let (method, inp0, _) = g.coders[k];
    let size = g.size(o).ok_or((Stop::Bad, first))?;
    match method {
        Method::Filter(kind, start) => {
            let src = g.source(inp0).ok_or((Stop::Bad, first))?;
            let mut flt = Filter::new(kind, start, out);
            let n = match src {
                Source::Coded(o2) => produce(r, g, o2, &mut flt, lim, depth + 1)?,
                Source::Packed(p) => unpack(r, g, p, Method::Copy, size, &mut flt, lim)?,
            };
            flt.finish().map_err(|s| (s, first))?;
            Ok(n)
        }
        Method::Bcj2 => bcj2(r, g, inp0, size, out, lim, depth),
        m => match g.source(inp0) {
            Some(Source::Packed(p)) => unpack(r, g, p, m, size, out, lim),
            // A decoder reading another coder's output (after AES, say).
            _ => Err((Stop::Unsupported, first)),
        },
    }
}

/// Decode packed stream `p` with `method` (a decoder, not a filter),
/// `size` bytes, to `out`. The whole packed stream must be used.
fn unpack(
    r: &Reader<'_>,
    g: &Graph<'_>,
    p: usize,
    method: Method,
    size: u64,
    out: &mut dyn Out,
    lim: &Limits,
) -> Result<u64, Fail> {
    let (at, len) = *g.packed.get(p).ok_or((Stop::Bad, g.first()))?;
    let end = at.saturating_add(len);
    let mut inp = Input::reader(r, at, r.len());
    inp.set_limit(end);
    let res = match method {
        Method::Lzma(props) => lzma::decode(&mut inp, props, Some(size), true, out, lim),
        Method::Lzma2(d) => lzma::lzma2(&mut inp, d, out, lim),
        Method::Bzip2 => bzip2_streams(&mut inp, end, out, lim),
        Method::Deflate | Method::Deflate64 => {
            let l = Limits { max_out: size.min(lim.max_out), ..*lim };
            inflate::inflate(&mut inp, out, matches!(method, Method::Deflate64), &l)
        }
        Method::Ppmd { order, mem } => {
            if size > lim.max_out {
                Err(Stop::Budget)
            } else {
                decomp::ppmd7(&mut inp, order, mem, size, out, lim).map(|()| size)
            }
        }
        Method::Copy => copy(r, &mut inp, end, size, out, lim),
        Method::Filter(..) | Method::Bcj2 => Err(Stop::Unsupported),
    };
    let stopped = inp.pos();
    let n = res.map_err(|e| (e, stopped))?;
    if n != size || stopped != end {
        return Err((Stop::Bad, stopped));
    }
    Ok(n)
}

/// bzip2 streams, one or more, up to `end`.
fn bzip2_streams(inp: &mut Input<'_>, end: u64, out: &mut dyn Out, lim: &Limits) -> Result<u64, Stop> {
    let mut total = 0u64;
    let mut good = inp.pos();
    loop {
        let l = Limits { max_out: lim.max_out - total.min(lim.max_out), ..*lim };
        total += decomp::bzip2::stream(inp, out, &l, &mut good)?;
        if inp.pos() >= end {
            return Ok(total);
        }
    }
}

/// Stored bytes, `size` of them, read as they are.
fn copy(
    r: &Reader<'_>,
    inp: &mut Input<'_>,
    end: u64,
    size: u64,
    out: &mut dyn Out,
    lim: &Limits,
) -> Result<u64, Stop> {
    if size > lim.max_out {
        return Err(Stop::Budget);
    }
    let mut left = size;
    while left > 0 {
        let n = left.min(1 << 20);
        let b = r.bytes(inp.pos(), n as usize).filter(|_| inp.pos() + n <= end).ok_or(Stop::Bad)?;
        out.put(&b)?;
        inp.seek(inp.pos() + n);
        left -= n;
    }
    Ok(size)
}

/// BCJ2: x86 code whose calls and jumps were taken out into streams of
/// their own (inputs `inp0 + 1` and `+ 2`: big-endian absolute addresses),
/// with a range-coded stream (`+ 3`) saying which `E8`, `E9` and `0F 8x`
/// opcodes were converted. The call and jump streams are decoded into
/// memory first (they're small); the main stream (`inp0`) is then decoded
/// and put back together on its way to `out`.
fn bcj2(
    r: &Reader<'_>,
    g: &Graph<'_>,
    inp0: u64,
    size: u64,
    out: &mut dyn Out,
    lim: &Limits,
    depth: u32,
) -> Result<u64, Fail> {
    let first = g.first();
    let feed = |src: Source, sink: &mut dyn Out, l: &Limits| -> Result<u64, Fail> {
        match src {
            Source::Coded(o) => produce(r, g, o, sink, l, depth + 1),
            Source::Packed(p) => {
                let len = g.packed.get(p).map_or(0, |x| x.1);
                unpack(r, g, p, Method::Copy, len, sink, l)
            }
        }
    };
    let side = |i: u64| -> Result<Vec<u8>, Fail> {
        let mut keep = Keep { data: Vec::new(), max: MAX_BCJ2_SIDE as usize };
        let l = Limits { max_out: MAX_BCJ2_SIDE, ..*lim };
        let src = g.source(i).ok_or((Stop::Bad, first))?;
        // A side stream that fails doesn't say where the data went bad:
        // from the folder's start.
        feed(src, &mut keep, &l).map_err(|(s, _)| (s, first))?;
        Ok(keep.data)
    };
    let call = side(inp0 + 1)?;
    let jump = side(inp0 + 2)?;
    let Some(Source::Packed(rc)) = g.source(inp0 + 3) else { return Err((Stop::Unsupported, first)) };
    let (rc_at, rc_len) = *g.packed.get(rc).ok_or((Stop::Bad, first))?;
    let mut rc_in = Input::reader(r, rc_at, r.len());
    rc_in.set_limit(rc_at.saturating_add(rc_len));
    let mut dec = Bcj2::new(out, call, jump, rc_in, size).map_err(|s| (s, first))?;
    let src = g.source(inp0).ok_or((Stop::Bad, first))?;
    let fed = feed(src, &mut dec, lim);
    if dec.err.is_some() {
        // The range-coded stream or a side stream doesn't fit the main one.
        return Err((Stop::Bad, first));
    }
    fed?;
    if dec.written != size || dec.ci != dec.call.len() || dec.ji != dec.jump.len() {
        return Err((Stop::Bad, first));
    }
    Ok(size)
}

/// Splits a folder's output into its files and checks each one's CRC,
/// stopping at the first that doesn't match.
struct Subs<'a> {
    files: &'a [(u64, Option<u32>)],
    i: usize,
    done: u64,
    hasher: crc32fast::Hasher,
    /// The folder's own CRC, when it has one and it isn't one file's.
    folder: Option<(u32, crc32fast::Hasher)>,
    /// Every file had a CRC.
    all_checked: bool,
    /// A file's CRC didn't match.
    mismatch: bool,
}

impl Out for Subs<'_> {
    fn put(&mut self, mut data: &[u8]) -> Result<(), Stop> {
        if let Some((_, h)) = &mut self.folder {
            h.update(data);
        }
        while !data.is_empty() {
            let &(size, crc) = self.files.get(self.i).ok_or(Stop::Bad)?;
            let n = (size - self.done).min(data.len() as u64) as usize;
            self.hasher.update(&data[..n]);
            self.done += n as u64;
            data = &data[n..];
            if self.done == size {
                let got = std::mem::take(&mut self.hasher).finalize();
                match crc {
                    Some(want) if want != got => {
                        self.mismatch = true;
                        return Err(Stop::Bad);
                    }
                    Some(_) => {}
                    None => self.all_checked = false,
                }
                self.i += 1;
                self.done = 0;
                // Skip empty files (they have no data, but may have a CRC).
                while self.files.get(self.i).is_some_and(|f| f.0 == 0) {
                    self.i += 1;
                }
            }
        }
        Ok(())
    }
}

impl Format for SevenZip {
    fn name(&self) -> &'static str {
        "7z"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"7")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[..6] == SIG && h[6] == 0 && h[7] <= 4 && crc32fast::hash(&h[12..32]).to_le_bytes() == h[8..12]
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let h = r.bytes(start, 32)?;
        let le64 = |o: usize| u64::from_le_bytes(h[o..o + 8].try_into().unwrap_or_default());
        let (off, size) = (le64(12), le64(20));
        let crc = u32::from_le_bytes([h[28], h[29], h[30], h[31]]);
        if size == 0 || size > MAX_HEADER {
            return why::not(why::FAILED_VALIDATION);
        }
        let len = 32u64.checked_add(off)?.checked_add(size)?;
        if len > avail {
            // The source ends inside the archive.
            return Some(Carved::new(avail, "7z", Category::Archive, Check::DamagedFrom { intact: avail }));
        }
        let damaged = |intact: u64| Some(Carved::new(len, "7z", Category::Archive, Check::DamagedFrom { intact }));
        let head = r.bytes(start + 32 + off, size as usize)?;
        if crc32fast::hash(&head) != crc {
            // Overwritten somewhere: where, if another file starts.
            let at = foreign_header(r, start + 32, start + len).map_or(32, |a| a - start);
            return damaged(at);
        }
        let mut budget = MAX_OUT;
        let mut c = Cursor { b: &head, p: 0 };
        // The header, decoded if it's encoded: (the main streams, the
        // files, whether the header could be read).
        let (streams, files, readable) = match c.num()? {
            0x01 => {
                let (s, f) = why::or(plain_header(&mut c), why::FAILED_VALIDATION)?;
                // The packed streams end exactly where the header starts.
                if !fills(&s, off, false) {
                    return why::not(why::FAILED_VALIDATION);
                }
                (s, f, true)
            }
            0x17 => {
                let enc = why::or(streams_info(&mut c), why::FAILED_VALIDATION)?;
                // The header's own packed stream ends where the end header
                // starts.
                if !fills(&enc, off, true) {
                    return why::not(why::FAILED_VALIDATION);
                }
                match decode_header(r, start, &enc, &mut budget) {
                    Ok(plain) => {
                        let mut c = Cursor { b: &plain, p: 0 };
                        let parsed = (c.num() == Some(0x01)).then(|| plain_header(&mut c)).flatten();
                        match parsed {
                            // The main streams end where the header's starts.
                            Some((s, f)) if fills(&s, enc.pack_pos, false) => (s, f, true),
                            // A header this doesn't follow: its framing.
                            _ => (enc, Files::default(), false),
                        }
                    }
                    Err((stop, at)) if stop.is_damage() => {
                        let blank = damage_in(r, start + 32 + enc.pack_pos, at + 1, true).unwrap_or(u64::MAX);
                        return damaged((at.min(blank) - start) / 512 * 512);
                    }
                    // Encrypted, or too big: judged by its framing.
                    Err(_) => (enc, Files::default(), false),
                }
            }
            _ => return why::not(why::FAILED_VALIDATION),
        };
        if streams.folders.iter().map(|f| f.packed).sum::<u64>() != streams.pack_sizes.len() as u64 {
            return why::not(why::FAILED_VALIDATION);
        }
        // Check each folder's packed data.
        let mut pos = 32 + streams.pack_pos;
        let mut sizes = streams.pack_sizes.iter();
        let mut verified = readable;
        let mut stored_budget = VERIFY_BUDGET;
        for (f, subs) in streams.folders.iter().zip(&streams.subs) {
            let mut packed = Vec::new();
            let mut n = 0u64;
            for &k in sizes.by_ref().take(f.packed as usize) {
                packed.push((start + pos + n, k));
                n = n.checked_add(k)?;
            }
            if f.stored && n == f.unpack && n <= stored_budget {
                stored_budget -= n;
                let mut p = pos;
                for &(size, crc) in subs {
                    match crc {
                        Some(want) => {
                            let mut hasher = crc32fast::Hasher::new();
                            let mut q = 0u64;
                            while q < size {
                                let k = (size - q).min(1 << 20);
                                hasher.update(&r.bytes(start + p + q, k as usize)?);
                                q += k;
                            }
                            if hasher.finalize() != want {
                                return damaged(p / 512 * 512);
                            }
                        }
                        None => verified = false,
                    }
                    p += size;
                }
                pos += n;
                continue;
            }
            let folder_crc = f.crc.filter(|_| subs.len() > 1).map(|c| (c, crc32fast::Hasher::new()));
            let mut out = Subs {
                files: subs,
                i: 0,
                done: 0,
                hasher: crc32fast::Hasher::new(),
                folder: folder_crc,
                all_checked: true,
                mismatch: false,
            };
            while out.files.get(out.i).is_some_and(|f| f.0 == 0) {
                out.i += 1;
            }
            match decode(r, f, &packed, &mut out, &mut budget) {
                Ok(()) => {
                    let folder_ok = out.folder.take().is_none_or(|(want, h)| h.finalize() == want);
                    if !folder_ok || out.i < out.files.len() {
                        return damaged(pos / 512 * 512);
                    }
                    verified &= out.all_checked;
                }
                Err((stop, at)) if stop.is_damage() => {
                    // A file whose CRC doesn't match: from the stream's
                    // start; decoding that fails: from where it stopped.
                    let at = if out.mismatch { start + pos } else { at };
                    let blank = damage_in(r, start + pos, at + 1, f.range_coded).unwrap_or(u64::MAX);
                    return damaged((at.min(blank) - start) / 512 * 512);
                }
                Err(_) => {
                    // Can't decode it here: no blank blocks, no other files.
                    verified = false;
                    if !f.stored {
                        let (a, b) = (start + pos, start + pos + n);
                        if let Some(at) = damage_in(r, a, b, f.range_coded) {
                            return damaged(at - start);
                        }
                    }
                }
            }
            pos += n;
        }
        let check = if verified { Check::Verified } else { Check::StructureOk };
        let mut carved = Carved::new(len, "7z", Category::Archive, check);
        carved.title = common_folder(files.names.iter().map(String::as_str));
        carved.taken = files.newest.and_then(filetime).map(|t: Timestamp| t);
        Some(carved)
    }
}

/// Whether the packed streams listed end exactly at `end` (relative to
/// the end of the signature header): where the end header is, or where
/// an encoded header's own stream starts. Unless `need_streams`, an
/// archive with no packed streams fits anywhere.
fn fills(s: &Streams, end: u64, need_streams: bool) -> bool {
    let packed = s.pack_sizes.iter().try_fold(0u64, |a, &x| a.checked_add(x));
    let fits = packed.and_then(|p| s.pack_pos.checked_add(p)).is_some_and(|e| e == end);
    fits || !need_streams && s.pack_sizes.is_empty()
}

/// Decode an encoded header (its streams `enc`): the plain header, once
/// its CRC checks out.
fn decode_header(r: &Reader<'_>, start: u64, enc: &Streams, budget: &mut u64) -> Result<Vec<u8>, (Stop, u64)> {
    let at = start + 32 + enc.pack_pos;
    let Some(f) = enc.folders.first() else { return Err((Stop::Bad, at)) };
    if enc.folders.len() != 1 || f.unpack > MAX_HEADER {
        return Err((Stop::Unsupported, at));
    }
    let mut packed = Vec::new();
    let mut p = at;
    for &n in &enc.pack_sizes {
        packed.push((p, n));
        p = p.saturating_add(n);
    }
    let mut keep = Keep { data: Vec::new(), max: MAX_HEADER as usize };
    decode(r, f, &packed, &mut keep, budget)?;
    if f.crc.is_some_and(|c| c != crc32fast::hash(&keep.data)) {
        return Err((Stop::Bad, at));
    }
    Ok(keep.data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        let mut c = Cursor { b: &[0x05, 0x81, 0x02, 0xC0, 0x34, 0x12], p: 0 };
        assert_eq!(c.num(), Some(5));
        assert_eq!(c.num(), Some(0x102));
        assert_eq!(c.num(), Some(0x1234));
        let mut c = Cursor { b: &[0b1010_0000], p: 0 };
        assert_eq!(c.bits(3), Some(vec![true, false, true]));
    }

    #[test]
    fn folders() {
        assert_eq!(common_folder(["Trip/", "Trip/a.jpg", "Trip\\b.jpg"]).as_deref(), Some("Trip"));
        assert_eq!(common_folder(["Trip/a.jpg", "b.jpg"]), None);
    }
}
