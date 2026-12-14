#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;

use foundling_block::{BlockSource, MemSource, ReadError};
use foundling_testkit::camera::{self, Camera, Sound};

use super::reference::{RefMovie, RefTrack, boxes, parse_moov};
use super::*;
use crate::formats::Bmff;
use crate::{Check, Format};

fn go(_: u64, _: u64) -> ControlFlow<()> {
    ControlFlow::Continue(())
}

fn run(reference: &[u8], broken: &[u8]) -> Result<(Vec<u8>, Report), RebuildError> {
    let r = MemSource::new(reference.to_vec());
    let b = MemSource::new(broken.to_vec());
    let rb = rebuild(&r, &b, &mut go)?;
    let mut out = Vec::new();
    let n = rb.write_to(&b, &mut out, &mut go).unwrap();
    assert_eq!(n, out.len() as u64);
    assert_eq!(rb.len(), out.len() as u64);
    Ok((out, rb.report))
}

/// The rebuilt file's index.
fn index(file: &[u8]) -> RefMovie {
    let top = boxes(file, 0, file.len());
    let moov = top.iter().find(|b| &b.ty == b"moov").expect("a moov");
    parse_moov(&file[moov.body.0..moov.body.1]).unwrap()
}

/// (offset, size) of every sample of `t`, in decode order.
fn samples(t: &RefTrack, bpf: u64) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for (off, n) in t.chunk_counts().unwrap() {
        let mut o = off;
        for _ in 0..n {
            let size = if bpf > 0 { bpf } else { u64::from(t.sizes.get(out.len()).unwrap()) };
            out.push((o, size));
            o += size;
        }
    }
    out
}

fn track<'a>(m: &'a RefMovie, handler: &[u8; 4]) -> Option<&'a RefTrack> {
    m.tracks.iter().find(|t| &t.handler == handler)
}

/// Check a rebuilt file against the movie it came from: it carves as a
/// consistent movie, every sample is the original's (nothing invented),
/// keyframes and display order are the original's, durations add up, and
/// the samples tile the new `mdat` exactly (or, with `steps_over`, lie inside it).
/// Returns (pictures, sound samples) kept.
fn check(m: &camera::Movie, out: &[u8], rep: &Report, steps_over: bool) -> (usize, usize) {
    let space = crate::SearchSpace::whole(out.len() as u64);
    let src = MemSource::new(out.to_vec());
    let r = crate::Reader::new(&src, &space);
    let c = Bmff.carve(&r, 0).expect("carves");
    assert_eq!(c.len, out.len() as u64);
    assert_eq!(c.check, Check::StructureOk, "{rep:?}");
    let idx = index(out);
    let v = track(&idx, b"vide").unwrap();
    let vs = samples(v, 0);
    assert_eq!(vs.len() as u64, rep.pictures);
    assert!(vs.len() <= m.pictures.len());
    for (i, &(o, n)) in vs.iter().enumerate() {
        let p = m.pictures[i].at;
        assert_eq!(n as usize, p.size, "picture {i}");
        assert_eq!(&out[o as usize..(o + n) as usize], &m.file[p.offset..p.offset + p.size], "picture {i}");
    }
    // Keyframes where the IDR pictures are.
    let keys: Vec<u32> = (0..vs.len()).filter(|&i| m.pictures[i].keyframe).map(|i| i as u32 + 1).collect();
    match &v.stss {
        Some(s) => assert_eq!(s, &keys),
        None => assert_eq!(keys.len(), vs.len()),
    }
    assert_eq!(rep.keyframes, keys.len() as u64);
    // Durations: every picture the reference's duration, or the stream's own.
    let durations: Vec<u32> = match rep.timing {
        Timing::Reference => {
            // The reference's usual duration (when its rate varied, the
            // commonest one).
            assert_eq!(v.stts.len(), 1);
            if !m.camera.vfr {
                assert_eq!(v.stts[0].1, m.delta);
            }
            vec![v.stts[0].1; vs.len()]
        }
        Timing::Stream => {
            let mut d = m.durations[..vs.len()].to_vec();
            // The last picture's duration isn't known: it lasts as long as
            // the one before.
            if d.len() > 1 {
                let n = d.len();
                d[n - 1] = d[n - 2];
            }
            d
        }
    };
    let stts: Vec<u32> = v.stts.iter().flat_map(|&(n, d)| std::iter::repeat_n(d, n as usize)).collect();
    assert_eq!(stts, durations);
    assert_eq!(v.timescale, m.timescale);
    let media: u64 = durations.iter().map(|&d| u64::from(d)).sum();
    assert_eq!(rep.kept_ms, media * 1000 / u64::from(m.timescale));
    // Display order, when pictures are reordered.
    let bframes = m.camera.bframes && matches!(m.camera.codec, camera::Codec::H264 | camera::Codec::Hevc);
    assert_eq!(v.has_ctts, bframes);
    if bframes {
        let top = boxes(out, 0, out.len());
        let moov = top.iter().find(|b| &b.ty == b"moov").unwrap();
        let ctts = find_deep(&out[moov.body.0..moov.body.1], b"ctts").unwrap();
        let mut offs = Vec::new();
        let n = u32::from_be_bytes(ctts[4..8].try_into().unwrap()) as usize;
        for k in 0..n {
            let at = 8 + k * 8;
            let count = u32::from_be_bytes(ctts[at..at + 4].try_into().unwrap());
            let off = u32::from_be_bytes(ctts[at + 4..at + 8].try_into().unwrap());
            offs.extend(std::iter::repeat_n(off, count as usize));
        }
        // Each picture is shown at its display position: decode time plus
        // offset, less the edit's start, is `shown * delta`.
        let media_time = v.media_time.unwrap_or(0);
        for (i, off) in offs.iter().enumerate() {
            let shown = (i as i64 * i64::from(m.delta) + i64::from(*off) - media_time) / i64::from(m.delta);
            assert_eq!(shown, i64::from(m.pictures[i].shown), "picture {i}");
        }
    }
    // Sound: every sample the original's, in order, track by track.
    let mut kept_sound = 0;
    let mut all = vs.clone();
    let sounds: Vec<&RefTrack> = idx.tracks.iter().filter(|t| &t.handler == b"soun").collect();
    let mut frames = 0;
    for (a, (kind, theirs)) in sounds.iter().zip([(m.camera.sound, &m.sound), (m.camera.sound2, &m.sound2)]) {
        let bpf = match kind {
            Sound::Pcm { channels } => 2 * u64::from(channels),
            _ => 0,
        };
        let ss = samples(a, bpf);
        assert!(ss.len() <= theirs.len());
        for (i, &(o, n)) in ss.iter().enumerate() {
            let s = theirs[i];
            assert_eq!(n as usize, s.size, "sound sample {i}");
            assert_eq!(&out[o as usize..(o + n) as usize], &m.file[s.offset..s.offset + s.size], "sound {i}");
        }
        frames += ss.len();
        if kept_sound == 0 {
            kept_sound = ss.len();
        }
        all.extend(ss);
    }
    assert_eq!(rep.sound_frames, frames as u64);
    // The samples tile the new mdat exactly.
    let top = boxes(out, 0, out.len());
    let mdat = top.iter().find(|b| &b.ty == b"mdat").unwrap();
    all.sort();
    if !steps_over {
        let mut at = mdat.body.0 as u64;
        for &(o, n) in &all {
            assert_eq!(o, at, "samples tile the mdat");
            at += n;
        }
        assert_eq!(at, mdat.body.1 as u64, "the last sample ends the mdat");
    } else {
        assert!(all.first().unwrap().0 >= mdat.body.0 as u64);
        assert!(all.last().map(|&(o, n)| o + n).unwrap() <= mdat.body.1 as u64);
    }
    (vs.len(), kept_sound)
}

