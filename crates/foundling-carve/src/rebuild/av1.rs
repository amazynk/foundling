//! AV1 as MP4 stores it (`av01`, AV1 Codec ISO Media File Format
//! Binding): one temporal unit per sample, made of OBUs with size fields
//! and without the temporal delimiter.
//!
//! The binding lets a sample's last OBU go without its size field; it
//! then runs to the end of the sample, which a broken file doesn't say.
//! When the reference's samples end that way, such a temporal unit is
//! closed only where that can be shown: at the one place within the
//! reference's sizes where what may follow it starts and checks out (the
//! next temporal unit, read up to its own frame header with the next
//! order hint, and something starting after that too; or the layout's next
//! stretch), or at the end of the data when nothing does. More than one
//! such place is a guess, and refused.
//!
//! The AV1 specification gives what splitting and checking need:
//!
//! - each OBU's header (5.3: a forbidden bit, its type, the extension and
//!   size flags, a reserved bit) and its `leb128` size;
//! - the sequence header (5.5), which must be the reference's (another one
//!   means other settings), and which says how frame headers are laid out;
//! - of each frame header (5.9) the fields up to `refresh_frame_flags`:
//!   whether it shows an existing frame (and which), the frame type,
//!   whether it is shown, its `order_hint`, and which reference slots it
//!   fills.
//!
//! A temporal unit holds exactly one shown frame: it ends after the OBUs
//! of the first frame that is shown (or the frame header that shows an
//! existing frame); the next OBU that isn't a tile group, a redundant frame
//! header or padding starts the next one. The check that tells AV1 from
//! other bytes is the order hint: every temporal unit shows the frame
//! whose order hint is one more than the last one shown, as H.264's
//! `frame_num` counts up (when the sequence header enables order hints).

use super::bits::Bits;
use super::codec::Follow;
use super::video::{self, Au, NoAu, State};
use crate::Reader;

const SEQUENCE_HEADER: u8 = 1;
const TEMPORAL_DELIMITER: u8 = 2;
const FRAME_HEADER: u8 = 3;
const TILE_GROUP: u8 = 4;
const FRAME: u8 = 6;
const REDUNDANT_FRAME_HEADER: u8 = 7;
const PADDING: u8 = 15;

const KEY_FRAME: u8 = 0;
const INTRA_ONLY_FRAME: u8 = 2;
const SWITCH_FRAME: u8 = 3;
/// `seq_force_screen_content_tools` and `seq_force_integer_mv`: chosen per frame.
const SELECT: u32 = 2;
/// The most kinds of frame header learned (`Learned::sigs`).
const MAX_SIGS: usize = 64;

/// What the reference's temporal units look like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Learned {
    /// The sequence headers (payloads) the reference uses.
    pub seq: Vec<Vec<u8>>,
    /// What they say about frame headers (the same for all of them).
    pub hdr: Seq,
    /// OBU types seen (bit per type).
    pub types: u16,
    /// The types a temporal unit starts with.
    pub first_types: u16,
    /// Frame types seen (bit per `frame_type`).
    pub frame_types: u8,
    /// OBU extension headers seen (bit 0: without, bit 1: with).
    pub ext: u8,
    /// The largest OBU of each type.
    pub max_obu: [u64; 16],
    pub max_au: u64,
    /// A key frame was shown without a sequence header before it in its
    /// temporal unit.
    pub bare_keys: bool,
    /// A key frame was shown again (`show_existing_frame`).
    pub existing_keys: bool,
    /// The last OBU of a temporal unit was seen without a size field (the
    /// AV1 ISO media binding allows it for a sample's last OBU).
    pub unsized_last: bool,
    /// The frame headers' fields other than the order hint, as the
    /// reference writes them (`FrameHead::sig`); `None` when they vary too
    /// much to say.
    pub sigs: Option<Vec<u32>>,
    /// Temporal units from one key frame to the next, when the reference
    /// always keeps the same distance.
    pub gop: Option<u32>,
}

impl Learned {
    fn obu_bound(&self, ty: u8) -> u64 {
        // Headers are small; frames and tile groups as large as pictures.
        let floor =
            if matches!(ty, SEQUENCE_HEADER | FRAME_HEADER | REDUNDANT_FRAME_HEADER) { 4 << 10 } else { 64 << 10 };
        self.max_obu[usize::from(ty & 15)].saturating_mul(4).clamp(floor, 64 << 20)
    }

