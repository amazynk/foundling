//! H.264 and HEVC as they sit in an MP4/MOV `mdat`: access units (one
//! picture each) made of length-prefixed NAL units.
//!
//! Splitting a stream into pictures needs only the NAL unit headers and the
//! first few fields of each slice header (ITU-T H.264 7.3, H.265 7.3): a
//! picture starts with an access unit delimiter, parameter sets or SEI, or
//! with a slice whose `first_mb_in_slice` is 0 (HEVC:
//! `first_slice_segment_in_pic_flag`). The same fields give the checks that
//! tell video from other bytes: NAL types and reference flags the camera
//! uses, the parameter set a slice names, H.264's `frame_num` counting up
//! by one, and the picture order count for the display order.

use super::bits::{Bits, rbsp};
use crate::Reader;

/// The video codec of a rebuilt movie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
    /// Motion JPEG: every picture a JPEG image (older cameras).
    Mjpeg,
    /// Apple ProRes.
    ProRes,
    Av1,
}

/// The codecs whose pictures are made of length-prefixed NAL units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Coding {
    H264,
    Hevc,
}

impl Coding {
    pub(crate) fn public(self) -> VideoCodec {
        match self {
            Self::H264 => VideoCodec::H264,
            Self::Hevc => VideoCodec::Hevc,
        }
    }

    fn header_len(self) -> u64 {
        match self {
            Self::H264 => 1,
            Self::Hevc => 2,
        }
    }
}

/// The fields of a sequence parameter set that slice headers depend on,
/// and the picture size. Two SPS that differ here describe different video.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Sps {
    pub id: u32,
    pub profile: u32,
    pub chroma: u32,
    pub separate_colour_plane: bool,
    pub log2_max_frame_num: u32,
    pub poc_type: u32,
    pub log2_max_poc_lsb: u32,
    pub frame_mbs_only: bool,
    pub width: u32,
    pub height: u32,
    /// The timing the stream carries (VUI and HRD), if any.
    pub hrd: Option<Hrd>,
    /// HEVC: what the rest of the SPS says that the timing needs (also
    /// when the clock and HRD parameters are in the VPS).
    pub hevc: Option<super::hevc::Seq>,
}

/// What an SPS's VUI says about timing: the clock tick, and the lengths
/// of the picture timing SEI's delays (H.264 and H.265 Annex E).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Hrd {
    pub num_units_in_tick: u32,
    pub time_scale: u32,
    pub cpb_len: u32,
    pub dpb_len: u32,
    /// HEVC: how its buffering period and picture timing SEI are laid out.
    pub hevc: Option<super::hevc::SeiLayout>,
}

/// The fields of a picture parameter set that slice headers depend on.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Pps {
    pub id: u32,
    pub sps_id: u32,
    pub dependent_slices: bool,
    pub output_flag: bool,
    pub extra_bits: u32,
    pub entropy_cabac: bool,
}

/// The codec settings from the reference's `avcC`/`hvcC`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Params {
    pub codec: Coding,
    pub len_size: u8,
    pub sps: Vec<Sps>,
    pub pps: Vec<Pps>,
    /// HEVC: the VPS's clock and HRD parameters, for an SPS without them.
    pub vps: Option<super::hevc::VpsTiming>,
}

impl Params {
    /// The timing the stream carries: an SPS's own, or (HEVC) the VPS's
    /// clock and HRD parameters with the first SPS's layout.
    pub(crate) fn hrd(&self) -> Option<Hrd> {
        if let Some(h) = self.sps.iter().find_map(|s| s.hrd) {
            return Some(h);
        }
        let v = self.vps?;
        let seq = self.sps.first()?.hevc?;
        super::hevc::hrd(seq.clock.unwrap_or(v.clock), v.hrd, seq.field_info, seq.ctbs)
    }

    fn pps(&self, id: u32) -> Option<(&Pps, &Sps)> {
        let p = self.pps.iter().find(|p| p.id == id)?;
        let s = self.sps.iter().find(|s| s.id == p.sps_id)?;
        Some((p, s))
    }

    /// The parameter sets of an `avcC` box's payload.
    pub fn from_avcc(c: &[u8]) -> Option<Self> {
        if c.len() < 7 || c[0] != 1 {
            return None;
        }
        let len_size = (c[4] & 3) + 1;
        if len_size == 3 {
            return None;
        }
        let mut p = Params { codec: Coding::H264, len_size, sps: vec![], pps: vec![], vps: None };
        let mut at = 5usize;
        let n_sps = c[at] & 0x1F;
        at += 1;
        for _ in 0..n_sps {
            let (nal, next) = take16(c, at)?;
            at = next;
            if let Some(s) = sps_h264(nal) {
                p.sps.push(s);
            }
        }
        let n_pps = *c.get(at)?;
        at += 1;
        for _ in 0..n_pps {
            let (nal, next) = take16(c, at)?;
            at = next;
            if let Some(s) = pps_h264(nal) {
                p.pps.push(s);
            }
        }
        (!p.sps.is_empty() && !p.pps.is_empty()).then_some(p)
    }

