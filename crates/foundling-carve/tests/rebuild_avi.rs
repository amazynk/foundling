//! Rebuilding the lost index of a Motion JPEG AVI (`foundling_carve::rebuild`
//! with an AVI reference), with recordings made by the testkit's AVI cameras.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::{ControlFlow, Range};

use foundling_block::MemSource;
use foundling_carve::rebuild::{
    RebuildError, Rebuilt, SoundKind, Stop, VideoCodec, rebuild, rebuild_avi, sample_ranges,
};
use foundling_testkit::avi::{AviCamera, AviSound, avi};

fn go(_: u64, _: u64) -> ControlFlow<()> {
    ControlFlow::Continue(())
}

fn run(reference: &[u8], broken: &[u8]) -> Result<(Rebuilt, Vec<u8>), RebuildError> {
    let r = MemSource::new(reference.to_vec());
    let b = MemSource::new(broken.to_vec());
    let rb = rebuild(&r, &b, &mut go)?;
    let mut out = Vec::new();
    let n = rb.write_to(&b, &mut out, &mut go).unwrap();
    assert_eq!(n, out.len() as u64);
    assert_eq!(rb.len(), out.len() as u64);
    Ok((rb, out))
}

/// The RIFF parts chain to the end of the file: (form type, start).
fn parts(out: &[u8]) -> Vec<(Vec<u8>, usize)> {
    let mut pos = 0usize;
    let mut v = Vec::new();
    while pos < out.len() {
        assert_eq!(&out[pos..pos + 4], b"RIFF");
        let size = u32::from_le_bytes(out[pos + 4..pos + 8].try_into().unwrap()) as usize;
        v.push((out[pos + 8..pos + 12].to_vec(), pos));
        pos += 8 + size;
    }
    assert_eq!(pos, out.len(), "the RIFF parts chain to the end");
    v
}

/// Every sample of the new index, in the file's order, is the next of
/// `expected` (data ranges of the broken file), byte for byte.
fn same_samples(out: &[u8], broken: &[u8], expected: &[Range<usize>]) {
    let mut got = sample_ranges(out).expect("a readable index");
    got.sort_by_key(|r| r.start);
    let mut want = expected.to_vec();
    want.sort_by_key(|r| r.start);
    assert_eq!(got.len(), want.len());
    for (g, w) in got.iter().zip(&want) {
        assert_eq!(&out[g.start as usize..g.end as usize], &broken[w.clone()]);
    }
}

#[test]
fn a_compact_cameras_avi_is_rebuilt() {
    let cam = AviCamera::compact();
    let reference = avi(1, cam, 20);
    let lost = avi(2, cam, 40);
    // The broken file holds no index; the reference does.
    assert!(sample_ranges(&lost.broken).is_none());
    assert!(sample_ranges(&reference.file).is_some());
    let (rb, out) = run(&reference.file, &lost.broken).unwrap();
    let rep = &rb.report;
    assert_eq!(rep.video, VideoCodec::Mjpeg);
    assert_eq!(rep.sound, SoundKind::Pcm);
    assert_eq!(rep.pictures, 40);
    assert_eq!(rep.keyframes, 40);
    assert_eq!(rep.sound_frames, 40);
    assert_eq!(rep.stop, Stop::End);
    assert_eq!(rep.kept_ms, 40 * 1000 / 30);
    assert_eq!(rep.total_ms, rep.kept_ms);
    assert!(rep.left_out.is_empty());
    assert_eq!(parts(&out), vec![(b"AVI ".to_vec(), 0)]);
    let mut all = lost.video.clone();
    all.extend(lost.audio.iter().cloned());
    same_samples(&out, &lost.broken, &all);
    // It is the recording as the camera would have closed it.
    assert_eq!(out, lost.file);
    // The same again.
    let (again, _) = run(&reference.file, &lost.broken).unwrap();
    assert_eq!(again.report, rb.report);
}