    fn au_bound(&self) -> u64 {
        self.max_au.saturating_mul(4).clamp(128 << 10, 256 << 20)
    }
}

/// The reference frames' order hints, and the order hint of the last
/// frame shown, as decoding goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Refs {
    hints: [u32; 8],
    types: [u8; 8],
    /// Which slots are filled (bit per slot).
    known: u8,
    last_shown: Option<u32>,
    /// Temporal units since the last one that showed a key frame.
    since_key: u32,
}

/// What a sequence header says about how frame headers are laid out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Seq {
    reduced: bool,
    decoder_model: bool,
    equal_picture_interval: bool,
    frame_presentation_len: u32,
    buffer_removal_len: u32,
    /// Each operating point: its `operating_point_idc` and whether the
    /// decoder model is present for it.
    ops: Vec<(u32, bool)>,
    /// `idLen` when frame ids are present.
    frame_id_len: Option<u32>,
    force_screen_content_tools: u32,
    force_integer_mv: u32,
    order_hint_bits: u32,
}

/// `uvlc()` (4.10.3).
fn uvlc(b: &mut Bits<'_>) -> Option<u32> {
    let mut zeros = 0u32;
    while b.bit()? == 0 {
        zeros += 1;
        if zeros >= 32 {
            return None;
        }
    }
    let v = b.u(zeros)?;
    u32::try_from((1u64 << zeros) - 1 + u64::from(v)).ok()
}

/// Read a sequence header OBU's payload (5.5.1).
pub(crate) fn seq(payload: &[u8]) -> Option<Seq> {
    let mut b = Bits::new(payload);
    let mut s = Seq::default();
    let profile = b.u(3)?;
    if profile > 2 {
        return None;
    }
    b.flag()?; // still_picture
    s.reduced = b.flag()?;
    if s.reduced {
        b.u(5)?; // seq_level_idx[0]
        s.ops.push((0, false));
    } else {
        if b.flag()? {
            // timing_info()
            b.u(32)?;
            b.u(32)?;
            s.equal_picture_interval = b.flag()?;
            if s.equal_picture_interval {
                uvlc(&mut b)?;
            }
            s.decoder_model = b.flag()?;
        }
        let mut buffer_delay_len = 0;
        if s.decoder_model {
            buffer_delay_len = b.u(5)? + 1;
            b.u(32)?; // num_units_in_decoding_tick
            s.buffer_removal_len = b.u(5)? + 1;
            s.frame_presentation_len = b.u(5)? + 1;
        }
        let initial_display_delay = b.flag()?;
        let ops = b.u(5)? + 1;
        for _ in 0..ops {
            let idc = b.u(12)?;
            if b.u(5)? > 7 {
                b.flag()?; // seq_tier
            }
            let mut model = false;
            if s.decoder_model {
                model = b.flag()?;
                if model {
                    b.u(buffer_delay_len)?;
                    b.u(buffer_delay_len)?;
                    b.flag()?;
                }
            }
            if initial_display_delay && b.flag()? {
                b.u(4)?;
            }
            s.ops.push((idc, model));
        }
    }
    let wbits = b.u(4)? + 1;
    let hbits = b.u(4)? + 1;
    b.u(wbits)?;
    b.u(hbits)?;
    if !s.reduced && b.flag()? {
        let delta = b.u(4)? + 2;
        let additional = b.u(3)? + 1;
        s.frame_id_len = Some(delta + additional);
    }
    b.u(3)?; // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
    s.force_screen_content_tools = SELECT;
    s.force_integer_mv = SELECT;
    if !s.reduced {
        b.u(4)?; // interintra, masked compound, warped motion, dual filter
        let order_hint = b.flag()?;
        if order_hint {
            b.u(2)?; // jnt_comp, ref_frame_mvs
        }
        s.force_screen_content_tools = if b.flag()? { SELECT } else { b.u(1)? };
        s.force_integer_mv =
            if s.force_screen_content_tools > 0 { if b.flag()? { SELECT } else { b.u(1)? } } else { SELECT };
        if order_hint {
            s.order_hint_bits = b.u(3)? + 1;
        }
    }
    Some(s)
}

/// What a frame header says, up to `refresh_frame_flags`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameHead {
    /// The slot of the frame shown again, for `show_existing_frame`.
    existing: Option<usize>,
    frame_type: u8,
    show: bool,
    order_hint: u32,
    refresh: u8,
    /// The header's fields other than the order hint, packed: how the
    /// camera writes its frame headers.
    sig: u32,
}