fn find_deep(d: &[u8], ty: &[u8; 4]) -> Option<Vec<u8>> {
    for b in boxes(d, 0, d.len()) {
        if &b.ty == ty {
            return Some(d[b.body.0..b.body.1].to_vec());
        }
        if matches!(&b.ty, b"trak" | b"mdia" | b"minf" | b"stbl")
            && let Some(x) = find_deep(&d[b.body.0..b.body.1], ty)
        {
            return Some(x);
        }
    }
    None
}

#[test]
fn preallocated_slot_keeps_a_repairable_mdat_without_its_header_or_index() {
    let cam = Camera::dslr();
    let reference = camera::movie(1, cam, 60);
    let lost = camera::movie(2, cam, 72);
    let mut slot = reference.file.clone();
    let valid = slot.len() as u64;
    slot.resize(slot.len().next_multiple_of(512) + 512, 0);
    let start = slot.len();
    slot.extend_from_slice(&((lost.mdat.len() + 8) as u32).to_be_bytes());
    slot.extend_from_slice(b"mdat");
    slot.extend_from_slice(&lost.file[lost.mdat.clone()]);
    let src = MemSource::new(slot.clone());
    let mut clips = Vec::new();
    let mut budget = 64 << 20;
    let _ =
        crate::recording_tail(&src, &SearchSpace::whole(src.len()), &Bmff, valid, &mut budget, &mut clips, &mut || {
            ControlFlow::Continue(())
        });
    assert_eq!(clips.len(), 1);
    assert_eq!(clips[0].carved.check, Check::DecodeFailed);
    assert_eq!(clips[0].offset, start as u64);
    assert_eq!(clips[0].carved.len, (slot.len() - start) as u64);
    let (out, report) = run(&reference.file, &slot[start..]).unwrap();
    assert_eq!(check(&lost, &out, &report, false).0, lost.pictures.len());
}

