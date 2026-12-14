//! The built-in formats, chosen for what everyday users lose:
//!
//! - photos: JPEG, PNG, GIF, BMP, HEIC/AVIF, TIFF, Photoshop, JPEG 2000,
//!   JPEG XL (container), MNG/JNG, ICO/CUR, ICNS, DPX, PBM/PGM/PPM;
//! - camera RAW: CR2, CR3, NEF, ARW, DNG, PEF, SRW, ORF, RW2/RWL, DCR, 3FR,
//!   MOS, ERF, MEF, RAF, X3F, MRW;
//! - video: MP4, MOV, 3GP, AVI, MKV, WebM, MPEG-TS (`.m2t`), AVCHD `.mts`,
//!   MPEG-PS (`.mpg`, DVD `.vob`, camcorder MOD/TOD), WMV/ASF, FLV, Ogg
//!   Theora, RealMedia, DV, SWF;
//! - audio: MP3, FLAC, WAV, M4A, Ogg Vorbis/Opus/FLAC/Speex, WMA, AIFF, AAC
//!   (ADTS), Monkey's Audio, WavPack, MIDI, AMR, RealAudio, CAF, Sun AU,
//!   DSF/DFF;
//! - documents: PDF, DOCX, XLSX, PPTX, VSDX, DOC, XLS, PPT, Visio VSD,
//!   Publisher, Works, ODF, Apple Pages/Numbers/Keynote, XPS, RTF,
//!   WordPerfect, OneNote, EPUB, Mobipocket, DjVu, HTML, text and CSV;
//! - archives: ZIP, 7-Zip, RAR 1.3 to 5, gzip and `.tar.gz`, tar, bzip2, xz,
//!   `.lzma` (and `.tar.xz`, `.tar.bz2`, `.tar.lzma`), CAB, ISO 9660 images;
//! - e-mail and contacts: EML, MBOX, Outlook MSG and PST/OST, Outlook
//!   Express DBX, vCard, iCalendar;
//! - databases: SQLite, Access MDB/ACCDB, KeePass KDB/KDBX;
//! - pictures and design: GIMP XCF, SVG, EMF/WMF, DICOM, FITS, ICC colour
//!   profiles, EPS/PostScript, animated cursors, CorelDRAW (RIFF);
//! - activity and places: Garmin FIT, GPX, KML;
//! - fonts: TrueType, OpenType, TTC, WOFF, WOFF2;
//! - programs: Windows PE, Linux ELF, macOS Mach-O (capped per search);
//! - keys and certificates: PEM, DER, PKCS #12, PuTTY, OpenPGP armour;
//! - projects: Blender, FL Studio, 3D Studio, Ableton Live and Premiere
//!   (gzip), DXF, ASCII STL, Windows help (CHM);
//! - more archives and compressed files: Debian/`ar`, RPM, WIM, ARJ, LHA,
//!   StuffIt, Zstandard, LZ4 (and Firefox's `.jsonlz4`), lzop, PAR2;
//! - the rest: XML, JSON, Apple Mail `.emlx`, BitTorrent, pcap/pcapng,
//!   MATLAB, NES ROMs.
//!
//! Each format is one file here implementing [`Format`], listed in
//! [`all`]. Several follow structural parsers in binal (MIT OR Apache-2.0;
//! see each file's header and `docs/THIRD-PARTY.md`).

use std::sync::LazyLock;

use foundling_core::Timestamp;

use crate::{Dispatch, Format, Reader};

