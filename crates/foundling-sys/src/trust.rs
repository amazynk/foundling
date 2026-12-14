//! Whether protection undo records can be trusted.
//!
//! [`crate::protect::restore_leftovers`] runs with administrator rights and
//! acts on what the records say: `Set-Disk -IsOffline/-IsReadOnly`,
//! `fsutil … DisableDeleteNotify`, removing a udev rule file, editing
//! `/etc/fstab`. A record that an ordinary user could have written would let
//! them steer those. So a record counts only if nobody but the system's
//! administrators could have written it or its folder:
//!
//! - **Linux and macOS**: the folder, every folder above it and the record
//!   are owned by root (or by this process's own user, when it isn't root),
//!   and none of them is writable by group or others (folders above may be
//!   sticky, like `/tmp`). The record is a plain file with one link. A
//!   process that isn't root checks only the owner of the folders above:
//!   with a umask of 002 a person's own folders are group-writable for their
//!   own group, and such a process can only do what its user could anyway.
//! - **Windows**: the folder and the record are owned by Administrators
//!   (S-1-5-32-544) or SYSTEM (S-1-5-18), and their access lists let nobody
//!   else write, delete or change permissions. `%ProgramData%` lets every
//!   user create folders and files, so the elevated writer creates the
//!   folder with an admin-only list (`icacls /inheritance:r /grant:r`) and
//!   makes each record owned by Administrators. Read through `Get-Acl`'s
//!   SDDL, since there is no `unsafe` code to call the API directly.

use std::io;
use std::path::{Path, PathBuf};

/// Which of `files` (all inside `dir`) may be acted on. `Err` if `dir`
/// itself can't be trusted (then none may); otherwise one verdict per file,
/// in order, with the reason for any that can't.
pub(crate) fn check(dir: &Path, files: &[PathBuf]) -> Result<Vec<Result<(), String>>, String> {
    #[cfg(unix)]
    {
        unix::check_dir(dir)?;
        Ok(files.iter().map(|f| unix::check_file(f)).collect())
    }
    #[cfg(windows)]
    {
        windows::check(dir, files)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (dir, files);
        Err("can't check who may write here on this system".into())
    }
}

/// Make `dir` a folder only administrators can write, creating it if need
/// be. Called by the writer before its first record.
pub(crate) fn prepare_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        unix::prepare_dir(dir)
    }
    #[cfg(windows)]
    {
        windows::prepare_dir(dir)
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// Whether `path` is safe to execute when running as root: it is an absolute
/// path whose entry, canonical target, and every folder above both down to `/`
/// belong to root and cannot be written by group or others.
pub(crate) fn root_only_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        unix::root_only_executable(path)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Write a record so that only administrators (or, on Unix, this user) can
/// change it: mode 0600 on Unix; owned by Administrators on Windows.
pub(crate) fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        f.write_all(data)
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)?;
        #[cfg(windows)]
        windows::own_by_admins(path)?;
        Ok(())
    }
}

#[cfg(unix)]
mod unix {
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::path::Path;

    /// Owners whose files we act on: root, and ourselves when we're not
    /// root (then the record can only make us do what we could anyway).
    fn trusted_owner(uid: u32) -> bool {
        uid == 0 || crate::tools::euid() == Some(uid)
    }

    fn describe(path: &Path, why: &str) -> String {
        format!("{} {why}", path.display())
    }

    fn check_owner_and_mode(path: &Path, m: &fs::Metadata, allow_sticky: bool) -> Result<(), String> {
        if !trusted_owner(m.uid()) {
            return Err(describe(path, &format!("belongs to user {}, not root", m.uid())));
        }
        let mode = m.mode();
        if mode & 0o022 != 0 && !(allow_sticky && mode & 0o1000 != 0) {
            return Err(describe(path, &format!("can be written by others (mode {:o})", mode & 0o7777)));
        }
        Ok(())
    }

    /// The folders above `p` (not `p` itself), nearest first. Their mode
    /// only counts when `strict`.
    fn check_ancestors(p: &Path, strict: bool) -> Result<(), String> {
        for a in p.ancestors().skip(1).filter(|a| !a.as_os_str().is_empty()) {
            let m = fs::symlink_metadata(a).map_err(|e| describe(a, &format!("can't be checked: {e}")))?;
            if strict {
                check_owner_and_mode(a, &m, true)?;
            } else if !trusted_owner(m.uid()) {
                return Err(describe(a, &format!("belongs to user {}", m.uid())));
            }
        }
        Ok(())
    }