/// Read a frame header OBU's payload (5.9.2), for an OBU of temporal and
/// spatial layer `tid`, `sid`.
fn frame_header(payload: &[u8], s: &Seq, tid: u32, sid: u32) -> Option<FrameHead> {
    if s.reduced {
        return Some(FrameHead {
            existing: None,
            frame_type: KEY_FRAME,
            show: true,
            order_hint: 0,
            refresh: 0xFF,
            sig: 0,
        });
    }
    let mut b = Bits::new(payload);
    let presentation = s.decoder_model && !s.equal_picture_interval;
    if b.flag()? {
        let idx = b.u(3)? as usize;
        if presentation {
            b.u(s.frame_presentation_len)?;
        }
        if let Some(n) = s.frame_id_len {
            b.u(n)?;
        }
        // Nothing else follows but the trailing bits (a one, then zeros to
        // the byte's end): the header's length is known exactly.
        if !b.flag()? {
            return None;
        }
        while b.pos() % 8 != 0 {
            if b.flag()? {
                return None;
            }
        }
        if payload.len() != b.pos() / 8 {
            return None;
        }
        let sig = (1 << 31) | idx as u32;
        return Some(FrameHead { existing: Some(idx), frame_type: 0, show: true, order_hint: 0, refresh: 0, sig });
    }
    let frame_type = b.u(2)? as u8;
    let show = b.flag()?;
    if show && presentation {
        b.u(s.frame_presentation_len)?;
    }
    let mut sig = (u32::from(frame_type) << 1) | u32::from(show);
    let mut add = |v: u32, bits: u32| sig = (sig << bits) | v;
    if !show {
        add(b.u(1)?, 1); // showable_frame
    }
    let shown_key = frame_type == KEY_FRAME && show;
    let error_resilient = if frame_type == SWITCH_FRAME || shown_key { true } else { b.flag()? };
    add(u32::from(error_resilient), 1);
    add(b.u(1)?, 1); // disable_cdf_update
    let sct = if s.force_screen_content_tools == SELECT { b.u(1)? } else { s.force_screen_content_tools };
    add(sct, 1);
    if sct > 0 && s.force_integer_mv == SELECT {
        add(b.u(1)?, 1); // force_integer_mv
    }
    if let Some(n) = s.frame_id_len {
        b.u(n)?; // current_frame_id
    }
    if frame_type != SWITCH_FRAME {
        add(b.u(1)?, 1); // frame_size_override_flag
    }
    let order_hint = b.u(s.order_hint_bits)?;
    let intra = matches!(frame_type, KEY_FRAME | INTRA_ONLY_FRAME);
    if !intra && !error_resilient {
        add(b.u(3)?, 3); // primary_ref_frame
    }
    if s.decoder_model && b.flag()? {
        for &(idc, model) in &s.ops {
            let in_layer = (idc >> tid) & 1 == 1 && (idc >> (sid + 8)) & 1 == 1;
            if model && (idc == 0 || in_layer) {
                b.u(s.buffer_removal_len)?;
            }
        }
    }
    let refresh = if frame_type == SWITCH_FRAME || shown_key { 0xFF } else { b.u(8)? as u8 };
    if frame_type == INTRA_ONLY_FRAME && refresh == 0xFF {
        return None; // not allowed (5.9.2)
    }
    let sig = (sig << 8) | u32::from(refresh);
    Some(FrameHead { existing: None, frame_type, show, order_hint, refresh, sig })
}

/// An OBU header: type, extension present, temporal and spatial layer,
/// header length (with the size field), payload size (0 without a size
/// field).
#[derive(Debug, Clone, Copy)]
struct Obu {
    ty: u8,
    ext: bool,
    tid: u32,
    sid: u32,
    header: u64,
    size: u64,
    /// `obu_has_size_field`: without it, the OBU runs to the end of its
    /// sample, which only the last OBU of a sample may do.
    sized: bool,
}

