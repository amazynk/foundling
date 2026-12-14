//! Byte helpers, checksums and bounded decoders shared by the formats.
//!
//! The ADC decoder and the LZFSE framing check are adapted from binal
//! (`src/formats/disk_image/udif_path.rs`), Copyright (c) 2026 the binal
//! authors, used under the MIT licence (see `docs/THIRD-PARTY.md`).

use std::io::Read;
use std::sync::OnceLock;

pub(crate) fn le16(b: &[u8], at: usize) -> u16 {
    b.get(at..at + 2).and_then(|s| s.try_into().ok()).map_or(0, u16::from_le_bytes)
}
pub(crate) fn le32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).and_then(|s| s.try_into().ok()).map_or(0, u32::from_le_bytes)
}
pub(crate) fn le64(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8).and_then(|s| s.try_into().ok()).map_or(0, u64::from_le_bytes)
}
pub(crate) fn be32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).and_then(|s| s.try_into().ok()).map_or(0, u32::from_be_bytes)
}
pub(crate) fn be64(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8).and_then(|s| s.try_into().ok()).map_or(0, u64::from_be_bytes)
}

/// "64 MiB", for messages.
pub(crate) fn human(n: u64) -> String {
    const UNITS: [&str; 6] = ["bytes", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} bytes")
    } else if v.fract() == 0.0 {
        format!("{v:.0} {}", UNITS[u])
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Text from UTF-16LE bytes, up to the first NUL.
pub(crate) fn utf16le(b: &[u8]) -> String {
    let units: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|&u| u != 0).collect();
    String::from_utf16_lossy(&units)
}

/// Text from UTF-16BE bytes, up to the first NUL.
pub(crate) fn utf16be(b: &[u8]) -> String {
    let units: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).take_while(|&u| u != 0).collect();
    String::from_utf16_lossy(&units)
}

/// Adler-32 (EWF checksums).
pub(crate) fn adler32(b: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let (mut a, mut s) = (1u32, 0u32);
    for chunk in b.chunks(5552) {
        for &x in chunk {
            a += u32::from(x);
            s += a;
        }
        a %= MOD;
        s %= MOD;
    }
    (s << 16) | a
}

