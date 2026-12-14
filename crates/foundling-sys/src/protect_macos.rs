//! macOS: `diskutil` to unmount, and `/etc/fstab` `noauto` lines (by volume
//! UUID) to stop automatic mounting. APFS trims free space when a volume
//! mounts, so staying unmounted is what protects the data.
//!
//! Not yet tested on real hardware.

use std::fs;
use std::io;
use std::path::Path;

use super::{Guard, MountUse, Outcome, ProtectOptions, Step, StepReport, Undo, Usage, run};

const FSTAB: &str = "/etc/fstab";

/// `/dev/rdisk2s1` → `disk2s1`.
fn disk_id(source: &Path) -> Option<String> {
    let name = source.file_name()?.to_str()?;
    let id = name.strip_prefix('r').unwrap_or(name);
    id.starts_with("disk").then(|| id.to_string())
}

/// The source plus any APFS containers synthesized from (or holding) it.
fn related_ids(id: &str) -> Option<Vec<String>> {
    let mut ids = vec![id.to_string()];
    let text = run("diskutil", &["list", id]).ok()?;
    for l in text.lines() {
        let trimmed = l.trim();
        if l.contains("(synthesized)")
            && let Some(synth) = trimmed.strip_prefix("/dev/").and_then(|r| r.split_whitespace().next())
            && let Some(whole) = crate::macos::whole_of(synth)
            && !ids.iter().any(|i| i == &whole)
        {
            ids.push(whole);
        }
        if let Some(rest) = l.split("Container ").nth(1)
            && let Some(c) = rest.split_whitespace().next()
            && crate::macos::whole_of(c).is_some()
            && !ids.iter().any(|i| i == c)
        {
            ids.push(c.to_string());
        }
    }
    Some(ids)
}

/// Volume identifiers (`diskNsM`) on the given disks.
fn volume_ids(ids: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for id in ids {
        if let Ok(text) = run("diskutil", &["list", id]) {
            for l in text.lines() {
                if let Some(last) = l.split_whitespace().last()
                    && last.starts_with("disk")
                    && last.contains('s')
                    && !out.iter().any(|o| o == last)
                {
                    out.push(last.to_string());
                }
            }
        }
    }
    out
}

/// `mount` output: `/dev/disk2s1 on /Volumes/NO NAME (msdos, local, nodev, read-only)`.
pub(crate) fn parse_mount(text: &str) -> Vec<MountUse> {
    text.lines()
        .filter_map(|l| {
            let (dev, rest) = l.split_once(" on ")?;
            let (mnt, opts) = rest.rsplit_once(" (")?;
            let opts = opts.trim_end_matches(')');
            let mut o = opts.split(", ");
            let fs_type = o.next().unwrap_or("").to_string();
            dev.starts_with("/dev/").then(|| MountUse {
                device: dev.into(),
                mount_point: mnt.into(),
                read_only: opts.split(", ").any(|x| x == "read-only"),
                fs_type,
            })
        })
        .collect()
}

pub fn usage(source: &Path) -> Usage {
    let Some(id) = disk_id(source) else { return Usage::default() };
    let Some(ids) = related_ids(&id) else { return Usage::default() };
    let Ok(mount_out) = run("mount", &[]) else { return Usage::default() };
    let ours = |dev: &Path| {
        let Some(n) = dev.file_name().and_then(|n| n.to_str()) else { return false };
        ids.iter().any(|i| n == i || n.starts_with(&format!("{i}s")))
    };
    let mounts: Vec<MountUse> = parse_mount(&mount_out).into_iter().filter(|m| ours(&m.device)).collect();
    let system = mounts.iter().any(|m| m.mount_point == Path::new("/") || m.mount_point.starts_with("/System/Volumes"));
    Usage { mounts, swaps: Vec::new(), system, checked: true }
}

fn is_root() -> bool {
    run("id", &["-u"]).is_ok_and(|s| s.trim() == "0")
}