mod access;
mod adts;
mod aiff;
mod amr;
mod ape;
mod ar;
mod asf;
mod au;
pub(crate) mod bmff;
mod bmp;
mod bzip2;
mod cab;
mod cadtext;
mod caf;
mod cfb;
mod chm;
mod compress;
mod dbx;
mod dicom;
mod djvu;
mod dpx;
mod dsd;
mod dv;
mod ebml;
mod email;
mod emlx;
mod exe;
mod fit;
mod flac;
mod flv;
mod font;
mod gif;
mod gzip;
mod html;
mod icc;
mod icon;
mod iso;
mod jp2;
pub(crate) mod jpeg;
pub(crate) mod jpeg_huff;
mod keepass;
mod keys;
mod lzma;
mod markup;
mod metafile;
mod midi;
pub(crate) mod misc;
mod mobi;
mod mp3;
mod mpegps;
mod mpegts;
mod mrw;
mod ogg;
mod oldarc;
mod onenote;
mod pdf;
mod png;
mod pnm;
mod postscript;
mod project;
mod psd;
mod pst;
mod raf;
mod rar;
mod real;
mod riff;
mod rpm;
mod rtf;
mod sevenzip;
mod sqlite;
mod swf;
mod tar;
pub mod text;
mod tiffraw;
mod vcard;
mod wavpack;
pub(crate) mod wim;
mod wordperfect;
mod x3f;
mod xcf;
mod xz;
mod zip;

pub use access::Access;
pub use adts::Adts;
pub use aiff::Aiff;
pub use amr::Amr;
pub use ape::Ape;
pub use ar::Ar;
pub use asf::Asf;
pub use au::Au;
pub use bmff::Bmff;
pub use bmp::Bmp;
pub use bzip2::Bzip2;
pub use cab::Cab;
pub use cadtext::{Dxf, Stl};
pub use caf::Caf;
pub use cfb::Cfb;
pub use chm::Chm;
pub use compress::{Lz4, Lzop, Zstd};
pub use dbx::Dbx;
pub use dicom::Dicom;
pub use djvu::Djvu;
pub use dpx::Dpx;
pub use dsd::Dsd;
pub use dv::Dv;
pub use ebml::Ebml;
pub use email::Email;
pub use emlx::Emlx;
pub use exe::{Elf, MachO, Pe};
pub use fit::Fit;
pub use flac::Flac;
pub use flv::Flv;
pub use font::Font;
pub use gif::Gif;
pub use gzip::Gzip;
pub use html::Html;
pub use icc::Icc;
pub use icon::{Icns, Ico};
pub use iso::Iso;
pub use jp2::Jp2;
pub use jpeg::Jpeg;
pub use keepass::KeePass;
pub use keys::{Der, Pem, Ppk};
pub use lzma::Lzma;
pub use markup::{Json, Xml};
pub use metafile::{Emf, Wmf};
pub use midi::Midi;
pub use misc::{Fits, Mat, Nes, Par2, Pcap, Torrent};
pub use mobi::Mobi;
pub use mp3::Mp3;
pub use mpegps::MpegPs;
pub use mpegts::{M2ts, MpegTs};
pub use mrw::Mrw;
pub use ogg::Ogg;
pub use oldarc::{Arj, Lzh, StuffIt};
pub use onenote::OneNote;
pub use pdf::Pdf;
pub use png::{Mng, Png};
pub use pnm::Pnm;
pub use postscript::{DosEps, PostScript};
pub use project::{Blend, Flp, ThreeDs};
pub use psd::Psd;
pub use pst::Pst;
pub use raf::Raf;
pub use rar::Rar;
pub use real::Real;
pub use riff::Riff;
pub use rpm::Rpm;
pub use rtf::Rtf;
pub use sevenzip::SevenZip;
pub use sqlite::Sqlite;
pub use swf::Swf;
pub use tar::Tar;
pub use text::Text;
pub use tiffraw::TiffRaw;
pub use vcard::{ICalendar, Vcard};
pub use wavpack::WavPack;
pub use wim::Wim;
pub use wordperfect::WordPerfect;
pub use x3f::X3f;
pub use xcf::Xcf;
pub use xz::Xz;
pub use zip::Zip;

