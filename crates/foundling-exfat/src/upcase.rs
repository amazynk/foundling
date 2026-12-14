//! The up-case table and the name hash that depends on it.

/// A full UTF-16 code-unit uppercase mapping.
#[derive(Clone)]
pub struct Upcase {
    table: Box<[u16]>,
}

impl std::fmt::Debug for Upcase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Upcase { .. }")
    }
}

impl Upcase {
    /// Decode an on-disk up-case table, compressed or not.
    ///
    /// In the compressed form, `0xFFFF, n` means "the next `n` characters
    /// map to themselves". Characters the table doesn't reach map to
    /// themselves.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut table: Vec<u16> = (0..=u16::MAX).collect();
        let mut pos = 0usize;
        let mut units = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]]));
        while let Some(v) = units.next() {
            if pos >= table.len() {
                break;
            }
            if v == 0xFFFF {
                let Some(run) = units.next() else { break };
                pos += usize::from(run);
            } else {
                table[pos] = v;
                pos += 1;
            }
        }
        Self { table: table.into_boxed_slice() }
    }

    /// Simple Unicode uppercasing. Used when the volume's own table is unreadable.
    pub fn fallback() -> Self {
        let table: Vec<u16> = (0..=u16::MAX).map(simple_upper).collect();
        Self { table: table.into_boxed_slice() }
    }

    pub fn up(&self, c: u16) -> u16 {
        self.table[usize::from(c)]
    }
}

fn simple_upper(c: u16) -> u16 {
    let Some(ch) = char::from_u32(u32::from(c)) else {
        return c; // lone surrogate
    };
    let mut up = ch.to_uppercase();
    match (up.next(), up.next()) {
        (Some(u), None) => u16::try_from(u32::from(u)).unwrap_or(c),
        _ => c,
    }
}

/// The 32-bit checksum stored in the up-case table's directory entry.
pub fn table_checksum(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |sum, &b| sum.rotate_right(1).wrapping_add(u32::from(b)))
}

/// The 16-bit NameHash stored in a Stream Extension entry.
pub fn name_hash(upcase: &Upcase, name: &[u16]) -> u16 {
    let mut hash = 0u16;
    for &c in name {
        let [lo, hi] = upcase.up(c).to_le_bytes();
        hash = hash.rotate_right(1).wrapping_add(u16::from(lo));
        hash = hash.rotate_right(1).wrapping_add(u16::from(hi));
    }
    hash
}

/// Encode the fallback mapping as a compressed table, for formatting.
///
/// Identity runs of three or more are compressed, and the identity tail is
/// left off, so a raw `0xFFFF` mapping is never written.
pub fn compressed_default_table() -> Vec<u8> {
    let map: Vec<u16> = (0..=u16::MAX).map(simple_upper).collect();
    let last_mapped = map.iter().enumerate().rev().find(|&(i, &m)| usize::from(m) != i).map_or(0, |(i, _)| i + 1);

    let mut out: Vec<u16> = Vec::new();
    let mut i = 0usize;
    while i < last_mapped {
        let mut run = 0usize;
        while i + run < last_mapped && usize::from(map[i + run]) == i + run && run < 0xFFFE {
            run += 1;
        }
        if run >= 3 {
            out.push(0xFFFF);
            out.push(run as u16);
            i += run;
        } else {
            for k in 0..run.max(1) {
                out.push(map[i + k]);
            }
            i += run.max(1);
        }
    }
    out.iter().flat_map(|u| u.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_round_trip() {
        let bytes = compressed_default_table();
        let t = Upcase::from_bytes(&bytes);
        let f = Upcase::fallback();
        for c in 0..=u16::MAX {
            assert_eq!(t.up(c), f.up(c), "mismatch at {c:#x}");
        }
        assert_eq!(t.up(u16::from(b'a')), u16::from(b'A'));
        assert!(bytes.len() < 8192, "table should compress well, got {}", bytes.len());
    }

    #[test]
    fn hash_is_case_insensitive() {
        let u = Upcase::fallback();
        let a: Vec<u16> = "img_0001.jpg".encode_utf16().collect();
        let b: Vec<u16> = "IMG_0001.JPG".encode_utf16().collect();
        assert_eq!(name_hash(&u, &a), name_hash(&u, &b));
    }
}
