//! Movies as cameras and phones write them, for rebuilding a lost index:
//! H.264 or HEVC video with real parameter sets and slice headers, AAC or
//! uncompressed sound, an optional sensor-data track (like GoPro's GPMF),
//! interleaved in chunks, with a complete `moov`.
//!
//! Everything here is written from the specifications (ITU-T H.264 and
//! H.265 parameter sets and slice headers, ISO/IEC 14496-3 for AAC frames,
//! 14496-12/14 and QuickTime for the boxes), independently of
//! `foundling-carve`'s readers. The picture and sound data itself is noise:
//! only the syntax that tells frames apart is real.

use std::ops::Range;

use crate::{camera_codecs, pattern};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    /// Motion JPEG (`jpeg`): every picture a JPEG image.
    Mjpeg,
    /// Apple ProRes 422 (`apcn`).
    ProRes,
    Av1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sound {
    None,
    /// AAC-LC at 48 kHz, 1 or 2 channels.
    Aac {
        channels: u8,
    },
    /// 16-bit little-endian PCM (`sowt`) at 48 kHz.
    Pcm {
        channels: u8,
    },
}

/// How a camera records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Camera {
    pub codec: Codec,
    pub sound: Sound,
    /// QuickTime (`qt  ` brand, `.mov`) rather than MP4.
    pub mov: bool,
    pub width: u32,
    pub height: u32,
    /// Pictures per second (the video timescale is `fps * 1000`, each
    /// picture 1000 long).
    pub fps: u32,
    /// A keyframe every this many pictures.
    pub gop: u32,
    /// Pictures shown in another order than decoded (I P B B …).
    pub bframes: bool,
    /// Parameter sets and an access unit delimiter in every picture that
    /// starts a group, as cameras write them; phones keep them in the index.
    pub in_band: bool,
    pub pictures_per_chunk: u32,
    /// A sensor-data track (`meta`/`gpmd`, chunks starting `DEVC`), as GoPro
    /// writes after each sound chunk.
    pub sensor_track: bool,
    /// A second sound track, written after the first in each chunk.
    pub sound2: Sound,
    /// AAC frames start with this element before the channel element: 4
    /// (a data stream element) or 6 (a fill element); 0 for none.
    pub aac_lead: u8,
    /// A timecode track (`tmcd`), its fixed-size chunk before the sound.
    pub timecode_track: bool,
    /// H.264 and HEVC: the stream carries its timing (VUI with HRD
    /// parameters, buffering period and picture timing SEI).
    pub timing_sei: bool,
    /// The frame rate varies: every other group of pictures lasts twice
    /// as long.
    pub vfr: bool,
    /// ProRes: interlaced frames (two pictures each). Motion JPEG: two
    /// fields per picture.
    pub interlaced: bool,
    /// Motion JPEG: format B (`mjpb`), without markers.
    pub mjpeg_b: bool,
    /// Motion JPEG: format A (`mjpa`) whose fields are padded past their
    /// EOI, as their APP1 `mjpg` header says.
    pub mjpeg_padded: bool,
    /// AV1: the last OBU of every temporal unit has no size field.
    pub av1_unsized_last: bool,
}

impl Camera {
    /// A phone: HEVC, AAC stereo, MP4, no parameter sets in the stream.
    pub fn phone() -> Self {
        Self {
            codec: Codec::Hevc,
            sound: Sound::Aac { channels: 2 },
            mov: false,
            width: 1920,
            height: 1080,
            fps: 30,
            gop: 30,
            bframes: false,
            in_band: false,
            pictures_per_chunk: 15,
            sensor_track: false,
            ..Self::EXTRAS
        }
    }

    /// A DSLR or mirrorless camera: H.264 with B-pictures, PCM, MOV.
    pub fn dslr() -> Self {
        Self {
            codec: Codec::H264,
            sound: Sound::Pcm { channels: 2 },
            mov: true,
            width: 1920,
            height: 1088,
            fps: 25,
            gop: 12,
            bframes: true,
            in_band: true,
            pictures_per_chunk: 6,
            sensor_track: false,
            ..Self::EXTRAS
        }
    }

    /// An action camera: H.264, AAC, MP4, a sensor-data track.
    pub fn action() -> Self {
        Self {
            codec: Codec::H264,
            sound: Sound::Aac { channels: 2 },
            mov: false,
            width: 2704,
            height: 1520,
            fps: 30,
            gop: 15,
            bframes: false,
            in_band: true,
            pictures_per_chunk: 10,
            sensor_track: true,
            ..Self::EXTRAS
        }
    }

    /// What every camera above leaves at its default.
    const EXTRAS: Self = Self {
        codec: Codec::H264,
        sound: Sound::None,
        mov: false,
        width: 0,
        height: 0,
        fps: 0,
        gop: 0,
        bframes: false,
        in_band: false,
        pictures_per_chunk: 0,
        sensor_track: false,
        sound2: Sound::None,
        aac_lead: 0,
        timecode_track: false,
        timing_sei: false,
        vfr: false,
        interlaced: false,
        mjpeg_b: false,
        mjpeg_padded: false,
        av1_unsized_last: false,
    };

    /// An older compact camera: Motion JPEG and mono PCM in a MOV, every
    /// picture a keyframe.
    pub fn mjpeg() -> Self {
        Self {
            codec: Codec::Mjpeg,
            sound: Sound::Pcm { channels: 1 },
            mov: true,
            width: 64,
            height: 48,
            fps: 30,
            gop: 1,
            pictures_per_chunk: 10,
            ..Self::EXTRAS
        }
    }

