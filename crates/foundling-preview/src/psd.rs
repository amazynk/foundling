//! Adobe Photoshop PSD (`8BPS` v1) and PSB (`8BPS` v2) previews.
//!
//! Extracts embedded JPEG thumbnails from Image Resources (`1036` / `1033`)
//! first, and falls back to decoding small merged 8-bit Grayscale / RGB / CMYK
//! composite planes (Raw or PackBits RLE) within the crate's safety caps.

use image::DynamicImage;

use crate::ctx::{Ctx, PICTURE_MAX, READ_BUDGET, be16, be32, be64, fact, picture_size, with_picture};
use crate::{DAMAGE_GREY, MAX_FILE, MAX_PIXELS, MAX_SIDE, PictureSource, Preview};

const MAGIC: &[u8; 4] = b"8BPS";
const RES_SIG: &[u8; 4] = b"8BIM";
const RES_THUMB_4: u16 = 1033;
const RES_THUMB_5: u16 = 1036;
const MAX_COMPOSITE_BYTES: usize = 32 << 20;

pub(crate) fn is_psd(h: &[u8]) -> bool {
    h.len() >= 26 && &h[..4] == MAGIC && matches!(be16(h, 4), Some(1 | 2))
}

struct Header {
    version: u16,
    channels: u16,
    height: u32,
    width: u32,
    depth: u16,
    color_mode: u16,
}

fn parse_header(h: &[u8]) -> Option<Header> {
    if !is_psd(h) {
        return None;
    }
    let version = be16(h, 4)?;
    let channels = be16(h, 12)?;
    let height = be32(h, 14)?;
    let width = be32(h, 18)?;
    let depth = be16(h, 22)?;
    let color_mode = be16(h, 24)?;

    let max_dim = if version == 1 { 30_000 } else { 300_000 };
    if !(1..=56).contains(&channels)
        || height == 0
        || width == 0
        || height > max_dim
        || width > max_dim
        || !matches!(depth, 1 | 8 | 16 | 32)
        || color_mode > 9
    {
        return None;
    }
    Some(Header { version, channels, height, width, depth, color_mode })
}

pub(crate) fn preview(ctx: &Ctx<'_>, max_side: u32) -> Option<Preview> {
    let head = ctx.bytes(0, 34)?;
    let hdr = parse_header(&head)?;

    let mut p = Preview::default();
    fact(&mut p, "Format", if hdr.version == 2 { "Photoshop PSB" } else { "Photoshop PSD" });
    if let Some(dim) = picture_size(u64::from(hdr.width), u64::from(hdr.height)) {
        fact(&mut p, "Picture", &dim);
    }

    let color_len = u64::from(be32(&head, 26)?);
    let res_len_off = 30u64.checked_add(color_len)?;
    if res_len_off + 4 > ctx.size() {
        return Some(ctx.finish(p));
    }
    let res_len_bytes = ctx.bytes(res_len_off, 4)?;
    let res_len = u64::from(be32(&res_len_bytes, 0)?);
    let res_start = res_len_off + 4;
    let res_end = res_start.saturating_add(res_len).min(ctx.size());

    // 1. Scan Image Resource Blocks for embedded JPEG thumbnail (prefer 1036 RGB over 1033 BGR).
    if let Some(thumb) = find_resource_thumb(ctx, res_start, res_end, max_side) {
        with_picture(&mut p, Some(thumb), PictureSource::Embedded);
        return Some(ctx.finish(p));
    }

    // 2. Fallback: merged composite image section when 8-bit & within caps.
    if res_len_off + 4 + res_len + 8 <= ctx.size()
        && let Some(thumb) = decode_merged_composite(ctx, &hdr, res_end, max_side, &mut p)
    {
        with_picture(&mut p, Some(thumb), PictureSource::Image);
    }

    Some(ctx.finish(p))
}

