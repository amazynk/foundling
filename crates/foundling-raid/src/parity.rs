//! Rebuilding one or two lost blocks of a parity stripe: P is the XOR of
//! the data blocks, Q the sum of each data block times 2ⁱ in GF(2⁸)
//! (`i` its place among the data blocks), as Linux's RAID 6 and Btrfs's
//! RAID5/6 both compute them. [`crate::array::MdArray`] numbers its data
//! blocks itself; this is for callers that already have them in order.

use crate::gf;

/// Rebuild data block `want` of a stripe. `data[i]` is data block `i`
/// (`None` when it's lost or unreadable, as `data[want]` always is);
/// `p` and `q` are the parity blocks when they could be read. Every block
/// present must be as long as `out`. Returns `false` when too much is
/// lost: one data block needs P or Q, two need both.
pub fn rebuild(data: &[Option<&[u8]>], p: Option<&[u8]>, q: Option<&[u8]>, want: usize, out: &mut [u8]) -> bool {
    let len = out.len();
    if want >= data.len() || data.iter().flatten().chain(p.iter()).chain(q.iter()).any(|b| b.len() != len) {
        return false;
    }
    let lost: Vec<usize> = (0..data.len()).filter(|&i| i == want || data[i].is_none()).collect();
    match (lost.len(), p, q) {
        (1, Some(p), _) => {
            out.copy_from_slice(p);
            for b in data.iter().flatten() {
                gf::mul_acc(out, b, 1);
            }
            true
        }
        (1, None, Some(q)) => {
            // Q' = Q + Σ gⁱDᵢ over the good blocks = g^want · D.
            out.copy_from_slice(q);
            for (i, b) in data.iter().enumerate() {
                if let Some(b) = b {
                    gf::mul_acc(out, b, gf::pow2(i));
                }
            }
            gf::scale(out, gf::inv(gf::pow2(want)));
            true
        }
        (2, Some(p), Some(q)) => {
            let Some(&other) = lost.iter().find(|&&i| i != want) else { return false };
            let mut px = p.to_vec();
            out.copy_from_slice(q);
            for (i, b) in data.iter().enumerate() {
                if let Some(b) = b {
                    gf::mul_acc(&mut px, b, 1);
                    gf::mul_acc(out, b, gf::pow2(i));
                }
            }
            // P' = Dx + Dy, Q' = gˣDx + gʸDy  ⇒  Dx = (Q' + gʸP') / (gˣ + gʸ).
            let (gx, gy) = (gf::pow2(want), gf::pow2(other));
            gf::mul_acc(out, &px, gy);
            gf::scale(out, gf::inv(gx ^ gy));
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn syndromes(d: &[Vec<u8>]) -> (Vec<u8>, Vec<u8>) {
        let mut p = vec![0u8; d[0].len()];
        let mut q = vec![0u8; d[0].len()];
        for (i, b) in d.iter().enumerate() {
            gf::mul_acc(&mut p, b, 1);
            gf::mul_acc(&mut q, b, gf::pow2(i));
        }
        (p, q)
    }

    #[test]
    fn every_loss_that_parity_covers_is_rebuilt() {
        let d: Vec<Vec<u8>> =
            (0..5u8).map(|i| (0..64u8).map(|j| j.wrapping_mul(31).wrapping_add(i * 7)).collect()).collect();
        let (p, q) = syndromes(&d);
        let mut out = vec![0u8; 64];
        for x in 0..5 {
            for y in 0..5 {
                let view: Vec<Option<&[u8]>> =
                    d.iter().enumerate().map(|(i, b)| (i != x && i != y).then_some(b.as_slice())).collect();
                if x == y {
                    assert!(rebuild(&view, Some(&p), None, x, &mut out));
                    assert_eq!(out, d[x]);
                    assert!(rebuild(&view, None, Some(&q), x, &mut out));
                    assert_eq!(out, d[x]);
                } else {
                    assert!(rebuild(&view, Some(&p), Some(&q), x, &mut out));
                    assert_eq!(out, d[x]);
                    assert!(!rebuild(&view, Some(&p), None, x, &mut out));
                }
            }
        }
        assert!(!rebuild(&[None], None, None, 0, &mut out));
        assert!(!rebuild(&[None], Some(&p[..3]), None, 0, &mut out));
    }
}
