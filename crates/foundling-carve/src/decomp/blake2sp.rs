//! BLAKE2sp, the checksum RAR 5 can record for a file instead of (or as
//! well as) its CRC-32.
//!
//! BLAKE2s as RFC 7693 describes it (the compression function, the
//! parameter block, the final-block and last-node flags), and the
//! BLAKE2sp tree from the BLAKE2 paper ("BLAKE2: simpler, smaller, fast
//! as MD5", section 2.10): eight BLAKE2s leaves (fanout 8, depth 2, inner
//! length 32, node offset = the leaf's number, the last leaf flagged as
//! the last node) take the input's 64-byte blocks in turn, and a root
//! (node depth 1, the last node) hashes their eight digests. Written from
//! those descriptions.

const IV: [u32; 8] = [0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19];

const SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

const BLOCK: usize = 64;
const LEAVES: usize = 8;

/// One BLAKE2s node, hashing to 32 bytes, unkeyed.
#[derive(Debug, Clone)]
struct Node {
    h: [u32; 8],
    /// Bytes compressed so far.
    t: u64,
    buf: [u8; BLOCK],
    n: usize,
    last_node: bool,
}

impl Node {
    /// A node of a BLAKE2sp tree: `offset` among its siblings, at `depth`
    /// (0 for a leaf, 1 for the root).
    fn new(offset: u32, depth: u8, last_node: bool) -> Self {
        let mut h = IV;
        // digest length 32, key length 0, fanout 8, depth 2.
        h[0] ^= 32 | (LEAVES as u32) << 16 | 2 << 24;
        // leaf length 0 (h[1]), node offset (48 bits: h[2] and the low
        // half of h[3]), node depth and inner length 32.
        h[2] ^= offset;
        h[3] ^= u32::from(depth) << 16 | 32 << 24;
        Self { h, t: 0, buf: [0; BLOCK], n: 0, last_node }
    }

    fn compress(&mut self, block: &[u8; BLOCK], last: bool) {
        let mut m = [0u32; 16];
        for (w, c) in m.iter_mut().zip(block.as_chunks::<4>().0) {
            *w = u32::from_le_bytes(*c);
        }
        let mut v = [0u32; 16];
        v[..8].copy_from_slice(&self.h);
        v[8..].copy_from_slice(&IV);
        v[12] ^= self.t as u32;
        v[13] ^= (self.t >> 32) as u32;
        if last {
            v[14] = !v[14];
            if self.last_node {
                v[15] = !v[15];
            }
        }
        for s in &SIGMA {
            g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
            g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
            g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
            g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
            g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
            g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
            g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
            g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
        }
        for i in 0..8 {
            self.h[i] ^= v[i] ^ v[i + 8];
        }
    }

    /// Add `data`. A full block is kept until more comes: the last one
    /// is compressed with the final flag.
    fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.n == BLOCK {
                let block = self.buf;
                self.t = self.t.wrapping_add(BLOCK as u64);
                self.compress(&block, false);
                self.n = 0;
            }
            let k = (BLOCK - self.n).min(data.len());
            self.buf[self.n..self.n + k].copy_from_slice(&data[..k]);
            self.n += k;
            data = &data[k..];
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        self.t = self.t.wrapping_add(self.n as u64);
        self.buf[self.n..].fill(0);
        let block = self.buf;
        self.compress(&block, true);
        let mut out = [0u8; 32];
        for (o, w) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.h) {
            *o = w.to_le_bytes();
        }
        out
    }
}

#[inline]
fn g(v: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, x: u32, y: u32) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(12);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(8);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(7);
}

/// BLAKE2sp, fed in pieces of any size.
#[derive(Debug, Clone)]
pub(crate) struct Blake2sp {
    leaves: Vec<Node>,
    /// Bytes seen, to know which leaf the next one goes to.
    pos: u64,
}

impl Default for Blake2sp {
    fn default() -> Self {
        let leaves = (0..LEAVES).map(|i| Node::new(i as u32, 0, i == LEAVES - 1)).collect();
        Self { leaves, pos: 0 }
    }
}

impl Blake2sp {
    pub(crate) fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let leaf = (self.pos / BLOCK as u64 % LEAVES as u64) as usize;
            let room = BLOCK - (self.pos % BLOCK as u64) as usize;
            let k = room.min(data.len());
            self.leaves[leaf].update(&data[..k]);
            self.pos += k as u64;
            data = &data[k..];
        }
    }

    pub(crate) fn finalize(self) -> [u8; 32] {
        let mut root = Node::new(0, 1, true);
        for leaf in self.leaves {
            root.update(&leaf.finalize());
        }
        root.finalize()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn hash(d: &[u8]) -> String {
        let mut h = Blake2sp::default();
        h.update(d);
        hex(&h.finalize())
    }

    #[test]
    fn known_vectors() {
        // The published BLAKE2sp digests of "" and "abc".
        assert_eq!(hash(b""), "dd0e891776933f43c7d032b08a917e25741f8aa9a12c12e1cac8801500f2ca4f");
        assert_eq!(hash(b"abc"), "70f75b58f1fecab821db43c88ad84edde5a52600616cd22517b7bb14d440a7d5");
        // Block and stripe edges (bytes i % 251), as Python's hashlib
        // BLAKE2s builds the tree (vectors from the rars crate's tests).
        for (n, want) in [
            (1, "a6b9eecc25227ad788c99d3f236debc8da408849e9a5178978727a81457f7239"),
            (64, "52603b6cbfad4966cb044cb267568385cf35f21e6c45cf30aed19832cb51e9f5"),
            (65, "fff24d3cc729d395daf978b0157306cb495797e6c8dca1731d2f6f81b849baae"),
            (512, "8d9e357863298dd8364b7caf4234317f8a49f180d788b7abffb521925f1e1ff1"),
            (513, "8a4bc3330497e681f15daf24fc496044a1c32bf0a837a210399e1ae4af7e92be"),
            (4097, "055d3f5f5440fe6c8dd0dcceb503b93caa03a533b71b1e47b4fdcb5577b8762a"),
        ] {
            let d: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
            assert_eq!(hash(&d), want, "{n} bytes");
            for piece in [1, 63, 64, 65, 511, 513] {
                let mut h = Blake2sp::default();
                for c in d.chunks(piece) {
                    h.update(c);
                }
                assert_eq!(hex(&h.finalize()), want, "{n} bytes in pieces of {piece}");
            }
        }
    }
}
