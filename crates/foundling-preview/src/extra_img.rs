//! Pure-Rust previews for ICO/CUR icons, Netpbm P5/P6 images, and SVG files.

use image::DynamicImage;

use crate::ctx::{Ctx, READ_BUDGET, fact, le16, le32, picture_size, with_picture};
use crate::{DAMAGE_GREY, MAX_FILE, MAX_PIXELS, MAX_SIDE, PictureSource, Preview, Thumb};

pub(crate) fn is_extra(h: &[u8]) -> bool {
    is_ico(h) || is_pnm(h) || is_svg(h)
}

pub(crate) fn preview(ctx: &Ctx<'_>, head: &[u8], max_side: u32) -> Option<Preview> {
    if is_ico(head) {
        preview_ico(ctx, head, max_side)
    } else if is_pnm(head) {
        preview_pnm(ctx, head, max_side)
    } else if is_svg(head) {
        preview_svg(ctx, head)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// ICO / CUR

fn is_ico(h: &[u8]) -> bool {
    h.len() >= 6
        && h[..2] == [0, 0]
        && matches!(h[2..4], [1, 0] | [2, 0])
        && le16(h, 4).is_some_and(|c| (1..=256).contains(&c))
}

fn preview_ico(ctx: &Ctx<'_>, head: &[u8], max_side: u32) -> Option<Preview> {
    let is_cur = head[2] == 2;
    let count = usize::from(le16(head, 4)?);
    if count == 0 || count > 256 || ctx.size() > MAX_FILE {
        return None;
    }
    let dir_bytes = count * 16;
    let dir = ctx.bytes(6, dir_bytes)?;
    let mut entries: Vec<(u64, u32, u32, u32, u32, u32)> = Vec::new();
    for i in 0..count {
        let e = &dir[i * 16..i * 16 + 16];
        let w = if e[0] == 0 { 256u32 } else { u32::from(e[0]) };
        let h = if e[1] == 0 { 256u32 } else { u32::from(e[1]) };
        let bpp = u32::from(le16(e, 6).unwrap_or(0));
        let bytes = le32(e, 8)?;
        let off = le32(e, 12)?;
        if bytes == 0 || u64::from(off).saturating_add(u64::from(bytes)) > ctx.size() {
            continue;
        }
        let area = u64::from(w) * u64::from(h);
        entries.push((area, bpp, w, h, off, bytes));
    }
    if entries.is_empty() {
        return None;
    }
    entries.sort_by_key(|e| std::cmp::Reverse((e.0, e.1)));
    let (_, _, w, h, _, _) = entries[0];
    let mut p = Preview::default();
    fact(&mut p, "Format", if is_cur { "Windows cursor" } else { "Windows icon" });
    if let Some(dim) = picture_size(u64::from(w), u64::from(h)) {
        fact(&mut p, "Picture", &dim);
    }

    for &(_, _, ew, eh, off, bytes) in &entries {
        if bytes <= READ_BUDGET as u32
            && let Some(raw) = ctx.bytes(u64::from(off), bytes as usize)
        {
            if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
                if let Some(thumb) = ctx.picture_from(&raw, None) {
                    with_picture(&mut p, Some(thumb), PictureSource::Image);
                    break;
                }
            } else if let Some(thumb) = decode_dib(&raw, ew, eh, max_side) {
                with_picture(&mut p, Some(thumb), PictureSource::Image);
                break;
            }
        }
    }

    Some(ctx.finish(p))
}

fn decode_dib(d: &[u8], icon_w: u32, icon_h: u32, max_side: u32) -> Option<Thumb> {
    if d.len() < 40 || le32(d, 0)? != 40 {
        return None;
    }
    let w = i32::from_le_bytes(d[4..8].try_into().ok()?);
    let dib_h = i32::from_le_bytes(d[8..12].try_into().ok()?);
    let planes = le16(d, 12)?;
    let bpp = le16(d, 14)?;
    let comp = le32(d, 16)?;
    if w <= 0 || dib_h <= 0 || planes != 1 || comp != 0 || !matches!(bpp, 1 | 4 | 8 | 24 | 32) {
        return None;
    }
    let w = u32::try_from(w).ok()?.min(icon_w).max(1);
    let h = (u32::try_from(dib_h).ok()? / 2).min(icon_h).max(1);
    if w > 512 || h > 512 {
        return None;
    }
    let palette_colors = if bpp <= 8 {
        let max_colors = 1usize << bpp;
        let used = le32(d, 32)? as usize;
        if used == 0 {
            max_colors
        } else if used <= max_colors {
            used
        } else {
            return None;
        }
    } else {
        0
    };
    let palette_bytes = palette_colors.checked_mul(4)?;
    let palette = d.get(40..40 + palette_bytes)?;
    let xor_off = 40usize + palette_bytes;

    let stride = (w as usize).checked_mul(usize::from(bpp))?.div_ceil(32).checked_mul(4)?;
    let xor_len = stride.checked_mul(h as usize)?;
    let xor_end = xor_off.checked_add(xor_len)?;
    let xor = d.get(xor_off..xor_end)?;

    let and_stride = (w as usize).div_ceil(32).checked_mul(4)?;
    let and_len = and_stride.checked_mul(h as usize)?;
    let and_mask = xor_end.checked_add(and_len).and_then(|end| d.get(xor_end..end));

    let all_zero_alpha = bpp == 32 && xor.as_chunks::<4>().0.iter().all(|px| px[3] == 0);
    let rgba_len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    let mut rgba = vec![0u8; rgba_len];
    for y in 0..(h as usize) {
        let src_row = &xor[(h as usize - 1 - y) * stride..];
        let mask_row = and_mask.map(|m| &m[(h as usize - 1 - y) * and_stride..]);
        for x in 0..(w as usize) {
            let masked = mask_row.is_some_and(|mr| (mr[x / 8] >> (7 - (x % 8))) & 1 != 0);
            let (b, g, r, a) = match bpp {
                32 => {
                    let a = if all_zero_alpha {
                        if masked { 0 } else { 255 }
                    } else if masked && src_row[x * 4 + 3] == 0 {
                        0
                    } else {
                        src_row[x * 4 + 3]
                    };
                    (src_row[x * 4], src_row[x * 4 + 1], src_row[x * 4 + 2], a)
                }
                24 => (src_row[x * 3], src_row[x * 3 + 1], src_row[x * 3 + 2], if masked { 0 } else { 255 }),
                8 | 4 | 1 => {
                    let idx = match bpp {
                        8 => usize::from(src_row[x]),
                        4 => usize::from(if x % 2 == 0 { src_row[x / 2] >> 4 } else { src_row[x / 2] & 0x0F }),
                        _ => usize::from((src_row[x / 8] >> (7 - (x % 8))) & 1),
                    };
                    if idx >= palette_colors {
                        return None;
                    }
                    let p = idx * 4;
                    (palette[p], palette[p + 1], palette[p + 2], if masked { 0 } else { 255 })
                }
                _ => return None,
            };
            let dst = (y * (w as usize) + x) * 4;
            rgba[dst..dst + 4].copy_from_slice(&[r, g, b, a]);
        }
    }
    let img = DynamicImage::ImageRgba8(image::RgbaImage::from_raw(w, h, rgba)?);
    Some(crate::finish(img, None, None, max_side))
}

// ---------------------------------------------------------------------------
// Netpbm P5 / P6

fn is_pnm(h: &[u8]) -> bool {
    h.len() >= 3 && matches!(&h[..2], b"P5" | b"P6") && h[2].is_ascii_whitespace()
}

fn preview_pnm(ctx: &Ctx<'_>, head: &[u8], max_side: u32) -> Option<Preview> {
    let color = head[1] == b'6';
    let mut i = 2usize;
    let w = next_pnm_int(head, &mut i)?;
    let h = next_pnm_int(head, &mut i)?;
    let maxval = next_pnm_int(head, &mut i)?;
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return None;
    }
    if maxval == 0 || maxval > 65535 || i >= head.len() || !head[i].is_ascii_whitespace() {
        return None;
    }
    let data_off = (i + 1) as u64;

    let mut p = Preview::default();
    fact(&mut p, "Format", if color { "PPM image" } else { "PGM image" });
    if let Some(dim) = picture_size(u64::from(w), u64::from(h)) {
        fact(&mut p, "Picture", &dim);
    }

    let chans = if color { 3usize } else { 1usize };
    let bps = if maxval > 255 { 2usize } else { 1usize };
    let row_bytes = (w as usize).checked_mul(chans)?.checked_mul(bps)?;
    let need = row_bytes.checked_mul(h as usize)?;
    if need > READ_BUDGET as usize {
        return Some(ctx.finish(p));
    }
    let bytes = ctx.head(data_off, need);
    let complete_rows = bytes.len() / row_bytes;
    let damaged = (bytes.len() < need).then_some(complete_rows as u32);
    if damaged.is_some() {
        ctx.mark_damaged();
        p.damaged = true;
    }

    let rgb_len = (w as usize).checked_mul(h as usize)?.checked_mul(3)?;
    let mut rgb = vec![0u8; rgb_len];
    for y in 0..complete_rows {
        let row = &bytes[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..(w as usize) {
            let sample = |k: usize| -> u8 {
                if bps == 1 {
                    let v = u32::from(row[x * chans + k]);
                    ((v * 255 + maxval / 2) / maxval).min(255) as u8
                } else {
                    let v = u32::from(u16::from_be_bytes([row[(x * chans + k) * 2], row[(x * chans + k) * 2 + 1]]));
                    ((v * 255 + maxval / 2) / maxval).min(255) as u8
                }
            };
            let px = if color {
                [sample(0), sample(1), sample(2)]
            } else {
                let v = sample(0);
                [v, v, v]
            };
            let dst = (y * (w as usize) + x) * 3;
            rgb[dst..dst + 3].copy_from_slice(&px);
        }
    }
    if complete_rows < h as usize {
        for px in rgb[complete_rows * (w as usize) * 3..].as_chunks_mut::<3>().0 {
            px.copy_from_slice(&DAMAGE_GREY);
        }
    }

    let img = DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, rgb)?);
    let thumb = crate::finish(img, damaged, None, max_side);
    with_picture(&mut p, Some(thumb), PictureSource::Image);
    Some(ctx.finish(p))
}

