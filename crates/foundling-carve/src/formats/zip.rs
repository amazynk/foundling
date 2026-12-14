//! ZIP and the formats built on it: DOCX/XLSX/PPTX, VSDX, ODT/ODS/ODP/ODG,
//! EPUB, Apple Pages/Numbers/Keynote, Krita, OpenRaster, Adobe XD, Sketch,
//! XPS, JAR, APK. What a ZIP is comes from its member names and its
//! `mimetype` member.
//!
//! The end-of-central-directory record says where the central directory
//! starts *relative to the archive start*. Accepting only an EOCD whose
//! directory lands exactly where it claims rules out another archive's
//! EOCD. Each member then verifies itself: it's decompressed (stored,
//! Deflate, Deflate64, bzip2, LZMA, Zstandard, xz or PPMd; see
//! [`crate::decomp`]) and its CRC-32 checked.

use super::parse_iso_date;
use crate::decomp::{self, Stop};
use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Zip;

const MAX_LEN: u64 = 2 << 30;
/// Decompress at most this much to check CRCs; beyond it, structure only.
const VERIFY_BUDGET: u64 = 256 << 20;

impl Format for Zip {
    fn name(&self) -> &'static str {
        "zip"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"P")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let name_len = u16::from_le_bytes([h[26], h[27]]);
        &h[..4] == b"PK\x03\x04" && h[4] <= 63 && (1..=1024).contains(&name_len)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let mut from = 30u64;
        let (eocd, cd_off, cd_size, entries, comment) = loop {
            let at = r.find(start + from, limit.saturating_sub(from), b"PK\x05\x06")? - start;
            from = at + 4;
            let e = r.bytes(start + at, 22)?;
            let entries = u64::from(u16::from_le_bytes([e[10], e[11]]));
            let cd_size = u64::from(u32::from_le_bytes([e[12], e[13], e[14], e[15]]));
            let cd_off = u64::from(u32::from_le_bytes([e[16], e[17], e[18], e[19]]));
            let comment = u64::from(u16::from_le_bytes([e[20], e[21]]));
            if cd_off + cd_size == at && entries > 0 && r.u32le(start + cd_off) == Some(0x0201_4b50) {
                break (at, cd_off, cd_size, entries, comment);
            }
        };
        let end = (eocd + 22 + comment).min(limit);
        let cd = r.bytes(start + cd_off, cd_size as usize)?;

        let mut names: Vec<String> = Vec::new();
        let mut budget = VERIFY_BUDGET;
        let mut first_bad: Option<u64> = None;
        let mut verified_all = true;
        let mut created = None;
        let mut first_member: Option<(String, Vec<u8>)> = None;
        let mut p = 0usize;
        for _ in 0..entries {
            let h = cd.get(p..p + 46)?;
            if h[..4] != [b'P', b'K', 1, 2] {
                return None;
            }
            let le16 = |o: usize| usize::from(u16::from_le_bytes([h[o], h[o + 1]]));
            let le32 = |o: usize| u64::from(u32::from_le_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]));
            let (method, crc, csize, usize_) = (le16(10), le32(16) as u32, le32(20), le32(24));
            let (nl, xl, cl) = (le16(28), le16(30), le16(32));
            let local = le32(42);
            let name = String::from_utf8_lossy(cd.get(p + 46..p + 46 + nl)?).into_owned();
            p += 46 + nl + xl + cl;

            if r.u32le(start + local) != Some(0x0403_4b50) {
                first_bad.get_or_insert(local);
                continue;
            }
            let lnl = u64::from(r.u16le(start + local + 26)?);
            let lxl = u64::from(r.u16le(start + local + 28)?);
            let data_at = local + 30 + lnl + lxl;
            if data_at + csize > eocd {
                first_bad.get_or_insert(local);
                continue;
            }
            let wanted = name == "docProps/core.xml" || name == "mimetype" || names.is_empty();
            if usize_ <= budget || wanted && usize_ < 1 << 20 {
                budget = budget.saturating_sub(usize_);
                let raw = r.bytes(start + data_at, csize as usize)?;
                // `Err(true)`: it fails to decode; `Err(false)`: it can't
                // be decoded here.
                let data = match method {
                    0 => Ok(raw),
                    8 => {
                        miniz_oxide::inflate::decompress_to_vec_with_limit(&raw, usize_ as usize + 1).map_err(|_| true)
                    }
                    9 => decomp::zip_deflate64(&raw, usize_).map_err(Stop::is_damage),
                    12 => decomp::zip_bzip2(&raw, usize_).map_err(Stop::is_damage),
                    14 => decomp::zip_lzma(&raw, usize_).map_err(Stop::is_damage),
                    93 => decomp::zip_zstd(&raw, usize_).map_err(Stop::is_damage),
                    95 => super::xz::zip_member(r, start + data_at, csize, usize_).map_err(Stop::is_damage),
                    98 => decomp::zip_ppmd(&raw, usize_).map_err(Stop::is_damage),
                    _ => Err(false),
                };
                match data {
                    Ok(d) if crc32fast::hash(&d) == crc && d.len() as u64 == usize_ => {
                        if name == "docProps/core.xml" {
                            created = core_created(&d);
                        }
                        if first_member.is_none() {
                            first_member = Some((name.clone(), d.iter().take(100).copied().collect()));
                        }
                    }
                    Ok(_) | Err(true) => {
                        first_bad.get_or_insert(local);
                    }
                    // An unknown method, or too big: can't check.
                    Err(false) => verified_all = false,
                }
            } else {
                verified_all = false;
            }
            names.push(name);
        }

        let (ext, category) = classify(&names, first_member.as_ref());
        let check = match first_bad {
            Some(at) => Check::DamagedFrom { intact: at },
            None if verified_all => Check::Verified,
            None => Check::StructureOk,
        };
        let mut c = Carved::new(end, ext, category, check);
        c.taken = created;
        Some(c)
    }
}

