//! Standalone `foundling health` and `foundling info` commands: inspect drive
//! health (S.M.A.R.T.), device properties, containers, partition tables, and
//! filesystems without scanning or carving files.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use foundling_block::{FileSource, MappedImage, SectorMap, SharedSource};
use foundling_engine::{DiscoverOptions, LockedVolume, Table, VolumeCandidate, discover};
use foundling_sys::health::{self, Issue, SmartReport, Unavailable, Verdict};
use serde::Serialize;

use crate::{found_by, human, nas};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Good,
    Worn,
    Failing,
    NoTool,
    NeedsAdmin,
    NotSupported,
}

#[derive(Debug, Clone, Serialize)]
pub struct HealthJson {
    pub device: String,
    pub status: HealthStatus,
    pub passed: Option<bool>,
    pub power_on_hours: Option<u64>,
    pub reallocated: Option<u64>,
    pub pending: Option<u64>,
    pub uncorrectable: Option<u64>,
    pub reported_uncorrect: Option<u64>,
    pub crc_errors: Option<u64>,
    pub nvme_critical_warning: Option<u64>,
    pub nvme_media_errors: Option<u64>,
    pub nvme_spare_low: bool,
    pub percentage_used: Option<u64>,
    pub findings: Vec<String>,
}

fn describe_issue(issue: Issue) -> String {
    match issue {
        Issue::CheckFailed => "drive self-assessment failed (drive reports failing health)".into(),
        Issue::Pending(n) => format!("{n} pending unreadable sector(s) waiting for spare reallocation"),
        Issue::Uncorrectable(n) => format!("{n} uncorrectable sector error(s)"),
        Issue::MediaErrors(n) => format!("{n} NVMe media/data integrity error(s)"),
        Issue::Degraded => "NVMe critical reliability degraded flag set".into(),
        Issue::ReadOnly => "NVMe drive switched itself to read-only mode".into(),
        Issue::TooHot => "NVMe drive has exceeded its temperature threshold".into(),
        Issue::ReportedUncorrect(n) => format!("{n} uncorrectable error(s) reported to host"),
        Issue::Reallocated(n) => format!("{n} sector(s) reallocated to spares"),
        Issue::SpareLow => "NVMe spare capacity below threshold".into(),
        Issue::LifeUsed(pct) => format!("{pct}% of rated endurance used"),
        Issue::CableErrors(n) => format!("{n} interface CRC error(s) (check cable or reader)"),
    }
}

fn health_json(device: &Path) -> HealthJson {
    match health::read(device) {
        Ok(r) => report_to_json(device, &r),
        Err(err) => {
            let status = match err {
                Unavailable::NoTool => HealthStatus::NoTool,
                Unavailable::NeedsAdmin => HealthStatus::NeedsAdmin,
                Unavailable::NotSupported => HealthStatus::NotSupported,
            };
            HealthJson {
                device: device.display().to_string(),
                status,
                passed: None,
                power_on_hours: None,
                reallocated: None,
                pending: None,
                uncorrectable: None,
                reported_uncorrect: None,
                crc_errors: None,
                nvme_critical_warning: None,
                nvme_media_errors: None,
                nvme_spare_low: false,
                percentage_used: None,
                findings: Vec::new(),
            }
        }
    }
}

fn report_to_json(device: &Path, r: &SmartReport) -> HealthJson {
    let status = match r.verdict() {
        Verdict::Good => HealthStatus::Good,
        Verdict::Worn => HealthStatus::Worn,
        Verdict::Failing => HealthStatus::Failing,
    };
    let findings = r.findings().into_iter().map(|f| describe_issue(f.issue)).collect();
    HealthJson {
        device: device.display().to_string(),
        status,
        passed: r.passed,
        power_on_hours: r.power_on_hours,
        reallocated: r.reallocated,
        pending: r.pending,
        uncorrectable: r.uncorrectable,
        reported_uncorrect: r.reported_uncorrect,
        crc_errors: r.crc_errors,
        nvme_critical_warning: r.nvme_critical_warning,
        nvme_media_errors: r.nvme_media_errors,
        nvme_spare_low: r.nvme_spare_low,
        percentage_used: r.percentage_used,
        findings,
    }
}