#[test]
fn a_dashcams_avi_keeps_its_adpcm_sound_and_dropped_pictures_and_leaves_out_gps() {
    let cam = AviCamera::dashcam();
    let reference = avi(3, cam, 30);
    let lost = avi(4, cam, 50);
    let (rb, out) = run(&reference.file, &lost.broken).unwrap();
    let rep = &rb.report;
    assert_eq!(rep.sound, SoundKind::Adpcm);
    assert_eq!(rep.sound_tracks, vec![SoundKind::Adpcm]);
    assert_eq!(rep.left_out, vec!["txts".to_string()]);
    assert_eq!(rep.pictures, 50);
    assert_eq!(rep.keyframes, 50 - 50 / 7);
    assert_eq!(rep.stop, Stop::End);
    let mut all = lost.video.clone();
    all.extend(lost.audio.iter().cloned());
    same_samples(&out, &lost.broken, &all);
}

#[test]
fn references_indexed_by_opendml_with_rec_lists_or_absolute_offsets_are_learned_from() {
    for change in [
        (|c: &mut AviCamera| c.odml_index = true) as fn(&mut AviCamera),
        |c| c.rec_lists = true,
        |c| c.absolute_idx1 = true,
    ] {
        let mut cam = AviCamera::compact();
        change(&mut cam);
        let reference = avi(5, cam, 12);
        let lost = avi(6, cam, 25);
        let (rb, out) = run(&reference.file, &lost.broken).unwrap();
        assert_eq!(rb.report.pictures, 25, "{cam:?}");
        let mut all = lost.video.clone();
        all.extend(lost.audio.iter().cloned());
        same_samples(&out, &lost.broken, &all);
    }
}

#[test]
fn a_long_recording_becomes_an_opendml_avi() {
    let cam = AviCamera::compact();
    let reference = avi(7, cam, 10);
    let lost = avi(8, cam, 120);
    let r = MemSource::new(reference.file.clone());
    let b = MemSource::new(lost.broken.clone());
    // Parts of at most 64 KiB, as a 1 GiB limit works on a long recording.
    let rb = rebuild_avi(&r, &b, 1 << 16, &mut go).unwrap();
    let mut out = Vec::new();
    rb.write_to(&b, &mut out, &mut go).unwrap();
    assert_eq!(rb.len(), out.len() as u64);
    let p = parts(&out);
    assert!(p.len() > 2, "{} parts", p.len());
    assert_eq!(p[0].0, b"AVI ");
    assert!(p[1..].iter().all(|x| x.0 == b"AVIX"));
    assert!(p.windows(2).all(|w| w[1].1 - w[0].1 <= (1 << 16) + 8));
    assert_eq!(rb.report.pictures, 120);
    // The OpenDML index finds every chunk, in every part.
    let mut all = lost.video.clone();
    all.extend(lost.audio.iter().cloned());
    same_samples(&out, &lost.broken, &all);
    // The new file can itself be the reference.
    let (again, _) = run(&out, &lost.broken).unwrap();
    assert_eq!(again.report.pictures, 120);
}

#[test]
fn a_recording_cut_short_or_overwritten_keeps_what_checks_out() {
    let cam = AviCamera::compact();
    let reference = avi(9, cam, 10);
    let lost = avi(10, cam, 30);
    // Cut inside the 21st picture.
    let v = &lost.video[20];
    let cut = &lost.broken[..v.start + 100];
    let (rb, out) = run(&reference.file, cut).unwrap();
    assert_eq!(rb.report.stop, Stop::Cut);
    assert_eq!(rb.report.pictures, 20);
    assert_eq!(rb.report.sound_frames, 20);
    same_samples(&out, cut, &[&lost.video[..20], &lost.audio[..20]].concat());

    // A picture overwritten in its middle: everything from its chunk on is dropped.
    let mut hit = lost.broken.clone();
    let v = lost.video[12].clone();
    let mid = (v.start + v.end) / 2;
    hit[mid..mid + 64].fill(0x55);
    let (rb, _) = run(&reference.file, &hit).unwrap();
    assert_eq!(rb.report.stop, Stop::NoMatch { at: v.start as u64 - 8 });
    assert_eq!(rb.report.pictures, 12);
    assert!(rb.report.total_ms > rb.report.kept_ms);

    // Zeros where chunks should be: stops there too.
    let mut zeroed = lost.broken.clone();
    let a = lost.audio[5].start - 8;
    zeroed[a..].fill(0);
    let (rb, _) = run(&reference.file, &zeroed).unwrap();
    assert_eq!(rb.report.stop, Stop::NoMatch { at: a as u64 });
    assert_eq!(rb.report.pictures, 6);
}

