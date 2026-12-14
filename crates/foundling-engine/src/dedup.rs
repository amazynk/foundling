//! Content-based deduplication during recovery using streaming SHA-256.
//!
//! When filesystem scanning and free-space carving run together (or when a
//! drive holds identical copies of a photo), several entries can point to the
//! exact same bytes. [`deduplicate`] hashes each entry's readable bytes and
//! keeps the single best representative for every distinct content digest.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::ops::ControlFlow;

use foundling_block::BlockSource;
use foundling_core::{Entry, EntryId, Listing, Origin, Recoverability, restore_to};

/// Result of deduplicating a list of candidate entry IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DedupResult {
    /// Entry IDs to recover, in their original relative order.
    pub kept: Vec<EntryId>,
    /// `(skipped_id, kept_canonical_id)` for each duplicate dropped.
    pub skipped: Vec<(EntryId, EntryId)>,
}

/// Remove entries whose readable byte contents are identical to a higher-priority
/// entry already in `ids`.
pub fn deduplicate(source: &dyn BlockSource, listing: &Listing, ids: &[EntryId]) -> DedupResult {
    deduplicate_until(source, listing, ids, &mut || ControlFlow::Continue(()))
}

/// Like [`deduplicate`], stopping cleanly when `check_cancel` returns `Break(())`.
///
/// Safety & performance invariants:
/// - Directories, [`Recoverability::NameOnly`] entries, zero-byte files, entries
///   that fail to restore cleanly, and entries with any unreadable spans
///   (`!report.unreadable.is_empty()`) are never collapsed into another file
///   and always stay in [`DedupResult::kept`].
/// - Unique input IDs are preserved in order; only entries whose claimed size
///   collides with at least one other candidate are read and SHA-256 hashed.
/// - Within a duplicate group `(bytes_written, sha256)`, the canonical winner
///   prefers:
///   1. Higher [`Recoverability`] (`Full` > `Partial` with higher `%` > `Damaged`).
///   2. Filesystem metadata origin over carved (`Live`/`Deleted`/`Orphaned` > `Carved` > `Synthetic`).
///   3. Shallower path depth, then lexicographically smaller joined path, then smaller [`EntryId`].
pub fn deduplicate_until(
    source: &dyn BlockSource,
    listing: &Listing,
    ids: &[EntryId],
    check_cancel: &mut dyn FnMut() -> ControlFlow<()>,
) -> DedupResult {
    let mut seen_ids: HashSet<EntryId> = HashSet::with_capacity(ids.len());
    let mut unique_ids: Vec<EntryId> = Vec::with_capacity(ids.len());
    for &id in ids {
        if seen_ids.insert(id) {
            unique_ids.push(id);
        }
    }

    let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
    for (idx, &id) in unique_ids.iter().enumerate() {
        let Some(entry) = listing.get(id) else {
            continue;
        };
        if entry.is_dir() || entry.recoverability == Recoverability::NameOnly || entry.size == 0 {
            continue;
        }
        by_size.entry(entry.size).or_default().push(idx);
    }

    let mut best_by_hash: HashMap<(u64, [u8; 32]), (Rank, EntryId)> = HashMap::new();
    let mut winners: Vec<Option<(u64, [u8; 32])>> = vec![None; unique_ids.len()];

    'outer: for group in by_size.into_values() {
        if group.len() < 2 {
            continue;
        }
        for idx in group {
            if check_cancel().is_break() {
                break 'outer;
            }
            let id = unique_ids[idx];
            let Some(entry) = listing.get(id) else { continue };
            let mut hasher = Sha256::new();
            let Ok(report) = restore_to(source, entry, &mut hasher) else {
                continue;
            };
            if report.bytes_written == 0 || !report.unreadable.is_empty() {
                // Never deduplicate zero-length outputs or entries whose
                // zero-filled unreadable gaps could collide with another file.
                continue;
            }
            let key = (report.bytes_written, hasher.finalize());
            let rank = rank_entry(listing, id, entry);
            match best_by_hash.get_mut(&key) {
                Some(best) if rank < best.0 => *best = (rank, id),
                None => {
                    best_by_hash.insert(key, (rank, id));
                }
                Some(_) => {}
            }
            winners[idx] = Some(key);
        }
    }

    let mut kept = Vec::with_capacity(unique_ids.len());
    let mut skipped = Vec::new();
    for (id, key) in unique_ids.into_iter().zip(winners) {
        match key.and_then(|k| best_by_hash.get(&k).map(|(_, winner)| *winner)) {
            Some(winner) if winner != id => skipped.push((id, winner)),
            _ => kept.push(id),
        }
    }

    DedupResult { kept, skipped }
}