/// Compare device paths, treating macOS `/dev/diskN` and `/dev/rdiskN` as the
/// same device and comparing Windows paths case-insensitively.
pub fn same_device_path(a: &Path, b: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let strip = |p: &Path| {
            let s = p.to_string_lossy();
            s.strip_prefix("/dev/rdisk").or_else(|| s.strip_prefix("/dev/disk")).map(str::to_string)
        };
        if let (Some(x), Some(y)) = (strip(a), strip(b)) {
            return a == b || x == y;
        }
    }
    #[cfg(windows)]
    {
        a == b || a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Run `foundling health <DEVICE> [--json]`.
pub fn health_cmd(device: &Path, json: bool) -> Result<()> {
    if !device.exists() {
        bail!("{} does not exist", device.display());
    }
    if !json && !foundling_sys::is_device(device) {
        println!("Health report for {}:", device.display());
        println!("  Status:   Not a block device (health/SMART only applies to physical drives)");
        return Ok(());
    }
    let h = health_json(device);
    if json {
        println!("{}", serde_json::to_string_pretty(&h)?);
        return Ok(());
    }
    println!("Health report for {}:", device.display());
    match h.status {
        HealthStatus::Good => println!("  Status:   Good"),
        HealthStatus::Worn => println!("  Status:   Worn (copy this drive to an image before long searches)"),
        HealthStatus::Failing => println!("  Status:   Failing (stop and image with `foundling image` first)"),
        HealthStatus::NoTool => {
            println!("  Status:   Unavailable (`smartctl` from smartmontools is not installed)");
            return Ok(());
        }
        HealthStatus::NeedsAdmin => {
            println!("  Status:   Needs administrator rights (`sudo foundling health …`)");
            return Ok(());
        }
        HealthStatus::NotSupported => {
            println!("  Status:   Not reported by this drive or USB bridge");
            return Ok(());
        }
    }
    if let Some(passed) = h.passed {
        println!("  SMART overall: {}", if passed { "PASSED" } else { "FAILED" });
    }
    if let Some(hrs) = h.power_on_hours {
        println!("  Power-on time: {hrs} hours");
    }
    if h.findings.is_empty() {
        println!("  No wear or media errors reported.");
    } else {
        for f in &h.findings {
            println!("  - {f}");
        }
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct ContainerInfoJson {
    format: String,
    summary: String,
    notes: Vec<String>,
}

#[derive(Debug, Serialize)]
struct LockedJson<'a> {
    offset: u64,
    len: u64,
    scheme: String,
    label: Option<&'a str>,
    opens_without_key: bool,
    unsupported: Option<&'a str>,
    reason: String,
}

#[derive(Debug, Serialize)]
struct TargetInfoJson<'a> {
    title: String,
    size_bytes: u64,
    notes: Vec<String>,
    partition_table: Table,
    volumes: Vec<VolumeCandidate>,
    locked_volumes: Vec<LockedJson<'a>>,
}

#[derive(Debug, Serialize)]
struct InfoJson<'a> {
    source: String,
    kind: &'static str,
    size_bytes: u64,
    device: Option<foundling_sys::Device>,
    system_disk: bool,
    container: Option<ContainerInfoJson>,
    health: Option<HealthJson>,
    targets: Vec<TargetInfoJson<'a>>,
}

struct LoadedInfo {
    title: String,
    size_bytes: u64,
    notes: Vec<String>,
    partition_table: Table,
    volumes: Vec<VolumeCandidate>,
    locked_volumes: Vec<LockedVolume>,
}