/// The OBU header at `h` (up to 10 bytes; fewer at the end of the data).
fn obu(h: &[u8]) -> Result<Obu, NoAu> {
    let &b0 = h.first().ok_or(NoAu::Cut)?;
    let ty = (b0 >> 3) & 15;
    let ext = b0 & 4 != 0;
    let sized = b0 & 2 != 0;
    // forbidden bit, reserved bit
    if b0 & 0x80 != 0 || b0 & 1 != 0 || !matches!(ty, 1..=8 | 15) {
        return Err(NoAu::Bad);
    }
    let (mut tid, mut sid) = (0, 0);
    if ext {
        let &e = h.get(1).ok_or(NoAu::Cut)?;
        tid = u32::from(e >> 5);
        sid = u32::from((e >> 3) & 3);
    }
    let mut at = 1 + usize::from(ext);
    if !sized {
        return Ok(Obu { ty, ext, tid, sid, header: at as u64, size: 0, sized });
    }
    let mut size = 0u64;
    for i in 0..8 {
        let &b = h.get(at).ok_or(NoAu::Cut)?;
        at += 1;
        size |= u64::from(b & 0x7F) << (7 * i);
        if b & 0x80 == 0 {
            return Ok(Obu { ty, ext, tid, sid, header: at as u64, size, sized });
        }
    }
    Err(NoAu::Bad)
}

/// Whether an OBU payload ends with `trailing_bits()` (5.3.4): a one bit,
/// then zero bits to the end of the byte, in a last byte that isn't zero.
fn trailing(payload: &[u8]) -> bool {
    payload.last().is_some_and(|&b| b != 0)
}

/// What a temporal unit at `at` holds, read up to `end`.
struct Tu {
    size: u64,
    sync: bool,
    types: u16,
    first: u8,
    frame_types: u8,
    ext: u8,
    max_obu: [u64; 16],
    seq: Vec<Vec<u8>>,
    refs: Refs,
    /// A key frame is shown without a sequence header before it.
    bare_key: bool,
    /// A key frame is shown again.
    existing_key: bool,
    /// Its last OBU has no size field.
    unsized_last: bool,
    /// `Ends::Open` stopped at an OBU without a size field: `size` is
    /// where that OBU's payload starts.
    open: bool,
    /// Where its OBUs after the first start.
    inner: Vec<u64>,
    /// Its frame headers' `sig`.
    sigs: Vec<u32>,
    /// It shows a key frame.
    shown_key: bool,
}

/// Where a temporal unit whose last OBU has no size field ends.
#[derive(Clone, Copy)]
enum Ends<'a> {
    /// At `end`, the end of its sample (the reference's sample sizes).
    Sample,
    /// Not looked for: only the start of the temporal unit is checked, up
    /// to and including the frame header of its last OBU.
    Open,
    /// Where exactly one thing that checks out starts after it: a temporal
    /// unit (when `Follow::picture`), the layout's next stretch (when
    /// `Follow::stretch` says so), else the end of the data when it is
    /// known (`Follow::end_known`); anything ambiguous is refused. The
    /// state is the video's before it.
    Find(&'a Follow<'a>, &'a State),
}

