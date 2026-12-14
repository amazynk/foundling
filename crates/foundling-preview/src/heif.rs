//! HEIF / HEIC / AVIF ISOBMFF previews.
//!
//! Reads the `ftyp` brands and top-level `meta` box (`pitm`, `iinf`, `iref`,
//! `iprp`/`ispe`, `iloc`, `idat`) to report image format and dimensions and
//! extract embedded JPEG thumbnails (`thmb` items or EXIF IFD1 thumbnails).

use std::collections::HashMap;

use crate::ctx::{Ctx, MAX_ITEMS, PICTURE_MAX, be16, be32, be64, fact, picture_size, with_picture};
use crate::{PictureSource, Preview};

const BRANDS: [&[u8; 4]; 8] = [b"heic", b"heix", b"hevc", b"hevx", b"mif1", b"msf1", b"avif", b"avis"];

pub(crate) fn is_heif(h: &[u8]) -> bool {
    // Only match actual HEIF/AVIF still-image major brands so MP4/MOV video
    // containers listing e.g. `hevc`/`mif1` in compatible brands aren't hijacked.
    h.len() >= 12 && &h[4..8] == b"ftyp" && BRANDS.iter().any(|b| b.as_slice() == &h[8..12])
}

#[derive(Debug, Clone, Copy)]
struct Bx {
    ty: [u8; 4],
    data: u64,
    end: u64,
}

fn read_box(ctx: &Ctx<'_>, off: u64, limit: u64) -> Option<Bx> {
    if off.checked_add(8)? > limit {
        return None;
    }
    let h = ctx.bytes(off, 8)?;
    let size = u64::from(be32(&h, 0)?);
    let ty: [u8; 4] = h[4..8].try_into().ok()?;
    let (data, end) = match size {
        0 => (off + 8, limit),
        1 => {
            let l = be64(&ctx.bytes(off + 8, 8)?, 0)?;
            if l < 16 {
                return None;
            }
            (off + 16, off.saturating_add(l))
        }
        s if s < 8 => return None,
        s => (off + 8, off + s),
    };
    let end = end.min(limit);
    (data <= end).then_some(Bx { ty, data, end })
}

#[derive(Debug, Clone)]
struct ItemLoc {
    method: u8,
    base: u64,
    extents: Vec<(u64, u64)>,
}

