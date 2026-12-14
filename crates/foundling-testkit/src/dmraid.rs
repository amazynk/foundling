//! The images (rimage LVs) of LVM's RAID volumes, as dm-raid lays them
//! out, written as fill orders from the layouts' descriptions rather than
//! with `foundling-raid`'s arithmetic: md's own layouts come from
//! [`crate::raid::layout`]; the ones dm-raid adds here (parity on the
//! first or last image, and RAID 6's rotating "DDF" layouts, whose Q
//! counts every disk by its place in the stripe).

use crate::raid::{MdSpec, Sb, layout};

/// GF(2⁸) multiply, bit by bit (0x11d).
fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1d;
        }
        b >>= 1;
    }
    p
}

fn gpow2(n: usize) -> u8 {
    (0..n).fold(1u8, |x, _| gmul(x, 2))
}

/// Where a stripe's parity and data go: (P disk, Q disk, data disks in
/// order, Q coefficient exponent of each data disk).
type Placement = (usize, Option<usize>, Vec<usize>, Vec<usize>);

fn placement(ty: &str, n: usize, s: usize) -> Option<Placement> {
    let asc = |skip: &[usize]| (0..n).filter(|d| !skip.contains(d)).collect::<Vec<_>>();
    // md's RAID 6: the data disks counted from the one after Q.
    let md_q = |p: usize, q: usize, data: &[usize]| {
        let walk: Vec<usize> = (1..=n).map(|k| (q + k) % n).filter(|&d| d != p && d != q).collect();
        data.iter().map(|d| walk.iter().position(|w| w == d).unwrap()).collect::<Vec<_>>()
    };
    Some(match ty {
        // A dedicated parity image, first or last.
        "raid4" => (0, None, asc(&[0]), Vec::new()),
        "raid5_n" => (n - 1, None, asc(&[n - 1]), Vec::new()),
        "raid6_n_6" => {
            let data = asc(&[n - 2, n - 1]);
            let e = md_q(n - 2, n - 1, &data);
            (n - 2, Some(n - 1), data, e)
        }
        // DDF: P rotates; Q counts each data disk by its own number.
        "raid6_zr" | "raid6_nr" => {
            // Zero restart: P starts on the first disk; N restart: on the
            // last but one, moving left. Q right after P (on the first disk
            // when P is on the last), data from the lowest free disk up.
            let p = if ty == "raid6_zr" { s % n } else { n - 1 - (s + 1) % n };
            let q = (p + 1) % n;
            let data = asc(&[p, q]);
            let e = data.clone();
            (p, Some(q), data, e)
        }
        "raid6_nc" => {
            // N continue: P starts on the last disk moving left, Q just
            // before it, data from the disk after P round.
            let p = n - 1 - s % n;
            let q = (p + n - 1) % n;
            let data: Vec<usize> = (1..n - 1).map(|k| (p + k) % n).collect();
            let e = data.clone();
            (p, Some(q), data, e)
        }
        _ => return None,
    })
}

/// The `n` images holding `data` as dm-raid type `ty` (`raid4`, `raid5_*`,
/// `raid6_*`, `raid10` with `copies`) in chunks of `chunk` bytes.
pub fn images(ty: &str, n: usize, chunk: usize, copies: usize, data: &[u8]) -> Vec<Vec<u8>> {
    let md = |level: i32, lay: u32| {
        let mut s = MdSpec::new(level, n, chunk, Sb::V12);
        s.layout = lay;
        layout(&s, data)
    };
    match ty {
        "raid5_la" => return md(5, 0),
        "raid5_ra" => return md(5, 1),
        "raid5" | "raid5_ls" => return md(5, 2),
        "raid5_rs" => return md(5, 3),
        "raid10" => return md(10, (1 << 8) | copies as u32),
        // A RAID 5 layout on the first n−1 images, Q on the last
        // (lvmraid(7): "Same as raid5_ls for N-1 devices with fixed
        // Q-Syndrome N").
        "raid6_la_6" => return md(6, 16),
        "raid6_ra_6" => return md(6, 17),
        "raid6_ls_6" => return md(6, 18),
        "raid6_rs_6" => return md(6, 19),
        "raid6_0_6" => return md(6, 20),
        _ => {}
    }
    let ty = if ty == "raid6" { "raid6_zr" } else { ty };
    let parity = if ty.starts_with("raid6") { 2 } else { 1 };
    let dd = n - parity;
    let chunks: Vec<&[u8]> = data.chunks(chunk).collect();
    assert_eq!(chunks.len() % dd, 0, "whole stripes only");
    let stripes = chunks.len() / dd;
    let mut out = vec![vec![0u8; stripes * chunk]; n];
    for s in 0..stripes {
        let (p, q, disks, exp) = placement(ty, n, s).unwrap_or_else(|| panic!("layout {ty}"));
        let mut pb = vec![0u8; chunk];
        let mut qb = vec![0u8; chunk];
        for (k, &d) in disks.iter().enumerate() {
            let ch = chunks[s * dd + k];
            out[d][s * chunk..(s + 1) * chunk].copy_from_slice(ch);
            let g = exp.get(k).map_or(0, |&e| gpow2(e));
            for (i, &b) in ch.iter().enumerate() {
                pb[i] ^= b;
                qb[i] ^= gmul(b, g);
            }
        }
        out[p][s * chunk..(s + 1) * chunk].copy_from_slice(&pb);
        if let Some(q) = q {
            out[q][s * chunk..(s + 1) * chunk].copy_from_slice(&qb);
        }
    }
    out
}

/// How many images' worth of data a stripe of `n` images holds.
pub fn data_images(ty: &str, n: usize, copies: usize) -> usize {
    match ty {
        t if t.starts_with("raid6") => n - 2,
        "raid10" => n / copies,
        _ => n - 1,
    }
}