fn next_pnm_int(d: &[u8], i: &mut usize) -> Option<u32> {
    while *i < d.len() {
        if d[*i].is_ascii_whitespace() {
            *i += 1;
        } else if d[*i] == b'#' {
            while *i < d.len() && d[*i] != b'\n' {
                *i += 1;
            }
        } else {
            break;
        }
    }
    let start = *i;
    while *i < d.len() && d[*i].is_ascii_digit() {
        *i += 1;
    }
    if *i == start {
        return None;
    }
    std::str::from_utf8(&d[start..*i]).ok()?.parse().ok()
}

// ---------------------------------------------------------------------------
// SVG

fn valid_utf8_prefix(b: &[u8]) -> &str {
    match std::str::from_utf8(b) {
        Ok(s) => s,
        Err(e) => {
            // Unreachable panic guard: `valid_up_to()` is always within bounds and valid UTF-8.
            std::str::from_utf8(&b[..e.valid_up_to()]).unwrap_or_default()
        }
    }
}

fn is_svg(h: &[u8]) -> bool {
    let slice = &h[..h.len().min(2048)];
    if slice.contains(&0) {
        return false;
    }
    let trimmed = valid_utf8_prefix(slice.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(slice)).trim_start();
    (trimmed.starts_with("<svg") || trimmed.starts_with("<?xml") || trimmed.starts_with("<!DOCTYPE svg"))
        && trimmed.to_ascii_lowercase().contains("<svg")
}