/// Read the temporal unit at `at`, the reference frames being `refs`. With
/// `l`, every OBU must be of a kind the reference uses, a sequence header
/// must be one of its own, and the frame shown must be the next in order.
fn unit(
    r: &Reader<'_>,
    at: u64,
    end: u64,
    l: Option<&Learned>,
    hdr: &Seq,
    refs: &Refs,
    ends: Ends<'_>,
) -> Result<Tu, NoAu> {
    let mut tu = Tu {
        size: 0,
        sync: false,
        types: 0,
        first: 0,
        frame_types: 0,
        ext: 0,
        max_obu: [0; 16],
        seq: vec![],
        refs: *refs,
        bare_key: false,
        existing_key: false,
        unsized_last: false,
        open: false,
        inner: vec![],
        sigs: vec![],
        shown_key: false,
    };
    let mut p = at;
    let mut shown: Option<Option<u32>> = None;
    // A key frame starts the order hints again.
    let mut shown_key = false;
    let mut seen_frame = false;
    let mut seq_seen = false;
    // The last OBU has no size field, and where it ends isn't known yet.
    let mut pending = false;
    let mut n = 0u32;
    loop {
        if p >= end {
            if shown.is_some() {
                break;
            }
            return Err(NoAu::Cut);
        }
        let h = r.bytes(p, (end - p).min(10) as usize).ok_or(NoAu::Cut)?;
        let o = match obu(&h) {
            Ok(o) if o.sized || l.is_none_or(|l| l.unsized_last) => o,
            Ok(_) | Err(_) if shown.is_some() => break,
            Ok(_) => return Err(NoAu::Bad),
            Err(e) => return Err(e),
        };
        if let Some(l) = l
            && (l.types & (1 << o.ty) == 0 || l.ext & (1 << u8::from(o.ext)) == 0)
        {
            if shown.is_some() {
                break;
            }
            return Err(NoAu::Bad);
        }
        if n == 0 && l.is_some_and(|l| l.first_types & (1 << o.ty) == 0) {
            return Err(NoAu::Bad);
        }
        if shown.is_some() && !matches!(o.ty, TILE_GROUP | PADDING | REDUNDANT_FRAME_HEADER) {
            break;
        }
        if o.ty == TEMPORAL_DELIMITER && n > 0 {
            break;
        }
        let body = p.checked_add(o.header).ok_or(NoAu::Bad)?;
        if body > end {
            return Err(NoAu::Cut);
        }
        // The payload's size: given, or (no size field) the rest of the
        // sample when that is known.
        let mut size = match (o.sized, ends) {
            (true, _) => Some(o.size),
            (false, Ends::Sample) => Some(end - body),
            (false, _) => None,
        };
        if let Some(s) = size {
            if l.is_some_and(|l| s > l.obu_bound(o.ty)) {
                return Err(NoAu::Bad);
            }
            if body.checked_add(s).ok_or(NoAu::Bad)? > end {
                return Err(NoAu::Cut);
            }
        }
        // What can be read of the payload when its size isn't known.
        let avail = (end - body).min(64);
        match o.ty {
            SEQUENCE_HEADER => {
                // Its bytes must be one of the reference's: its end must be known.
                let Some(s) = size else { return Err(NoAu::Bad) };
                let s = r.bytes(body, s.min(4096) as usize).ok_or(NoAu::Cut)?;
                if !trailing(&s) {
                    return Err(NoAu::Bad);
                }
                if let Some(l) = l
                    && !l.seq.contains(&s)
                {
                    // Another sequence header means other settings, if it
                    // reads as one at all.
                    return Err(if seq(&s).is_some() { NoAu::Mismatch } else { NoAu::Bad });
                }
                if !tu.seq.contains(&s) {
                    tu.seq.push(s);
                }
                seq_seen = true;
            }
            FRAME_HEADER | FRAME => {
                let s = r.bytes(body, size.unwrap_or(avail).min(64) as usize).ok_or(NoAu::Cut)?;
                let s = match size {
                    Some(sz) if o.ty == FRAME_HEADER && sz <= 64 && !trailing(&s) => return Err(NoAu::Bad),
                    Some(_) => s,
                    None if o.ty == FRAME_HEADER => {
                        // Only a frame header that shows an existing frame
                        // can end a temporal unit, and its length is then
                        // known exactly: its fields and the trailing bits.
                        let k = (1..=s.len())
                            .find(|&k| trailing(&s[..k]) && frame_header(&s[..k], hdr, o.tid, o.sid).is_some())
                            .ok_or(NoAu::Bad)?;
                        size = Some(k as u64);
                        s[..k].to_vec()
                    }
                    None => s,
                };
                let f = frame_header(&s, hdr, o.tid, o.sid).ok_or(NoAu::Bad)?;
                // Where a temporal unit starts is only believed of frame
                // headers written the way the camera writes them.
                if let (Ends::Open, Some(Some(sigs))) = (ends, l.map(|l| &l.sigs))
                    && !sigs.contains(&f.sig)
                {
                    return Err(NoAu::Bad);
                }
                if tu.sigs.len() < MAX_SIGS && !tu.sigs.contains(&f.sig) {
                    tu.sigs.push(f.sig);
                }
                if o.ty == FRAME_HEADER && !o.sized && f.existing.is_none() {
                    return Err(NoAu::Bad);
                }
                let hint = match f.existing {
                    Some(slot) => {
                        let known = tu.refs.known & (1 << slot) != 0;
                        if l.is_some() && !known && refs.last_shown.is_some() {
                            return Err(NoAu::Bad);
                        }
                        let t = tu.refs.types[slot];
                        if t == KEY_FRAME && known {
                            // That starts the order hints again: only
                            // believed of a camera that does it.
                            if l.is_some_and(|l| !l.existing_keys) {
                                return Err(NoAu::Bad);
                            }
                            tu.existing_key = true;
                            // Showing a key frame again refreshes every slot.
                            let h = tu.refs.hints[slot];
                            tu.refs.hints = [h; 8];
                            tu.refs.types = [KEY_FRAME; 8];
                            tu.refs.known = 0xFF;
                        }
                        known.then_some(tu.refs.hints[slot])
                    }
                    None => {
                        if l.is_some_and(|l| l.frame_types & (1 << f.frame_type) == 0) {
                            return Err(NoAu::Bad);
                        }
                        tu.frame_types |= 1 << f.frame_type;
                        for slot in 0..8 {
                            if f.refresh & (1 << slot) != 0 {
                                tu.refs.hints[slot] = f.order_hint;
                                tu.refs.types[slot] = f.frame_type;
                            }
                        }
                        tu.refs.known |= f.refresh;
                        Some(f.order_hint)
                    }
                };
                if !seen_frame {
                    tu.sync = seq_seen && f.show && f.existing.is_none() && f.frame_type == KEY_FRAME;
                }
                seen_frame = true;
                if f.show {
                    shown = Some(hint);
                    shown_key = match f.existing {
                        Some(slot) => tu.refs.types[slot] == KEY_FRAME,
                        None => f.frame_type == KEY_FRAME,
                    };
                    if f.existing.is_none() && f.frame_type == KEY_FRAME && !seq_seen {
                        // A key frame starts the order hints again: one the
                        // reference never shows this way isn't believed.
                        if l.is_some_and(|l| !l.bare_keys) {
                            return Err(NoAu::Bad);
                        }
                        tu.bare_key = true;
                    }
                }
            }
            TILE_GROUP if !seen_frame => return Err(NoAu::Bad),
            _ => {}
        }
        if n == 0 {
            tu.first = o.ty;
        } else {
            tu.inner.push(p);
        }
        tu.types |= 1 << o.ty;
        tu.ext |= 1 << u8::from(o.ext);
        let m = &mut tu.max_obu[usize::from(o.ty & 15)];
        *m = (*m).max(size.unwrap_or(0));
        n += 1;
        if !o.sized {
            // The last OBU of the temporal unit.
            tu.unsized_last = true;
            match size {
                Some(s) => p = body + s,
                None => {
                    p = body;
                    pending = true;
                }
            }
            break;
        }
        p = body + o.size;
        if n > 4096 || l.is_some_and(|l| p - at > l.au_bound()) {
            return Err(NoAu::Bad);
        }
    }
    // The frame shown is the one after the last one shown.
    let Some(hint) = shown else { return Err(NoAu::Bad) };
    if hdr.order_hint_bits > 0
        && !shown_key
        && let (Some(prev), Some(h)) = (refs.last_shown, hint)
    {
        let mask = (1u32 << hdr.order_hint_bits) - 1;
        if h != (prev + 1) & mask {
            return Err(NoAu::Bad);
        }
    }
    // Where a temporal unit starts is only believed of one that shows a
    // key frame where the camera's fixed key frame interval puts one.
    if let (Ends::Open, Some(g)) = (ends, l.and_then(|l| l.gop))
        && shown_key != (refs.since_key.saturating_add(1) == g)
    {
        return Err(NoAu::Bad);
    }
    tu.refs.since_key = if shown_key { 0 } else { refs.since_key.saturating_add(1) };
    tu.shown_key = shown_key;
    tu.refs.last_shown = hint;
    tu.size = p - at;
    if pending {
        match (ends, l) {
            (Ends::Find(follow, st), Some(l)) => tu.size = find_end(r, at, p, end, l, &tu.refs, follow, st)? - at,
            (Ends::Open, _) => tu.open = true,
            _ => return Err(NoAu::Bad),
        }
    }
    if l.is_some_and(|l| tu.size > l.au_bound()) {
        return Err(NoAu::Bad);
    }
    Ok(tu)
}