pub(crate) fn preview(ctx: &Ctx<'_>, head: &[u8]) -> Option<Preview> {
    if !is_heif(head) {
        return None;
    }
    let mut p = Preview::default();
    let label = format_label(head);
    fact(&mut p, "Format", label);

    // Walk top-level boxes looking for `meta`.
    let mut off = 0u64;
    let limit = ctx.size();
    let mut meta: Option<Bx> = None;
    for _ in 0..128 {
        if !ctx.step() || off >= limit {
            break;
        }
        let Some(b) = read_box(ctx, off, limit) else { break };
        if &b.ty == b"meta" {
            meta = Some(b);
            break;
        }
        if b.end <= off {
            break;
        }
        off = b.end;
    }

    let Some(meta_box) = meta else {
        return Some(ctx.finish(p));
    };

    // `meta` is a FullBox (4-byte version + flags).
    let mut meta_pos = meta_box.data.saturating_add(4);
    let mut primary_id: Option<u32> = None;
    let mut item_types: HashMap<u32, [u8; 4]> = HashMap::new();
    let mut thmb_refs: Vec<(u32, u32)> = Vec::new();
    let mut cdsc_refs: Vec<(u32, u32)> = Vec::new();
    let mut ispe_dims: HashMap<usize, (u32, u32)> = HashMap::new();
    let mut irot_angles: HashMap<usize, u8> = HashMap::new();
    let mut ipma_map: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut locs: HashMap<u32, ItemLoc> = HashMap::new();
    let mut idat: Option<(u64, u64)> = None;

    for _ in 0..MAX_ITEMS.min(256) {
        if !ctx.step() || meta_pos + 8 > meta_box.end {
            break;
        }
        let Some(child) = read_box(ctx, meta_pos, meta_box.end) else { break };
        match &child.ty {
            b"pitm" => primary_id = parse_pitm(ctx, &child),
            b"iinf" => parse_iinf(ctx, &child, &mut item_types),
            b"iref" => parse_iref(ctx, &child, &mut thmb_refs, &mut cdsc_refs),
            b"iprp" => parse_iprp(ctx, &child, &mut ispe_dims, &mut irot_angles, &mut ipma_map),
            b"iloc" => parse_iloc(ctx, &child, &mut locs),
            b"idat" => idat = Some((child.data, child.end - child.data)),
            _ => {}
        }
        if child.end <= meta_pos {
            break;
        }
        meta_pos = child.end;
    }

    let irot_for = |id: u32| -> Option<u8> {
        let angle = ipma_map.get(&id)?.iter().rev().find_map(|idx| irot_angles.get(idx).copied())?;
        // ISO 23008-12 `irot`: 0..=3 are 0°, 90° CCW (=270° CW / EXIF 8), 180° (EXIF 3), 270° CCW (=90° CW / EXIF 6).
        match angle & 3 {
            1 => Some(8),
            2 => Some(3),
            3 => Some(6),
            _ => None,
        }
    };
    let primary_irot = primary_id.and_then(irot_for);

    // Pre-scan Exif item orientation so primary dimensions and thumbnails agree.
    let mut exif_ids = Vec::new();
    for (from, to) in &cdsc_refs {
        if primary_id.is_none_or(|pid| *to == pid) && item_types.get(from) == Some(b"Exif") {
            exif_ids.push(*from);
        }
    }
    for (&id, ty) in &item_types {
        if ty == b"Exif" && !exif_ids.contains(&id) {
            exif_ids.push(id);
        }
    }
    let mut exif_orientation: Option<u8> = None;
    let mut exif_jpegs: Vec<Vec<u8>> = Vec::new();
    for id in exif_ids {
        if let Some(raw) = read_item_bytes(ctx, locs.get(&id), idat)
            && raw.len() > 12
        {
            let tiff_start = be32(&raw, 0).map(|d| 4usize.saturating_add(d as usize)).unwrap_or(4);
            let tiff_slice = raw.get(tiff_start..).or_else(|| raw.get(4..)).unwrap_or(&raw);
            if let Some(sum) = crate::tiff::summarize(tiff_slice) {
                if exif_orientation.is_none() {
                    exif_orientation = sum.orientation;
                }
                for j in sum.jpegs {
                    let s = j.offset as usize;
                    let e = s.saturating_add(j.len as usize);
                    if let Some(jbytes) = tiff_slice.get(s..e) {
                        exif_jpegs.push(jbytes.to_vec());
                    }
                }
            }
        }
    }
    let orientation = primary_irot.or(exif_orientation);

    // Picture dimensions from primary item's `ispe` property (adjusted for `irot`/EXIF 90°/270°),
    // or fallback to the largest `ispe` declared in `ipco`.
    let raw_dims = primary_id
        .and_then(|pid| ipma_map.get(&pid))
        .and_then(|props| props.iter().find_map(|idx| ispe_dims.get(idx).copied()))
        .or_else(|| ispe_dims.values().max_by_key(|&&(w, h)| u64::from(w) * u64::from(h)).copied());
    let dims = raw_dims.map(|(w, h)| if matches!(orientation, Some(5..=8)) { (h, w) } else { (w, h) });
    if let Some((w, h)) = dims
        && let Some(v) = picture_size(u64::from(w), u64::from(h))
    {
        fact(&mut p, "Picture", &v);
    }

    // Look for embedded thumbnail (`thmb` -> primary or standalone `jpeg`) or EXIF thumbnail.
    let mut candidates = Vec::new();
    for (from, to) in &thmb_refs {
        if primary_id.is_none_or(|pid| *to == pid) {
            candidates.push(*from);
        }
    }
    for (&id, ty) in &item_types {
        if ty == b"jpeg" && !candidates.contains(&id) {
            candidates.push(id);
        }
    }

    for id in candidates {
        if let Some(raw) = read_item_bytes(ctx, locs.get(&id), idat)
            && let Some(thumb) = ctx.picture_from_oriented(&raw, None, irot_for(id).or(orientation))
        {
            with_picture(&mut p, Some(thumb), PictureSource::Embedded);
            return Some(ctx.finish(p));
        }
    }

    for jbytes in exif_jpegs {
        if let Some(thumb) = ctx.picture_from_oriented(&jbytes, None, orientation) {
            with_picture(&mut p, Some(thumb), PictureSource::Embedded);
            return Some(ctx.finish(p));
        }
    }

    Some(ctx.finish(p))
}

