//! Photoshop documents (PSD, and PSB for large ones).
//!
//! A fixed header, then four length-prefixed sections: colour mode data,
//! image resources (a chain of `8BIM` blocks, checked), layers, and the
//! merged image. The merged image's length follows from the header: raw
//! data is channels × rows × row bytes; RLE data has a table of every row's
//! length, and each row is unpacked to check it gives exactly one row;
//! deflated data is inflated to the expected size. Named from the XMP
//! creation date and title.

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};

use super::parse_iso_date;
use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Psd;

const MAX_LEN: u64 = 4 << 30;
/// Unpack at most this much of the merged image to check it.
const VERIFY_BUDGET: u64 = 256 << 20;

impl Format for Psd {
    fn name(&self) -> &'static str {
        "psd"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"8")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        &h[..4] == b"8BPS" && h[4] == 0 && matches!(h[5], 1 | 2) && h[6..12].iter().all(|&b| b == 0)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let h = r.bytes(start, 26)?;
        let big = h[5] == 2;
        let channels = u64::from(u16::from_be_bytes([h[12], h[13]]));
        let height = u64::from(u32::from_be_bytes([h[14], h[15], h[16], h[17]]));
        let width = u64::from(u32::from_be_bytes([h[18], h[19], h[20], h[21]]));
        let depth = u64::from(u16::from_be_bytes([h[22], h[23]]));
        let mode = u16::from_be_bytes([h[24], h[25]]);
        let max_dim = if big { 300_000 } else { 30_000 };
        if !(1..=56).contains(&channels)
            || !(1..=max_dim).contains(&height)
            || !(1..=max_dim).contains(&width)
            || !matches!(depth, 1 | 8 | 16 | 32)
            || !matches!(mode, 0 | 1 | 2 | 3 | 4 | 7 | 8 | 9)
        {
            return None;
        }
        let mut pos = 26u64;
        // Colour mode data.
        pos += 4 + u64::from(r.u32be(start + pos)?);
        // Image resources: a chain of 8BIM blocks filling the section.
        let res_len = u64::from(r.u32be(start + pos)?);
        let res_start = pos + 4;
        let res_end = res_start + res_len;
        if res_end > avail {
            return None;
        }
        let mut xmp = None;
        let mut p = res_start;
        while p < res_end {
            if r.array::<4>(start + p)? != *b"8BIM" {
                return None;
            }
            let id = r.u16be(start + p + 4)?;
            let name_len = u64::from(r.u8(start + p + 6)?);
            let name_field = (1 + name_len).next_multiple_of(2);
            let size = u64::from(r.u32be(start + p + 6 + name_field)?);
            let data = p + 6 + name_field + 4;
            if id == 0x0424 && size < 1 << 20 {
                xmp = r.bytes(start + data, size as usize);
            }
            p = data + size.next_multiple_of(2);
        }
        if p != res_end {
            return None;
        }
        pos = res_end;
        // Layer and mask information.
        let layers = if big { r.u64be(start + pos)? } else { u64::from(r.u32be(start + pos)?) };
        pos += if big { 8 } else { 4 } + layers;
        if pos + 2 > avail {
            return truncated(avail, big, xmp.as_deref());
        }
        let row_bytes = if depth == 1 { width.div_ceil(8) } else { width * depth / 8 };
        let rows = channels * height;
        let comp = r.u16be(start + pos)?;
        let data = pos + 2;
        let (end, check) = match comp {
            0 => (data + rows * row_bytes, Check::StructureOk),
            1 => {
                let entry = if big { 4 } else { 2 };
                let table = data;
                let rows_start = table + rows * entry;
                if rows_start > avail {
                    return truncated(avail, big, xmp.as_deref());
                }
                let t = r.bytes(start + table, (rows * entry) as usize)?;
                let lens: Vec<u64> = if big {
                    t.as_chunks::<4>().0.iter().map(|c| u64::from(u32::from_be_bytes(*c))).collect()
                } else {
                    t.as_chunks::<2>().0.iter().map(|c| u64::from(u16::from_be_bytes(*c))).collect()
                };
                // A PackBits row is never more than about 1/128 bigger.
                if lens.iter().any(|&l| l == 0 || l > row_bytes + row_bytes / 64 + 2) {
                    return None;
                }
                let end = rows_start + lens.iter().sum::<u64>();
                let mut check = Check::Verified;
                if end <= avail && end - rows_start <= VERIFY_BUDGET {
                    let mut at = rows_start;
                    for &l in &lens {
                        let row = r.bytes(start + at, l as usize)?;
                        if unpacked_len(&row) != Some(row_bytes) {
                            check = Check::DamagedFrom { intact: at };
                            break;
                        }
                        at += l;
                    }
                } else {
                    check = Check::StructureOk;
                }
                (end, check)
            }
            2 | 3 => match inflated_end(r, start + data, avail - data, rows * row_bytes) {
                Some(n) => (data + n, Check::Verified),
                None => (avail.min(data), Check::DamagedFrom { intact: data }),
            },
            _ => return None,
        };
        let (len, check) = if end > avail { (avail, Check::DamagedFrom { intact: avail }) } else { (end, check) };
        let mut c = Carved::new(len, if big { "psb" } else { "psd" }, Category::Photo, check);
        name_from_xmp(&mut c, xmp.as_deref());
        Some(c)
    }
}

