//! Pictures of the other codecs a camera may record, for rebuilding a lost
//! index: Apple ProRes frames (SMPTE RDD 36), AV1 temporal units (the AV1
//! specification's OBUs, sequence header and frame headers, as the AV1 ISO
//! media binding stores them), and the H.264 timing a stream can carry
//! (Annex E VUI and HRD parameters, Annex D buffering period and picture
//! timing SEI).
//!
//! Written from those specifications, independently of `foundling-carve`'s
//! readers. As in `camera`, only the syntax that tells pictures apart is
//! real; the coded picture data is noise.

use crate::camera::{BitWriter, escape};
use crate::pattern;

// ---------------------------------------------------------------- ProRes

/// A ProRes frame of about `len` bytes: frame size and `icpf`, a 148-byte
/// frame header (4:2:2, progressive or interlaced, no matrices), then one
/// picture (two when interlaced), each a picture header, a slice table and
/// slices whose sizes add up.
pub fn prores_frame(seed: u64, width: u16, height: u16, interlaced: bool, len: usize) -> Vec<u8> {
    let r = pattern::bytes(seed, 64);
    let mut hdr = Vec::new();
    hdr.extend(148u16.to_be_bytes());
    hdr.push(0); // reserved
    hdr.push(0); // bitstream version
    hdr.extend(b"fndl");
    hdr.extend(width.to_be_bytes());
    hdr.extend(height.to_be_bytes());
    // chroma_format 2 (4:2:2), interlace_mode 1 (top field first) or 0.
    hdr.push((2 << 6) | if interlaced { 1 << 2 } else { 0 });
    hdr.push(0x02); // aspect ratio, frame rate code
    hdr.extend([1, 1, 1]); // primaries, transfer, matrix
    hdr.push(0); // alpha
    hdr.extend([0, 0]); // no quantisation matrices
    hdr.resize(148, 0);
    let pictures = if interlaced { 2 } else { 1 };
    let per = (len.saturating_sub(8 + 148) / pictures).max(64);
    let mut body = Vec::new();
    for (p, &k) in r.iter().enumerate().take(pictures) {
        let slices = 8 + usize::from(k % 8);
        let table = 8 + 2 * slices;
        let data = per.saturating_sub(table).max(slices);
        let mut sizes: Vec<usize> = vec![data / slices; slices];
        sizes[0] += data % slices;
        let mut pic = vec![8 << 3];
        pic.extend(((table + data) as u32).to_be_bytes());
        pic.extend((slices as u16).to_be_bytes());
        pic.push(0x20); // log2 of the slice width in macroblocks
        for s in &sizes {
            pic.extend((*s as u16).to_be_bytes());
        }
        pic.extend(pattern::bytes(seed.wrapping_add(p as u64 + 1), data));
        body.extend(pic);
    }
    let size = 8 + hdr.len() + body.len();
    let mut out = (size as u32).to_be_bytes().to_vec();
    out.extend(b"icpf");
    out.extend(hdr);
    out.extend(body);
    out
}

// ---------------------------------------------------------------- AV1

/// The order hint's length in this camera's sequence header.
pub const AV1_ORDER_HINT_BITS: u32 = 7;

fn leb128(mut v: usize) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return out;
        }
        out.push(b | 0x80);
    }
}

/// An OBU with its size field.
pub fn av1_obu(ty: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![(ty << 3) | 2];
    out.extend(leb128(payload.len()));
    out.extend(payload);
    out
}

/// An OBU with its size field (from [`av1_obu`]) without it: as the last
/// OBU of a sample may be stored, running to the sample's end.
pub fn av1_unsized(obu: &[u8]) -> Vec<u8> {
    let mut at = 1;
    while obu[at] & 0x80 != 0 {
        at += 1;
    }
    let mut out = vec![obu[0] & !2];
    out.extend(&obu[at + 1..]);
    out
}