fn find_resource_thumb(ctx: &Ctx<'_>, start: u64, end: u64, max_side: u32) -> Option<crate::Thumb> {
    let mut off = start;
    let mut count = 0usize;
    let mut bgr_1033: Option<(u64, u64)> = None;
    while off.checked_add(12).is_some_and(|e| e <= end) && count < 512 && ctx.step() {
        count += 1;
        let hdr = ctx.bytes(off, 8)?;
        if &hdr[..4] != RES_SIG {
            break;
        }
        let id = be16(&hdr, 4)?;
        let plen = u64::from(hdr[6]);
        let name_padded = (1 + plen + 1) & !1;
        let size_off = off.checked_add(6)?.checked_add(name_padded)?;
        let sb = ctx.bytes(size_off, 4)?;
        let data_len = u64::from(be32(&sb, 0)?);
        let data_off = size_off.checked_add(4)?;
        let data_end = data_off.saturating_add(data_len);
        if data_end > end {
            break;
        }
        if matches!(id, RES_THUMB_5 | RES_THUMB_4)
            && data_len > 28
            && let Some(th) = ctx.bytes(data_off, 28)
            && be32(&th, 0) == Some(1)
        {
            let joff = data_off + 28;
            let jlen = data_len - 28;
            if id == RES_THUMB_5 {
                if let Some(pic) = ctx.picture(joff, jlen) {
                    return Some(pic);
                }
            } else if bgr_1033.is_none() {
                bgr_1033 = Some((joff, jlen));
            }
        }
        let padded = data_len.checked_add(1)? & !1;
        let next = data_off.checked_add(padded)?;
        if next <= off {
            break;
        }
        off = next;
    }
    if let Some((joff, jlen)) = bgr_1033
        && jlen <= PICTURE_MAX
        && let Some(raw) = ctx.bytes(joff, jlen as usize)
        && let Ok(img) = image::load_from_memory_with_format(&raw, image::ImageFormat::Jpeg)
    {
        // Resource ID 1033 (Photoshop 4.0) stores JPEG channels in BGR order.
        let mut rgb = img.into_rgb8();
        for p in rgb.pixels_mut() {
            p.0.swap(0, 2);
        }
        return Some(crate::finish(DynamicImage::ImageRgb8(rgb), None, None, max_side));
    }
    None
}

