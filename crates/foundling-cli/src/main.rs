//! `foundling`: the command-line front end.
//!
//! Every scan starts by asking what happened (see `intake`). The answers
//! decide which passes run (filesystem, lost folders, carving) and what to
//! tell the user before anything is read.

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand};
use foundling_block::{FileSource, MappedImage, SectorMap, SharedSource, Slice};
use foundling_core::{Entry, EntryId, Evidence, Listing, Origin, Recoverability};
use foundling_engine::carving::{self, SearchSpace, append_to_listing};
use foundling_engine::triage::{MediaFacts, Plan, plan};
use foundling_engine::{
    DiscoverOptions, FoundBy, ScanOptions, ScanProgress, VolumeCandidate, VolumeInfo, discover, open, recover_to_dir,
    scan,
};
use foundling_sys::SameDevice;
use serde::Serialize;

mod extras;
mod filter;
mod guard;
mod info;
mod intake;
mod launch;
mod logging;
mod manifest;
mod nas;
mod unlock;

use filter::FilterArgs;
use guard::{ImageArgs, ProtectArgs, bail_if_cancelled, flow};
use intake::IntakeArgs;
use manifest::{AreaCheckpoint, ManifestSection, ScanCheckpoint, ScanManifest, SectionEncryption, SourceFingerprint};

