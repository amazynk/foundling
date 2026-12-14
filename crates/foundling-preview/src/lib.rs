//! Thumbnails and previews of recovered files, decoded in safe Rust only.
//!
//! The bytes come from deleted or carved files: untrusted, often truncated,
//! sometimes hostile. So everything here is bounded:
//!
//! - files over [`MAX_FILE`] aren't decoded (RAW files are fine: only their
//!   embedded preview is read, and it has the same cap);
//! - images over [`MAX_PIXELS`] pixels, or [`MAX_SIDE`] on a side, or whose
//!   decode would allocate more than [`MAX_ALLOC`] bytes, are refused before
//!   any pixel buffer is allocated;
//! - a [`preview`] reads at most 8 MiB of metadata and text (plus at most
//!   16 MiB per embedded picture), visits at most 10 000 boxes, elements,
//!   objects or members, follows nesting at most 8 deep (32 inside one PDF
//!   object), and inflates at most 8 MiB per compressed stream;
//! - nothing panics on bad input (see the mutation tests).
//!
//! [`thumbnail`] supports JPEG (with EXIF orientation, the EXIF thumbnail
//! as a fast path, and partial decoding of damaged files), PNG, GIF (first
//! frame), BMP, WebP, TIFF, and the embedded JPEG previews of TIFF-based RAW
//! files (CR2, NEF, ARW, DNG, ORF, RW2, PEF…) and Fujifilm RAF.
//!
//! [`preview`] adds, recognised by content rather than by name:
//!
//! - videos: MP4/MOV/M4V/3GP (length, picture size, codec; cover art, a
//!   Canon thumbnail, or the first frame of a Motion-JPEG track), AVI (the
//!   first Motion-JPEG frame), Matroska/WebM (attached cover, the first
//!   Motion-JPEG frame). Other codecs aren't decoded (see `video`);
//! - songs: M4A cover art, MP3 (ID3v2 picture, title, artist), FLAC
//!   (picture, title, artist, length);
//! - documents: PDF (pages, title, author, the first pages' text, or the
//!   page image of a scan), Word/Excel/PowerPoint (OOXML) and OpenDocument
//!   files (thumbnail, text, title, author, pages/slides/sheets), old Office
//!   files (text runs, title, Outlook subject and body), Canon CR3 previews;
//! - text: plain text, CSV, Markdown (UTF-8, UTF-16 with BOM, Windows-1252),
//!   e-mails and mailboxes (sender, subject, date, the text part), RTF.
//!
//! Everything else gives `None`.

use std::io::Cursor;

use foundling_block::BlockSource;
use foundling_core::Entry;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbImage};

mod audio;
mod cfb;
mod ctx;
mod extra_img;
mod heif;
mod jpeg;
mod ooxml;
mod pdf;
mod psd;
mod source;
mod text;
mod tiff;
mod video;
mod zip;

#[cfg(test)]
mod preview_tests;
#[cfg(test)]
mod tests;

use source::{Bytes, FileView};

/// Largest file (or embedded preview) that is decoded.
pub const MAX_FILE: u64 = 64 << 20;
/// Largest image side that is decoded.
pub const MAX_SIDE: u32 = 32_768;
/// Largest image (in pixels) that is decoded: 12k × 12k.
pub const MAX_PIXELS: u64 = 12_288 * 12_288;
/// Largest allocation a decoder may make.
pub const MAX_ALLOC: u64 = 512 << 20;
/// Images with both sides at most this are "tiny" (thumbnail caches,
/// icons, web graphics) rather than photos.
pub const TINY_SIDE: u32 = 256;
/// What missing parts of a damaged picture are painted with.
pub const DAMAGE_GREY: [u8; 3] = [0x8a, 0x8f, 0x90];

