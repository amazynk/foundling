//! AAC frames as MP4/MOV store them: raw `raw_data_block()`s (ISO/IEC
//! 14496-3, 4.4.2), one per sample, with no sync word and no length.
//!
//! A frame's length can't be read from it without decoding the Huffman
//! coded spectrum, which Foundling doesn't do. What can be checked without
//! decoding is how a frame *starts* and *ends*:
//!
//! - **Start.** Some encoders begin a frame with a data stream element
//!   (`DSE`) or a fill element (`FIL`): these carry their own length and
//!   are stepped over, and only if the reference's frames start that way.
//!   The first element after them is the one the channel layout calls for
//!   (`SCE` for mono, `CPE` for stereo) with the encoder's instance tag;
//!   then `ics_info` (a reserved bit that is 0, a window sequence, a
//!   `max_sfb` no larger than the sampling rate allows, no prediction in
//!   AAC-LC), the M/S mask mode (3 is reserved), the global gain, and the
//!   section data, whose section lengths must add up to exactly `max_sfb`
//!   with no reserved codebook. Window shape, common window and M/S mode
//!   must be ones the reference's frames use.
//! - **End.** A frame ends with the `END` element (`111`) and zero bits up
//!   to the byte boundary.
//!
//! The audio between two video chunks (whose positions the video gives
//! exactly) is then split where both checks pass, only if exactly one way
//! of splitting it fits (see [`split`]).

use super::bits::Bits;

/// The `AudioSpecificConfig` fields that matter here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Config {
    pub object_type: u32,
    /// The core (AAC) sampling frequency index.
    pub freq_index: u32,
    pub channels: u32,
}

/// The `AudioSpecificConfig` inside an `esds` box's payload (after its
/// version and flags).
pub(crate) fn config_from_esds(esds: &[u8]) -> Option<Config> {
    let d = esds.get(4..)?;
    let mut at = 0usize;
    // ES_Descriptor
    let (tag, len, body) = descriptor(d, at)?;
    if tag != 3 {
        return None;
    }
    let es_end = body.checked_add(len)?.min(d.len());
    at = body + 2;
    let flags = *d.get(at)?;
    at += 1;
    if flags & 0x80 != 0 {
        at += 2;
    }
    if flags & 0x40 != 0 {
        at += 1 + usize::from(*d.get(at)?);
    }
    if flags & 0x20 != 0 {
        at += 2;
    }
    // DecoderConfigDescriptor
    while at < es_end {
        let (tag, len, body) = descriptor(d, at)?;
        if tag == 4 {
            if *d.get(body)? != 0x40 {
                return None; // not MPEG-4 audio
            }
            let mut p = body + 13;
            let end = body.checked_add(len)?.min(d.len());
            while p < end {
                let (tag, len, b) = descriptor(d, p)?;
                if tag == 5 {
                    return audio_specific_config(d.get(b..b.checked_add(len)?)?);
                }
                p = b.checked_add(len)?;
            }
            return None;
        }
        at = body.checked_add(len)?;
    }
    None
}

/// A descriptor at `at`: tag, length, where its body starts.
fn descriptor(d: &[u8], at: usize) -> Option<(u8, usize, usize)> {
    let tag = *d.get(at)?;
    let mut len = 0usize;
    let mut p = at + 1;
    for _ in 0..4 {
        let b = *d.get(p)?;
        p += 1;
        len = (len << 7) | usize::from(b & 0x7F);
        if b & 0x80 == 0 {
            return Some((tag, len, p));
        }
    }
    None
}

fn audio_specific_config(c: &[u8]) -> Option<Config> {
    let mut b = Bits::new(c);
    let object = |b: &mut Bits<'_>| -> Option<u32> {
        let t = b.u(5)?;
        if t == 31 { Some(32 + b.u(6)?) } else { Some(t) }
    };
    let freq = |b: &mut Bits<'_>| -> Option<u32> {
        let i = b.u(4)?;
        if i == 15 {
            b.u(24)?;
            None // an explicit rate: no standard band table
        } else {
            Some(i)
        }
    };
    let mut object_type = object(&mut b)?;
    let mut freq_index = freq(&mut b)?;
    let channels = b.u(4)?;
    if matches!(object_type, 5 | 29) {
        // HE-AAC: the extension's rate, then the core's object type.
        let _ = freq(&mut b)?;
        object_type = object(&mut b)?;
        let _ = &mut freq_index;
    }
    (object_type == 2 && (1..=2).contains(&channels) && freq_index < 12).then_some(Config {
        object_type,
        freq_index,
        channels,
    })
}