/// Every built-in format, in the order they're asked. Formats with strong
/// signatures come first; those whose header test is weaker (bare frame
/// streams, BMP, icons, WMF, NES, LHA, `.lzma`, bare MP3 frames, tar and Mobipocket
/// names, keys, PostScript, DXF, STL, vCard, iCalendar, HTML, XML, JSON,
/// e-mail, plain text) come last, so a stronger match wins. (Formats with
/// [`Format::sig_at`], DICOM and EMF, are asked after the rest at every
/// block, wherever they're listed.) To add a format: write `formats/<name>.rs`
/// implementing [`Format`] (with [`Format::first_bytes`]), add it here, and
/// map its extensions where the rest of the app looks them up (see "Adding
/// a format" in `docs/architecture.md`).
pub fn all() -> &'static [&'static dyn Format] {
    &[
        &Jpeg,
        &Png,
        &Mng,
        &Gif,
        &Bmff,
        &Jp2,
        &TiffRaw,
        &Raf,
        &X3f,
        &Mrw,
        &Riff,
        &Aiff,
        &Asf,
        &Ogg,
        &Flv,
        &Real,
        &Caf,
        &Ape,
        &WavPack,
        &Midi,
        &Amr,
        &Dsd,
        &Au,
        &Icns,
        &Swf,
        &Dpx,
        &Pdf,
        &Zip,
        &Gzip,
        &Bzip2,
        &Xz,
        &Rtf,
        &SevenZip,
        &Rar,
        &Pst,
        &Cab,
        &Iso,
        &Djvu,
        &KeePass,
        &OneNote,
        &WordPerfect,
        &Dbx,
        &Access,
        &Fit,
        &Font,
        &Icc,
        &Elf,
        &MachO,
        &Pe,
        &Emf,
        &Dicom,
        &Xcf,
        &Chm,
        &DosEps,
        &Blend,
        &Flp,
        &ThreeDs,
        &Der,
        &Ar,
        &Rpm,
        &Wim,
        &Arj,
        &StuffIt,
        &Zstd,
        &Lz4,
        &Lzop,
        &Torrent,
        &Pcap,
        &Fits,
        &Mat,
        &Par2,
        &Ebml,
        &Flac,
        &Psd,
        &Sqlite,
        &Cfb,
        &MpegPs,
        &MpegTs,
        &M2ts,
        &Dv,
        &Bmp,
        &Ico,
        &Pnm,
        &Wmf,
        &Nes,
        &Lzh,
        &Lzma,
        &Mp3,
        &Adts,
        &Tar,
        &Mobi,
        &Emlx,
        &Pem,
        &Ppk,
        &PostScript,
        &Dxf,
        &Stl,
        &Vcard,
        &ICalendar,
        &Html,
        &Xml,
        &Json,
        &Email,
        &Text,
    ]
}

/// [`all`], grouped by first byte.
fn all_dispatch() -> &'static Dispatch<'static> {
    static D: LazyLock<Dispatch<'static>> = LazyLock::new(|| Dispatch::new(all()));
    &D
}

/// Whether `head` starts a file other than text: where a run of text must
/// stop.
pub(crate) fn binary_header(head: &[u8; 32]) -> bool {
    binary_dispatch().find(head).is_some()
}

/// Formats that are text with a recognisable start: they don't stop a run
/// of plain text (a letter may quote a key or a tag).
const TEXT_LIKE: &[&str] =
    &["text", "email", "html", "vcard", "icalendar", "xml", "json", "pem", "ppk", "postscript", "emlx", "dxf", "stl"];

/// The formats [`binary_header`] asks.
fn binary_dispatch() -> &'static Dispatch<'static> {
    static D: LazyLock<Dispatch<'static>> = LazyLock::new(|| {
        let binary: Vec<&'static dyn Format> =
            all().iter().copied().filter(|f| !f.weak_header() && !TEXT_LIKE.contains(&f.name())).collect();
        Dispatch::new(&binary)
    });
    &D
}

/// Whether another file starts at stream offset `at` (whose first bytes
/// are `head`). A format whose header test also matches its own insides
/// (a bare MP3 or AAC frame, an MPEG pack) matches random and compressed
/// data now and then, so it counts only if a file of it really can be
/// carved there.
fn starts_file(r: &Reader<'_>, at: u64, head: &[u8; 32]) -> bool {
    let d = binary_dispatch();
    d.candidates(head[0]).iter().filter(|f| f.matches(head)).any(|f| !f.interior_matches() || f.carve(r, at).is_some())
        || d.late().iter().any(|f| r.array::<32>(at + f.sig_at()).is_some_and(|h| f.matches(&h)))
}

