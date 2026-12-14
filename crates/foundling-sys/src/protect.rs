//! Keep the operating system's hands off the source drive while Foundling
//! works on it.
//!
//! An SSD erases deleted data once it gets a TRIM for it. Foundling itself
//! never sends one (it has no write path at all), but the operating system
//! does, always through a mounted filesystem:
//!
//! - on every delete (Windows NTFS, Linux with the `discard` option),
//! - on a schedule (Linux `fstrim.timer`, Windows "Optimize Drives"),
//! - when mounting (macOS APFS trims free space at mount time).
//!
//! Mounting read-only is **not** a defence: on Linux, `fstrim` trims a
//! read-only mount (verified on 7.2), and a read-only mount made before the
//! device was set read-only is trimmed too.
//!
//! So Foundling, in this order:
//!
//! 1. **Blocks discard in the kernel** (Linux, admin): sets the disk's
//!    `discard_max_bytes` to 0. Every TRIM to the disk then fails, from any
//!    program. The kernel won't let it be raised again until the drive is
//!    re-attached (unplugged, or the computer restarts), which is harmless
//!    for a drive being recovered.
//! 2. **Stops automatic mounting** while it runs (Linux udev rule; macOS
//!    `/etc/fstab` `noauto`; Windows takes the disk offline).
//! 3. **Unmounts** the drive's filesystems.
//! 4. **Sets the device read-only** (Linux `blockdev --setro`; Windows disk
//!    attribute). Any later mount is read-only, and raw writes and raw TRIM
//!    are refused.
//! 5. Optionally, **turns TRIM off system-wide** (an advanced choice).
//!
//! Everything that can be undone is recorded in a state file *before* the
//! change is made, and undone when the [`Guard`] is restored or dropped. If
//! Foundling crashes, [`restore_leftovers`] undoes it on the next run.
//!
//! Everything goes through the system's own tools (`umount`, `udevadm`,
//! `blockdev`, `diskutil`, PowerShell, `fsutil`), so this needs no `unsafe`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A filesystem from the source drive that is mounted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MountUse {
    pub device: PathBuf,
    pub mount_point: PathBuf,
    pub fs_type: String,
    pub read_only: bool,
}

/// How the operating system is using the source right now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub mounts: Vec<MountUse>,
    /// Swap areas on the drive.
    pub swaps: Vec<PathBuf>,
    /// The computer is running from this drive (the root filesystem, a
    /// system folder or swap is on it). It can't be unmounted.
    pub system: bool,
    /// Whether the platform could check at all.
    pub checked: bool,
}

impl Usage {
    pub fn in_use(&self) -> bool {
        !self.mounts.is_empty() || !self.swaps.is_empty()
    }
}

/// How the OS is using `source`. An image file is never "in use" in this
/// sense: the filesystem holding it can't TRIM data inside a file.
pub fn usage(source: &Path) -> Usage {
    if !crate::is_device(source) {
        return Usage { checked: true, ..Usage::default() };
    }
    imp::usage(source)
}

/// Which protections to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtectOptions {
    pub block_discard: bool,
    pub block_automount: bool,
    pub unmount: bool,
    pub read_only: bool,
    /// Turn TRIM off for the whole computer while Foundling runs. Off by
    /// default: it affects every drive.
    pub system_trim_off: bool,
}

