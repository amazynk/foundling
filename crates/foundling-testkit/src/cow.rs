//! dm-snapshot's persistent exception store (an old-style LVM snapshot's
//! "COW" volume), written from the kernel's `snapshot.rst`: a header in
//! chunk 0 ("SnAp", valid, version 1, chunk size in sectors), then areas
//! of one metadata chunk of (origin chunk, store chunk) pairs, little-endian
//! 64-bit, followed by the data chunks they name. Independent of
//! `foundling-raid`'s reader.

use crate::thin::{put32, put64};

/// The store for a snapshot that holds `old` while its origin now holds
/// `new` (same length): every chunk that differs is kept, in the order
/// `order` gives (chunk indexes; those not differing are skipped, the rest
/// follow in order). `len` is the store's size in bytes.
pub fn store(old: &[u8], new: &[u8], chunk: usize, order: &[usize], len: usize) -> Vec<u8> {
    assert_eq!(old.len(), new.len());
    assert!(chunk >= 512 && chunk.is_power_of_two());
    let mut changed: Vec<usize> = order
        .iter()
        .copied()
        .filter(|&i| i * chunk < old.len() && old[i * chunk..][..chunk] != new[i * chunk..][..chunk])
        .collect();
    for i in 0..old.len() / chunk {
        if !changed.contains(&i) && old[i * chunk..][..chunk] != new[i * chunk..][..chunk] {
            changed.push(i);
        }
    }
    let mut s = vec![0u8; len];
    s[..4].copy_from_slice(b"SnAp");
    put32(&mut s, 4, 1);
    put32(&mut s, 8, 1);
    put32(&mut s, 12, (chunk / 512) as u32);
    let per_area = chunk / 16;
    for (k, &i) in changed.iter().enumerate() {
        let (area, slot) = (k / per_area, k % per_area);
        let meta = 1 + area * (per_area + 1);
        let data = meta + 1 + slot;
        assert!((data + 1) * chunk <= len, "the store is too small");
        put64(&mut s, meta * chunk + slot * 16, i as u64);
        put64(&mut s, meta * chunk + slot * 16 + 8, data as u64);
        s[data * chunk..(data + 1) * chunk].copy_from_slice(&old[i * chunk..(i + 1) * chunk]);
    }
    s
}

/// Where area `area`'s list of changes is, in bytes.
pub fn area_offset(chunk: usize, area: usize) -> usize {
    (1 + area * (chunk / 16 + 1)) * chunk
}