#[test]
fn a_phone_video_without_its_index_is_rebuilt_whole() {
    let cam = Camera::phone();
    let reference = camera::movie(1, cam, 90);
    let lost = camera::movie(2, cam, 150);
    let broken = lost.without_index(usize::MAX);
    let (out, rep) = run(&reference.file, &broken).unwrap();
    let (pics, sound) = check(&lost, &out, &rep, false);
    assert_eq!(pics, lost.pictures.len());
    assert_eq!(sound, lost.sound.len());
    assert_eq!(rep.stop, Stop::End);
    assert_eq!(rep.video, VideoCodec::Hevc);
    assert_eq!(rep.sound, SoundKind::Aac);
    assert_eq!(rep.kept_bytes, rep.media_bytes);
    assert_eq!(rep.kept_ms, rep.total_ms);
    assert!(rep.left_out.is_empty());
}

#[test]
fn a_camera_movie_cut_mid_picture_keeps_everything_before() {
    let cam = Camera::dslr();
    let reference = camera::movie(3, cam, 48);
    let lost = camera::movie(4, cam, 96);
    // Cut in the middle of picture 50.
    let p = lost.pictures[50].at;
    let cut = p.offset + p.size / 2 - lost.mdat.start;
    let broken = lost.without_index(cut);
    let (out, rep) = run(&reference.file, &broken).unwrap();
    let (pics, sound) = check(&lost, &out, &rep, false);
    assert_eq!(pics, 50, "every picture before the cut, none after");
    // The sound chunks before the cut are all kept.
    let before = lost.sound.iter().filter(|s| s.offset + s.size <= p.offset).count();
    assert_eq!(sound, before);
    assert_eq!(rep.stop, Stop::Cut);
    assert_eq!(rep.sound, SoundKind::Pcm);
    assert!(rep.kept_ms < rep.total_ms);
    assert!(rep.kept_bytes < rep.media_bytes);
}

#[test]
fn an_action_camera_movie_steps_over_its_sensor_track() {
    let cam = Camera::action();
    let reference = camera::movie(5, cam, 60);
    let lost = camera::movie(6, cam, 120);
    // Cut inside the sound of the fourth chunk.
    let s = lost.sound[3 * 16 + 5];
    let cut = s.offset + 7 - lost.mdat.start;
    let broken = lost.without_index(cut);
    let (out, rep) = run(&reference.file, &broken).unwrap();
    let (pics, sound) = check(&lost, &out, &rep, true);
    assert_eq!(pics, 40);
    // The sound frames before the cut whose end the next frame confirms.
    assert!((3 * 16..=3 * 16 + 4).contains(&sound), "{sound}");
    assert_eq!(rep.left_out, vec!["meta".to_string()]);
    assert!(track(&index(&out), b"meta").is_none());
}

#[test]
fn hevc_video_alone_and_mono_aac_are_rebuilt() {
    let mut cam = Camera::phone();
    cam.sound = Sound::None;
    let reference = camera::movie(7, cam, 45);
    let lost = camera::movie(8, cam, 75);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    assert_eq!(check(&lost, &out, &rep, false).0, lost.pictures.len());
    assert_eq!(rep.sound, SoundKind::None);

    let mut cam = Camera::action();
    cam.sensor_track = false;
    cam.sound = Sound::Aac { channels: 1 };
    cam.bframes = true;
    let reference = camera::movie(9, cam, 60);
    let lost = camera::movie(10, cam, 90);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    let (pics, sound) = check(&lost, &out, &rep, false);
    assert_eq!((pics, sound), (lost.pictures.len(), lost.sound.len()));
}

#[test]
fn damage_in_the_middle_stops_the_rebuild_there() {
    let cam = Camera::phone();
    let reference = camera::movie(11, cam, 60);
    let lost = camera::movie(12, cam, 120);
    let mut broken = lost.without_index(usize::MAX);
    // Overwrite the start of picture 40 (its NAL length field).
    let at = lost.broken_offset(lost.pictures[40].at.offset);
    broken[at..at + 4].copy_from_slice(&[0xFF; 4]);
    let (out, rep) = run(&reference.file, &broken).unwrap();
    let (pics, _) = check(&lost, &out, &rep, false);
    assert!(pics <= 40, "{pics}");
    assert!(pics >= 30, "{pics}");
    assert!(matches!(rep.stop, Stop::NoMatch { .. }), "{:?}", rep.stop);
}

#[test]
fn a_reference_with_other_settings_is_refused() {
    // Another codec.
    let reference = camera::movie(13, Camera::phone(), 60);
    let lost = camera::movie(14, Camera::dslr(), 60);
    assert_eq!(run(&reference.file, &lost.without_index(usize::MAX)).unwrap_err(), RebuildError::Mismatch);
    // Another picture size: the camera's own parameter sets say so.
    let mut small = Camera::dslr();
    small.width = 1280;
    small.height = 720;
    let reference = camera::movie(15, Camera::dslr(), 60);
    let lost = camera::movie(16, small, 60);
    assert_eq!(run(&reference.file, &lost.without_index(usize::MAX)).unwrap_err(), RebuildError::Mismatch);
}