/// A sequence header OBU's payload (5.5): profile 0 (4:2:0, 8-bit), one
/// operating point, order hints of [`AV1_ORDER_HINT_BITS`] bits, screen
/// content tools and integer motion vectors chosen per frame.
pub fn av1_sequence_header(width: u16, height: u16) -> Vec<u8> {
    let mut b = BitWriter::default();
    b.put(0, 3); // seq_profile
    b.put(0, 1); // still_picture
    b.put(0, 1); // reduced_still_picture_header
    b.put(0, 1); // timing_info_present_flag
    b.put(0, 1); // initial_display_delay_present_flag
    b.put(0, 5); // operating_points_cnt_minus_1
    b.put(0, 12); // operating_point_idc[0]
    b.put(8, 5); // seq_level_idx[0] (4.0)
    b.put(0, 1); // seq_tier[0]
    b.put(15, 4); // frame_width_bits_minus_1
    b.put(15, 4); // frame_height_bits_minus_1
    b.put(u64::from(width) - 1, 16);
    b.put(u64::from(height) - 1, 16);
    b.put(0, 1); // frame_id_numbers_present_flag
    b.put(0, 1); // use_128x128_superblock
    b.put(1, 1); // enable_filter_intra
    b.put(1, 1); // enable_intra_edge_filter
    b.put(0, 4); // interintra, masked compound, warped motion, dual filter
    b.put(1, 1); // enable_order_hint
    b.put(1, 1); // enable_jnt_comp
    b.put(1, 1); // enable_ref_frame_mvs
    b.put(1, 1); // seq_choose_screen_content_tools
    b.put(1, 1); // seq_choose_integer_mv
    b.put(u64::from(AV1_ORDER_HINT_BITS) - 1, 3);
    b.put(0, 1); // enable_superres
    b.put(1, 1); // enable_cdef
    b.put(1, 1); // enable_restoration
    // color_config: 8-bit, not monochrome, no colour description, limited
    // range, chroma sample position unknown, no separate UV delta q.
    b.put(0, 1);
    b.put(0, 1);
    b.put(0, 1);
    b.put(0, 1);
    b.put(0, 2);
    b.put(0, 1);
    b.put(0, 1); // film_grain_params_present
    b.trailing()
}

/// What a frame OBU is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av1Frame {
    /// A key frame, shown, refreshing every slot.
    Key,
    /// An inter frame with this order hint, shown or not, refreshing these
    /// slots.
    Inter { hint: u32, show: bool, refresh: u8 },
    /// Show again the frame in this slot (a frame header OBU).
    Existing(u8),
}

/// One frame's OBU: a frame OBU (header and noise standing in for the
/// tile data, about `len` bytes) or, to show an existing frame, a frame
/// header OBU.
pub fn av1_frame(seed: u64, f: Av1Frame, len: usize) -> Vec<u8> {
    let mut b = BitWriter::default();
    match f {
        Av1Frame::Existing(slot) => {
            b.put(1, 1); // show_existing_frame
            b.put(u64::from(slot), 3);
            return av1_obu(3, &b.trailing());
        }
        Av1Frame::Key => {
            b.put(0, 1);
            b.put(0, 2); // KEY_FRAME
            b.put(1, 1); // show_frame
            b.put(0, 1); // disable_cdf_update
            b.put(0, 1); // allow_screen_content_tools
            b.put(0, 1); // frame_size_override_flag
            b.put(0, AV1_ORDER_HINT_BITS);
        }
        Av1Frame::Inter { hint, show, refresh } => {
            b.put(0, 1);
            b.put(1, 2); // INTER_FRAME
            b.put(u64::from(show), 1);
            if !show {
                b.put(1, 1); // showable_frame
            }
            b.put(0, 1); // error_resilient_mode
            b.put(0, 1); // disable_cdf_update
            b.put(0, 1); // allow_screen_content_tools
            b.put(0, 1); // frame_size_override_flag
            b.put(u64::from(hint % (1 << AV1_ORDER_HINT_BITS)), AV1_ORDER_HINT_BITS);
            b.put(7, 3); // primary_ref_frame: none
            b.put(u64::from(refresh), 8);
        }
    }
    let mut payload = b.align();
    payload.extend(pattern::bytes(seed, len.saturating_sub(payload.len() + 4).max(8)));
    av1_obu(6, &payload)
}

// ---------------------------------------------------------------- H.264 timing

/// Lengths of the picture timing SEI's delays.
pub const CPB_LEN: u32 = 24;
pub const DPB_LEN: u32 = 24;