/// Deterministic comparison key: smaller is higher priority to keep.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    rec_tier: u8,
    neg_pct: u8,
    origin_tier: u8,
    depth: usize,
    path: String,
    id: u32,
}

fn rank_entry(listing: &Listing, id: EntryId, entry: &Entry) -> Rank {
    let (rec_tier, neg_pct) = match entry.recoverability {
        Recoverability::Full => (0, 0),
        Recoverability::Unverified => (1, 0),
        Recoverability::Partial { intact_percent } => (2, 100u8.saturating_sub(intact_percent)),
        Recoverability::Damaged => (3, 100),
        Recoverability::NameOnly => (4, 100),
    };
    let origin_tier = match entry.origin {
        Origin::Live => 0,
        Origin::Deleted => 1,
        Origin::Orphaned => 2,
        Origin::Carved => 3,
        Origin::Synthetic => 4,
    };
    let components = listing.path(id);
    Rank { rec_tier, neg_pct, origin_tier, depth: components.len(), path: components.join("/"), id: id.0 }
}

/// Streaming FIPS 180-4 SHA-256 hasher implementing [`std::io::Write`].
#[derive(Debug, Clone)]
pub struct Sha256 {
    state: [u32; 8],
    len_bits: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    const INIT: [u32; 8] =
        [0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19];

    #[rustfmt::skip]
    const K: [u32; 64] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
        0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
        0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
        0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7, 0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
        0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
        0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
        0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
        0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
    ];

    pub fn new() -> Self {
        Self { state: Self::INIT, len_bits: 0, buf: [0u8; 64], buf_len: 0 }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.len_bits = self.len_bits.wrapping_add((data.len() as u64).wrapping_mul(8));
        if self.buf_len > 0 {
            let take = data.len().min(64 - self.buf_len);
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let (head, tail) = data.split_at(64);
            let mut block = [0u8; 64];
            block.copy_from_slice(head);
            self.compress(&block);
            data = tail;
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.len_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 32];
        for (i, &w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, &chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k, &wi) in Self::K.iter().zip(&w) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(k).wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        let vals = [a, b, c, d, e, f, g, h];
        for (s, v) in self.state.iter_mut().zip(vals) {
            *s = s.wrapping_add(v);
        }
    }
}

impl Write for Sha256 {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use foundling_block::{BlockSource, MemSource, ReadError};
    use foundling_core::{EntryKind, Extent, NewEntry};

    use super::*;