    /// A cinema camera or recorder: ProRes 422 and PCM in a MOV.
    pub fn prores() -> Self {
        Self {
            codec: Codec::ProRes,
            sound: Sound::Pcm { channels: 2 },
            mov: true,
            width: 1920,
            height: 1080,
            fps: 25,
            gop: 1,
            pictures_per_chunk: 5,
            ..Self::EXTRAS
        }
    }

    /// A newer phone or screen recorder: AV1 and AAC in an MP4, with
    /// hidden frames shown later.
    pub fn av1() -> Self {
        Self {
            codec: Codec::Av1,
            sound: Sound::Aac { channels: 2 },
            width: 1280,
            height: 720,
            fps: 30,
            gop: 15,
            pictures_per_chunk: 15,
            ..Self::EXTRAS
        }
    }

    fn sound_per_chunk(&self) -> u32 {
        // The sound of one video chunk: 48 kHz, AAC frames of 1024.
        let samples = 48_000 * self.pictures_per_chunk / self.fps;
        match self.sound {
            Sound::Aac { .. } => samples.div_ceil(1024),
            _ => samples,
        }
    }
}

/// A sample of the movie: where it is in the file and how long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub offset: usize,
    pub size: usize,
}

/// A picture, with its keyframe flag and display position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picture {
    pub at: Sample,
    pub keyframe: bool,
    /// Its place in display order.
    pub shown: u32,
}

#[derive(Debug, Clone)]
pub struct Movie {
    pub file: Vec<u8>,
    /// The `mdat` payload.
    pub mdat: Range<usize>,
    /// In decode order.
    pub pictures: Vec<Picture>,
    pub sound: Vec<Sample>,
    /// The second sound track's samples.
    pub sound2: Vec<Sample>,
    pub camera: Camera,
    /// Video timescale and picture duration.
    pub timescale: u32,
    pub delta: u32,
    /// Each picture's duration (all `delta` unless the rate varies).
    pub durations: Vec<u32>,
}

impl Movie {
    /// The movie as the camera left it when it stopped without writing its
    /// index: `ftyp`, an `mdat` header whose size was never filled in (0),
    /// and the first `keep` bytes of the media data.
    pub fn without_index(&self, keep: usize) -> Vec<u8> {
        let ftyp_len = u32::from_be_bytes([self.file[0], self.file[1], self.file[2], self.file[3]]) as usize;
        let mut out = self.file[..ftyp_len].to_vec();
        out.extend(0u32.to_be_bytes());
        out.extend(b"mdat");
        out.extend(&self.file[self.mdat.start..self.mdat.start + keep.min(self.mdat.len())]);
        out
    }

    /// Where the broken file from [`Movie::without_index`] has the media
    /// data byte at `file_offset` of this movie.
    pub fn broken_offset(&self, file_offset: usize) -> usize {
        let ftyp_len = u32::from_be_bytes([self.file[0], self.file[1], self.file[2], self.file[3]]) as usize;
        file_offset - self.mdat.start + ftyp_len + 8
    }
}

// ---------------------------------------------------------------- bits

#[derive(Debug, Default)]
pub struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitWriter {
    pub fn put(&mut self, v: u64, bits: u32) {
        for i in (0..bits).rev() {
            self.acc = (self.acc << 1) | ((v >> i) & 1);
            self.n += 1;
            if self.n == 8 {
                self.out.push(self.acc as u8);
                self.acc = 0;
                self.n = 0;
            }
        }
    }

    pub fn ue(&mut self, v: u32) {
        let x = u64::from(v) + 1;
        let len = 64 - x.leading_zeros();
        self.put(0, len - 1);
        self.put(x, len);
    }

    pub fn bytes(&mut self, d: &[u8]) {
        for &b in d {
            self.put(u64::from(b), 8);
        }
    }

    /// Pad with zero bits to a byte boundary.
    pub fn align(mut self) -> Vec<u8> {
        while self.n != 0 {
            self.put(0, 1);
        }
        self.out
    }

    /// A signed Exp-Golomb code, `se(v)`.
    pub fn se(&mut self, v: i32) {
        let k = if v > 0 { 2 * v.unsigned_abs() - 1 } else { 2 * v.unsigned_abs() };
        self.ue(k);
    }

    /// Whether the bits so far end on a byte boundary.
    pub fn aligned(&self) -> bool {
        self.n == 0
    }

    /// `rbsp_trailing_bits`: a 1, then zeros to the byte boundary.
    pub fn trailing(mut self) -> Vec<u8> {
        self.put(1, 1);
        self.align()
    }
}

/// Insert emulation prevention bytes (`00 00 0x` → `00 00 03 0x`).
pub fn escape(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 8);
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

// ---------------------------------------------------------------- H.264

/// H.264 SPS (High profile, 4:2:0, frame_num 4 bits, POC type 0 with 6-bit lsb).
pub fn h264_sps(width: u32, height: u32) -> Vec<u8> {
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
    b.put(1, 1);
    b.put(0, 1); // no cropping
    b.put(0, 1); // no VUI
    let mut nal = vec![0x67];
    nal.extend(escape(&b.trailing()));
    nal
}

pub fn h264_pps() -> Vec<u8> {
    let mut b = BitWriter::default();
    b.ue(0);
    b.ue(0);
    b.put(1, 1); // CABAC
    b.put(0, 1);
    b.ue(0);
    b.ue(2);
    b.ue(0);
    b.put(0, 3);
    b.put(0, 2);
    b.put(0, 1);
    b.put(0, 1);
    b.put(0, 1);
    b.put(1, 1);
    b.put(0, 1);
    let mut nal = vec![0x68];
    nal.extend(escape(&b.trailing()));
    nal
}