/// An H.264 SPS like `camera::h264_sps`, with a VUI that gives a clock of
/// `num_units_in_tick / time_scale` seconds and NAL HRD parameters, so
/// that pictures carry their timing in SEI.
pub fn h264_sps_timed(width: u32, height: u32, num_units_in_tick: u32, time_scale: u32) -> Vec<u8> {
    let mut b = BitWriter::default();
    b.put(100, 8);
    b.put(0, 8);
    b.put(40, 8);
    b.ue(0); // sps id
    b.ue(1); // 4:2:0
    b.ue(0);
    b.ue(0);
    b.put(0, 1);
    b.put(0, 1); // no scaling matrices
    b.ue(0); // log2_max_frame_num - 4
    b.ue(0); // poc type 0
    b.ue(2); // log2_max_poc_lsb - 4
    b.ue(3); // max_num_ref_frames
    b.put(0, 1);
    b.ue(width / 16 - 1);
    b.ue(height / 16 - 1);
    b.put(1, 1); // frame_mbs_only
    b.put(1, 1); // direct_8x8_inference
    b.put(0, 1); // no cropping
    b.put(1, 1); // VUI present
    b.put(1, 1); // aspect_ratio_info_present
    b.put(1, 8); // 1:1
    b.put(0, 1); // overscan
    b.put(1, 1); // video_signal_type_present
    b.put(5, 3);
    b.put(0, 1);
    b.put(1, 1); // colour description
    b.put(0x010101, 24);
    b.put(0, 1); // chroma loc
    b.put(1, 1); // timing_info_present
    b.put(u64::from(num_units_in_tick), 32);
    b.put(u64::from(time_scale), 32);
    b.put(0, 1); // fixed_frame_rate_flag: the rate varies
    b.put(1, 1); // nal_hrd_parameters_present
    b.ue(0); // cpb_cnt_minus1
    b.put(4, 4);
    b.put(6, 4);
    b.ue(2499);
    b.ue(1999);
    b.put(0, 1);
    b.put(23, 5); // initial_cpb_removal_delay_length_minus1
    b.put(u64::from(CPB_LEN) - 1, 5);
    b.put(u64::from(DPB_LEN) - 1, 5);
    b.put(24, 5); // time_offset_length
    b.put(0, 1); // vcl_hrd_parameters_present
    b.put(0, 1); // low_delay_hrd_flag
    b.put(0, 1); // pic_struct_present_flag
    b.put(0, 1); // bitstream_restriction_flag
    let mut nal = vec![0x67];
    nal.extend(escape(&b.trailing()));
    nal
}

/// An SEI NAL unit with a buffering period (when `bp`) and picture timing
/// (`cpb_removal_delay`, `dpb_output_delay`, in clock ticks).
pub fn h264_timing_sei(bp: bool, cpb: u32, dpb: u32) -> Vec<u8> {
    let mut rbsp = Vec::new();
    if bp {
        let mut b = BitWriter::default();
        b.ue(0); // seq_parameter_set_id
        b.put(90_000, 24); // initial_cpb_removal_delay
        b.put(0, 24); // initial_cpb_removal_delay_offset
        let payload = b.trailing();
        rbsp.push(0);
        rbsp.push(payload.len() as u8);
        rbsp.extend(payload);
    }
    let mut b = BitWriter::default();
    b.put(u64::from(cpb), CPB_LEN);
    b.put(u64::from(dpb), DPB_LEN);
    let payload = b.align();
    rbsp.push(1);
    rbsp.push(payload.len() as u8);
    rbsp.extend(payload);
    rbsp.push(0x80); // rbsp_trailing_bits
    let mut nal = vec![0x06];
    nal.extend(escape(&rbsp));
    nal
}

// ---------------------------------------------------------------- HEVC timing

/// HEVC: the length of `au_cpb_removal_delay_minus1` and `pic_dpb_output_delay`.
pub const HEVC_CPB_LEN: u32 = 24;
pub const HEVC_DPB_LEN: u32 = 24;
/// HEVC: the length of the sub-picture delays.
const HEVC_DU_LEN: u32 = 16;

/// The 88 bits of a profile (Main) before the level.
fn hevc_profile(b: &mut BitWriter) {
    b.put(0, 2); // profile_space
    b.put(0, 1); // tier
    b.put(1, 5); // Main
    b.put(0x6000_0000, 32); // compatibility flags
    b.put(0b1001, 4); // progressive, interlaced, non-packed, frame-only
    b.put(0, 43);
    b.put(0, 1);
}