/// A decoded thumbnail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thumb {
    pub width: u32,
    pub height: u32,
    /// RGBA8, row-major.
    pub rgba: Vec<u8>,
    /// First missing row in a damaged image.
    ///
    /// Rows from here down are painted [`DAMAGE_GREY`] where the data is
    /// missing. When the damage can't be placed (a rotated photo whose
    /// missing band is now at the top or a side, or a format that decodes
    /// all or nothing), it is `Some(0)`.
    pub damaged_from_row: Option<u32>,
}

/// Where a preview's picture comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureSource {
    /// The image itself (a photo, a RAW file's preview).
    Image,
    /// A frame of the video, decoded (Motion-JPEG videos).
    VideoFrame,
    /// A picture the file carries for this purpose: cover art in a video or song, a camera's
    /// thumbnail inside a movie, an Office document's docProps/thumbnail, a Matroska attachment.
    Embedded,
    /// The first page of a PDF that is a scanned page (its page image).
    Page,
}

/// Everything the results screen can show about a file before it is saved.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Preview {
    pub thumb: Option<Thumb>,
    /// Some iff `thumb` is Some.
    pub source: Option<PictureSource>,
    /// The first lines of text (documents, e-mails, text files): at most PREVIEW_TEXT_CHARS chars and
    /// PREVIEW_TEXT_LINES lines, whitespace tidied, no control chars.
    pub text: Option<String>,
    /// Part of the file couldn't be read, so the text stops early (or has a gap) or the facts may be incomplete.
    pub damaged: bool,
    /// Facts read from inside the file, in plain words, in display order, e.g.
    /// ("Length", "1:23"), ("Picture", "1920 × 1080"), ("Video", "H.264"), ("Pages", "12"),
    /// ("Title", "Holiday"), ("From", "Ann <ann@example.org>"), ("Subject", "…").
    pub facts: Vec<(String, String)>,
    /// One plain sentence when there is no picture or text to show and it helps, e.g.
    /// "Foundling can't show a picture from this kind of video yet, so here is what it says about itself."
    pub note: Option<String>,
}

/// Most characters of text in a [`Preview`].
pub const PREVIEW_TEXT_CHARS: usize = 1200;
/// Most lines of text in a [`Preview`].
pub const PREVIEW_TEXT_LINES: usize = 30;

/// What a video without a picture to show says (the window has its own
/// wording for it: `foundling_api::Message::VideoNoPicture`).
pub const VIDEO_NOTE: &str =
    "Foundling can't show a picture from this kind of video yet, so here is what it says about itself.";

/// A preview of `entry`, or None when nothing at all can be shown (not a known kind, or unreadable).
pub fn preview(volume: &dyn BlockSource, entry: &Entry, max_side: u32) -> Option<Preview> {
    let f = FileView::new(volume, entry)?;
    let first = f.read(0, 4096);
    if first.first_missing == Some(0) || first.data.is_empty() {
        return None;
    }
    let mut head = first.data;
    let damaged_head = first.first_missing.is_some();
    if let Some(m) = first.first_missing {
        head.truncate(m);
    }
    let ctx = ctx::Ctx::new(f, max_side);
    if damaged_head {
        ctx.mark_damaged();
    }

    if let Some(p) = image_preview(volume, entry, &head, max_side) {
        return Some(p);
    }
    let kind = if psd::is_psd(&head) {
        psd::preview(&ctx, max_side)
    } else if heif::is_heif(&head) {
        heif::preview(&ctx, &head)
    } else if extra_img::is_extra(&head) {
        extra_img::preview(&ctx, &head, max_side)
    } else if video::bmff::is_bmff(&head) {
        video::bmff::preview(&ctx, &head)
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"AVI " {
        video::avi::preview(&ctx)
    } else if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        video::mkv::preview(&ctx)
    } else if pdf::is_pdf(&head) {
        pdf::preview(&ctx, &head)
    } else if head.starts_with(b"PK\x03\x04") {
        ooxml::preview(&ctx)
    } else if head.starts_with(&cfb::MAGIC) {
        cfb::preview(&ctx)
    } else if head.starts_with(b"ID3") || head.starts_with(b"fLaC") {
        audio::preview(&ctx, &head)
    } else {
        None
    };
    let shows = |p: &Preview| p.thumb.is_some() || p.text.is_some() || !p.facts.is_empty() || p.note.is_some();
    if let Some(p) = kind {
        return Some(p).filter(shows);
    }
    // A text file whose first sector couldn't be read is still a text
    // file, but its kind can't be told: nothing to show.
    if damaged_head && head.len() < 64 {
        return None;
    }
    text::plain(&ctx, &head).filter(shows)
}

