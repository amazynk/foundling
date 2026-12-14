//! Encrypted volumes (BitLocker, LUKS) from the command line.
//!
//! The key is never an argument (it would show up in the shell's history
//! and in the process list). With `--key`, or on a terminal, Foundling asks
//! for it without showing what's typed; piped into `--key`, it reads one
//! line from standard input; or it takes `FOUNDLING_KEY` from the
//! environment. It's never printed or logged, and wiped after use.

use std::io::{BufRead, IsTerminal, Write};

use anyhow::Result;
use foundling_block::SharedSource;
use foundling_engine::{
    FoundBy, LockedVolume, OpenedVolume, Partition, open_unlocked, unlock, unlock_veracrypt_volume,
};
use zeroize::Zeroizing;

/// Environment variable with the key, for scripts.
pub const KEY_ENV: &str = "FOUNDLING_KEY";

/// Tries per volume on a terminal.
const TRIES: usize = 3;

#[derive(clap::Args, Debug, Clone, Copy)]
pub struct KeyArgs {
    /// Ask for the key of an encrypted volume (a BitLocker recovery key or
    /// password, a LUKS passphrase, or an APFS FileVault password) without
    /// showing it. Piped in, one line is read from standard input. Scripts
    /// can set FOUNDLING_KEY instead.
    #[arg(long)]
    pub key: bool,
    /// Try unlocking the source or its partitions as a VeraCrypt / TrueCrypt
    /// AES-256-XTS volume using the key from `--key` or `FOUNDLING_KEY`.
    #[arg(long)]
    pub veracrypt: bool,
    /// Custom VeraCrypt PIM (Personal Iterations Multiplier) when `--veracrypt` is set.
    #[arg(long, value_name = "N")]
    pub pim: Option<u32>,
    /// Suppress interactive terminal prompts (set internally for `--json` / `--no-questions`).
    #[arg(skip)]
    pub no_prompt: bool,
}

/// Obtain a passphrase / key once from `FOUNDLING_KEY`, terminal prompt, or `--key` stdin.
pub fn read_secret(prompt: &str, args: KeyArgs) -> Option<Zeroizing<String>> {
    if let Ok(k) = std::env::var(KEY_ENV) {
        let z = Zeroizing::new(k);
        if !z.is_empty() {
            return Some(z);
        }
    }
    if !args.no_prompt && std::io::stdin().is_terminal() {
        return rpassword::prompt_password(prompt).ok().map(Zeroizing::new).filter(|s| !s.is_empty());
    }
    if !args.key {
        return None;
    }
    if !crate::logging::is_quiet() {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
    }
    let mut line = Zeroizing::new(String::new());
    std::io::stdin().lock().read_line(&mut line).ok()?;
    if !crate::logging::is_quiet() {
        eprintln!();
    }
    let trimmed = Zeroizing::new(line.trim_end_matches(['\n', '\r']).to_string());
    (!trimmed.is_empty()).then_some(trimmed)
}