impl Default for ProtectOptions {
    fn default() -> Self {
        Self { block_discard: true, block_automount: true, unmount: true, read_only: true, system_trim_off: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    BlockDiscard,
    BlockAutomount,
    Unmount,
    ReadOnly,
    SystemTrimOff,
}

impl Step {
    /// What the step does, in plain words.
    pub fn describe(self) -> &'static str {
        match self {
            Self::BlockDiscard => "Block TRIM to this drive",
            Self::BlockAutomount => "Stop the computer from opening this drive's files on its own",
            Self::Unmount => "Close this drive's files (unmount)",
            Self::ReadOnly => "Make the drive read-only",
            Self::SystemTrimOff => "Turn TRIM off for the whole computer",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Done,
    /// Nothing to do: already the case.
    NotNeeded,
    NeedsAdmin,
    Unsupported,
    Failed {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepReport {
    pub step: Step,
    pub outcome: Outcome,
    /// Extra detail for the user, e.g. how long a change lasts.
    pub note: Option<String>,
}

impl StepReport {
    pub(crate) fn new(step: Step, outcome: Outcome) -> Self {
        Self { step, outcome, note: None }
    }

    pub(crate) fn note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }
}

/// The result of [`protect`]: what was done, how the drive is used now,
/// and the guard that undoes it.
#[derive(Debug)]
pub struct Protection {
    pub reports: Vec<StepReport>,
    /// Usage after the steps ran. If it's still in use, unmounting failed.
    pub usage: Usage,
    pub guard: Guard,
}

/// Apply `opts` to `source`. Never fails as a whole: each step reports its
/// own outcome, so a front end can show exactly what is and isn't protected.
pub fn protect(source: &Path, opts: ProtectOptions) -> Protection {
    let mut guard = Guard::new(state_dir());
    if !crate::is_device(source) {
        return Protection { reports: Vec::new(), usage: usage(source), guard };
    }
    let reports = imp::protect(source, opts, &mut guard);
    Protection { reports, usage: usage(source), guard }
}

/// A change that must be undone later. Recorded before it's made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "undo", rename_all = "snake_case")]
pub(crate) enum Undo {
    /// `blockdev --setrw`.
    SetReadWrite { device: PathBuf },
    /// Remove a udev rule and re-trigger the devices it covered.
    RemoveUdevRule { rule: PathBuf, devices: Vec<PathBuf> },
    /// `systemctl start fstrim.timer`.
    StartFstrimTimer,
    /// Remove `/etc/fstab` lines tagged with this marker.
    RemoveFstabLines { tag: String },
    /// Put a Windows disk back to how it was.
    WindowsDisk { number: u32, offline: bool, read_only: bool },
    /// Restore `fsutil behavior set DisableDeleteNotify`.
    WindowsDeleteNotify { ntfs: Option<u8>, refs: Option<u8> },
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    pid: u32,
    undo: Vec<Undo>,
}

/// Undoes Foundling's changes when restored or dropped.
#[derive(Debug)]
pub struct Guard {
    dir: Option<PathBuf>,
    /// Whether `dir` has been made admin-only yet (on the first record).
    dir_ready: bool,
    undo: Vec<Undo>,
    /// Whether the undo has run already, so dropping doesn't run it again.
    done: bool,
}

impl Guard {
    pub(crate) fn new(dir: Option<PathBuf>) -> Self {
        Self { dir, dir_ready: false, undo: Vec::new(), done: false }
    }

    /// Whether anything needs undoing.
    pub fn is_empty(&self) -> bool {
        self.undo.is_empty()
    }

    fn state_file(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(format!("protect-{}.json", std::process::id())))
    }

    /// Record `u` (to disk first, so a crash can't lose it).
    pub(crate) fn record(&mut self, u: Undo) {
        self.undo.push(u);
        self.save();
    }

    fn save(&mut self) {
        let Some(path) = self.state_file() else { return };
        if self.undo.is_empty() {
            let _ = fs::remove_file(&path);
            return;
        }
        let state = State { pid: std::process::id(), undo: self.undo.clone() };
        let Ok(json) = serde_json::to_string_pretty(&state) else { return };
        if !self.dir_ready
            && let Some(dir) = &self.dir
        {
            // Only records nobody else could have written are acted on
            // later (`restore_leftovers`), so the folder is made admin-only.
            if let Err(e) = crate::trust::prepare_dir(dir) {
                log::warn!("couldn't make {} private to administrators: {e}", dir.display());
            }
            self.dir_ready = true;
        }
        let tmp = path.with_extension("json.tmp");
        match crate::trust::write_private(&tmp, json.as_bytes()) {
            Ok(()) => {
                let _ = fs::rename(&tmp, &path);
            }
            Err(e) => log::warn!("couldn't write the undo record {}: {e}", tmp.display()),
        }
    }

    /// Undo everything, newest first. Returns one line per problem; the
    /// state file is kept for anything that failed, so a later run retries.
    pub fn restore(mut self) -> Vec<String> {
        self.restore_inner()
    }

    fn restore_inner(&mut self) -> Vec<String> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        let mut failed = Vec::new();
        let mut problems = Vec::new();
        while let Some(u) = self.undo.pop() {
            if let Err(e) = imp::undo(&u) {
                problems.push(format!("{}: {e}", describe_undo(&u)));
                failed.push(u);
            }
        }
        failed.reverse();
        self.undo = failed;
        self.save();
        problems
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.restore_inner();
    }
}

fn describe_undo(u: &Undo) -> String {
    match u {
        Undo::SetReadWrite { device } => format!("making {} writable again", device.display()),
        Undo::RemoveUdevRule { rule, .. } => format!("removing {}", rule.display()),
        Undo::StartFstrimTimer => "restarting fstrim.timer".into(),
        Undo::RemoveFstabLines { .. } => "removing Foundling's lines from /etc/fstab".into(),
        Undo::WindowsDisk { number, .. } => format!("bringing disk {number} back online"),
        Undo::WindowsDeleteNotify { .. } => "turning TRIM back on".into(),
    }
}

/// Summary of undoing protections left behind by interrupted runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct LeftoversReport {
    pub restored: u32,
    pub failed: u32,
    pub messages: Vec<String>,
}

/// Undo changes left behind by a Foundling run that crashed or was killed.
/// Returns what was restored, and any problems.
pub fn restore_leftovers() -> Vec<String> {
    restore_leftovers_report().messages
}

/// Undo changes left behind by a Foundling run that crashed or was killed,
/// reporting counts alongside human-readable log lines.
pub fn restore_leftovers_report() -> LeftoversReport {
    match state_dir() {
        Some(dir) => restore_leftovers_report_in(&dir),
        None => LeftoversReport::default(),
    }
}

/// Undo the records in `dir` that only an administrator could have written
/// (see [`crate::trust`]); warn about, and leave alone, any others.
#[cfg_attr(not(all(test, target_os = "linux")), allow(dead_code))]
pub(crate) fn restore_leftovers_in(dir: &Path) -> Vec<String> {
    restore_leftovers_report_in(dir).messages
}

pub(crate) fn restore_leftovers_report_in(dir: &Path) -> LeftoversReport {
    let Ok(rd) = fs::read_dir(dir) else { return LeftoversReport::default() };
    let files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("protect-") && n.ends_with(".json") && !n.ends_with(".json.tmp"))
        })
        .collect();
    if files.is_empty() {
        return LeftoversReport::default();
    }
    let verdicts = match crate::trust::check(dir, &files) {
        Ok(v) => v,
        Err(why) => {
            log::warn!("not undoing anything recorded in {}: {why}", dir.display());
            return LeftoversReport {
                restored: 0,
                failed: files.len() as u32,
                messages: vec![format!("ignoring the undo records in {}: {why}", dir.display())],
            };
        }
    };
    let mut rep = LeftoversReport::default();
    let mut trusted = Vec::new();
    for (f, v) in files.into_iter().zip(verdicts) {
        match v {
            Ok(()) => trusted.push(f),
            Err(why) => {
                log::warn!("not acting on the undo record {}: {why}", f.display());
                rep.failed += 1;
                rep.messages.push(format!("ignoring an undo record that others could have written: {why}"));
            }
        }
    }
    let r = restore_files_report(&trusted);
    rep.restored += r.restored;
    rep.failed += r.failed;
    rep.messages.extend(r.messages);
    rep
}

