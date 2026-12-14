//! Brotli (RFC 7932), decoded by the vendored `compcol` (MIT, see
//! `docs/THIRD-PARTY.md`), adapted to this module's conventions: output
//! into an [`Out`], a work limit and a window limit ([`Limits`]), the
//! stream's reasons for stopping as [`Stop`], and exactly where the stream
//! ended.
//!
//! compcol takes its input in slices and buffers a meta-block until it has
//! all of it; it doesn't say where in its input the stream ended. So the
//! input is handed over in pieces (a larger piece while a meta-block is
//! still incomplete), and where the stream ended, or where it went wrong,
//! is found by decoding shorter and shorter beginnings of the input: the
//! shortest one that ends the stream (or fails the same way). A stream
//! that decodes is decoded once more per halving, which costs little next
//! to reading it: nothing in the carver decodes Brotli larger than a font.
//!
//! What compcol checks: the stream header (WBITS 10 to 24; the
//! large-window form, which isn't RFC 7932, is [`Stop::Unsupported`]),
//! every meta-block's header, simple and complex prefix codes (complete,
//! symbols in range and distinct), block switches, context maps (run
//! lengths within the map, inverse move-to-front), distances (inside the
//! window and the output so far, or a dictionary word of length 4 to 24
//! with a transform up to 120), and that no command overruns its
//! meta-block's length. This adapter adds that the stream's last byte
//! holds nothing but zero padding after the last meta-block.

use compcol::{Decoder as _, Error};

use super::{Count, Limits, Out, Stop};

/// The first piece of input handed over at a time.
const PIECE: usize = 1 << 20;
/// Decoded bytes taken from compcol at a time.
const OUT_BUF: usize = 64 * 1024;

fn stop_of(e: Error) -> Stop {
    match e {
        Error::UnexpectedEnd => Stop::Truncated,
        Error::Unsupported => Stop::Unsupported,
        Error::OutputLimitExceeded => Stop::Budget,
        _ => Stop::Bad,
    }
}

/// The sliding window the stream header asks for (RFC 7932 §9.1), in
/// bytes, or why it can't be decoded: the large-window form isn't RFC 7932
/// (unsupported), and the one invalid pattern can't occur otherwise.
fn window(data: &[u8]) -> Result<usize, Stop> {
    let &b = data.first().ok_or(Stop::Truncated)?;
    let wbits = if b & 1 == 0 {
        16
    } else if (b >> 1) & 7 != 0 {
        17 + ((b >> 1) & 7)
    } else {
        match (b >> 4) & 7 {
            0 => 17,
            1 => return Err(Stop::Unsupported),
            m => 8 + m,
        }
    };
    Ok((1usize << wbits) - 16)
}

/// One pass over `data`: decoded bytes into `out` (at most
/// `lim.max_out`). `Ok(true)`: the stream ended and nothing but zero
/// padding follows in `data`; `Ok(false)`: it ended before `data` did.
fn pass(data: &[u8], out: &mut dyn Out, lim: &Limits) -> Result<bool, Stop> {
    if window(data)? > lim.max_window {
        return Err(Stop::Budget);
    }
    let mut d = compcol::brotli::Decoder::new();
    let mut buf = vec![0u8; OUT_BUF];
    let mut produced = 0u64;
    let mut emit = |b: &[u8], produced: &mut u64| -> Result<(), Stop> {
        let room = lim.max_out.saturating_sub(*produced);
        let n = usize::try_from(room).unwrap_or(usize::MAX).min(b.len());
        out.put(&b[..n])?;
        *produced += n as u64;
        if n < b.len() { Err(Stop::Budget) } else { Ok(()) }
    };
    let mut rest = data;
    let mut piece = PIECE;
    while !rest.is_empty() {
        let (now, later) = rest.split_at(piece.min(rest.len()));
        rest = later;
        let mut input = now;
        let mut any = false;
        loop {
            let (p, _) = d.decode(input, &mut buf).map_err(stop_of)?;
            input = &input[p.consumed.min(input.len())..];
            emit(&buf[..p.written], &mut produced)?;
            any |= p.written > 0;
            if p.written < buf.len() && input.is_empty() {
                break;
            }
        }
        // A meta-block still incomplete: hand over more at once next time
        // (compcol starts the meta-block over with every piece).
        piece = if any { PIECE } else { piece.saturating_mul(2) };
    }
    loop {
        let (p, status) = d.finish(&mut buf).map_err(stop_of)?;
        emit(&buf[..p.written], &mut produced)?;
        if status == compcol::Status::StreamEnd {
            return Ok(d.has_only_valid_padding_and_no_trailing_input());
        }
        if p.written == 0 {
            // No progress and no end: can't happen, but never loop.
            return Err(Stop::Bad);
        }
    }
}

/// The shortest `n` in `lo..=hi` for which `hit(n)` holds, given that it
/// holds for `hi` (and, from some point on, for every longer one).
fn shortest(mut lo: usize, mut hi: usize, hit: impl Fn(usize) -> bool) -> usize {
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if hit(mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    hi
}

/// Decode the Brotli stream at the start of `data` into `out`: `Ok` when
/// it ends where its data says, followed by zero padding only, with the
/// number of input bytes it took; otherwise why it stopped, and where (the
/// input needed to see the fault: all of it when it is cut short).
pub(crate) fn decode(data: &[u8], out: &mut dyn Out, lim: &Limits) -> (Result<(), Stop>, u64) {
    let quiet = |n: usize| pass(&data[..n], &mut Count::default(), lim);
    match pass(data, out, lim) {
        Ok(true) => (Ok(()), data.len() as u64),
        Ok(false) => {
            // Ended earlier: where (the shortest beginning that ends it),
            // and whether that byte's spare bits are zero.
            let end = shortest(1, data.len(), |n| quiet(n).is_ok());
            let r = if quiet(end) == Ok(true) { Ok(()) } else { Err(Stop::Bad) };
            (r, end as u64)
        }
        Err(Stop::Truncated) => (Err(Stop::Truncated), data.len() as u64),
        Err(s) => {
            let at = shortest(0, data.len(), |n| quiet(n).is_err_and(|e| e != Stop::Truncated));
            (Err(s), at as u64)
        }
    }
}
