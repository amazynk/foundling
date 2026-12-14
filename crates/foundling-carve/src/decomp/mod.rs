//! Decoders for LZMA, LZMA2, bzip2, Deflate, Deflate64, PPMd and Brotli,
//! and the filters xz and 7z put before them (BCJ2, the branch converters,
//! delta), so the carver can check xz, `.lzma`, bzip2 and 7z files (and
//! ZIP members compressed with Deflate64, LZMA, bzip2, Zstandard, xz or
//! PPMd, and WOFF2 fonts) by their content, not only their framing.
//!
//! They exist to verify, not to extract: what they decode is fed through
//! checksums (CRC-32, CRC-64, SHA-256, BLAKE2sp, bzip2's CRC) and counted,
//! and kept, up to a set size, only where the carver reads it (a 7z
//! header, a ZIP member, the start of a tar). Each one:
//!
//! - streams its input from the disk in chunks ([`Input`]);
//! - holds bounded memory: LZMA's dictionary window is at most
//!   [`Limits::max_window`] (64 MiB by default); a file that reaches
//!   further back than that can't be checked here, which is
//!   [`Stop::Budget`], never a failure;
//! - stops after [`Limits::max_out`] bytes of output (a work limit; also
//!   [`Stop::Budget`]);
//! - uses checked arithmetic and never panics on hostile input;
//! - says exactly where its input ended, so a file's end is known to the
//!   byte.
//!
//! They follow the published descriptions: the LZMA SDK's
//! `lzma-specification.txt` (range coder and LZMA), the `.xz` file format
//! specification (LZMA2 chunks, filters, CRC-64), the bzip2 format as
//! documented (blocks, Huffman tables, MTF, the Burrows–Wheeler
//! transform), RFC 1951 and PKWARE's APPNOTE (Deflate, Deflate64). No
//! outside code was copied. The branch filters and BCJ2 follow the
//! algorithms as described for 7-Zip and xz's branch converters. Zstandard
//! (ZIP method 93) is decoded by `ruzstd`. Brotli (RFC 7932) is decoded by
//! the vendored `compcol` (see [`brotli`]); it holds its input in memory
//! rather than streaming it, and its window is at most 16 MiB.
//!
//! A cabinet folder's MSZIP (Deflate with history carried across its
//! blocks, [MS-MCI]) is decoded here too; its LZX and Quantum by the
//! vendored `compcol` decoders, adapted to these conventions in [`cab`].
//! RAR's compression is decoded by `rars` and the vendored `compcol`,
//! adapted in `rar`; most of those decoders take a member's packed data
//! whole.

pub(crate) mod bcj;
pub(crate) mod bcj2;
pub(crate) mod brotli;
pub(crate) mod bzip2;
pub(crate) mod cab;
pub(crate) mod crc;
pub(crate) mod inflate;
pub(crate) mod lzma;
pub(crate) mod ppmd7;
pub(crate) mod ppmd8;

use std::borrow::Cow;

use crate::Reader;

/// Why decoding stopped before the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stop {
    /// The input ended first: the file is cut off.
    Truncated,
    /// The data isn't valid there, or a checksum or size didn't match.
    Bad,
    /// More output, or a larger window, than allowed: it can't be checked
    /// here (not a fault of the file).
    Budget,
    /// Something these decoders don't do (a bzip2 "randomised" block, an
    /// unknown filter or method): it can't be checked here.
    Unsupported,
}

impl Stop {
    /// Whether the file itself is at fault (rather than this decoder
    /// declining to check it).
    pub fn is_damage(self) -> bool {
        matches!(self, Self::Truncated | Self::Bad)
    }
}

/// How much one decode may cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The most bytes produced, in all.
    pub max_out: u64,
    /// The largest dictionary window (or PPMd model memory) held.
    pub max_window: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { max_out: 16 << 30, max_window: 64 << 20 }
    }
}

/// Where decoded bytes go: a checksum, a counter, or (for a 7z header) a
/// bounded buffer. Returning an error stops the decoder.
pub(crate) trait Out {
    fn put(&mut self, data: &[u8]) -> Result<(), Stop>;
}

