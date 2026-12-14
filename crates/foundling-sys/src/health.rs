//! A drive's own health report (S.M.A.R.T.), read through `smartctl` from
//! smartmontools, which knows the quirks of thousands of drives and USB
//! bridges on Linux, macOS and Windows. Asking the drive needs
//! administrator rights; without them, or without smartctl, or for the
//! many memory cards and USB sticks that have no health report, the answer
//! is simply "unknown".
//!
//! Only the attributes that predict data loss are used: sectors the drive
//! couldn't read (pending, uncorrectable), sectors it had to replace
//! (reallocated), its own overall verdict, and for NVMe the critical
//! warning flags, media errors, spare capacity and wear.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// What the drive said about itself. `None` means it didn't say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SmartReport {
    /// The drive's own overall verdict.
    pub passed: Option<bool>,
    /// Sectors replaced with spares (ATA 5).
    pub reallocated: Option<u64>,
    /// Sectors that couldn't be read and wait to be replaced (ATA 197).
    pub pending: Option<u64>,
    /// Sectors found unreadable by the drive's own scan (ATA 198).
    pub uncorrectable: Option<u64>,
    /// Errors the drive reported to the computer (ATA 187).
    pub reported_uncorrect: Option<u64>,
    /// Cable or connection errors (ATA 199): not the drive's fault.
    pub crc_errors: Option<u64>,
    /// NVMe critical warning bits.
    pub nvme_critical_warning: Option<u64>,
    /// NVMe media and data integrity errors.
    pub nvme_media_errors: Option<u64>,
    /// NVMe: spare capacity is below its threshold.
    pub nvme_spare_low: bool,
    /// Wear, in percent of the rated life (NVMe, some SATA SSDs).
    pub percentage_used: Option<u64>,
    pub power_on_hours: Option<u64>,
}

/// How worried to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verdict {
    Good,
    Worn,
    Failing,
}

/// Why the health couldn't be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unavailable {
    /// smartctl isn't installed.
    NoTool,
    /// Needs administrator rights.
    NeedsAdmin,
    /// The drive (or its USB adapter, or card reader) has no health report.
    NotSupported,
}

/// What the drive's report shows. The session words it for the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Issue {
    /// Its own overall check failed.
    CheckFailed,
    /// Small areas that couldn't be read and wait to be replaced.
    Pending(u64),
    /// Small areas its own scan found unreadable.
    Uncorrectable(u64),
    /// NVMe media and data integrity errors.
    MediaErrors(u64),
    /// NVMe: reliability degraded.
    Degraded,
    /// NVMe: switched itself to read-only.
    ReadOnly,
    /// NVMe: too hot.
    TooHot,
    /// Errors it reported to the computer and couldn't correct.
    ReportedUncorrect(u64),
    /// Small areas replaced with spares.
    Reallocated(u64),
    /// NVMe: almost out of spare space.
    SpareLow,
    /// Percent of its rated life used (90 or more).
    LifeUsed(u64),
    /// Errors on the connection (cable or port, not the drive).
    CableErrors(u64),
}

/// One finding, with how serious it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub verdict: Verdict,
    pub issue: Issue,
}

impl SmartReport {
    /// Everything worth telling, worst first.
    pub fn findings(&self) -> Vec<Finding> {
        let mut out = Vec::new();
        let mut add = |verdict, issue| out.push(Finding { verdict, issue });
        let n = |v: Option<u64>| v.filter(|&v| v > 0);
        if self.passed == Some(false) {
            add(Verdict::Failing, Issue::CheckFailed);
        }
        if let Some(p) = n(self.pending) {
            add(Verdict::Failing, Issue::Pending(p));
        }
        if let Some(u) = n(self.uncorrectable) {
            add(Verdict::Failing, Issue::Uncorrectable(u));
        }
        if let Some(m) = n(self.nvme_media_errors) {
            add(Verdict::Failing, Issue::MediaErrors(m));
        }
        if let Some(w) = n(self.nvme_critical_warning) {
            if w & 0b0000_0100 != 0 {
                add(Verdict::Failing, Issue::Degraded);
            }
            if w & 0b0000_1000 != 0 {
                add(Verdict::Failing, Issue::ReadOnly);
            }
            if w & 0b0000_0010 != 0 {
                add(Verdict::Worn, Issue::TooHot);
            }
        }
        if let Some(r) = n(self.reported_uncorrect) {
            add(Verdict::Worn, Issue::ReportedUncorrect(r));
        }
        if let Some(r) = n(self.reallocated) {
            add(Verdict::Worn, Issue::Reallocated(r));
        }
        if self.nvme_spare_low {
            add(Verdict::Worn, Issue::SpareLow);
        }
        if let Some(p) = self.percentage_used.filter(|&p| p >= 90) {
            add(Verdict::Worn, Issue::LifeUsed(p));
        }
        if let Some(c) = n(self.crc_errors) {
            add(Verdict::Good, Issue::CableErrors(c));
        }
        out.sort_by_key(|f| std::cmp::Reverse(f.verdict));
        out
    }

