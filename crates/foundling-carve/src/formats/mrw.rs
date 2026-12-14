//! Minolta/Konica Minolta MRW: a header of blocks (`PRD` picture
//! dimensions, `TTW` a TIFF with the camera and date, `WBG`, `RIF`, `PAD`),
//! then the sensor data, whose size follows from `PRD`: rows times columns
//! at 12 bits packed or 16 bits per pixel.

use super::foreign_header;
use crate::tiff;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Mrw;

const MAX_LEN: u64 = 256 << 20;

impl Format for Mrw {
    fn name(&self) -> &'static str {
        "mrw"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        &h[..4] == b"\0MRM" && &h[8..12] == b"\0PRD" && u32::from_be_bytes([h[12], h[13], h[14], h[15]]) == 24
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let data = 8 + u64::from(r.u32be(start + 4)?);
        if data > 1 << 20 {
            return why::not(why::FAILED_VALIDATION);
        }
        let mut pos = 8u64;
        let mut raw = None;
        let mut info = None;
        while pos + 8 <= data {
            let id = r.array::<4>(start + pos)?;
            let len = u64::from(r.u32be(start + pos + 4)?);
            if id[0] != 0 || !id[1..].iter().all(u8::is_ascii_uppercase) || pos + 8 + len > data {
                return why::not(why::FAILED_VALIDATION);
            }
            match &id[1..] {
                b"PRD" => {
                    let p = r.bytes(start + pos + 8, 24)?;
                    let rows = u64::from(u16::from_be_bytes([p[8], p[9]]));
                    let cols = u64::from(u16::from_be_bytes([p[10], p[11]]));
                    let bits = match (p[16], p[17]) {
                        (12, 12) => 12,
                        (12 | 16, 16) => 16,
                        _ => return why::not(why::FAILED_VALIDATION),
                    };
                    raw = Some(rows * cols * bits / 8);
                }
                b"TTW" if len <= 1 << 20 => {
                    let t = r.bytes(start + pos + 8, len as usize)?;
                    info = tiff::parse(&t[..], len);
                }
                _ => {}
            }
            pos += 8 + len;
        }
        let Some(raw) = raw.filter(|&n| n > 0) else { return why::not(why::FAILED_VALIDATION) };
        let end = data + raw;
        if end > MAX_LEN {
            return why::not(why::FAILED_VALIDATION);
        }
        let mut c = if end > avail {
            Carved::new(avail, "mrw", Category::RawPhoto, Check::DamagedFrom { intact: avail })
        } else {
            let check = match foreign_header(r, start + data, start + end) {
                Some(at) => Check::DamagedFrom { intact: at - start },
                None => Check::StructureOk,
            };
            Carved::new(end, "mrw", Category::RawPhoto, check)
        };
        if let Some(i) = info {
            c.taken = i.date_original.or(i.date);
            c.camera = i.camera();
        }
        Some(c)
    }
}