    /// The parameter sets of an `hvcC` box's payload.
    pub fn from_hvcc(c: &[u8]) -> Option<Self> {
        if c.len() < 23 || c[0] != 1 {
            return None;
        }
        let len_size = (c[21] & 3) + 1;
        if len_size == 3 {
            return None;
        }
        let mut p = Params { codec: Coding::Hevc, len_size, sps: vec![], pps: vec![], vps: None };
        let arrays = c[22];
        let mut at = 23usize;
        for _ in 0..arrays {
            let ty = *c.get(at)? & 0x3F;
            let n = u16::from_be_bytes([*c.get(at + 1)?, *c.get(at + 2)?]);
            at += 3;
            for _ in 0..n {
                let (nal, next) = take16(c, at)?;
                at = next;
                match ty {
                    32 if p.vps.is_none() => p.vps = super::hevc::vps(nal),
                    33 => p.sps.extend(sps_hevc(nal)),
                    34 => p.pps.extend(pps_hevc(nal)),
                    _ => {}
                }
            }
        }
        (!p.sps.is_empty() && !p.pps.is_empty()).then_some(p)
    }

    /// Whether an in-band parameter set agrees with the reference's.
    fn agrees(&self, ty: u8, nal: &[u8]) -> bool {
        match (self.codec, ty) {
            (Coding::H264, 7) => sps_h264(nal).is_some_and(|s| self.sps.contains(&s)),
            (Coding::H264, 8) => pps_h264(nal).is_some_and(|s| self.pps.contains(&s)),
            (Coding::Hevc, 33) => sps_hevc(nal).is_some_and(|s| self.sps.contains(&s)),
            (Coding::Hevc, 34) => pps_hevc(nal).is_some_and(|s| self.pps.contains(&s)),
            _ => true,
        }
    }
}

fn take16(c: &[u8], at: usize) -> Option<(&[u8], usize)> {
    let n = usize::from(u16::from_be_bytes([*c.get(at)?, *c.get(at + 1)?]));
    let end = at.checked_add(2 + n)?;
    Some((c.get(at + 2..end)?, end))
}