/// Counts what comes out and forgets it.
#[derive(Debug, Default)]
pub(crate) struct Count(pub u64);

impl Out for Count {
    fn put(&mut self, data: &[u8]) -> Result<(), Stop> {
        self.0 += data.len() as u64;
        Ok(())
    }
}

/// The CRC-32 (zlib's) and length of what comes out.
#[derive(Debug, Default)]
pub(crate) struct Crc32 {
    pub hasher: crc32fast::Hasher,
    pub len: u64,
}

impl Out for Crc32 {
    fn put(&mut self, data: &[u8]) -> Result<(), Stop> {
        self.hasher.update(data);
        self.len += data.len() as u64;
        Ok(())
    }
}

/// What comes out, kept, up to `max` bytes (more is [`Stop::Budget`]).
#[derive(Debug, Default)]
pub(crate) struct Keep {
    pub data: Vec<u8>,
    pub max: usize,
}

impl Out for Keep {
    fn put(&mut self, data: &[u8]) -> Result<(), Stop> {
        if self.data.len().saturating_add(data.len()) > self.max {
            return Err(Stop::Budget);
        }
        self.data.extend_from_slice(data);
        Ok(())
    }
}

/// Where compressed bytes come from: a slice, or the carver's stream read
/// in chunks. Offsets are the source's own (stream offsets for a
/// [`Reader`]). A soft limit (one compressed stream's recorded size) can
/// be set: running into it is [`Stop::Bad`] (the data doesn't fit its
/// size), while running into the source's end is [`Stop::Truncated`].
pub(crate) struct Input<'a> {
    reader: Option<&'a Reader<'a>>,
    buf: Cow<'a, [u8]>,
    /// Source offset of `buf[0]`.
    buf_at: u64,
    /// Next byte: `buf[i]`.
    i: usize,
    /// `i` may go up to here: the end of `buf` or the limit.
    stop: usize,
    /// The soft limit.
    limit: u64,
    /// The source's end (or as far as the caller lets it read).
    end: u64,
}

impl std::fmt::Debug for Input<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Input").field("pos", &self.pos()).field("limit", &self.limit).field("end", &self.end).finish()
    }
}

/// How much is read from the disk at a time.
const CHUNK: u64 = 256 * 1024;

impl<'a> Input<'a> {
    pub(crate) fn slice(data: &'a [u8]) -> Self {
        let n = data.len() as u64;
        Self { reader: None, buf: Cow::Borrowed(data), buf_at: 0, i: 0, stop: data.len(), limit: n, end: n }
    }

    /// The stream from `at` up to `end` (both stream offsets).
    pub(crate) fn reader(r: &'a Reader<'a>, at: u64, end: u64) -> Self {
        let end = end.min(r.len()).max(at);
        Self { reader: Some(r), buf: Cow::Owned(Vec::new()), buf_at: at, i: 0, stop: 0, limit: end, end }
    }

    /// The offset of the next byte.
    pub(crate) fn pos(&self) -> u64 {
        self.buf_at + self.i as u64
    }

    /// The soft limit (the source's end if none was set).
    pub(crate) fn limit(&self) -> u64 {
        self.limit
    }

    /// Stop at offset `limit` (at most the source's end).
    pub(crate) fn set_limit(&mut self, limit: u64) {
        self.limit = limit.min(self.end);
        self.restop();
    }

    fn restop(&mut self) {
        let room = usize::try_from(self.limit.saturating_sub(self.buf_at)).unwrap_or(usize::MAX);
        self.stop = room.min(self.buf.len());
    }

    /// The next byte.
    #[inline]
    pub(crate) fn byte(&mut self) -> Result<u8, Stop> {
        if self.i < self.stop {
            let b = self.buf[self.i];
            self.i += 1;
            return Ok(b);
        }
        self.refill()?;
        let b = self.buf[self.i];
        self.i += 1;
        Ok(b)
    }