/// Scale factor bands for long and short windows, by sampling frequency
/// index (14496-3, 4.5.4).
fn num_swb(freq_index: u32) -> (u32, u32) {
    match freq_index {
        0 | 1 => (41, 12),
        2 => (47, 12),
        3 | 4 => (49, 14),
        5 => (51, 14),
        6 | 7 => (47, 15),
        8..=10 => (43, 15),
        _ => (40, 15),
    }
}

/// What a frame's first element says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Head {
    /// The elements before the channel element (bit 4: a data stream
    /// element, bit 6: a fill element); 0 for none.
    pub lead: u8,
    /// How many bits those elements take.
    pub lead_bits: usize,
    pub element: u32,
    pub tag: u32,
    pub common_window: bool,
    pub window_shape: u32,
    pub ms: u32,
    pub global_gain: u32,
    /// The (first) channel's window: eight short ones, and how many scale
    /// factor bands it codes.
    pub short: bool,
    pub max_sfb: u32,
}

/// The start of a frame in `d`, if it parses (see the module comment).
pub(crate) fn head(d: &[u8], cfg: &Config) -> Option<Head> {
    let mut b = Bits::new(d);
    let mut lead = 0u8;
    let mut element = b.u(3)?;
    for _ in 0..4 {
        match element {
            // data_stream_element(): tag, byte align flag, count (escaped),
            // then the data bytes.
            4 => {
                b.u(4)?;
                let align = b.flag()?;
                let mut count = b.u(8)?;
                if count == 255 {
                    count += b.u(8)?;
                }
                if align {
                    b.align();
                }
                b.skip(count as usize * 8)?;
            }
            // fill_element(): count (escaped), then that many bytes.
            6 => {
                let mut count = b.u(4)?;
                if count == 15 {
                    count = (count + b.u(8)?).checked_sub(1)?;
                }
                b.skip(count as usize * 8)?;
            }
            _ => break,
        }
        lead |= 1 << element;
        element = b.u(3)?;
    }
    let lead_bits = b.pos() - 3;
    let tag = b.u(4)?;
    let want = if cfg.channels == 1 { 0 } else { 1 };
    if element != want {
        return None;
    }
    let (long, short) = num_swb(cfg.freq_index);
    let mut h = Head {
        lead,
        lead_bits,
        element,
        tag,
        common_window: false,
        window_shape: 0,
        ms: 0,
        global_gain: 0,
        short: false,
        max_sfb: 0,
    };
    let mut shared = None;
    if element == 1 {
        h.common_window = b.flag()?;
        if h.common_window {
            let info = ics_info(&mut b, long, short)?;
            h.window_shape = info.shape;
            h.ms = b.u(2)?;
            if h.ms == 3 {
                return None;
            }
            if h.ms == 1 {
                b.skip((info.groups * info.max_sfb) as usize)?;
            }
            shared = Some(info);
        }
    }
    h.global_gain = b.u(8)?;
    let info = match shared {
        Some(i) => i,
        None => {
            let i = ics_info(&mut b, long, short)?;
            h.window_shape = i.shape;
            i
        }
    };
    section_data(&mut b, &info)?;
    h.short = info.short;
    h.max_sfb = info.max_sfb;
    Some(h)
}

#[derive(Debug, Clone, Copy)]
struct IcsInfo {
    short: bool,
    shape: u32,
    max_sfb: u32,
    groups: u32,
}