#[test]
fn noise_gives_nothing() {
    let reference = camera::movie(17, Camera::phone(), 60);
    let noise = foundling_testkit::pattern::bytes(18, 300_000);
    assert_eq!(run(&reference.file, &noise).unwrap_err(), RebuildError::BrokenNotMovie);
    let lost = camera::movie(19, Camera::phone(), 30);
    let mut fake = lost.without_index(0);
    fake.extend(&noise);
    assert_eq!(run(&reference.file, &fake).unwrap_err(), RebuildError::NothingFound);
    // A reference that doesn't play itself.
    let no_index = reference.without_index(usize::MAX);
    assert_eq!(run(&no_index, &lost.without_index(usize::MAX)).unwrap_err(), RebuildError::ReferenceNotMovie);
    assert_eq!(run(&noise, &lost.without_index(usize::MAX)).unwrap_err(), RebuildError::ReferenceNotMovie);
}

#[test]
fn cancelling_stops_it() {
    let reference = camera::movie(20, Camera::phone(), 60);
    let lost = camera::movie(21, Camera::phone(), 60);
    let r = MemSource::new(reference.file.clone());
    let b = MemSource::new(lost.without_index(usize::MAX));
    let e = rebuild(&r, &b, &mut |_, _| ControlFlow::Break(())).unwrap_err();
    assert_eq!(e, RebuildError::Cancelled);
}

/// A huge file that is mostly zeros: given bytes at given places.
#[derive(Debug)]
struct Sparse {
    len: u64,
    pieces: Vec<(u64, Vec<u8>)>,
}

impl BlockSource for Sparse {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        foundling_block::check_bounds(offset, buf.len(), self.len)?;
        buf.fill(0);
        let end = offset + buf.len() as u64;
        let first = self.pieces.partition_point(|p| p.0 + p.1.len() as u64 <= offset);
        for (at, d) in &self.pieces[first..] {
            if *at >= end {
                break;
            }
            let from = offset.max(*at);
            let to = end.min(at + d.len() as u64);
            buf[(from - offset) as usize..(to - offset) as usize]
                .copy_from_slice(&d[(from - at) as usize..(to - at) as usize]);
        }
        Ok(())
    }

    fn describe(&self) -> String {
        "sparse".into()
    }
}

#[test]
fn offsets_past_4_gib_get_a_64_bit_chunk_table() {
    // H.264 video only, 1 MiB pictures: a little over 4 GiB of them.
    let mut cam = Camera::dslr();
    cam.sound = Sound::None;
    cam.bframes = false;
    cam.in_band = false;
    cam.gop = 30;
    cam.pictures_per_chunk = 30;
    let reference = camera::movie(22, cam, 60);
    let pic = 1u64 << 20;
    let n = 4200u64;
    let mut pieces = Vec::new();
    let mut head = reference.file[..u32::from_be_bytes(reference.file[..4].try_into().unwrap()) as usize].to_vec();
    head.extend(1u32.to_be_bytes());
    head.extend(b"mdat");
    head.extend((16 + n * pic).to_be_bytes());
    let base = head.len() as u64;
    pieces.push((0, head));
    let mut frame_num = 0;
    for i in 0..n {
        let idr = i % 30 == 0;
        if idr {
            frame_num = 0;
        }
        let kind = if idr { camera::Kind::I } else { camera::Kind::P };
        let nal = camera::h264_slice(kind, idr, frame_num, (i % 30) as u32 * 2, (i / 30) as u32, &[0x55; 16]);
        frame_num = (frame_num + 1) % 16;
        // Keyframes start with an SEI, as the camera's do.
        let sei = [0, 0, 0, 6, 0x06, 0x05, 0x02, 0xAB, 0xCD, 0x80];
        let mut au = if idr { sei.to_vec() } else { vec![] };
        au.extend((pic as u32 - 4 - au.len() as u32).to_be_bytes());
        au.extend(nal);
        pieces.push((base + i * pic, au));
    }
    let broken = Sparse { len: base + n * pic, pieces };
    let r = MemSource::new(reference.file.clone());
    let rb = rebuild(&r, &broken, &mut go).unwrap();
    assert_eq!(rb.report.pictures, n);
    assert_eq!(rb.report.stop, Stop::End);
    assert_eq!(rb.report.keyframes, n.div_ceil(30));
    let mut file = rb.head.clone();
    // The index, as if the data were in between.
    let moov_at = file.len() as u64 + (rb.copy.end - rb.copy.start);
    file.extend(&rb.moov);
    let moov_box = boxes(&file, (moov_at - (rb.copy.end - rb.copy.start)) as usize, file.len());
    let m = parse_moov(&file[moov_box[0].body.0..moov_box[0].body.1]).unwrap();
    let v = track(&m, b"vide").unwrap();
    assert!(find_deep(&file[moov_box[0].body.0..moov_box[0].body.1], b"co64").is_some());
    let s = samples(v, 0);
    assert_eq!(s.len() as u64, n);
    for (i, &(o, size)) in s.iter().enumerate() {
        assert_eq!(size, pic);
        assert_eq!(o, rb.head.len() as u64 + i as u64 * pic);
    }
    assert!(s.last().unwrap().0 > u64::from(u32::MAX));
    // The mdat header is the 64-bit kind and says how long the data is.
    let h = &rb.head[rb.head.len() - 16..];
    assert_eq!(&h[..8], &[0, 0, 0, 1, b'm', b'd', b'a', b't']);
    assert_eq!(u64::from_be_bytes(h[8..].try_into().unwrap()), 16 + n * pic);
}