    pub(super) fn check_dir(dir: &Path) -> Result<(), String> {
        check_dir_with(dir, crate::tools::is_root())
    }

    /// [`check_dir`], with the folders above checked strictly or not.
    pub(super) fn check_dir_with(dir: &Path, strict: bool) -> Result<(), String> {
        let m = fs::symlink_metadata(dir).map_err(|e| describe(dir, &format!("can't be checked: {e}")))?;
        if !m.is_dir() {
            return Err(describe(dir, "is not a plain folder"));
        }
        check_owner_and_mode(dir, &m, false)?;
        // Both the path as given and the real one: a folder above could be
        // a link that someone else may point elsewhere.
        check_ancestors(dir, strict)?;
        let real = fs::canonicalize(dir).map_err(|e| describe(dir, &format!("can't be resolved: {e}")))?;
        check_ancestors(&real, strict)
    }

    pub(super) fn check_file(f: &Path) -> Result<(), String> {
        let m = fs::symlink_metadata(f).map_err(|e| describe(f, &format!("can't be checked: {e}")))?;
        if !m.is_file() || m.nlink() != 1 {
            return Err(describe(f, "is not a plain file"));
        }
        check_owner_and_mode(f, &m, false)
    }

    pub(super) fn prepare_dir(dir: &Path) -> std::io::Result<()> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let m = fs::symlink_metadata(dir)?;
        if m.is_dir() && Some(m.uid()) == crate::tools::euid() && m.mode() & 0o022 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    pub(super) fn root_only_executable(path: &Path) -> bool {
        if !path.is_absolute() {
            return false;
        }
        let ancestors_safe = |p: &Path| -> bool {
            p.ancestors().skip(1).filter(|a| !a.as_os_str().is_empty()).all(|a| {
                fs::symlink_metadata(a)
                    .is_ok_and(|m| m.uid() == 0 && (m.file_type().is_symlink() || m.mode() & 0o022 == 0))
            })
        };
        let Ok(m) = fs::symlink_metadata(path) else {
            return false;
        };
        if m.uid() != 0 || (!m.file_type().is_symlink() && (!m.is_file() || m.mode() & 0o022 != 0)) {
            return false;
        }
        if !ancestors_safe(path) {
            return false;
        }
        let Ok(real) = fs::canonicalize(path) else {
            return false;
        };
        let Ok(rm) = fs::symlink_metadata(&real) else {
            return false;
        };
        rm.is_file() && rm.uid() == 0 && rm.mode() & 0o022 == 0 && ancestors_safe(&real)
    }
}

/// Reading Windows security descriptors in SDDL form. Pure, so it's tested
/// everywhere.
#[cfg(any(windows, test))]
pub(crate) mod sddl {
    /// Administrators and SYSTEM, as SDDL aliases and SIDs.
    const ADMINS: &[&str] = &["BA", "SY", "S-1-5-32-544", "S-1-5-18"];
    /// Who else may hold write rights: TrustedInstaller, and "owner rights"
    /// (which then means the checked owner).
    const ALSO_TRUSTED: &[&str] = &["S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464", "OW"];

    /// Rights that let someone change a record or the folder's contents:
    /// write/add file (0x2), append/add folder (0x4), write extended
    /// attributes (0x10), delete child (0x40), write attributes (0x100),
    /// delete (0x10000), change permissions (0x40000), take ownership
    /// (0x80000), maximum allowed (0x2000000), generic all (0x10000000),
    /// generic write (0x40000000).
    const WRITE_MASK: u32 =
        0x2 | 0x4 | 0x10 | 0x40 | 0x100 | 0x1_0000 | 0x4_0000 | 0x8_0000 | 0x200_0000 | 0x1000_0000 | 0x4000_0000;

    fn right(code: &str) -> Option<u32> {
        Some(match code {
            "GA" => 0x1000_0000,
            "GR" => 0x8000_0000,
            "GW" => 0x4000_0000,
            "GX" => 0x2000_0000,
            "RC" => 0x2_0000,
            "SD" => 0x1_0000,
            "WD" => 0x4_0000,
            "WO" => 0x8_0000,
            "RP" => 0x10,
            "WP" => 0x20,
            "CC" => 0x1,
            "DC" => 0x2,
            "LC" => 0x4,
            "SW" => 0x8,
            "LO" => 0x80,
            "DT" => 0x40,
            "CR" => 0x100,
            "FA" => 0x1F_01FF,
            "FR" => 0x12_0089,
            "FW" => 0x12_0116,
            "FX" => 0x12_00A0,
            "KA" => 0xF_003F,
            "KR" | "KX" => 0x2_0019,
            "KW" => 0x2_0006,
            _ => return None,
        })
    }