/// H.264 SPS (7.3.2.1.1), from the NAL unit including its header byte.
pub(crate) fn sps_h264(nal: &[u8]) -> Option<Sps> {
    let d = rbsp(nal.get(1..)?);
    let mut b = Bits::new(&d);
    let profile = b.u(8)?;
    b.u(16)?; // constraint flags, level
    let id = b.ue()?;
    if id > 31 {
        return None;
    }
    let mut s = Sps { id, profile, chroma: 1, ..Sps::default() };
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        s.chroma = b.ue()?;
        if s.chroma > 3 {
            return None;
        }
        if s.chroma == 3 {
            s.separate_colour_plane = b.flag()?;
        }
        b.ue()?;
        b.ue()?;
        b.flag()?;
        if b.flag()? {
            let lists = if s.chroma == 3 { 12 } else { 8 };
            for i in 0..lists {
                if b.flag()? {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i64, 8i64);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + b.se()? + 256).rem_euclid(256);
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    s.log2_max_frame_num = b.ue()?.checked_add(4).filter(|&v| v <= 16)?;
    s.poc_type = b.ue()?;
    match s.poc_type {
        0 => s.log2_max_poc_lsb = b.ue()?.checked_add(4).filter(|&v| v <= 16)?,
        1 => {
            b.flag()?;
            b.se()?;
            b.se()?;
            let n = b.ue()?;
            if n > 255 {
                return None;
            }
            for _ in 0..n {
                b.se()?;
            }
        }
        2 => {}
        _ => return None,
    }
    b.ue()?; // max_num_ref_frames
    b.flag()?; // gaps_in_frame_num_value_allowed_flag
    let w = b.ue()?;
    let h = b.ue()?;
    s.frame_mbs_only = b.flag()?;
    s.width = w.checked_add(1)?.checked_mul(16)?;
    s.height = h.checked_add(1)?.checked_mul(if s.frame_mbs_only { 16 } else { 32 })?;
    // What follows only matters for timing: an SPS whose VUI can't be read
    // is still the same SPS.
    s.hrd = vui_h264(&mut b, s.frame_mbs_only);
    Some(s)
}

/// The timing in an H.264 SPS's VUI (E.1.1), read after
/// `frame_mbs_only_flag`: only when it gives a clock and HRD parameters
/// (the lengths of the picture timing SEI's fields).
fn vui_h264(b: &mut Bits<'_>, frame_mbs_only: bool) -> Option<Hrd> {
    if !frame_mbs_only {
        b.flag()?; // mb_adaptive_frame_field_flag
    }
    b.flag()?; // direct_8x8_inference_flag
    if b.flag()? {
        for _ in 0..4 {
            b.ue()?; // frame cropping
        }
    }
    if !b.flag()? {
        return None; // no VUI
    }
    if b.flag()? && b.u(8)? == 255 {
        b.u(32)?; // sar_width, sar_height
    }
    if b.flag()? {
        b.flag()?; // overscan_appropriate_flag
    }
    if b.flag()? {
        b.u(4)?; // video_format, video_full_range_flag
        if b.flag()? {
            b.u(24)?; // colour description
        }
    }
    if b.flag()? {
        b.ue()?;
        b.ue()?; // chroma sample locations
    }
    if !b.flag()? {
        return None; // no timing_info
    }
    let num_units_in_tick = b.u(32)?;
    let time_scale = b.u(32)?;
    b.flag()?; // fixed_frame_rate_flag
    let nal = if b.flag()? { Some(hrd_h264(b)?) } else { None };
    let vcl = if b.flag()? { Some(hrd_h264(b)?) } else { None };
    let (cpb_len, dpb_len) = nal.or(vcl)?;
    if num_units_in_tick == 0 || time_scale == 0 {
        return None;
    }
    Some(Hrd { num_units_in_tick, time_scale, cpb_len, dpb_len, hevc: None })
}

/// `hrd_parameters()` (E.1.2): the lengths of `cpb_removal_delay` and
/// `dpb_output_delay`.
fn hrd_h264(b: &mut Bits<'_>) -> Option<(u32, u32)> {
    let cpbs = b.ue()?;
    if cpbs > 31 {
        return None;
    }
    b.u(8)?; // bit_rate_scale, cpb_size_scale
    for _ in 0..=cpbs {
        b.ue()?;
        b.ue()?;
        b.flag()?;
    }
    b.u(5)?; // initial_cpb_removal_delay_length_minus1
    let cpb = b.u(5)? + 1;
    let dpb = b.u(5)? + 1;
    b.u(5)?; // time_offset_length
    Some((cpb, dpb))
}

/// What an H.264 SEI NAL unit says about a picture's timing (D.1.2,
/// D.1.3): whether it starts a buffering period, and its picture timing
/// delays, in clock ticks.
fn sei_h264(nal: &[u8], hrd: &Hrd, t: &mut PicTiming) {
    let d = rbsp(nal.get(1..).unwrap_or_default());
    let mut at = 0usize;
    for _ in 0..64 {
        // The last byte is the RBSP's trailing bits.
        if at + 2 > d.len() {
            return;
        }
        let num = |at: &mut usize| -> Option<usize> {
            let mut v = 0usize;
            loop {
                let x = *d.get(*at)?;
                *at += 1;
                v = v.checked_add(usize::from(x))?;
                if x != 0xFF {
                    return Some(v);
                }
            }
        };
        let (Some(ty), Some(size)) = (num(&mut at), num(&mut at)) else { return };
        let Some(body) = at.checked_add(size).and_then(|e| d.get(at..e)) else { return };
        match ty {
            0 => t.bp = true,
            1 => {
                let mut b = Bits::new(body);
                if let (Some(cpb), Some(dpb)) = (b.u(hrd.cpb_len), b.u(hrd.dpb_len)) {
                    t.delays = Some((cpb, dpb));
                }
            }
            _ => {}
        }
        at += size;
    }
}

/// A picture's timing from its SEI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct PicTiming {
    /// A buffering period starts with this picture.
    pub bp: bool,
    /// `cpb_removal_delay` and `dpb_output_delay`, in clock ticks.
    pub delays: Option<(u32, u32)>,
}

/// H.264 PPS (7.3.2.2), the first fields.
pub(crate) fn pps_h264(nal: &[u8]) -> Option<Pps> {
    let d = rbsp(nal.get(1..)?);
    let mut b = Bits::new(&d);
    let id = b.ue()?;
    let sps_id = b.ue()?;
    if id > 255 || sps_id > 31 {
        return None;
    }
    let entropy_cabac = b.flag()?;
    b.flag()?;
    Some(Pps { id, sps_id, entropy_cabac, ..Pps::default() })
}