fn format_label(h: &[u8]) -> &'static str {
    let major = h.get(8..12).unwrap_or(&[]);
    if matches!(major, b"avif" | b"avis") {
        return "AVIF image";
    }
    if matches!(major, b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx") {
        return "HEIC image";
    }
    let ftyp_end = be32(h, 0).map(|s| (s as usize).min(h.len())).unwrap_or(h.len());
    let mut off = 16usize;
    while off + 4 <= ftyp_end {
        if matches!(&h[off..off + 4], b"avif" | b"avis") {
            return "AVIF image";
        }
        if matches!(&h[off..off + 4], b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx") {
            return "HEIC image";
        }
        off += 4;
    }
    "HEIF image"
}

fn box_bytes(ctx: &Ctx<'_>, b: &Bx, max: usize) -> Option<Vec<u8>> {
    let len = (b.end - b.data).min(max as u64) as usize;
    ctx.bytes(b.data, len)
}

fn parse_pitm(ctx: &Ctx<'_>, b: &Bx) -> Option<u32> {
    let d = box_bytes(ctx, b, 16)?;
    let ver = *d.first()?;
    if ver == 0 { be16(&d, 4).map(u32::from) } else { be32(&d, 4) }
}

fn parse_iinf(ctx: &Ctx<'_>, b: &Bx, out: &mut HashMap<u32, [u8; 4]>) {
    let Some(hdr) = box_bytes(ctx, b, 8) else { return };
    let Some(&ver) = hdr.first() else { return };
    let (count, mut off) = if ver == 0 {
        let Some(c) = be16(&hdr, 4) else { return };
        (u32::from(c), b.data + 6)
    } else {
        let Some(c) = be32(&hdr, 4) else { return };
        (c, b.data + 8)
    };
    for _ in 0..count.min(256) {
        if !ctx.step() || off >= b.end {
            break;
        }
        let Some(infe) = read_box(ctx, off, b.end) else { break };
        if &infe.ty == b"infe"
            && let Some(d) = box_bytes(ctx, &infe, 32)
            && let Some(&iver) = d.first()
        {
            if iver == 2 && d.len() >= 12 {
                if let (Some(id), Ok(ty)) = (be16(&d, 4), d[8..12].try_into()) {
                    out.insert(u32::from(id), ty);
                }
            } else if iver >= 3
                && d.len() >= 14
                && let (Some(id), Ok(ty)) = (be32(&d, 4), d[10..14].try_into())
            {
                out.insert(id, ty);
            }
        }
        if infe.end <= off {
            break;
        }
        off = infe.end;
    }
}

fn parse_iref(ctx: &Ctx<'_>, b: &Bx, thmb: &mut Vec<(u32, u32)>, cdsc: &mut Vec<(u32, u32)>) {
    let Some(hdr) = box_bytes(ctx, b, 4) else { return };
    let Some(&ver) = hdr.first() else { return };
    let mut off = b.data + 4;
    let id_size = if ver == 0 { 2usize } else { 4usize };
    for _ in 0..128 {
        if !ctx.step() || off >= b.end {
            break;
        }
        let Some(rb) = read_box(ctx, off, b.end) else { break };
        if (&rb.ty == b"thmb" || &rb.ty == b"cdsc")
            && let Some(d) = box_bytes(ctx, &rb, 64)
            && let Some(from) = read_id(&d, 0, id_size)
            && let Some(count) = be16(&d, id_size)
        {
            let mut pos = id_size + 2;
            for _ in 0..count.min(16) {
                let Some(to) = read_id(&d, pos, id_size) else { break };
                if &rb.ty == b"thmb" {
                    thmb.push((from, to));
                } else {
                    cdsc.push((from, to));
                }
                pos += id_size;
            }
        }
        if rb.end <= off {
            break;
        }
        off = rb.end;
    }
}