fn preview_svg(ctx: &Ctx<'_>, head: &[u8]) -> Option<Preview> {
    let chunk = if head.len() < 4096 && ctx.size() > head.len() as u64 { ctx.head(0, 4096) } else { head.to_vec() };
    let text = valid_utf8_prefix(&chunk);
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let svg_start = lower.find("<svg")?;
    if !text.is_char_boundary(svg_start) {
        return None;
    }
    let tag_end = text[svg_start..].find('>')? + svg_start + 1;
    let tag = &text[svg_start..tag_end];

    let mut p = Preview::default();
    fact(&mut p, "Format", "SVG vector image");

    let title = extract_xml_tag(text, "title");
    if let Some(t) = title.filter(|s| !s.is_empty()) {
        fact(&mut p, "Title", &t);
    }

    let w = extract_attr(tag, "width").and_then(parse_svg_dim);
    let h = extract_attr(tag, "height").and_then(parse_svg_dim);
    let dims = match (w, h) {
        (Some(w), Some(h)) => Some((w, h)),
        _ => extract_attr(tag, "viewBox").and_then(parse_viewbox),
    };
    if let Some((w, h)) = dims
        && let Some(dim) = picture_size(w, h)
    {
        fact(&mut p, "Picture", &dim);
    }

    Some(ctx.finish(p))
}

