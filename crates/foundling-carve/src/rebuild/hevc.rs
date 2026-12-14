//! The timing an HEVC stream carries (ITU-T H.265): the clock its VUI (or
//! its VPS) declares, the HRD parameters that give the lengths of the
//! picture timing SEI's fields (Annex E), and the buffering period and
//! picture timing SEI messages themselves (Annex D).
//!
//! The VUI sits at the end of the SPS, behind the scaling lists, the
//! short-term reference picture sets and the long-term reference pictures,
//! so the whole SPS is read (7.3.2.2.1), each loop bounded by the limits
//! the specification sets. As for H.264, the timing is only used when the
//! reference's own index agrees with it (`timing`).

use super::bits::{Bits, rbsp};
use super::video::{Hrd, PicTiming};

/// What the rest of an HEVC SPS says that the timing needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Seq {
    /// `frame_field_info_present_flag`: picture timing SEI start with
    /// `pic_struct`.
    pub field_info: bool,
    /// The VUI's clock (`vui_num_units_in_tick`, `vui_time_scale`).
    pub clock: Option<(u32, u32)>,
    /// `PicSizeInCtbsY`: the most decoding units a picture has.
    pub ctbs: u32,
}

/// The sub-picture HRD parameters (E.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SubPic {
    /// `du_cpb_removal_delay_increment_length_minus1 + 1`.
    pub du_inc_len: u32,
    /// `sub_pic_cpb_params_in_pic_timing_sei_flag`.
    pub in_pic_timing: bool,
    /// `dpb_output_delay_du_length_minus1 + 1`.
    pub dpb_du_len: u32,
}

/// `hrd_parameters()` (E.2.2), as far as the SEI need it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HrdParams {
    pub nal: bool,
    pub vcl: bool,
    pub sub_pic: Option<SubPic>,
    /// `initial_cpb_removal_delay_length_minus1 + 1`.
    pub initial_len: u32,
    /// `au_cpb_removal_delay_length_minus1 + 1`.
    pub cpb_len: u32,
    /// `dpb_output_delay_length_minus1 + 1`.
    pub dpb_len: u32,
    /// `CpbCnt` of the highest sub-layer.
    pub cpb_cnt: u32,
}

/// How an HEVC stream's SEI are laid out: what `Hrd` carries for HEVC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SeiLayout {
    pub field_info: bool,
    pub hrd: HrdParams,
    pub ctbs: u32,
}

/// The timing of a VPS (7.3.2.1): its clock and the HRD parameters of the
/// layer set of the base layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VpsTiming {
    pub clock: (u32, u32),
    pub hrd: HrdParams,
}

/// The `Hrd` of a clock, HRD parameters and SPS: only when the HRD
/// parameters give the picture timing SEI its delays.
pub(crate) fn hrd(clock: (u32, u32), h: HrdParams, field_info: bool, ctbs: u32) -> Option<Hrd> {
    let (num_units_in_tick, time_scale) = clock;
    if num_units_in_tick == 0 || time_scale == 0 || !(h.nal || h.vcl) {
        return None;
    }
    Some(Hrd {
        num_units_in_tick,
        time_scale,
        cpb_len: h.cpb_len,
        dpb_len: h.dpb_len,
        hevc: Some(SeiLayout { field_info, hrd: h, ctbs }),
    })
}

/// `profile_tier_level(1, max_sub_layers_minus1)` (7.3.3): the general
/// profile, and every sub-layer's profile and level when present.
pub(crate) fn profile_tier_level(b: &mut Bits<'_>, sub: u32) -> Option<u32> {
    b.u(2)?; // general_profile_space
    b.flag()?; // general_tier_flag
    let profile = b.u(5)?;
    // Compatibility flags (32), four source flags, 43 constraint bits,
    // one more, and general_level_idc.
    b.skip(32 + 4 + 43 + 1 + 8)?;
    let mut present = Vec::with_capacity(sub as usize);
    for _ in 0..sub {
        present.push((b.flag()?, b.flag()?));
    }
    if sub > 0 {
        b.skip(2 * (8 - sub as usize))?; // reserved_zero_2bits
    }
    for (p, l) in present {
        if p {
            b.skip(88)?;
        }
        if l {
            b.skip(8)?;
        }
    }
    Some(profile)
}