fn decode_merged_composite(
    ctx: &Ctx<'_>,
    hdr: &Header,
    res_end: u64,
    max_side: u32,
    p: &mut Preview,
) -> Option<crate::Thumb> {
    if hdr.depth != 8 || !matches!(hdr.color_mode, 1 | 3 | 4) {
        return None;
    }
    if hdr.width > MAX_SIDE || hdr.height > MAX_SIDE {
        return None;
    }
    let pixels = u64::from(hdr.width) * u64::from(hdr.height);
    if pixels == 0 || pixels > MAX_PIXELS {
        return None;
    }
    let need_planes = match hdr.color_mode {
        1 => 1usize,
        3 => 3usize,
        4 => 4usize,
        _ => return None,
    };
    if usize::from(hdr.channels) < need_planes {
        return None;
    }
    if ctx.size() > MAX_FILE {
        return None;
    }

    let (layer_len, layer_hdr_size) = if hdr.version == 2 {
        let b = ctx.bytes(res_end, 8)?;
        (be64(&b, 0)?, 8u64)
    } else {
        let b = ctx.bytes(res_end, 4)?;
        (u64::from(be32(&b, 0)?), 4u64)
    };
    let comp_off = res_end.checked_add(layer_hdr_size)?.checked_add(layer_len)?;
    if comp_off + 2 > ctx.size() {
        return None;
    }
    let comp_bytes = ctx.bytes(comp_off, 2)?;
    let comp = be16(&comp_bytes, 0)?;

    let w = hdr.width as usize;
    let h = hdr.height as usize;
    let row_bytes = w;
    let plane_px = w.checked_mul(h)?;
    let total_mem = plane_px.checked_mul(need_planes.checked_add(4)?)?;
    if total_mem > MAX_COMPOSITE_BYTES {
        return None;
    }
    let total_rows = usize::from(hdr.channels).checked_mul(h)?;

    let mut damaged_row: Option<u32> = None;

    let planes = match comp {
        0 => {
            // Raw planar channel data.
            let need_bytes = need_planes.checked_mul(plane_px)?;
            if need_bytes > READ_BUDGET as usize {
                return None;
            }
            let raw = ctx.head(comp_off + 2, need_bytes);
            if raw.len() < need_bytes {
                ctx.mark_damaged();
                p.damaged = true;
                damaged_row = Some(0);
            }
            let mut pbuf = vec![vec![0u8; plane_px]; need_planes];
            for (c, plane) in pbuf.iter_mut().enumerate() {
                let start = c * plane_px;
                let end = start + plane_px;
                if let Some(slice) = raw.get(start..end.min(raw.len())) {
                    plane[..slice.len()].copy_from_slice(slice);
                }
            }
            pbuf
        }
        1 => {
            // PackBits RLE: row byte counts followed by row payloads.
            let count_sz = if hdr.version == 2 { 4usize } else { 2usize };
            let counts_bytes = total_rows.checked_mul(count_sz)?;
            if counts_bytes > READ_BUDGET as usize {
                return None;
            }
            let counts_buf = ctx.bytes(comp_off + 2, counts_bytes)?;
            let mut row_lens = Vec::with_capacity(total_rows);
            for i in 0..total_rows {
                let l = if hdr.version == 2 {
                    be32(&counts_buf, i * 4)? as usize
                } else {
                    usize::from(be16(&counts_buf, i * 2)?)
                };
                if l > row_bytes * 2 + 64 {
                    return None;
                }
                row_lens.push(l);
            }
            let data_start = comp_off + 2 + counts_bytes as u64;
            let mut need_rle_bytes = 0usize;
            for &l in row_lens.iter().take(need_planes * h) {
                need_rle_bytes = need_rle_bytes.checked_add(l)?;
            }
            if need_rle_bytes > READ_BUDGET as usize {
                return None;
            }
            let rle = ctx.head(data_start, need_rle_bytes);
            if rle.len() < need_rle_bytes {
                ctx.mark_damaged();
                p.damaged = true;
                damaged_row = Some(0);
            }
            let mut pbuf = vec![vec![0u8; plane_px]; need_planes];
            let mut pos = 0usize;
            for (c, plane) in pbuf.iter_mut().enumerate() {
                for y in 0..h {
                    let rlen = *row_lens.get(c * h + y)?;
                    let Some(next_pos) = pos.checked_add(rlen) else {
                        damaged_row.get_or_insert(0);
                        ctx.mark_damaged();
                        p.damaged = true;
                        break;
                    };
                    let Some(src_row) = rle.get(pos..next_pos) else {
                        damaged_row.get_or_insert(0);
                        ctx.mark_damaged();
                        p.damaged = true;
                        break;
                    };
                    pos = next_pos;
                    let dst = &mut plane[y * w..(y + 1) * w];
                    decode_packbits_row(src_row, dst);
                }
            }
            pbuf
        }
        _ => return None,
    };

    let mut rgba = vec![0u8; w * h * 4];
    for idx in 0..(w * h) {
        let px = match hdr.color_mode {
            1 => {
                let g = planes[0][idx];
                [g, g, g, 255]
            }
            3 => [planes[0][idx], planes[1][idx], planes[2][idx], 255],
            4 => {
                // PSD CMYK is inverted (255 = no ink, 0 = full ink).
                let c = 255 - u16::from(planes[0][idx]);
                let m = 255 - u16::from(planes[1][idx]);
                let y = 255 - u16::from(planes[2][idx]);
                let k = 255 - u16::from(planes[3][idx]);
                let r = ((255 - c) * (255 - k) / 255) as u8;
                let g = ((255 - m) * (255 - k) / 255) as u8;
                let b = ((255 - y) * (255 - k) / 255) as u8;
                [r, g, b, 255]
            }
            _ => [DAMAGE_GREY[0], DAMAGE_GREY[1], DAMAGE_GREY[2], 255],
        };
        rgba[idx * 4..idx * 4 + 4].copy_from_slice(&px);
    }

    let img = DynamicImage::ImageRgba8(image::RgbaImage::from_raw(hdr.width, hdr.height, rgba)?);
    Some(crate::finish(img, damaged_row, None, max_side))
}