    pub fn verdict(&self) -> Verdict {
        self.findings().first().map_or(Verdict::Good, |f| f.verdict)
    }
}

/// Where smartctl usually lives: the system's folders, then where
/// packages put it (Homebrew, MacPorts, the Windows installer). `PATH` is
/// looked at last, and only when not running as administrator: it's the
/// person's own, and the helper must not run as root whatever it names.
/// Run as root, a copy counts only if the file, its resolved target, and
/// every folder above it belong to root and cannot be written by others.
fn smartctl() -> Option<PathBuf> {
    let privileged = crate::tools::privileged();
    let mut places: Vec<PathBuf> = [
        "/usr/sbin",
        "/usr/bin",
        "/sbin",
        "/usr/local/sbin",
        "/usr/local/bin",
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/opt/local/sbin",
    ]
    .map(PathBuf::from)
    .into();
    if cfg!(windows) {
        places = vec![PathBuf::from(r"C:\Program Files\smartmontools\bin")];
    }
    if !privileged && let Some(p) = std::env::var_os("PATH") {
        places.extend(std::env::split_paths(&p));
    }
    let exe = if cfg!(windows) { "smartctl.exe" } else { "smartctl" };
    places
        .into_iter()
        .map(|d| d.join(exe))
        .find(|p| p.is_file() && (!privileged || crate::trust::root_only_executable(p)))
}