#[test]
fn an_action_camera_movie_ends_with_its_sensor_data() {
    let cam = Camera::action();
    let reference = camera::movie(32, cam, 30);
    let lost = camera::movie(31, cam, 60);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    let (pics, sound) = check(&lost, &out, &rep, true);
    assert_eq!((pics, sound), (lost.pictures.len(), lost.sound.len()));
    assert_eq!(rep.stop, Stop::End);
}

#[test]
fn motion_jpeg_is_rebuilt_and_a_bad_picture_stops_it() {
    let cam = Camera::mjpeg();
    let reference = camera::movie(40, cam, 30);
    let lost = camera::movie(41, cam, 60);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    let (pics, sound) = check(&lost, &out, &rep, false);
    assert_eq!((pics, sound), (lost.pictures.len(), lost.sound.len()));
    assert_eq!(rep.video, VideoCodec::Mjpeg);
    assert_eq!(rep.keyframes, rep.pictures);
    assert_eq!(rep.stop, Stop::End);
    // Bytes overwritten inside picture 25's image data: the JPEG check
    // fails there, and nothing from it on is kept.
    let mut broken = lost.without_index(usize::MAX);
    let p = lost.pictures[25].at;
    let at = lost.broken_offset(p.offset + p.size - 40);
    broken[at..at + 8].copy_from_slice(&[0x5A; 8]);
    let (out, rep) = run(&reference.file, &broken).unwrap();
    let (pics, _) = check(&lost, &out, &rep, false);
    assert!((20..=25).contains(&pics), "{pics}");
    assert!(matches!(rep.stop, Stop::NoMatch { .. }), "{:?}", rep.stop);
}

#[test]
fn prores_is_rebuilt_progressive_and_interlaced() {
    for interlaced in [false, true] {
        let mut cam = Camera::prores();
        cam.interlaced = interlaced;
        let reference = camera::movie(42, cam, 20);
        let lost = camera::movie(43, cam, 40);
        let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
        let (pics, sound) = check(&lost, &out, &rep, false);
        assert_eq!((pics, sound), (lost.pictures.len(), lost.sound.len()));
        assert_eq!(rep.video, VideoCodec::ProRes);
        // Cut in the middle of frame 23: the frames before it are kept.
        let p = lost.pictures[23].at;
        let broken = lost.without_index(p.offset + p.size / 2 - lost.mdat.start);
        let (out, rep) = run(&reference.file, &broken).unwrap();
        assert_eq!(check(&lost, &out, &rep, false).0, 23);
        assert_eq!(rep.stop, Stop::Cut);
    }
    // Another picture size is other settings.
    let mut small = Camera::prores();
    small.width = 1280;
    small.height = 720;
    let reference = camera::movie(44, Camera::prores(), 20);
    let lost = camera::movie(45, small, 20);
    assert_eq!(run(&reference.file, &lost.without_index(usize::MAX)).unwrap_err(), RebuildError::Mismatch);
}

#[test]
fn av1_is_rebuilt_with_its_hidden_frames() {
    let cam = Camera::av1();
    let reference = camera::movie(46, cam, 45);
    let lost = camera::movie(47, cam, 90);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    let (pics, sound) = check(&lost, &out, &rep, false);
    assert_eq!((pics, sound), (lost.pictures.len(), lost.sound.len()));
    assert_eq!(rep.video, VideoCodec::Av1);
    assert_eq!(rep.keyframes, 6);
    // A temporal unit that shows a frame out of order (its first OBU made
    // into a frame header showing another slot): the walk stops there.
    let mut broken = lost.without_index(usize::MAX);
    let p = lost.pictures[20].at;
    let at = lost.broken_offset(p.offset);
    broken[at..at + 3].copy_from_slice(&[0x1A, 0x01, 0b1000_1000]);
    let (out, rep) = run(&reference.file, &broken).unwrap();
    let (pics, _) = check(&lost, &out, &rep, false);
    assert!((15..=20).contains(&pics), "{pics}");
}

#[test]
fn two_sound_tracks_are_both_rebuilt() {
    let mut cam = Camera::phone();
    cam.sound2 = Sound::Pcm { channels: 2 };
    let reference = camera::movie(48, cam, 60);
    let lost = camera::movie(49, cam, 90);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    let (pics, sound) = check(&lost, &out, &rep, false);
    assert_eq!((pics, sound), (lost.pictures.len(), lost.sound.len()));
    assert_eq!(rep.sound_tracks, vec![SoundKind::Aac, SoundKind::Pcm]);
    assert_eq!(index(&out).tracks.iter().filter(|t| &t.handler == b"soun").count(), 2);
    // Two AAC tracks, in a camera that also writes sensor data.
    let mut cam = Camera::action();
    cam.sound2 = Sound::Aac { channels: 1 };
    let reference = camera::movie(50, cam, 60);
    let lost = camera::movie(51, cam, 90);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    let (pics, _) = check(&lost, &out, &rep, true);
    assert_eq!(pics, lost.pictures.len());
    assert_eq!(rep.sound_tracks, vec![SoundKind::Aac, SoundKind::Aac]);
    assert_eq!(rep.sound_frames as usize, lost.sound.len() + lost.sound2.len());
}