fn extract_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{name}=").to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(pos) = lower[from..].find(&needle) {
        let idx = from + pos;
        let prev = idx.checked_sub(1).and_then(|k| lower.as_bytes().get(k).copied());
        if prev.is_none_or(|b| b.is_ascii_whitespace()) {
            let rest = &tag[idx + needle.len()..];
            let q = *rest.as_bytes().first()?;
            if matches!(q, b'"' | b'\'') {
                let inner = &rest[1..];
                if let Some(end) = inner.find(q as char) {
                    return Some(&inner[..end]);
                }
            }
            return None;
        }
        from = idx + needle.len();
    }
    None
}

fn parse_svg_dim(v: &str) -> Option<u64> {
    let t = v.trim();
    if t.ends_with('%') {
        return None;
    }
    let num: String = t.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let f: f64 = num.parse().ok()?;
    (f.is_finite() && (1.0..=1_000_000.0).contains(&f)).then_some(f.round() as u64)
}

fn parse_viewbox(v: &str) -> Option<(u64, u64)> {
    let nums: Vec<f64> = v
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    if nums.len() != 4 {
        return None;
    }
    let (w, h) = (nums[2], nums[3]);
    if w.is_finite() && h.is_finite() && w >= 1.0 && h >= 1.0 && w <= 1_000_000.0 && h <= 1_000_000.0 {
        Some((w.round() as u64, h.round() as u64))
    } else {
        None
    }
}

fn extract_xml_tag(text: &str, tag: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start = lower.find(&open)?;
    let gt = text[start..].find('>')? + start + 1;
    let end = lower[gt..].find(&close)? + gt;
    let raw = text[gt..end].trim();
    if raw.is_empty() || raw.contains('<') {
        return None;
    }
    let clipped = if raw.len() > 200 { &raw[..raw.floor_char_boundary(200)] } else { raw };
    Some(
        clipped
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'"),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn svg_multibyte_cut_at_4096_and_title_clip_do_not_panic() {
        let mut svg = br#"<svg width="64" height="64"><title>"#.to_vec();
        svg.extend_from_slice("é".repeat(120).as_bytes());
        svg.extend_from_slice(b"</title>");
        svg.resize(4095, b' ');
        svg.extend_from_slice("é</svg>".as_bytes()); // splits multi-byte char right across 4096
        let p = crate::preview_bytes(&svg, 64).unwrap();
        assert!(!p.facts.is_empty());
    }

    #[test]
    fn ico_8bpp_palette_bounds_and_and_mask() {
        // 2x2 8bpp DIB with biClrUsed=2 and AND mask (pixel (0,0) transparent).
        let mut dib = vec![0u8; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib[8..12].copy_from_slice(&4i32.to_le_bytes()); // 2 * height
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&8u16.to_le_bytes());
        dib[32..36].copy_from_slice(&2u32.to_le_bytes());
        dib.extend_from_slice(&[0, 255, 0, 0, 255, 0, 0, 0]); // palette 0=green, 1=blue (BGR0)
        // XOR 2 bottom-up rows, stride=4 bytes each
        dib.extend_from_slice(&[0, 1, 0, 0]);
        dib.extend_from_slice(&[1, 0, 0, 0]);
        // AND mask 2 bottom-up rows, stride=4 bytes each (top row x=0 masked)
        dib.extend_from_slice(&[0, 0, 0, 0]);
        dib.extend_from_slice(&[0x80, 0, 0, 0]);

        let mut ico = vec![0u8; 6 + 16];
        ico[2..4].copy_from_slice(&1u16.to_le_bytes());
        ico[4..6].copy_from_slice(&1u16.to_le_bytes());
        ico[6] = 2;
        ico[7] = 2;
        ico[14..18].copy_from_slice(&(dib.len() as u32).to_le_bytes());
        ico[18..22].copy_from_slice(&22u32.to_le_bytes());
        ico.extend_from_slice(&dib);

        let p = crate::preview_bytes(&ico, 64).unwrap();
        let t = p.thumb.unwrap();
        assert_eq!(t.rgba[3], 0, "AND-masked pixel should be transparent");
        assert_eq!(t.rgba[7], 255);
    }
}
