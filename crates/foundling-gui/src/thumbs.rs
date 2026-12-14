//! Thumbnail pixels: marking damage and turning them into Slint images.

use foundling_api::Thumbnail;

/// Grey stripes, like a cut-off JPEG shows, from the first missing row down.
pub fn mark_damage(t: &mut Thumbnail) {
    let Some(from) = t.damaged_from_row else { return };
    let w = t.width as usize;
    for y in from..t.height {
        let c: u8 = if (y / 3) % 2 == 0 { 0x8a } else { 0x96 };
        let start = y as usize * w * 4;
        let Some(row) = t.rgba.get_mut(start..start + w * 4) else { return };
        for px in row.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[c, c.wrapping_add(5), c.wrapping_add(6), 255]);
        }
    }
}

/// Whether the pixel buffer matches the stated size.
pub fn valid(t: &Thumbnail) -> bool {
    t.width > 0
        && t.height > 0
        && t.width <= 4096
        && t.height <= 4096
        && t.rgba.len() == (t.width * t.height * 4) as usize
}

pub fn to_image(mut t: Thumbnail) -> Option<slint::Image> {
    if !valid(&t) {
        return None;
    }
    mark_damage(&mut t);
    let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&t.rgba, t.width, t.height);
    Some(slint::Image::from_rgba8(buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundling_api::ItemId;

    #[test]
    fn damage_is_painted_from_the_first_missing_row() {
        let mut t = Thumbnail { item: ItemId(0), width: 2, height: 4, rgba: vec![255; 32], damaged_from_row: Some(2) };
        assert!(valid(&t));
        mark_damage(&mut t);
        assert_eq!(&t.rgba[..16], &[255; 16]);
        assert_eq!(t.rgba[16], 0x8a);
        assert_eq!(t.rgba[31], 255);
    }

    #[test]
    fn bad_sizes_are_rejected() {
        let t = Thumbnail { item: ItemId(0), width: 2, height: 4, rgba: vec![0; 3], damaged_from_row: Some(99) };
        assert!(!valid(&t));
        assert!(to_image(t).is_none());
    }
}