fn decode_packbits_row(src: &[u8], dst: &mut [u8]) {
    let mut i = 0usize;
    let mut o = 0usize;
    while i < src.len() && o < dst.len() {
        let n = src[i] as i8;
        i += 1;
        if n >= 0 {
            let count = (n as usize) + 1;
            let take = count.min(src.len() - i).min(dst.len() - o);
            dst[o..o + take].copy_from_slice(&src[i..i + take]);
            i += take;
            o += take;
        } else if n != -128 {
            let count = ((-(n as i16)) as usize) + 1;
            let Some(&val) = src.get(i) else { break };
            i += 1;
            let take = count.min(dst.len() - o);
            dst[o..o + take].fill(val);
            o += take;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn psd_1033_thumb_swaps_bgr_to_rgb_and_huge_dims_reject_before_alloc() {
        // Huge 16000x16000 CMYK claim must return None cleanly without allocating 320+ MiB.
        let mut huge = vec![0u8; 64];
        huge[..4].copy_from_slice(b"8BPS");
        huge[4..6].copy_from_slice(&1u16.to_be_bytes());
        huge[12..14].copy_from_slice(&4u16.to_be_bytes());
        huge[14..18].copy_from_slice(&16_000u32.to_be_bytes());
        huge[18..22].copy_from_slice(&16_000u32.to_be_bytes());
        huge[22..24].copy_from_slice(&8u16.to_be_bytes());
        huge[24..26].copy_from_slice(&4u16.to_be_bytes());
        assert!(crate::preview_bytes(&huge, 64).is_some_and(|p| p.thumb.is_none()));

        // Encode solid blue JPEG -> in 1033 BGR resource this represents red!
        let blue = image::RgbImage::from_pixel(16, 16, image::Rgb([0, 0, 255]));
        let mut jpeg = Vec::new();
        DynamicImage::ImageRgb8(blue).write_to(&mut Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).unwrap();

        let mut res = Vec::new();
        res.extend_from_slice(b"8BIM");
        res.extend_from_slice(&1033u16.to_be_bytes());
        res.extend_from_slice(&[0u8, 0]);
        res.extend_from_slice(&((28 + jpeg.len()) as u32).to_be_bytes());
        res.extend_from_slice(&1u32.to_be_bytes());
        res.extend([0u8; 24]);
        res.extend_from_slice(&jpeg);
        if res.len() % 2 == 1 {
            res.push(0);
        }

        let mut psd = vec![0u8; 26];
        psd[..4].copy_from_slice(b"8BPS");
        psd[4..6].copy_from_slice(&1u16.to_be_bytes());
        psd[12..14].copy_from_slice(&3u16.to_be_bytes());
        psd[14..18].copy_from_slice(&16u32.to_be_bytes());
        psd[18..22].copy_from_slice(&16u32.to_be_bytes());
        psd[22..24].copy_from_slice(&8u16.to_be_bytes());
        psd[24..26].copy_from_slice(&3u16.to_be_bytes());
        psd.extend_from_slice(&0u32.to_be_bytes());
        psd.extend_from_slice(&(res.len() as u32).to_be_bytes());
        psd.extend_from_slice(&res);
        psd.extend_from_slice(&0u32.to_be_bytes());

        let prev = crate::preview_bytes(&psd, 64).unwrap();
        let t = prev.thumb.unwrap();
        assert!(t.rgba[0] > 200 && t.rgba[2] < 50, "expected red after BGR->RGB swap, got {:?}", &t.rgba[..4]);
    }
}