/// How far after its start a temporal unit whose last OBU has no size
/// field is looked for its end: the reference's largest, three times over.
fn reach(l: &Learned) -> u64 {
    l.max_au.saturating_mul(3).max(4096)
}

/// The state after a temporal unit that leaves the reference frames `refs`.
fn after(st: &State, refs: &Refs) -> State {
    let (_, mut next) = video::plain(0, false, st);
    next.av1 = *refs;
    next
}

/// Whether a temporal unit starts at `q` (the reference frames being
/// `refs`) that checks out as far as it can be read: its OBUs, sequence
/// header and the frame it shows; when its own last OBU has no size field,
/// something must start after it too (`depth` more levels): another such
/// temporal unit, the layout's next stretch, or the end of the data. If
/// so, where its OBUs after the first start.
#[allow(clippy::too_many_arguments)]
fn starts_at(
    r: &Reader<'_>,
    q: u64,
    end: u64,
    l: &Learned,
    refs: &Refs,
    follow: &Follow<'_>,
    st: &State,
    depth: u32,
) -> Option<Vec<u64>> {
    if !quick(r, q, l) {
        return None;
    }
    let tu = unit(r, q, end, Some(l), &l.hdr, refs, Ends::Open).ok()?;
    if depth == 0 {
        return Some(tu.inner);
    }
    let next = after(st, &tu.refs);
    if !tu.open {
        // It ends where its sizes say: something must start right there.
        let x = q + tu.size;
        return follows_at(r, x, end, l, &tu.refs, follow, &next, depth - 1).then_some(tu.inner);
    }
    let hi = q.saturating_add(reach(l)).min(end);
    let lo = q + tu.size + 1;
    (lo..=hi).any(|x| follows_at(r, x, end, l, &tu.refs, follow, &next, depth - 1)).then_some(tu.inner)
}