fn ics_info(b: &mut Bits<'_>, long: u32, short: u32) -> Option<IcsInfo> {
    if b.bit()? != 0 {
        return None;
    }
    let seq = b.u(2)?;
    let shape = b.u(1)?;
    if seq == 2 {
        let max_sfb = b.u(4)?;
        let grouping = b.u(7)?;
        if max_sfb > short {
            return None;
        }
        Some(IcsInfo { short: true, shape, max_sfb, groups: 1 + (7 - grouping.count_ones()) })
    } else {
        let max_sfb = b.u(6)?;
        if max_sfb > long || b.bit()? != 0 {
            return None;
        }
        Some(IcsInfo { short: false, shape, max_sfb, groups: 1 })
    }
}

fn section_data(b: &mut Bits<'_>, info: &IcsInfo) -> Option<()> {
    let bits = if info.short { 3 } else { 5 };
    let esc = (1u32 << bits) - 1;
    for _ in 0..info.groups {
        let mut k = 0;
        while k < info.max_sfb {
            let cb = b.u(4)?;
            if cb == 12 {
                return None;
            }
            let mut len = 0;
            loop {
                let inc = b.u(bits)?;
                len += inc;
                if inc != esc {
                    break;
                }
                if len > info.max_sfb {
                    return None;
                }
            }
            if len == 0 {
                return None;
            }
            k += len;
        }
        if k != info.max_sfb {
            return None;
        }
    }
    Some(())
}

/// Whether a frame can end with the byte `last` (and `before` it): the
/// `END` element, `111`, then up to seven zero bits.
pub(crate) fn ends_well(before: u8, last: u8) -> bool {
    let w = (u16::from(before) << 8) | u16::from(last);
    let z = w.trailing_zeros();
    z <= 7 && (w >> z) & 7 == 7
}

/// What the reference's frames look like.
#[derive(Debug, Clone)]
pub(crate) struct Learned {
    pub cfg: Config,
    /// The leading elements seen (see [`Head::lead`]), and whether frames
    /// without any were seen.
    pub leads: u8,
    /// The fewest and most bits they took (an encoder writes the same
    /// ones each time).
    pub lead_bits: (usize, usize),
    pub bare: bool,
    pub tags: u16,
    pub common_window: u8,
    pub shapes: u8,
    pub ms: u8,
    pub gain: (u32, u32),
    /// The fewest and most scale factor bands coded, for long and for
    /// short windows (`None`: no such window seen).
    pub sfb_long: Option<(u32, u32)>,
    pub sfb_short: Option<(u32, u32)>,
    /// Every reference frame ended well (see [`ends_well`]).
    pub end_check: bool,
    pub min_size: u64,
    pub max_size: u64,
}