/// `profile_tier_level(1, 1)`: Main, level 4, and one sub-layer whose
/// profile and level are both given.
fn hevc_ptl(b: &mut BitWriter) {
    hevc_profile(b);
    b.put(120, 8); // general_level_idc
    b.put(0b11, 2); // sub_layer_profile_present_flag, sub_layer_level_present_flag
    b.put(0, 2 * 7); // reserved_zero_2bits for the sub-layers that aren't there
    hevc_profile(b);
    b.put(90, 8); // sub_layer_level_idc
}

/// An HEVC SPS like `camera::hevc_sps` (Main, 4:2:0, 8-bit POC lsb) that
/// uses much of what the syntax allows before the VUI: two sub-layers
/// (with their profile and level), a conformance window, scaling lists
/// (predicted and sent), three short-term reference picture sets (two of
/// them predicted from the one before), long-term reference pictures; and
/// a VUI with a default display window, `frame_field_info_present_flag`,
/// a clock of `num_units_in_tick / time_scale` seconds and NAL HRD
/// parameters with sub-picture parameters, so that pictures carry their
/// timing in SEI ([`hevc_timing_sei`]). Without a clock (`time_scale`
/// 0), the VUI has no timing: the VPS gives it ([`hevc_vps_timed`]).
pub fn hevc_sps_timed(width: u32, height: u32, num_units_in_tick: u32, time_scale: u32) -> Vec<u8> {
    let mut b = BitWriter::default();
    b.put(0, 4); // sps_video_parameter_set_id
    b.put(1, 3); // sps_max_sub_layers_minus1
    b.put(1, 1); // sps_temporal_id_nesting_flag
    hevc_ptl(&mut b);
    b.ue(0); // sps id
    b.ue(1); // 4:2:0
    b.ue(width);
    b.ue(height);
    b.put(1, 1); // conformance_window_flag
    for v in [0, 0, 0, 4] {
        b.ue(v);
    }
    b.ue(0);
    b.ue(0); // bit depths
    b.ue(4); // log2_max_pic_order_cnt_lsb - 4
    b.put(1, 1); // sps_sub_layer_ordering_info_present_flag
    for _ in 0..2 {
        b.ue(4); // sps_max_dec_pic_buffering_minus1
        b.ue(0);
        b.ue(0);
    }
    b.ue(0); // log2_min_luma_coding_block_size_minus3
    b.ue(3); // CTBs of 64
    b.ue(0);
    b.ue(3);
    b.ue(0);
    b.ue(0);
    b.put(1, 1); // scaling_list_enabled_flag
    b.put(1, 1); // sps_scaling_list_data_present_flag
    for size_id in 0..4u32 {
        let step = if size_id == 3 { 3 } else { 1 };
        let mut matrix_id = 0;
        while matrix_id < 6 {
            if (size_id + matrix_id) % 2 == 0 {
                b.put(0, 1); // scaling_list_pred_mode_flag: predicted
                b.ue(0);
            } else {
                b.put(1, 1);
                if size_id > 1 {
                    b.se(8); // scaling_list_dc_coef_minus8
                }
                for i in 0..64.min(1u32 << (4 + (size_id << 1))) {
                    b.se(if i % 3 == 0 { 1 } else { -1 });
                }
            }
            matrix_id += step;
        }
    }
    b.put(1, 1); // amp
    b.put(1, 1); // sao
    b.put(0, 1); // pcm
    b.ue(3); // num_short_term_ref_pic_sets
    // Set 0: pictures 1 and 3 before.
    b.ue(2);
    b.ue(0);
    b.ue(0);
    b.put(1, 1);
    b.ue(1);
    b.put(1, 1);
    // Set 1, predicted from set 0 with deltaRps -1: 1, 2 and 4 before.
    b.put(1, 1); // inter_ref_pic_set_prediction_flag
    b.put(1, 1); // delta_rps_sign
    b.ue(0); // abs_delta_rps_minus1
    for _ in 0..3 {
        b.put(1, 1); // used_by_curr_pic_flag
    }
    // Set 2, predicted from set 1 with deltaRps +2: 2 before, 1 and 2 after.
    b.put(1, 1);
    b.put(0, 1);
    b.ue(1);
    for used in [0, 1, 1, 1] {
        b.put(used, 1);
        if used == 0 {
            b.put(1, 1); // use_delta_flag
        }
    }
    b.put(1, 1); // long_term_ref_pics_present_flag
    b.ue(2);
    for lsb in [16, 200] {
        b.put(lsb, 8);
        b.put(1, 1);
    }
    b.put(1, 1); // sps_temporal_mvp_enabled_flag
    b.put(1, 1); // strong_intra_smoothing_enabled_flag
    b.put(1, 1); // vui_parameters_present_flag
    b.put(1, 1); // aspect_ratio_info_present_flag
    b.put(255, 8);
    b.put(4, 16);
    b.put(3, 16);
    b.put(0, 1); // overscan
    b.put(1, 1); // video_signal_type_present_flag
    b.put(5, 3);
    b.put(0, 1);
    b.put(1, 1);
    b.put(0x010101, 24);
    b.put(1, 1); // chroma_loc_info_present_flag
    b.ue(0);
    b.ue(0);
    b.put(0, 1); // neutral_chroma_indication_flag
    b.put(0, 1); // field_seq_flag
    b.put(1, 1); // frame_field_info_present_flag
    b.put(1, 1); // default_display_window_flag
    for v in [0, 0, 2, 2] {
        b.ue(v);
    }
    if time_scale == 0 {
        b.put(0, 1); // vui_timing_info_present_flag
    } else {
        b.put(1, 1);
        b.put(u64::from(num_units_in_tick), 32);
        b.put(u64::from(time_scale), 32);
        b.put(0, 1); // vui_poc_proportional_to_timing_flag
        b.put(1, 1); // vui_hrd_parameters_present_flag
        // hrd_parameters(1, 1)
        b.put(1, 1); // nal_hrd_parameters_present_flag
        b.put(0, 1); // vcl_hrd_parameters_present_flag
        b.put(1, 1); // sub_pic_hrd_params_present_flag
        b.put(98, 8); // tick_divisor_minus2
        b.put(u64::from(HEVC_DU_LEN) - 1, 5);
        b.put(1, 1); // sub_pic_cpb_params_in_pic_timing_sei_flag
        b.put(u64::from(HEVC_DU_LEN) - 1, 5);
        b.put(4, 4);
        b.put(6, 4);
        b.put(6, 4); // cpb_size_du_scale
        b.put(23, 5); // initial_cpb_removal_delay_length_minus1
        b.put(u64::from(HEVC_CPB_LEN) - 1, 5);
        b.put(u64::from(HEVC_DPB_LEN) - 1, 5);
        for _ in 0..2 {
            b.put(0, 1); // fixed_pic_rate_general_flag: the rate varies
            b.put(0, 1); // fixed_pic_rate_within_cvs_flag
            b.put(0, 1); // low_delay_hrd_flag
            b.ue(0); // cpb_cnt_minus1
            b.ue(2499);
            b.ue(1999);
            b.ue(1999);
            b.ue(2499);
            b.put(0, 1); // cbr_flag
        }
    }
    b.put(0, 1); // bitstream_restriction_flag
    b.put(0, 1); // sps_extension_present_flag
    let mut nal = vec![33 << 1, 1];
    nal.extend(escape(&b.trailing()));
    nal
}

