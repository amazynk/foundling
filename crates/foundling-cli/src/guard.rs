//! Protecting the source while Foundling works on it, imaging it, and
//! stopping cleanly on Ctrl-C.

use std::io::{BufRead, IsTerminal, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};
use foundling_block::FileSource;
use foundling_image::{ImageOptions, ImageReport, default_map_path, image};
use foundling_sys::SameDevice;
use foundling_sys::protect::{self, Guard, Outcome, ProtectOptions, Usage};

static CANCEL: AtomicBool = AtomicBool::new(false);

/// Install the Ctrl-C handler. The first press stops at the next safe point,
/// so protections are undone and maps are saved. A second press quits at
/// once; the next run undoes what's left.
pub fn install_ctrlc() {
    let _ = ctrlc::set_handler(|| {
        if CANCEL.swap(true, Ordering::SeqCst) {
            eprintln!("\nStopped. Run `foundling unprotect` (or any foundling command) to undo the drive protections.");
            std::process::exit(130);
        }
        eprintln!("\nStopping… (press Ctrl-C again to quit at once)");
    });
}

pub fn cancelled() -> bool {
    CANCEL.load(Ordering::SeqCst)
}

pub fn flow() -> ControlFlow<()> {
    if cancelled() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
}

pub fn bail_if_cancelled() -> Result<()> {
    if cancelled() {
        bail!("cancelled; nothing more was read");
    }
    Ok(())
}

#[derive(clap::Args, Debug, Default, Clone)]
pub struct ProtectArgs {
    /// Work on the drive even while it's mounted or in use. Not recommended:
    /// the computer can erase (TRIM) or overwrite deleted data meanwhile.
    #[arg(long)]
    pub allow_mounted: bool,
    /// Don't protect the drive (no unmount, no TRIM block, no read-only flag).
    #[arg(long)]
    pub no_protect: bool,
    /// Also turn TRIM off for the whole computer until Foundling finishes
    /// (Linux: pauses fstrim.timer; Windows: DisableDeleteNotify).
    #[arg(long)]
    pub trim_off_system_wide: bool,
    /// Don't ask before unmounting the drive.
    #[arg(long, short = 'y')]
    pub yes: bool,
}

fn mount_list(u: &Usage) -> String {
    let mut v: Vec<String> = u.mounts.iter().map(|m| m.mount_point.display().to_string()).collect();
    v.extend(u.swaps.iter().map(|s| format!("swap on {}", s.display())));
    v.join(", ")
}