impl Learned {
    /// Learn from the reference's frames; `None` if one of them doesn't
    /// start the way [`head`] expects (frames can't be told apart then).
    pub fn from_frames<'a>(cfg: Config, frames: impl Iterator<Item = &'a [u8]>) -> Option<Self> {
        let mut l = Learned {
            cfg,
            leads: 0,
            lead_bits: (usize::MAX, 0),
            bare: false,
            tags: 0,
            common_window: 0,
            shapes: 0,
            ms: 0,
            gain: (255, 0),
            sfb_long: None,
            sfb_short: None,
            end_check: true,
            min_size: u64::MAX,
            max_size: 0,
        };
        let mut n = 0;
        for f in frames {
            let h = head(f, &cfg)?;
            l.leads |= h.lead;
            if h.lead != 0 {
                l.lead_bits = (l.lead_bits.0.min(h.lead_bits), l.lead_bits.1.max(h.lead_bits));
            }
            l.bare |= h.lead == 0;
            l.tags |= 1 << h.tag;
            l.common_window |= 1 << u8::from(h.common_window);
            l.shapes |= 1 << h.window_shape;
            l.ms |= 1 << h.ms;
            l.gain = (l.gain.0.min(h.global_gain), l.gain.1.max(h.global_gain));
            let sfb = if h.short { &mut l.sfb_short } else { &mut l.sfb_long };
            *sfb = Some(sfb.map_or((h.max_sfb, h.max_sfb), |(a, b)| (a.min(h.max_sfb), b.max(h.max_sfb))));
            let k = f.len();
            l.end_check &= k >= 2 && ends_well(f[k - 2], f[k - 1]);
            l.min_size = l.min_size.min(k as u64);
            l.max_size = l.max_size.max(k as u64);
            n += 1;
        }
        (n > 0).then_some(l)
    }

    /// A frame may start at `d[0]`.
    pub fn starts(&self, d: &[u8]) -> bool {
        let Some(h) = head(d, &self.cfg) else { return false };
        // The global gain and the bands coded stay near what the encoder
        // used in the reference (the bands follow from its bandwidth).
        let margin = ((self.gain.1.saturating_sub(self.gain.0)) / 2).max(16);
        let (lo, hi) = (self.gain.0.saturating_sub(margin), self.gain.1.saturating_add(margin));
        let lead_ok = if h.lead == 0 {
            self.bare
        } else {
            h.lead & !self.leads == 0 && (self.lead_bits.0..=self.lead_bits.1).contains(&h.lead_bits)
        };
        let (sfb, slack) = if h.short { (self.sfb_short, 2) } else { (self.sfb_long, 3) };
        let sfb_ok = sfb.is_none_or(|(a, b)| (a.saturating_sub(slack)..=b + slack).contains(&h.max_sfb));
        lead_ok
            && self.tags & (1 << h.tag) != 0
            && self.common_window & (1 << u8::from(h.common_window)) != 0
            && self.shapes & (1 << h.window_shape) != 0
            && self.ms & (1 << h.ms) != 0
            && (lo..=hi).contains(&h.global_gain)
            && sfb_ok
    }

    /// How long a frame can be: no larger than twice the reference's
    /// largest, nor smaller than half its smallest.
    pub fn frame_sizes(&self) -> (u64, u64) {
        ((self.min_size / 2).max(2), self.max_size.saturating_mul(2).max(64))
    }

    /// A frame may end just before `d[at]`.
    pub fn ends(&self, d: &[u8], at: usize) -> bool {
        !self.end_check || (at >= 2 && ends_well(d[at - 2], d[at - 1]))
    }
}

/// How many frames a stretch of sound may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Count {
    /// Exactly this many (the camera writes a fixed number per chunk).
    Exactly(usize),
    /// Between these (from how long the video next to it lasts).
    Within(usize, usize),
}