/// An HEVC VPS whose timing and HRD parameters stand for an SPS without
/// them (one layer set, one sub-layer, NAL HRD without sub-pictures).
pub fn hevc_vps_timed(num_units_in_tick: u32, time_scale: u32) -> Vec<u8> {
    let mut b = BitWriter::default();
    b.put(0, 4); // vps_video_parameter_set_id
    b.put(3, 2); // base layer internal and available
    b.put(0, 6); // vps_max_layers_minus1
    b.put(0, 3); // vps_max_sub_layers_minus1
    b.put(1, 1);
    b.put(0xFFFF, 16);
    hevc_profile(&mut b);
    b.put(120, 8);
    b.put(1, 1); // vps_sub_layer_ordering_info_present_flag
    b.ue(4);
    b.ue(0);
    b.ue(0);
    b.put(0, 6); // vps_max_layer_id
    b.ue(0); // vps_num_layer_sets_minus1
    b.put(1, 1); // vps_timing_info_present_flag
    b.put(u64::from(num_units_in_tick), 32);
    b.put(u64::from(time_scale), 32);
    b.put(0, 1);
    b.ue(1); // vps_num_hrd_parameters
    b.ue(0); // hrd_layer_set_idx
    b.put(1, 1); // nal_hrd_parameters_present_flag
    b.put(0, 1);
    b.put(0, 1); // no sub-picture parameters
    b.put(4, 4);
    b.put(6, 4);
    b.put(23, 5);
    b.put(u64::from(HEVC_CPB_LEN) - 1, 5);
    b.put(u64::from(HEVC_DPB_LEN) - 1, 5);
    b.put(1, 1); // fixed_pic_rate_general_flag
    b.ue(0); // elemental_duration_in_tc_minus1
    b.ue(0); // cpb_cnt_minus1
    b.ue(2499);
    b.ue(1999);
    b.put(0, 1);
    b.put(0, 1); // vps_extension_flag
    let mut nal = vec![32 << 1, 1];
    nal.extend(escape(&b.trailing()));
    nal
}