/// The kind of picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    I,
    P,
    B,
}

/// An H.264 slice NAL unit of about `len` bytes: header byte, slice header,
/// then `data` (noise standing in for the picture).
pub fn h264_slice(kind: Kind, idr: bool, frame_num: u32, poc_lsb: u32, idr_id: u32, data: &[u8]) -> Vec<u8> {
    let mut b = BitWriter::default();
    b.ue(0); // first_mb_in_slice
    b.ue(match kind {
        Kind::P => 5,
        Kind::B => 6,
        Kind::I => 7,
    });
    b.ue(0); // pps id
    b.put(u64::from(frame_num % 16), 4);
    if idr {
        b.ue(idr_id);
    }
    b.put(u64::from(poc_lsb % 64), 6);
    b.bytes(data);
    let header = if idr {
        0x65
    } else if kind == Kind::B {
        0x01
    } else {
        0x41
    };
    let mut nal = vec![header];
    nal.extend(escape(&b.trailing()));
    nal
}

// ---------------------------------------------------------------- HEVC

pub fn hevc_vps(seed: u64) -> Vec<u8> {
    let mut nal = vec![32 << 1, 1, 0x0C, 0x01, 0xFF, 0xFF];
    nal.extend(escape(&pattern::bytes(seed, 16)));
    nal.push(0x80);
    nal
}

/// HEVC SPS (Main, 4:2:0, 8-bit POC lsb).
pub fn hevc_sps(width: u32, height: u32) -> Vec<u8> {
    let mut b = BitWriter::default();
    b.put(0, 4);
    b.put(0, 3); // one sub-layer
    b.put(1, 1);
    // profile_tier_level: space, tier, profile 1 (Main), flags, level 120.
    b.put(0, 2);
    b.put(0, 1);
    b.put(1, 5);
    b.put(0x6000_0000, 32);
    b.put(0b1001, 4);
    b.put(0, 43);
    b.put(0, 1);
    b.put(120, 8);
    b.ue(0); // sps id
    b.ue(1); // 4:2:0
    b.ue(width);
    b.ue(height);
    b.put(0, 1);
    b.ue(0);
    b.ue(0);
    b.ue(4); // log2_max_pic_order_cnt_lsb - 4
    b.put(0, 1);
    b.ue(4);
    b.ue(0);
    b.ue(0);
    let mut nal = vec![33 << 1, 1];
    nal.extend(escape(&b.trailing()));
    nal
}

pub fn hevc_pps() -> Vec<u8> {
    let mut b = BitWriter::default();
    b.ue(0);
    b.ue(0);
    b.put(0, 1); // dependent slices
    b.put(0, 1); // output flag
    b.put(0, 3); // extra slice header bits
    b.put(0, 1);
    b.put(1, 1);
    b.ue(0);
    b.ue(0);
    let mut nal = vec![34 << 1, 1];
    nal.extend(escape(&b.trailing()));
    nal
}

/// An HEVC slice NAL unit: IDR_W_RADL for keyframes, TRAIL_R for P,
/// TRAIL_N for B.
pub fn hevc_slice(kind: Kind, idr: bool, poc_lsb: u32, data: &[u8]) -> Vec<u8> {
    let ty: u8 = if idr {
        19
    } else if kind == Kind::B {
        0
    } else {
        1
    };
    let mut b = BitWriter::default();
    b.put(1, 1); // first slice segment in the picture
    if idr {
        b.put(0, 1);
    }
    b.ue(0); // pps id
    b.ue(match kind {
        Kind::B => 0,
        Kind::P => 1,
        Kind::I => 2,
    });
    if !idr {
        b.put(u64::from(poc_lsb % 256), 8);
    }
    b.bytes(data);
    let mut nal = vec![ty << 1, 1];
    nal.extend(escape(&b.trailing()));
    nal
}

// ---------------------------------------------------------------- AAC

/// One AAC-LC frame (48 kHz): a channel element whose start is real
/// syntax (ics_info, section data), noise for the coded spectrum, and the
/// END element.
pub fn aac_frame(seed: u64, channels: u8, len: usize) -> Vec<u8> {
    aac_frame_led(seed, channels, len, 0)
}

/// An AAC-LC frame like [`aac_frame`] that starts with a data stream
/// element (`lead` 4, three bytes of data) or a fill element (`lead` 6,
/// a fill extension of two bytes) before the channel element.
pub fn aac_frame_led(seed: u64, channels: u8, len: usize, lead: u8) -> Vec<u8> {
    let r = pattern::bytes(seed, len + 64);
    let mut b = BitWriter::default();
    match lead {
        4 => {
            b.put(4, 3); // ID_DSE
            b.put(0, 4); // element_instance_tag
            b.put(0, 1); // data_byte_align_flag
            b.put(3, 8); // count
            b.bytes(&r[60..63]);
        }
        6 => {
            b.put(6, 3); // ID_FIL
            b.put(2, 4); // count
            b.put(0, 4); // EXT_FILL
            b.put(0, 4); // fill_nibble
            b.put(0xA5, 8); // fill_byte
        }
        _ => {}
    }
    let short = r[0] % 9 == 0;
    let max_sfb = if short { 10 + u32::from(r[1] % 5) } else { 38 + u32::from(r[1] % 12) };
    let ics_info = |b: &mut BitWriter| {
        b.put(0, 1);
        if short {
            b.put(2, 2);
            b.put(1, 1);
            b.put(u64::from(max_sfb), 4);
            b.put(0b110_1101, 7); // three groups
        } else {
            b.put(0, 2);
            b.put(1, 1);
            b.put(u64::from(max_sfb), 6);
            b.put(0, 1);
        }
    };
    let groups = if short { 3 } else { 1 };
    if channels == 1 {
        b.put(0, 3);
        b.put(0, 4);
        b.put(100 + u64::from(r[2] % 60), 8);
        ics_info(&mut b);
    } else {
        b.put(1, 3);
        b.put(0, 4);
        b.put(1, 1); // common window
        ics_info(&mut b);
        b.put(2, 2); // M/S on all bands
        b.put(100 + u64::from(r[2] % 60), 8);
    }
    // Section data: sections of 1–8 bands with codebooks 1–11.
    let (bits, esc) = if short { (3, 7) } else { (5, 31) };
    let mut i = 3;
    for _ in 0..groups {
        let mut k = 0;
        while k < max_sfb {
            let len = (1 + u32::from(r[i] % 8)).min(max_sfb - k);
            b.put(1 + u64::from(r[i + 1] % 11), 4);
            let mut left = len;
            while left >= esc {
                b.put(u64::from(esc), bits);
                left -= esc;
            }
            b.put(u64::from(left), bits);
            k += len;
            i += 2;
        }
    }
    // The rest of the frame: noise, then END and padding.
    let body = b.align();
    let fill = len.saturating_sub(body.len() + 1).max(1);
    let mut out = body;
    out.extend(&r[r.len() - fill..]);
    // The last byte: END (111) then zero padding.
    out.push(0b1110_0000);
    out
}