fn truncated(avail: u64, big: bool, xmp: Option<&[u8]>) -> Option<Carved> {
    let mut c =
        Carved::new(avail, if big { "psb" } else { "psd" }, Category::Photo, Check::DamagedFrom { intact: avail });
    name_from_xmp(&mut c, xmp);
    Some(c)
}

/// How many bytes a PackBits row unpacks to.
fn unpacked_len(row: &[u8]) -> Option<u64> {
    let mut i = 0usize;
    let mut n = 0u64;
    while i < row.len() {
        let c = row[i] as i8;
        i += 1;
        if c >= 0 {
            let k = c as usize + 1;
            if i + k > row.len() {
                return None;
            }
            i += k;
            n += k as u64;
        } else if c != -128 {
            if i >= row.len() {
                return None;
            }
            i += 1;
            n += (1 - i64::from(c)) as u64;
        }
    }
    Some(n)
}

/// Inflate the zlib stream at `at` and return how many bytes it took, if
/// it gives exactly `want` bytes.
fn inflated_end(r: &Reader<'_>, at: u64, avail: u64, want: u64) -> Option<u64> {
    if want > VERIFY_BUDGET {
        return None;
    }
    let mut d = DecompressorOxide::new();
    let mut out = vec![0u8; want as usize + 1];
    let mut out_pos = 0usize;
    let mut in_pos = 0u64;
    const CHUNK: u64 = 1 << 20;
    loop {
        let n = CHUNK.min(avail - in_pos);
        let input = r.bytes(at + in_pos, n as usize)?;
        let more = in_pos + n < avail;
        let flags = inflate_flags::TINFL_FLAG_PARSE_ZLIB_HEADER
            | inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF
            | if more { inflate_flags::TINFL_FLAG_HAS_MORE_INPUT } else { 0 };
        let (status, used, written) = decompress(&mut d, &input, &mut out, out_pos, flags);
        in_pos += used as u64;
        out_pos += written;
        match status {
            TINFLStatus::Done => return (out_pos as u64 == want).then_some(in_pos),
            TINFLStatus::NeedsMoreInput if more => {}
            _ => return None,
        }
    }
}

fn name_from_xmp(c: &mut Carved, xmp: Option<&[u8]>) {
    let Some(x) = xmp else { return };
    let s = String::from_utf8_lossy(x);
    let attr = |key: &str| -> Option<String> {
        let i = s.find(key)? + key.len();
        let rest = s[i..].trim_start();
        let rest = rest.strip_prefix('=')?.trim_start();
        let q = rest.chars().next()?;
        let rest = &rest[q.len_utf8()..];
        Some(rest[..rest.find(q)?].to_string())
    };
    let elem = |key: &str| -> Option<String> {
        let i = s.find(&format!("<{key}>"))? + key.len() + 2;
        let rest = &s[i..];
        Some(rest[..rest.find('<')?].to_string())
    };
    c.taken = ["xmp:CreateDate", "photoshop:DateCreated"]
        .iter()
        .find_map(|k| attr(k).or_else(|| elem(k)).and_then(|d| parse_iso_date(&d)));
    // dc:title holds an rdf:Alt list; take its first entry.
    if let Some(i) = s.find("<dc:title>") {
        let rest = &s[i..s.len().min(i + 1000)];
        if let Some(j) = rest.find("<rdf:li") {
            let after = &rest[j..];
            if let Some(o) = after.find('>') {
                let t = &after[o + 1..];
                if let Some(e) = t.find('<') {
                    let t = t[..e].trim();
                    if !t.is_empty() {
                        c.title = Some(t.chars().take(100).collect());
                    }
                }
            }
        }
    }
}