/// An HEVC prefix SEI NAL unit for an SPS from [`hevc_sps_timed`]: a
/// buffering period (when `bp`), then picture timing with `pic_struct`,
/// `au_cpb_removal_delay_minus1` (`cpb - 1`: `cpb` clock ticks from the
/// last buffering period's first picture), `pic_dpb_output_delay` and the
/// sub-picture fields.
pub fn hevc_timing_sei(bp: bool, cpb: u32, dpb: u32) -> Vec<u8> {
    let payload = |b: BitWriter| if b.aligned() { b.align() } else { b.trailing() };
    let mut rbsp = Vec::new();
    if bp {
        let mut b = BitWriter::default();
        b.ue(0); // bp_seq_parameter_set_id
        b.put(0, 1); // concatenation_flag
        b.put(0, HEVC_CPB_LEN); // au_cpb_removal_delay_delta_minus1
        b.put(90_000, 24); // nal_initial_cpb_removal_delay
        b.put(0, 24); // nal_initial_cpb_removal_offset
        b.put(90_000, 24); // nal_initial_alt_cpb_removal_delay
        b.put(0, 24); // nal_initial_alt_cpb_removal_offset
        let p = payload(b);
        rbsp.push(0);
        rbsp.push(p.len() as u8);
        rbsp.extend(p);
    }
    let mut b = BitWriter::default();
    b.put(0, 4); // pic_struct: a frame
    b.put(1, 2); // source_scan_type: progressive
    b.put(0, 1); // duplicate_flag
    b.put(u64::from(cpb.saturating_sub(1)), HEVC_CPB_LEN);
    b.put(u64::from(dpb), HEVC_DPB_LEN);
    b.put(u64::from(dpb) * 100, HEVC_DU_LEN); // pic_dpb_output_du_delay
    b.ue(1); // num_decoding_units_minus1
    b.put(0, 1); // du_common_cpb_removal_delay_flag
    b.ue(0); // num_nalus_in_du_minus1[0]
    b.put(50, HEVC_DU_LEN); // du_cpb_removal_delay_increment_minus1[0]
    b.ue(0); // num_nalus_in_du_minus1[1]
    let p = payload(b);
    rbsp.push(1);
    rbsp.push(p.len() as u8);
    rbsp.extend(p);
    rbsp.push(0x80); // rbsp_trailing_bits
    let mut nal = vec![39 << 1, 1];
    nal.extend(escape(&rbsp));
    nal
}

// ---------------------------------------------------------------- Motion JPEG A and B

/// The marker segments of a JPEG image up to its scan: (marker, segment
/// with its length, offset of the marker), and where the entropy-coded
/// data starts.
fn jpeg_segments(jpeg: &[u8]) -> (Vec<(u8, Vec<u8>, usize)>, usize) {
    let mut out = Vec::new();
    let mut p = 2;
    loop {
        assert_eq!(jpeg[p], 0xFF, "a marker");
        let m = jpeg[p + 1];
        let len = usize::from(u16::from_be_bytes([jpeg[p + 2], jpeg[p + 3]]));
        out.push((m, jpeg[p + 2..p + 2 + len].to_vec(), p));
        p += 2 + len;
        if m == 0xDA {
            return (out, p);
        }
    }
}

