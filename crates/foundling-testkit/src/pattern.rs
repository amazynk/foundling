//! Deterministic file contents that show where they came from.

/// `len` bytes that are unique to `seed`, so a restored file can be checked
/// exactly and a wrong cluster is obvious.
pub fn bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            // xorshift64*
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8
        })
        .collect()
}

/// A minimal JPEG-looking blob: SOI, some data, then EOI.
pub fn fake_jpeg(seed: u64, len: usize) -> Vec<u8> {
    let mut v = bytes(seed, len.max(4));
    v[0] = 0xFF;
    v[1] = 0xD8;
    let n = v.len();
    v[n - 2] = 0xFF;
    v[n - 1] = 0xD9;
    v
}