#[test]
fn aac_frames_that_start_with_a_fill_or_data_element() {
    for lead in [4, 6] {
        let mut cam = Camera::action();
        cam.aac_lead = lead;
        let reference = camera::movie(52, cam, 60);
        let lost = camera::movie(53, cam, 90);
        let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
        let (pics, sound) = check(&lost, &out, &rep, true);
        assert_eq!((pics, sound), (lost.pictures.len(), lost.sound.len()), "lead {lead}");
        assert_eq!(rep.sound, SoundKind::Aac);
    }
    // Frames that start that way, with a reference whose frames don't:
    // they don't pass for its sound.
    let reference = camera::movie(54, Camera::action(), 60);
    let mut cam = Camera::action();
    cam.aac_lead = 6;
    let lost = camera::movie(55, cam, 60);
    match run(&reference.file, &lost.without_index(usize::MAX)) {
        Ok((_, rep)) => assert!(rep.sound_frames < lost.sound.len() as u64, "{rep:?}"),
        Err(e) => assert_eq!(e, RebuildError::NothingFound),
    }
}

#[test]
fn sound_between_two_stepped_over_tracks() {
    let mut cam = Camera::action();
    cam.timecode_track = true;
    let reference = camera::movie(56, cam, 60);
    let lost = camera::movie(57, cam, 120);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    let (pics, sound) = check(&lost, &out, &rep, true);
    assert_eq!((pics, sound), (lost.pictures.len(), lost.sound.len()));
    assert_eq!(rep.stop, Stop::End);
    let mut left = rep.left_out.clone();
    left.sort();
    assert_eq!(left, vec!["meta".to_string(), "tmcd".to_string()]);
    // With uncompressed sound, too.
    cam.sound = Sound::Pcm { channels: 2 };
    let reference = camera::movie(58, cam, 60);
    let lost = camera::movie(59, cam, 90);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    let (pics, sound) = check(&lost, &out, &rep, true);
    assert_eq!((pics, sound), (lost.pictures.len(), lost.sound.len()));
}

#[test]
fn a_varying_frame_rate_is_kept_when_the_stream_times_its_pictures() {
    let mut cam = Camera::action();
    cam.sensor_track = false;
    cam.vfr = true;
    cam.timing_sei = true;
    let reference = camera::movie(60, cam, 60);
    let lost = camera::movie(61, cam, 90);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    assert_eq!(rep.timing, Timing::Stream);
    let (pics, _) = check(&lost, &out, &rep, false);
    assert_eq!(pics, lost.pictures.len());
    assert!(lost.durations.iter().any(|&d| d != lost.delta));
    // Without timing in the stream: the reference's usual duration, and
    // the report says so.
    cam.timing_sei = false;
    let reference = camera::movie(62, cam, 60);
    let lost = camera::movie(63, cam, 90);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    assert_eq!(rep.timing, Timing::Reference);
    assert_eq!(check(&lost, &out, &rep, false).0, lost.pictures.len());
    // A reference recorded at a fixed rate whose index agrees with its SEI
    // vouches for the SEI of a movie whose rate varies.
    let mut fixed = cam;
    fixed.timing_sei = true;
    fixed.vfr = false;
    let reference = camera::movie(64, fixed, 60);
    let mut varying = fixed;
    varying.vfr = true;
    let lost = camera::movie(65, varying, 90);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    assert_eq!(rep.timing, Timing::Stream);
    assert_eq!(check(&lost, &out, &rep, false).0, lost.pictures.len());
    // A reference whose index disagrees with its SEI (the camera's index
    // rewrote the timing): not trusted.
    let mut file = camera::movie(66, fixed, 60).file;
    let stts = file.windows(4).position(|w| w == b"stts").unwrap();
    // One run: (count, delta) at +12: make every picture 1100 long.
    file[stts + 16..stts + 20].copy_from_slice(&1100u32.to_be_bytes());
    let (_, rep) = run(&file, &lost.without_index(usize::MAX)).unwrap();
    assert_eq!(rep.timing, Timing::Reference);
}