    /// Make `buf[i]` readable, or say why not.
    #[cold]
    fn refill(&mut self) -> Result<(), Stop> {
        let pos = self.pos();
        if pos >= self.limit {
            return Err(if self.limit < self.end { Stop::Bad } else { Stop::Truncated });
        }
        let Some(r) = self.reader else { return Err(Stop::Truncated) };
        let n = CHUNK.min(self.end - pos) as usize;
        let data = r.bytes(pos, n).ok_or(Stop::Truncated)?;
        self.buf = Cow::Owned(data);
        self.buf_at = pos;
        self.i = 0;
        self.restop();
        if self.stop == 0 {
            return Err(Stop::Truncated);
        }
        Ok(())
    }

    /// The next `n` bytes (a header; `n` is small).
    pub(crate) fn take(&mut self, n: usize) -> Result<Vec<u8>, Stop> {
        (0..n).map(|_| self.byte()).collect()
    }

    /// Move to offset `to`, forward or back.
    pub(crate) fn seek(&mut self, to: u64) {
        if to >= self.buf_at && to - self.buf_at <= self.buf.len() as u64 {
            self.i = (to - self.buf_at) as usize;
        } else {
            self.buf = Cow::Owned(Vec::new());
            self.buf_at = to;
            self.i = 0;
        }
        self.restop();
    }
}

/// What a decode came to, for callers outside the crate (the fuzz target)
/// and for tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoded {
    /// `None` when it ended where the data says it ends.
    pub stop: Option<Stop>,
    /// Input bytes used (where it ended, or stopped).
    pub consumed: u64,
    /// Bytes produced.
    pub produced: u64,
    /// The CRC-32 of what was produced.
    pub crc32: u32,
}

fn finish(r: Result<(), Stop>, inp: &Input<'_>, out: Crc32) -> Decoded {
    Decoded { stop: r.err(), consumed: inp.pos(), produced: out.len, crc32: out.hasher.finalize() }
}

/// Decode a `.lzma` file (the LZMA SDK's "LZMA alone" format: a 13-byte
/// header, then LZMA data).
pub fn lzma_alone(data: &[u8], lim: &Limits) -> Decoded {
    let mut inp = Input::slice(data);
    let mut out = Crc32::default();
    let r = lzma::alone(&mut inp, &mut out, lim).map(|_| ());
    finish(r, &inp, out)
}

/// Decode raw LZMA data with the 5-byte properties 7z and ZIP give
/// (properties byte, dictionary size), up to `size` bytes if known.
pub fn lzma_raw(data: &[u8], props: [u8; 5], size: Option<u64>, lim: &Limits) -> Decoded {
    let mut inp = Input::slice(data);
    let mut out = Crc32::default();
    let r = lzma::Props::parse(&props)
        .ok_or(Stop::Bad)
        .and_then(|p| lzma::decode(&mut inp, p, size, true, &mut out, lim).map(|_| ()));
    finish(r, &inp, out)
}

/// Decode an LZMA2 stream with dictionary size property `dict` (as xz
/// and 7z record it).
pub fn lzma2(data: &[u8], dict: u8, lim: &Limits) -> Decoded {
    let mut inp = Input::slice(data);
    let mut out = Crc32::default();
    let r = lzma::lzma2_dict(dict).ok_or(Stop::Bad).and_then(|d| lzma::lzma2(&mut inp, d, &mut out, lim).map(|_| ()));
    finish(r, &inp, out)
}

/// Inflate a Deflate stream (or, with `deflate64`, a Deflate64 one).
pub fn inflate(data: &[u8], deflate64: bool, lim: &Limits) -> Decoded {
    let mut inp = Input::slice(data);
    let mut out = Crc32::default();
    let r = inflate::inflate(&mut inp, &mut out, deflate64, lim).map(|_| ());
    finish(r, &inp, out)
}

/// Decode one bzip2 stream (`BZh…`), checking every block's CRC and the
/// stream's combined CRC.
pub fn bzip2(data: &[u8], lim: &Limits) -> Decoded {
    let mut inp = Input::slice(data);
    let mut out = Crc32::default();
    let mut good = 0;
    let r = bzip2::stream(&mut inp, &mut out, lim, &mut good).map(|_| ());
    finish(r, &inp, out)
}

