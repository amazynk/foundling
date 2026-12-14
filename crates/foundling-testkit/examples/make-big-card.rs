//! Build a larger, busier card image for profiling a whole search:
//!
//! ```sh
//! cargo run --release -p foundling-testkit --example make-big-card -- big.img [size_mib]
//! cargo run --release -p foundling-cli -- scan big.img --no-questions --what formatted --carve
//! ```
//!
//! Like a well-used camera card: the free space holds old data (noise), a
//! photo for every 8 MiB of card and a movie for every 40 photos were shot,
//! half of them deleted, and then the card was quick-formatted.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use foundling_testkit::exfat::{ExfatImage, Layout};
use foundling_testkit::samples::{Exif, bmff_movie, jpeg};

/// A cheap, repeatable pseudo-random fill (xorshift).
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed | 1;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().unwrap_or_else(|| "big.img".into());
    let mib: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1024);
    let size = mib << 20;
    let mut img = ExfatImage::format(size, 128 * 1024, "EOS_DIGITAL");

    // Old data everywhere past the metadata: what earlier use left behind.
    let start = img.cluster_off(2) + 4 * img.cluster_size();
    let chunk = 8 << 20;
    let mut off = start;
    while off + chunk <= size {
        img.poke(off, &noise(off, chunk as usize));
        off += chunk;
    }

    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let mut shot = Vec::new();
    let photos = (mib / 8).max(8);
    for i in 1..=photos {
        let exif = Exif::canon(&format!("2024:06:{:02} 12:{:02}:10", 1 + i % 28, i % 60));
        shot.push(img.add_file(cam, &format!("IMG_{i:04}.JPG"), &jpeg(i, 3000, 2000, Some(&exif)), Layout::Contiguous));
        if i % 40 == 0 {
            let movie = bmff_movie(i, b"qt  ", 6 << 20);
            shot.push(img.add_file(cam, &format!("MVI_{i:04}.MOV"), &movie, Layout::Contiguous));
        }
    }
    for (n, node) in shot.iter().enumerate() {
        if n % 2 == 0 {
            img.delete(*node);
        }
    }
    img.quick_format();
    std::fs::write(&path, img.into_bytes()).expect("write image");
    eprintln!("wrote {path}: {mib} MiB, {photos} photos");
}