/// HEVC SPS (7.3.2.2.1): the fields slice headers depend on, up to
/// `log2_max_pic_order_cnt_lsb_minus4`, then the rest for its timing.
pub(crate) fn sps_hevc(nal: &[u8]) -> Option<Sps> {
    let d = rbsp(nal.get(2..)?);
    let mut b = Bits::new(&d);
    b.u(4)?;
    let sub = b.u(3)?;
    if sub > 6 {
        return None;
    }
    b.flag()?;
    let profile = super::hevc::profile_tier_level(&mut b, sub)?;
    let id = b.ue()?;
    if id > 15 {
        return None;
    }
    let mut s = Sps { id, profile, frame_mbs_only: true, ..Sps::default() };
    s.chroma = b.ue()?;
    if s.chroma > 3 {
        return None;
    }
    if s.chroma == 3 {
        s.separate_colour_plane = b.flag()?;
    }
    s.width = b.ue()?;
    s.height = b.ue()?;
    if b.flag()? {
        for _ in 0..4 {
            b.ue()?;
        }
    }
    b.ue()?;
    b.ue()?;
    s.log2_max_poc_lsb = b.ue()?.checked_add(4).filter(|&v| v <= 16)?;
    // What follows only matters for timing: an SPS whose rest can't be
    // read is still the same SPS.
    if let Some((seq, hrd)) = super::hevc::sps_rest(&mut b, sub, s.log2_max_poc_lsb, s.width, s.height) {
        s.hevc = Some(seq);
        s.hrd = hrd;
    }
    Some(s)
}

/// HEVC PPS (7.3.2.3), the first fields.
pub(crate) fn pps_hevc(nal: &[u8]) -> Option<Pps> {
    let d = rbsp(nal.get(2..)?);
    let mut b = Bits::new(&d);
    let id = b.ue()?;
    let sps_id = b.ue()?;
    if id > 63 || sps_id > 15 {
        return None;
    }
    let dependent_slices = b.flag()?;
    let output_flag = b.flag()?;
    let extra_bits = b.u(3)?;
    Some(Pps { id, sps_id, dependent_slices, output_flag, extra_bits, entropy_cabac: true })
}

/// A NAL unit header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Nal {
    pub ty: u8,
    /// H.264 `nal_ref_idc`; HEVC: 1 unless a sub-layer non-reference picture.
    pub ref_idc: u8,
    /// HEVC `nuh_temporal_id_plus1`; 1 for H.264.
    pub tid: u8,
}

fn nal_header(codec: Coding, b0: u8, b1: u8) -> Option<Nal> {
    if b0 & 0x80 != 0 {
        return None;
    }
    match codec {
        Coding::H264 => {
            // 0 and 24–31 are unspecified.
            let ty = b0 & 0x1F;
            (1..=23).contains(&ty).then_some(Nal { ty, ref_idc: (b0 >> 5) & 3, tid: 1 })
        }
        Coding::Hevc => {
            let ty = (b0 >> 1) & 0x3F;
            let layer = ((b0 & 1) << 5) | (b1 >> 3);
            let tid = b1 & 7;
            let sub_layer_non_ref = ty <= 14 && ty % 2 == 0;
            // 48–63 are unspecified.
            (layer == 0 && tid != 0 && ty <= 47).then_some(Nal { ty, ref_idc: u8::from(!sub_layer_non_ref), tid })
        }
    }
}

fn is_vcl(codec: Coding, ty: u8) -> bool {
    match codec {
        Coding::H264 => (1..=5).contains(&ty),
        Coding::Hevc => ty <= 31,
    }
}

/// A non-VCL NAL unit that can only come before a picture's slices: one
/// after a slice starts the next access unit.
fn starts_au(codec: Coding, ty: u8) -> bool {
    match codec {
        Coding::H264 => matches!(ty, 6..=9 | 14..=18),
        Coding::Hevc => matches!(ty, 32..=35 | 39 | 41..=44 | 48..=55),
    }
}

fn is_param_set(codec: Coding, ty: u8) -> bool {
    match codec {
        Coding::H264 => matches!(ty, 7 | 8),
        Coding::Hevc => matches!(ty, 33 | 34),
    }
}

/// A random access point: H.264 IDR, HEVC IRAP (BLA, IDR, CRA).
fn is_sync(codec: Coding, ty: u8) -> bool {
    match codec {
        Coding::H264 => ty == 5,
        Coding::Hevc => (16..=21).contains(&ty),
    }
}