fn confirm(prompt: &str) -> bool {
    eprint!("{prompt} [Y/n]: ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    !matches!(line.trim().to_ascii_lowercase().as_str(), "n" | "no")
}

/// Protect a device source. Returns the guard that undoes it (or `None`
/// for image files and `--no-protect`).
pub fn protect_source(source: &Path, args: &ProtectArgs) -> Result<Option<Guard>> {
    if !foundling_sys::is_device(source) {
        return Ok(None);
    }
    let u = protect::usage(source);
    if u.system && !args.allow_mounted {
        bail!(
            "{} is the drive this computer is running from. It keeps writing to it, and an SSD erases deleted data \
             as it goes.\nShut down, then scan it from another computer or a Linux live USB stick. \
             (--allow-mounted scans it anyway.)",
            source.display()
        );
    }
    if args.no_protect {
        if u.in_use() && !crate::logging::is_quiet() {
            eprintln!("warning: {} is in use ({}) and won't be protected.", source.display(), mount_list(&u));
        }
        return Ok(None);
    }
    let opts = ProtectOptions {
        unmount: !args.allow_mounted,
        system_trim_off: args.trim_off_system_wide,
        ..ProtectOptions::default()
    };
    if u.in_use() && opts.unmount && !args.yes {
        let ask = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        let why = format!(
            "{} is open in the computer ({}). While it is, the computer can erase deleted data (TRIM) or write \
             over it.",
            source.display(),
            mount_list(&u)
        );
        if !ask {
            bail!("{why}\nUse --yes to let Foundling close it, or --allow-mounted to scan it as it is.");
        }
        eprintln!("{why}");
        if !confirm("Close it (unmount) while Foundling works? Its files stay safe.") {
            bail!("nothing was read. Close it yourself, or use --allow-mounted to scan it as it is (not recommended).");
        }
    }

    let p = protect::protect(source, opts);
    let quiet = crate::logging::is_quiet();
    if !quiet {
        eprintln!("Protecting {}:", source.display());
    }
    let mut needs_admin = false;
    for r in &p.reports {
        let (mark, extra) = match &r.outcome {
            Outcome::Done => ("✓", String::new()),
            Outcome::NotNeeded => ("✓", " (already the case)".to_string()),
            Outcome::NeedsAdmin => {
                needs_admin = true;
                ("–", " (needs administrator rights)".to_string())
            }
            Outcome::Unsupported => ("–", " (not possible on this system)".to_string()),
            Outcome::Failed { reason } => ("✗", format!(": {reason}")),
        };
        if !quiet {
            eprintln!("  {mark} {}{extra}", r.step.describe());
            if let Some(n) = &r.note {
                eprintln!("      {n}");
            }
        }
    }
    if needs_admin && !quiet {
        eprintln!("  Run with sudo (or as administrator) for full protection.");
    }
    if !quiet {
        eprintln!();
    }
    if p.usage.in_use() && !args.allow_mounted {
        // The guard drops here and undoes what was done.
        bail!(
            "{} is still in use ({}). Close whatever is using it and try again, or use --allow-mounted.",
            source.display(),
            mount_list(&p.usage)
        );
    }
    Ok(Some(p.guard))
}

/// Undo protections and report problems. Called at the end of a command.
pub fn release(guard: Option<Guard>) {
    if let Some(g) = guard {
        let quiet = crate::logging::is_quiet();
        for p in g.restore() {
            if !quiet {
                eprintln!("warning: {p}");
            }
        }
    }
}

/// Undo what a crashed or killed run left behind.
pub fn restore_leftovers(verbose: bool) -> protect::LeftoversReport {
    let report = protect::restore_leftovers_report();
    if !crate::logging::is_quiet() {
        for m in &report.messages {
            eprintln!("{m}");
        }
        if verbose && report.messages.is_empty() {
            eprintln!("Nothing to undo.");
        }
    }
    report
}

#[derive(clap::Args, Debug, Clone, Default)]
pub struct ImageArgs {
    /// Map file (ddrescue format). Defaults to the image path plus `.map`.
    #[arg(long)]
    pub map: Option<PathBuf>,
    /// Only do the fast copy pass; leave unreadable areas for a later run.
    #[arg(long)]
    pub no_scrape: bool,
    /// Extra passes over unreadable sectors.
    #[arg(long, default_value_t = 0)]
    pub retries: u32,
}

/// Copy `source` to `dest`. Returns the report and the map path.
pub fn make_image(source: &Path, dest: &Path, args: &ImageArgs) -> Result<(ImageReport, PathBuf)> {
    if let SameDevice::Yes { disk } = foundling_sys::same_device(source, dest) {
        bail!(
            "refusing to put the copy on {disk}: it's the disk being recovered. Choose a place on another drive with \
             enough free space."
        );
    }
    let map = args.map.clone().unwrap_or_else(|| default_map_path(dest));
    // A virtual machine disk or disk image container is copied as the disk inside it.
    let quiet = crate::logging::is_quiet();
    let src = match foundling_container::open(source, &foundling_container::OpenOptions::default()) {
        Ok(Some(c)) => {
            if !quiet {
                eprintln!("{}: {}", source.display(), c.info.summary());
            }
            c.source
        }
        Ok(None) => std::sync::Arc::new(
            FileSource::open(source).map_err(|e| anyhow::anyhow!("cannot open {}: {e}", source.display()))?,
        ),
        Err(e) => bail!("cannot open {}: {e}", source.display()),
    };
    let resuming = map.exists();
    if !quiet {
        eprintln!(
            "{} {} to {} (map: {})",
            if resuming { "Resuming copy of" } else { "Copying" },
            source.display(),
            dest.display(),
            map.display()
        );
    }
    let mut last = u64::MAX;
    let opts = ImageOptions { scrape: !args.no_scrape, retries: args.retries, ..ImageOptions::default() };
    let report = image(&*src, dest, &map, opts, &mut |p| {
        if !quiet {
            let pct = ((p.finished + p.bad) * 1000).checked_div(p.total).unwrap_or(1000);
            if pct != last {
                last = pct;
                let bad = if p.bad > 0 { format!(", {} unreadable", crate::human(p.bad)) } else { String::new() };
                crate::status(format_args!(
                    "  copying… {:>5.1}% ({} of {}{bad})",
                    pct as f64 / 10.0,
                    crate::human(p.finished),
                    crate::human(p.total)
                ));
            }
        }
        flow()
    })?;
    crate::clear_status();
    if !quiet {
        if report.cancelled {
            eprintln!("Copy paused at {}. Run the same command again to resume.", crate::human(report.finished));
        } else if report.bad > 0 {
            eprintln!(
                "Copied {} ({} unreadable; those areas are marked in the map, never passed off as data).",
                crate::human(report.finished),
                crate::human(report.bad)
            );
        } else if !report.is_complete() {
            eprintln!(
                "Fast pass done: {} copied, {} still to retry (run again without --no-scrape).",
                crate::human(report.finished),
                crate::human(report.pending)
            );
        } else {
            eprintln!(
                "Copied all {} ({} written to disk; blank areas take no space).",
                crate::human(report.total),
                crate::human(report.written)
            );
        }
    }
    Ok((report, map))
}