#[derive(Parser, Debug)]
#[command(
    name = "foundling",
    version,
    about = "Find and recover lost files. Never writes to the source.",
    after_help = launch::MODES_HELP
)]
pub(crate) struct Cli {
    #[command(flatten)]
    log: logging::LogArgs,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// List storage devices.
    Devices {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check a drive's S.M.A.R.T. health report without scanning files.
    Health {
        /// The device to query, e.g. `/dev/sdb`.
        device: PathBuf,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Inspect partitions, encrypted volumes, containers, and drive metadata
    /// without scanning files.
    Info {
        /// A device (`/dev/sdb`), disk image, or NAS folder.
        source: PathBuf,
        /// A ddrescue mapfile for the image.
        #[arg(long)]
        mapfile: Option<PathBuf>,
        /// Search the whole source for lost volumes, not just the start.
        #[arg(long)]
        deep_search: bool,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Find volumes (FAT, exFAT, NTFS, ext2/3/4, Btrfs, XFS, HFS+, APFS) and recoverable files on a
    /// device or image.
    Scan {
        #[command(flatten)]
        src: SourceArgs,
        /// Include files that aren't deleted.
        #[arg(long)]
        all: bool,
        #[command(flatten)]
        filter: FilterArgs,
        /// Save the complete scan results to a manifest file for `recover --from-scan`.
        #[arg(long, value_name = "FILE")]
        save_scan: Option<PathBuf>,
        /// Save periodic content-carving checkpoints to a file.
        #[arg(long, value_name = "FILE")]
        checkpoint: Option<PathBuf>,
        /// Resume content carving from a previously saved checkpoint file.
        #[arg(long, value_name = "FILE")]
        resume: Option<PathBuf>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Copy a device to an image file first (gently, resumable, ddrescue-compatible
    /// map), then scan the copy. Best for SSDs and failing drives.
    Image {
        /// The device to copy, e.g. `/dev/sdb`.
        source: PathBuf,
        /// The image file to write, on a *different* drive.
        dest: PathBuf,
        #[command(flatten)]
        image: ImageArgs,
        #[command(flatten)]
        protect: ProtectArgs,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Undo drive protections left behind by a run that was killed or crashed.
    Unprotect {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Recover files into a folder on a *different* drive.
    Recover {
        #[command(flatten)]
        src: SourceArgs,
        /// Where to put recovered files. It must not be on the source device.
        #[arg(long, short = 'o')]
        to: PathBuf,
        /// Also copy files that aren't deleted.
        #[arg(long)]
        all: bool,
        #[command(flatten)]
        filter: FilterArgs,
        /// Also restore files whose data has been reused. They will be partly
        /// or wholly someone else's data.
        #[arg(long)]
        include_overwritten: bool,
        /// Reuse a scan manifest saved with `scan --save-scan` instead of rescanning.
        #[arg(long, value_name = "FILE")]
        from_scan: Option<PathBuf>,
        /// Skip duplicate files whose readable content has the same SHA-256 hash.
        #[arg(long)]
        dedup: bool,
        /// List what would be recovered without writing any files.
        #[arg(long)]
        dry_run: bool,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Repair an MP4/MOV (or Motion JPEG AVI) video that won't play because its index was never
    /// written (the camera's battery ran out, the card filled up), with the
    /// help of a video that plays, recorded on the same camera or phone with
    /// the same settings. Writes a new, repaired copy; nothing is changed.
    RepairVideo {
        /// A video that plays, from the same camera or phone, same settings.
        #[arg(long, short = 'r')]
        reference: PathBuf,
        /// The video that won't play.
        broken: PathBuf,
        /// The repaired copy to write. It must not exist yet.
        out: PathBuf,
        /// Allow writing the copy onto the drive the broken video is on. Don't,
        /// if you still hope to recover deleted files from that drive.
        #[arg(long)]
        allow_same_drive: bool,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print shell completion rules for bash, zsh, fish, or PowerShell.
    Completions {
        /// Target shell.
        #[arg(value_enum)]
        shell: extras::Shell,
    },
    /// Print a Unix manual page (`foundling.1`) in roff format.
    Man,
}

#[derive(clap::Args, Debug)]
struct SourceArgs {
    /// A device (`/dev/sdb`), an image file, or a folder of disk images
    /// taken from a NAS (put together as the NAS stored them).
    source: PathBuf,
    /// A ddrescue mapfile for the image. Unrescued areas read as missing,
    /// never as zeros.
    #[arg(long)]
    mapfile: Option<PathBuf>,
    /// Search the whole source for lost volumes, not just the start.
    #[arg(long)]
    deep_search: bool,
    /// Skip the free-space scan for folders from before a quick format (faster).
    #[arg(long)]
    no_orphans: bool,
    /// Only use the volume with this number (see `scan`).
    #[arg(long)]
    volume: Option<usize>,
    /// Copy the device to this image file first, then scan the copy.
    #[arg(long, value_name = "IMAGE")]
    image_to: Option<PathBuf>,
    #[command(flatten)]
    intake: IntakeArgs,
    #[command(flatten)]
    protect: ProtectArgs,
    #[command(flatten)]
    keys: unlock::KeyArgs,
}

impl Cmd {
    fn json_stdout(&self) -> bool {
        match self {
            Cmd::Devices { json }
            | Cmd::Health { json, .. }
            | Cmd::Info { json, .. }
            | Cmd::Scan { json, .. }
            | Cmd::Image { json, .. }
            | Cmd::Unprotect { json }
            | Cmd::Recover { json, .. }
            | Cmd::RepairVideo { json, .. } => *json,
            Cmd::Completions { .. } | Cmd::Man => true,
        }
    }
}

fn main() -> std::process::ExitCode {
    // `foundling` alone, `--gui` and `--cli` (see `launch`).
    let args = match launch::front_door() {
        ControlFlow::Continue(args) => args,
        ControlFlow::Break(code) => return code,
    };
    let cli = Cli::parse_from(args);
    if let Err(e) = logging::init(&cli.log, cli.cmd.json_stdout()) {
        eprintln!("error: {e:#}");
        return std::process::ExitCode::FAILURE;
    }
    guard::install_ctrlc();
    if !matches!(cli.cmd, Cmd::Unprotect { .. } | Cmd::Completions { .. } | Cmd::Man) {
        let _ = guard::restore_leftovers(false);
    }
    match run(cli) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.cmd {
        Cmd::Devices { json } => devices(json),
        Cmd::Health { device, json } => info::health_cmd(&device, json),
        Cmd::Info { source, mapfile, deep_search, json } => {
            info::info_cmd(&source, mapfile.as_deref(), deep_search, json)
        }
        Cmd::Unprotect { json } => {
            let report = guard::restore_leftovers(!json);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            Ok(())
        }
        Cmd::Image { source, dest, image, protect, json } => image_cmd(&source, &dest, &image, &protect, json),
        Cmd::Scan { mut src, all, filter, save_scan, checkpoint, resume, json } => {
            if json {
                src.keys.no_prompt = true;
                src.intake.no_questions = true;
            }
            scan_cmd(&src, all, &filter, save_scan.as_deref(), checkpoint.as_deref(), resume.as_deref(), json)
        }
        Cmd::Recover { mut src, to, all, filter, include_overwritten, from_scan, dedup, dry_run, json } => {
            if json {
                src.keys.no_prompt = true;
                src.intake.no_questions = true;
            }
            recover_cmd(&src, &to, all, &filter, include_overwritten, from_scan.as_deref(), dedup, dry_run, json)
        }
        Cmd::RepairVideo { reference, broken, out, allow_same_drive, json } => {
            repair_cmd(&reference, &broken, &out, allow_same_drive, json)
        }
        Cmd::Completions { shell } => extras::completions_cmd(&Cli::command(), shell),
        Cmd::Man => extras::man_cmd(&Cli::command()),
    }
}

#[derive(Serialize)]
struct RepairJsonReport {
    broken: String,
    reference: String,
    output: String,
    len_bytes: u64,
    codec: &'static str,
    sound: &'static str,
    kept_ms: u64,
    total_ms: u64,
    pictures: u64,
    keyframes: u64,
    sound_frames: u64,
    kept_bytes: u64,
    media_bytes: u64,
    stop: String,
    timing: &'static str,
    left_out: Vec<String>,
}

fn repair_cmd(reference: &Path, broken: &Path, out: &Path, allow_same_drive: bool, json: bool) -> Result<()> {
    use foundling_engine::video::{RepairError, SoundKind, Stop, Timing, VideoCodec, repair_file};
    let _awake = foundling_sys::awake::KeepAwake::hold("Repairing a video");
    for p in [reference, broken] {
        if foundling_sys::is_device(p) {
            bail!("{} is a drive, not a video file. Recover the video first (`foundling recover`).", p.display());
        }
    }
    if out.exists() {
        bail!("{} already exists. Choose a new name for the repaired copy.", out.display());
    }
    let dir = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    match foundling_sys::same_physical_disk(broken, dir) {
        SameDevice::Yes { disk } if !allow_same_drive => bail!(
            "refusing to write onto {disk}: the broken video is on that drive, and writing there can overwrite \
             deleted files you may still want back. Choose a folder on another drive (or add --allow-same-drive)."
        ),
        _ => {}
    }
    let show_prog = tty() && !logging::is_quiet();
    let mut shown = 0u64;
    let report = repair_file(reference, broken, out, &mut |p| {
        if show_prog && p.total > 0 {
            let pct = p.done.saturating_mul(100) / p.total;
            if pct != shown {
                shown = pct;
                eprint!("\rRepairing… {pct}% ");
            }
        }
        flow()
    });
    if show_prog {
        eprint!("\r                 \r");
    }
    let r = match report {
        Ok(r) => r,
        Err(e) if e.is_cancelled() => bail!("cancelled; nothing was written"),
        Err(RepairError::Write(e)) => return Err(e).context(format!("writing {}", out.display())),
        Err(e) => bail!("{e}"),
    };
    let codec = match r.video {
        VideoCodec::H264 => "H.264",
        VideoCodec::Hevc => "HEVC",
        VideoCodec::Mjpeg => "Motion JPEG",
        VideoCodec::ProRes => "ProRes",
        VideoCodec::Av1 => "AV1",
    };
    if json {
        let out_json = RepairJsonReport {
            broken: broken.display().to_string(),
            reference: reference.display().to_string(),
            output: out.display().to_string(),
            len_bytes: r.len,
            codec,
            sound: match r.sound {
                SoundKind::Aac => "aac",
                SoundKind::Pcm => "pcm",
                SoundKind::Adpcm => "adpcm",
                SoundKind::LeftOut => "left_out",
                SoundKind::None => "none",
            },
            kept_ms: r.kept_ms,
            total_ms: r.total_ms,
            pictures: r.pictures,
            keyframes: r.keyframes,
            sound_frames: r.sound_frames,
            kept_bytes: r.kept_bytes,
            media_bytes: r.media_bytes,
            stop: match r.stop {
                Stop::End => "end".into(),
                Stop::Cut => "cut".into(),
                Stop::NoMatch { at } => format!("no_match@{at}"),
                Stop::Mismatch { at } => format!("mismatch@{at}"),
                Stop::Limit => "limit".into(),
            },
            timing: match r.timing {
                Timing::Stream => "stream",
                Timing::Reference => "reference",
            },
            left_out: r.left_out,
        };
        println!("{}", serde_json::to_string_pretty(&out_json)?);
        return Ok(());
    }
    let sound = match r.sound {
        SoundKind::Aac => ", AAC sound",
        SoundKind::Pcm => ", uncompressed sound",
        SoundKind::Adpcm => ", IMA ADPCM sound",
        SoundKind::LeftOut => ", without its sound",
        SoundKind::None => "",
    };
    if matches!(r.stop, Stop::End | Stop::Cut) {
        println!("Repaired: {} kept ({codec}{sound}).", duration(r.kept_ms));
    } else {
        println!("Repaired: {} of about {} kept ({codec}{sound}).", duration(r.kept_ms), duration(r.total_ms));
    }
    println!(
        "  {} pictures ({} keyframes), {} sound samples; {} of {} of media data.",
        r.pictures,
        r.keyframes,
        r.sound_frames,
        human(r.kept_bytes),
        human(r.media_bytes)
    );
    match r.stop {
        Stop::End => {}
        Stop::Cut => println!("  The recording was cut short there: the rest was never written."),
        Stop::NoMatch { at } => {
            println!("  From byte {at} of the broken video on, nothing checks out: the rest was left out.")
        }
        Stop::Mismatch { at } => {
            println!("  From byte {at} on, the video was recorded with other settings: the rest was left out.")
        }
        Stop::Limit => println!("  The video is too long to repair whole: only the start was kept."),
    }
    if r.sound == SoundKind::LeftOut {
        println!("  The sound couldn't be rebuilt, so the copy is silent.");
    }
    if !r.left_out.is_empty() {
        println!(
            "  Left out: {} (what the camera stores beside picture and sound, such as timecode or sensor data).",
            r.left_out.join(", ")
        );
    }
    let lost_sound = r.sound_tracks.iter().filter(|s| **s == SoundKind::LeftOut).count();
    if lost_sound > 0 && r.sound != SoundKind::LeftOut {
        println!("  {lost_sound} of its {} sound tracks couldn't be rebuilt and were left out.", r.sound_tracks.len());
    }
    match r.timing {
        Timing::Stream => println!(
            "Wrote {} ({}). Its pictures are timed as the video itself records them: check that it plays as you \
             expect.",
            out.display(),
            human(r.len)
        ),
        Timing::Reference => println!(
            "Wrote {} ({}). Its timing comes from the reference: check that it plays as you expect.",
            out.display(),
            human(r.len)
        ),
    }
    Ok(())
}

/// `3 min 12 s`, `45 s`, `1 h 2 min`.
fn duration(ms: u64) -> String {
    let s = ms / 1000;
    match (s / 3600, s / 60 % 60, s % 60) {
        (0, 0, s) => format!("{s} s"),
        (0, m, s) => format!("{m} min {s} s"),
        (h, m, _) => format!("{h} h {m} min"),
    }
}

fn devices(json: bool) -> Result<()> {
    let devs = foundling_sys::list_devices()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&devs)?);
        return Ok(());
    }
    if devs.is_empty() {
        println!("No storage devices found.");
    }
    for d in devs {
        let model = [d.vendor.as_deref(), d.model.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" ");
        println!("{:<14} {:>10}  {:<26} {}", d.path.display(), human(d.size_bytes), d.friendly_kind(), model);
        for p in &d.partitions {
            let m = p.mount_points.iter().map(|m| m.display().to_string()).collect::<Vec<_>>().join(", ");
            let state = if m.is_empty() { String::new() } else { format!("mounted at {m}") };
            println!("  {:<12} {:>10}  {state}", p.path.display(), human(p.size_bytes));
        }
        if d.supports_discard && d.rotational == Some(false) && d.transport != foundling_sys::Transport::Usb {
            println!("  note: this SSD supports TRIM; deleted files on it are often already erased.");
        }
        if foundling_sys::protect::usage(&d.path).system {
            println!("  note: this computer is running from this drive.");
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct ImageJsonReport {
    source: String,
    dest: String,
    mapfile: String,
    total_bytes: u64,
    finished_bytes: u64,
    written_bytes: u64,
    bad_bytes: u64,
    pending_bytes: u64,
    complete: bool,
    cancelled: bool,
}

fn image_cmd(source: &Path, dest: &Path, args: &ImageArgs, protect: &ProtectArgs, json: bool) -> Result<()> {
    let _awake = foundling_sys::awake::KeepAwake::hold("Copying a drive to an image");
    let g = guard::protect_source(source, protect)?;
    let res = guard::make_image(source, dest, args);
    guard::release(g);
    let (report, map) = res?;
    if json {
        let complete = report.is_complete();
        let out = ImageJsonReport {
            source: source.display().to_string(),
            dest: dest.display().to_string(),
            mapfile: map.display().to_string(),
            total_bytes: report.total,
            finished_bytes: report.finished,
            written_bytes: report.written,
            bad_bytes: report.bad,
            pending_bytes: report.pending,
            complete,
            cancelled: report.cancelled,
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else if !report.cancelled && !logging::is_quiet() {
        eprintln!(
            "Next, scan the copy (the drive itself isn't needed any more):\n  foundling scan {} --mapfile {}",
            dest.display(),
            map.display()
        );
    }
    Ok(())
}

fn open_source(path: &Path, mapfile: Option<&Path>) -> Result<SharedSource> {
    match foundling_container::open(path, &foundling_container::OpenOptions::default()) {
        Ok(Some(c)) => {
            if mapfile.is_some() {
                bail!("{} is a {} image; a ddrescue mapfile only goes with a raw image", path.display(), c.info.format);
            }
            if !logging::is_quiet() {
                eprintln!("{}: {}", path.display(), c.info.summary());
                for n in &c.info.notes {
                    eprintln!("note: {n}");
                }
            }
            return Ok(c.source);
        }
        Ok(None) => {}
        Err(e) => bail!("cannot open {}: {e}", path.display()),
    }
    let file = FileSource::open(path).map_err(|e| {
        let hint = if e.kind() == std::io::ErrorKind::PermissionDenied {
            "\nhint: reading a device needs administrator rights, e.g. `sudo foundling …`"
        } else {
            ""
        };
        anyhow::anyhow!("cannot open {}: {e}{hint}", path.display())
    })?;
    let file: SharedSource = Arc::new(file);
    Ok(match mapfile {
        None => file,
        Some(m) => {
            let text = std::fs::read_to_string(m).with_context(|| format!("reading mapfile {}", m.display()))?;
            let map = SectorMap::parse(&text, file.len())?;
            Arc::new(MappedImage::new(file, map))
        }
    })
}

/// What the OS knows about the source device, if it is one.
fn device_facts(path: &Path) -> (MediaFacts, Option<String>) {
    if !foundling_sys::is_device(path) {
        return (MediaFacts::default(), None);
    }
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Ok(devs) = foundling_sys::list_devices() else { return (MediaFacts::default(), None) };
    let Some(d) = devs.into_iter().find(|d| {
        info::same_device_path(&d.path, &canon)
            || info::same_device_path(&d.path, path)
            || d.partitions
                .iter()
                .any(|p| info::same_device_path(&p.path, &canon) || info::same_device_path(&p.path, path))
    }) else {
        return (MediaFacts::default(), None);
    };
    let facts = MediaFacts {
        supports_discard: Some(d.supports_discard),
        rotational: d.rotational,
        usb: Some(d.transport == foundling_sys::Transport::Usb),
        removable: Some(d.removable),
        system_disk: Some(foundling_sys::protect::usage(path).system),
    };
    let model = d.model.clone().unwrap_or_default();
    (facts, Some(format!("{} {model}", d.friendly_kind()).trim().to_string()))
}

fn found_by(f: &FoundBy) -> String {
    match f {
        FoundBy::PartitionTable { scheme, index } => {
            format!("{scheme:?} partition {index}").replace("Mbr", "MBR").replace("Gpt", "GPT")
        }
        FoundBy::WholeDevice => "whole device".into(),
        FoundBy::BootSectorSearch => "boot sector search (not in any partition table)".into(),
    }
}

fn tty() -> bool {
    std::io::stderr().is_terminal()
}

fn status(msg: std::fmt::Arguments<'_>) {
    if !logging::is_quiet() && tty() {
        eprint!("\r\x1b[2K{msg}");
        let _ = std::io::stderr().flush();
    }
}

fn clear_status() {
    if !logging::is_quiet() && tty() {
        eprint!("\r\x1b[2K");
    }
}

fn scan_progress() -> impl FnMut(ScanProgress) -> ControlFlow<()> {
    let mut last = u64::MAX;
    move |p| {
        if let ScanProgress::OrphanScan { done, total } = p
            && total > 0
        {
            let pct = done * 100 / total;
            if pct != last {
                last = pct;
                status(format_args!("  looking for lost folders… {pct:>3}%"));
            }
        }
        flow()
    }
}

/// One set of results with the source its extents refer to.
struct Section {
    title: String,
    candidate: Option<VolumeCandidate>,
    info: Option<VolumeInfo>,
    source: SharedSource,
    target_index: usize,
    volume_offset: u64,
    volume_len: u64,
    encrypted: bool,
    encryption: SectionEncryption,
    deep_discovered: bool,
    listing: Listing,
}

struct Analysis {
    src: SharedSource,
    fp: SourceFingerprint,
    /// What was scanned: the device, or the copy made of it.
    scanned: PathBuf,
    sections: Vec<(usize, Section)>,
    /// Undo the drive protections; released when the command is done.
    guards: Vec<foundling_sys::protect::Guard>,
    /// Every drive the search read from (the member disks of NAS storage):
    /// nothing may be written onto any of them.
    devices: Vec<PathBuf>,
}

fn blank_note(b: carving::BlankSample) {
    if logging::is_quiet() {
        return;
    }
    if let Some(n) = blank_note_text(&b) {
        eprintln!("{n}");
    }
}

fn blank_note_text(b: &carving::BlankSample) -> Option<String> {
    if !b.mostly_blank() {
        return None;
    }
    let p = b.blank_percent();
    let data = b.data_estimate();
    Some(if data == 0 {
        format!(
            "note: {p}% of the free space reads as blank: it was never written, or it was erased (by TRIM or a full \
             format). No sample of it held data, so searching by content will likely find little."
        )
    } else {
        format!(
            "note: {p}% of the free space reads as blank: it was never written, or it was erased (by TRIM or a full \
             format). About {} of it holds data, and that's what the search by content looks through.",
            human(data)
        )
    })
}

fn open_targets(
    path: &Path,
    mapfile: Option<&Path>,
    protect: &ProtectArgs,
    guards: &mut Vec<foundling_sys::protect::Guard>,
    devices: &mut Vec<PathBuf>,
) -> Result<Vec<(Option<String>, SharedSource)>> {
    let quiet = logging::is_quiet();
    let mut targets = Vec::new();
    if path.is_dir() && foundling_container::detect(path).is_none() {
        if mapfile.is_some() {
            bail!("{} is a folder; a ddrescue mapfile only goes with one image", path.display());
        }
        let found = nas::from_folder(path);
        if !quiet {
            for p in &found.problems {
                eprintln!("note: {p}");
            }
        }
        if found.storage.is_empty() {
            bail!(
                "no NAS or LVM storage could be put together from the disk images in {}. Scan each image on its own \
                 instead.",
                path.display()
            );
        }
        for st in found.storage {
            if !quiet {
                eprintln!("Put together from the disk images: {}", st.title);
                for n in &st.notes {
                    eprintln!("note: {n}");
                }
            }
            targets.push((Some(st.title), st.source));
        }
    } else {
        let src = logging::measure(open_source(path, mapfile)?);
        match nas::for_source(path, &src) {
            None => targets.push((None, src)),
            Some(found) => {
                if !quiet {
                    for p in &found.problems {
                        eprintln!("note: {p}");
                    }
                }
                if found.storage.is_empty() {
                    if !quiet {
                        eprintln!(
                            "note: {} is one disk of storage made of several disks, which can't be put together; \
                             searching this disk on its own.",
                            path.display()
                        );
                    }
                    targets.push((None, src));
                }
                for st in found.storage {
                    if !quiet {
                        eprintln!("{} is one disk of {}", path.display(), st.title);
                        for n in &st.notes {
                            eprintln!("note: {n}");
                        }
                    }
                    for d in &st.devices {
                        if devices.contains(d) {
                            continue;
                        }
                        guards.extend(guard::protect_source(d, protect)?);
                        devices.push(d.clone());
                    }
                    targets.push((Some(st.title), st.source));
                }
            }
        }
    }
    Ok(targets)
}

/// Intake, then discovery, then the passes the plan calls for. Returns
/// `None` if the plan says to stop.
fn analyze(args: &SourceArgs, ckpt_save: Option<&Path>, ckpt_resume: Option<&Path>) -> Result<Option<Analysis>> {
    let (facts, detected) = device_facts(&args.source);
    let situation = intake::gather(&args.intake, &facts, detected.as_deref())?;
    let p: Plan = plan(&situation, &facts);
    let carve = args.intake.carving(&p);
    intake::print_plan(&p, carve);
    if !p.proceed && !args.intake.anyway {
        if !logging::is_quiet() {
            eprintln!("Nothing was read from the device. (Use --anyway to scan regardless.)");
        }
        return Ok(None);
    }
    let is_device = foundling_sys::is_device(&args.source);
    let guard = guard::protect_source(&args.source, &args.protect)?;

    let (path, mapfile) = match &args.image_to {
        Some(dest) => {
            let (report, map) = guard::make_image(&args.source, dest, &ImageArgs::default())?;
            bail_if_cancelled()?;
            if !report.is_complete() {
                bail!("the copy isn't finished; run the same command again to resume it");
            }
            if !logging::is_quiet() {
                eprintln!();
            }
            (dest.clone(), Some(map))
        }
        None => {
            if p.image_first && is_device && !logging::is_quiet() {
                eprintln!(
                    "Tip: copy it first and scan the copy:\n  foundling scan {src} --image-to /other/drive/copy.img\n",
                    src = args.source.display()
                );
            }
            (args.source.clone(), args.mapfile.clone())
        }
    };

    let mut guards: Vec<foundling_sys::protect::Guard> = guard.into_iter().collect();
    let mut devices: Vec<PathBuf> = if is_device { vec![args.source.clone()] } else { Vec::new() };
    let targets = open_targets(&path, mapfile.as_deref(), &args.protect, &mut guards, &mut devices)?;
    let src = targets.first().map(|(_, s)| s.clone()).ok_or_else(|| anyhow::anyhow!("nothing to search"))?;
    let fp = manifest::fingerprint_targets(&targets);

    let save_path = ckpt_save.or(ckpt_resume);
    let mut ckpt_state = match ckpt_resume {
        Some(r) => ScanCheckpoint::load_verified(r, fp)?,
        None => ScanCheckpoint::new(fp),
    };

    let multi = targets.len() > 1;
    let mut sections = Vec::new();
    for (target_index, (title, target_src)) in targets.iter().enumerate() {
        let first = sections.iter().map(|(n, _)| *n).max().unwrap_or(0) + 1;
        let what = title.clone().unwrap_or_else(|| "device".to_string());
        sections.extend(search(
            target_index,
            target_src,
            args,
            &p,
            carve,
            first,
            if multi || title.is_some() { Some(&what) } else { None },
            save_path,
            &mut ckpt_state,
        )?);
    }
    Ok(Some(Analysis { src, fp, scanned: path, sections, guards, devices }))
}

struct CarveCtx<'a> {
    sec_num: usize,
    source: &'a dyn foundling_block::BlockSource,
    space: SearchSpace,
    listing: &'a mut Listing,
    ckpt_path: Option<&'a Path>,
    ckpt_state: &'a mut ScanCheckpoint,
}

fn carve_area(ctx: CarveCtx<'_>) -> Result<()> {
    const CHECKPOINT_EVERY: u64 = 16 << 20;
    let full_total = ctx.space.len();
    let saved_area = ctx.ckpt_state.area(ctx.sec_num).cloned();
    let same_len = saved_area.as_ref().is_some_and(|a| a.total_bytes == full_total);
    let mut skip = if same_len {
        saved_area.as_ref().map_or(0, |a| a.done_bytes - (a.done_bytes % 512)).min(full_total)
    } else {
        0
    };
    let mut seen_offsets = match &saved_area {
        Some(a) => manifest::restore_carved_entries(ctx.listing, &a.carved),
        None => HashSet::new(),
    };
    if same_len && skip >= full_total {
        return Ok(());
    }
    if skip >= full_total {
        skip = 0;
    }

    let carved_ranges: Vec<std::ops::Range<u64>> = saved_area
        .as_ref()
        .map(|a| {
            a.carved
                .iter()
                .flat_map(|c| c.entry.extents.iter().map(|e| e.offset..e.offset.saturating_add(e.len)))
                .collect()
        })
        .unwrap_or_default();
    let skipped = ctx.space.skip_stream(skip);
    let run_space = if carved_ranges.is_empty() { skipped } else { skipped.subtract(&carved_ranges) };
    let base_done = full_total.saturating_sub(run_space.len());
    let named = carving::NamedFiles::new(ctx.listing);
    let listing_cell = RefCell::new(ctx.listing);
    let ckpt_cell = RefCell::new(ctx.ckpt_state);
    let mut last_pct = u64::MAX;
    let mut last_ckpt_bytes = 0u64;
    let mut last_done_bytes = 0u64;

    carving::carve_space_each(
        ctx.source,
        &run_space,
        &mut |f| {
            if !named.contains(f) && seen_offsets.insert(f.offset) {
                let mut listing = listing_cell.borrow_mut();
                append_to_listing(&mut listing, std::slice::from_ref(f));
            }
        },
        &mut |cp| {
            let fl = flow();
            if fl.is_continue() {
                last_done_bytes = cp.done_bytes;
                let overall_done = base_done.saturating_add(cp.done_bytes).min(full_total);
                let pct = (overall_done * 100).checked_div(full_total).unwrap_or(100);
                if pct != last_pct {
                    last_pct = pct;
                    let total_found = listing_cell.borrow().entries.iter().filter(|e| !e.is_dir()).count();
                    status(format_args!("  searching by content… {pct:>3}% ({total_found} files so far)"));
                }
                if let Some(path) = ctx.ckpt_path
                    && cp.done_bytes.saturating_sub(last_ckpt_bytes) >= CHECKPOINT_EVERY
                {
                    last_ckpt_bytes = cp.done_bytes;
                    let carved = manifest::collect_carved_entries(&listing_cell.borrow());
                    let mut ck = ckpt_cell.borrow_mut();
                    ck.upsert_area(AreaCheckpoint {
                        section_number: ctx.sec_num,
                        done_bytes: overall_done,
                        total_bytes: full_total,
                        carved,
                    });
                    let _ = ck.save(path);
                }
            }
            fl
        },
    );
    clear_status();

    let final_done =
        if guard::cancelled() { base_done.saturating_add(last_done_bytes).min(full_total) } else { full_total };
    if let Some(path) = ctx.ckpt_path {
        let carved = manifest::collect_carved_entries(&listing_cell.borrow());
        let mut ck = ckpt_cell.borrow_mut();
        ck.upsert_area(AreaCheckpoint {
            section_number: ctx.sec_num,
            done_bytes: final_done,
            total_bytes: full_total,
            carved,
        });
        ck.save(path)?;
    }
    bail_if_cancelled()?;
    Ok(())
}

/// Discovery, then the passes the plan calls for, on one source. Volumes
/// are numbered from `first`; `whole` names the source when it isn't the
/// device itself (NAS storage).
#[allow(clippy::too_many_arguments)]
fn search(
    target_index: usize,
    src: &SharedSource,
    args: &SourceArgs,
    p: &Plan,
    carve: bool,
    first: usize,
    whole: Option<&str>,
    ckpt_save: Option<&Path>,
    ckpt_state: &mut ScanCheckpoint,
) -> Result<Vec<(usize, Section)>> {
    let quiet = logging::is_quiet();
    let deep_discovered = args.deep_search || p.discover.deep;
    let src = src.clone();
    let d = discover(&src, DiscoverOptions { deep: deep_discovered });
    if !quiet {
        for n in &d.table.notes {
            eprintln!("note: {n}");
        }
    }
    let mut sections = Vec::new();
    let mut todo = Vec::new();
    let mut available_volumes = d.volumes.len();
    for (i, c) in d.volumes.iter().enumerate() {
        let n = first + i;
        if args.volume.is_some_and(|v| v != n) {
            continue;
        }
        todo.push((n, open(&src, c).with_context(|| format!("opening volume {n}"))?, false, SectionEncryption::None));
    }
    let mut next_n = first + d.volumes.len();
    let unlocked = unlock::unlock_all(&src, &d.locked, next_n, args.keys)?;
    if let Some(max_n) = unlocked.iter().map(|(n, _)| *n).max() {
        next_n = next_n.max(max_n + 1);
    }
    available_volumes += unlocked.len();
    for (n, v) in unlocked {
        if args.volume.is_none_or(|w| w == n) {
            todo.push((n, v, true, SectionEncryption::Locked));
        }
    }
    let (vc_vols, vc_unlocked) = unlock::unlock_veracrypt(&src, &d.table.partitions, next_n, args.keys);
    available_volumes += vc_vols.len();
    for (n, v) in vc_vols {
        if args.volume.is_none_or(|w| w == n) {
            todo.push((n, v, true, SectionEncryption::VeraCrypt));
        }
    }
    if let Some(req) = args.volume
        && todo.is_empty()
        && available_volumes > 0
    {
        bail!("volume {req} not found on {}", args.source.display());
    }
    if args.keys.veracrypt && !vc_unlocked && todo.is_empty() {
        bail!("could not unlock a VeraCrypt or TrueCrypt volume on {} with that key", args.source.display());
    }
    for (n, mut vol, mut encrypted, mut enc_kind) in todo {
        if vol.has_locked_volumes() {
            if let Some(secret) = unlock::read_secret(
                "APFS container has FileVault-encrypted volume(s). Password or recovery key: ",
                args.keys,
            ) {
                let count = vol.unlock_embedded(&secret);
                if count > 0 {
                    if !quiet {
                        eprintln!("  Unlocked {count} FileVault volume(s).");
                    }
                    encrypted = true;
                    enc_kind = SectionEncryption::ApfsFileVault;
                } else if !quiet {
                    eprintln!("  Could not unlock the FileVault volume(s) with that password or recovery key.");
                }
            } else if !quiet {
                eprintln!(
                    "  note: APFS container holds FileVault-encrypted volume(s); pass --key or FOUNDLING_KEY to unlock."
                );
            }
        }
        let c = vol.candidate.clone();
        let opts = ScanOptions { orphan_scan: p.scan.orphan_scan && !args.no_orphans };
        let mut listing = scan(&vol, opts, &mut scan_progress());
        clear_status();
        bail_if_cancelled()?;
        if carve {
            blank_note(carving::blank_check_volume(&vol));
            let space = carving::volume_search_space(&vol, &listing);
            carve_area(CarveCtx {
                sec_num: n,
                source: &**vol.source(),
                space,
                listing: &mut listing,
                ckpt_path: ckpt_save,
                ckpt_state,
            })?;
            let slots = carving::recordings(&listing);
            let clips = carving::video_slack(&**vol.source(), &slots, || {
                if guard::cancelled() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
            });
            bail_if_cancelled()?;
            append_to_listing(&mut listing, &clips);
        }
        let label = c.label.as_deref().map(|l| format!(" \"{l}\"")).unwrap_or_default();
        sections.push((
            n,
            Section {
                title: format!(
                    "Volume {n}: {}{label}, {} at offset {}{}; found via {}",
                    c.fs,
                    human(c.len),
                    human(c.offset),
                    whole.map(|w| format!(" of {w}")).unwrap_or_default(),
                    found_by(&c.found_by)
                ),
                info: Some(vol.info()),
                target_index,
                volume_offset: c.offset,
                volume_len: c.len,
                encrypted,
                encryption: enc_kind,
                deep_discovered,
                candidate: Some(c),
                source: vol.source().clone(),
                listing,
            },
        ));
    }

    if d.volumes.is_empty() && !d.locked.is_empty() {
        if sections.is_empty() {
            bail!(
                "everything Foundling found on {} is encrypted and still locked. Without the key its contents look \
                 like random noise, so nothing can be found on it, not even by searching by content.",
                args.source.display()
            );
        }
    } else if sections.is_empty() {
        if let Some(req) = args.volume {
            bail!("volume {req} not found on {}", args.source.display());
        }
        if !carve {
            bail!(
                "no supported filesystem found on {}. Try --carve to search for files by their content.",
                args.source.display()
            );
        }
        if !quiet {
            eprintln!("No readable filesystem found, so searching the whole device by content.");
        }
        blank_note(carving::blank_check_source(&src));
        let mut listing = Listing::default();
        carve_area(CarveCtx {
            sec_num: first,
            source: &*src,
            space: SearchSpace::whole(src.len()),
            listing: &mut listing,
            ckpt_path: ckpt_save,
            ckpt_state,
        })?;
        let what = whole.unwrap_or("device");
        sections.push((
            first,
            Section {
                title: format!("Whole {what} ({}), searched by content", human(src.len())),
                candidate: None,
                info: None,
                target_index,
                volume_offset: 0,
                volume_len: src.len(),
                encrypted: false,
                encryption: SectionEncryption::None,
                deep_discovered,
                source: src.clone(),
                listing,
            },
        ));
    }
    Ok(sections)
}

/// Reconstruct an [`Analysis`] directly from a saved [`ScanManifest`] without rescanning.
fn open_manifest_analysis(args: &SourceArgs, manifest_path: &Path) -> Result<Analysis> {
    let is_device = foundling_sys::is_device(&args.source);
    let guard = guard::protect_source(&args.source, &args.protect)?;
    let mut guards: Vec<foundling_sys::protect::Guard> = guard.into_iter().collect();
    let mut devices: Vec<PathBuf> = if is_device { vec![args.source.clone()] } else { Vec::new() };
    let targets = open_targets(&args.source, args.mapfile.as_deref(), &args.protect, &mut guards, &mut devices)?;
    let first_src = targets.first().map(|(_, s)| s.clone()).ok_or_else(|| anyhow::anyhow!("nothing to read"))?;
    let fp = manifest::fingerprint_targets(&targets);
    let mf = ScanManifest::load_verified(manifest_path, fp)?;

    let selected: Vec<ManifestSection> =
        mf.sections.into_iter().filter(|sec| args.volume.is_none_or(|v| v == sec.number)).collect();
    if let Some(req) = args.volume
        && selected.is_empty()
    {
        bail!("volume {req} not found in scan manifest {}", manifest_path.display());
    }

    let mut sections = Vec::new();
    let mut unlocked_locked: Vec<(usize, Vec<foundling_engine::OpenedVolume>)> = Vec::new();
    let mut unlocked_vc: Vec<(usize, Vec<foundling_engine::OpenedVolume>)> = Vec::new();
    let mut filevault_secret: Option<zeroize::Zeroizing<String>> = None;

    for mut sec in selected {
        for e in &mut sec.listing.entries {
            e.refine_recoverability();
        }
        let (_, t_src) = targets.get(sec.target_index).ok_or_else(|| {
            anyhow::anyhow!("manifest section {} references missing target {}", sec.number, sec.target_index)
        })?;
        let enc = if sec.encryption == SectionEncryption::None && sec.encrypted {
            SectionEncryption::Locked
        } else {
            sec.encryption
        };
        let deep = args.deep_search || sec.deep_discovered;
        let sec_src: SharedSource = match enc {
            SectionEncryption::None => {
                if sec.volume_offset == 0 && sec.volume_len == t_src.len() {
                    t_src.clone()
                } else {
                    Arc::new(Slice::new(t_src.clone(), sec.volume_offset, sec.volume_len))
                }
            }
            SectionEncryption::Locked => {
                if !unlocked_locked.iter().any(|(idx, _)| *idx == sec.target_index) {
                    let disc = discover(t_src, DiscoverOptions { deep });
                    let vols = unlock::unlock_all(t_src, &disc.locked, 1, args.keys)?;
                    unlocked_locked.push((sec.target_index, vols.into_iter().map(|(_, v)| v).collect()));
                }
                let vols = unlocked_locked
                    .iter()
                    .find(|(idx, _)| *idx == sec.target_index)
                    .map(|(_, v)| v.as_slice())
                    .unwrap_or(&[]);
                vols.iter()
                    .find(|v| v.candidate.offset == sec.volume_offset && v.candidate.len == sec.volume_len)
                    .map(|v| v.source().clone())
                    .ok_or_else(|| {
                        anyhow::anyhow!("could not match encrypted volume {} from scan manifest", sec.number)
                    })?
            }
            SectionEncryption::VeraCrypt => {
                if !unlocked_vc.iter().any(|(idx, _)| *idx == sec.target_index) {
                    let disc = discover(t_src, DiscoverOptions { deep });
                    let mut vc_keys = args.keys;
                    vc_keys.veracrypt = true;
                    let (vols, _) = unlock::unlock_veracrypt(t_src, &disc.table.partitions, 1, vc_keys);
                    unlocked_vc.push((sec.target_index, vols.into_iter().map(|(_, v)| v).collect()));
                }
                let vols = unlocked_vc
                    .iter()
                    .find(|(idx, _)| *idx == sec.target_index)
                    .map(|(_, v)| v.as_slice())
                    .unwrap_or(&[]);
                vols.iter()
                    .find(|v| v.candidate.offset == sec.volume_offset && v.candidate.len == sec.volume_len)
                    .map(|v| v.source().clone())
                    .ok_or_else(|| {
                        anyhow::anyhow!("could not match VeraCrypt volume {} from scan manifest", sec.number)
                    })?
            }
            SectionEncryption::ApfsFileVault => {
                let disc = discover(t_src, DiscoverOptions { deep });
                let cand = disc
                    .volumes
                    .iter()
                    .find(|v| v.offset == sec.volume_offset && v.len == sec.volume_len)
                    .ok_or_else(|| {
                        anyhow::anyhow!("could not locate APFS container for volume {} from scan manifest", sec.number)
                    })?;
                let mut vol = open(t_src, cand).with_context(|| format!("opening APFS volume {}", sec.number))?;
                if vol.has_locked_volumes() {
                    if filevault_secret.is_none() {
                        filevault_secret = unlock::read_secret(
                            "APFS container has FileVault-encrypted volume(s). Password or recovery key: ",
                            args.keys,
                        );
                    }
                    let Some(secret) = filevault_secret.as_deref() else {
                        bail!(
                            "APFS volume {} requires a FileVault password or recovery key (--key or FOUNDLING_KEY)",
                            sec.number
                        );
                    };
                    if vol.unlock_embedded(secret) == 0 {
                        bail!(
                            "could not unlock APFS FileVault volume {} with that password or recovery key",
                            sec.number
                        );
                    }
                    // Register decrypted extent ranges into ApfsContainer's view source.
                    let _ = scan(&vol, ScanOptions { orphan_scan: false }, &mut |_| ControlFlow::Continue(()));
                }
                vol.source().clone()
            }
        };
        sections.push((
            sec.number,
            Section {
                title: sec.title,
                candidate: sec.volume,
                info: None,
                target_index: sec.target_index,
                volume_offset: sec.volume_offset,
                volume_len: sec.volume_len,
                encrypted: sec.encrypted,
                encryption: enc,
                deep_discovered: sec.deep_discovered,
                source: sec_src,
                listing: sec.listing,
            },
        ));
    }

    Ok(Analysis { src: first_src, fp, scanned: args.source.clone(), sections, guards, devices })
}

fn wanted(e: &Entry, all: bool) -> bool {
    !e.is_dir() && (all || matches!(e.origin, Origin::Deleted | Origin::Orphaned | Origin::Carved))
}

#[derive(Serialize)]
struct JsonSection<'a> {
    number: usize,
    title: &'a str,
    volume: Option<&'a VolumeCandidate>,
    files: Vec<JsonFile<'a>>,
}

#[derive(Serialize)]
struct JsonFile<'a> {
    confidence: foundling_core::Confidence,
    path: String,
    #[serde(flatten)]
    entry: &'a Entry,
}

fn scan_cmd(
    args: &SourceArgs,
    all: bool,
    filter: &FilterArgs,
    save_scan: Option<&Path>,
    checkpoint: Option<&Path>,
    resume: Option<&Path>,
    json: bool,
) -> Result<()> {
    let compiled = filter.compile()?;
    let _awake = foundling_sys::awake::KeepAwake::hold("Searching for lost files");
    let Some(mut a) = analyze(args, checkpoint, resume)? else {
        if json {
            println!("[]");
        }
        return Ok(());
    };
    for g in a.guards.drain(..) {
        guard::release(Some(g));
    }
    if let Some(manifest_path) = save_scan {
        let manifest_sections: Vec<ManifestSection> = a
            .sections
            .iter()
            .map(|(n, s)| ManifestSection {
                number: *n,
                title: s.title.clone(),
                volume_offset: s.volume_offset,
                volume_len: s.volume_len,
                encrypted: s.encrypted,
                encryption: s.encryption,
                target_index: s.target_index,
                deep_discovered: s.deep_discovered,
                volume: s.candidate.clone(),
                listing: s.listing.clone(),
            })
            .collect();
        ScanManifest::new(&a.scanned, a.fp, manifest_sections).save(manifest_path)?;
        if !json && !logging::is_quiet() {
            eprintln!("Saved scan manifest to {}", manifest_path.display());
        }
    }
    if json {
        let out: Vec<JsonSection<'_>> = a
            .sections
            .iter()
            .map(|(n, s)| JsonSection {
                number: *n,
                title: &s.title,
                volume: s.candidate.as_ref(),
                files: s
                    .listing
                    .entries
                    .iter()
                    .filter(|e| wanted(e, all))
                    .filter_map(|e| {
                        let path = s.listing.path(e.id).join("/");
                        compiled.matches(&path, e).then_some(JsonFile { path, confidence: e.confidence(), entry: e })
                    })
                    .collect(),
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    println!("Source: {} ({})", a.scanned.display(), human(a.src.len()));
    for (_, s) in &a.sections {
        println!("\n{}", s.title);
        for note in s.candidate.iter().flat_map(|c| &c.notes) {
            println!("  note: {note}");
        }
        if let Some(info) = &s.info
            && info.unreadable_metadata_bytes > 0
        {
            println!("  note: {} of filesystem metadata could not be read", human(info.unreadable_metadata_bytes));
        }
        let st = s.listing.stats();
        for (what, o) in
            [("Deleted", st.deleted), ("From before a format", st.orphaned), ("Found by content", st.carved)]
        {
            if o.files > 0 {
                let mut parts = vec![format!("{} appear complete", o.full)];
                if o.unverified > 0 {
                    parts.push(format!("{} unverified", o.unverified));
                }
                if o.partial > 0 {
                    parts.push(format!("{} partly overwritten", o.partial));
                }
                if o.damaged > 0 {
                    parts.push(format!("{} damaged", o.damaged));
                }
                if o.name_only > 0 {
                    parts.push(format!("{} name only", o.name_only));
                }
                println!("  {what}: {} files, {}. {}", o.files, human(o.bytes), parts.join(", "));
            }
        }
        if st.deleted.files + st.orphaned.files + st.carved.files == 0 {
            println!("  No lost files found.");
        }
        let mut rows: Vec<(String, &Entry)> = s
            .listing
            .entries
            .iter()
            .filter(|e| wanted(e, all))
            .filter_map(|e| {
                let p = s.listing.path(e.id).join("/");
                compiled.matches(&p, e).then_some((p, e))
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        if !rows.is_empty() {
            println!();
        }
        for (path, e) in rows {
            let origin = match e.origin {
                Origin::Live => "live",
                Origin::Deleted => "deleted",
                Origin::Orphaned => "lost",
                Origin::Carved => "content",
                Origin::Synthetic => "",
            };
            let when = e.modified.map(|t| t.to_string()).unwrap_or_default();
            let mut note = String::new();
            if let Some(n) = e.evidence.iter().find_map(|v| match v {
                Evidence::Reassembled { fragments } => Some(*fragments),
                _ => None,
            }) {
                note.push_str(&match n {
                    0..=2 => "  (put back together from two pieces)".to_string(),
                    n => format!("  (put back together from {n} pieces)"),
                });
            }
            if let Some(taken) = Evidence::shadow_copy(&e.evidence) {
                note.push_str(&match taken {
                    Some(t) => format!("  (earlier version, from a copy Windows kept on {t})"),
                    None => "  (earlier version, from a copy Windows kept)".to_string(),
                });
            }
            if e.evidence.contains(&Evidence::NameMatchedByPosition) {
                note.push_str("  (name matched by where it was stored: a guess, check it)");
            }
            println!(
                "  {:>10}  {:<8} {:<14} {:<26}  {path}{note}",
                human(e.size),
                origin,
                e.recoverability.to_string(),
                when
            );
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct PlannedFileJson {
    id: u32,
    path: String,
    size_bytes: u64,
    recoverability: Recoverability,
    confidence: foundling_core::Confidence,
    origin: Origin,
}

#[derive(Serialize)]
struct FailedFileJson {
    path: String,
    reason: String,
}

#[derive(Serialize)]
struct IncompleteFileJson {
    path: String,
    missing_bytes: u64,
}

#[derive(Serialize)]
struct RecoverJsonSection {
    number: usize,
    title: String,
    destination: String,
    files: Vec<PlannedFileJson>,
    files_written: u64,
    bytes_written: u64,
    incomplete: Vec<IncompleteFileJson>,
    failed: Vec<FailedFileJson>,
}

#[derive(Serialize)]
struct RecoverJsonReport {
    source: String,
    destination: String,
    dry_run: bool,
    from_scan: Option<String>,
    total_files: u64,
    total_bytes: u64,
    skipped_overwritten: u64,
    skipped_duplicates: u64,
    sections: Vec<RecoverJsonSection>,
}

#[allow(clippy::too_many_arguments)]
fn recover_cmd(
    args: &SourceArgs,
    to: &Path,
    all: bool,
    filter: &FilterArgs,
    include_overwritten: bool,
    from_scan: Option<&Path>,
    dedup: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let compiled = filter.compile()?;
    let _awake = foundling_sys::awake::KeepAwake::hold("Recovering files");
    match foundling_sys::same_device(&args.source, to) {
        SameDevice::Yes { disk } => bail!(
            "refusing to recover onto {disk}: it's the disk being recovered. Writing there can destroy the very files \
             you're trying to save. Choose a folder on another drive."
        ),
        SameDevice::Unknown if foundling_sys::is_device(&args.source) && !logging::is_quiet() => {
            eprintln!("warning: couldn't verify that {} is on a different disk from the source.", to.display());
        }
        _ => {}
    }

    let mut a = match from_scan {
        Some(manifest_path) => open_manifest_analysis(args, manifest_path)?,
        None => match analyze(args, None, None)? {
            Some(a) => a,
            None => {
                if json {
                    let out = RecoverJsonReport {
                        source: args.source.display().to_string(),
                        destination: to.display().to_string(),
                        dry_run,
                        from_scan: None,
                        total_files: 0,
                        total_bytes: 0,
                        skipped_overwritten: 0,
                        skipped_duplicates: 0,
                        sections: Vec::new(),
                    };
                    println!("{}", serde_json::to_string_pretty(&out)?);
                }
                return Ok(());
            }
        },
    };
    let guards = std::mem::take(&mut a.guards);
    for d in a.devices.iter().skip(1) {
        if let SameDevice::Yes { disk } = foundling_sys::same_device(d, to) {
            bail!(
                "refusing to recover onto {disk}: it's one of the disks of the storage being recovered. Choose a \
                 folder on another drive."
            );
        }
    }

    let multi = a.sections.len() > 1;
    let mut selected_total = 0u64;
    let mut total_files = 0u64;
    let mut total_bytes = 0u64;
    let mut skipped_overwritten = 0u64;
    let mut skipped_duplicates = 0u64;
    let mut json_sections = Vec::new();

    for (n, s) in &a.sections {
        bail_if_cancelled()?;
        let mut selected: Vec<(EntryId, String, &Entry)> = Vec::new();
        for e in &s.listing.entries {
            if !wanted(e, all) {
                continue;
            }
            let path = s.listing.path(e.id).join("/");
            if !compiled.matches(&path, e) {
                continue;
            }
            if !include_overwritten && e.recoverability == Recoverability::NameOnly {
                skipped_overwritten += 1;
                continue;
            }
            selected.push((e.id, path, e));
        }

        if dedup && selected.len() > 1 {
            let raw_ids: Vec<EntryId> = selected.iter().map(|(id, _, _)| *id).collect();
            let d = foundling_engine::dedup::deduplicate_until(&*s.source, &s.listing, &raw_ids, &mut flow);
            bail_if_cancelled()?;
            skipped_duplicates += d.skipped.len() as u64;
            let keep: std::collections::HashSet<EntryId> = d.kept.into_iter().collect();
            selected.retain(|(id, _, _)| keep.contains(id));
        }

        selected_total += selected.len() as u64;
        let dest = if multi { to.join(format!("volume-{n}")) } else { to.to_path_buf() };
        let planned_files: Vec<PlannedFileJson> = selected
            .iter()
            .map(|(id, path, e)| PlannedFileJson {
                id: id.0,
                path: path.clone(),
                size_bytes: e.size,
                recoverability: e.recoverability,
                confidence: e.confidence(),
                origin: e.origin,
            })
            .collect();

        if dry_run {
            let count = planned_files.len() as u64;
            let bytes: u64 = selected.iter().fold(0u64, |acc, (_, _, e)| acc.saturating_add(e.size));
            total_files = total_files.saturating_add(count);
            total_bytes = total_bytes.saturating_add(bytes);
            if !json {
                println!(
                    "{}: {} files ({}) would be recovered into {} [dry run]",
                    s.title,
                    count,
                    human(bytes),
                    dest.display()
                );
                for (_, path, e) in &selected {
                    println!("  {:>10}  {:<14}  {path}", human(e.size), e.recoverability.to_string());
                }
            }
            json_sections.push(RecoverJsonSection {
                number: *n,
                title: s.title.clone(),
                destination: dest.display().to_string(),
                files: planned_files,
                files_written: 0,
                bytes_written: 0,
                incomplete: Vec::new(),
                failed: Vec::new(),
            });
            continue;
        }

        let ids: Vec<EntryId> = selected.iter().map(|(id, _, _)| *id).collect();
        if ids.is_empty() {
            if json {
                json_sections.push(RecoverJsonSection {
                    number: *n,
                    title: s.title.clone(),
                    destination: dest.display().to_string(),
                    files: planned_files,
                    files_written: 0,
                    bytes_written: 0,
                    incomplete: Vec::new(),
                    failed: Vec::new(),
                });
            }
            continue;
        }
        let report = recover_to_dir(&*s.source, &s.listing, &ids, &dest, &mut |p| {
            status(format_args!("  recovering {}/{} files ({})", p.done_files, p.total_files, human(p.done_bytes)));
        })?;
        clear_status();
        total_files = total_files.saturating_add(report.files_written);
        total_bytes = total_bytes.saturating_add(report.bytes_written);
        if json {
            json_sections.push(RecoverJsonSection {
                number: *n,
                title: s.title.clone(),
                destination: dest.display().to_string(),
                files: planned_files,
                files_written: report.files_written,
                bytes_written: report.bytes_written,
                incomplete: report
                    .incomplete
                    .iter()
                    .map(|(p, missing)| IncompleteFileJson { path: p.display().to_string(), missing_bytes: *missing })
                    .collect(),
                failed: report
                    .failed
                    .iter()
                    .map(|(p, err)| FailedFileJson { path: p.display().to_string(), reason: err.clone() })
                    .collect(),
            });
        } else {
            println!(
                "{}: recovered {} files ({}) into {}",
                s.title,
                report.files_written,
                human(report.bytes_written),
                dest.display()
            );
            for (p, missing) in &report.incomplete {
                println!("  incomplete: {} ({} unreadable, filled with zeros)", p.display(), human(*missing));
            }
            for (p, err) in &report.failed {
                match err.strip_prefix("unsupported: ") {
                    Some(reason) => println!("  skipped: {}: {reason}", p.display()),
                    None => println!("  failed: {}: {err}", p.display()),
                }
            }
        }
    }

    for g in guards {
        guard::release(Some(g));
    }

    if json {
        let out = RecoverJsonReport {
            source: args.source.display().to_string(),
            destination: to.display().to_string(),
            dry_run,
            from_scan: from_scan.map(|p| p.display().to_string()),
            total_files,
            total_bytes,
            skipped_overwritten,
            skipped_duplicates,
            sections: json_sections,
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    if skipped_overwritten > 0 {
        println!(
            "Skipped {skipped_overwritten} files whose data has been completely overwritten (use --include-overwritten to keep them anyway)."
        );
    }
    if skipped_duplicates > 0 {
        println!("Skipped {skipped_duplicates} duplicate files with identical content (--dedup).");
    }
    if selected_total == 0 {
        println!("Nothing to recover.");
    }
    Ok(())
}

fn human(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mostly empty card whose few lost files fill the 1% that isn't
    /// blank: the note must not say there's little to find.
    #[test]
    fn blank_note_says_what_is_left_to_search() {
        let sample = |blank: u64| carving::BlankSample {
            sampled: 512 * 4096,
            blank: blank * 4096,
            unreadable: 0,
            space: 200 << 20,
        };
        assert_eq!(blank_note_text(&sample(400)), None, "78% blank is no reason for a note");
        let some = blank_note_text(&sample(507)).unwrap();
        assert!(some.contains("99%") && some.contains("About 2.0 MiB of it holds data"), "{some}");
        assert!(!some.contains("find little") && !some.contains("have been erased"), "{some}");
        let none = blank_note_text(&sample(512)).unwrap();
        assert!(none.contains("100%") && none.contains("find little"), "{none}");
    }
}