fn parse_iprp(
    ctx: &Ctx<'_>,
    b: &Bx,
    ispe_dims: &mut HashMap<usize, (u32, u32)>,
    irot_angles: &mut HashMap<usize, u8>,
    ipma_map: &mut HashMap<u32, Vec<usize>>,
) {
    let mut off = b.data;
    for _ in 0..64 {
        if !ctx.step() || off >= b.end {
            break;
        }
        let Some(cb) = read_box(ctx, off, b.end) else { break };
        if &cb.ty == b"ipco" {
            let mut po = cb.data;
            let mut idx = 1usize;
            while po + 8 <= cb.end && idx <= 256 && ctx.step() {
                let Some(pb) = read_box(ctx, po, cb.end) else { break };
                if &pb.ty == b"ispe"
                    && let Some(d) = box_bytes(ctx, &pb, 12)
                    && let (Some(w), Some(h)) = (be32(&d, 4), be32(&d, 8))
                    && w > 0
                    && h > 0
                {
                    ispe_dims.insert(idx, (w, h));
                } else if &pb.ty == b"irot"
                    && let Some(d) = box_bytes(ctx, &pb, 1)
                    && let Some(&angle) = d.first()
                {
                    irot_angles.insert(idx, angle & 0x03);
                }
                if pb.end <= po {
                    break;
                }
                po = pb.end;
                idx += 1;
            }
        } else if &cb.ty == b"ipma"
            && let Some(d) = box_bytes(ctx, &cb, 4096)
            && d.len() >= 8
        {
            let ver = d[0];
            let flags = d[3];
            let essential_long = (flags & 1) != 0;
            let entry_count = be32(&d, 4).unwrap_or(0).min(256);
            let mut pos = 8usize;
            let stride = if essential_long { 2usize } else { 1usize };
            for _ in 0..entry_count {
                let item_id = if ver < 1 {
                    let v = be16(&d, pos).map(u32::from);
                    pos += 2;
                    v
                } else {
                    let v = be32(&d, pos);
                    pos += 4;
                    v
                };
                let (Some(item_id), Some(&assoc_count)) = (item_id, d.get(pos)) else { break };
                pos += 1;
                let Some(next_pos) = pos.checked_add(usize::from(assoc_count) * stride) else {
                    break;
                };
                if next_pos > d.len() {
                    break;
                }
                let entry = ipma_map.entry(item_id).or_default();
                for ai in 0..usize::from(assoc_count).min(32) {
                    let p = pos + ai * stride;
                    if essential_long {
                        let Some(raw) = be16(&d, p) else { break };
                        entry.push(usize::from(raw & 0x7FFF));
                    } else {
                        let Some(&raw) = d.get(p) else { break };
                        entry.push(usize::from(raw & 0x7F));
                    }
                }
                pos = next_pos;
            }
        }
        if cb.end <= off {
            break;
        }
        off = cb.end;
    }
}