/// Decode one Brotli stream (RFC 7932), ending exactly where its last
/// meta-block (and the zero padding of that byte) ends.
pub fn brotli(data: &[u8], lim: &Limits) -> Decoded {
    let mut out = Crc32::default();
    let (r, consumed) = brotli::decode(data, &mut out, lim);
    Decoded { stop: r.err(), consumed, produced: out.len, crc32: out.hasher.finalize() }
}

/// A ZIP member compressed with bzip2 (method 12), `size` bytes once
/// decoded: what it decodes to (at most `size` + 1 bytes are kept).
pub(crate) fn zip_bzip2(raw: &[u8], size: u64) -> Result<Vec<u8>, Stop> {
    let mut inp = Input::slice(raw);
    let mut keep = Keep { data: Vec::new(), max: usize::try_from(size).unwrap_or(usize::MAX).saturating_add(1) };
    let lim = Limits { max_out: size.saturating_add(1), ..Limits::default() };
    let mut good = 0;
    bzip2::stream(&mut inp, &mut keep, &lim, &mut good).map_err(|s| if s == Stop::Budget { Stop::Bad } else { s })?;
    Ok(keep.data)
}

/// A ZIP member compressed with LZMA (method 14): a 2-byte version, the
/// properties' length (5) and the properties, then LZMA data of `size`
/// bytes once decoded (perhaps with an end marker).
pub(crate) fn zip_lzma(raw: &[u8], size: u64) -> Result<Vec<u8>, Stop> {
    let props = raw.get(4..9).filter(|_| raw.get(2..4) == Some(&[5, 0])).ok_or(Stop::Bad)?;
    let props = lzma::Props::parse(props).ok_or(Stop::Bad)?;
    let mut inp = Input::slice(&raw[9..]);
    let mut keep = Keep { data: Vec::new(), max: usize::try_from(size).unwrap_or(usize::MAX).saturating_add(1) };
    let lim = Limits { max_out: size.saturating_add(1), ..Limits::default() };
    lzma::decode(&mut inp, props, Some(size), true, &mut keep, &lim)
        .map_err(|s| if s == Stop::Budget && keep.data.len() as u64 > size { Stop::Bad } else { s })?;
    Ok(keep.data)
}

/// A ZIP member compressed with Deflate64 (method 9), `size` bytes once
/// decoded: what it decodes to.
pub(crate) fn zip_deflate64(raw: &[u8], size: u64) -> Result<Vec<u8>, Stop> {
    let mut inp = Input::slice(raw);
    let mut keep = Keep { data: Vec::new(), max: usize::try_from(size).unwrap_or(usize::MAX).saturating_add(1) };
    let lim = Limits { max_out: size.saturating_add(1), ..Limits::default() };
    inflate::inflate(&mut inp, &mut keep, true, &lim).map_err(|s| if s == Stop::Budget { Stop::Bad } else { s })?;
    Ok(keep.data)
}

/// The largest Zstandard window decoded (as for LZMA).
const MAX_ZSTD_WINDOW: u64 = 64 << 20;

/// A ZIP member compressed with Zstandard (method 93), `size` bytes once
/// decoded: what its frames decode to (at most `size` + 1 bytes are
/// kept). Decoded by `ruzstd`, which the workspace already uses for
/// Btrfs and disk images; a window over 64 MiB isn't decoded
/// ([`Stop::Budget`]). The member's CRC-32 is the check.
pub(crate) fn zip_zstd(raw: &[u8], size: u64) -> Result<Vec<u8>, Stop> {
    use ruzstd::decoding::StreamingDecoder;
    use ruzstd::decoding::errors::FrameDecoderError as E;
    use std::io::Read;
    let max = size.saturating_add(1);
    let mut out = Vec::new();
    let mut rest = raw;
    while !rest.is_empty() {
        let dec = StreamingDecoder::new_with_max_window_size(&mut rest, MAX_ZSTD_WINDOW).map_err(|e| match e {
            E::WindowSizeTooBig { .. } | E::DictNotProvided { .. } => Stop::Unsupported,
            _ => Stop::Bad,
        })?;
        let room = max.saturating_sub(out.len() as u64);
        dec.take(room).read_to_end(&mut out).map_err(|_| Stop::Bad)?;
        if out.len() as u64 > size {
            return Err(Stop::Bad);
        }
    }
    Ok(out)
}