/// AudioSpecificConfig for AAC-LC at 48 kHz.
fn asc(channels: u8) -> [u8; 2] {
    let v: u16 = (2 << 11) | (3 << 7) | (u16::from(channels) << 3);
    v.to_be_bytes()
}

// ---------------------------------------------------------------- the movie

fn bx(ty: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut b = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    b.extend(ty);
    b.extend(payload);
    b
}

fn full(v: u8, flags: u32, rest: &[u8]) -> Vec<u8> {
    let mut b = vec![v];
    b.extend(&flags.to_be_bytes()[1..]);
    b.extend(rest);
    b
}

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

/// Decode order of a group: (kind, display position within the group).
fn group_order(n: u32, bframes: bool) -> Vec<(Kind, u32)> {
    if !bframes {
        return (0..n).map(|i| (if i == 0 { Kind::I } else { Kind::P }, i)).collect();
    }
    // I, then P with the two B shown before it: I P B B P B B …
    let mut out = vec![(Kind::I, 0)];
    let mut shown = 1;
    while shown < n {
        let p = (shown + 2).min(n - 1);
        out.push((Kind::P, p));
        for b in shown..p {
            out.push((Kind::B, b));
        }
        shown = p + 1;
    }
    out
}

/// A movie of `pictures` pictures (rounded up to whole chunks).
pub fn movie(seed: u64, cam: Camera, pictures: u32) -> Movie {
    let pictures = pictures.next_multiple_of(cam.pictures_per_chunk).max(cam.pictures_per_chunk);
    let mut rnd = seed.wrapping_mul(7919);
    let mut next = || {
        rnd = rnd.wrapping_add(1);
        rnd
    };
    let ts_v = cam.fps * 1000;
    let delta = 1000u32;
    // The stream's clock, when it carries its timing: half a picture.
    let (tick, scale) = (delta / 2, ts_v);
    let (sps, pps) = match cam.codec {
        Codec::H264 if cam.timing_sei => {
            (camera_codecs::h264_sps_timed(cam.width, cam.height, tick, scale), h264_pps())
        }
        Codec::Hevc if cam.timing_sei => {
            (camera_codecs::hevc_sps_timed(cam.width, cam.height, tick, scale), hevc_pps())
        }
        Codec::Hevc => (hevc_sps(cam.width, cam.height), hevc_pps()),
        _ => (h264_sps(cam.width, cam.height), h264_pps()),
    };
    let vps = hevc_vps(seed);
    let seq = camera_codecs::av1_sequence_header(cam.width as u16, cam.height as u16);
    let with_len = |nal: &[u8]| {
        let mut v = (nal.len() as u32).to_be_bytes().to_vec();
        v.extend(nal);
        v
    };
    // How long each picture lasts: a camera that varies its rate makes
    // every other group of pictures last twice as long.
    let duration = |i: u32| if cam.vfr && (i / cam.gop.max(1)) % 2 == 1 { 2 * delta } else { delta };

    // Every picture in decode order: (bytes, keyframe, display position).
    let mut pics: Vec<(Vec<u8>, bool, u32)> = Vec::new();
    let mut frame_num = 0u32;
    let mut idr_id = 0u32;
    let mut start = 0u32;
    // Decode time (in the video timescale) of the picture and of the last
    // buffering period.
    let (mut dts, mut bp_dts) = (0u32, 0u32);
    while start < pictures {
        let n = cam.gop.min(pictures - start);
        let bframes = cam.bframes && matches!(cam.codec, Codec::H264 | Codec::Hevc);
        for (j, (kind, shown)) in group_order(n, bframes).into_iter().enumerate() {
            let idr = kind == Kind::I;
            if idr {
                frame_num = 0;
            }
            let size = match kind {
                Kind::I => 3000,
                Kind::P => 900,
                Kind::B => 400,
            } + (next() % 700) as usize;
            let data = pattern::bytes(next(), size);
            let poc = shown * 2;
            let mut au = Vec::new();
            match cam.codec {
                Codec::H264 => {
                    if cam.in_band {
                        au.extend(with_len(&[0x09, 0xF0]));
                        if idr {
                            au.extend(with_len(&sps));
                            au.extend(with_len(&pps));
                        }
                    }
                    if cam.timing_sei {
                        // Counted from the last buffering period (for an
                        // IDR picture, the one before its own).
                        let cpb = (dts - bp_dts) / tick;
                        if idr {
                            bp_dts = dts;
                        }
                        au.extend(with_len(&camera_codecs::h264_timing_sei(idr, cpb, 2)));
                    } else if idr {
                        au.extend(with_len(&[0x06, 0x05, 0x02, 0xAB, 0xCD, 0x80]));
                    }
                    au.extend(with_len(&h264_slice(kind, idr, frame_num, poc, idr_id, &data)));
                }
                Codec::Hevc => {
                    if cam.in_band {
                        au.extend(with_len(&[35 << 1, 1, 0x50]));
                        if idr {
                            au.extend(with_len(&vps));
                            au.extend(with_len(&sps));
                            au.extend(with_len(&pps));
                        }
                    }
                    if cam.timing_sei {
                        let cpb = (dts - bp_dts) / tick;
                        if idr {
                            bp_dts = dts;
                        }
                        au.extend(with_len(&camera_codecs::hevc_timing_sei(idr, cpb, 2)));
                    } else if idr {
                        au.extend(with_len(&[39 << 1, 1, 0x05, 0x02, 0xAB, 0xCD, 0x80]));
                    }
                    au.extend(with_len(&hevc_slice(kind, idr, poc, &data)));
                }
                Codec::Mjpeg => {
                    let fields = if cam.interlaced { 2 } else { 1 };
                    let (w, h) = (cam.width as u16, (cam.height / fields) as u16);
                    for k in 0..fields {
                        let more = k + 1 < fields;
                        if cam.mjpeg_b {
                            au.extend(camera_codecs::mjpeg_b_field(next(), w, h, more));
                        } else if cam.mjpeg_padded {
                            let pad = 16 * (1 + (next() % 4) as usize);
                            au.extend(camera_codecs::mjpeg_a_field(
                                &crate::samples::jpeg(next(), w, h, None),
                                pad,
                                more,
                            ));
                        } else {
                            au.extend(crate::samples::jpeg(next(), w, h, None));
                        }
                    }
                }
                Codec::ProRes => {
                    au = camera_codecs::prores_frame(next(), cam.width as u16, cam.height as u16, cam.interlaced, size);
                }
                Codec::Av1 => {
                    use camera_codecs::{Av1Frame, av1_frame, av1_obu};
                    let j = j as u32;
                    let s = next();
                    let mut obus = Vec::new();
                    if j == 0 {
                        obus.push(av1_obu(1, &seq));
                        obus.push(av1_frame(s, Av1Frame::Key, size));
                    } else if j % 3 == 1 && j + 2 < n {
                        // A hidden frame shown two pictures later, then this one.
                        obus.push(av1_frame(s, Av1Frame::Inter { hint: j + 2, show: false, refresh: 1 << 3 }, size));
                        obus.push(av1_frame(s + 1, Av1Frame::Inter { hint: j, show: true, refresh: 1 << 1 }, size));
                    } else if j % 3 == 0 && j >= 3 {
                        obus.push(av1_frame(s, Av1Frame::Existing(3), 0));
                    } else {
                        obus.push(av1_frame(s, Av1Frame::Inter { hint: j, show: true, refresh: 1 << 2 }, size));
                    }
                    if cam.av1_unsized_last
                        && let Some(last) = obus.pop()
                    {
                        obus.push(camera_codecs::av1_unsized(&last));
                    }
                    au = obus.concat();
                }
            }
            if kind != Kind::B {
                frame_num = (frame_num + 1) % 16;
            }
            dts += duration(start + j as u32);
            pics.push((au, idr, start + shown));
        }
        if cam.codec == Codec::H264 {
            idr_id += 1;
        }
        start += n;
    }

    // The media data, chunk by chunk.
    let mut mdat = Vec::new();
    let mut v_chunks = Vec::new();
    let mut s_chunks = [Vec::new(), Vec::new()];
    let mut m_chunks = Vec::new();
    let mut t_chunks = Vec::new();
    let mut v_samples = Vec::new();
    let mut s_sizes = [Vec::new(), Vec::new()];
    let mut m_sizes = Vec::new();
    let per_sound = cam.sound_per_chunk();
    for (c, chunk) in pics.chunks(cam.pictures_per_chunk as usize).enumerate() {
        v_chunks.push(mdat.len());
        for (au, key, shown) in chunk {
            v_samples.push((mdat.len(), au.len(), *key, *shown));
            mdat.extend(au);
        }
        if cam.timecode_track {
            // A timecode sample: the frame number of the chunk's first picture.
            t_chunks.push(mdat.len());
            mdat.extend((c as u32 * cam.pictures_per_chunk).to_be_bytes());
        }
        for (k, sound) in [cam.sound, cam.sound2].into_iter().enumerate() {
            match sound {
                Sound::None => {}
                Sound::Aac { channels } => {
                    s_chunks[k].push(mdat.len());
                    for _ in 0..per_sound {
                        let len = 280 + (next() % 200) as usize;
                        let f = aac_frame_led(next(), channels, len, cam.aac_lead);
                        s_sizes[k].push(f.len());
                        mdat.extend(f);
                    }
                }
                Sound::Pcm { channels } => {
                    s_chunks[k].push(mdat.len());
                    let bytes = per_sound as usize * 2 * usize::from(channels);
                    mdat.extend(pattern::bytes(next(), bytes));
                    for _ in 0..per_sound {
                        s_sizes[k].push(2 * usize::from(channels));
                    }
                }
            }
        }
        if cam.sensor_track {
            m_chunks.push(mdat.len());
            let len = 400 + (next() % 300) as usize;
            let mut m = b"DEVC".to_vec();
            m.extend(((len - 8) as u32).to_be_bytes());
            m.extend(pattern::bytes(next(), len - 8));
            m_sizes.push(len);
            mdat.extend(m);
        }
    }

    let ftyp = if cam.mov {
        bx(b"ftyp", &[b"qt  ".as_slice(), &0x0200u32.to_be_bytes(), b"qt  "].concat())
    } else {
        bx(b"ftyp", &[b"isom".as_slice(), &0x0200u32.to_be_bytes(), b"isomiso2avc1mp41"].concat())
    };
    let base = ftyp.len() + 8;
    let n_pics = v_samples.len() as u32;
    let durations: Vec<u32> = (0..n_pics).map(duration).collect();
    let media: u64 = durations.iter().map(|&d| u64::from(d)).sum();
    let duration_ms = media * 1000 / u64::from(ts_v);

    // Video track.
    let mut entry = vec![0u8; 6];
    entry.extend(1u16.to_be_bytes());
    entry.extend([0u8; 16]);
    entry.extend((cam.width as u16).to_be_bytes());
    entry.extend((cam.height as u16).to_be_bytes());
    entry.extend(0x0048_0000u32.to_be_bytes());
    entry.extend(0x0048_0000u32.to_be_bytes());
    entry.extend(0u32.to_be_bytes());
    entry.extend(1u16.to_be_bytes());
    entry.extend([0u8; 32]);
    entry.extend(0x18u16.to_be_bytes());
    entry.extend((-1i16).to_be_bytes());
    let entry = match cam.codec {
        Codec::H264 => {
            let mut c = vec![1, 100, 0, 40, 0xFF, 0xE1];
            c.extend((sps.len() as u16).to_be_bytes());
            c.extend(&sps);
            c.push(1);
            c.extend((pps.len() as u16).to_be_bytes());
            c.extend(&pps);
            entry.extend(bx(b"avcC", &c));
            bx(b"avc1", &entry)
        }
        Codec::Hevc => {
            let mut c = vec![1, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 120, 0xF0, 0, 0xFC, 0xFD, 0xF8, 0xF8, 0, 0];
            c.push(0x0F); // 4-byte lengths
            c.push(3);
            for (ty, nal) in [(32u8, &vps), (33, &sps), (34, &pps)] {
                c.push(0x80 | ty);
                c.extend(1u16.to_be_bytes());
                c.extend((nal.len() as u16).to_be_bytes());
                c.extend(nal.iter());
            }
            entry.extend(bx(b"hvcC", &c));
            bx(b"hvc1", &entry)
        }
        Codec::Mjpeg if cam.mjpeg_b => bx(b"mjpb", &entry),
        Codec::Mjpeg if cam.mjpeg_padded => bx(b"mjpa", &entry),
        Codec::Mjpeg => bx(b"jpeg", &entry),
        Codec::ProRes => bx(b"apcn", &entry),
        Codec::Av1 => {
            // av1C: marker and version, profile 0 level 8, 4:2:0, then the
            // sequence header OBU.
            let mut c = vec![0x81, 0x08, 0x0C, 0x00];
            c.extend(camera_codecs::av1_obu(1, &seq));
            entry.extend(bx(b"av1C", &c));
            bx(b"av01", &entry)
        }
    };
    let keys: Vec<u32> = v_samples.iter().enumerate().filter(|(_, s)| s.2).map(|(i, _)| i as u32 + 1).collect();
    let bframes = cam.bframes && matches!(cam.codec, Codec::H264 | Codec::Hevc);
    let ctts = bframes.then(|| {
        // Shown at (shown + 1) * delta; decoded at i * delta.
        let offs: Vec<u32> = v_samples.iter().enumerate().map(|(i, s)| (s.3 + 1 - i as u32) * delta).collect();
        let mut t = full(0, 0, &(offs.len() as u32).to_be_bytes());
        for o in offs {
            t.extend(1u32.to_be_bytes());
            t.extend(o.to_be_bytes());
        }
        t
    });
    let mut stts: Vec<(u32, u32)> = Vec::new();
    for &d in &durations {
        match stts.last_mut() {
            Some(r) if r.1 == d => r.0 += 1,
            _ => stts.push((1, d)),
        }
    }
    let sizes: Vec<u32> = v_samples.iter().map(|s| s.1 as u32).collect();
    let video = Track {
        id: 1,
        handler: *b"vide",
        timescale: ts_v,
        duration: media,
        movie_duration: duration_ms,
        mhd: bx(b"vmhd", &full(0, 1, &[0u8; 8])),
        stsd_entry: entry,
        stts,
        ctts,
        stss: Some(keys),
        per_chunk: cam.pictures_per_chunk,
        sizes: Sizes::Each(sizes),
        chunks: v_chunks.iter().map(|&c| (base + c) as u64).collect(),
        tkhd_size: (cam.width, cam.height),
        media_time: bframes.then_some(i64::from(delta)),
    };
    let mut tracks = vec![video];
    if cam.timecode_track {
        let n = t_chunks.len() as u32;
        let mut e = vec![0u8; 6];
        e.extend(1u16.to_be_bytes());
        e.extend([0u8; 4]);
        e.extend(0u32.to_be_bytes()); // flags
        e.extend(ts_v.to_be_bytes());
        e.extend(delta.to_be_bytes());
        e.push(cam.fps as u8);
        e.push(0);
        tracks.push(Track {
            id: 5,
            handler: *b"tmcd",
            timescale: ts_v,
            duration: media,
            movie_duration: duration_ms,
            mhd: bx(b"nmhd", &full(0, 0, &[])),
            stsd_entry: bx(b"tmcd", &e),
            stts: vec![(n, delta * cam.pictures_per_chunk)],
            ctts: None,
            stss: None,
            per_chunk: 1,
            sizes: Sizes::Each(vec![4; n as usize]),
            chunks: t_chunks.iter().map(|&c| (base + c) as u64).collect(),
            tkhd_size: (0, 0),
            media_time: None,
        });
    }
    for (k, (id, sound)) in [(2, cam.sound), (4, cam.sound2)].into_iter().enumerate() {
        let chunks: Vec<u64> = s_chunks[k].iter().map(|&c| (base + c) as u64).collect();
        let n = s_sizes[k].len() as u32;
        match sound {
            Sound::None => {}
            Sound::Aac { channels } => {
                let mut e = vec![0u8; 6];
                e.extend(1u16.to_be_bytes());
                e.extend([0u8; 8]);
                e.extend(u16::from(channels).to_be_bytes());
                e.extend(16u16.to_be_bytes());
                e.extend([0u8; 4]);
                e.extend((48_000u32 << 16).to_be_bytes());
                let a = asc(channels);
                let mut es = vec![0x03, 25, 0, 1, 0, 0x04, 17, 0x40, 0x15, 0, 0x18, 0, 0, 2, 0xEE, 0, 0, 2, 0xEE, 0];
                es.extend([0x05, 2, a[0], a[1], 0x06, 1, 2]);
                e.extend(bx(b"esds", &full(0, 0, &es)));
                tracks.push(Track {
                    id,
                    handler: *b"soun",
                    timescale: 48_000,
                    duration: u64::from(n) * 1024,
                    movie_duration: u64::from(n) * 1024 * 1000 / 48_000,
                    mhd: bx(b"smhd", &full(0, 0, &[0u8; 4])),
                    stsd_entry: bx(b"mp4a", &e),
                    stts: vec![(n, 1024)],
                    ctts: None,
                    stss: None,
                    per_chunk: per_sound,
                    sizes: Sizes::Each(s_sizes[k].iter().map(|&s| s as u32).collect()),
                    chunks,
                    tkhd_size: (0, 0),
                    media_time: Some(1024),
                });
            }
            Sound::Pcm { channels } => {
                let mut e = vec![0u8; 6];
                e.extend(1u16.to_be_bytes());
                e.extend([0u8; 8]);
                e.extend(u16::from(channels).to_be_bytes());
                e.extend(16u16.to_be_bytes());
                e.extend([0u8; 4]);
                e.extend((48_000u32 << 16).to_be_bytes());
                tracks.push(Track {
                    id,
                    handler: *b"soun",
                    timescale: 48_000,
                    duration: u64::from(n),
                    movie_duration: u64::from(n) * 1000 / 48_000,
                    mhd: bx(b"smhd", &full(0, 0, &[0u8; 4])),
                    stsd_entry: bx(b"sowt", &e),
                    stts: vec![(n, 1)],
                    ctts: None,
                    stss: None,
                    per_chunk: per_sound,
                    // QuickTime's old way: every sample frame is "1" big.
                    sizes: Sizes::Fixed(1, n),
                    chunks,
                    tkhd_size: (0, 0),
                    media_time: None,
                });
            }
        }
    }
    if cam.sensor_track {
        let n = m_sizes.len() as u32;
        let mut e = vec![0u8; 6];
        e.extend(1u16.to_be_bytes());
        tracks.push(Track {
            id: 3,
            handler: *b"meta",
            timescale: 1000,
            duration: u64::from(n) * 1000 * u64::from(cam.pictures_per_chunk) / u64::from(cam.fps),
            movie_duration: duration_ms,
            mhd: bx(b"nmhd", &full(0, 0, &[])),
            stsd_entry: bx(b"gpmd", &e),
            stts: vec![(n, 1000 * cam.pictures_per_chunk / cam.fps)],
            ctts: None,
            stss: None,
            per_chunk: 1,
            sizes: Sizes::Each(m_sizes.iter().map(|&s| s as u32).collect()),
            chunks: m_chunks.iter().map(|&c| (base + c) as u64).collect(),
            tkhd_size: (0, 0),
            media_time: None,
        });
    }
    let moov = moov(&tracks, duration_ms);
    let file = [ftyp, ((mdat.len() + 8) as u32).to_be_bytes().to_vec(), b"mdat".to_vec(), mdat.clone(), moov].concat();
    let pictures = v_samples
        .iter()
        .map(|&(o, size, keyframe, shown)| Picture { at: Sample { offset: base + o, size }, keyframe, shown })
        .collect();
    let samples = |chunks: &[usize], sizes: &[usize]| {
        let mut out = Vec::new();
        let mut k = 0;
        for &c in chunks {
            let mut o = base + c;
            for _ in 0..per_sound {
                out.push(Sample { offset: o, size: sizes[k] });
                o += sizes[k];
                k += 1;
            }
        }
        out
    };
    let sound = samples(&s_chunks[0], &s_sizes[0]);
    let sound2 = samples(&s_chunks[1], &s_sizes[1]);
    Movie {
        file,
        mdat: base..base + mdat.len(),
        pictures,
        sound,
        sound2,
        camera: cam,
        timescale: ts_v,
        delta,
        durations,
    }
}