fn parse_iloc(ctx: &Ctx<'_>, b: &Bx, out: &mut HashMap<u32, ItemLoc>) {
    let Some(d) = box_bytes(ctx, b, 16_384) else { return };
    if d.len() < 8 {
        return;
    }
    let ver = d[0];
    let offset_sz = usize::from(d[4] >> 4);
    let len_sz = usize::from(d[4] & 0x0F);
    let base_sz = usize::from(d[5] >> 4);
    let idx_sz = if matches!(ver, 1 | 2) { usize::from(d[5] & 0x0F) } else { 0 };
    if ![0, 4, 8].contains(&offset_sz)
        || ![0, 4, 8].contains(&len_sz)
        || ![0, 4, 8].contains(&base_sz)
        || ![0, 4, 8].contains(&idx_sz)
    {
        return;
    }
    let (item_count, mut pos) = if ver < 2 {
        (be16(&d, 6).map(u32::from).unwrap_or(0), 8usize)
    } else if d.len() >= 10 {
        (be32(&d, 6).unwrap_or(0), 10usize)
    } else {
        return;
    };

    for _ in 0..item_count.min(256) {
        let item_id = if ver < 2 {
            let v = be16(&d, pos).map(u32::from);
            pos += 2;
            v
        } else {
            let v = be32(&d, pos);
            pos += 4;
            v
        };
        let Some(item_id) = item_id else { break };
        let method = if matches!(ver, 1 | 2) {
            let Some(m) = be16(&d, pos) else { break };
            pos += 2;
            (m & 0x0F) as u8
        } else {
            0
        };
        // Skip data_reference_index (2 bytes).
        if pos + 2 > d.len() {
            break;
        }
        pos += 2;
        let Some(base) = read_var(&d, pos, base_sz) else { break };
        pos += base_sz;
        let Some(ext_count) = be16(&d, pos) else { break };
        pos += 2;
        let ext_stride = idx_sz + offset_sz + len_sz;
        let Some(ext_end) = usize::from(ext_count).checked_mul(ext_stride).and_then(|n| pos.checked_add(n)) else {
            break;
        };
        if ext_end > d.len() {
            break;
        }
        let mut extents = Vec::with_capacity(usize::from(ext_count).min(16));
        for ei in 0..usize::from(ext_count).min(16) {
            let p = pos + ei * ext_stride;
            let Some(eo) = read_var(&d, p + idx_sz, offset_sz) else { break };
            let Some(el) = read_var(&d, p + idx_sz + offset_sz, len_sz) else { break };
            extents.push((eo, el));
        }
        pos = ext_end;
        if !extents.is_empty() && usize::from(ext_count) <= 16 && matches!(method, 0 | 1) {
            out.insert(item_id, ItemLoc { method, base, extents });
        }
    }
}

fn read_item_bytes(ctx: &Ctx<'_>, loc: Option<&ItemLoc>, idat: Option<(u64, u64)>) -> Option<Vec<u8>> {
    let loc = loc?;
    if loc.extents.is_empty() {
        return None;
    }
    let mut total = 0u64;
    for &(_, el) in &loc.extents {
        if el == 0 {
            continue;
        }
        total = total.checked_add(el)?;
        if total > PICTURE_MAX {
            return None;
        }
    }
    if total == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(total as usize);
    for &(eo, el) in &loc.extents {
        if el == 0 {
            continue;
        }
        let off = match loc.method {
            0 => loc.base.checked_add(eo)?,
            1 => {
                let (idat_off, idat_len) = idat?;
                let rel = loc.base.checked_add(eo)?;
                if rel.saturating_add(el) > idat_len {
                    return None;
                }
                idat_off.checked_add(rel)?
            }
            _ => return None,
        };
        out.extend_from_slice(&ctx.bytes(off, el as usize)?);
    }
    Some(out)
}

fn read_id(d: &[u8], off: usize, size: usize) -> Option<u32> {
    if size == 2 { be16(d, off).map(u32::from) } else { be32(d, off) }
}

fn read_var(d: &[u8], off: usize, size: usize) -> Option<u64> {
    match size {
        0 => Some(0),
        4 => be32(d, off).map(u64::from),
        8 => be64(d, off),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mp4_video_with_hevc_compatible_brand_is_not_hijacked_as_heif() {
        let mut ftyp = vec![0u8; 24];
        ftyp[..4].copy_from_slice(&24u32.to_be_bytes());
        ftyp[4..8].copy_from_slice(b"ftyp");
        ftyp[8..12].copy_from_slice(b"mp42");
        ftyp[16..20].copy_from_slice(b"isom");
        ftyp[20..24].copy_from_slice(b"hevc");
        assert!(!is_heif(&ftyp));

        let mut qt = ftyp.clone();
        qt[8..12].copy_from_slice(b"qt  ");
        qt[20..24].copy_from_slice(b"heic");
        assert!(!is_heif(&qt));

        let mut heic = ftyp;
        heic[8..12].copy_from_slice(b"heic");
        assert!(is_heif(&heic));
    }
}