/// Photos and RAW previews: the existing thumbnail path.
fn image_preview(volume: &dyn BlockSource, entry: &Entry, head: &[u8], max_side: u32) -> Option<Preview> {
    let looks =
        jpeg::is_jpeg(head) || head.starts_with(RAF_MAGIC) || tiff::is_tiff(head) || image_format(head).is_some();
    if !looks {
        return None;
    }
    let thumb = thumbnail(volume, entry, max_side);
    let dims = dimensions(volume, entry);
    if thumb.is_none() && dims.is_none() {
        return None;
    }
    let mut p = Preview::default();
    if let Some((w, h)) = dims
        && let Some(v) = ctx::picture_size(u64::from(w), u64::from(h))
    {
        ctx::fact(&mut p, "Picture", &v);
    }
    p.damaged = thumb.as_ref().is_some_and(|t| t.damaged_from_row.is_some());
    p.source = thumb.as_ref().map(|_| PictureSource::Image);
    p.thumb = thumb;
    Some(p)
}

/// The picture in `data` (JPEG, PNG, GIF, BMP or WebP); bytes from
/// `first_missing` on couldn't be read.
pub(crate) fn picture_from_bytes_oriented(
    data: &[u8],
    first_missing: Option<usize>,
    orientation: Option<u8>,
    max_side: u32,
) -> Option<Thumb> {
    if max_side == 0 || data.len() as u64 > MAX_FILE {
        return None;
    }
    if jpeg::is_jpeg(data) {
        return jpeg_thumb(data, first_missing, max_side, orientation, true);
    }
    let fmt = image_format(data)?;
    if let Some(o) = orientation {
        let mut t = decode_image(data, first_missing, fmt, max_side)?;
        let img = DynamicImage::ImageRgba8(image::RgbaImage::from_raw(t.width, t.height, t.rgba)?);
        let oriented = crate::finish(img, t.damaged_from_row, Some(o), max_side);
        t.width = oriented.width;
        t.height = oriented.height;
        t.rgba = oriented.rgba;
        t.damaged_from_row = oriented.damaged_from_row;
        Some(t)
    } else {
        decode_image(data, first_missing, fmt, max_side)
    }
}

#[cfg(test)]
pub(crate) fn preview_bytes(data: &[u8], max_side: u32) -> Option<Preview> {
    use foundling_block::MemSource;
    use foundling_core::{EntryKind, Extent, Listing, NewEntry, Origin, Recoverability};
    let len = data.len() as u64;
    let src = MemSource::new(data.to_vec());
    let mut l = Listing::default();
    let id = l.push(NewEntry {
        parent: None,
        name: "test.bin".into(),
        kind: EntryKind::File,
        origin: Origin::Live,
        size: len,
        extents: vec![Extent { offset: 0, len }],
        created: None,
        modified: None,
        accessed: None,
        recoverability: Recoverability::Full,
        evidence: Vec::new(),
        record_offset: None,
    });
    preview(&src, l.get(id)?, max_side)
}

