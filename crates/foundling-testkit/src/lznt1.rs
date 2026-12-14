//! An LZNT1 compressor, written from the format description and sharing
//! no code with `foundling-core`'s decoder, so the two check each other.
//! `ntfscat` reading the images it's used in is the final judge (see
//! `tests/ntfs_tools.rs`).
//!
//! The data is cut into 4 KiB chunks. Each is stored compressed or, when
//! that wouldn't fit in less than 4 KiB, as a full 4 KiB as is, behind a 2-byte header: stored
//! length minus one in the low 12 bits, `0b011` in bits 12–14, and the top
//! bit set for compressed. Compressed chunks are groups of a flag byte and
//! eight items: a literal byte (bit 0) or a back-reference (bit 1), whose
//! 16 bits split between distance and length by how far into the chunk the
//! output is.

const CHUNK: usize = 4096;

/// Compress up to one compression unit of data.
pub fn compress(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in data.chunks(CHUNK) {
        let packed = compress_chunk(chunk);
        if packed.len() < CHUNK {
            out.extend((((packed.len() - 1) as u16) | 0xB000).to_le_bytes());
            out.extend(packed);
        } else {
            // A chunk stored as is is always a full 4 KiB (ntfs-3g insists),
            // so a short last one is padded with zeros.
            out.extend((((CHUNK - 1) as u16) | 0x3000).to_le_bytes());
            let at = out.len();
            out.extend(chunk);
            out.resize(at + CHUNK, 0);
        }
    }
    out
}

/// Bits of a back-reference token that hold the length, `pos` bytes into
/// the chunk.
fn length_bits(pos: usize) -> u32 {
    // 12 bits of length (4 of distance) for the first 16 bytes, then one
    // bit moves to the distance each time the position doubles.
    let mut bits = 12;
    let mut reach = 16;
    while pos > reach {
        bits -= 1;
        reach *= 2;
    }
    bits
}

/// Greedy matching with a small hash chain: good enough to make
/// compressible data shrink, simple enough to trust.
fn compress_chunk(c: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut heads: std::collections::HashMap<[u8; 3], Vec<usize>> = std::collections::HashMap::new();
    let mut pos = 0;
    while pos < c.len() {
        let flag_at = out.len();
        out.push(0u8);
        for bit in 0..8 {
            if pos >= c.len() {
                break;
            }
            let mut best = (0usize, 0usize);
            if pos > 0 && pos + 3 <= c.len() {
                let lb = length_bits(pos);
                let max_dist = 1usize << (16 - lb);
                let max_len = ((1usize << lb) - 1 + 3).min(c.len() - pos);
                if let Some(cands) = heads.get(&[c[pos], c[pos + 1], c[pos + 2]]) {
                    for &s in cands.iter().rev().take(64) {
                        let dist = pos - s;
                        if dist > max_dist {
                            break;
                        }
                        let mut n = 0;
                        while n < max_len && c[s + n] == c[pos + n] {
                            n += 1;
                        }
                        if n > best.0 {
                            best = (n, dist);
                        }
                    }
                }
            }
            let step = if best.0 >= 3 {
                let lb = length_bits(pos);
                let token = (((best.1 - 1) << lb) | (best.0 - 3)) as u16;
                out[flag_at] |= 1 << bit;
                out.extend(token.to_le_bytes());
                best.0
            } else {
                out.push(c[pos]);
                1
            };
            for p in pos..pos + step {
                if p + 3 <= c.len() {
                    heads.entry([c[p], c[p + 1], c[p + 2]]).or_default().push(p);
                }
            }
            pos += step;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_bits_follow_the_position() {
        assert_eq!(length_bits(1), 12);
        assert_eq!(length_bits(16), 12);
        assert_eq!(length_bits(17), 11);
        assert_eq!(length_bits(32), 11);
        assert_eq!(length_bits(33), 10);
        assert_eq!(length_bits(4095), 4);
    }

    #[test]
    fn repetitive_data_shrinks_and_noise_is_stored() {
        let text = "hello world ".repeat(1000);
        assert!(compress(text.as_bytes()).len() < 1000);
        let noise = crate::pattern::bytes(1, 8192);
        assert_eq!(compress(&noise).len(), 8192 + 4);
    }
}
