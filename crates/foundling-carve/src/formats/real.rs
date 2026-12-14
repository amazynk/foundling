//! RealMedia (`.rm`, `.rmvb`, `.ra`): a `.RMF` header chunk, then sized
//! chunks (`PROP`, `MDPR`, `CONT`, `DATA`, `INDX`). `PROP` records where
//! the data and the first index begin, which must be where those chunks
//! are. The file ends after the last chunk. Named from `CONT`.

use super::foreign_header;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Real;

const MAX_LEN: u64 = 8 << 30;

impl Format for Real {
    fn name(&self) -> &'static str {
        "realmedia"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b".")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let size = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
        &h[..4] == b".RMF" && (18..=64).contains(&size) && h[8] == 0 && h[9] <= 1
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let mut pos = 0u64;
        let (mut data_off, mut index_off) = (None, None);
        let (mut data_at, mut index_at) = (None, None);
        let (mut video, mut title) = (false, None);
        let mut check = Check::StructureOk;
        while let Some(id) = r.array::<4>(start + pos).filter(|_| pos + 10 <= limit) {
            if !matches!(&id, b".RMF" | b"PROP" | b"MDPR" | b"CONT" | b"DATA" | b"INDX" | b"RMMD" | b"RJMD") {
                break;
            }
            let size = u64::from(r.u32be(start + pos + 4)?);
            if size < 10 || (pos == 0) != (&id == b".RMF") {
                return why::not(why::FAILED_VALIDATION);
            }
            if pos + size > limit {
                check = Check::DamagedFrom { intact: pos };
                pos = limit;
                break;
            }
            match &id {
                b"PROP" if size >= 50 => {
                    index_off = r.u32be(start + pos + 38).map(u64::from);
                    data_off = r.u32be(start + pos + 42).map(u64::from);
                }
                b"MDPR" => {
                    let d = r.bytes(start + pos, size.min(4096) as usize)?;
                    video |= d.windows(5).any(|w| w == b"video");
                }
                b"CONT" => title = content_title(&r.bytes(start + pos + 10, size.min(4096) as usize - 10)?),
                b"DATA" => {
                    data_at = data_at.or(Some(pos));
                    if let Some(at) = foreign_header(r, start + pos + 10, start + pos + size)
                        && check == Check::StructureOk
                    {
                        check = Check::DamagedFrom { intact: at - start };
                    }
                }
                b"INDX" => index_at = index_at.or(Some(pos)),
                _ => {}
            }
            pos += size;
        }
        let Some(data_at) = data_at else { return why::not(why::TRUNCATED) };
        if data_off.is_some_and(|o| o != data_at) {
            return why::not(why::FAILED_VALIDATION);
        }
        // An index the header points to that isn't there was lost.
        if let Some(i) = index_off.filter(|&i| i != 0)
            && index_at != Some(i)
            && check == Check::StructureOk
        {
            check = Check::DamagedFrom { intact: pos.min(i) };
        }
        let (ext, category) = if video { ("rm", Category::Video) } else { ("ra", Category::Audio) };
        let mut c = Carved::new(pos, ext, category, check);
        c.title = title;
        Some(c)
    }
}

/// `Author - Title` from a `CONT` chunk's body.
fn content_title(b: &[u8]) -> Option<String> {
    let field = |p: usize| -> Option<(String, usize)> {
        let n = usize::from(u16::from_be_bytes([*b.get(p)?, *b.get(p + 1)?]));
        let s = String::from_utf8_lossy(b.get(p + 2..p + 2 + n)?).trim().to_string();
        Some((s, p + 2 + n))
    };
    let (title, p) = field(0)?;
    let author = field(p).map(|f| f.0).unwrap_or_default();
    match (author.is_empty(), title.is_empty()) {
        (false, false) => Some(format!("{author} - {title}")),
        (true, false) => Some(title),
        (false, true) => Some(author),
        (true, true) => None,
    }
}