    fn hex(bytes: [u8; 32]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn nist_sha256_vectors() {
        let s = Sha256::new();
        assert_eq!(hex(s.finalize()), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");

        let mut s = Sha256::new();
        s.update(b"abc");
        assert_eq!(hex(s.finalize()), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");

        let mut s = Sha256::new();
        let chunk = [b'a'; 1000];
        for _ in 0..1000 {
            s.update(&chunk);
        }
        assert_eq!(hex(s.finalize()), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    fn push_file(
        listing: &mut Listing,
        name: &str,
        origin: Origin,
        rec: Recoverability,
        offset: u64,
        len: u64,
    ) -> EntryId {
        listing.push(NewEntry {
            parent: None,
            name: name.to_string(),
            kind: EntryKind::File,
            origin,
            size: len,
            extents: vec![Extent { offset, len }],
            created: None,
            modified: None,
            accessed: None,
            recoverability: rec,
            evidence: Vec::new(),
            record_offset: None,
        })
    }

    #[derive(Debug)]
    struct PartialFailSource {
        data: Vec<u8>,
        fail_at: u64,
    }

    impl BlockSource for PartialFailSource {
        fn len(&self) -> u64 {
            self.data.len() as u64
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
            let end = offset.saturating_add(buf.len() as u64);
            if offset <= self.fail_at && self.fail_at < end {
                return Err(ReadError::BadSector { offset: self.fail_at });
            }
            let start = offset as usize;
            buf.copy_from_slice(&self.data[start..start + buf.len()]);
            Ok(())
        }

        fn describe(&self) -> String {
            "partial-fail".to_string()
        }
    }

    #[test]
    fn deduplicate_prefers_filesystem_full_entry_over_carved_copy() {
        let mut disk = vec![0u8; 16_384];
        disk[0..1024].fill(0x41);
        disk[2048..3072].fill(0x41);
        disk[4096..5120].fill(0x42);
        let src = Arc::new(MemSource::new(disk));

        let mut listing = Listing::default();
        let carved = push_file(&mut listing, "carved.jpg", Origin::Carved, Recoverability::Full, 2048, 1024);
        let deleted = push_file(&mut listing, "vacation.jpg", Origin::Deleted, Recoverability::Full, 0, 1024);
        let other = push_file(&mut listing, "other.jpg", Origin::Deleted, Recoverability::Full, 4096, 1024);

        let res = deduplicate(&*src, &listing, &[carved, deleted, other]);
        assert_eq!(res.kept, vec![deleted, other]);
        assert_eq!(res.skipped, vec![(carved, deleted)]);
    }

    #[test]
    fn deduplicate_keeps_entries_with_unreadable_gaps_and_name_only() {
        let mut data = vec![0u8; 8192];
        data[4096..8192].fill(0xAA);
        let src = PartialFailSource { data, fail_at: 512 };
        let mut listing = Listing::default();
        let zero = push_file(&mut listing, "zero.bin", Origin::Deleted, Recoverability::Full, 2048, 2048);
        let broken = push_file(&mut listing, "broken.bin", Origin::Deleted, Recoverability::Full, 0, 2048);
        let name_only = push_file(&mut listing, "name_only.bin", Origin::Deleted, Recoverability::NameOnly, 4096, 2048);

        let res = deduplicate(&src, &listing, &[zero, broken, name_only]);
        assert_eq!(res.kept, vec![zero, broken, name_only]);
        assert!(res.skipped.is_empty());
    }

    #[derive(Debug)]
    struct CountingSource {
        inner: MemSource,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl BlockSource for CountingSource {
        fn len(&self) -> u64 {
            self.inner.len()
        }
        fn sector_size(&self) -> u32 {
            self.inner.sector_size()
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), foundling_block::ReadError> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.read_at(offset, buf)
        }
        fn describe(&self) -> String {
            "counting".to_string()
        }
    }

    #[test]
    fn dedup_skips_zero_bytes_dedups_ids_and_only_hashes_size_collisions() {
        let mut disk = vec![0u8; 8192];
        disk[0..1024].fill(0x11);
        disk[1024..3072].fill(0x22);
        let src = CountingSource { inner: MemSource::new(disk), reads: std::sync::atomic::AtomicUsize::new(0) };
        let mut listing = Listing::default();
        let e0a = push_file(&mut listing, "empty1.txt", Origin::Deleted, Recoverability::Full, 0, 0);
        let e0b = push_file(&mut listing, "empty2.txt", Origin::Deleted, Recoverability::Full, 0, 0);
        let u1 = push_file(&mut listing, "u1.bin", Origin::Deleted, Recoverability::Full, 0, 1024);
        let u2 = push_file(&mut listing, "u2.bin", Origin::Deleted, Recoverability::Full, 1024, 2048);

        let res = deduplicate(&src, &listing, &[e0a, e0b, u1, u1, u2]);
        assert_eq!(res.kept, vec![e0a, e0b, u1, u2]);
        assert!(res.skipped.is_empty());
        assert_eq!(src.reads.load(std::sync::atomic::Ordering::SeqCst), 0);

        let d1 = push_file(&mut listing, "d1.bin", Origin::Deleted, Recoverability::Full, 0, 1024);
        let res_cancel = deduplicate_until(&src, &listing, &[u1, d1], &mut || ControlFlow::Break(()));
        assert_eq!(res_cancel.kept, vec![u1, d1]);
        assert!(res_cancel.skipped.is_empty());
    }
}
