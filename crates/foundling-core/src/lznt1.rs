//! LZNT1, the compression Windows uses for NTFS's "Compress contents to
//! save disk space".
//!
//! A compressed file is cut into *units* (normally 16 clusters, 64 KiB).
//! Each stored unit is a series of *chunks*, each holding up to 4 KiB of
//! the file:
//!
//! - a 2-byte header: the low 12 bits are the chunk's stored length minus
//!   one, and the top bit says whether it's compressed. A zero header ends
//!   the unit early; the rest of the unit is zeros.
//! - an uncompressed chunk is the bytes themselves.
//! - a compressed chunk is groups of a flag byte and eight items. A 0 bit
//!   is a literal byte, a 1 bit a 2-byte back-reference. How its 16 bits
//!   split into distance and length depends on how far into the chunk the
//!   output is: the further in, the more bits go to the distance.
//!
//! A chunk that decodes to less than 4 KiB is followed by zeros.
//!
//! The data comes from damaged or deleted files, so decoding is strictly
//! bounded: it writes only into the buffer it's given, every step consumes
//! input or stops, and nonsense (a reference before the start, a chunk
//! longer than what's stored) stops it and says where.

/// Bytes of the file each chunk holds.
pub const CHUNK: usize = 4096;

/// Decode one stored unit, `input`, into `out` (the unit's bytes in the
/// file, normally 64 KiB). `out` is zero-filled first, so anything the
/// stored data doesn't reach reads as zeros, as NTFS itself returns them.
///
/// Only the first `trusted` bytes of `input` are known to be what was
/// written (the rest couldn't be read). A chunk that reaches past them is
/// damage.
///
/// Returns `Err(offset)` with the offset into `out` from which the bytes
/// can't be trusted: everything before it decoded cleanly.
pub fn decompress_unit(input: &[u8], trusted: usize, out: &mut [u8]) -> Result<(), usize> {
    out.fill(0);
    let mut i = 0usize;
    let mut o = 0usize;
    while o < out.len() {
        let Some(h) = input.get(i..i + 2) else { break };
        let h = u16::from_le_bytes([h[0], h[1]]);
        if h == 0 {
            break;
        }
        let len = usize::from(h & 0x0FFF) + 1;
        let start = i + 2;
        let end = start + len;
        if end > input.len() || end > trusted {
            return Err(o);
        }
        let src = &input[start..end];
        let dst_end = (o + CHUNK).min(out.len());
        let dst = &mut out[o..dst_end];
        if h & 0x8000 != 0 {
            decompress_chunk(src, dst).map_err(|()| o)?;
        } else {
            let n = src.len().min(dst.len());
            dst[..n].copy_from_slice(&src[..n]);
        }
        i = end;
        o = dst_end;
    }
    Ok(())
}

/// Decode one compressed chunk into `dst` (at most 4 KiB). Returns how many
/// bytes it produced; the rest of `dst` is left as it was (zeros).
fn decompress_chunk(src: &[u8], dst: &mut [u8]) -> Result<usize, ()> {
    let mut s = 0usize;
    let mut d = 0usize;
    while s < src.len() {
        let flags = src[s];
        s += 1;
        for bit in 0..8 {
            if s >= src.len() {
                break;
            }
            if flags & (1 << bit) == 0 {
                *dst.get_mut(d).ok_or(())? = src[s];
                d += 1;
                s += 1;
                continue;
            }
            let t = src.get(s..s + 2).ok_or(())?;
            let token = usize::from(u16::from_le_bytes([t[0], t[1]]));
            s += 2;
            // The further into the chunk, the more bits for the distance:
            // 4 bits up to 16 bytes in, then one more each time it doubles.
            let mut length_bits = 12u32;
            let mut pos = d.checked_sub(1).ok_or(())?;
            while pos >= 0x10 {
                length_bits -= 1;
                pos >>= 1;
            }
            let length = (token & ((1 << length_bits) - 1)) + 3;
            let distance = (token >> length_bits) + 1;
            if distance > d || d + length > dst.len() {
                return Err(());
            }
            // Byte by byte: the copy may overlap what it's producing.
            for _ in 0..length {
                dst[d] = dst[d - distance];
                d += 1;
            }
        }
    }
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chunk header for `len` stored bytes.
    fn header(len: usize, compressed: bool) -> [u8; 2] {
        let h = (len - 1) as u16 | 0x3000 | if compressed { 0x8000 } else { 0 };
        h.to_le_bytes()
    }

    #[test]
    fn literals_and_a_back_reference() {
        // "abcabcabcabc": three literals, then a reference 3 back, 9 long.
        // At output position 3 the split is 4 bits of distance, 12 of length.
        let token: u16 = (2 << 12) | (9 - 3);
        let mut body = vec![0b0000_1000, b'a', b'b', b'c'];
        body.extend(token.to_le_bytes());
        let mut input = header(body.len(), true).to_vec();
        input.extend(&body);
        let mut out = [0xEEu8; 16];
        assert_eq!(decompress_unit(&input, input.len(), &mut out), Ok(()));
        assert_eq!(&out[..12], b"abcabcabcabc");
        assert_eq!(out[12..], [0; 4], "the rest of the chunk is zeros");
    }

    #[test]
    fn uncompressed_chunks_and_end_marker() {
        let mut input = header(CHUNK, false).to_vec();
        input.extend(vec![7u8; CHUNK]);
        input.extend(header(3, false));
        input.extend([1, 2, 3]);
        input.extend([0, 0, 9, 9]);
        let mut out = vec![0xEEu8; 3 * CHUNK];
        assert_eq!(decompress_unit(&input, input.len(), &mut out), Ok(()));
        assert!(out[..CHUNK].iter().all(|&b| b == 7));
        assert_eq!(out[CHUNK..CHUNK + 3], [1, 2, 3]);
        assert!(out[CHUNK + 3..].iter().all(|&b| b == 0));
    }

    #[test]
    fn nonsense_is_reported_where_it_starts() {
        // A good first chunk, then one that refers before its start.
        let mut input = header(CHUNK, false).to_vec();
        input.extend(vec![1u8; CHUNK]);
        input.extend(header(3, true));
        input.extend([0b0000_0001, 0x00, 0x10]);
        let mut out = vec![0u8; 2 * CHUNK];
        assert_eq!(decompress_unit(&input, input.len(), &mut out), Err(CHUNK));
        // A chunk longer than what's stored, or past the readable part.
        let mut short = header(100, true).to_vec();
        short.extend([0u8; 10]);
        assert_eq!(decompress_unit(&short, short.len(), &mut out), Err(0));
        assert_eq!(decompress_unit(&input, 50, &mut out), Err(0));
    }

    #[test]
    fn random_input_never_panics_or_overruns() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut out = vec![0u8; 16 * CHUNK];
        for round in 0..2000 {
            let len = (next() % 9000) as usize;
            let mut input: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            if round % 2 == 0 && input.len() >= 2 {
                // Plausible headers get further into the decoder.
                let h = (next() as u16 & 0x0FFF) | 0xB000;
                input[..2].copy_from_slice(&h.to_le_bytes());
            }
            let trusted = (next() as usize) % (len + 1);
            let _ = decompress_unit(&input, trusted, &mut out[..(next() % (16 * CHUNK as u64)) as usize]);
        }
    }
}