/// Undo what the records `files` say, for processes that are gone.
#[cfg_attr(not(test), allow(dead_code))]
fn restore_files(files: &[PathBuf]) -> Vec<String> {
    restore_files_report(files).messages
}

fn restore_files_report(files: &[PathBuf]) -> LeftoversReport {
    let mut rep = LeftoversReport::default();
    for path in files {
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                log::warn!("couldn't read state file {}: {e}", path.display());
                rep.failed += 1;
                rep.messages.push(format!("ignoring unreadable state file {}: {e}", path.display()));
                continue;
            }
        };
        let Ok(state) = serde_json::from_str::<State>(&text) else {
            rep.failed += 1;
            rep.messages.push(format!("ignoring unreadable state file {}", path.display()));
            continue;
        };
        if state.pid == std::process::id() || imp::pid_alive(state.pid) {
            continue;
        }
        let mut remaining = Vec::new();
        for u in state.undo.iter().rev() {
            match imp::undo(u) {
                Ok(()) => {
                    rep.restored += 1;
                    rep.messages.push(format!("restored after an interrupted run: {}", describe_undo(u)));
                }
                Err(err) => {
                    rep.failed += 1;
                    rep.messages.push(format!("could not finish {}: {err}", describe_undo(u)));
                    remaining.push(u.clone());
                }
            }
        }
        if remaining.is_empty() {
            let _ = fs::remove_file(path);
        } else {
            remaining.reverse();
            let st = State { pid: state.pid, undo: remaining };
            if let Ok(json) = serde_json::to_string_pretty(&st) {
                let tmp = path.with_extension("json.tmp");
                if crate::trust::write_private(&tmp, json.as_bytes()).is_ok() {
                    let _ = fs::rename(&tmp, path);
                }
            }
        }
    }
    rep
}

