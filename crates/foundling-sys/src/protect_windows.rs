//! Windows: take the disk offline (dismounts its volumes, stops automatic
//! mounting, and so stops NTFS and "Optimize Drives" from sending TRIM),
//! set its read-only attribute, and optionally `DisableDeleteNotify`.
//!
//! Raw reads of `\\.\PhysicalDriveN` still work while the disk is offline.
//!
//! Not yet tested on real hardware.

use std::io;
use std::path::{Path, PathBuf};

use super::{Guard, MountUse, Outcome, ProtectOptions, Step, StepReport, Undo, Usage, run};

/// `\\.\PhysicalDrive2` → 2.
fn disk_number(source: &Path) -> Option<u32> {
    let s = source.to_str()?.to_ascii_lowercase();
    s.strip_prefix(r"\\.\physicaldrive")?.parse().ok()
}

fn ps(script: &str) -> io::Result<String> {
    run("powershell", &["-NoProfile", "-NonInteractive", "-Command", script])
}

struct DiskState {
    offline: bool,
    read_only: bool,
    system: bool,
    letters: Vec<char>,
}

fn disk_state(n: u32) -> io::Result<DiskState> {
    let out = ps(&format!(
        "$d = Get-Disk -Number {n}; \"$($d.IsOffline)|$($d.IsReadOnly)|$($d.IsBoot -or $d.IsSystem)\"; \
         Get-Partition -DiskNumber {n} -ErrorAction SilentlyContinue | Where-Object DriveLetter | \
         ForEach-Object {{ \"$($_.DriveLetter)\" }}"
    ))?;
    parse_disk_state(&out).ok_or_else(|| io::Error::other(format!("Windows didn't describe disk {n}")))
}

/// The output of the script in [`disk_state`]: `False|False|False`, then
/// one drive letter per line. `None` unless all three flags are there (a
/// missing disk prints `||False`, and Wine's PowerShell prints nothing).
fn parse_disk_state(out: &str) -> Option<DiskState> {
    let mut lines = out.lines().map(str::trim).filter(|l| !l.is_empty());
    let flags = lines
        .next()?
        .split('|')
        .map(|f| match f.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        })
        .collect::<Option<Vec<bool>>>()?;
    let [offline, read_only, system] = flags[..] else { return None };
    let letters = lines.filter_map(|l| l.chars().next()).filter(char::is_ascii_alphabetic).collect();
    Some(DiskState { offline, read_only, system, letters })
}

/// Run `Set-Disk`, then read the disk back to see that it took: PowerShell
/// can succeed without doing anything (as under Wine).
fn set_disk(n: u32, script: &str, took: impl Fn(&DiskState) -> bool) -> Outcome {
    match ps(script).and_then(|_| disk_state(n)) {
        Ok(st) if took(&st) => Outcome::Done,
        Ok(_) => Outcome::Failed { reason: "Windows didn't make the change".into() },
        Err(e) => Outcome::Failed { reason: e.to_string() },
    }
}