/// `scaling_list_data()` (7.3.4): read and checked against the ranges
/// 7.4.5 gives.
fn scaling_list_data(b: &mut Bits<'_>) -> Option<()> {
    for size_id in 0..4u32 {
        let step = if size_id == 3 { 3 } else { 1 };
        let mut matrix_id = 0u32;
        while matrix_id < 6 {
            if !b.flag()? {
                // scaling_list_pred_matrix_id_delta
                let delta = b.ue()?;
                if delta > matrix_id / step {
                    return None;
                }
            } else {
                let coefs = 64.min(1u32 << (4 + (size_id << 1)));
                if size_id > 1 {
                    let dc = b.se()?;
                    if !(-7..=247).contains(&dc) {
                        return None;
                    }
                }
                for _ in 0..coefs {
                    let d = b.se()?;
                    if !(-128..=127).contains(&d) {
                        return None;
                    }
                }
            }
            matrix_id += step;
        }
    }
    Some(())
}

/// A short-term reference picture set's delta POCs (`DeltaPocS0`, `DeltaPocS1`).
#[derive(Debug, Clone, Default)]
struct Rps {
    s0: Vec<i32>,
    s1: Vec<i32>,
}

/// The most pictures a reference picture set holds (`sps_max_dec_pic_buffering_minus1 + 1` ≤ 16).
const MAX_DPB: usize = 16;

/// `st_ref_pic_set(idx)` in an SPS (7.3.7), with the delta POCs derived
/// as 7.4.8 says (equations 7-61 and 7-62), so that a later set predicted
/// from this one can be read. `max_dec` is
/// `sps_max_dec_pic_buffering_minus1` of the highest sub-layer.
fn st_ref_pic_set(b: &mut Bits<'_>, idx: usize, sets: &[Rps], max_dec: u32) -> Option<Rps> {
    let inter = idx != 0 && b.flag()?;
    if inter {
        // In an SPS, delta_idx_minus1 isn't sent: the set before.
        let r = sets.get(idx.checked_sub(1)?)?;
        let sign = b.flag()?;
        let abs = b.ue()?;
        if abs > (1 << 15) - 1 {
            return None;
        }
        let delta = if sign { -(abs as i32 + 1) } else { abs as i32 + 1 };
        let n = r.s0.len() + r.s1.len();
        let mut used = Vec::with_capacity(n + 1);
        let mut use_delta = Vec::with_capacity(n + 1);
        for _ in 0..=n {
            let u = b.flag()?;
            used.push(u);
            use_delta.push(if u { true } else { b.flag()? });
        }
        let (neg, pos) = (r.s0.len(), r.s1.len());
        let mut out = Rps::default();
        for j in (0..pos).rev() {
            let d = r.s1[j].checked_add(delta)?;
            if d < 0 && use_delta[neg + j] {
                out.s0.push(d);
            }
        }
        if delta < 0 && use_delta[n] {
            out.s0.push(delta);
        }
        for j in 0..neg {
            let d = r.s0[j].checked_add(delta)?;
            if d < 0 && use_delta[j] {
                out.s0.push(d);
            }
        }
        for j in (0..neg).rev() {
            let d = r.s0[j].checked_add(delta)?;
            if d > 0 && use_delta[j] {
                out.s1.push(d);
            }
        }
        if delta > 0 && use_delta[n] {
            out.s1.push(delta);
        }
        for j in 0..pos {
            let d = r.s1[j].checked_add(delta)?;
            if d > 0 && use_delta[neg + j] {
                out.s1.push(d);
            }
        }
        if out.s0.len() + out.s1.len() > MAX_DPB {
            return None;
        }
        return Some(out);
    }
    let neg = b.ue()?;
    if neg > max_dec {
        return None;
    }
    let pos = b.ue()?;
    if pos > max_dec - neg {
        return None;
    }
    let mut out = Rps::default();
    let mut poc = 0i32;
    for _ in 0..neg {
        let d = b.ue()?;
        if d > (1 << 15) - 1 {
            return None;
        }
        poc = poc.checked_sub(d as i32 + 1)?;
        out.s0.push(poc);
        b.flag()?; // used_by_curr_pic_s0_flag
    }
    poc = 0;
    for _ in 0..pos {
        let d = b.ue()?;
        if d > (1 << 15) - 1 {
            return None;
        }
        poc = poc.checked_add(d as i32 + 1)?;
        out.s1.push(poc);
        b.flag()?; // used_by_curr_pic_s1_flag
    }
    Some(out)
}