/// Where the picture order count starts again: H.264 IDR, HEVC IDR and BLA.
fn resets_poc(codec: Coding, ty: u8) -> bool {
    match codec {
        Coding::H264 => ty == 5,
        Coding::Hevc => (16..=20).contains(&ty),
    }
}

/// What a slice header says, as far as it's read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Slice {
    /// The first slice of a picture.
    pub first: bool,
    /// H.264 `slice_type % 5`; HEVC `slice_type`.
    pub kind: u32,
    pub frame_num: u32,
    /// `log2_max_frame_num` of its SPS.
    pub frame_num_bits: u32,
    pub poc_lsb: Option<u32>,
    /// `log2_max_pic_order_cnt_lsb` of its SPS.
    pub poc_bits: u32,
}

/// The slice header of a VCL NAL unit (`nal`, from its header byte on).
fn slice(params: &Params, nal_ty: u8, nal: &[u8]) -> Option<Slice> {
    match params.codec {
        Coding::H264 => {
            let d = rbsp(nal.get(1..)?);
            let mut b = Bits::new(&d);
            let first_mb = b.ue()?;
            let kind = b.ue()?;
            if kind > 9 {
                return None;
            }
            let (_, sps) = params.pps(b.ue()?)?;
            if sps.separate_colour_plane {
                b.u(2)?;
            }
            let frame_num = b.u(sps.log2_max_frame_num)?;
            if !sps.frame_mbs_only && b.flag()? {
                b.flag()?;
            }
            if nal_ty == 5 {
                b.ue()?;
            }
            let poc_lsb = if sps.poc_type == 0 { Some(b.u(sps.log2_max_poc_lsb)?) } else { None };
            Some(Slice {
                first: first_mb == 0,
                kind: kind % 5,
                frame_num,
                frame_num_bits: sps.log2_max_frame_num,
                poc_lsb,
                poc_bits: sps.log2_max_poc_lsb,
            })
        }
        Coding::Hevc => {
            let d = rbsp(nal.get(2..)?);
            let mut b = Bits::new(&d);
            let first = b.flag()?;
            if (16..=23).contains(&nal_ty) {
                b.flag()?;
            }
            let (pps, sps) = params.pps(b.ue()?)?;
            if !first {
                return Some(Slice { first, kind: 0, frame_num: 0, frame_num_bits: 0, poc_lsb: None, poc_bits: 0 });
            }
            b.skip(pps.extra_bits as usize)?;
            let kind = b.ue()?;
            if kind > 2 {
                return None;
            }
            if pps.output_flag {
                b.flag()?;
            }
            if sps.separate_colour_plane {
                b.u(2)?;
            }
            let poc_lsb = if matches!(nal_ty, 19 | 20) { Some(0) } else { Some(b.u(sps.log2_max_poc_lsb)?) };
            Some(Slice { first, kind, frame_num: 0, frame_num_bits: 0, poc_lsb, poc_bits: sps.log2_max_poc_lsb })
        }
    }
}

/// How strictly H.264's `frame_num` is checked, as the reference showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum FrameNum {
    /// One more than the last reference picture's.
    Strict,
    /// That, or the same as the last reference picture's.
    Lenient,
    #[default]
    Off,
}

/// What the reference's video looks like, for telling the same camera's
/// video from other bytes.
#[derive(Debug, Clone, Default)]
pub(crate) struct Learned {
    /// NAL unit types seen (bit per type).
    pub types: u64,
    /// The types an access unit starts with.
    pub first_types: u64,
    /// H.264: the `nal_ref_idc` values seen per type (bit per value).
    pub ref_idc: [u8; 32],
    /// HEVC: the temporal ids seen (bit per `nuh_temporal_id_plus1`).
    pub tids: u8,
    pub slice_kinds: u16,
    /// Pictures made of more than one slice were seen.
    pub multi_slice: bool,
    pub max_nal: u64,
    pub max_au: u64,
    pub frame_num: FrameNum,
}

impl Learned {
    fn nal_bound(&self) -> u64 {
        (self.max_nal.saturating_mul(4)).clamp(1 << 20, 64 << 20)
    }

    fn au_bound(&self) -> u64 {
        (self.max_au.saturating_mul(4)).clamp(2 << 20, 256 << 20)
    }

    fn knows(&self, codec: Coding, n: Nal) -> bool {
        let typed = self.types & (1u64 << n.ty) != 0;
        match codec {
            Coding::H264 => typed && self.ref_idc[usize::from(n.ty & 31)] & (1 << n.ref_idc) != 0,
            Coding::Hevc => typed && self.tids & (1 << n.tid) != 0,
        }
    }
}