fn core_created(xml: &[u8]) -> Option<foundling_core::Timestamp> {
    let s = String::from_utf8_lossy(xml);
    let i = s.find("dcterms:created")?;
    let rest = &s[i..];
    let open = rest.find('>')? + 1;
    let close = rest[open..].find('<')? + open;
    parse_iso_date(&rest[open..close])
}

fn classify(names: &[String], first: Option<&(String, Vec<u8>)>) -> (&'static str, Category) {
    let any = |p: &str| names.iter().any(|n| n.starts_with(p));
    if let Some((name, data)) = first
        && name == "mimetype"
    {
        let mime = String::from_utf8_lossy(data);
        let ext = match mime.trim() {
            "application/vnd.oasis.opendocument.text" => "odt",
            "application/vnd.oasis.opendocument.spreadsheet" => "ods",
            "application/vnd.oasis.opendocument.presentation" => "odp",
            "application/vnd.oasis.opendocument.graphics" => "odg",
            "application/epub+zip" => "epub",
            "application/x-krita" => "kra",
            "image/openraster" => "ora",
            m if m.starts_with("application/vnd.adobe.sparkler.project") => "xd",
            _ => "zip",
        };
        match ext {
            "zip" => {}
            "kra" | "ora" | "xd" => return (ext, Category::Photo),
            _ => return (ext, Category::Document),
        }
    }
    if any("[Content_Types].xml") {
        return if any("word/") {
            ("docx", Category::Document)
        } else if any("xl/") {
            ("xlsx", Category::Document)
        } else if any("ppt/") {
            ("pptx", Category::Document)
        } else if any("visio/") {
            ("vsdx", Category::Document)
        } else {
            ("zip", Category::Archive)
        };
    }
    // Apple iWork (2013 on): the document's index is in IWA files.
    if any("Index/Document.iwa") {
        return if any("Index/Slide") || any("Index/MasterSlide") {
            ("key", Category::Document)
        } else if any("Index/CalculationEngine") || any("Index/Tables/") {
            ("numbers", Category::Document)
        } else {
            ("pages", Category::Document)
        };
    }
    if any("document.json") && any("meta.json") && any("pages/") {
        return ("sketch", Category::Photo);
    }
    if names.iter().any(|n| n == "Song.xml") {
        return ("xrns", Category::Audio);
    }
    if names.iter().any(|n| n == "Home") && names.iter().any(|n| n == "Home.xml") {
        return ("sh3d", Category::Other);
    }
    if any("FixedDocSeq.fdseq") || any("FixedDocumentSequence.fdseq") {
        return ("xps", Category::Document);
    }
    if any("AndroidManifest.xml") {
        return ("apk", Category::Archive);
    }
    if any("META-INF/MANIFEST.MF") {
        return ("jar", Category::Archive);
    }
    ("zip", Category::Archive)
}