/// A Motion-JPEG format A field: `jpeg` with an APP1 `mjpg` header after
/// its SOI (field size, padded field size, offset to the next field, and
/// the offsets of its tables, frame header, scan header and data), then
/// `pad` zero bytes. With `more`, the next field follows the pad bytes.
pub fn mjpeg_a_field(jpeg: &[u8], pad: usize, more: bool) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE1, 0, 42];
    out.extend([0u8; 40]);
    out.extend(&jpeg[2..]);
    let (segs, data) = jpeg_segments(&out);
    let at = |m: u8| segs.iter().find(|s| s.0 == m).map_or(0, |s| s.2) as u32;
    let size = out.len();
    let padded = size + pad;
    let mut h = vec![0u32, u32::from_be_bytes(*b"mjpg"), size as u32, padded as u32];
    h.push(if more { padded as u32 } else { 0 });
    h.extend([at(0xDB), at(0xC4), at(0xC0), at(0xDA), data as u32]);
    for (i, v) in h.iter().enumerate() {
        out[6 + 4 * i..10 + 4 * i].copy_from_slice(&v.to_be_bytes());
    }
    out.resize(padded, 0);
    out
}

/// A JPEG image like `samples::jpeg` without restart markers (format B
/// has no markers to restart at).
fn jpeg_unrestarted(seed: u64, width: u16, height: u16) -> Vec<u8> {
    let noise = pattern::bytes(seed, usize::from(width) * usize::from(height) * 3);
    let pixels: Vec<u8> = noise
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let p = i / 3;
            let (x, y) = (p % usize::from(width), p / usize::from(width));
            ((x + y + (i % 3) * 40) as u8 / 2).wrapping_add(n / 4)
        })
        .collect();
    let mut out = Vec::new();
    let enc = jpeg_encoder::Encoder::new(&mut out, 90);
    enc.encode(&pixels, width, height, jpeg_encoder::ColorType::Rgb).expect("valid image");
    out
}

/// A Motion-JPEG format B field (`mjpb`): a 48-byte header (`mjpg`, field
/// size, padded field size, offset to the next field, the offsets of the
/// quantization table, the Huffman table, the frame header, the scan
/// header and the data, two reserved fields), then those, each at a
/// multiple of 16: the tables as one marker segment each without its
/// marker, and the entropy-coded data without byte stuffing; then zero
/// pad bytes to a multiple of 16. With `more`, the next field follows.
pub fn mjpeg_b_field(seed: u64, width: u16, height: u16, more: bool) -> Vec<u8> {
    let jpeg = jpeg_unrestarted(seed, width, height);
    let (segs, data_at) = jpeg_segments(&jpeg);
    // All tables of a kind in one segment.
    let merged = |m: u8| {
        let mut v = vec![0, 0];
        for s in segs.iter().filter(|s| s.0 == m) {
            v.extend(&s.1[2..]);
        }
        let n = v.len() as u16;
        v[..2].copy_from_slice(&n.to_be_bytes());
        v
    };
    let one = |m: u8| segs.iter().find(|s| s.0 == m).expect("a segment").1.clone();
    // The entropy-coded data, its stuffed zero bytes taken out.
    let coded = &jpeg[data_at..jpeg.len() - 2];
    let mut data = Vec::with_capacity(coded.len());
    let mut i = 0;
    while i < coded.len() {
        data.push(coded[i]);
        i += if coded[i] == 0xFF { 2 } else { 1 };
    }
    let mut out = vec![0u8; 48];
    let mut offsets = Vec::new();
    for piece in [merged(0xDB), merged(0xC4), one(0xC0), one(0xDA), data] {
        out.resize(out.len().next_multiple_of(16), 0);
        offsets.push(out.len() as u32);
        out.extend(piece);
    }
    let size = out.len();
    let padded = size.next_multiple_of(16) + 16;
    let mut h = vec![0u32, u32::from_be_bytes(*b"mjpg"), size as u32, padded as u32];
    h.push(if more { padded as u32 } else { 0 });
    h.extend(offsets);
    for (i, v) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    out.resize(padded, 0);
    out
}