/// Where decoding stands, for the checks that look back (H.264
/// `frame_num`) and for the picture order count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct State {
    prev_ref_frame_num: Option<u32>,
    prev_poc_msb: i64,
    prev_poc_lsb: i64,
    /// Counts the points where the picture order count starts again.
    epoch: u32,
    /// Pictures since the start (for streams without a picture order count).
    count: u64,
    started: bool,
    /// AV1: the order hints of the reference frames and of the last frame
    /// shown.
    pub(crate) av1: super::av1::Refs,
}

/// A picture of a codec without a picture order count: shown in the order
/// it is stored, `size` bytes long.
pub(crate) fn plain(size: u64, sync: bool, state: &State) -> (Au, State) {
    let mut st = *state;
    st.count += 1;
    (Au { size, sync, order: (st.epoch, st.count as i64), timing: None }, st)
}

/// One picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Au {
    pub size: u64,
    pub sync: bool,
    /// Display order: (epoch, picture order count).
    pub order: (u32, i64),
    /// H.264 or HEVC: the timing its SEI gives (when the stream carries it).
    pub timing: Option<PicTiming>,
}

/// Why no picture starts at a place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoAu {
    /// The data ends inside it.
    Cut,
    /// What's there isn't this camera's video.
    Bad,
    /// A parameter set that differs from the reference's: video recorded
    /// with other settings.
    Mismatch,
}

/// What one picture's NAL units hold, read with its size known (the
/// reference's own sample tables).
#[derive(Debug, Clone, Default)]
pub(crate) struct SampleNals {
    pub nals: Vec<(Nal, u64, Option<Slice>)>,
}

/// The NAL units of a reference sample of `size` bytes at `at`, which must
/// chain exactly to its end.
pub(crate) fn sample_nals(r: &Reader<'_>, at: u64, size: u64, params: &Params) -> Option<SampleNals> {
    let ls = u64::from(params.len_size);
    let hl = params.codec.header_len();
    let mut out = SampleNals::default();
    let mut p = 0u64;
    while p < size {
        let h = r.bytes(at + p, (ls + hl) as usize)?;
        let n = h[..ls as usize].iter().fold(0u64, |v, &b| (v << 8) | u64::from(b));
        let b1 = if hl == 2 { h[ls as usize + 1] } else { 0 };
        let nal = nal_header(params.codec, h[ls as usize], b1)?;
        if n < hl || p + ls + n > size || out.nals.len() > 4096 {
            return None;
        }
        let sl = if is_vcl(params.codec, nal.ty) {
            let head = r.bytes(at + p + ls, n.min(64) as usize)?;
            slice(params, nal.ty, &head)
        } else {
            None
        };
        out.nals.push((nal, n, sl));
        p += ls + n;
    }
    Some(out)
}

