//! TIFF and the TIFF-based camera RAW formats: CR2, NEF, ARW, DNG, PEF, SRW,
//! Olympus ORF and Panasonic/Leica RW2 (TIFF with their own magic number),
//! Kodak DCR, Hasselblad 3FR, Leaf MOS, Epson ERF and Mamiya MEF.
//!
//! A RAW whose sensor data has an offset but no byte count (some RW2) has
//! no recorded end, so it is reported damaged from where that data starts,
//! with a length that runs to the next file or blank block.

use super::open_end;
use crate::tiff::{self, At};
use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct TiffRaw;

const MAX_LEN: u64 = 1 << 30;

impl Format for TiffRaw {
    fn name(&self) -> &'static str {
        "tiff"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"IM")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let le = matches!(h[..4], [b'I', b'I', 42, 0] | [b'I', b'I', b'R', b'O' | b'S'] | [b'I', b'I', 0x55, 0]);
        let be = matches!(h[..4], [b'M', b'M', 0, 42] | [b'M', b'M', b'O', b'R']);
        if !le && !be {
            return false;
        }
        let ifd = if le {
            u32::from_le_bytes([h[4], h[5], h[6], h[7]])
        } else {
            u32::from_be_bytes([h[4], h[5], h[6], h[7]])
        };
        (8..1 << 24).contains(&ifd)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let info = tiff::parse(&At { r, base: start }, limit)?;
        // A real image has several tags. A stray "II*\0" in random data doesn't.
        if info.entry_count < 6 || (info.end < 256 && info.uncounted.is_none()) {
            return None;
        }
        let head = r.array::<12>(start)?;
        let make = info.make.as_deref().unwrap_or("").to_ascii_uppercase();
        let orf = matches!(&head[..4], b"IIRO" | b"IIRS" | b"MMOR");
        let rw2 = head[..4] == [b'I', b'I', 0x55, 0];
        let (ext, category) = if orf {
            ("orf", Category::RawPhoto)
        } else if rw2 && make.starts_with("LEICA") {
            ("rwl", Category::RawPhoto)
        } else if rw2 {
            ("rw2", Category::RawPhoto)
        } else if info.dng {
            ("dng", Category::RawPhoto)
        } else if &head[8..10] == b"CR" {
            ("cr2", Category::RawPhoto)
        } else if make.starts_with("NIKON") {
            ("nef", Category::RawPhoto)
        } else if make.starts_with("SONY") {
            ("arw", Category::RawPhoto)
        } else if make.starts_with("PENTAX") || make.starts_with("RICOH") {
            ("pef", Category::RawPhoto)
        } else if make.starts_with("SAMSUNG") {
            ("srw", Category::RawPhoto)
        } else if make.starts_with("KODAK") || make.starts_with("EASTMAN KODAK") {
            ("dcr", Category::RawPhoto)
        } else if make.starts_with("HASSELBLAD") {
            ("3fr", Category::RawPhoto)
        } else if make.starts_with("LEAF") {
            ("mos", Category::RawPhoto)
        } else if make.starts_with("SEIKO EPSON") {
            ("erf", Category::RawPhoto)
        } else if make.starts_with("MAMIYA") {
            ("mef", Category::RawPhoto)
        } else {
            ("tif", Category::Photo)
        };
        let mut check = Check::StructureOk;
        if let Some((o, _)) = info.jpeg_preview
            && r.array::<2>(start + o) != Some([0xFF, 0xD8])
        {
            check = Check::DecodeFailed;
        }
        let mut len = info.end;
        // Image data at or past the structure's end whose length isn't
        // recorded: the file goes on past `end`, by how much isn't known.
        if let Some(data) = info.uncounted.filter(|&o| o + 1 >= info.end) {
            check = Check::DamagedFrom { intact: data };
            len = open_end(r, start, data + 1, MAX_LEN);
        }
        let mut c = Carved::new(len, ext, category, check);
        c.taken = info.date_original.or(info.date);
        c.camera = info.camera();
        Some(c)
    }
}