    /// The access mask of an ACE's rights field (`FA`, `0x1200a9`, `CCDCLC`).
    /// Anything unknown counts as every right.
    fn mask(rights: &str) -> u32 {
        if let Some(hex) = rights.strip_prefix("0x").or_else(|| rights.strip_prefix("0X")) {
            return u32::from_str_radix(hex, 16).unwrap_or(u32::MAX);
        }
        if rights.len() % 2 != 0 || !rights.is_ascii() {
            return u32::MAX;
        }
        (0..rights.len()).step_by(2).map(|i| right(&rights[i..i + 2]).unwrap_or(u32::MAX)).fold(0, |a, b| a | b)
    }

    /// Splits `O:…G:…D:…S:…` into its parts (outside parentheses).
    fn part(sddl: &str, tag: char) -> Option<&str> {
        let b = sddl.as_bytes();
        let mut depth = 0i32;
        let mut starts = Vec::new();
        for (i, &c) in b.iter().enumerate() {
            match c {
                b'(' => depth += 1,
                b')' => depth -= 1,
                b'O' | b'G' | b'D' | b'S' if depth == 0 && b.get(i + 1) == Some(&b':') => {
                    // `S-1-…` never has a colon after the S, so this only
                    // matches section starts.
                    starts.push((c as char, i));
                }
                _ => {}
            }
        }
        let (n, &(_, at)) = starts.iter().enumerate().find(|(_, (t, _))| *t == tag)?;
        let end = starts.get(n + 1).map_or(sddl.len(), |&(_, e)| e);
        Some(&sddl[at + 2..end])
    }