pub fn protect(source: &Path, opts: ProtectOptions, guard: &mut Guard) -> Vec<StepReport> {
    let mut out = Vec::new();
    let Some(id) = disk_id(source) else {
        return vec![StepReport::new(Step::Unmount, Outcome::Failed { reason: "not a /dev/diskN path".into() })];
    };
    let ids = related_ids(&id).unwrap_or_else(|| vec![id.clone()]);
    let root = is_root();
    if opts.block_discard {
        out.push(StepReport::new(Step::BlockDiscard, Outcome::Unsupported).note(
            "macOS has no per-drive TRIM switch. Keeping the drive unmounted prevents TRIM (APFS trims when a volume \
             mounts).",
        ));
    }
    if opts.block_automount {
        out.push(if root {
            fstab_noauto(&ids, guard)
        } else {
            StepReport::new(Step::BlockAutomount, Outcome::NeedsAdmin)
        });
    }
    if opts.unmount {
        let u = usage(source);
        out.push(if !u.in_use() {
            StepReport::new(Step::Unmount, Outcome::NotNeeded)
        } else if u.system {
            StepReport::new(
                Step::Unmount,
                Outcome::Failed { reason: "the computer is running from this drive, so it can't be unmounted".into() },
            )
        } else {
            let errs: Vec<String> = ids
                .iter()
                .filter_map(|i| {
                    let whole = !i.trim_start_matches("disk").contains('s');
                    let r = if whole { run("diskutil", &["unmountDisk", i]) } else { run("diskutil", &["unmount", i]) };
                    r.err().map(|e| format!("{i}: {e}"))
                })
                .collect();
            if errs.is_empty() {
                StepReport::new(Step::Unmount, Outcome::Done)
            } else {
                StepReport::new(Step::Unmount, Outcome::Failed { reason: errs.join("; ") })
            }
        });
    }
    if opts.read_only {
        out.push(StepReport::new(Step::ReadOnly, Outcome::Unsupported));
    }
    if opts.system_trim_off {
        out.push(
            StepReport::new(Step::SystemTrimOff, Outcome::Unsupported)
                .note("On macOS this needs `sudo trimforce disable` and a restart."),
        );
    }
    out
}

fn fstab_noauto(ids: &[String], guard: &mut Guard) -> StepReport {
    let step = Step::BlockAutomount;
    let tag = format!("foundling-protect-{}", std::process::id());
    let mut lines = String::new();
    for v in volume_ids(ids) {
        let Ok(info) = run("diskutil", &["info", &v]) else { continue };
        let field = |k: &str| {
            info.lines().find_map(|l| l.trim().strip_prefix(k).map(|r| r.trim().to_string())).filter(|s| !s.is_empty())
        };
        let (Some(uuid), Some(ty)) = (field("Volume UUID:"), field("Type (Bundle):")) else { continue };
        lines += &format!("UUID={uuid} none {ty} rw,noauto # {tag}\n");
    }
    if lines.is_empty() {
        return StepReport::new(step, Outcome::NotNeeded).note("No volumes with a UUID were found on this drive.");
    }
    guard.record(Undo::RemoveFstabLines { tag });
    let mut text = fs::read_to_string(FSTAB).unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text += &lines;
    match fs::write(FSTAB, text) {
        Ok(()) => StepReport::new(step, Outcome::Done),
        Err(e) => StepReport::new(step, Outcome::Failed { reason: e.to_string() }),
    }
}

pub fn undo(u: &Undo) -> io::Result<()> {
    match u {
        Undo::RemoveFstabLines { tag } => {
            // Only Foundling's own lines: `# foundling-protect-<pid>` at the end.
            let ours = tag
                .strip_prefix("foundling-protect-")
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
            if !ours {
                return Err(io::Error::other(format!("not a Foundling marker: {tag:?}")));
            }
            let marker = format!("# {tag}");
            let text = match fs::read_to_string(FSTAB) {
                Ok(t) => t,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            };
            let kept: String =
                text.lines().filter(|l| !l.trim_end().ends_with(&marker)).map(|l| format!("{l}\n")).collect();
            fs::write(FSTAB, kept)
        }
        _ => Ok(()),
    }
}

pub fn pid_alive(pid: u32) -> bool {
    run("kill", &["-0", &pid.to_string()]).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mount_lines() {
        let m = parse_mount("/dev/disk4s1 on /Volumes/NO NAME (msdos, local, nodev, nosuid, read-only, noowners)\n");
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].mount_point, Path::new("/Volumes/NO NAME"));
        assert_eq!(m[0].fs_type, "msdos");
        assert!(m[0].read_only);
    }
}
