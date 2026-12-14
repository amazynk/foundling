//! Apple ProRes in QuickTime (`apch`, `apcn`, `apcs`, `apco`, `ap4h`,
//! `ap4x`): one frame per sample, as SMPTE RDD 36 describes it. A frame
//! starts with its own size and the tag `icpf`, then a frame header (its
//! size, the picture's width and height, chroma format and interlace
//! mode), then one picture (two for interlaced video). Each picture header
//! gives the picture's size and a table of its slices' sizes, which must
//! add up exactly, and the pictures must fill the frame exactly: a strong
//! check that the bytes are this frame.

use super::video::{self, Au, NoAu, State};
use crate::Reader;

/// What the reference's frames look like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Learned {
    pub width: u16,
    pub height: u16,
    /// The frame header's chroma format and interlace mode byte.
    pub format: u8,
    pub max_au: u64,
}

impl Learned {
    fn au_bound(&self) -> u64 {
        self.max_au.saturating_mul(4).clamp(4 << 20, 512 << 20)
    }
}

/// The frame header at `at`.
struct Head {
    size: u64,
    width: u16,
    height: u16,
    format: u8,
    len: u64,
}

fn head(r: &Reader<'_>, at: u64, end: u64) -> Result<Head, NoAu> {
    if at.saturating_add(28) > end {
        return Err(NoAu::Cut);
    }
    let h = r.array::<28>(at).ok_or(NoAu::Cut)?;
    if &h[4..8] != b"icpf" {
        return Err(NoAu::Bad);
    }
    let size = u64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]]));
    let len = u64::from(u16::from_be_bytes([h[8], h[9]]));
    let chroma = h[20] >> 6;
    if len < 20 || size < 8 + len + 8 || h[11] > 1 || !matches!(chroma, 2 | 3) {
        return Err(NoAu::Bad);
    }
    Ok(Head {
        size,
        width: u16::from_be_bytes([h[16], h[17]]),
        height: u16::from_be_bytes([h[18], h[19]]),
        format: h[20],
        len,
    })
}

/// The frame at `at`, no further than `end`: its size, checked.
fn frame(r: &Reader<'_>, at: u64, end: u64, want: Option<&Learned>) -> Result<u64, NoAu> {
    let h = head(r, at, end)?;
    if let Some(l) = want {
        if (h.width, h.height, h.format) != (l.width, l.height, l.format) {
            return Err(NoAu::Mismatch);
        }
        if h.size > l.au_bound() {
            return Err(NoAu::Bad);
        }
    }
    let frame_end = at + h.size;
    let pictures = if (h.format >> 2) & 3 == 0 { 1 } else { 2 };
    let mut p = at + 8 + h.len;
    for _ in 0..pictures {
        // Picture header: its own size in bytes (top five bits), the
        // picture's size, the number of slices; then the slice sizes.
        if p + 8 > frame_end {
            return Err(NoAu::Bad);
        }
        if p + 8 > end {
            return Err(NoAu::Cut);
        }
        let ph = r.array::<8>(p).ok_or(NoAu::Cut)?;
        let ph_len = u64::from(ph[0] >> 3);
        let pic = u64::from(u32::from_be_bytes([ph[1], ph[2], ph[3], ph[4]]));
        let slices = u64::from(u16::from_be_bytes([ph[5], ph[6]]));
        if ph_len < 8 || slices == 0 || p + pic > frame_end || pic < ph_len + 2 * slices {
            return Err(NoAu::Bad);
        }
        let tab_at = p + ph_len;
        if tab_at + 2 * slices > end {
            return Err(NoAu::Cut);
        }
        let tab = r.bytes(tab_at, (2 * slices) as usize).ok_or(NoAu::Cut)?;
        let sum: u64 = tab.as_chunks::<2>().0.iter().map(|c| u64::from(u16::from_be_bytes(*c))).sum();
        if ph_len + 2 * slices + sum != pic {
            return Err(NoAu::Bad);
        }
        p += pic;
    }
    if p != frame_end {
        return Err(NoAu::Bad);
    }
    if frame_end > end {
        return Err(NoAu::Cut);
    }
    Ok(h.size)
}

pub(crate) fn picture(r: &Reader<'_>, at: u64, end: u64, l: &Learned, st: &State) -> Result<(Au, State), NoAu> {
    let size = frame(r, at, end, Some(l))?;
    Ok(video::plain(size, true, st))
}

/// Learn from the reference's frames: each exactly one sample, all with
/// the same picture size and format.
pub(crate) fn learn(r: &Reader<'_>, samples: &[(u64, u64)]) -> Option<Learned> {
    let mut l: Option<Learned> = None;
    for &(at, size) in samples {
        let end = at.checked_add(size)?;
        let h = head(r, at, end).ok()?;
        if frame(r, at, end, None).ok()? != size {
            return None;
        }
        match &mut l {
            None => l = Some(Learned { width: h.width, height: h.height, format: h.format, max_au: size }),
            Some(k) if (k.width, k.height, k.format) == (h.width, h.height, h.format) => {
                k.max_au = k.max_au.max(size);
            }
            Some(_) => return None,
        }
    }
    l
}

/// A frame may start at `q`.
pub(crate) fn quick(r: &Reader<'_>, q: u64) -> bool {
    r.array::<8>(q).is_some_and(|h| &h[4..8] == b"icpf" && u32::from_be_bytes([h[0], h[1], h[2], h[3]]) >= 36)
}