/// Whether `head` looks like the start of any known file. Used inside
/// formats to detect where one file was cut off by the start of another.
pub(crate) fn any_header(head: &[u8; 32]) -> bool {
    all_dispatch().candidates(head[0]).iter().any(|f| !f.weak_header() && f.matches(head))
}

/// The grid headers are looked for on (the carver's default block).
pub(crate) const GRID: u64 = 512;

/// The first block boundary in `from..to` (stream offsets) where another
/// file starts. Inside data that can hold any bytes (pixels, samples), that
/// is where the file was overwritten.
pub(crate) fn foreign_header(r: &Reader<'_>, from: u64, to: u64) -> Option<u64> {
    let mut at = from.next_multiple_of(GRID);
    while at + 32 <= to {
        if r.array::<32>(at).is_some_and(|h| starts_file(r, at, &h)) {
            return Some(at);
        }
        at += GRID;
    }
    None
}

/// Like [`foreign_header`], but not counting files that start where an
/// archive says one of its members does (stream offsets in `members`,
/// sorted).
pub(crate) fn foreign_header_except(r: &Reader<'_>, mut from: u64, to: u64, members: &[u64]) -> Option<u64> {
    loop {
        let at = foreign_header(r, from, to)?;
        if members.binary_search(&at).is_err() {
            return Some(at);
        }
        from = at + 1;
    }
}

/// Where compressed or encrypted data in `from..to` (stream offsets) shows
/// damage: another file starting at a block boundary, or, with `zeros`, a
/// whole block of zeros. Only range-coded (LZMA) and encrypted data never
/// holds such a block; Huffman-coded data (bzip2, deflate, RAR) can.
pub(crate) fn damage_in(r: &Reader<'_>, from: u64, to: u64, zeros: bool) -> Option<u64> {
    let blank = if zeros { zero_block(r, from, to) } else { None };
    [foreign_header(r, from, to), blank].into_iter().flatten().min()
}

/// The first block boundary in `from..to` (stream offsets) that starts a
/// whole block of zeros. Range-coded, arithmetic-coded and encrypted data
/// never holds one (see [`damage_in`]), so inside it that block was wiped
/// (TRIM) or never written.
pub(crate) fn zero_block(r: &Reader<'_>, from: u64, to: u64) -> Option<u64> {
    let mut at = from.next_multiple_of(GRID);
    while at + GRID <= to {
        if r.bytes(at, GRID as usize).is_some_and(|b| b.iter().all(|&x| x == 0)) {
            return Some(at);
        }
        at += GRID;
    }
    None
}

/// Whether a chain of frames or packets with no end marker, whose last
/// unit starts at stream offset `last` and which stops at `end`, was cut
/// short: another file starts at a block boundary after `last`, up to and
/// including `end`. Returns that boundary, from where the chain is damaged.
pub(crate) fn stops_at_other_file(r: &Reader<'_>, last: u64, end: u64) -> Option<u64> {
    let mut at = (last + 1).next_multiple_of(GRID);
    while at <= end {
        if r.array::<32>(at).is_some_and(|h| any_header(&h)) {
            return Some(at);
        }
        at += GRID;
    }
    None
}

/// Whether a chain of units with no end marker, whose last unit starts at
/// stream offset `last` and which stops cleanly at `end`, really ends
/// there. Data is only ever cut (overwritten, or continued in another
/// piece) on a block boundary: if none lies inside the last unit or at
/// its end, nothing can have cut it, and the chain ends where it stops.
/// Otherwise the last unit may hold someone else's bytes from the cut on,
/// or the next piece may be elsewhere: the end is uncertain.
pub(crate) fn chain_end_known(last: u64, end: u64) -> bool {
    (last + 1).next_multiple_of(GRID) > end
}

