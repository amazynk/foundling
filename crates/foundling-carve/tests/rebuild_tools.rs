//! Movies made by ffmpeg, when it's installed, rebuilt without their
//! index: Motion JPEG, ProRes and AV1 video, more than one sound track,
//! and H.264 that carries its own timing. The rebuilt index must hold
//! exactly the broken movie's own samples, and ffmpeg must play the copy
//! without an error. Each test is skipped without ffmpeg (or without the
//! encoder it needs).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;

use foundling_block::MemSource;
use foundling_carve::rebuild::{Report, SoundKind, Stop, Timing, VideoCodec, rebuild, sample_ranges};
use foundling_testkit::find_tool;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let base = std::env::var_os("CARGO_TARGET_TMPDIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("rebuild-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self, f: &str) -> PathBuf {
        self.0.join(f)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ffmpeg(s: &Scratch, args: &[&str], out: &str) -> Option<Vec<u8>> {
    let Some(ff) = find_tool("ffmpeg") else {
        eprintln!("skipped: ffmpeg isn't installed");
        return None;
    };
    let mut cmd = Command::new(ff);
    cmd.args(["-v", "error", "-y"]).args(args).arg(s.path(out));
    match cmd.output() {
        Ok(o) if o.status.success() => Some(std::fs::read(s.path(out)).unwrap()),
        Ok(o) => {
            eprintln!("skipped: {:?} failed: {}", cmd, String::from_utf8_lossy(&o.stderr));
            None
        }
        Err(e) => {
            eprintln!("skipped: {e}");
            None
        }
    }
}

/// Whether ffmpeg decodes `file` without a word of complaint.
fn plays(path: &Path) -> bool {
    let ff = find_tool("ffmpeg").unwrap();
    let o = Command::new(ff).args(["-v", "error", "-i"]).arg(path).args(["-f", "null", "-"]).output().unwrap();
    if !o.stderr.is_empty() {
        eprintln!("{}", String::from_utf8_lossy(&o.stderr));
    }
    o.status.success() && o.stderr.is_empty()
}

/// The top-level boxes: (type, start, size).
fn top(file: &[u8]) -> Vec<([u8; 4], usize, usize)> {
    let mut out = Vec::new();
    let mut p = 0;
    while p + 8 <= file.len() {
        let mut size = u32::from_be_bytes(file[p..p + 4].try_into().unwrap()) as usize;
        if size == 1 {
            size = u64::from_be_bytes(file[p + 8..p + 16].try_into().unwrap()) as usize;
        }
        out.push((file[p + 4..p + 8].try_into().unwrap(), p, size));
        if size < 8 {
            break;
        }
        p += size;
    }
    out
}

/// The movie as a camera would leave it without its index: everything
/// before the `moov`, with the `mdat` size never written (0).
fn without_index(file: &[u8]) -> (Vec<u8>, usize) {
    let boxes = top(file);
    let (_, mdat, _) = *boxes.iter().find(|b| &b.0 == b"mdat").unwrap();
    let (_, moov, _) = *boxes.iter().find(|b| &b.0 == b"moov").unwrap();
    assert!(moov > mdat, "the index comes last");
    let mut out = file[..moov].to_vec();
    out[mdat..mdat + 4].copy_from_slice(&0u32.to_be_bytes());
    (out, mdat + 8)
}

/// Rebuild `lost` without its index, with `reference`, and check it: every
/// sample of the new index is one of the lost movie's samples (the same
/// bytes at the same place in its media data), and ffmpeg plays it.
/// Returns the report and how many of the lost movie's samples are kept,
/// of how many.
fn rebuilt(s: &Scratch, reference: &[u8], lost: &[u8], name: &str) -> (Report, usize, usize) {
    let (broken, data) = without_index(lost);
    let r = MemSource::new(reference.to_vec());
    let b = MemSource::new(broken.clone());
    let go = &mut |_: u64, _: u64| ControlFlow::Continue(());
    let rb = rebuild(&r, &b, go).unwrap_or_else(|e| panic!("{name}: {e}"));
    let mut out = Vec::new();
    rb.write_to(&b, &mut out, go).unwrap();
    let path = s.path(name);
    std::fs::write(&path, &out).unwrap();
    // Where the copied media data starts in the new file.
    let boxes = top(&out);
    let (_, mdat, _) = *boxes.iter().find(|b| &b.0 == b"mdat").unwrap();
    let header = if u32::from_be_bytes(out[mdat..mdat + 4].try_into().unwrap()) == 1 { 16 } else { 8 };
    let new_data = mdat + header;
    let theirs: HashSet<(u64, u64)> = sample_ranges(lost).unwrap().into_iter().map(|r| (r.start, r.end)).collect();
    let ours = sample_ranges(&out).unwrap();
    for x in &ours {
        // The rebuilt media data is the lost movie's, from its start.
        let o = (x.start - new_data as u64 + data as u64, x.end - new_data as u64 + data as u64);
        assert!(theirs.contains(&o), "{name}: sample {o:?} isn't one of the movie's");
        assert_eq!(&out[x.start as usize..x.end as usize], &lost[o.0 as usize..o.1 as usize]);
    }
    assert!(plays(&path), "{name}: ffmpeg doesn't play the rebuilt copy");
    (rb.report, ours.len(), theirs.len())
}

fn src(size: &str, rate: u32, pattern: &str) -> Vec<String> {
    vec![
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("{pattern}=size={size}:rate={rate}"),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        "sine=frequency=440:sample_rate=48000".into(),
    ]
}

/// A reference and a lost movie with the same settings: `codec` arguments
/// after the inputs.
fn pair(s: &Scratch, codec: &[&str], ext: &str, lost_src: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let args = |p: &str, secs: u32| -> Vec<String> {
        let mut a = src("320x240", 25, p);
        a.extend(codec.iter().map(|x| x.to_string()));
        a.extend(["-t".to_string(), secs.to_string()]);
        a
    };
    let r = args("testsrc", 2);
    let l = args(lost_src, 4);
    let reference = ffmpeg(s, &r.iter().map(String::as_str).collect::<Vec<_>>(), &format!("ref.{ext}"))?;
    let lost = ffmpeg(s, &l.iter().map(String::as_str).collect::<Vec<_>>(), &format!("lost.{ext}"))?;
    Some((reference, lost))
}

#[test]
fn motion_jpeg_with_pcm_sound() {
    let s = Scratch::new("mjpeg");
    let Some((reference, lost)) = pair(&s, &["-c:v", "mjpeg", "-q:v", "6", "-c:a", "pcm_s16le"], "mov", "testsrc2")
    else {
        return;
    };
    let (rep, kept, all) = rebuilt(&s, &reference, &lost, "mjpeg.mov");
    assert_eq!(rep.video, VideoCodec::Mjpeg);
    assert_eq!(rep.sound, SoundKind::Pcm);
    assert_eq!(rep.stop, Stop::End);
    assert_eq!(rep.pictures, 100);
    assert_eq!(rep.keyframes, 100);
    assert_eq!(kept, all);
}

#[test]
fn prores_with_pcm_sound() {
    let s = Scratch::new("prores");
    let Some((reference, lost)) = pair(
        &s,
        &["-c:v", "prores_ks", "-profile:v", "1", "-pix_fmt", "yuv422p10le", "-c:a", "pcm_s24le"],
        "mov",
        "testsrc2",
    ) else {
        return;
    };
    let (rep, kept, all) = rebuilt(&s, &reference, &lost, "prores.mov");
    assert_eq!(rep.video, VideoCodec::ProRes);
    assert_eq!(rep.sound, SoundKind::Pcm);
    assert_eq!(rep.stop, Stop::End);
    assert_eq!(rep.pictures, 100);
    assert_eq!(kept, all);
}

#[test]
fn av1_with_aac_sound() {
    let s = Scratch::new("av1");
    let Some((reference, lost)) =
        pair(&s, &["-c:v", "libaom-av1", "-cpu-used", "8", "-g", "12", "-c:a", "aac"], "mp4", "testsrc")
    else {
        return;
    };
    let (rep, kept, all) = rebuilt(&s, &reference, &lost, "av1.mp4");
    assert_eq!(rep.video, VideoCodec::Av1);
    assert_eq!(rep.sound, SoundKind::Aac);
    assert_eq!(rep.pictures, 100);
    assert_eq!(rep.keyframes, 9);
    assert!(kept + 2 >= all, "{kept} of {all}: {rep:?}");
}

#[test]
fn two_sound_tracks() {
    let s = Scratch::new("two-sounds");
    let mut extra = vec!["-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000"];
    extra.extend([
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:a",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-c:a:0",
        "aac",
        "-c:a:1",
        "pcm_s16le",
    ]);
    let Some((reference, lost)) = pair(&s, &extra, "mov", "testsrc2") else { return };
    let (rep, kept, all) = rebuilt(&s, &reference, &lost, "two.mov");
    assert_eq!(rep.video, VideoCodec::H264);
    assert_eq!(rep.sound_tracks, vec![SoundKind::Aac, SoundKind::Pcm]);
    assert_eq!(rep.pictures, 100);
    // The sound after the last picture can't all be confirmed (its last
    // chunks are shorter than the camera's usual ones): a little is lost
    // there. Uncompressed sound counts every sample frame here.
    assert!(kept * 100 >= all * 95, "{kept} of {all}: {rep:?}");
}

#[test]
fn h264_with_its_own_timing() {
    let s = Scratch::new("pic-timing");
    let codec = [
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-x264-params",
        "nal-hrd=vbr:pic-struct=1",
        "-b:v",
        "400k",
        "-maxrate",
        "400k",
        "-bufsize",
        "800k",
        "-an",
    ];
    let Some((reference, lost)) = pair(&s, &codec, "mp4", "testsrc2") else { return };
    let (rep, kept, all) = rebuilt(&s, &reference, &lost, "timing.mp4");
    assert_eq!(rep.timing, Timing::Stream, "{rep:?}");
    assert_eq!(rep.pictures, 100);
    assert_eq!(kept, all);
}
