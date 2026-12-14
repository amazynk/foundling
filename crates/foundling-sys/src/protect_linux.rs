//! Linux: sysfs for the kernel discard limit, a udev rule against automount,
//! `umount`/`udisksctl`, `blockdev --setro`, and `systemctl` for fstrim.timer.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{Guard, MountUse, Outcome, ProtectOptions, Step, StepReport, Undo, Usage, run};
use crate::linux::{disks_of, kernel_name, overlapping, proc_mounts, proc_swaps};

const SYS: &str = "/sys";
const UDEV_RULES: &str = "/run/udev/rules.d";

/// Mount points that mean "the computer is running from this drive".
const SYSTEM_MOUNTS: &[&str] = &["/", "/usr", "/var", "/home", "/boot", "/boot/efi", "/efi", "/opt", "/nix", "/srv"];

pub fn usage(source: &Path) -> Usage {
    let Some(name) = kernel_name(source) else { return Usage::default() };
    let names = overlapping(Path::new(SYS), &name);
    let ours = |dev: &Path| dev.file_name().is_some_and(|n| names.contains(&*n.to_string_lossy()));
    let mounts: Vec<MountUse> = proc_mounts()
        .into_iter()
        .filter(|m| ours(&m.device))
        .map(|m| MountUse { device: m.device, mount_point: m.mount_point, fs_type: m.fs_type, read_only: m.read_only })
        .collect();
    let swaps: Vec<PathBuf> = proc_swaps().into_iter().filter(|s| ours(s)).collect();
    let system =
        !swaps.is_empty() || mounts.iter().any(|m| SYSTEM_MOUNTS.iter().any(|s| m.mount_point == Path::new(s)));
    Usage { mounts, swaps, system, checked: true }
}

pub(crate) fn is_root() -> bool {
    // The effective UID is the second field of `Uid:`.
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("Uid:")).map(|l| l.split_whitespace().nth(2) == Some("0")))
        .unwrap_or(false)
}

pub fn protect(source: &Path, opts: ProtectOptions, guard: &mut Guard) -> Vec<StepReport> {
    let root = is_root();
    let disks = disks_of(source);
    let mut out = Vec::new();

    // 1. Discard first: unmounting can itself flush pending discards
    //    (ext4 and others with the `discard` option).
    if opts.block_discard {
        out.push(if root { block_discard(&disks) } else { StepReport::new(Step::BlockDiscard, Outcome::NeedsAdmin) });
    }
    // 2. Automount off before unmounting, so nothing mounts it straight back.
    if opts.block_automount {
        out.push(if root {
            block_automount(&disks, guard)
        } else {
            StepReport::new(Step::BlockAutomount, Outcome::NeedsAdmin)
        });
    }
    if opts.unmount {
        out.push(unmount(source, root));
    }
    if opts.read_only {
        out.push(if root { read_only(source, guard) } else { StepReport::new(Step::ReadOnly, Outcome::NeedsAdmin) });
    }
    if opts.system_trim_off {
        out.push(if root {
            fstrim_timer_off(guard)
        } else {
            StepReport::new(Step::SystemTrimOff, Outcome::NeedsAdmin)
        });
    }
    out
}

fn block_discard(disks: &BTreeSet<String>) -> StepReport {
    let step = Step::BlockDiscard;
    if disks.is_empty() {
        return StepReport::new(step, Outcome::Failed { reason: "couldn't find the physical disk".into() });
    }
    let mut changed = false;
    for d in disks {
        let q = Path::new(SYS).join("block").join(d).join("queue");
        let cur: u64 =
            fs::read_to_string(q.join("discard_max_bytes")).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        if cur == 0 {
            continue; // doesn't support TRIM, or already blocked
        }
        if let Err(e) = fs::write(q.join("discard_max_bytes"), "0") {
            return StepReport::new(step, Outcome::Failed { reason: format!("{d}: {e}") });
        }
        changed = true;
    }
    if changed {
        StepReport::new(step, Outcome::Done).note(
            "TRIM stays blocked until the drive is unplugged or the computer restarts (the kernel can't switch it \
             back on sooner). That's harmless for a drive being recovered.",
        )
    } else {
        StepReport::new(step, Outcome::NotNeeded).note("This drive doesn't accept TRIM, or it's already blocked.")
    }
}