enum Sizes {
    Each(Vec<u32>),
    Fixed(u32, u32),
}

struct Track {
    id: u32,
    handler: [u8; 4],
    timescale: u32,
    duration: u64,
    movie_duration: u64,
    mhd: Vec<u8>,
    stsd_entry: Vec<u8>,
    stts: Vec<(u32, u32)>,
    ctts: Option<Vec<u8>>,
    stss: Option<Vec<u32>>,
    per_chunk: u32,
    sizes: Sizes,
    chunks: Vec<u64>,
    tkhd_size: (u32, u32),
    media_time: Option<i64>,
}

fn moov(tracks: &[Track], duration_ms: u64) -> Vec<u8> {
    let created = (crate::media::UNIX_DATE + 2_082_844_800) as u32;
    let mut mvhd = full(0, 0, &[]);
    mvhd.extend(created.to_be_bytes());
    mvhd.extend(created.to_be_bytes());
    mvhd.extend(1000u32.to_be_bytes());
    mvhd.extend((duration_ms as u32).to_be_bytes());
    mvhd.extend(0x0001_0000u32.to_be_bytes());
    mvhd.extend(0x0100u16.to_be_bytes());
    mvhd.extend([0u8; 10]);
    mvhd.extend(u32s(&[0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000]));
    mvhd.extend([0u8; 24]);
    mvhd.extend((tracks.len() as u32 + 1).to_be_bytes());
    let mut out = bx(b"mvhd", &mvhd);
    for t in tracks {
        let mut tkhd = full(0, 7, &[]);
        tkhd.extend(created.to_be_bytes());
        tkhd.extend(created.to_be_bytes());
        tkhd.extend(t.id.to_be_bytes());
        tkhd.extend([0u8; 4]);
        tkhd.extend((t.movie_duration as u32).to_be_bytes());
        tkhd.extend([0u8; 8]);
        tkhd.extend([0u8; 4]);
        tkhd.extend(if &t.handler == b"soun" { 0x0100u16 } else { 0 }.to_be_bytes());
        tkhd.extend([0u8; 2]);
        tkhd.extend(u32s(&[0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000]));
        tkhd.extend((t.tkhd_size.0 << 16).to_be_bytes());
        tkhd.extend((t.tkhd_size.1 << 16).to_be_bytes());
        let mut trak = bx(b"tkhd", &tkhd);
        if let Some(m) = t.media_time {
            let mut elst = full(0, 0, &1u32.to_be_bytes());
            elst.extend((t.movie_duration as u32).to_be_bytes());
            elst.extend((m as u32).to_be_bytes());
            elst.extend(0x0001_0000u32.to_be_bytes());
            trak.extend(bx(b"edts", &bx(b"elst", &elst)));
        }
        let mut mdhd = full(0, 0, &[]);
        mdhd.extend(created.to_be_bytes());
        mdhd.extend(created.to_be_bytes());
        mdhd.extend(t.timescale.to_be_bytes());
        mdhd.extend((t.duration as u32).to_be_bytes());
        mdhd.extend(0x55C4u16.to_be_bytes());
        mdhd.extend([0u8; 2]);
        let mut hdlr = full(0, 0, &[0u8; 4]);
        hdlr.extend(t.handler);
        hdlr.extend([0u8; 12]);
        hdlr.extend(b"Foundling test\0");
        let mut dref = full(0, 0, &1u32.to_be_bytes());
        dref.extend(bx(b"url ", &full(0, 1, &[])));
        let mut stbl = bx(b"stsd", &[full(0, 0, &1u32.to_be_bytes()), t.stsd_entry.clone()].concat());
        let mut stts = full(0, 0, &(t.stts.len() as u32).to_be_bytes());
        for &(n, d) in &t.stts {
            stts.extend(n.to_be_bytes());
            stts.extend(d.to_be_bytes());
        }
        stbl.extend(bx(b"stts", &stts));
        if let Some(c) = &t.ctts {
            stbl.extend(bx(b"ctts", c));
        }
        if let Some(s) = &t.stss {
            stbl.extend(bx(b"stss", &full(0, 0, &[(s.len() as u32).to_be_bytes().to_vec(), u32s(s)].concat())));
        }
        let total = match &t.sizes {
            Sizes::Each(v) => v.len() as u32,
            Sizes::Fixed(_, n) => *n,
        };
        let full_chunks = total / t.per_chunk;
        let mut stsc = full(0, 0, &[]);
        let last = total - full_chunks * t.per_chunk;
        let entries: Vec<(u32, u32)> =
            if last == 0 { vec![(1, t.per_chunk)] } else { vec![(1, t.per_chunk), (full_chunks + 1, last)] };
        stsc.extend((entries.len() as u32).to_be_bytes());
        for (first, n) in entries {
            stsc.extend(u32s(&[first, n, 1]));
        }
        stbl.extend(bx(b"stsc", &stsc));
        let stsz = match &t.sizes {
            Sizes::Each(v) => {
                full(0, 0, &[0u32.to_be_bytes().to_vec(), (v.len() as u32).to_be_bytes().to_vec(), u32s(v)].concat())
            }
            Sizes::Fixed(s, n) => full(0, 0, &u32s(&[*s, *n])),
        };
        stbl.extend(bx(b"stsz", &stsz));
        let co: Vec<u32> = t.chunks.iter().map(|&c| c as u32).collect();
        stbl.extend(bx(b"stco", &full(0, 0, &[(co.len() as u32).to_be_bytes().to_vec(), u32s(&co)].concat())));
        let minf = bx(b"minf", &[t.mhd.clone(), bx(b"dinf", &bx(b"dref", &dref)), bx(b"stbl", &stbl)].concat());
        let mdia = bx(b"mdia", &[bx(b"mdhd", &mdhd), bx(b"hdlr", &hdlr), minf].concat());
        trak.extend(mdia);
        out.extend(bx(b"trak", &trak));
    }
    bx(b"moov", &out)
}