/// Put BCJ2's four streams back together: `main`, the `call` and `jump`
/// targets, and the range-coded stream `rc`, into `size` bytes. For the
/// fuzz target.
pub fn bcj2(main: &[u8], call: &[u8], jump: &[u8], rc: &[u8], size: u64) -> Decoded {
    let mut out = Crc32::default();
    let inp = Input::slice(rc);
    let r = match bcj2::Bcj2::new(&mut out, call.to_vec(), jump.to_vec(), inp, size) {
        Ok(mut d) => {
            let r = d.put(main).and_then(|()| {
                let whole = d.written == size && d.ci == d.call.len() && d.ji == d.jump.len();
                if whole { Ok(()) } else { Err(Stop::Bad) }
            });
            let used = d.rc.pos();
            (r, used)
        }
        Err(e) => (Err(e), 0),
    };
    Decoded { stop: r.0.err(), consumed: r.1, produced: out.len, crc32: out.hasher.finalize() }
}

/// Undo a filter on `data`, handed to it `piece` bytes at a time: `kind`
/// 0 is BCJ x86, 1 ARM, 2 ARM-Thumb, 3 ARM64, 4 PowerPC, 5 SPARC, 6
/// IA-64, 7 RISC-V, and 8 to 255 delta by `kind - 7`; `start` is the
/// position the branch converters count from. For the fuzz target: the
/// result must not depend on `piece`.
pub fn unfilter(kind: u8, start: u32, data: &[u8], piece: usize) -> Vec<u8> {
    use bcj::Kind;
    let kind = match kind {
        0 => Kind::X86,
        1 => Kind::Arm,
        2 => Kind::ArmThumb,
        3 => Kind::Arm64,
        4 => Kind::Ppc,
        5 => Kind::Sparc,
        6 => Kind::Ia64,
        7 => Kind::RiscV,
        k => Kind::Delta(usize::from(k) - 7),
    };
    let mut keep = Keep { data: Vec::new(), max: usize::MAX };
    let mut f = bcj::Filter::new(kind, start, &mut keep);
    for c in data.chunks(piece.max(1)) {
        let _ = f.put(c);
    }
    let _ = f.finish();
    keep.data
}

/// How much of the start of the output [`Head`] keeps.
pub(crate) const HEAD: usize = 64 * 1024;

/// Keeps the first [`HEAD`] bytes of the output (to see what's inside: a
/// tar archive), and forgets the rest.
#[derive(Debug, Default)]
pub(crate) struct Head(pub Vec<u8>);

impl Out for Head {
    fn put(&mut self, data: &[u8]) -> Result<(), Stop> {
        let n = HEAD.saturating_sub(self.0.len()).min(data.len());
        self.0.extend_from_slice(&data[..n]);
        Ok(())
    }
}

/// Decode 7z PPMd (variant H) data of order `order` with `mem` bytes of
/// model memory to exactly `size` bytes.
pub(crate) fn ppmd7(
    inp: &mut Input<'_>,
    order: u32,
    mem: u32,
    size: u64,
    out: &mut dyn Out,
    lim: &Limits,
) -> Result<(), Stop> {
    ppmd7::decode(inp, order, mem, size, out, lim)
}

/// Decode 7z PPMd data with its 5-byte properties (order, then the
/// memory size, little-endian) to `size` bytes.
pub fn ppmd7_raw(data: &[u8], props: [u8; 5], size: u64, lim: &Limits) -> Decoded {
    let mut inp = Input::slice(data);
    let mut out = Crc32::default();
    let mem = u32::from_le_bytes([props[1], props[2], props[3], props[4]]);
    let r = ppmd7::decode(&mut inp, u32::from(props[0]), mem, size, &mut out, lim);
    finish(r, &inp, out)
}