/// Split `d` into frames, the first starting at 0. With `close`, the last
/// frame ends exactly at the end of `d`; without, the split may stop
/// earlier, but every frame's end is then confirmed by the start of the
/// next.
///
/// Wherever a frame can end and the next start is taken as a boundary, as
/// long as the frame count allows: two frames in a row would otherwise also
/// pass for one. So the split with the most frames the count allows is
/// chosen, and only if exactly one split has that many. The frame sizes.
pub(crate) fn split(d: &[u8], l: &Learned, close: bool, count: Count) -> Option<Vec<u32>> {
    if d.is_empty() || !l.starts(d) {
        return None;
    }
    let (lo, hi_k) = match count {
        Count::Exactly(n) => (n, n),
        Count::Within(a, b) => (a, b),
    };
    if hi_k == 0 || lo > hi_k {
        return None;
    }
    let (lo_size, hi_size) = l.frame_sizes();
    let (lo_size, hi_size) = (lo_size as usize, hi_size as usize);
    // Where a frame may start: the beginning, and wherever a frame can
    // start right after one can end.
    let mut cands = vec![0usize];
    for i in 2..d.len() {
        if l.ends(d, i) && l.starts(&d[i..]) {
            cands.push(i);
            if cands.len() > 100_000 {
                return None;
            }
        }
    }
    if close {
        if !l.ends(d, d.len()) {
            return None;
        }
        if cands.last() != Some(&d.len()) {
            cands.push(d.len());
        }
    }
    // ways[i][k]: the number of splits (0, 1, or 2 for "more") of
    // d[..cands[i]] into k frames, and the candidate before the last.
    let mut ways: Vec<Vec<(u8, usize)>> = vec![Vec::new(); cands.len()];
    ways[0] = vec![(1, 0)];
    for i in 1..cands.len() {
        let mut row: Vec<(u8, usize)> = Vec::new();
        for j in (0..i).rev() {
            let size = cands[i] - cands[j];
            if size > hi_size {
                break;
            }
            if size < lo_size {
                continue;
            }
            for k in 0..ways[j].len().min(hi_k) {
                let w = ways[j][k].0;
                if w == 0 {
                    continue;
                }
                if row.len() < k + 2 {
                    row.resize(k + 2, (0, 0));
                }
                let cell = &mut row[k + 1];
                cell.0 = (cell.0 + w).min(2);
                cell.1 = j;
            }
        }
        ways[i] = row;
    }
    // The end: the last candidate (closed), or the furthest one that can
    // be reached (open).
    let ends: Vec<usize> = if close { vec![cands.len() - 1] } else { (1..cands.len()).rev().collect() };
    for e in ends {
        let row = &ways[e];
        let Some(k) = (lo.max(1)..row.len().min(hi_k + 1)).rev().find(|&k| row[k].0 > 0) else { continue };
        if row[k].0 > 1 {
            return None;
        }
        let mut sizes = Vec::with_capacity(k);
        let (mut i, mut k) = (e, k);
        while k > 0 {
            let j = ways[i][k].1;
            sizes.push(u32::try_from(cands[i] - cands[j]).ok()?);
            i = j;
            k -= 1;
        }
        sizes.reverse();
        return Some(sizes);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_of_frame() {
        assert!(ends_well(0, 0b0000_0111));
        assert!(ends_well(0, 0b1110_0000));
        assert!(ends_well(0b0000_0011, 0b1000_0000));
        assert!(!ends_well(0, 0));
        assert!(!ends_well(0, 0b0000_0110));
        assert!(!ends_well(0b0000_0001, 0b1000_0000));
    }

    #[test]
    fn frames_are_split_only_one_way() {
        use foundling_testkit::camera::aac_frame;
        let cfg = Config { object_type: 2, freq_index: 3, channels: 2 };
        let frames: Vec<Vec<u8>> = (0..6).map(|i| aac_frame(100 + i, 2, 300 + 20 * i as usize)).collect();
        let l = Learned::from_frames(cfg, frames.iter().map(Vec::as_slice)).unwrap_or_else(|| panic!("learned"));
        let all: Vec<u8> = frames.concat();
        let sizes: Vec<u32> = frames.iter().map(|f| f.len() as u32).collect();
        assert_eq!(split(&all, &l, true, Count::Exactly(6)).as_deref(), Some(&sizes[..]));
        // Two frames in a row would also pass for one: the most frames wins.
        assert_eq!(split(&all, &l, true, Count::Within(1, 20)).as_deref(), Some(&sizes[..]));
        assert_eq!(split(&all, &l, true, Count::Exactly(7)), None);
        // Open-ended: the last frame isn't confirmed by a next one.
        assert_eq!(split(&all, &l, false, Count::Within(1, 20)).as_deref(), Some(&sizes[..5]));
        // Something that looks like a frame start inside the third frame:
        // with six frames, it could replace either of two boundaries, so
        // the split is refused rather than guessed.
        let mut fake = all.clone();
        let inside = sizes[0] as usize + sizes[1] as usize + 150;
        fake[inside - 1] = 0xE0;
        fake[inside..inside + 80].copy_from_slice(&frames[0][..80]);
        assert_eq!(split(&fake, &l, true, Count::Exactly(6)), None);
        // Cut in the middle of a frame: no closed split.
        assert_eq!(split(&all[..all.len() - 100], &l, true, Count::Exactly(6)), None);
    }

    #[test]
    fn config() {
        // AAC-LC, 48 kHz (index 3), stereo: 00010 0011 0010 000
        assert_eq!(audio_specific_config(&[0x11, 0x90]), Some(Config { object_type: 2, freq_index: 3, channels: 2 }));
        assert_eq!(audio_specific_config(&[0x0A, 0x10]), None); // AAC Main
    }
}