/// The picture starting at stream offset `at`, reading no further than
/// `end`, checked against what the reference showed. Also returns the
/// state after it.
pub(crate) fn picture(
    r: &Reader<'_>,
    at: u64,
    end: u64,
    params: &Params,
    learned: &Learned,
    state: &State,
) -> Result<(Au, State), NoAu> {
    let codec = params.codec;
    let ls = u64::from(params.len_size);
    let hl = codec.header_len();
    let (nal_bound, au_bound) = (learned.nal_bound(), learned.au_bound());
    let mut p = at;
    let mut first: Option<(Nal, Slice)> = None;
    let mut sync = false;
    let hrd = params.hrd();
    let mut timing: Option<PicTiming> = None;
    // An SEI that doesn't read as the HRD parameters lay it out.
    let mut timing_bad = false;
    let mut nals = 0u32;
    loop {
        if p >= end || p + ls + hl > end {
            if first.is_some() {
                break;
            }
            return Err(NoAu::Cut);
        }
        let Some(h) = r.bytes(p, (ls + hl) as usize) else { return Err(NoAu::Cut) };
        let n = h[..ls as usize].iter().fold(0u64, |v, &b| (v << 8) | u64::from(b));
        let b1 = if hl == 2 { h[ls as usize + 1] } else { 0 };
        let nal =
            nal_header(codec, h[ls as usize], b1).filter(|&x| n >= hl && n <= nal_bound && learned.knows(codec, x));
        let Some(nal) = nal else {
            if first.is_some() {
                break;
            }
            return Err(NoAu::Bad);
        };
        if nals == 0 && learned.first_types & (1u64 << nal.ty) == 0 {
            return Err(NoAu::Bad);
        }
        let fits = p + ls + n <= end;
        if is_vcl(codec, nal.ty) {
            let Some(head) = r.bytes(p + ls, n.min(64).min(end.saturating_sub(p + ls)) as usize) else {
                return Err(NoAu::Cut);
            };
            let sl = slice(params, nal.ty, &head);
            let Some(sl) = sl.filter(|s| learned.slice_kinds & (1 << s.kind) != 0) else {
                if first.is_some() {
                    break;
                }
                return Err(if fits { NoAu::Bad } else { NoAu::Cut });
            };
            match (&first, sl.first) {
                (Some(_), true) => break,
                (None, false) => return Err(NoAu::Bad),
                (Some(_), false) if !learned.multi_slice => break,
                (None, true) => {
                    check_frame_num(codec, learned, state, nal, &sl)?;
                    first = Some((nal, sl));
                }
                (Some(_), false) => {}
            }
            if !fits {
                return Err(NoAu::Cut);
            }
            sync |= is_sync(codec, nal.ty);
        } else {
            if starts_au(codec, nal.ty) && first.is_some() {
                break;
            }
            if !fits {
                return Err(NoAu::Cut);
            }
            match (&hrd, codec, nal.ty) {
                (Some(h), Coding::H264, 6) => {
                    let Some(body) = r.bytes(p + ls, n.min(1024) as usize) else { return Err(NoAu::Cut) };
                    sei_h264(&body, h, timing.get_or_insert_default());
                }
                (Some(h), Coding::Hevc, 39) => {
                    let Some(body) = r.bytes(p + ls, n.min(4096) as usize) else { return Err(NoAu::Cut) };
                    timing_bad |= !super::hevc::sei(&body, h, timing.get_or_insert_default());
                }
                _ => {}
            }
            if is_param_set(codec, nal.ty) {
                let Some(body) = r.bytes(p + ls, n.min(4096) as usize) else { return Err(NoAu::Cut) };
                if !params.agrees(nal.ty, &body) {
                    return Err(NoAu::Mismatch);
                }
            }
        }
        p += ls + n;
        nals += 1;
        if nals > 4096 || p - at > au_bound {
            return Err(NoAu::Bad);
        }
    }
    let (mut au, st) = finish(at, p, first, sync, codec, state);
    au.timing = timing.filter(|t| t.delays.is_some() && !timing_bad);
    Ok((au, st))
}

fn check_frame_num(codec: Coding, learned: &Learned, state: &State, nal: Nal, sl: &Slice) -> Result<(), NoAu> {
    if codec != Coding::H264 || learned.frame_num == FrameNum::Off {
        return Ok(());
    }
    if nal.ty == 5 {
        return if sl.frame_num == 0 { Ok(()) } else { Err(NoAu::Bad) };
    }
    let Some(prev) = state.prev_ref_frame_num else { return Ok(()) };
    let ok = sl.frame_num == next_frame_num(prev, sl.frame_num_bits)
        || (learned.frame_num == FrameNum::Lenient && sl.frame_num == prev);
    if ok { Ok(()) } else { Err(NoAu::Bad) }
}

/// `prev + 1`, wrapping at `MaxFrameNum`.
fn next_frame_num(prev: u32, bits: u32) -> u32 {
    let max = 1u64 << bits.min(16);
    ((u64::from(prev) + 1) % max) as u32
}

/// The picture is `at..p`: work out its display order and the state after it.
fn finish(at: u64, p: u64, first: Option<(Nal, Slice)>, sync: bool, codec: Coding, state: &State) -> (Au, State) {
    let mut st = *state;
    st.count += 1;
    let Some((nal, sl)) = first else {
        return (Au { size: p - at, sync, order: (st.epoch, st.count as i64), timing: None }, st);
    };
    if codec == Coding::H264 && nal.ref_idc != 0 {
        st.prev_ref_frame_num = Some(sl.frame_num);
    }
    if codec == Coding::H264 && nal.ty == 5 {
        st.prev_ref_frame_num = Some(sl.frame_num);
    }
    let reset = resets_poc(codec, nal.ty) || (codec == Coding::Hevc && nal.ty == 21 && !st.started);
    st.started = true;
    let order = match sl.poc_lsb {
        None => (st.epoch, st.count as i64),
        Some(lsb) => {
            let lsb = i64::from(lsb);
            if reset {
                st.epoch += 1;
                st.prev_poc_msb = 0;
                st.prev_poc_lsb = 0;
            }
            // The wrap point, `MaxPicOrderCntLsb`.
            let max = 1i64 << sl.poc_bits.min(16);
            let msb = if reset {
                0
            } else if lsb < st.prev_poc_lsb && st.prev_poc_lsb - lsb >= max / 2 {
                st.prev_poc_msb + max
            } else if lsb > st.prev_poc_lsb && lsb - st.prev_poc_lsb > max / 2 {
                st.prev_poc_msb - max
            } else {
                st.prev_poc_msb
            };
            let keeps = match codec {
                Coding::H264 => nal.ref_idc != 0,
                Coding::Hevc => nal.tid == 1 && nal.ref_idc != 0 && !(6..=9).contains(&nal.ty),
            };
            if keeps || reset {
                st.prev_poc_msb = msb;
                st.prev_poc_lsb = lsb;
            }
            (st.epoch, msb + lsb)
        }
    };
    (Au { size: p - at, sync, order, timing: None }, st)
}

