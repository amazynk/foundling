//! Write one sample of each format to a folder, for checking them with
//! other tools (`unzip -t`, `pdfinfo`, `ffprobe`, `exiftool`, …).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use foundling_testkit::samples::{self, Exif, RawFlavor};

fn main() {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| "samples".into()));
    std::fs::create_dir_all(&dir).unwrap();
    let exif = Exif::canon("2024:06:01 12:30:10");
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("photo.jpg", samples::jpeg(1, 640, 480, Some(&exif))),
        ("image.png", samples::png(2, 300, 200)),
        ("movie.mp4", samples::bmff_movie(3, b"isom", 90_000)),
        ("raw.cr2", samples::tiff_raw(7, &exif, 40_000, RawFlavor::Cr2)),
        ("sound.wav", samples::wav(11, 20_001)),
        ("doc.pdf", samples::pdf(12, 5_000)),
        ("doc.docx", samples::docx(13, 8_000)),
    ];
    for (name, data) in files {
        std::fs::write(dir.join(name), data).unwrap();
    }
}