/// Where a file whose length isn't recorded probably ends: the first
/// block after `from` (relative to `start`) that is all zeros or starts
/// another file, at most `cap` bytes from `start`. Only for files reported
/// damaged: the length is a guess that keeps everything that may belong.
pub(crate) fn open_end(r: &Reader<'_>, start: u64, from: u64, cap: u64) -> u64 {
    let limit = (r.len() - start).min(cap);
    let mut at = (start + from).next_multiple_of(GRID) - start;
    while at < limit {
        let n = (limit - at).min(GRID) as usize;
        let Some(b) = r.bytes(start + at, n) else { break };
        let head: Option<[u8; 32]> = b.get(..32).and_then(|h| h.try_into().ok());
        if b.iter().all(|&x| x == 0) || head.is_some_and(|h| binary_header(&h)) {
            return at.max(from);
        }
        at += GRID;
    }
    limit.max(from.min(limit))
}

/// If the start of a compressed file's content, `head`, is a tar archive,
/// call `c` a `tar_ext` (`.tar.xz`) and name and date it from the folder
/// its members share and the newest of them, as far as `head` goes.
pub(crate) fn name_tar(c: &mut crate::Carved, head: &[u8], tar_ext: &'static str) {
    if head.len() < 512 || tar::header(head).is_none() {
        return;
    }
    c.ext = tar_ext;
    if let Some(w) = tar::walk(|at| head.get(at as usize..at as usize + 512).map(<[u8]>::to_vec), head.len() as u64) {
        c.title = w.folder;
        c.taken = w.newest;
    }
}

/// A UTF-16LE string up to its first NUL, trimmed; `None` when empty.
pub(crate) fn utf16le(d: &[u8]) -> Option<String> {
    let units: Vec<u16> = d.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|&u| u != 0).collect();
    let s: String = String::from_utf16_lossy(&units).chars().filter(|c| !c.is_control()).collect();
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// Seconds since an epoch (`epoch_days` days after 1970-01-01) to a calendar
/// timestamp. Implausible dates (an unset camera clock) give `None`.
pub(crate) fn timestamp_from_secs(secs: i64, epoch_days: i64) -> Option<Timestamp> {
    let total = secs.checked_add(epoch_days.checked_mul(86_400)?)?;
    let days = total.div_euclid(86_400);
    let rem = total.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let year = yoe + era * 400 + i64::from(month <= 2);
    if !(1995..=2100).contains(&year) {
        return None;
    }
    Some(Timestamp {
        year: year as u16,
        month,
        day,
        hour: (rem / 3600) as u8,
        minute: (rem % 3600 / 60) as u8,
        second: (rem % 60) as u8,
        millis: 0,
        utc_offset_minutes: Some(0),
    })
}

/// Parse `YYYY-MM-DDTHH:MM:SS` or `YYYYMMDDHHMMSS`.
pub(crate) fn parse_iso_date(s: &str) -> Option<Timestamp> {
    let digits: String = s.chars().filter(char::is_ascii_digit).take(14).collect();
    if digits.len() < 14 {
        return None;
    }
    let n = |r: std::ops::Range<usize>| digits[r].parse::<u16>().ok();
    let t = Timestamp {
        year: n(0..4)?,
        month: n(4..6)? as u8,
        day: n(6..8)? as u8,
        hour: n(8..10)? as u8,
        minute: n(10..12)? as u8,
        second: n(12..14)? as u8,
        millis: 0,
        utc_offset_minutes: None,
    };
    ((1990..=2100).contains(&t.year) && (1..=12).contains(&t.month) && (1..=31).contains(&t.day) && t.hour < 24)
        .then_some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epochs() {
        let t = timestamp_from_secs(1_717_245_010, 0).expect("valid");
        assert_eq!((t.year, t.month, t.day, t.hour, t.minute, t.second), (2024, 6, 1, 12, 30, 10));
        // QuickTime counts from 1904-01-01, which is -24107 days from 1970.
        let q = timestamp_from_secs(3_800_089_810, -24_107).expect("valid");
        assert_eq!((q.year, q.month, q.day, q.hour), (2024, 6, 1, 12));
        assert_eq!(timestamp_from_secs(0, -24_107), None);
    }

    #[test]
    fn iso() {
        let t = parse_iso_date("2024-06-01T12:30:10Z").expect("valid");
        assert_eq!((t.year, t.minute), (2024, 30));
        assert!(parse_iso_date("D:20240601123010+00'00'").is_some());
    }
}