/// Whether what may follow a temporal unit (`follow`) starts at `x`: the
/// end of the data, another temporal unit, or the layout's next stretch.
#[allow(clippy::too_many_arguments)]
fn follows_at(
    r: &Reader<'_>,
    x: u64,
    end: u64,
    l: &Learned,
    refs: &Refs,
    follow: &Follow<'_>,
    st: &State,
    depth: u32,
) -> bool {
    x == end
        || (follow.picture && starts_at(r, x, end, l, refs, follow.then.unwrap_or(&Follow::END), st, depth).is_some())
        || follow.stretch.is_some_and(|s| s(x, st).is_some())
}

/// Where a temporal unit at `at` ends whose last OBU (its payload from
/// `body` on) has no size field: the one place after it, within the
/// reference's sizes, where what may follow starts and checks out (see
/// `Ends::Find`); the end of the data when nothing does and it is within
/// reach (and known not to be where a recording was cut short; else it is
/// taken for cut short). A temporal unit's own later OBUs (a frame shown after a hidden
/// one) pass for the start of one too, as a stretch of sound's later
/// frames pass for its start; they don't count as other places, since what
/// they belong to starts at a place already found and explains them. More
/// than one place otherwise is a guess: refused.
#[allow(clippy::too_many_arguments)]
fn find_end(
    r: &Reader<'_>,
    at: u64,
    body: u64,
    end: u64,
    l: &Learned,
    refs: &Refs,
    follow: &Follow<'_>,
    st: &State,
) -> Result<u64, NoAu> {
    let next = after(st, refs);
    let hi = at.saturating_add(reach(l)).min(end);
    let mut found: Option<u64> = None;
    // The OBUs after the first of the temporal unit found.
    let mut inner = Vec::new();
    for q in (body.saturating_add(1)..=hi).filter(|&q| q < end) {
        if inner.contains(&q) {
            continue;
        }
        let tu = if follow.picture {
            starts_at(r, q, end, l, refs, follow.then.unwrap_or(&Follow::END), &next, 1)
        } else {
            None
        };
        let stretch = follow.stretch.and_then(|s| s(q, &next));
        if tu.is_some() || stretch.is_some() {
            if found.is_some() {
                return Err(NoAu::Bad);
            }
            found = Some(q);
            inner = tu.unwrap_or_default();
            inner.extend(stretch.unwrap_or_default());
        }
    }
    match found {
        Some(q) => Ok(q),
        // Running to the end of the data, which may have been cut short
        // inside it: only when the end is known.
        None if hi == end && end > body && follow.end_known => Ok(end),
        None if hi == end => Err(NoAu::Cut),
        None => Err(NoAu::Bad),
    }
}

/// The picture at `at`, no further than `end`; `follow` says what may come
/// after it, for a temporal unit whose last OBU has no size field.
pub(crate) fn picture(
    r: &Reader<'_>,
    at: u64,
    end: u64,
    l: &Learned,
    st: &State,
    follow: &Follow<'_>,
) -> Result<(Au, State), NoAu> {
    let tu = unit(r, at, end, Some(l), &l.hdr, &st.av1, Ends::Find(follow, st))?;
    let (au, mut next) = video::plain(tu.size, tu.sync, st);
    next.av1 = tu.refs;
    Ok((au, next))
}

/// Whether a temporal unit starts at `q` that checks out as far as it can
/// be read without knowing where it ends.
pub(crate) fn starts(r: &Reader<'_>, q: u64, end: u64, l: &Learned, st: &State) -> bool {
    quick(r, q, l) && unit(r, q, end, Some(l), &l.hdr, &st.av1, Ends::Open).is_ok()
}