#[test]
fn hevc_that_times_its_pictures_keeps_its_varying_frame_rate() {
    let mut cam = Camera::phone();
    cam.vfr = true;
    cam.timing_sei = true;
    cam.gop = 10;
    let reference = camera::movie(70, cam, 60);
    let lost = camera::movie(71, cam, 90);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    assert_eq!(rep.timing, Timing::Stream);
    assert_eq!(rep.video, VideoCodec::Hevc);
    let (pics, sound) = check(&lost, &out, &rep, false);
    assert_eq!((pics, sound), (lost.pictures.len(), lost.sound.len()));
    assert!(lost.durations.iter().any(|&d| d != lost.delta));

    // A reference whose index disagrees with its SEI: not trusted.
    let mut file = reference.file.clone();
    let stts = file.windows(4).position(|w| w == b"stts").unwrap();
    file[stts + 16..stts + 20].copy_from_slice(&1100u32.to_be_bytes());
    let (out, rep) = run(&file, &lost.without_index(usize::MAX)).unwrap();
    assert_eq!(rep.timing, Timing::Reference);
    assert_eq!(check(&lost, &out, &rep, false).0, lost.pictures.len());

    // A picture whose SEI has no picture timing (its message made into
    // another kind): every picture kept, timed as the reference.
    let mut broken = lost.without_index(usize::MAX);
    let at = lost.broken_offset(lost.pictures[33].at.offset);
    assert_eq!(&broken[at + 4..at + 7], &[39 << 1, 1, 1]);
    broken[at + 6] = 5;
    let (_, rep) = run(&reference.file, &broken).unwrap();
    assert_eq!(rep.timing, Timing::Reference);
    assert_eq!(rep.pictures, lost.pictures.len() as u64);
    assert_eq!(rep.stop, Stop::End);
}

#[test]
fn motion_jpeg_a_with_padded_fields_and_motion_jpeg_b_are_rebuilt() {
    for (b, interlaced) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut cam = Camera::mjpeg();
        cam.mjpeg_b = b;
        cam.mjpeg_padded = !b;
        cam.interlaced = interlaced;
        let what = format!("format {}, interlaced {interlaced}", if b { "B" } else { "A" });
        let reference = camera::movie(80, cam, 30);
        let lost = camera::movie(81, cam, 60);
        let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
        let (pics, sound) = check(&lost, &out, &rep, false);
        assert_eq!((pics, sound), (lost.pictures.len(), lost.sound.len()), "{what}");
        assert_eq!(rep.video, VideoCodec::Mjpeg);
        assert_eq!(rep.stop, Stop::End, "{what}");
        // Bytes overwritten inside picture 25's coded data: it doesn't
        // decode, and nothing from it on is kept.
        let mut broken = lost.without_index(usize::MAX);
        let p = lost.pictures[25].at;
        let at = lost.broken_offset(p.offset + p.size / 2);
        broken[at..at + 8].copy_from_slice(&[0x5A; 8]);
        let (out, rep) = run(&reference.file, &broken).unwrap();
        let (pics, _) = check(&lost, &out, &rep, false);
        assert!((20..=25).contains(&pics), "{what}: {pics}");
        // Cut in the middle of picture 40: the pictures before it are kept.
        let p = lost.pictures[40].at;
        let broken = lost.without_index(p.offset + p.size / 2 - lost.mdat.start);
        let (out, rep) = run(&reference.file, &broken).unwrap();
        assert_eq!(check(&lost, &out, &rep, false).0, 40, "{what}");
        assert_eq!(rep.stop, Stop::Cut, "{what}");
    }
    // Format B whose header points outside its field: not a picture.
    let mut cam = Camera::mjpeg();
    cam.mjpeg_b = true;
    let reference = camera::movie(82, cam, 30);
    let lost = camera::movie(83, cam, 60);
    let mut broken = lost.without_index(usize::MAX);
    let at = lost.broken_offset(lost.pictures[12].at.offset);
    // The quantization table offset, past the field's size.
    broken[at + 20..at + 24].copy_from_slice(&0x0010_0000u32.to_be_bytes());
    let (out, rep) = run(&reference.file, &broken).unwrap();
    assert!(check(&lost, &out, &rep, false).0 <= 12);
    // A plain Motion JPEG reference doesn't vouch for format B.
    let plain = camera::movie(84, Camera::mjpeg(), 30);
    assert!(run(&plain.file, &lost.without_index(usize::MAX)).is_err());
}