    /// `Ok` if `sddl` (from `Get-Acl`) has an Administrators or SYSTEM
    /// owner and a DACL that grants write rights to nobody else; else why
    /// not.
    pub(crate) fn admin_only(sddl: &str) -> Result<(), String> {
        let sddl = sddl.trim();
        let owner = part(sddl, 'O').ok_or("no owner")?;
        if !ADMINS.iter().any(|a| a.eq_ignore_ascii_case(owner)) {
            return Err(format!("is owned by {owner}, not Administrators or SYSTEM"));
        }
        let dacl = part(sddl, 'D').ok_or("has no access list, so anyone may write it")?;
        if dacl.starts_with("NO_ACCESS_CONTROL") {
            return Err("has no access list, so anyone may write it".into());
        }
        for ace in dacl.split('(').skip(1) {
            let ace = ace.trim_end_matches(')');
            let f: Vec<&str> = ace.split(';').collect();
            let (Some(kind), Some(flags), Some(rights), Some(who)) = (f.first(), f.get(1), f.get(2), f.get(5)) else {
                return Err(format!("has an access entry Foundling can't read ({ace})"));
            };
            // Deny entries only take rights away; audit and label entries
            // grant none.
            if !matches!(*kind, "A" | "OA" | "XA" | "ZA") {
                continue;
            }
            // Inherit-only entries are for what's created inside later,
            // which is checked on its own.
            if flags.contains("IO") {
                continue;
            }
            let trusted = ADMINS.iter().chain(ALSO_TRUSTED).any(|t| t.eq_ignore_ascii_case(who));
            if !trusted && mask(rights) & WRITE_MASK != 0 {
                return Err(format!("lets {who} change it ({rights})"));
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::path::{Path, PathBuf};

    use super::sddl::admin_only;
    use crate::protect::run;

    /// Administrators, for `icacls`.
    const ADMINS: &str = "*S-1-5-32-544";

    pub(super) fn check(dir: &Path, files: &[PathBuf]) -> Result<Vec<Result<(), String>>, String> {
        let not_link = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink());
        if !not_link(dir) {
            return Err(format!("{} is a link or missing", dir.display()));
        }
        // One PowerShell for all: `<index>|<SDDL>` per path, the folder first.
        let list: Vec<String> = std::iter::once(dir)
            .chain(files.iter().map(PathBuf::as_path))
            .map(|p| crate::ps_quote(&p.to_string_lossy()))
            .collect();
        let script = format!(
            "$ErrorActionPreference = 'Stop'; $i = 0; \
             foreach ($p in @({})) {{ \"$i|\" + (Get-Acl -LiteralPath $p).Sddl; $i++ }}",
            list.join(",")
        );
        let out = crate::windows::powershell(&script).map_err(|e| format!("couldn't read who may write it: {e}"))?;
        let mut sddls: Vec<Option<String>> = vec![None; files.len() + 1];
        for line in out.lines() {
            if let Some((i, s)) = line.trim().split_once('|')
                && let Ok(i) = i.parse::<usize>()
                && let Some(slot) = sddls.get_mut(i)
            {
                *slot = Some(s.to_string());
            }
        }
        let verdict = |p: &Path, s: &Option<String>| match s {
            None => Err(format!("{}: Windows didn't say who may write it", p.display())),
            Some(s) => admin_only(s).map_err(|why| format!("{} {why}", p.display())),
        };
        verdict(dir, &sddls[0])?;
        Ok(files
            .iter()
            .zip(&sddls[1..])
            .map(|(f, s)| if not_link(f) { verdict(f, s) } else { Err(format!("{} is a link", f.display())) })
            .collect())
    }

    pub(super) fn prepare_dir(dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let d = dir.to_string_lossy();
        run("icacls", &[&d, "/setowner", ADMINS, "/Q"])?;
        // Only Administrators and SYSTEM, for the folder and everything in
        // it; nothing inherited from %ProgramData% (where users may create
        // files).
        run("icacls", &[&d, "/inheritance:r", "/grant:r", "*S-1-5-32-544:(OI)(CI)F", "*S-1-5-18:(OI)(CI)F", "/Q"])
            .map(drop)
    }

    /// An elevated administrator's new files belong to their own account,
    /// which their non-elevated programs share; hand it to Administrators.
    pub(super) fn own_by_admins(path: &Path) -> io::Result<()> {
        run("icacls", &[&path.to_string_lossy(), "/setowner", ADMINS, "/Q"]).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::sddl::admin_only;

    #[test]
    fn admin_only_folder_is_trusted() {
        // What `icacls /inheritance:r /grant:r` with /setowner leaves.
        assert_eq!(admin_only("O:BAG:SYD:PAI(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"), Ok(()));
        assert_eq!(admin_only("O:S-1-5-18G:S-1-5-18D:P(A;;0x1f01ff;;;S-1-5-32-544)(A;;FR;;;BU)"), Ok(()));
        // A record inside: inherited entries, readable by users.
        assert_eq!(admin_only("O:BAG:DUD:AI(A;ID;FA;;;SY)(A;ID;FA;;;BA)(A;ID;0x1200a9;;;BU)"), Ok(()));
        // Denials and inherit-only entries grant nothing here.
        assert_eq!(admin_only("O:BAD:(D;;FA;;;WD)(A;OICIIO;GA;;;CO)(A;;FA;;;BA)"), Ok(()));
    }

    #[test]
    fn user_writable_or_owned_is_not() {
        // %ProgramData%'s own list: users may create files and folders.
        let program_data = "O:SYG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)\
                            (A;CI;LCSWRPWP;;;BU)(A;OICIIO;GA;;;CO)";
        assert!(admin_only(program_data).is_err());
        // An explicit grant to the local Administrator account (LA) is
        // distinct from a grant to the Administrators group (BA).
        let temp = "O:BAG:SYD:P(A;;FA;;;BA)(A;;FA;;;SY)(A;;FA;;;LA)";
        assert!(admin_only(temp).is_err_and(|reason| reason.contains("lets LA change it")));
        // Created by a user (or by an elevated admin, whose own account owns it).
        let user = "O:S-1-5-21-1004336348-1177238915-682003330-1001G:S-1-5-21-1004336348-1177238915-682003330-513\
                    D:AI(A;ID;FA;;;SY)(A;ID;FA;;;BA)";
        assert!(admin_only(user).unwrap_err().contains("owned by S-1-5-21"));
        // Everyone may write; a hex mask with write data; a null DACL; no DACL.
        assert!(admin_only("O:BAD:(A;;FA;;;BA)(A;;0x2;;;WD)").is_err());
        assert!(admin_only("O:BAD:(A;;0x12019f;;;AU)").is_err());
        assert!(admin_only("O:BAD:NO_ACCESS_CONTROL").is_err());
        assert!(admin_only("O:BAG:SY").is_err());
        assert!(admin_only("").is_err());
        // Change permissions or take ownership is as good as write.
        assert!(admin_only("O:BAD:(A;;WD;;;BU)").is_err());
        assert!(admin_only("O:BAD:(A;;RCWO;;;BU)").is_err());
        // Something we can't read counts as unsafe.
        assert!(admin_only("O:BAD:(A;;ZZ;;;BU)").is_err());
        assert!(admin_only("O:BAD:(garbage)").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unix_folder_and_file_rules() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir()?;
        let dir = t.path().join("state");
        super::prepare_dir(&dir)?;
        let f = dir.join("protect-1.json");
        super::write_private(&f, b"{}")?;
        assert_eq!(super::check(&dir, std::slice::from_ref(&f)), Ok(vec![Ok(())]));

        // A file anyone may write is ignored, the rest still count.
        let g = dir.join("protect-2.json");
        std::fs::write(&g, b"{}")?;
        std::fs::set_permissions(&g, std::fs::Permissions::from_mode(0o666))?;
        let v = super::check(&dir, &[f.clone(), g.clone()]).map_err(std::io::Error::other)?;
        assert_eq!(v[0], Ok(()));
        assert!(v[1].as_ref().is_err_and(|e| e.contains("written by others")), "{v:?}");

        // A link is not a record.
        let l = dir.join("protect-3.json");
        std::os::unix::fs::symlink(&f, &l)?;
        assert!(super::check(&dir, std::slice::from_ref(&l)).is_ok_and(|v| v[0].is_err()));

        // A folder others may write: nothing in it counts.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777))?;
        assert!(super::check(&dir, std::slice::from_ref(&f)).is_err());
        // The writer tightens a folder of its own again.
        super::prepare_dir(&dir)?;
        assert_eq!(super::check(&dir, std::slice::from_ref(&f)), Ok(vec![Ok(())]));

        // For root, a folder inside a folder others may write (not sticky)
        // doesn't count; nor one inside a folder of someone else's.
        let open = t.path().join("open");
        std::fs::create_dir(&open)?;
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777))?;
        let inner = open.join("state");
        super::prepare_dir(&inner)?;
        let e = super::unix::check_dir_with(&inner, true).err().unwrap_or_default();
        assert!(e.contains(&format!("{} can be written by others", open.display())), "{e}");
        // Sticky like /tmp is fine.
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o1777))?;
        let e = super::unix::check_dir_with(&inner, true).err().unwrap_or_default();
        assert!(!e.contains(&open.display().to_string()), "{e}");
        Ok(())
    }