pub fn usage(source: &Path) -> Usage {
    let Some(n) = disk_number(source) else { return Usage::default() };
    let Ok(st) = disk_state(n) else { return Usage::default() };
    let mounts = st
        .letters
        .iter()
        .map(|c| MountUse {
            device: PathBuf::from(format!(r"\\.\{c}:")),
            mount_point: PathBuf::from(format!(r"{c}:\")),
            fs_type: String::new(),
            read_only: st.read_only,
        })
        .collect();
    Usage { mounts, swaps: Vec::new(), system: st.system, checked: true }
}

fn is_admin() -> bool {
    run("net", &["session"]).is_ok()
}

pub fn protect(source: &Path, opts: ProtectOptions, guard: &mut Guard) -> Vec<StepReport> {
    let mut out = Vec::new();
    let Some(n) = disk_number(source) else {
        return vec![StepReport::new(
            Step::Unmount,
            Outcome::Failed { reason: r"not a \\.\PhysicalDriveN path".into() },
        )];
    };
    let admin = is_admin();
    let st = match disk_state(n) {
        Ok(s) => s,
        Err(e) => return vec![StepReport::new(Step::Unmount, Outcome::Failed { reason: e.to_string() })],
    };
    let take_offline = opts.unmount || opts.block_automount;
    if (take_offline || opts.read_only) && admin && !st.system {
        guard.record(Undo::WindowsDisk { number: n, offline: st.offline, read_only: st.read_only });
    }

    let offline_result = if !take_offline {
        None
    } else if st.system {
        Some(Outcome::Failed { reason: "Windows is running from this disk, so it can't be taken offline".into() })
    } else if st.offline {
        Some(Outcome::NotNeeded)
    } else if !admin {
        Some(Outcome::NeedsAdmin)
    } else {
        Some(set_disk(n, &format!("Set-Disk -Number {n} -IsOffline $true"), |st| st.offline))
    };
    if opts.block_discard {
        out.push(match &offline_result {
            Some(Outcome::Done | Outcome::NotNeeded) => {
                StepReport::new(Step::BlockDiscard, Outcome::Done).note("An offline disk gets no TRIM from Windows.")
            }
            _ => StepReport::new(Step::BlockDiscard, Outcome::Unsupported)
                .note("Windows stops TRIM to a disk only by taking it offline."),
        });
    }
    if let Some(o) = offline_result {
        if opts.block_automount {
            out.push(StepReport::new(Step::BlockAutomount, o.clone()));
        }
        if opts.unmount {
            out.push(StepReport::new(Step::Unmount, o).note("The disk is offline while Foundling works."));
        }
    }
    if opts.read_only {
        out.push(if st.read_only {
            StepReport::new(Step::ReadOnly, Outcome::NotNeeded)
        } else if !admin {
            StepReport::new(Step::ReadOnly, Outcome::NeedsAdmin)
        } else if st.system {
            StepReport::new(Step::ReadOnly, Outcome::Failed { reason: "Windows is running from this disk".into() })
        } else {
            StepReport::new(
                Step::ReadOnly,
                set_disk(n, &format!("Set-Disk -Number {n} -IsReadOnly $true"), |st| st.read_only),
            )
        });
    }
    if opts.system_trim_off {
        out.push(if admin {
            delete_notify_off(guard)
        } else {
            StepReport::new(Step::SystemTrimOff, Outcome::NeedsAdmin)
        });
    }
    out
}

/// Parse `fsutil behavior query DisableDeleteNotify`:
/// `NTFS DisableDeleteNotify = 0  (Allows TRIM ...)`. Older Windows prints
/// one line without the filesystem name, which means NTFS.
pub(crate) fn parse_delete_notify(text: &str) -> (Option<u8>, Option<u8>) {
    let mut ntfs = None;
    let mut refs = None;
    for l in text.lines() {
        let Some((k, v)) = l.split_once('=') else { continue };
        let Some(val) = v.split_whitespace().next().and_then(|x| x.parse::<u8>().ok()) else { continue };
        if k.contains("ReFS") {
            refs = Some(val);
        } else if k.contains("DisableDeleteNotify") {
            ntfs = Some(val);
        }
    }
    (ntfs, refs)
}

fn delete_notify_off(guard: &mut Guard) -> StepReport {
    let step = Step::SystemTrimOff;
    let (ntfs, refs) = match run("fsutil", &["behavior", "query", "DisableDeleteNotify"]) {
        Ok(t) => parse_delete_notify(&t),
        Err(e) => return StepReport::new(step, Outcome::Failed { reason: e.to_string() }),
    };
    if ntfs != Some(0) && refs != Some(0) {
        return StepReport::new(step, Outcome::NotNeeded);
    }
    guard.record(Undo::WindowsDeleteNotify { ntfs, refs });
    let mut errs = Vec::new();
    for (fs, cur) in [("NTFS", ntfs), ("ReFS", refs)] {
        if cur == Some(0)
            && let Err(e) = run("fsutil", &["behavior", "set", "DisableDeleteNotify", fs, "1"])
        {
            errs.push(format!("{fs}: {e}"));
        }
    }
    if errs.is_empty() {
        StepReport::new(step, Outcome::Done).note("TRIM is off for every drive until Foundling finishes.")
    } else {
        StepReport::new(step, Outcome::Failed { reason: errs.join("; ") })
    }
}

pub fn undo(u: &Undo) -> io::Result<()> {
    match u {
        Undo::WindowsDisk { number, offline, read_only } => {
            let b = |v: bool| if v { "$true" } else { "$false" };
            ps(&format!("Set-Disk -Number {number} -IsReadOnly {}", b(*read_only)))?;
            ps(&format!("Set-Disk -Number {number} -IsOffline {}", b(*offline))).map(drop)
        }
        Undo::WindowsDeleteNotify { ntfs, refs } => {
            for (fs, v) in [("NTFS", ntfs), ("ReFS", refs)] {
                if let Some(v) = v {
                    run("fsutil", &["behavior", "set", "DisableDeleteNotify", fs, &v.to_string()])?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

pub fn pid_alive(pid: u32) -> bool {
    run("tasklist", &["/FI", &format!("PID eq {pid}"), "/NH"]).is_ok_and(|s| s.contains(&pid.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fsutil() {
        let t = "NTFS DisableDeleteNotify = 0  (Allows TRIM operations to be sent to the storage device)\n\
                 ReFS DisableDeleteNotify = 1  (Disallows TRIM operations)\n";
        assert_eq!(parse_delete_notify(t), (Some(0), Some(1)));
        assert_eq!(parse_delete_notify("DisableDeleteNotify = 0\n"), (Some(0), None));
    }

    #[test]
    fn parses_disk_state() {
        let st = parse_disk_state("False|True|False\r\nE\r\nF\r\n");
        assert!(st.is_some_and(|st| !st.offline && st.read_only && !st.system && st.letters == ['E', 'F']));
        assert!(parse_disk_state("True|False|True").is_some_and(|s| s.offline && s.system && s.letters.is_empty()));
        // No such disk, and no PowerShell at all (Wine).
        assert!(parse_disk_state("||False\r\n").is_none());
        assert!(parse_disk_state("").is_none());
    }

    #[test]
    fn disk_numbers() {
        assert_eq!(disk_number(Path::new(r"\\.\PhysicalDrive3")), Some(3));
        assert_eq!(disk_number(Path::new(r"C:\card.img")), None);
    }
}
