//! AVI movies as older compact cameras, webcams and dashcams record them:
//! Motion JPEG pictures, PCM or IMA ADPCM sound, sometimes a text stream
//! (GPS, a time stamp), each chunk in the `movi` list, indexed by `idx1`
//! (or OpenDML's `indx`/`ix##`). And the same recording as the camera
//! leaves it when it stops before writing the index: the sizes it would
//! have filled in still zero, no index.

use std::ops::Range;

use crate::pattern;
use crate::samples;

/// The sound an AVI camera records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AviSound {
    None,
    /// 16-bit PCM at 48 kHz.
    Pcm {
        channels: u16,
    },
    /// IMA ADPCM at 22.05 kHz, 256-byte blocks per channel.
    ImaAdpcm {
        channels: u16,
    },
    /// MPEG audio layer 3 (Foundling can't check it: left out).
    Mp3,
}

/// How an AVI camera records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AviCamera {
    pub width: u16,
    pub height: u16,
    pub fps: u32,
    pub sound: AviSound,
    /// A third stream of text (`txts`): a GPS line every ten pictures.
    pub text_stream: bool,
    /// Each picture and its sound grouped in a `LIST rec `.
    pub rec_lists: bool,
    /// Indexed by OpenDML's `indx`/`ix##` instead of `idx1`.
    pub odml_index: bool,
    /// Pictures padded with zeros inside their chunk to a multiple of 4.
    pub pad_jpeg: bool,
    /// Every seventh picture dropped (a zero-length video chunk).
    pub drop_frames: bool,
    /// The `idx1` offsets count from the file's start instead of `movi`.
    pub absolute_idx1: bool,
}

impl AviCamera {
    /// A compact camera: 64×48 Motion JPEG at 30 pictures a second, mono PCM.
    pub fn compact() -> Self {
        Self {
            width: 64,
            height: 48,
            fps: 30,
            sound: AviSound::Pcm { channels: 1 },
            text_stream: false,
            rec_lists: false,
            odml_index: false,
            pad_jpeg: false,
            drop_frames: false,
            absolute_idx1: false,
        }
    }

    /// A dashcam: Motion JPEG, IMA ADPCM, a GPS text stream, pictures padded.
    pub fn dashcam() -> Self {
        Self {
            width: 80,
            height: 64,
            fps: 25,
            sound: AviSound::ImaAdpcm { channels: 1 },
            text_stream: true,
            pad_jpeg: true,
            drop_frames: true,
            ..Self::compact()
        }
    }
}

/// A recorded AVI.
#[derive(Debug, Clone)]
pub struct Avi {
    /// The movie that plays, with its index.
    pub file: Vec<u8>,
    /// The same recording as the camera leaves it when it stops early.
    pub broken: Vec<u8>,
    /// Each picture's chunk data in `broken` (empty for a dropped one).
    pub video: Vec<Range<usize>>,
    /// Each sound chunk's data in `broken`.
    pub audio: Vec<Range<usize>>,
}

fn le16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn le32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 9);
    v.extend_from_slice(id);
    le32(&mut v, body.len() as u32);
    v.extend_from_slice(body);
    if body.len() % 2 == 1 {
        v.push(0);
    }
    v
}

fn list(ty: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut b = ty.to_vec();
    b.extend_from_slice(body);
    chunk(b"LIST", &b)
}

struct Stream {
    kind: [u8; 4],
    handler: [u8; 4],
    scale: u32,
    rate: u32,
    sample_size: u32,
    strf: Vec<u8>,
    name: Option<&'static [u8]>,
}