    /// Root's folders count for everyone.
    #[cfg(unix)]
    #[test]
    fn root_owned_folder_is_trusted() {
        assert!(super::check(std::path::Path::new("/"), &[]).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn root_only_executable_rejects_user_owned_and_relative_paths() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir()?;
        let exe = t.path().join("smartctl");
        std::fs::write(&exe, b"#!/bin/sh\n")?;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
        assert!(!super::root_only_executable(&exe));
        assert!(!super::root_only_executable(t.path()));
        assert!(!super::root_only_executable(std::path::Path::new("bin/sh")));
        assert!(!super::root_only_executable(&t.path().join("missing")));
        let link = t.path().join("sh-link");
        if std::path::Path::new("/bin/sh").exists() {
            std::os::unix::fs::symlink("/bin/sh", &link)?;
            // Symlink itself lives in a user-owned folder and is user-owned.
            assert!(!super::root_only_executable(&link));
        }
        if std::fs::metadata("/bin/sh").is_ok_and(|m| {
            use std::os::unix::fs::MetadataExt;
            m.uid() == 0 && m.mode() & 0o022 == 0
        }) && std::fs::metadata("/bin").is_ok_and(|m| {
            use std::os::unix::fs::MetadataExt;
            m.uid() == 0 && m.mode() & 0o022 == 0
        }) && std::fs::metadata("/").is_ok_and(|m| {
            use std::os::unix::fs::MetadataExt;
            m.uid() == 0 && m.mode() & 0o022 == 0
        }) {
            assert!(super::root_only_executable(std::path::Path::new("/bin/sh")));
        }
        Ok(())
    }
}