/// Run `foundling info <SOURCE> [--deep-search] [--mapfile <MAP>] [--json]`.
pub fn info_cmd(source: &Path, mapfile: Option<&Path>, deep_search: bool, json: bool) -> Result<()> {
    let is_dev = foundling_sys::is_device(source);
    let is_dir_nas = source.is_dir() && foundling_container::detect(source).is_none();
    let mut kind = if is_dir_nas {
        "nas_folder"
    } else if is_dev {
        "device"
    } else {
        "raw_image"
    };

    let device = if is_dev {
        let canon = std::fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
        foundling_sys::list_devices().ok().and_then(|devs| {
            devs.into_iter().find(|d| {
                same_device_path(&d.path, &canon)
                    || same_device_path(&d.path, source)
                    || d.partitions
                        .iter()
                        .any(|p| same_device_path(&p.path, &canon) || same_device_path(&p.path, source))
            })
        })
    } else {
        None
    };
    let system_disk = is_dev && foundling_sys::protect::usage(source).system;
    let smart = if is_dev { Some(health_json(source)) } else { None };

    let mut container_info = None;
    let mut raw_sources: Vec<(String, SharedSource, Vec<String>)> = Vec::new();
    if is_dir_nas {
        if mapfile.is_some() {
            bail!("{} is a folder; a ddrescue mapfile only goes with one image", source.display());
        }
        let found = nas::from_folder(source);
        if found.storage.is_empty() {
            bail!("no multi-disk NAS or RAID images found in {}", source.display());
        }
        for st in found.storage {
            raw_sources.push((st.title, st.source, st.notes));
        }
    } else {
        let src: SharedSource = match foundling_container::open(source, &foundling_container::OpenOptions::default()) {
            Ok(Some(c)) => {
                if mapfile.is_some() {
                    bail!(
                        "{} is a {} image; a ddrescue mapfile only goes with a raw image",
                        source.display(),
                        c.info.format
                    );
                }
                kind = "container";
                container_info = Some(ContainerInfoJson {
                    format: c.info.format.to_string(),
                    summary: c.info.summary(),
                    notes: c.info.notes.clone(),
                });
                c.source
            }
            Ok(None) => {
                let file = FileSource::open(source).with_context(|| format!("opening {}", source.display()))?;
                let file: SharedSource = Arc::new(file);
                match mapfile {
                    None => file,
                    Some(m) => {
                        let text = std::fs::read_to_string(m).with_context(|| format!("reading {}", m.display()))?;
                        let map = SectorMap::parse(&text, file.len())?;
                        Arc::new(MappedImage::new(file, map))
                    }
                }
            }
            Err(e) => bail!("cannot open {}: {e}", source.display()),
        };
        if let Some(found) = nas::for_source(source, &src)
            && !found.storage.is_empty()
        {
            for st in found.storage {
                raw_sources.push((st.title, st.source, st.notes));
            }
        } else {
            raw_sources.push((source.display().to_string(), src, Vec::new()));
        }
    }

    let total_size = raw_sources.iter().fold(0u64, |acc, (_, s, _)| acc.saturating_add(s.len()));
    let loaded: Vec<LoadedInfo> = raw_sources
        .into_iter()
        .map(|(title, src, notes)| {
            let disc = discover(&src, DiscoverOptions { deep: deep_search });
            LoadedInfo {
                title,
                size_bytes: src.len(),
                notes,
                partition_table: disc.table,
                volumes: disc.volumes,
                locked_volumes: disc.locked,
            }
        })
        .collect();

    if json {
        let targets: Vec<TargetInfoJson<'_>> = loaded
            .iter()
            .map(|t| TargetInfoJson {
                title: t.title.clone(),
                size_bytes: t.size_bytes,
                notes: t.notes.clone(),
                partition_table: t.partition_table.clone(),
                volumes: t.volumes.clone(),
                locked_volumes: t
                    .locked_volumes
                    .iter()
                    .map(|l| LockedJson {
                        offset: l.offset,
                        len: l.len,
                        scheme: l.scheme.to_string(),
                        label: l.label.as_deref(),
                        opens_without_key: l.opens_without_key(),
                        unsupported: l.unsupported.as_deref(),
                        reason: l.reason.to_string(),
                    })
                    .collect(),
            })
            .collect();
        let out = InfoJson {
            source: source.display().to_string(),
            kind,
            size_bytes: total_size,
            device,
            system_disk,
            container: container_info,
            health: smart,
            targets,
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    println!("Source: {} ({kind}, {})", source.display(), human(total_size));
    if let Some(c) = &container_info {
        println!("  Container: {} ({})", c.format, c.summary);
        for n in &c.notes {
            println!("    note: {n}");
        }
    }
    if let Some(d) = &device {
        println!("  Device: {} · {:?}", d.friendly_kind(), d.transport);
        if system_disk {
            println!("  note: this computer is running from this drive.");
        }
        if d.supports_discard && d.rotational == Some(false) {
            println!("  note: drive advertises TRIM/discard support.");
        }
    }
    if let Some(h) = &smart {
        println!("  Health: {:?}", h.status);
        for f in &h.findings {
            println!("    - {f}");
        }
    }
    for t in &loaded {
        if loaded.len() > 1 {
            println!("\nTarget: {} ({})", t.title, human(t.size_bytes));
        }
        for n in &t.notes {
            println!("  note: {n}");
        }
        if !t.partition_table.partitions.is_empty() {
            println!("  Partitions ({}):", t.partition_table.partitions.len());
            for p in &t.partition_table.partitions {
                let name = p.name.as_deref().unwrap_or("");
                println!(
                    "    #{:<2} {:?}  offset {:>12}  len {:>10}  {name}",
                    p.index,
                    p.scheme,
                    human(p.offset),
                    human(p.len)
                );
            }
        }
        for n in &t.partition_table.notes {
            println!("  partition note: {n}");
        }
        if t.volumes.is_empty() && t.locked_volumes.is_empty() {
            println!("  No recognized volumes or encrypted headers found.");
        } else {
            for (i, v) in t.volumes.iter().enumerate() {
                let label = v.label.as_deref().map(|l| format!(" \"{l}\"")).unwrap_or_default();
                println!(
                    "  Volume {}: {}{label}, {} at offset {} ({})",
                    i + 1,
                    v.fs,
                    human(v.len),
                    human(v.offset),
                    found_by(&v.found_by)
                );
                for n in &v.notes {
                    println!("    note: {n}");
                }
            }
            for l in &t.locked_volumes {
                let label = l.label.as_deref().map(|s| format!(" \"{s}\"")).unwrap_or_default();
                println!(
                    "  Encrypted: {}{label}, {} at offset {} ({})",
                    l.scheme,
                    human(l.len),
                    human(l.offset),
                    l.reason
                );
            }
        }
    }
    Ok(())
}