/// A thumbnail of `entry` (read from `volume`) whose longer side is at most
/// `max_side`, or `None` if the file has no picture to show.
pub fn thumbnail(volume: &dyn BlockSource, entry: &Entry, max_side: u32) -> Option<Thumb> {
    if max_side == 0 {
        return None;
    }
    let f = FileView::new(volume, entry)?;
    let head = f.read(0, 64).data;
    if jpeg::is_jpeg(&head) {
        if f.size() > MAX_FILE {
            return None;
        }
        let c = f.read(0, f.size() as usize);
        return jpeg_thumb(&c.data, c.first_missing, max_side, None, true);
    }
    if head.starts_with(RAF_MAGIC) {
        return raf_thumb(&f, max_side);
    }
    if tiff::is_tiff(&head) {
        return tiff_thumb(&f, max_side);
    }
    image_thumb(&f, image_format(&head)?, max_side)
}

/// Width and height as displayed (after EXIF orientation), read from the
/// header only. For TIFF-based RAW files, the largest image the file
/// declares; `None` for Fujifilm RAF.
pub fn dimensions(volume: &dyn BlockSource, entry: &Entry) -> Option<(u32, u32)> {
    let f = FileView::new(volume, entry)?;
    let mut head = f.read(0, 64 << 10);
    if jpeg::is_jpeg(&head.data) {
        let mut h = jpeg::parse_header(&head.data);
        if h.as_ref().is_none_or(|h| h.dims.is_none()) && f.size() > head.data.len() as u64 {
            head = f.read(0, 1 << 20);
            h = jpeg::parse_header(&head.data);
        }
        let h = h?;
        let o = h.exif.as_ref().and_then(|r| tiff::summarize(&head.data[r.clone()])?.orientation);
        return h.dims.map(|d| oriented_dims(d, o));
    }
    if head.data.starts_with(RAF_MAGIC) {
        return None;
    }
    if tiff::is_tiff(&head.data) {
        let s = tiff::summarize(&f)?;
        return s.max_dims.map(|d| oriented_dims(d, s.orientation));
    }
    let fmt = image_format(&head.data)?;
    let mut r = ImageReader::with_format(Cursor::new(&head.data), fmt);
    r.limits(limits());
    r.into_dimensions().ok().filter(|&(w, h)| w > 0 && h > 0)
}

/// Whether an image of this size is "tiny" (both sides ≤ [`TINY_SIDE`]).
pub const fn is_tiny((width, height): (u32, u32)) -> bool {
    width <= TINY_SIDE && height <= TINY_SIDE
}

fn oriented_dims((w, h): (u32, u32), orientation: Option<u8>) -> (u32, u32) {
    if matches!(orientation, Some(5..=8)) { (h, w) } else { (w, h) }
}

fn limits() -> Limits {
    let mut l = Limits::default();
    l.max_image_width = Some(MAX_SIDE);
    l.max_image_height = Some(MAX_SIDE);
    l.max_alloc = Some(MAX_ALLOC);
    l
}