/// udev properties of a device, from `udevadm info`.
fn udev_props(dev: &Path) -> Vec<(String, String)> {
    let Some(d) = dev.to_str() else { return Vec::new() };
    run("udevadm", &["info", "--query=property", "--name", d])
        .map(|s| s.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect())
        .unwrap_or_default()
}

/// A udev rule that tells udisks (and so every desktop) to leave the disk
/// and its partitions alone. Matching by serial survives a replug under a
/// different name; the kernel name is the fallback.
pub(crate) fn udev_rule(disk: &str, serial: Option<&str>) -> String {
    let safe = |s: &str| {
        !s.is_empty() && s.chars().all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '\\' | '*' | '?' | '[' | '|'))
    };
    let set = r#"ENV{UDISKS_IGNORE}="1", ENV{UDISKS_AUTO}="0""#;
    let by_name = if disk.ends_with(|c: char| c.is_ascii_digit()) {
        format!("{disk}|{disk}p[0-9]*")
    } else {
        format!("{disk}|{disk}[0-9]*")
    };
    let mut r = format!("# Written by Foundling while it recovers from /dev/{disk}. Removed when it's done.\n");
    if let Some(s) = serial.filter(|s| safe(s)) {
        r += &format!("SUBSYSTEM==\"block\", ENV{{ID_SERIAL}}==\"{s}\", {set}\n");
    }
    r += &format!("SUBSYSTEM==\"block\", KERNEL==\"{by_name}\", {set}\n");
    r
}

fn block_automount(disks: &BTreeSet<String>, guard: &mut Guard) -> StepReport {
    let step = Step::BlockAutomount;
    let mut text = String::new();
    let mut devices = Vec::new();
    for d in disks {
        let dev = PathBuf::from("/dev").join(d);
        let serial = udev_props(&dev).into_iter().find(|(k, _)| k == "ID_SERIAL").map(|(_, v)| v);
        text += &udev_rule(d, serial.as_deref());
        devices.push(dev.clone());
        if let Ok(rd) = fs::read_dir(Path::new(SYS).join("block").join(d)) {
            for e in rd.flatten() {
                if e.path().join("partition").exists() {
                    devices.push(PathBuf::from("/dev").join(e.file_name()));
                }
            }
        }
    }
    if devices.is_empty() {
        return StepReport::new(step, Outcome::Failed { reason: "couldn't find the physical disk".into() });
    }
    let rule = Path::new(UDEV_RULES).join(format!("99-foundling-protect-{}.rules", std::process::id()));
    guard.record(Undo::RemoveUdevRule { rule: rule.clone(), devices: devices.clone() });
    let res = fs::create_dir_all(UDEV_RULES).and_then(|()| fs::write(&rule, text)).and_then(|()| retrigger(&devices));
    match res {
        Ok(()) => StepReport::new(step, Outcome::Done),
        Err(e) => StepReport::new(step, Outcome::Failed { reason: e.to_string() }),
    }
}

/// Reload udev rules and re-run them for `devices`. A synthetic "change"
/// event only re-evaluates rules; nothing is written to the device.
fn retrigger(devices: &[PathBuf]) -> io::Result<()> {
    run("udevadm", &["control", "--reload"])?;
    if devices.is_empty() {
        return Ok(());
    }
    let mut args: Vec<&str> = vec!["trigger", "--action=change", "--settle"];
    args.extend(devices.iter().filter_map(|d| d.to_str()));
    run("udevadm", &args).map(drop)
}

