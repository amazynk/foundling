//! Which formats to ask at a block, by its first byte.
//!
//! Asking every format's [`Format::matches`] at every 512-byte block costs
//! more with each format added. Nearly every format starts with a fixed
//! magic, so it lists its possible first bytes ([`Format::first_bytes`]),
//! and a table maps each byte value to the formats that could start with
//! it. Formats without a fixed first byte (text, e-mail) are in every list.
//! A block then costs one table lookup and a handful of `matches` calls
//! however many formats there are.
//!
//! Each list keeps the order of the format set it was built from, so the
//! first format that matches still wins exactly as before.

use crate::Format;

/// Formats grouped by the first byte they can start with.
#[derive(Debug)]
pub struct Dispatch<'f> {
    lists: Vec<Vec<&'f dyn Format>>,
    /// Formats whose signature isn't at the block start
    /// ([`Format::sig_at`]): asked at every block.
    late: Vec<&'f dyn Format>,
}

impl<'f> Dispatch<'f> {
    pub fn new(formats: &[&'f dyn Format]) -> Self {
        let mut lists: Vec<Vec<&'f dyn Format>> = vec![Vec::new(); 256];
        let mut late = Vec::new();
        for &f in formats {
            if f.sig_at() > 0 {
                late.push(f);
                continue;
            }
            match f.first_bytes() {
                Some(bytes) => {
                    let mut seen = [false; 256];
                    for &b in bytes {
                        if !std::mem::replace(&mut seen[usize::from(b)], true) {
                            lists[usize::from(b)].push(f);
                        }
                    }
                }
                None => lists.iter_mut().for_each(|l| l.push(f)),
            }
        }
        Self { lists, late }
    }

    /// The formats whose signature lies further into the block
    /// ([`Format::sig_at`]), in the order they were given.
    pub fn late(&self) -> &[&'f dyn Format] {
        &self.late
    }

    /// The formats that could match a block starting with `first`, in the
    /// order they were given.
    pub fn candidates(&self, first: u8) -> &[&'f dyn Format] {
        &self.lists[usize::from(first)]
    }

    /// The first format whose header test matches `head`.
    pub fn find(&self, head: &[u8; 32]) -> Option<&'f dyn Format> {
        self.candidates(head[0]).iter().copied().find(|f| f.matches(head))
    }

    /// Block-aligned offsets within `[pos .. pos + buf.len())` where at least
    /// one format's header test passes (plus boundary blocks needing cross-chunk
    /// reads). Scans stripes in parallel when `threads > 1` on large chunks.
    pub fn scan_chunk_candidates(&self, buf: &[u8], pos: u64, total: u64, block: u64, threads: usize) -> Vec<u64> {
        if block == 0 || buf.is_empty() {
            return Vec::new();
        }
        let Ok(block_us) = usize::try_from(block) else {
            return Vec::new();
        };
        let num_blocks = buf.len().div_ceil(block_us);
        if threads <= 1 || num_blocks < 2048 {
            return self.scan_block_range(buf, pos, total, block_us, 0..num_blocks);
        }
        let n_threads = threads.min(num_blocks / 512).max(1);
        let per = num_blocks.div_ceil(n_threads);
        let results: Vec<Vec<u64>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(n_threads);
            let mut start_b = 0usize;
            while start_b < num_blocks {
                let end_b = (start_b + per).min(num_blocks);
                handles.push(s.spawn(move || self.scan_block_range(buf, pos, total, block_us, start_b..end_b)));
                start_b = end_b;
            }
            handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });
        let cap: usize = results.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(cap);
        for v in results {
            out.extend(v);
        }
        out
    }

    fn scan_block_range(
        &self,
        buf: &[u8],
        pos: u64,
        total: u64,
        block_us: usize,
        blocks: std::ops::Range<usize>,
    ) -> Vec<u64> {
        let mut hits = Vec::new();
        for k in blocks {
            let Some(i) = k.checked_mul(block_us) else {
                break;
            };
            let Some(at) = pos.checked_add(i as u64) else {
                break;
            };
            let mut matched = false;

            if let Some(h32) = i.checked_add(32).and_then(|e| buf.get(i..e)) {
                if h32[..8] != [0u8; 8] {
                    let arr: &[u8; 32] = match h32.try_into() {
                        Ok(a) => a,
                        Err(_) => unreachable!(),
                    };
                    if self.candidates(arr[0]).iter().any(|f| f.matches(arr)) {
                        matched = true;
                    }
                }
            } else {
                // Near chunk end: let main loop build the boundary `head`.
                matched = true;
            }

            if !matched {
                for &f in &self.late {
                    let s = f.sig_at() as usize;
                    if let Some(lh) = i.checked_add(s).and_then(|lo| lo.checked_add(32).and_then(|hi| buf.get(lo..hi)))
                    {
                        let arr: &[u8; 32] = match lh.try_into() {
                            Ok(a) => a,
                            Err(_) => unreachable!(),
                        };
                        if f.matches(arr) {
                            matched = true;
                            break;
                        }
                    } else if at.checked_add(s as u64).is_some_and(|e| e <= total) {
                        matched = true;
                        break;
                    }
                }
            }

            if matched {
                hits.push(at);
            }
        }
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_zero_and_huge_block_return_empty_without_panic() {
        let d = Dispatch::new(&[]);
        assert!(d.scan_chunk_candidates(&[0u8; 64], 0, 64, 0, 4).is_empty());
        assert!(d.scan_chunk_candidates(&[], 0, 0, 512, 1).is_empty());
        assert!(d.scan_chunk_candidates(&[0u8; 64], u64::MAX - 10, u64::MAX, 512, 1).is_empty());
    }
}