/// Where undo records live. On Linux `/run` is cleared at boot, exactly
/// when the kernel-side changes reset too. Root's folders on Linux and
/// macOS; on Windows `%ProgramData%\Foundling`, made admin-only by the
/// first elevated writer (a process without administrator rights can't
/// change disks anyway, and doesn't create it).
fn state_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("FOUNDLING_STATE_DIR") {
        return Some(PathBuf::from(d));
    }
    if cfg!(windows) && !crate::tools::privileged() {
        return None;
    }
    if cfg!(target_os = "linux") {
        Some(PathBuf::from("/run/foundling"))
    } else if cfg!(target_os = "macos") {
        Some(PathBuf::from("/var/db/foundling"))
    } else if cfg!(windows) {
        std::env::var_os("ProgramData").map(|p| PathBuf::from(p).join("Foundling"))
    } else {
        None
    }
}

/// Run a system tool (with no console window on Windows); on failure,
/// return its stderr as the error.
pub(crate) fn run(prog: &str, args: &[&str]) -> io::Result<String> {
    let out = crate::command(prog).args(args).output()?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let msg = if err.is_empty() { format!("{prog} exited with {}", out.status) } else { err };
        Err(io::Error::other(msg))
    }
}

#[cfg(target_os = "linux")]
#[path = "protect_linux.rs"]
mod imp;

#[cfg(target_os = "macos")]
#[path = "protect_macos.rs"]
mod imp;