/// A ZIP member compressed with PPMd (method 98, variant I rev. 1),
/// `size` bytes once decoded: what it decodes to (at most `size` + 1
/// bytes are kept).
pub(crate) fn zip_ppmd(raw: &[u8], size: u64) -> Result<Vec<u8>, Stop> {
    let mut inp = Input::slice(raw);
    let mut keep = Keep { data: Vec::new(), max: usize::try_from(size).unwrap_or(usize::MAX).saturating_add(1) };
    let lim = Limits { max_out: size.saturating_add(1), ..Limits::default() };
    ppmd8::zip(&mut inp, size, &mut keep, &lim)
        .map_err(|s| if s == Stop::Budget && keep.data.len() as u64 > size { Stop::Bad } else { s })?;
    Ok(keep.data)
}

/// Decode a cabinet folder: `type_compress` as its CFFOLDER records it
/// (MSZIP, Quantum or LZX and their window), and its data blocks, each
/// its compressed bytes and recorded uncompressed size. `consumed` is the
/// compressed bytes of the blocks decoded whole (on a stop, those before
/// the block at fault).
pub fn cab_folder(type_compress: u16, blocks: &[(&[u8], u16)], lim: &Limits) -> Decoded {
    let mut out = Crc32::default();
    let total = blocks.iter().map(|b| u64::from(b.1)).sum();
    let (r, done) = match cab::Method::parse(type_compress).ok_or(Stop::Bad) {
        Err(e) => (Err(e), 0),
        Ok(m) => match cab::Folder::new(m, total, lim) {
            Err(e) => (Err(e), 0),
            Ok(mut f) => {
                let r = blocks.iter().try_for_each(|&(data, size)| f.push(data, size, &mut out));
                let r = r.and_then(|()| f.finish(&mut out));
                (r, f.done)
            }
        },
    };
    let consumed = blocks.iter().take(usize::try_from(done).unwrap_or(usize::MAX)).map(|b| b.0.len() as u64).sum();
    Decoded { stop: r.err(), consumed, produced: out.len, crc32: out.hasher.finalize() }
}

/// Decode a ZIP PPMd member (method 98: its 2-byte header, then variant
/// I rev. 1 data) to `size` bytes.
pub fn ppmd8_zip(data: &[u8], size: u64, lim: &Limits) -> Decoded {
    let mut inp = Input::slice(data);
    let mut out = Crc32::default();
    let r = ppmd8::zip(&mut inp, size, &mut out, lim);
    finish(r, &inp, out)
}

// ---------------------------------------------------------------- RAR

pub(crate) mod blake2sp;
pub(crate) mod rar;

/// Decode one RAR member's packed `data` to `size` bytes, as unpack
/// `version` 15 (RAR 1.3 and 1.5), 20 (2.x), 29 (2.9 to 4.x) or 50 (5,
/// with the largest power-of-two window `lim` allows, at least 128 KiB).
/// Any other version is [`Stop::Unsupported`]. The decoders take the
/// member's packed data whole, so `consumed` is all of it when it got
/// that far.
pub fn rar(version: u8, data: &[u8], size: u64, lim: &Limits) -> Decoded {
    let codec = match version {
        15 => rar::Codec::V15,
        20 => rar::Codec::V20,
        29 => rar::Codec::V29,
        50 => {
            let max = (lim.max_window as u64).max(128 << 10);
            rar::Codec::V50 { window: 1 << max.ilog2() }
        }
        _ => {
            return Decoded { stop: Some(Stop::Unsupported), consumed: 0, produced: 0, crc32: crc32fast::hash(&[]) };
        }
    };
    let mut out = Crc32::default();
    let m = rar::Member { at: 0, packed: data.len() as u64, size };
    let r = rar::group(data, codec, &[m], &mut out, lim);
    let consumed = match r {
        Err((Stop::Budget, _)) if out.len == 0 => 0,
        _ => data.len() as u64,
    };
    Decoded { stop: r.err().map(|e| e.0), consumed, produced: out.len, crc32: out.hasher.finalize() }
}