fn unmount(source: &Path, root: bool) -> StepReport {
    let step = Step::Unmount;
    let u = usage(source);
    if !u.in_use() {
        return StepReport::new(step, Outcome::NotNeeded);
    }
    if u.system {
        return StepReport::new(
            step,
            Outcome::Failed { reason: "the computer is running from this drive, so it can't be unmounted".into() },
        );
    }
    if !u.swaps.is_empty() {
        let s: Vec<String> = u.swaps.iter().map(|p| p.display().to_string()).collect();
        return StepReport::new(step, Outcome::Failed { reason: format!("swap is active on {}", s.join(", ")) });
    }
    // Deepest mount points first, so nested mounts come off before their parents.
    let mut mounts = u.mounts;
    mounts.sort_by_key(|m| std::cmp::Reverse(m.mount_point.components().count()));
    let mut errors = Vec::new();
    for m in &mounts {
        let res = if root {
            m.mount_point.to_str().map_or(Err(io::Error::other("bad path")), |p| run("umount", &[p]).map(drop))
        } else {
            m.device.to_str().map_or(Err(io::Error::other("bad path")), |d| {
                run("udisksctl", &["unmount", "--no-user-interaction", "-b", d]).map(drop)
            })
        };
        if let Err(e) = res {
            errors.push(format!("{}: {e}", m.mount_point.display()));
        }
    }
    if errors.is_empty() {
        StepReport::new(step, Outcome::Done)
    } else if !root {
        StepReport::new(step, Outcome::NeedsAdmin).note(errors.join("; "))
    } else {
        StepReport::new(step, Outcome::Failed { reason: errors.join("; ") })
            .note("Close any program or terminal using the drive, then try again.")
    }
}

fn read_only(source: &Path, guard: &mut Guard) -> StepReport {
    let step = Step::ReadOnly;
    let Some(dev) = source.to_str() else {
        return StepReport::new(step, Outcome::Failed { reason: "bad path".into() });
    };
    match run("blockdev", &["--getro", dev]).map(|s| s.trim() == "1") {
        Ok(true) => return StepReport::new(step, Outcome::NotNeeded),
        Ok(false) => {}
        Err(e) => return StepReport::new(step, Outcome::Failed { reason: e.to_string() }),
    }
    guard.record(Undo::SetReadWrite { device: source.to_path_buf() });
    match run("blockdev", &["--setro", dev]) {
        Ok(_) => StepReport::new(step, Outcome::Done),
        Err(e) => StepReport::new(step, Outcome::Failed { reason: e.to_string() }),
    }
}

fn fstrim_timer_off(guard: &mut Guard) -> StepReport {
    let step = Step::SystemTrimOff;
    let active = run("systemctl", &["is-active", "--quiet", "fstrim.timer"]).is_ok();
    if !active {
        return StepReport::new(step, Outcome::NotNeeded).note("Scheduled TRIM (fstrim.timer) isn't running.");
    }
    guard.record(Undo::StartFstrimTimer);
    match run("systemctl", &["stop", "fstrim.timer"]) {
        Ok(_) => StepReport::new(step, Outcome::Done).note(
            "Scheduled TRIM is paused until Foundling finishes. Drives mounted with the `discard` option still TRIM \
             on delete.",
        ),
        Err(e) => StepReport::new(step, Outcome::Failed { reason: e.to_string() }),
    }
}

pub fn undo(u: &Undo) -> io::Result<()> {
    match u {
        Undo::SetReadWrite { device } => {
            let d = device.to_str().ok_or_else(|| io::Error::other("bad path"))?;
            if !device.exists() {
                return Ok(()); // unplugged: the flag went with it
            }
            run("blockdev", &["--setrw", d]).map(drop)
        }
        Undo::RemoveUdevRule { rule, devices } => {
            match fs::remove_file(rule) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            }
            let present: Vec<PathBuf> = devices.iter().filter(|d| d.exists()).cloned().collect();
            retrigger(&present)
        }
        Undo::StartFstrimTimer => run("systemctl", &["start", "fstrim.timer"]).map(drop),
        Undo::RemoveFstabLines { .. } | Undo::WindowsDisk { .. } | Undo::WindowsDeleteNotify { .. } => Ok(()),
    }
}

pub fn pid_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udev_rule_matches_serial_and_names() {
        let r = udev_rule("sdb", Some("Generic_STORAGE_DEVICE_000000001206-0:0"));
        assert!(r.contains(r#"ENV{ID_SERIAL}=="Generic_STORAGE_DEVICE_000000001206-0:0""#), "{r}");
        assert!(r.contains(r#"KERNEL=="sdb|sdb[0-9]*""#), "{r}");
        assert!(r.contains(r#"ENV{UDISKS_IGNORE}="1""#));
        let r = udev_rule("mmcblk0", Some("bad\"serial"));
        assert!(!r.contains("ID_SERIAL"), "unsafe serials are not interpolated: {r}");
        assert!(r.contains(r#"KERNEL=="mmcblk0|mmcblk0p[0-9]*""#), "{r}");
    }
}