/// The rest of an HEVC SPS (7.3.2.2.1), read after
/// `log2_max_pic_order_cnt_lsb_minus4`: what the timing needs, and the
/// stream's own `Hrd` when its VUI carries a clock and HRD parameters.
/// `sub` is `sps_max_sub_layers_minus1`.
pub(crate) fn sps_rest(
    b: &mut Bits<'_>,
    sub: u32,
    poc_bits: u32,
    width: u32,
    height: u32,
) -> Option<(Seq, Option<Hrd>)> {
    let ordering = b.flag()?;
    let mut max_dec = 0;
    for _ in (if ordering { 0 } else { sub })..=sub {
        max_dec = b.ue()?; // sps_max_dec_pic_buffering_minus1
        if max_dec as usize >= MAX_DPB {
            return None;
        }
        b.ue()?; // sps_max_num_reorder_pics
        b.ue()?; // sps_max_latency_increase_plus1
    }
    let min_cb = b.ue()?.checked_add(3)?;
    let ctb = min_cb.checked_add(b.ue()?)?;
    if !(4..=6).contains(&ctb) {
        return None;
    }
    for _ in 0..4 {
        b.ue()?; // transform block sizes, hierarchy depths
    }
    if b.flag()? && b.flag()? {
        scaling_list_data(b)?;
    }
    b.flag()?; // amp_enabled_flag
    b.flag()?; // sample_adaptive_offset_enabled_flag
    if b.flag()? {
        b.u(8)?; // PCM sample bit depths
        b.ue()?;
        b.ue()?;
        b.flag()?;
    }
    let sets = b.ue()?;
    if sets > 64 {
        return None;
    }
    let mut rps: Vec<Rps> = Vec::with_capacity(sets as usize);
    for i in 0..sets as usize {
        let r = st_ref_pic_set(b, i, &rps, max_dec)?;
        rps.push(r);
    }
    if b.flag()? {
        let lt = b.ue()?;
        if lt > 32 {
            return None;
        }
        for _ in 0..lt {
            b.u(poc_bits)?; // lt_ref_pic_poc_lsb_sps
            b.flag()?; // used_by_curr_pic_lt_sps_flag
        }
    }
    b.flag()?; // sps_temporal_mvp_enabled_flag
    b.flag()?; // strong_intra_smoothing_enabled_flag
    let size = 1u32 << ctb;
    let ctbs = width.div_ceil(size).checked_mul(height.div_ceil(size))?;
    let mut seq = Seq { field_info: false, clock: None, ctbs };
    let mut own = None;
    if b.flag()? {
        let (field_info, clock, h) = vui(b, sub)?;
        seq.field_info = field_info;
        seq.clock = clock;
        if let (Some(c), Some(h)) = (clock, h) {
            own = hrd(c, h, field_info, ctbs);
        }
    }
    Some((seq, own))
}

/// What a VUI says about timing: `frame_field_info_present_flag`, the
/// clock, the HRD parameters.
type Vui = (bool, Option<(u32, u32)>, Option<HrdParams>);