fn ask(l: &LockedVolume, n: usize, args: KeyArgs) -> Option<Zeroizing<String>> {
    let what = if l.is_bitlocker() { "BitLocker recovery key (48 digits) or password" } else { "password" };
    let prompt = format!("Volume {n} is encrypted ({}). Its {what}: ", l.scheme);
    if !args.no_prompt && std::io::stdin().is_terminal() {
        return rpassword::prompt_password(prompt).ok().map(Zeroizing::new).filter(|s| !s.is_empty());
    }
    if !args.key {
        return None;
    }
    if !crate::logging::is_quiet() {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
    }
    let mut line = Zeroizing::new(String::new());
    std::io::stdin().lock().read_line(&mut line).ok()?;
    if !crate::logging::is_quiet() {
        eprintln!();
    }
    let trimmed = Zeroizing::new(line.trim_end_matches(['\n', '\r']).to_string());
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Unlock each locked volume that can be; returns the volumes inside,
/// numbered on from `first`, each with its candidate for display.
pub fn unlock_all(
    src: &SharedSource,
    locked: &[LockedVolume],
    first: usize,
    args: KeyArgs,
) -> Result<Vec<(usize, OpenedVolume)>> {
    let quiet = crate::logging::is_quiet();
    let env_key = std::env::var(KEY_ENV).ok().map(Zeroizing::new).filter(|s| !s.is_empty());
    let mut out = Vec::new();
    let mut n = first;
    for l in locked {
        let label = l.label.as_deref().map(|s| format!(" \"{s}\"")).unwrap_or_default();
        if !quiet {
            eprintln!("Encrypted volume{label}: {}, {} bytes at offset {}.", l.scheme, l.len, l.offset);
        }
        if let Some(why) = &l.unsupported {
            if !quiet {
                eprintln!("  {why}\n  Without its key it stays locked, and nothing on it can be found.");
            }
            continue;
        }
        let mut tries = 0;
        let unlocked = loop {
            let key: Option<Zeroizing<String>> = if l.opens_without_key() && tries == 0 {
                if !quiet {
                    eprintln!("  BitLocker is paused on it, so no key is needed.");
                }
                None
            } else if let Some(k) = env_key.as_ref().filter(|_| tries == 0) {
                Some(k.clone())
            } else if tries < TRIES {
                match ask(l, n, args) {
                    Some(k) => Some(k),
                    None => {
                        if !quiet {
                            eprintln!("  {}", l.reason);
                            eprintln!("  Give its key with --key (asked without showing it) or {KEY_ENV}.");
                        }
                        break None;
                    }
                }
            } else {
                break None;
            };
            tries += 1;
            match unlock(src, l, key.as_ref().map(|k| k.as_str())) {
                Ok(u) => break Some(u),
                // Asking again only makes sense on a terminal.
                Err(e) if e.can_retry() && !args.no_prompt && std::io::stdin().is_terminal() => {
                    if !quiet {
                        eprintln!("  {e}");
                    }
                }
                Err(e) => {
                    if !quiet {
                        eprintln!("  {e}");
                    }
                    break None;
                }
            }
        };
        let Some(u) = unlocked else {
            if !quiet {
                eprintln!(
                    "  It stays locked. Without its key its contents look like noise, so nothing on it can be found."
                );
            }
            continue;
        };
        if u.volumes.is_empty() && !quiet {
            eprintln!("  Unlocked, but there's no file system inside that Foundling can read.");
        }
        for c in &u.volumes {
            match open_unlocked(&u, c) {
                Ok(v) => {
                    if !quiet {
                        eprintln!("  Unlocked: {} inside.", c.fs);
                    }
                    out.push((n, v));
                    n += 1;
                }
                Err(e) if !quiet => eprintln!("  Unlocked, but its {} can't be opened: {e}", c.fs),
                Err(_) => {}
            }
        }
    }
    Ok(out)
}

/// Try VeraCrypt / TrueCrypt on each partition (or the whole source if no
/// partition unlocked) when `--veracrypt` is set. Returns `(volumes, unlocked_any)`.
pub fn unlock_veracrypt(
    src: &SharedSource,
    partitions: &[Partition],
    first: usize,
    args: KeyArgs,
) -> (Vec<(usize, OpenedVolume)>, bool) {
    if !args.veracrypt {
        return (Vec::new(), false);
    }
    let quiet = crate::logging::is_quiet();
    let Some(pw) = read_secret("VeraCrypt / TrueCrypt password: ", args) else {
        if !quiet {
            eprintln!("--veracrypt requires a password via --key, terminal prompt, or {KEY_ENV}.");
        }
        return (Vec::new(), false);
    };

    let mut out = Vec::new();
    let mut n = first;
    let mut unlocked_any = false;
    let try_region = |offset: u64,
                      len: u64,
                      found_by: FoundBy,
                      unlocked_any: &mut bool,
                      n: &mut usize,
                      out: &mut Vec<(usize, OpenedVolume)>| {
        if let Ok(u) = unlock_veracrypt_volume(src, offset, len, found_by, &pw, args.pim) {
            *unlocked_any = true;
            if !quiet {
                eprintln!("Encrypted volume: {}, {} bytes at offset {}.", u.locked.scheme, len, offset);
            }
            if u.volumes.is_empty() && !quiet {
                eprintln!("  Unlocked, but there's no file system inside that Foundling can read.");
            }
            for c in &u.volumes {
                match open_unlocked(&u, c) {
                    Ok(v) => {
                        if !quiet {
                            eprintln!("  Unlocked: {} inside.", c.fs);
                        }
                        out.push((*n, v));
                        *n += 1;
                    }
                    Err(e) if !quiet => eprintln!("  Unlocked, but its {} can't be opened: {e}", c.fs),
                    Err(_) => {}
                }
            }
        }
    };

    for p in partitions {
        try_region(
            p.offset,
            p.len,
            FoundBy::PartitionTable { scheme: p.scheme, index: p.index },
            &mut unlocked_any,
            &mut n,
            &mut out,
        );
    }
    if !unlocked_any {
        try_region(0, src.len(), FoundBy::WholeDevice, &mut unlocked_any, &mut n, &mut out);
    }
    if !unlocked_any && !quiet {
        eprintln!("Could not unlock a VeraCrypt or TrueCrypt volume with that password.");
    }
    (out, unlocked_any)
}
