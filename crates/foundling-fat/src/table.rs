//! The File Allocation Table: one entry per cluster, 12, 16 or 28 bits wide.
//!
//! Entry 0 holds the media byte and entry 1 the end-of-chain mark; from
//! cluster 2 on, 0 means free, the bad mark means a bad cluster, values at
//! or above the end-of-chain mark end a chain, and anything else is the next
//! cluster of the file.

use std::collections::HashSet;

use crate::boot::FatType;

/// A decoded FAT. Values are normalised to plain numbers (FAT32's reserved
/// top four bits are masked off).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fat {
    ty: FatType,
    entries: Vec<u32>,
}

/// A chain of clusters and whether it ended properly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    pub clusters: Vec<u32>,
    /// `true` if the chain ended with an end-of-chain mark. `false` if it
    /// ran into a free, bad or out-of-range entry, or looped back on itself.
    pub complete: bool,
}

impl Fat {
    /// Decode the first `count` entries of a raw FAT.
    pub fn decode(raw: &[u8], ty: FatType, count: usize) -> Self {
        let mut entries = Vec::with_capacity(count);
        for n in 0..count {
            let v = match ty {
                FatType::Fat12 => {
                    let o = n * 3 / 2;
                    let (Some(&a), Some(&b)) = (raw.get(o), raw.get(o + 1)) else { break };
                    let pair = u16::from_le_bytes([a, b]);
                    u32::from(if n % 2 == 0 { pair & 0x0FFF } else { pair >> 4 })
                }
                FatType::Fat16 => match raw.get(n * 2..n * 2 + 2) {
                    Some(b) => u32::from(u16::from_le_bytes([b[0], b[1]])),
                    None => break,
                },
                FatType::Fat32 => match raw.get(n * 4..n * 4 + 4) {
                    Some(b) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) & 0x0FFF_FFFF,
                    None => break,
                },
            };
            entries.push(v);
        }
        Self { ty, entries }
    }

    pub fn fat_type(&self) -> FatType {
        self.ty
    }

    /// The raw value for cluster `c`.
    pub fn get(&self, c: u32) -> Option<u32> {
        self.entries.get(c as usize).copied()
    }

    /// Whether cluster `c` is in use (anything but 0, including bad clusters).
    pub fn is_allocated(&self, c: u32) -> Option<bool> {
        self.get(c).map(|v| v != 0)
    }

    pub fn is_eoc(&self, v: u32) -> bool {
        v >= self.ty.eoc_min()
    }

    /// Follow a chain from `first`. Cycles, free entries and numbers outside
    /// `2..=last` stop it, marked incomplete.
    pub fn chain(&self, first: u32, last: u32) -> Chain {
        let mut clusters = Vec::new();
        let mut seen = HashSet::new();
        let mut c = first;
        loop {
            if c < 2 || c > last || !seen.insert(c) {
                return Chain { clusters, complete: false };
            }
            clusters.push(c);
            match self.get(c) {
                Some(n) if self.is_eoc(n) => return Chain { clusters, complete: true },
                Some(n) if n >= 2 && n < self.ty.bad() => c = n,
                _ => return Chain { clusters, complete: false },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_fat12_packing() {
        // Entries: FF8, FFF, 003, FFF, 000
        let raw = [0xF8, 0xFF, 0xFF, 0x03, 0xF0, 0xFF, 0x00, 0x00];
        let f = Fat::decode(&raw, FatType::Fat12, 5);
        assert_eq!(f.entries, vec![0xFF8, 0xFFF, 0x003, 0xFFF, 0x000]);
        assert_eq!(f.chain(2, 4), Chain { clusters: vec![2, 3], complete: true });
        assert_eq!(f.is_allocated(4), Some(false));
    }

    #[test]
    fn masks_fat32_reserved_bits() {
        let raw: Vec<u8> =
            [0x0FFF_FFF8u32, 0xFFFF_FFFF, 0xF000_0003, 0x0FFF_FFFF].iter().flat_map(|v| v.to_le_bytes()).collect();
        let f = Fat::decode(&raw, FatType::Fat32, 4);
        assert_eq!(f.chain(2, 3), Chain { clusters: vec![2, 3], complete: true });
    }

    #[test]
    fn cycles_and_garbage_stop_chains() {
        let raw: Vec<u8> = [0xFFF8u16, 0xFFFF, 3, 4, 2, 0, 0xFFF7, 99].iter().flat_map(|v| v.to_le_bytes()).collect();
        let f = Fat::decode(&raw, FatType::Fat16, 8);
        assert_eq!(f.chain(2, 7), Chain { clusters: vec![2, 3, 4], complete: false });
        assert!(!f.chain(5, 7).complete); // free
        assert!(!f.chain(6, 7).complete); // bad cluster
        assert_eq!(f.chain(7, 7).clusters, vec![7]); // points out of range
        assert!(f.chain(0, 7).clusters.is_empty());
    }

    #[test]
    fn short_raw_is_not_a_panic() {
        let f = Fat::decode(&[0xF8], FatType::Fat12, 100);
        assert_eq!(f.get(0), None);
        assert!(!f.chain(2, 99).complete);
    }
}