#[test]
fn av1_whose_last_obus_have_no_size_field_is_rebuilt() {
    let mut cam = Camera::av1();
    cam.av1_unsized_last = true;
    let reference = camera::movie(90, cam, 45);
    let lost = camera::movie(91, cam, 90);
    let (out, rep) = run(&reference.file, &lost.without_index(usize::MAX)).unwrap();
    let (pics, sound) = check(&lost, &out, &rep, false);
    assert_eq!((pics, sound), (lost.pictures.len(), lost.sound.len()));
    assert_eq!(rep.video, VideoCodec::Av1);
    assert_eq!(rep.stop, Stop::End);
    // Without sound, chunk after chunk of pictures.
    let mut quiet = cam;
    quiet.sound = Sound::None;
    let reference_q = camera::movie(92, quiet, 45);
    let lost_q = camera::movie(93, quiet, 90);
    // The data runs to the end of the file (the mdat's size was never
    // written): the last temporal unit could have been cut short, and isn't
    // kept.
    let (out, rep) = run(&reference_q.file, &lost_q.without_index(usize::MAX)).unwrap();
    assert_eq!(check(&lost_q, &out, &rep, false).0, lost_q.pictures.len() - 1);
    assert_eq!(rep.stop, Stop::Cut);
    // Cut in the middle of picture 50: the pictures before it are kept.
    // Where the data ends without an mdat size, the last temporal unit
    // can't be told from one cut short: it isn't kept.
    let p = lost.pictures[50].at;
    let broken = lost.without_index(p.offset + p.size / 2 - lost.mdat.start);
    let (out, rep) = run(&reference.file, &broken).unwrap();
    assert_eq!(check(&lost, &out, &rep, false).0, 50);
    assert_eq!(rep.stop, Stop::Cut);
    // An mdat whose size was written ends the data for sure: the last
    // temporal unit runs to it.
    let mut whole = lost.without_index(usize::MAX);
    let ftyp = u32::from_be_bytes(whole[..4].try_into().unwrap()) as usize;
    let size = (whole.len() - ftyp) as u32;
    whole[ftyp..ftyp + 4].copy_from_slice(&size.to_be_bytes());
    let (out, rep) = run(&reference.file, &whole).unwrap();
    assert_eq!(check(&lost, &out, &rep, false).0, lost.pictures.len());
    // A temporal unit that shows a frame out of order: where the one
    // before ends can't be shown, and nothing from there on is kept.
    let mut broken = lost.without_index(usize::MAX);
    let p = lost.pictures[20].at;
    let at = lost.broken_offset(p.offset);
    broken[at..at + 3].copy_from_slice(&[0x1A, 0x01, 0b1000_1000]);
    let (out, rep) = run(&reference.file, &broken).unwrap();
    let (pics, _) = check(&lost, &out, &rep, false);
    assert!((15..=19).contains(&pics), "{pics}");
    // A reference whose OBUs all have their size doesn't vouch for ones
    // without: nothing is guessed.
    let sized = camera::movie(94, Camera::av1(), 45);
    match run(&sized.file, &lost.without_index(usize::MAX)) {
        Ok((out, rep)) => assert!(check(&lost, &out, &rep, false).0 <= 1, "{rep:?}"),
        Err(e) => assert!(matches!(e, RebuildError::NothingFound | RebuildError::Mismatch), "{e:?}"),
    }
    // Sized temporal units still pass with a reference whose last OBUs
    // have no size field.
    let lost_sized = camera::movie(95, Camera::av1(), 60);
    let (out, rep) = run(&reference.file, &lost_sized.without_index(usize::MAX)).unwrap();
    assert_eq!(check(&lost_sized, &out, &rep, false).0, lost_sized.pictures.len());
}

#[test]
fn an_hevc_sps_is_read_whole_for_its_timing() {
    use foundling_testkit::camera_codecs::{HEVC_CPB_LEN, hevc_sps_timed, hevc_vps_timed};
    // Two sub-layers, a conformance window, scaling lists, short-term
    // reference picture sets predicted from each other, long-term
    // reference pictures, then the VUI's clock and HRD parameters.
    let sps = video::sps_hevc(&hevc_sps_timed(1920, 1080, 500, 30_000)).unwrap();
    assert_eq!((sps.width, sps.height, sps.log2_max_poc_lsb), (1920, 1080, 8));
    let hrd = sps.hrd.unwrap();
    assert_eq!((hrd.num_units_in_tick, hrd.time_scale, hrd.cpb_len), (500, 30_000, HEVC_CPB_LEN));
    let lay = hrd.hevc.unwrap();
    assert!(lay.field_info && lay.hrd.nal && !lay.hrd.vcl);
    assert_eq!(lay.ctbs, 30 * 17);
    assert_eq!(lay.hrd.sub_pic.map(|s| (s.du_inc_len, s.in_pic_timing)), Some((16, true)));
    // Every bit is needed: 12 bytes fewer and the VUI can't be read.
    let mut short = hevc_sps_timed(1920, 1080, 500, 30_000);
    short.truncate(short.len() - 12);
    assert_eq!(video::sps_hevc(&short).map(|s| s.hrd), Some(None));
    // An SPS without a clock: the VPS gives it.
    let bare = hevc_sps_timed(1920, 1080, 0, 0);
    let vps = hevc_vps_timed(1001, 60_000);
    let mut c = vec![1, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 120, 0xF0, 0, 0xFC, 0xFD, 0xF8, 0xF8, 0, 0, 0x0F, 3];
    for (ty, nal) in [(32u8, &vps), (33, &bare), (34, &camera::hevc_pps())] {
        c.push(0x80 | ty);
        c.extend(1u16.to_be_bytes());
        c.extend((nal.len() as u16).to_be_bytes());
        c.extend(nal.iter());
    }
    let p = video::Params::from_hvcc(&c).unwrap();
    assert_eq!(p.sps[0].hrd, None);
    let h = p.hrd().unwrap();
    assert_eq!((h.num_units_in_tick, h.time_scale), (1001, 60_000));
    assert!(h.hevc.is_some_and(|l| l.field_info && l.hrd.sub_pic.is_none()));
}