#[test]
fn other_settings_or_sound_that_cant_be_checked() {
    let compact = avi(11, AviCamera::compact(), 10);
    let dashcam = avi(12, AviCamera::dashcam(), 10);
    assert_eq!(run(&compact.file, &dashcam.broken).unwrap_err(), RebuildError::Mismatch);
    let mut bigger = AviCamera::compact();
    bigger.width = 96;
    let other = avi(13, bigger, 10);
    assert_eq!(run(&compact.file, &other.broken).unwrap_err(), RebuildError::Mismatch);

    // MP3 sound isn't checked: the copy is silent, and says so.
    let mut mp3 = AviCamera::compact();
    mp3.sound = AviSound::Mp3;
    let reference = avi(14, mp3, 10);
    let lost = avi(15, mp3, 20);
    let (rb, out) = run(&reference.file, &lost.broken).unwrap();
    assert_eq!(rb.report.sound, SoundKind::LeftOut);
    assert_eq!(rb.report.pictures, 20);
    assert_eq!(rb.report.sound_frames, 0);
    same_samples(&out, &lost.broken, &lost.video);

    // No sound at all.
    let mut mute = AviCamera::compact();
    mute.sound = AviSound::None;
    let (rb, _) = run(&avi(16, mute, 5).file, &avi(17, mute, 9).broken).unwrap();
    assert_eq!(rb.report.sound, SoundKind::None);
    assert_eq!(rb.report.pictures, 9);
}

#[test]
fn references_and_broken_files_that_arent_avis() {
    let lost = avi(18, AviCamera::compact(), 10);
    // A reference without an index doesn't play.
    assert_eq!(run(&lost.broken, &lost.broken).unwrap_err(), RebuildError::ReferenceNotMovie);
    let reference = avi(19, AviCamera::compact(), 10);
    assert_eq!(run(&reference.file, &[0u8; 4096]).unwrap_err(), RebuildError::BrokenNotMovie);
    // Nothing but the header.
    let movi = lost.video[0].start - 8;
    assert_eq!(run(&reference.file, &lost.broken[..movi]).unwrap_err(), RebuildError::NothingFound);
}

#[test]
fn an_unfinished_avi_is_carved_as_far_as_its_chunks_go_and_damaged() {
    use foundling_carve::{CarveOptions, Check, SearchSpace, carve};
    let lost = avi(20, AviCamera::compact(), 30);
    let mut disk = vec![0u8; 4096];
    disk.extend(&lost.broken);
    let end = disk.len();
    disk.resize(end.next_multiple_of(4096) + 8192, 0);
    let src = MemSource::new(disk.clone());
    let found =
        carve(
            &src,
            &SearchSpace::whole(disk.len() as u64),
            CarveOptions::default(),
            &mut |_| ControlFlow::Continue(()),
        );
    let f = found.iter().find(|f| f.offset == 4096).expect("found");
    assert_eq!(f.carved.ext, "avi");
    assert_eq!(f.carved.len, lost.broken.len() as u64);
    assert!(matches!(f.carved.check, Check::DamagedFrom { .. }), "{:?}", f.carved.check);
    // The whole recording, with its index, is whole as before.
    let mut disk = vec![0u8; 4096];
    disk.extend(&lost.file);
    disk.resize(disk.len().next_multiple_of(4096) + 8192, 0);
    let src = MemSource::new(disk.clone());
    let found =
        carve(
            &src,
            &SearchSpace::whole(disk.len() as u64),
            CarveOptions::default(),
            &mut |_| ControlFlow::Continue(()),
        );
    let f = found.iter().find(|f| f.offset == 4096).expect("found");
    assert_eq!(f.carved.len, lost.file.len() as u64);
    assert!(!matches!(f.carved.check, Check::DamagedFrom { .. }));
}
