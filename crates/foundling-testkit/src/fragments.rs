//! Disks whose files are stored in several pieces, the way it happens on
//! real media:
//!
//! - A camera writing a burst of photos and a video at the same time to a
//!   FAT32 or exFAT card hands out clusters in turn as each file grows, so
//!   their pieces interleave: `A A B B M M M A A B B M M M A …`
//!   ([`interleave`]).
//! - A drive whose free space is fragmented (NTFS after years of use) puts
//!   a new file in whatever holes there are, in any order, around live
//!   files ([`scatter`]).
//!
//! Everything is laid out on a noisy disk, so nothing but the files' own
//! content tells the pieces apart. The files' extents are returned for
//! checking.

use std::ops::Range;

use crate::pattern;

/// A disk and where each file's pieces went, in file order: (disk offset,
/// length).
#[derive(Debug, Clone)]
pub struct Laid {
    pub disk: Vec<u8>,
    pub pieces: Vec<Vec<(usize, usize)>>,
}

impl Laid {
    /// Where file `i` starts on the disk.
    pub fn start(&self, i: usize) -> usize {
        self.pieces[i][0].0
    }

    /// File offsets where file `i`'s pieces after the first begin.
    pub fn seams(&self, i: usize) -> Vec<usize> {
        let mut at = 0;
        let mut out = Vec::new();
        for (j, &(_, len)) in self.pieces[i].iter().enumerate() {
            if j > 0 {
                out.push(at);
            }
            at += len;
        }
        out
    }
}

/// Interleave `files` cluster by cluster from `at` on a noisy disk of
/// `disk_len` bytes. `turns` lists who writes next and how many clusters:
/// `(file, clusters)`; a file's last turn takes whatever it has left (so
/// `usize::MAX` reads "the rest"). Files with data left after the last turn
/// get it in one more turn each, in order. Every piece starts on a cluster
/// boundary; a file's last cluster is padded with noise, as a card's slack
/// holds whatever was there.
pub fn interleave(
    seed: u64,
    disk_len: usize,
    cluster: usize,
    at: usize,
    files: &[&[u8]],
    turns: &[(usize, usize)],
) -> Laid {
    let mut disk = pattern::bytes(seed, disk_len);
    let mut done = vec![0usize; files.len()];
    let mut pieces: Vec<Vec<(usize, usize)>> = vec![Vec::new(); files.len()];
    let mut pos = at;
    let rest: Vec<(usize, usize)> = (0..files.len()).map(|i| (i, usize::MAX)).collect();
    for &(i, n) in turns.iter().chain(rest.iter()) {
        let left = files[i].len() - done[i];
        if left == 0 {
            continue;
        }
        let len = left.min(n.saturating_mul(cluster));
        disk[pos..pos + len].copy_from_slice(&files[i][done[i]..done[i] + len]);
        pieces[i].push((pos, len));
        done[i] += len;
        pos += len.next_multiple_of(cluster);
    }
    assert!(pos <= disk_len, "the files don't fit");
    Laid { disk, pieces }
}

/// Put `file` on `disk` in pieces: `cuts` are the file offsets where a new
/// piece begins, `places` where each piece goes (one more than `cuts`).
pub fn scatter(disk: &mut [u8], file: &[u8], cuts: &[usize], places: &[usize]) -> Vec<(usize, usize)> {
    assert_eq!(places.len(), cuts.len() + 1);
    let bounds: Vec<usize> = std::iter::once(0).chain(cuts.iter().copied()).chain([file.len()]).collect();
    let mut out = Vec::new();
    for (w, &p) in bounds.windows(2).zip(places) {
        let r: Range<usize> = w[0]..w[1];
        disk[p..p + r.len()].copy_from_slice(&file[r.clone()]);
        out.push((p, r.len()));
    }
    out
}

/// `n - 1` cluster-aligned cut points that split `len` bytes into `n`
/// pieces of roughly equal size.
pub fn even_cuts(len: usize, n: usize, cluster: usize) -> Vec<usize> {
    (1..n).map(|i| (len * i / n) / cluster * cluster).collect()
}

/// The cluster chains [`interleave`] would give files of `clusters[i]`
/// clusters written in `turns` from cluster `first`, for a file-system
/// image (e.g. `fat::Layout::Chain`).
pub fn interleaved_chains(first: u32, clusters: &[u32], turns: &[(usize, u32)]) -> Vec<Vec<u32>> {
    let mut chains: Vec<Vec<u32>> = vec![Vec::new(); clusters.len()];
    let mut next = first;
    let rest: Vec<(usize, u32)> = (0..clusters.len()).map(|i| (i, u32::MAX)).collect();
    for &(i, n) in turns.iter().chain(rest.iter()) {
        let take = (clusters[i] - chains[i].len() as u32).min(n);
        chains[i].extend(next..next + take);
        next += take;
    }
    chains
}