/// The sequence header OBU payloads in an `av1C` box's payload (after its
/// four bytes of fields come the configuration OBUs).
fn config_seq(av1c: &[u8]) -> Option<Vec<Vec<u8>>> {
    if av1c.len() < 4 || av1c[0] != 0x81 {
        return None;
    }
    let mut out = Vec::new();
    let mut p = 4usize;
    while p < av1c.len() {
        let o = obu(&av1c[p..]).ok().filter(|o| o.sized)?;
        let body = p.checked_add(usize::try_from(o.header).ok()?)?;
        let end = body.checked_add(usize::try_from(o.size).ok()?)?;
        let payload = av1c.get(body..end)?;
        if o.ty == SEQUENCE_HEADER {
            out.push(payload.to_vec());
        }
        p = end;
    }
    Some(out)
}

/// Learn from the reference's samples (offset, size) and its `av1C`.
pub(crate) fn learn(r: &Reader<'_>, samples: &[(u64, u64)], av1c: &[u8]) -> Option<Learned> {
    let mut all = config_seq(av1c)?;
    let hdr = seq(all.first()?)?;
    let mut l = Learned {
        seq: vec![],
        hdr: hdr.clone(),
        types: 0,
        first_types: 0,
        frame_types: 0,
        ext: 0,
        max_obu: [0; 16],
        max_au: 0,
        bare_keys: false,
        existing_keys: false,
        unsized_last: false,
        sigs: Some(vec![]),
        gop: None,
    };
    let mut refs = Refs::default();
    // The distances between key frames: (the one seen, whether all agree).
    let mut gop: (Option<u32>, bool) = (None, true);
    for (i, &(at, size)) in samples.iter().enumerate() {
        let end = at.checked_add(size)?;
        let tu = unit(r, at, end, None, &hdr, &refs, Ends::Sample).ok()?;
        if tu.shown_key && i > 0 {
            let d = refs.since_key.saturating_add(1);
            match gop.0 {
                None => gop.0 = Some(d),
                Some(g) => gop.1 &= g == d,
            }
        }
        if tu.size != size {
            return None;
        }
        refs = tu.refs;
        l.types |= tu.types;
        l.first_types |= 1 << tu.first;
        l.frame_types |= tu.frame_types;
        l.ext |= tu.ext;
        for (a, b) in l.max_obu.iter_mut().zip(tu.max_obu) {
            *a = (*a).max(b);
        }
        l.max_au = l.max_au.max(size);
        l.bare_keys |= tu.bare_key;
        l.existing_keys |= tu.existing_key;
        l.unsized_last |= tu.unsized_last;
        if let Some(v) = &mut l.sigs {
            for x in tu.sigs {
                if !v.contains(&x) {
                    v.push(x);
                }
            }
            if v.len() > MAX_SIGS {
                l.sigs = None;
            }
        }
        for s in tu.seq {
            if !all.contains(&s) {
                all.push(s);
            }
        }
    }
    // Every sequence header must lay frame headers out the same way.
    if all.len() > 16 || all.iter().any(|s| seq(s).as_ref() != Some(&hdr)) {
        return None;
    }
    l.seq = all;
    l.gop = gop.0.filter(|_| gop.1);
    Some(l)
}

/// A temporal unit may start at `q`.
pub(crate) fn quick(r: &Reader<'_>, q: u64, l: &Learned) -> bool {
    r.u8(q).is_some_and(|b| {
        let ty = (b >> 3) & 15;
        let sized = b & 2 != 0;
        b & 0x81 == 0 && (sized || l.unsized_last) && l.first_types & (1 << ty) != 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obu_headers() {
        let o = obu(&[0x0A, 0x0D]).unwrap_or_else(|_| panic!("an OBU"));
        assert_eq!((o.ty, o.ext, o.header, o.size), (1, false, 2, 13));
        let o = obu(&[0x32, 0x84, 0x0A]).unwrap_or_else(|_| panic!("an OBU"));
        assert_eq!((o.ty, o.header, o.size), (6, 3, 0x504));
        // No size field: the OBU runs to the end of its sample.
        let o = obu(&[0x30, 0x01]).unwrap_or_else(|_| panic!("an OBU"));
        assert_eq!((o.ty, o.header, o.sized), (6, 1, false));
        assert!(matches!(obu(&[0x32, 0x84]), Err(NoAu::Cut)));
    }
}