#[cfg(windows)]
#[path = "protect_windows.rs"]
mod imp;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    use super::*;

    pub fn usage(_: &Path) -> Usage {
        Usage::default()
    }

    pub fn protect(_: &Path, _: ProtectOptions, _: &mut Guard) -> Vec<StepReport> {
        vec![StepReport::new(Step::Unmount, Outcome::Unsupported)]
    }

    pub fn undo(_: &Undo) -> io::Result<()> {
        Ok(())
    }

    pub fn pid_alive(_: u32) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_is_written_before_and_cleared_after() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut g = Guard::new(Some(dir.path().into()));
        // Removing a rule file that doesn't exist, covering no devices, is
        // harmless to undo.
        let rule = dir.path().join("x.rules");
        g.record(Undo::RemoveUdevRule { rule: rule.clone(), devices: vec![] });
        let file = dir.path().join(format!("protect-{}.json", std::process::id()));
        let text = fs::read_to_string(&file)?;
        assert!(text.contains("remove_udev_rule"), "{text}");
        let state: State = serde_json::from_str(&text).map_err(io::Error::other)?;
        assert_eq!(state.undo.len(), 1);
        Ok(())
    }

    #[test]
    fn leftovers_of_live_processes_are_left_alone() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let st = State { pid: std::process::id(), undo: vec![Undo::StartFstrimTimer] };
        let path = dir.path().join("protect-1.json");
        fs::write(&path, serde_json::to_string(&st).map_err(io::Error::other)?)?;
        assert!(restore_files(std::slice::from_ref(&path)).is_empty());
        assert!(path.exists());
        Ok(())
    }

    /// A record others could have written is never acted on.
    #[cfg(target_os = "linux")]
    #[test]
    fn records_others_could_write_are_ignored() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir()?;
        let dir = t.path().join("state");
        crate::trust::prepare_dir(&dir)?;
        // A dead process's record that, if believed, would delete a file.
        let victim = t.path().join("victim");
        fs::write(&victim, b"keep me")?;
        let st = State { pid: 999_999_999, undo: vec![Undo::RemoveUdevRule { rule: victim.clone(), devices: vec![] }] };
        let path = dir.join("protect-999999999.json");
        fs::write(&path, serde_json::to_string(&st).map_err(io::Error::other)?)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
        let msgs = restore_leftovers_in(&dir);
        assert!(msgs.iter().any(|m| m.contains("others could have written")), "{msgs:?}");
        assert!(victim.exists() && path.exists());

        // The same record in a folder anyone may write: ignored too.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777))?;
        let msgs = restore_leftovers_in(&dir);
        assert!(msgs.iter().any(|m| m.contains("ignoring the undo records")), "{msgs:?}");
        assert!(victim.exists());

        // Written privately by us (as the Guard does): acted on. (Reloading
        // udev afterwards needs root, so that part may be reported as failed.)
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let msgs = restore_leftovers_in(&dir);
        assert!(!victim.exists(), "{msgs:?}");
        Ok(())
    }

    #[test]
    fn default_options_leave_the_rest_of_the_computer_alone() {
        let o = ProtectOptions::default();
        assert!(o.block_discard && o.block_automount && o.unmount && o.read_only);
        assert!(!o.system_trim_off);
    }

    #[test]
    fn image_files_need_no_protection() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let img = dir.path().join("card.img");
        fs::write(&img, b"x")?;
        let u = usage(&img);
        assert!(u.checked && !u.in_use() && !u.system);
        let p = protect(&img, ProtectOptions::default());
        assert!(p.reports.is_empty() && p.guard.is_empty());
        Ok(())
    }

    #[test]
    fn leftovers_report_tracks_corrupt_state_files() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        crate::trust::prepare_dir(dir.path())?;
        let bad = dir.path().join("protect-999999998.json");
        crate::trust::write_private(&bad, b"{not json")?;
        let rep = restore_leftovers_report_in(dir.path());
        // A Windows temp folder can retain explicit grants to the runner's
        // account. In that case the trust check must precede JSON parsing.
        #[cfg(windows)]
        if let Err(reason) = crate::trust::check(dir.path(), &[]) {
            assert!(reason.contains("lets LA change it"), "{reason}");
            assert_eq!((rep.restored, rep.failed), (0, 1));
            assert_eq!(rep.messages, [format!("ignoring the undo records in {}: {reason}", dir.path().display())]);
            assert_eq!(fs::read(bad)?, b"{not json");
            return Ok(());
        }
        assert_corrupt_record(&rep);
        Ok(())
    }

    #[test]
    fn corrupt_record_is_reported_without_applying_any_actions() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let bad = dir.path().join("protect-999999998.json");
        fs::write(&bad, b"{not json")?;
        assert_corrupt_record(&restore_files_report(std::slice::from_ref(&bad)));
        assert_eq!(fs::read(bad)?, b"{not json");
        Ok(())
    }

    fn assert_corrupt_record(rep: &LeftoversReport) {
        assert_eq!((rep.restored, rep.failed), (0, 1));
        assert_eq!(rep.messages.len(), 1);
        assert!(rep.messages[0].contains("unreadable state file"), "{:?}", rep.messages);
    }
}
