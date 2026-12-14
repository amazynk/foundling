//! Build a demo SD card image to try Foundling on:
//!
//! ```sh
//! cargo run -p foundling-testkit --example make-card -- card.img
//! cargo run -p foundling-cli -- scan card.img
//! ```
//!
//! The card holds a camera folder. Some photos are deleted, one is partly
//! overwritten by a later photo, and then the card is quick-formatted by
//! mistake and not used again.
//!
//! Pass `--reuse` to also shoot one photo after the format. The camera then
//! allocates first-fit, right over the old `DCIM/100CANON` folder clusters,
//! so the old *names* are gone for good. Their data needs carving.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use foundling_testkit::exfat::{ExfatImage, Layout};
use foundling_testkit::samples::{Exif, jpeg};

fn main() {
    let path = std::env::args().skip(1).find(|a| !a.starts_with("--")).unwrap_or_else(|| "card.img".into());
    let mut img = ExfatImage::format(64 << 20, 32 * 1024, "EOS_DIGITAL");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let mut photos = Vec::new();
    for i in 1..=6u64 {
        let exif = Exif::canon(&format!("2024:06:01 12:3{i}:10"));
        photos.push(img.add_file(
            cam,
            &format!("IMG_{i:04}.JPG"),
            &jpeg(i, 2400, 1600, Some(&exif)),
            Layout::Contiguous,
        ));
    }
    img.delete(photos[1]);
    let first = img.clusters(photos[3])[0];
    img.delete(photos[3]);
    // A new photo lands on part of the deleted IMG_0004.
    let exif = Exif::canon("2024:06:02 09:00:00");
    img.add_file(cam, "IMG_0007.JPG", &jpeg(7, 1600, 1200, Some(&exif)), Layout::ContiguousAt(first + 6));
    img.quick_format();
    if std::env::args().any(|a| a == "--reuse") {
        let dcim = img.mkdir(img.root(), "DCIM", 1);
        let exif = Exif::canon("2024:07:01 10:00:00");
        img.add_file(dcim, "IMG_0100.JPG", &jpeg(100, 1200, 800, Some(&exif)), Layout::Contiguous);
    }
    std::fs::write(&path, img.into_mbr_disk(4 << 20)).unwrap();
    println!("wrote {path}");
}