fn streams(cam: &AviCamera) -> Vec<Stream> {
    let mut bih = Vec::new();
    le32(&mut bih, 40);
    le32(&mut bih, u32::from(cam.width));
    le32(&mut bih, u32::from(cam.height));
    le16(&mut bih, 1);
    le16(&mut bih, 24);
    bih.extend_from_slice(b"MJPG");
    le32(&mut bih, u32::from(cam.width) * u32::from(cam.height) * 3);
    bih.extend_from_slice(&[0; 16]);
    let mut out = vec![Stream {
        kind: *b"vids",
        handler: *b"MJPG",
        scale: 1,
        rate: cam.fps,
        sample_size: 0,
        strf: bih,
        name: Some(b"Video\0"),
    }];
    let wave = |tag: u16, ch: u16, rate: u32, avg: u32, align: u16, bits: u16, extra: &[u8]| {
        let mut w = Vec::new();
        le16(&mut w, tag);
        le16(&mut w, ch);
        le32(&mut w, rate);
        le32(&mut w, avg);
        le16(&mut w, align);
        le16(&mut w, bits);
        le16(&mut w, extra.len() as u16);
        w.extend_from_slice(extra);
        w
    };
    match cam.sound {
        AviSound::None => {}
        AviSound::Pcm { channels } => {
            let align = channels * 2;
            out.push(Stream {
                kind: *b"auds",
                handler: [0; 4],
                scale: u32::from(align),
                rate: 48000 * u32::from(align),
                sample_size: u32::from(align),
                strf: wave(1, channels, 48000, 48000 * u32::from(align), align, 16, &[]),
                name: None,
            });
        }
        AviSound::ImaAdpcm { channels } => {
            let align = 256 * channels;
            out.push(Stream {
                kind: *b"auds",
                handler: [0; 4],
                scale: 505,
                rate: 22050,
                sample_size: 0,
                strf: wave(0x11, channels, 22050, 22050 * u32::from(align) / 505, align, 4, &505u16.to_le_bytes()),
                name: None,
            });
        }
        AviSound::Mp3 => out.push(Stream {
            kind: *b"auds",
            handler: [0; 4],
            scale: 1152,
            rate: 44100,
            sample_size: 0,
            strf: wave(0x55, 2, 44100, 16000, 1, 0, &[1, 0, 2, 0, 0, 0, 0x80, 1, 1, 0, 0x71, 5]),
            name: None,
        }),
    }
    if cam.text_stream {
        out.push(Stream {
            kind: *b"txts",
            handler: [0; 4],
            scale: 1,
            rate: cam.fps,
            sample_size: 0,
            strf: Vec::new(),
            name: Some(b"GPS\0"),
        });
    }
    out
}