/// CRC-32C (Castagnoli), as VHDX uses it.
pub(crate) fn crc32c(b: &[u8]) -> u32 {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0x82F6_3B78 ^ (c >> 1) } else { c >> 1 };
            }
            *e = c;
        }
        t
    });
    let mut c = !0u32;
    for &x in b {
        c = t[((c ^ u32::from(x)) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

/// CRC-32C of `b` with its 4-byte checksum field at `at` taken as zero.
pub(crate) fn crc32c_zeroed(b: &[u8], at: usize) -> u32 {
    let mut v = b.to_vec();
    if let Some(f) = v.get_mut(at..at + 4) {
        f.fill(0);
    }
    crc32c(&v)
}

/// Inflate `input` (a zlib stream, or raw DEFLATE when `zlib` is false)
/// into at most `max` bytes. More output than `max` is an error, so a
/// hostile chunk can't balloon.
pub(crate) fn inflate(input: &[u8], zlib: bool, max: usize) -> Result<Vec<u8>, String> {
    use flate2::{Decompress, FlushDecompress, Status};
    let mut out = vec![0u8; max + 1];
    let mut d = Decompress::new(zlib);
    loop {
        let (i, o) = (d.total_in() as usize, d.total_out() as usize);
        let status = d
            .decompress(&input[i..], &mut out[o..], FlushDecompress::Finish)
            .map_err(|e| format!("the compressed data is damaged ({e})"))?;
        let produced = d.total_out() as usize;
        if produced > max {
            return Err(format!("the compressed data expands past its {max}-byte size"));
        }
        if status == Status::StreamEnd {
            out.truncate(produced);
            return Ok(out);
        }
        if d.total_in() as usize == i && produced == o {
            return Err("the compressed data ends early".into());
        }
    }
}

/// bzip2 into exactly `expected` bytes.
pub(crate) fn bunzip2(input: &[u8], expected: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(expected);
    bzip2::read::BzDecoder::new(input)
        .take(expected as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("the bzip2 data is damaged ({e})"))?;
    exact(out, expected)
}

/// XZ (LZMA2) into exactly `expected` bytes.
pub(crate) fn unxz(input: &[u8], expected: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(expected);
    lzma_rust2::XzReader::new(input, false)
        .take(expected as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("the LZMA data is damaged ({e})"))?;
    exact(out, expected)
}

/// Zstandard into exactly `expected` bytes.
pub(crate) fn unzstd(input: &[u8], expected: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(expected);
    let dec = ruzstd::decoding::StreamingDecoder::new(input).map_err(|e| format!("the zstd data is damaged ({e})"))?;
    dec.take(expected as u64 + 1).read_to_end(&mut out).map_err(|e| format!("the zstd data is damaged ({e})"))?;
    // QCOW2 clusters may hold less than a whole cluster at the very end.
    if out.len() > expected {
        return Err("the zstd data expands past its size".into());
    }
    out.resize(expected, 0);
    Ok(out)
}

fn exact(out: Vec<u8>, expected: usize) -> Result<Vec<u8>, String> {
    if out.len() != expected {
        return Err(format!("the chunk decodes to {} bytes, not {expected}", out.len()));
    }
    Ok(out)
}

/// Apple Data Compression (DMG `UDCO`) into exactly `expected` bytes.
pub(crate) fn unadc(input: &[u8], expected: usize) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::with_capacity(expected);
    let mut i = 0usize;
    let room = |have: usize, add: usize| {
        if have + add > expected { Err("the ADC data expands past its size".to_string()) } else { Ok(()) }
    };
    while i < input.len() {
        let tag = input[i];
        i += 1;
        let (len, dist) = if tag & 0x80 != 0 {
            let len = usize::from(tag & 0x7F) + 1;
            let lit = input.get(i..i + len).ok_or("the ADC data ends inside a literal")?;
            room(out.len(), len)?;
            out.extend_from_slice(lit);
            i += len;
            continue;
        } else if tag & 0x40 != 0 {
            let o = input.get(i..i + 2).ok_or("the ADC data ends inside a match")?;
            i += 2;
            (usize::from(tag & 0x3F) + 4, usize::from(u16::from_be_bytes([o[0], o[1]])) + 1)
        } else {
            let lo = *input.get(i).ok_or("the ADC data ends inside a match")?;
            i += 1;
            (usize::from((tag & 0x3C) >> 2) + 3, ((usize::from(tag & 0x03) << 8) | usize::from(lo)) + 1)
        };
        if dist > out.len() {
            return Err("an ADC match points before the start of the chunk".into());
        }
        room(out.len(), len)?;
        for _ in 0..len {
            let v = out[out.len() - dist];
            out.push(v);
        }
    }
    exact(out, expected)
}

/// LZFSE (DMG `ULFO`) into exactly `expected` bytes. The block headers are
/// checked first, so the decoder can't grow its output past the chunk.
pub(crate) fn unlzfse(input: &[u8], expected: usize) -> Result<Vec<u8>, String> {
    lzfse_framing(input, expected)?;
    let mut out = Vec::new();
    out.try_reserve_exact(expected).map_err(|_| "not enough memory for an LZFSE chunk".to_string())?;
    lzfse_rust::LzfseDecoder::default()
        .decode_bytes(input, &mut out)
        .map_err(|e| format!("the LZFSE data is damaged ({e:?})"))?;
    exact(out, expected)
}

fn lzfse_framing(input: &[u8], expected: usize) -> Result<(), String> {
    const V1_HEADER: usize = 50;
    const V1_WEIGHTS: usize = 722;
    let mut c = 0usize;
    let mut declared = 0usize;
    loop {
        let magic = input.get(c..c + 4).ok_or("the LZFSE data ends without its end marker")?;
        c += 4;
        if magic == b"bvx$" {
            return if declared == expected {
                Ok(())
            } else {
                Err(format!("the LZFSE blocks hold {declared} bytes, not {expected}"))
            };
        }
        let raw = le32(input, c) as usize;
        if input.len() < c + 4 {
            return Err("the LZFSE data ends inside a block header".into());
        }
        declared = declared.checked_add(raw).filter(|&d| d <= expected).ok_or("the LZFSE blocks are too big")?;
        let end = match magic {
            b"bvx1" => {
                let payload = le32(input, c + 4) as usize;
                c.checked_add(V1_HEADER - 4 + V1_WEIGHTS).and_then(|e| e.checked_add(payload))
            }
            b"bvx-" => c.checked_add(4 + raw),
            b"bvxn" => c.checked_add(8).and_then(|e| e.checked_add(le32(input, c + 4) as usize)),
            b"bvx2" => {
                let w0 = le64(input, c + 4);
                let w1 = le64(input, c + 12);
                let header = (le64(input, c + 20) as u32) as usize;
                if header < 32 || input.len() < c + 28 {
                    return Err("an LZFSE block header is damaged".into());
                }
                let payload = (((w0 >> 20) & 0xF_FFFF) + ((w1 >> 40) & 0xF_FFFF)) as usize;
                c.checked_add(header - 4).and_then(|e| e.checked_add(payload))
            }
            _ => return Err("the LZFSE data has an unknown block type".into()),
        };
        c = end.filter(|&e| e <= input.len()).ok_or("the LZFSE data ends inside a block")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums() {
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn adc_literals_and_matches() {
        // "abc" literal, then a short match of 3 at distance 3 → "abcabc".
        let input = [0x82, b'a', b'b', b'c', 0x00, 0x02];
        assert_eq!(unadc(&input, 6).unwrap_or_default(), b"abcabc");
        assert!(unadc(&input, 5).is_err());
        assert!(unadc(&[0x00, 0x05], 3).is_err());
    }

    #[test]
    fn inflate_is_bounded() {
        use std::io::Write;
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(&[7u8; 10_000]).unwrap_or_default();
        let z = e.finish().unwrap_or_default();
        assert_eq!(inflate(&z, true, 10_000).map(|v| v.len()), Ok(10_000));
        assert!(inflate(&z, true, 9_999).is_err());
        assert!(inflate(&z[..z.len() / 2], true, 10_000).is_err());
    }
}