fn image_format(h: &[u8]) -> Option<ImageFormat> {
    if h.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if h.starts_with(b"GIF87a") || h.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if h.starts_with(b"BM") {
        Some(ImageFormat::Bmp)
    } else if h.len() >= 12 && &h[..4] == b"RIFF" && &h[8..12] == b"WEBP" {
        Some(ImageFormat::WebP)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// JPEG

/// Thumbnail of the JPEG in `data`. `first_missing` is the offset of the
/// first byte that couldn't be read; `orientation` is a fallback for when
/// the JPEG has no EXIF of its own (a RAW preview); `fast_path` allows the
/// EXIF thumbnail to stand in for the main image.
fn jpeg_thumb(
    data: &[u8],
    first_missing: Option<usize>,
    max_side: u32,
    orientation: Option<u8>,
    fast_path: bool,
) -> Option<Thumb> {
    let header = jpeg::parse_header(data)?;
    let sos = header.sos?;
    let exif = header.exif.as_ref().and_then(|r| tiff::summarize(&data[r.clone()]));
    let orientation = exif.as_ref().and_then(|s| s.orientation).or(orientation);

    let ev = jpeg::evidence(data, sos);
    // Unreadable bytes after the end of the picture don't matter.
    let first_missing = first_missing.filter(|&m| ev.end.is_none_or(|e| m < e));
    let cut = [first_missing, ev.cut].into_iter().flatten().min();
    let truncated = cut.is_some() || !ev.has_eoi;

    if fast_path
        && !truncated
        && let (Some(s), Some(r)) = (&exif, &header.exif)
        && let Some(t) = exif_thumb(&data[r.clone()], s, &header, max_side, orientation)
    {
        return Some(t);
    }

    let data = &data[..cut.unwrap_or(data.len())];
    let d = jpeg::decode(data, &header, truncated)?;
    let img = RgbImage::from_raw(d.width, d.height, d.rgb)?;
    Some(finish(DynamicImage::ImageRgb8(img), d.damaged_from_row, orientation, max_side))
}

/// The EXIF thumbnail, when the main image is large and the thumbnail is
/// big enough for `max_side` and has the same shape.
fn exif_thumb(
    tiff_block: &[u8],
    s: &tiff::Summary,
    header: &jpeg::Header,
    max_side: u32,
    orientation: Option<u8>,
) -> Option<Thumb> {
    let (w, h) = header.dims?;
    if w.max(h) < max_side.saturating_mul(2) {
        return None;
    }
    let j = s.jpegs.iter().find(|j| j.in_ifd1)?;
    let start = usize::try_from(j.offset).ok()?;
    let bytes = tiff_block.get(start..start.checked_add(usize::try_from(j.len).ok()?)?)?;
    let th = jpeg::parse_header(bytes)?;
    let (tw, tht) = th.dims?;
    if tw.max(tht) < max_side {
        return None;
    }
    // Same aspect ratio within 3% (some cameras letterbox their thumbnails).
    let (a, b) = (u64::from(tw) * u64::from(h), u64::from(tht) * u64::from(w));
    if a.abs_diff(b) * 100 > a.max(b) * 3 {
        return None;
    }
    let ev = jpeg::evidence(bytes, th.sos?);
    if ev.cut.is_some() || !ev.has_eoi {
        return None;
    }
    let d = jpeg::decode(bytes, &th, false)?;
    if d.damaged_from_row.is_some() {
        return None;
    }
    let img = RgbImage::from_raw(d.width, d.height, d.rgb)?;
    Some(finish(DynamicImage::ImageRgb8(img), None, orientation, max_side))
}

// ---------------------------------------------------------------------------
// RAW and TIFF

const RAF_MAGIC: &[u8] = b"FUJIFILMCCD-RAW";

fn raf_thumb(f: &FileView<'_>, max_side: u32) -> Option<Thumb> {
    let h = f.bytes(84, 8)?;
    let off = u64::from(u32::from_be_bytes(h[..4].try_into().ok()?));
    let len = u64::from(u32::from_be_bytes(h[4..8].try_into().ok()?));
    embedded_jpeg_thumb(f, off, len, max_side, None)
}

fn embedded_jpeg_thumb(f: &FileView<'_>, off: u64, len: u64, max_side: u32, orientation: Option<u8>) -> Option<Thumb> {
    if len > MAX_FILE || off.checked_add(len)? > f.size() {
        return None;
    }
    let c = f.read(off, len as usize);
    jpeg_thumb(&c.data, c.first_missing, max_side, orientation, false)
}

/// TIFF-based files: the best embedded JPEG (RAW previews), else the TIFF
/// image itself.
fn tiff_thumb(f: &FileView<'_>, max_side: u32) -> Option<Thumb> {
    let s = tiff::summarize(f)?;
    // Candidates with a parseable JPEG header, and their pixel counts.
    let mut cands: Vec<(u64, tiff::Embedded)> = s
        .jpegs
        .iter()
        .filter(|j| j.len <= MAX_FILE)
        .filter_map(|j| {
            let head = f.read(j.offset, j.len.min(256 << 10) as usize).data;
            let (w, h) = jpeg::parse_header(&head)?.dims?;
            Some((u64::from(w) * u64::from(h), *j))
        })
        .collect();
    cands.sort_by_key(|c| c.0);
    cands.dedup_by_key(|c| c.1.offset);
    // The smallest preview that's big enough, then the rest from large to small.
    let need = u64::from(max_side) * u64::from(max_side) / 2;
    let first = cands.iter().position(|c| c.0 >= need).unwrap_or(cands.len().saturating_sub(1));
    let mut order: Vec<usize> = (0..cands.len()).rev().filter(|&i| i != first).collect();
    if !cands.is_empty() {
        order.insert(0, first);
    }
    for i in order {
        let j = cands[i].1;
        if let Some(t) = embedded_jpeg_thumb(f, j.offset, j.len, max_side, s.orientation) {
            return Some(t);
        }
    }
    image_thumb(f, ImageFormat::Tiff, max_side)
}

// ---------------------------------------------------------------------------
// Everything the `image` crate decodes

fn image_thumb(f: &FileView<'_>, fmt: ImageFormat, max_side: u32) -> Option<Thumb> {
    if f.size() > MAX_FILE {
        return None;
    }
    let c = f.read(0, f.size() as usize);
    decode_image(&c.data, c.first_missing, fmt, max_side)
}

fn decode_image(data: &[u8], first_missing: Option<usize>, fmt: ImageFormat, max_side: u32) -> Option<Thumb> {
    let mut r = ImageReader::with_format(Cursor::new(data), fmt);
    r.limits(limits());
    let mut dec = r.into_decoder().ok()?;
    let (w, h) = dec.dimensions();
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return None;
    }
    let orientation = dec.orientation().ok().map(Orientation::to_exif);
    let img = DynamicImage::from_decoder(dec).ok()?;
    // These formats decode all or nothing, so missing bytes can't be placed.
    let damaged = first_missing.map(|_| 0);
    Some(finish(img, damaged, orientation, max_side))
}

// ---------------------------------------------------------------------------
// Scaling, damage, orientation

/// Size that fits `max_side` without upscaling.
pub(crate) fn fit(w: u32, h: u32, max_side: u32) -> (u32, u32) {
    let long = w.max(h);
    if long <= max_side {
        return (w, h);
    }
    let scale = |s: u32| ((u64::from(s) * u64::from(max_side) + u64::from(long) / 2) / u64::from(long)).max(1) as u32;
    (scale(w), scale(h))
}

pub(crate) fn finish(mut img: DynamicImage, damaged: Option<u32>, orientation: Option<u8>, max_side: u32) -> Thumb {
    let (w, h) = (img.width(), img.height());
    if let (Some(d), DynamicImage::ImageRgb8(rgb)) = (damaged, &mut img) {
        let start = (d as usize).saturating_mul(w as usize * 3);
        if let Some(rest) = rgb.get_mut(start..) {
            for px in rest.as_chunks_mut::<3>().0 {
                px.copy_from_slice(&DAMAGE_GREY);
            }
        }
    }
    let (tw, th) = fit(w, h, max_side);
    let mut t = if (tw, th) == (w, h) { img } else { img.thumbnail_exact(tw, th) };
    let mut damaged = damaged.map(|d| (u64::from(d) * u64::from(th) / u64::from(h.max(1))) as u32);
    let o = orientation.and_then(Orientation::from_exif).unwrap_or(Orientation::NoTransforms);
    t.apply_orientation(o);
    if !matches!(o, Orientation::NoTransforms | Orientation::FlipHorizontal) {
        // The missing band is now at the top or a side.
        damaged = damaged.map(|_| 0);
    }
    let rgba = t.into_rgba8();
    Thumb { width: rgba.width(), height: rgba.height(), rgba: rgba.into_raw(), damaged_from_row: damaged }
}