/// Learn what the reference's video looks like from its samples (in
/// decode order: offset and size), then check that splitting by access
/// units gives back exactly those samples. `None` if it doesn't.
pub(crate) fn learn(r: &Reader<'_>, samples: &[(u64, u64)], params: &Params) -> Option<Learned> {
    let codec = params.codec;
    let mut l = Learned::default();
    let mut strict = true;
    let mut lenient = true;
    let mut prev_ref: Option<u32> = None;
    let mut infos = Vec::new();
    for &(at, size) in samples {
        let s = sample_nals(r, at, size, params)?;
        let (first_nal, _, _) = *s.nals.first()?;
        l.first_types |= 1 << first_nal.ty;
        let mut slices = 0;
        let mut pic: Option<(Nal, Slice)> = None;
        for &(nal, n, sl) in &s.nals {
            l.types |= 1 << nal.ty;
            l.ref_idc[usize::from(nal.ty & 31)] |= 1 << nal.ref_idc;
            l.tids |= 1 << nal.tid;
            l.max_nal = l.max_nal.max(n);
            if is_vcl(codec, nal.ty) {
                let sl = sl?;
                l.slice_kinds |= 1 << sl.kind;
                slices += 1;
                if sl.first && pic.is_none() {
                    pic = Some((nal, sl));
                }
            }
        }
        if slices > 1 {
            l.multi_slice = true;
        }
        let (nal, sl) = pic?;
        if codec == Coding::H264 {
            if nal.ty == 5 {
                strict &= sl.frame_num == 0;
                lenient &= sl.frame_num == 0;
                prev_ref = Some(sl.frame_num);
            } else if let Some(p) = prev_ref {
                strict &= sl.frame_num == next_frame_num(p, sl.frame_num_bits);
                lenient &= sl.frame_num == next_frame_num(p, sl.frame_num_bits) || sl.frame_num == p;
            }
            if nal.ref_idc != 0 {
                prev_ref = Some(sl.frame_num);
            }
        }
        l.max_au = l.max_au.max(size);
        infos.push(s);
    }
    l.frame_num = if codec != Coding::H264 {
        FrameNum::Off
    } else if strict {
        FrameNum::Strict
    } else if lenient {
        FrameNum::Lenient
    } else {
        FrameNum::Off
    };
    // Splitting the reference's own samples must give them back.
    let mut st = State::default();
    for (i, &(at, size)) in samples.iter().enumerate() {
        // Up to the end of the next sample when it follows directly, so a
        // boundary in the wrong place shows.
        let end = match samples.get(i + 1) {
            Some(&(n, ns)) if n == at + size => n + ns,
            _ => at + size,
        };
        let (au, next) = picture(r, at, end, params, &l, &st).ok()?;
        if au.size != size {
            return None;
        }
        st = next;
    }
    Some(l)
}

/// Whether some H.264 or HEVC stream, with any settings, seems to start at
/// `at`: a few NAL units in a row with sensible headers. Used to tell
/// "different settings" from "no video at all".
pub(crate) fn looks_like_video(r: &Reader<'_>, at: u64, end: u64) -> bool {
    for codec in [Coding::H264, Coding::Hevc] {
        for ls in [4u64, 2, 1] {
            let hl = codec.header_len();
            let mut p = at;
            let mut ok = 0;
            while ok < 4 {
                let Some(h) = r.bytes(p, (ls + hl) as usize) else { break };
                let n = h[..ls as usize].iter().fold(0u64, |v, &b| (v << 8) | u64::from(b));
                let b1 = if hl == 2 { h[ls as usize + 1] } else { 0 };
                let Some(nal) = nal_header(codec, h[ls as usize], b1) else { break };
                let plausible = match codec {
                    Coding::H264 => matches!(nal.ty, 1 | 5..=9),
                    Coding::Hevc => matches!(nal.ty, 0..=9 | 16..=21 | 32..=40),
                };
                if !plausible || n < hl || n > 16 << 20 || p + ls + n > end {
                    break;
                }
                p += ls + n;
                ok += 1;
            }
            if ok >= 3 {
                return true;
            }
        }
    }
    false
}