/// One picture's chunks: (chunk id, data).
fn chunks_of(seed: u64, cam: &AviCamera, i: u32) -> Vec<([u8; 4], Vec<u8>)> {
    let mut out = Vec::new();
    let dropped = cam.drop_frames && i % 7 == 6;
    let mut pic = if dropped {
        Vec::new()
    } else {
        samples::jpeg(seed.wrapping_mul(1000).wrapping_add(u64::from(i)), cam.width, cam.height, None)
    };
    if cam.pad_jpeg {
        pic.resize(pic.len().next_multiple_of(4), 0);
    }
    out.push((*b"00dc", pic));
    let mut n = 1u8;
    let noise = |len: usize| pattern::bytes(seed ^ (u64::from(i) << 20) ^ 0xA0D10, len);
    match cam.sound {
        AviSound::None => {}
        AviSound::Pcm { channels } => {
            let len = 48000 / cam.fps as usize * 2 * usize::from(channels);
            out.push((*b"01wb", noise(len)));
            n += 1;
        }
        AviSound::ImaAdpcm { channels } => {
            let mut block = noise(256 * usize::from(channels));
            for c in 0..usize::from(channels) {
                block[c * 4 + 2] %= 89;
                block[c * 4 + 3] = 0;
            }
            out.push((*b"01wb", block));
            n += 1;
        }
        AviSound::Mp3 => {
            let mut f = noise(417);
            f[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
            out.push((*b"01wb", f));
            n += 1;
        }
    }
    if cam.text_stream && i % 10 == 0 {
        let id = [b'0', b'0' + n, b't', b'x'];
        out.push((id, format!("$GPRMC,{i:06},A,5230.00,N,01323.00,E").into_bytes()));
    }
    out
}

/// Record `pictures` pictures with `cam`.
pub fn avi(seed: u64, cam: AviCamera, pictures: u32) -> Avi {
    let streams = streams(&cam);
    let frames: Vec<_> = (0..pictures).map(|i| chunks_of(seed, &cam, i)).collect();
    let (file, _, _) = build(&cam, &streams, &frames, true);
    let (broken, video, audio) = build(&cam, &streams, &frames, false);
    Avi { file, broken, video, audio }
}

type Built = (Vec<u8>, Vec<Range<usize>>, Vec<Range<usize>>);

fn build(cam: &AviCamera, streams: &[Stream], frames: &[Vec<([u8; 4], Vec<u8>)>], indexed: bool) -> Built {
    let video_frames = frames.len() as u32;
    let max_chunk = frames.iter().flatten().map(|(_, d)| d.len()).max().unwrap_or(0) as u32;
    let counts: Vec<(u32, u64)> = (0..streams.len())
        .map(|s| {
            let mine = frames.iter().flatten().filter(|(id, _)| usize::from(id[1] - b'0') == s);
            mine.fold((0, 0), |(n, b), (_, d)| (n + 1, b + d.len() as u64))
        })
        .collect();
    // The movi list's body, with each chunk's place in it.
    let mut movi = b"movi".to_vec();
    let mut placed: Vec<([u8; 4], usize, usize)> = Vec::new();
    for f in frames {
        let rec_at = movi.len();
        if cam.rec_lists {
            movi.extend_from_slice(b"LIST\0\0\0\0rec ");
        }
        for (id, d) in f {
            placed.push((*id, movi.len(), d.len()));
            movi.extend(chunk(id, d));
        }
        if cam.rec_lists {
            let n = (movi.len() - rec_at - 8) as u32;
            movi[rec_at + 4..rec_at + 8].copy_from_slice(&n.to_le_bytes());
        }
    }
    // The header (its size doesn't depend on what the index holds).
    let hdrl = |movi_at: usize, ix: &[(u64, u32, u32)]| {
        let mut avih = Vec::new();
        le32(&mut avih, 1_000_000 / cam.fps);
        le32(&mut avih, 0);
        le32(&mut avih, 0);
        le32(&mut avih, if indexed { 0x110 } else { 0x100 });
        le32(&mut avih, if indexed { video_frames } else { 0 });
        le32(&mut avih, 0);
        le32(&mut avih, streams.len() as u32);
        le32(&mut avih, max_chunk + 8);
        le32(&mut avih, u32::from(cam.width));
        le32(&mut avih, u32::from(cam.height));
        avih.extend_from_slice(&[0; 16]);
        let mut body = chunk(b"avih", &avih);
        for (s, st) in streams.iter().enumerate() {
            let mut strh = Vec::new();
            strh.extend_from_slice(&st.kind);
            strh.extend_from_slice(&st.handler);
            le32(&mut strh, 0);
            le32(&mut strh, 0);
            le32(&mut strh, 0);
            le32(&mut strh, st.scale);
            le32(&mut strh, st.rate);
            le32(&mut strh, 0);
            let (n, bytes) = counts[s];
            let len = if st.sample_size > 0 { (bytes / u64::from(st.sample_size)) as u32 } else { n };
            le32(&mut strh, if indexed { len } else { 0 });
            let most = frames.iter().flatten().filter(|(id, _)| usize::from(id[1] - b'0') == s);
            le32(&mut strh, most.map(|(_, d)| d.len() as u32).max().unwrap_or(0));
            le32(&mut strh, u32::MAX);
            le32(&mut strh, st.sample_size);
            if &st.kind == b"vids" {
                for v in [0, 0, cam.width, cam.height] {
                    le16(&mut strh, v);
                }
            } else {
                strh.extend_from_slice(&[0; 8]);
            }
            let mut strl = chunk(b"strh", &strh);
            strl.extend(chunk(b"strf", &st.strf));
            if let Some(name) = st.name {
                strl.extend(chunk(b"strn", name));
            }
            if cam.odml_index {
                let mut indx = Vec::new();
                le16(&mut indx, 4);
                indx.push(0);
                indx.push(0);
                le32(&mut indx, u32::from(indexed));
                let id = placed.iter().find(|p| usize::from(p.0[1] - b'0') == s).map_or([0; 4], |p| p.0);
                indx.extend_from_slice(&id);
                indx.extend_from_slice(&[0; 12]);
                let (off, size, dur) = ix.get(s).copied().unwrap_or_default();
                indx.extend_from_slice(&off.to_le_bytes());
                le32(&mut indx, size);
                le32(&mut indx, dur);
                strl.extend(chunk(b"indx", &indx));
            }
            body.extend(list(b"strl", &strl));
        }
        let _ = movi_at;
        list(b"hdrl", &body)
    };
    let hdrl_len = hdrl(0, &[]).len();
    let movi_at = 12 + hdrl_len; // the LIST header of movi
    // OpenDML standard indexes at the end of movi.
    let mut ix_info = Vec::new();
    if indexed && cam.odml_index {
        for (s, st) in streams.iter().enumerate() {
            let mut ix = Vec::new();
            le16(&mut ix, 2);
            ix.push(0);
            ix.push(1);
            let mine: Vec<_> = placed.iter().filter(|(id, ..)| usize::from(id[1] - b'0') == s).collect();
            le32(&mut ix, mine.len() as u32);
            ix.extend_from_slice(&mine.first().map_or([0; 4], |m| m.0));
            let base = (movi_at + 8) as u64;
            ix.extend_from_slice(&base.to_le_bytes());
            le32(&mut ix, 0);
            for (_, at, len) in &mine {
                le32(&mut ix, (*at + 8) as u32);
                le32(&mut ix, *len as u32);
            }
            let at = (movi_at + 8 + movi.len()) as u64;
            let c = chunk(&[b'i', b'x', b'0', b'0' + s as u8], &ix);
            let dur =
                if st.sample_size > 0 { (counts[s].1 / u64::from(st.sample_size)) as u32 } else { mine.len() as u32 };
            ix_info.push((at, c.len() as u32, dur));
            movi.extend(c);
        }
    }
    let mut out = b"RIFF\0\0\0\0AVI ".to_vec();
    out.extend(hdrl(movi_at, &ix_info));
    assert_eq!(out.len(), movi_at);
    let movi_list = chunk(b"LIST", &movi);
    out.extend_from_slice(&movi_list);
    if indexed && !cam.odml_index {
        let mut idx = Vec::new();
        let base = if cam.absolute_idx1 { movi_at + 8 } else { 0 };
        for (id, at, len) in &placed {
            idx.extend_from_slice(id);
            le32(&mut idx, if &id[2..] == b"tx" { 0 } else { 0x10 });
            le32(&mut idx, (base + at) as u32);
            le32(&mut idx, *len as u32);
        }
        out.extend(chunk(b"idx1", &idx));
    }
    let riff = (out.len() - 8) as u32;
    if indexed {
        out[4..8].copy_from_slice(&riff.to_le_bytes());
    } else {
        // The camera never came back to fill in the sizes.
        out[movi_at + 4..movi_at + 8].copy_from_slice(&[0; 4]);
    }
    let data = |want: &dyn Fn(&[u8; 4]) -> bool| {
        placed
            .iter()
            .filter(|(id, ..)| want(id))
            .map(|(_, at, len)| movi_at + 8 + at + 8..movi_at + 16 + at + len)
            .collect()
    };
    let video = data(&|id| &id[2..] == b"dc");
    let audio = data(&|id| &id[2..] == b"wb");
    (out, video, audio)
}