/// Ask the drive at `device` for its health report.
pub fn read(device: &Path) -> Result<SmartReport, Unavailable> {
    let name = smartctl_name(device);
    if name.starts_with('-') {
        return Err(Unavailable::NotSupported);
    }
    let Some(tool) = smartctl() else {
        log::info!("smartctl not found in PATH or the usual places");
        return Err(Unavailable::NoTool);
    };
    // With no `-d`, smartctl guesses the type itself and sees through USB
    // adapters it knows; `-n standby` doesn't spin up a sleeping disk just to ask.
    const ARGS: [&str; 5] = ["--json=c", "-H", "-A", "-n", "standby"];
    let line = format!("{} {} {name}", tool.display(), ARGS.join(" "));
    let out = crate::command(&tool.to_string_lossy()).args(ARGS).arg(&name).output().map_err(|e| {
        log::warn!("`{line}` couldn't run: {e} (kind {:?}, os error {:?})", e.kind(), e.raw_os_error());
        Unavailable::NoTool
    })?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let r = parse(&stdout);
    // smartctl's exit status is a bit mask (bit 0 bad arguments, 1 can't
    // open, 2 command failed, 3 failing, 4 prefail, 5 past prefail, 6 error
    // log, 7 self-test log).
    log::info!(
        "`{line}` exited with {}: {r:?}; its messages: {:?}; stderr: {:?}",
        out.status,
        messages(&stdout),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    r
}

/// What smartctl said in words, from its JSON (for the log).
fn messages(json: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(json) else {
        return vec![format!("(not JSON: {:?})", json.chars().take(200).collect::<String>())];
    };
    v["smartctl"]["messages"]
        .as_array()
        .map(|m| m.iter().filter_map(|m| m["string"].as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// The name smartctl knows a drive by: macOS `/dev/rdisk4` is `/dev/disk4`,
/// Windows `\\.\PhysicalDrive2` is `/dev/pd2`.
pub fn smartctl_name(device: &Path) -> String {
    let s = device.to_string_lossy();
    if let Some(n) = s.strip_prefix("/dev/rdisk") {
        return format!("/dev/disk{n}");
    }
    let lower = s.to_ascii_lowercase();
    if let Some(n) = lower.strip_prefix(r"\\.\physicaldrive")
        && n.chars().all(|c| c.is_ascii_digit())
        && !n.is_empty()
    {
        return format!("/dev/pd{n}");
    }
    s.into_owned()
}

/// Parse `smartctl --json` output.
pub fn parse(json: &str) -> Result<SmartReport, Unavailable> {
    let v: Value = serde_json::from_str(json).map_err(|_| Unavailable::NotSupported)?;
    let messages: Vec<String> = v["smartctl"]["messages"]
        .as_array()
        .map(|m| m.iter().filter_map(|m| m["string"].as_str().map(str::to_ascii_lowercase)).collect())
        .unwrap_or_default();
    if messages.iter().any(|m| m.contains("permission denied") || m.contains("operation not permitted")) {
        return Err(Unavailable::NeedsAdmin);
    }
    let mut r = SmartReport { passed: v["smart_status"]["passed"].as_bool(), ..SmartReport::default() };
    if let Some(table) = v["ata_smart_attributes"]["table"].as_array() {
        for a in table {
            let raw = a["raw"]["value"].as_u64();
            match a["id"].as_u64() {
                Some(5) => r.reallocated = raw,
                Some(187) => r.reported_uncorrect = raw,
                Some(197) => r.pending = raw,
                Some(198) => r.uncorrectable = raw,
                Some(199) => r.crc_errors = raw,
                Some(9) => r.power_on_hours = raw,
                // Wear on many SATA SSDs: normalised value counts down from 100.
                Some(177 | 231 | 233) if r.percentage_used.is_none() => {
                    r.percentage_used = a["value"].as_u64().filter(|&x| x <= 100).map(|x| 100 - x);
                }
                _ => {}
            }
        }
    }
    let nvme = &v["nvme_smart_health_information_log"];
    if nvme.is_object() {
        r.nvme_critical_warning = nvme["critical_warning"].as_u64();
        r.nvme_media_errors = nvme["media_errors"].as_u64();
        r.percentage_used = nvme["percentage_used"].as_u64();
        r.power_on_hours = nvme["power_on_hours"].as_u64();
        if let (Some(s), Some(t)) = (nvme["available_spare"].as_u64(), nvme["available_spare_threshold"].as_u64()) {
            r.nvme_spare_low = s <= t;
        }
    }
    if r == SmartReport::default() {
        return Err(Unavailable::NotSupported);
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn ata(passed: bool, attrs: &[(u64, u64)]) -> String {
        let table: Vec<String> =
            attrs.iter().map(|(id, raw)| format!(r#"{{"id":{id},"value":100,"raw":{{"value":{raw}}}}}"#)).collect();
        format!(
            r#"{{"smartctl":{{"exit_status":0}},"smart_status":{{"passed":{passed}}},
                "ata_smart_attributes":{{"table":[{}]}}}}"#,
            table.join(",")
        )
    }

    #[test]
    fn healthy_disk() {
        let r = parse(&ata(true, &[(5, 0), (9, 12000), (197, 0), (198, 0)])).unwrap();
        assert_eq!(r.verdict(), Verdict::Good);
        assert!(r.findings().is_empty());
        assert_eq!(r.power_on_hours, Some(12000));
    }

    #[test]
    fn pending_sectors_mean_failing() {
        let r = parse(&ata(true, &[(5, 8), (197, 12)])).unwrap();
        assert_eq!(r.verdict(), Verdict::Failing);
        let f = r.findings();
        assert_eq!(f[0].issue, Issue::Pending(12));
        assert_eq!(f[1].issue, Issue::Reallocated(8));
    }

    #[test]
    fn reallocated_only_means_worn() {
        assert_eq!(parse(&ata(true, &[(5, 1)])).unwrap().verdict(), Verdict::Worn);
    }

    #[test]
    fn failed_overall_verdict() {
        let r = parse(&ata(false, &[])).unwrap();
        assert_eq!(r.verdict(), Verdict::Failing);
        assert_eq!(r.findings()[0].issue, Issue::CheckFailed);
    }

    #[test]
    fn cable_errors_alone_are_not_the_drive() {
        let r = parse(&ata(true, &[(199, 40)])).unwrap();
        assert_eq!(r.verdict(), Verdict::Good);
        assert_eq!(r.findings()[0].issue, Issue::CableErrors(40));
    }

    #[test]
    fn nvme() {
        let j = r#"{"smart_status":{"passed":true},"nvme_smart_health_information_log":{
            "critical_warning":0,"available_spare":100,"available_spare_threshold":10,
            "percentage_used":3,"media_errors":0,"power_on_hours":5000}}"#;
        assert_eq!(parse(j).unwrap().verdict(), Verdict::Good);
        let worn = j.replace(r#""percentage_used":3"#, r#""percentage_used":97"#);
        assert_eq!(parse(&worn).unwrap().verdict(), Verdict::Worn);
        let ro = j.replace(r#""critical_warning":0"#, r#""critical_warning":8"#);
        let r = parse(&ro).unwrap();
        assert_eq!(r.verdict(), Verdict::Failing);
        assert_eq!(r.findings()[0].issue, Issue::ReadOnly);
        let spare = j.replace(r#""available_spare":100"#, r#""available_spare":5"#);
        assert_eq!(parse(&spare).unwrap().verdict(), Verdict::Worn);
    }

    #[test]
    fn unavailable() {
        let denied = r#"{"smartctl":{"messages":[{"string":"Smartctl open device: /dev/sda failed: Permission denied",
            "severity":"error"}],"exit_status":2}}"#;
        assert_eq!(parse(denied), Err(Unavailable::NeedsAdmin));
        let usb = r#"{"smartctl":{"messages":[{"string":"/dev/sdb: Unknown USB bridge [0x0bda:0x9210]",
            "severity":"error"}],"exit_status":1}}"#;
        assert_eq!(parse(usb), Err(Unavailable::NotSupported));
        assert_eq!(parse("not json"), Err(Unavailable::NotSupported));
    }

    #[test]
    fn names_smartctl_understands() {
        assert_eq!(smartctl_name(Path::new("/dev/rdisk4")), "/dev/disk4");
        assert_eq!(smartctl_name(Path::new(r"\\.\PhysicalDrive2")), "/dev/pd2");
        assert_eq!(smartctl_name(Path::new("/dev/sdb")), "/dev/sdb");
    }

    #[test]
    fn this_computer_does_not_panic() {
        // Whatever is (or isn't) installed here, asking must not panic.
        let _ = read(Path::new("/dev/does-not-exist"));
        assert_eq!(read(Path::new("-V")), Err(Unavailable::NotSupported));
    }
}