/// `vui_parameters()` (E.2.1), up to the timing and HRD parameters:
/// `frame_field_info_present_flag`, the clock, the HRD parameters.
fn vui(b: &mut Bits<'_>, sub: u32) -> Option<Vui> {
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
    b.flag()?; // neutral_chroma_indication_flag
    b.flag()?; // field_seq_flag
    let field_info = b.flag()?;
    if b.flag()? {
        for _ in 0..4 {
            b.ue()?; // default display window
        }
    }
    if !b.flag()? {
        return Some((field_info, None, None));
    }
    let clock = (b.u(32)?, b.u(32)?);
    if b.flag()? {
        b.ue()?; // vui_num_ticks_poc_diff_one_minus1
    }
    let h = if b.flag()? { Some(hrd_parameters(b, true, sub)?) } else { None };
    Some((field_info, Some(clock), h))
}

/// `hrd_parameters(commonInfPresentFlag, maxNumSubLayersMinus1)` (E.2.2).
/// Without the common information, the lengths can't be known: `None`.
pub(crate) fn hrd_parameters(b: &mut Bits<'_>, common: bool, sub: u32) -> Option<HrdParams> {
    if !common {
        return None;
    }
    let nal = b.flag()?;
    let vcl = b.flag()?;
    let mut h = HrdParams { nal, vcl, sub_pic: None, initial_len: 24, cpb_len: 24, dpb_len: 24, cpb_cnt: 1 };
    if nal || vcl {
        if b.flag()? {
            b.u(8)?; // tick_divisor_minus2
            let du_inc_len = b.u(5)? + 1;
            let in_pic_timing = b.flag()?;
            let dpb_du_len = b.u(5)? + 1;
            h.sub_pic = Some(SubPic { du_inc_len, in_pic_timing, dpb_du_len });
        }
        b.u(8)?; // bit_rate_scale, cpb_size_scale
        if h.sub_pic.is_some() {
            b.u(4)?; // cpb_size_du_scale
        }
        h.initial_len = b.u(5)? + 1;
        h.cpb_len = b.u(5)? + 1;
        h.dpb_len = b.u(5)? + 1;
    }
    for _ in 0..=sub {
        let general = b.flag()?;
        let within = general || b.flag()?;
        let mut low_delay = false;
        if within {
            b.ue()?; // elemental_duration_in_tc_minus1
        } else {
            low_delay = b.flag()?;
        }
        let cnt = if low_delay { 1 } else { b.ue()?.checked_add(1)? };
        if cnt > 32 {
            return None;
        }
        for present in [nal, vcl] {
            if present {
                for _ in 0..cnt {
                    b.ue()?; // bit_rate_value_minus1
                    b.ue()?; // cpb_size_value_minus1
                    if h.sub_pic.is_some() {
                        b.ue()?;
                        b.ue()?;
                    }
                    b.flag()?; // cbr_flag
                }
            }
        }
        h.cpb_cnt = cnt;
    }
    Some(h)
}

/// The timing of a VPS NAL unit (from its two header bytes on), if it
/// has a clock and HRD parameters for the base layer's layer set.
pub(crate) fn vps(nal: &[u8]) -> Option<VpsTiming> {
    let d = rbsp(nal.get(2..)?);
    let mut b = Bits::new(&d);
    b.u(4)?; // vps_video_parameter_set_id
    b.u(2)?; // base layer internal, available
    b.u(6)?; // vps_max_layers_minus1
    let sub = b.u(3)?;
    if sub > 6 {
        return None;
    }
    b.flag()?; // vps_temporal_id_nesting_flag
    b.u(16)?; // vps_reserved_0xffff_16bits
    profile_tier_level(&mut b, sub)?;
    let ordering = b.flag()?;
    for _ in (if ordering { 0 } else { sub })..=sub {
        b.ue()?;
        b.ue()?;
        b.ue()?;
    }
    let max_layer_id = b.u(6)?;
    let sets = b.ue()?;
    if sets > 1023 {
        return None;
    }
    for _ in 0..sets {
        b.skip(max_layer_id as usize + 1)?; // layer_id_included_flag
    }
    if !b.flag()? {
        return None; // no timing
    }
    let clock = (b.u(32)?, b.u(32)?);
    if b.flag()? {
        b.ue()?; // vps_num_ticks_poc_diff_one_minus1
    }
    let n = b.ue()?;
    if n > sets + 1 {
        return None;
    }
    for i in 0..n {
        let set = b.ue()?;
        let common = i == 0 || b.flag()?;
        let h = hrd_parameters(&mut b, common, sub);
        if set == 0 {
            return h.map(|hrd| VpsTiming { clock, hrd });
        }
        // Without its common information this one can't be skipped over.
        h?;
    }
    None
}

/// What an HEVC prefix SEI NAL unit (from its header on) says about a
/// picture's timing (D.2.2, D.2.3): whether it starts a buffering period,
/// and its delays (`au_cpb_removal_delay_minus1 + 1`, `pic_dpb_output_delay`).
/// `false` when a message can't be read as `hrd` lays it out, or when a
/// buffering period concatenates streams (its times then count from
/// elsewhere): the stream's timing then isn't used.
pub(crate) fn sei(nal: &[u8], hrd: &Hrd, t: &mut PicTiming) -> bool {
    let Some(lay) = hrd.hevc else { return false };
    let d = rbsp(nal.get(2..).unwrap_or_default());
    let mut at = 0usize;
    for _ in 0..64 {
        // The last byte is the RBSP's trailing bits.
        if at + 2 > d.len() {
            return true;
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
        let (Some(ty), Some(size)) = (num(&mut at), num(&mut at)) else { return false };
        let Some(body) = at.checked_add(size).and_then(|e| d.get(at..e)) else { return false };
        let ok = match ty {
            0 => {
                t.bp = true;
                buffering_period(body, &lay) == Some(false)
            }
            1 => match pic_timing(body, hrd, &lay) {
                Some(x) => {
                    t.delays = Some(x);
                    true
                }
                None => false,
            },
            _ => true,
        };
        if !ok {
            return false;
        }
        at += size;
    }
    true
}

/// A buffering period (D.2.2): its `concatenation_flag`, if it reads whole.
fn buffering_period(body: &[u8], lay: &SeiLayout) -> Option<bool> {
    let h = &lay.hrd;
    let mut b = Bits::new(body);
    if b.ue()? > 15 {
        return None; // bp_seq_parameter_set_id
    }
    let irap = h.sub_pic.is_none() && b.flag()?;
    if irap {
        b.u(h.cpb_len)?; // cpb_delay_offset
        b.u(h.dpb_len)?; // dpb_delay_offset
    }
    let concatenation = b.flag()?;
    b.u(h.cpb_len)?; // au_cpb_removal_delay_delta_minus1
    for present in [h.nal, h.vcl] {
        if present {
            for _ in 0..h.cpb_cnt {
                b.u(h.initial_len)?;
                b.u(h.initial_len)?;
                if h.sub_pic.is_some() || irap {
                    b.u(h.initial_len)?;
                    b.u(h.initial_len)?;
                }
            }
        }
    }
    Some(concatenation)
}

/// A picture timing message (D.2.3): its delays, if it reads whole.
fn pic_timing(body: &[u8], hrd: &Hrd, lay: &SeiLayout) -> Option<(u32, u32)> {
    let mut b = Bits::new(body);
    if lay.field_info {
        if b.u(4)? > 12 {
            return None; // pic_struct: 13–15 are reserved
        }
        b.u(2)?; // source_scan_type
        b.flag()?; // duplicate_flag
    }
    let cpb = b.u(hrd.cpb_len)?.checked_add(1)?;
    let dpb = b.u(hrd.dpb_len)?;
    if let Some(sp) = lay.hrd.sub_pic {
        b.u(sp.dpb_du_len)?; // pic_dpb_output_du_delay
        if sp.in_pic_timing {
            let units = b.ue()?;
            if units >= lay.ctbs {
                return None;
            }
            let common = b.flag()?;
            if common {
                b.u(sp.du_inc_len)?;
            }
            for i in 0..=units {
                b.ue()?; // num_nalus_in_du_minus1
                if !common && i < units {
                    b.u(sp.du_inc_len)?;
                }
            }
        }
    }
    Some((cpb, dpb))
}
