//! Who the session works for, and the fence that follows from it.
//!
//! In the privileged helper, the session runs as root on behalf of an
//! ordinary user. It must not become a way around that user's own
//! permissions: whoever drives the window could otherwise read any file
//! as root (by calling it an "image") or write recovered files into any
//! folder as root. So, when the session knows it was elevated for someone,
//! it only:
//!
//! - **reads** drives from the drive list, or image files that user owns;
//! - **writes** (saves, copies to an image) into folders that user owns, or
//!   onto the mounted drives offered as save targets;
//! - **hands over** everything it creates to that user.
//!
//! Without elevation the operating system already enforces all of this,
//! and the fence stays open ([`Caller::Unrestricted`]).
//!
//! **Windows** works the same way, with accounts named by SID instead of
//! uid ([`Caller::Account`]). UAC doesn't tell the elevated program who
//! asked, so the window passes its own SID (`whoami /user`) to the helper
//! as `--for-sid`. Then:
//!
//! - "that user owns it" is the file's owner SID, read with PowerShell
//!   `(Get-Acl).GetOwner(…)`;
//! - handing over is `icacls <path> /setowner *<SID> /T /C /L /Q` (`/L`:
//!   links are changed, never followed);
//! - the home folder is the account's profile folder from the registry.
//!
//! The common case is a person who is an administrator approving the UAC
//! prompt for their own account: files they made are owned by their SID,
//! and the fence lets them reach exactly their own files. When a standard
//! user gets an administrator to type a password, the session works for
//! the standard user, not the administrator. Only ordinary user accounts
//! (`S-1-5-21-…` local or domain, `S-1-12-1-…` Microsoft Entra) are
//! accepted, so the window can't ask to act as `SYSTEM` or as the
//! Administrators group. The window *could* name another person's account;
//! that's the same trust boundary as below, since only someone who got
//! past the UAC prompt can start the helper at all.
//!
//! What's left: a program already running as the same user could still
//! swap a checked folder for a link between the check and the write. The
//! session re-checks where a new folder really ended up before writing into
//! it, which narrows that window but doesn't close it. Such a program could
//! equally fake the password prompt, so this is the same trust boundary the
//! system prompt itself has.

use std::path::{Path, PathBuf};

use foundling_api::Message;

/// Who the session acts for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    /// Not elevated, or elevated by someone the session can't name (an
    /// administrator running Foundling directly, or Windows UAC without
    /// `--for-sid`). The
    /// operating system's own permissions apply.
    Unrestricted,
    /// Running as root for this user (Unix).
    User { uid: u32, gid: u32, home: Option<PathBuf> },
    /// Running as an administrator for this account (Windows), named by
    /// its SID (`S-1-5-21-…`).
    Account { sid: String, home: Option<PathBuf> },
}

/// Refusals, for the person using the app.
pub const NOT_YOURS_TO_READ: Message = Message::NotYoursToRead;
pub const NOT_YOURS_TO_WRITE: Message = Message::NotYoursToWrite;

impl Caller {
    /// Work out the caller from how this process was started: `pkexec`
    /// sets `PKEXEC_UID`, `sudo` sets `SUDO_UID`/`SUDO_GID`.
    pub fn detect() -> Self {
        if !crate::is_privileged() {
            return Self::Unrestricted;
        }
        let uid = ["PKEXEC_UID", "SUDO_UID"]
            .iter()
            .find_map(|k| std::env::var(k).ok().and_then(|v| v.trim().parse::<u32>().ok()));
        match uid {
            Some(uid) if uid != 0 => Self::for_uid(uid),
            _ => Self::Unrestricted,
        }
    }

    /// The caller with this user id; group and home folder are looked up.
    pub fn for_uid(uid: u32) -> Self {
        let gid = std::env::var("SUDO_GID").ok().and_then(|v| v.trim().parse().ok()).or_else(|| lookup_gid(uid));
        let gid = gid.unwrap_or(uid);
        Self::User { uid, gid, home: lookup_home(uid) }
    }

    /// The caller with this Windows account SID; the profile folder is
    /// looked up. `None` if `sid` isn't an ordinary user account's SID.
    pub fn for_sid(sid: &str) -> Option<Self> {
        is_user_sid(sid).then(|| Self::Account { sid: sid.to_string(), home: windows::profile_folder(sid) })
    }

    pub fn is_restricted(&self) -> bool {
        !matches!(self, Self::Unrestricted)
    }

    /// The caller's home folder, when the session runs for someone else.
    pub fn home(&self) -> Option<&Path> {
        match self {
            Self::User { home, .. } | Self::Account { home, .. } => home.as_deref(),
            Self::Unrestricted => None,
        }
    }

    /// Whether the caller owns `path` (not following a final link: `m`
    /// is its `symlink_metadata` or, for a resolved path, its `metadata`).
    fn owns(&self, path: &Path, m: &std::fs::Metadata) -> bool {
        match self {
            Self::Unrestricted => true,
            Self::User { uid, .. } => owner(m) == Some(*uid),
            Self::Account { sid, .. } => windows::owner_sid(path).is_some_and(|o| o.eq_ignore_ascii_case(sid)),
        }
    }

    /// Whether the caller owns an existing file or folder at `path` (without
    /// following a final symbolic link or junction).
    pub(crate) fn owns_path(&self, path: &Path) -> bool {
        if !self.is_restricted() {
            return true;
        }
        std::fs::symlink_metadata(path).is_ok_and(|m| self.owns(path, &m))
    }

    /// May the session read `path` as a drive or image?
    pub fn may_read(&self, path: &Path) -> Result<(), Message> {
        if !self.is_restricted() {
            return Ok(());
        }
        // Windows device paths (`\\.\PhysicalDrive2`) can't be canonicalized.
        let real = match path.canonicalize() {
            Ok(r) => r,
            Err(_) if cfg!(windows) && foundling_sys::is_device(path) => path.to_path_buf(),
            Err(_) => return Err(NOT_YOURS_TO_READ),
        };
        if foundling_sys::is_device(&real) {
            let listed = foundling_sys::list_devices()
                .unwrap_or_default()
                .iter()
                .any(|d| same_path(&d.path.canonicalize().unwrap_or_else(|_| d.path.clone()), &real));
            return if listed { Ok(()) } else { Err(NOT_YOURS_TO_READ) };
        }
        match std::fs::metadata(&real) {
            Ok(m)
                if (m.is_file() || (m.is_dir() && foundling_container::detect(&real).is_some()))
                    && self.owns(&real, &m) =>
            {
                Ok(())
            }
            _ => Err(NOT_YOURS_TO_READ),
        }
    }

    /// May the session read a folder of disk images?
    pub fn may_read_dir(&self, path: &Path) -> Result<(), Message> {
        if !self.is_restricted() {
            return Ok(());
        }
        let Ok(real) = path.canonicalize() else {
            return Err(NOT_YOURS_TO_READ);
        };
        match std::fs::metadata(&real) {
            Ok(m) if m.is_dir() && self.owns(&real, &m) => Ok(()),
            _ => Err(NOT_YOURS_TO_READ),
        }
    }

    /// May the session create things inside the folder `dir`?
    /// `targets` are the save targets the session itself offered.
    pub fn may_write_in(&self, dir: &Path, targets: &[PathBuf]) -> Result<(), Message> {
        if !self.is_restricted() {
            return Ok(());
        }
        let Ok(real) = dir.canonicalize() else { return Err(NOT_YOURS_TO_WRITE) };
        let Ok(m) = std::fs::metadata(&real) else { return Err(NOT_YOURS_TO_WRITE) };
        if !m.is_dir() {
            return Err(NOT_YOURS_TO_WRITE);
        }
        if targets.iter().any(|t| t.canonicalize().is_ok_and(|t| same_path(&t, &real))) || self.owns(&real, &m) {
            Ok(())
        } else {
            Err(NOT_YOURS_TO_WRITE)
        }
    }

    /// May the session write the image file `file` (new, or one of the
    /// caller's to resume)? Also rejects links at the companion `.map` / `.map.tmp`.
    pub fn may_write_file(&self, file: &Path, targets: &[PathBuf]) -> Result<(), Message> {
        if !self.is_restricted() {
            return Ok(());
        }
        let parent = file.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        self.may_write_in(parent, targets)?;
        let map = foundling_image::default_map_path(file);
        let tmp = map.with_extension("map.tmp");
        for p in [file, map.as_path(), tmp.as_path()] {
            match std::fs::symlink_metadata(p) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Ok(m) if !m.file_type().is_symlink() && m.is_file() && self.owns(p, &m) => {}
                _ => return Err(NOT_YOURS_TO_WRITE),
            }
        }
        Ok(())
    }

    /// Give `path`, and everything under it if it's a folder, to the
    /// caller. Links are never followed.
    pub fn hand_over(&self, path: &Path) {
        match self {
            Self::Unrestricted => {}
            Self::User { uid, gid, .. } => hand_over_as(path, *uid, *gid),
            Self::Account { sid, .. } => windows::set_owner(path, sid),
        }
    }
}

/// Paths compare without regard to case on Windows.
fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) { a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()) } else { a == b }
}

/// An ordinary person's account: `S-1-5-21-<domain>-<rid>` (local or
/// domain) or `S-1-12-1-…` (Microsoft Entra ID). Not `SYSTEM`
/// (`S-1-5-18`), the service accounts, or groups such as Administrators
/// (`S-1-5-32-544`).
pub fn is_user_sid(sid: &str) -> bool {
    let rest = sid.strip_prefix("S-1-5-21-").or_else(|| sid.strip_prefix("S-1-12-1-"));
    rest.is_some_and(|r| {
        let parts: Vec<&str> = r.split('-').collect();
        parts.len() >= 2
            && parts.len() <= 8
            && parts.iter().all(|p| !p.is_empty() && p.len() <= 10 && p.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Windows ownership through the system's own tools. Compiled everywhere
/// so the parsers are tested; the tools only exist on Windows.
mod windows {
    use std::path::{Path, PathBuf};

    fn run(program: &str, args: &[&str]) -> Option<String> {
        let out = match foundling_sys::command(program).args(args).output() {
            Ok(o) => o,
            Err(e) => {
                log::warn!("`{program} {}` couldn't run: {e}", args.join(" "));
                return None;
            }
        };
        if !out.status.success() {
            log::warn!(
                "`{program} {}` failed ({}): {:?}",
                args.join(" "),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// `\\?\C:\x` → `C:\x`, `\\?\UNC\srv\share` → `\\srv\share`: what
    /// `canonicalize` returns, in the form every tool understands.
    pub(super) fn plain_path(p: &Path) -> String {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            s.into_owned()
        }
    }

    use foundling_sys::ps_quote;

    /// The owner of `path` as a SID string.
    pub(super) fn owner_sid(path: &Path) -> Option<String> {
        if !cfg!(windows) {
            return None;
        }
        let script = format!(
            "(Get-Acl -LiteralPath {}).GetOwner([System.Security.Principal.SecurityIdentifier]).Value",
            ps_quote(&plain_path(path))
        );
        let out = run("powershell", &["-NoProfile", "-NonInteractive", "-Command", &script])?;
        Some(out.trim().to_string()).filter(|s| s.starts_with("S-1-"))
    }

    /// Make `sid` the owner of `path` and everything under it. `/L` changes
    /// links themselves rather than what they point at; `/C` carries on
    /// past errors.
    pub(super) fn set_owner(path: &Path, sid: &str) {
        if !cfg!(windows) || std::fs::symlink_metadata(path).is_err() {
            return;
        }
        let owner = format!("*{sid}");
        let _ = run("icacls", &[&plain_path(path), "/setowner", &owner, "/T", "/C", "/L", "/Q"]);
    }

    /// The account's profile folder (`C:\Users\ana`), from
    /// `reg query "HKLM\…\ProfileList\<SID>" /v ProfileImagePath`.
    pub(super) fn profile_folder(sid: &str) -> Option<PathBuf> {
        if !cfg!(windows) {
            return None;
        }
        let key = format!(r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\{sid}");
        let out = run("reg", &["query", &key, "/v", "ProfileImagePath"])?;
        let p = parse_profile_path(&out, |v| std::env::var(v).ok())?;
        p.is_dir().then_some(p)
    }

    /// The value of `ProfileImagePath` from `reg query` output, with
    /// `%VARIABLES%` (as in `%SystemDrive%\Users\ana`) expanded by `env`.
    pub(super) fn parse_profile_path(text: &str, env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
        let line = text.lines().find(|l| l.trim_start().starts_with("ProfileImagePath"))?;
        let (_, value) = line.split_once("REG_EXPAND_SZ").or_else(|| line.split_once("REG_SZ"))?;
        let value = value.trim();
        let mut out = String::new();
        let mut rest = value;
        while let Some(i) = rest.find('%') {
            out.push_str(&rest[..i]);
            let after = &rest[i + 1..];
            match after.find('%') {
                Some(j) if j > 0 => {
                    out.push_str(&env(&after[..j])?);
                    rest = &after[j + 1..];
                }
                _ => {
                    out.push('%');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        (!out.is_empty()).then(|| PathBuf::from(out))
    }
}

#[cfg(unix)]
fn owner(m: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    Some(m.uid())
}

#[cfg(not(unix))]
fn owner(_: &std::fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
fn hand_over_as(path: &Path, uid: u32, gid: u32) {
    let m = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => {
            log::warn!("hand over {path:?}: can't look at it: {e}");
            return;
        }
    };
    if let Err(e) = std::os::unix::fs::lchown(path, Some(uid), Some(gid)) {
        log::warn!("hand over {path:?} to {uid}:{gid}: {e} (os error {:?})", e.raw_os_error());
    }
    if m.is_dir() {
        match std::fs::read_dir(path) {
            Ok(rd) => {
                for e in rd {
                    match e {
                        Ok(e) => hand_over_as(&e.path(), uid, gid),
                        Err(e) => log::warn!("hand over: listing {path:?}: {e}"),
                    }
                }
            }
            Err(e) => log::warn!("hand over: can't list {path:?}: {e}"),
        }
    }
}

#[cfg(not(unix))]
fn hand_over_as(_: &Path, _: u32, _: u32) {}

/// A line of `/etc/passwd` for `uid`: (gid, home).
fn passwd(uid: u32) -> Option<(u32, PathBuf)> {
    let text = std::fs::read_to_string("/etc/passwd").ok()?;
    parse_passwd(&text, uid)
}

pub(crate) fn parse_passwd(text: &str, uid: u32) -> Option<(u32, PathBuf)> {
    text.lines().filter(|l| !l.starts_with('#')).find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        match f[..] {
            [_, _, u, g, _, home, ..] if u.parse() == Ok(uid) => Some((g.parse().ok()?, PathBuf::from(home))),
            _ => None,
        }
    })
}

/// `id -g <uid>` works where users aren't in `/etc/passwd` (macOS).
fn id_query(flag: &str, uid: u32) -> Option<String> {
    let out = foundling_sys::command("id").arg(flag).arg(uid.to_string()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn lookup_gid(uid: u32) -> Option<u32> {
    passwd(uid).map(|(g, _)| g).or_else(|| id_query("-g", uid)?.parse().ok())
}

fn lookup_home(uid: u32) -> Option<PathBuf> {
    passwd(uid)
        .map(|(_, h)| h)
        .or_else(|| Some(PathBuf::from("/Users").join(id_query("-nu", uid)?)))
        .filter(|h| h.is_dir())
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn me() -> u32 {
        std::fs::metadata(std::env::current_dir().unwrap()).unwrap().uid()
    }

    #[test]
    fn unrestricted_allows_everything() {
        let c = Caller::Unrestricted;
        assert!(c.may_read(Path::new("/etc/shadow")).is_ok());
        assert!(c.may_write_in(Path::new("/etc"), &[]).is_ok());
    }

    #[test]
    fn reads_only_own_images_and_listed_drives() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("card.img");
        std::fs::write(&img, [0u8; 512]).unwrap();
        let uid = std::fs::metadata(&img).unwrap().uid();
        let mine = Caller::User { uid, gid: 0, home: None };
        assert!(mine.may_read(&img).is_ok());
        // Someone else's file (root's), a folder, a missing file.
        assert_eq!(mine.may_read(Path::new("/etc/passwd")), Err(NOT_YOURS_TO_READ));
        assert_eq!(mine.may_read(dir.path()), Err(NOT_YOURS_TO_READ));
        assert_eq!(mine.may_read(&dir.path().join("nope")), Err(NOT_YOURS_TO_READ));
        // A link to someone else's file is judged by what it points at.
        let link = dir.path().join("link.img");
        std::os::unix::fs::symlink("/etc/passwd", &link).unwrap();
        assert_eq!(mine.may_read(&link), Err(NOT_YOURS_TO_READ));
        // A device node that isn't in the drive list.
        assert_eq!(mine.may_read(Path::new("/dev/null")), Err(NOT_YOURS_TO_READ));
        // Another user can't read my image.
        let other = Caller::User { uid: uid + 1, gid: 0, home: None };
        assert_eq!(other.may_read(&img), Err(NOT_YOURS_TO_READ));
    }

    #[test]
    fn writes_only_into_own_folders_or_offered_targets() {
        let dir = tempfile::tempdir().unwrap();
        let mine = Caller::User { uid: me(), gid: 0, home: None };
        assert!(mine.may_write_in(dir.path(), &[]).is_ok());
        assert_eq!(mine.may_write_in(Path::new("/etc"), &[]), Err(NOT_YOURS_TO_WRITE));
        assert!(mine.may_write_in(Path::new("/etc"), &[PathBuf::from("/etc")]).is_ok());
        // Image files: new ones in my folder, or my existing ones.
        assert!(mine.may_write_file(&dir.path().join("new.img"), &[]).is_ok());
        std::fs::write(dir.path().join("old.img"), b"x").unwrap();
        assert!(mine.may_write_file(&dir.path().join("old.img"), &[]).is_ok());
        assert_eq!(mine.may_write_file(Path::new("/etc/new.img"), &[]), Err(NOT_YOURS_TO_WRITE));
        // A link planted where the image goes is refused.
        let link = dir.path().join("planted.img");
        std::os::unix::fs::symlink("/etc/passwd", &link).unwrap();
        assert_eq!(mine.may_write_file(&link, &[]), Err(NOT_YOURS_TO_WRITE));
    }

    #[test]
    fn user_sids() {
        assert!(is_user_sid("S-1-5-21-1004336348-1177238915-682003330-1001"));
        assert!(is_user_sid("S-1-12-1-3053134781-1236154105-1428373905-3401290271"));
        for bad in [
            "S-1-5-18",
            "S-1-5-32-544",
            "S-1-5-21-",
            "S-1-5-21-12-",
            "S-1-5-21-1 2-3",
            "S-1-5-21-1-2;rm",
            "--for-sid",
            "",
        ] {
            assert!(!is_user_sid(bad), "{bad}");
        }
        // Not usable off Windows, and never for a system account.
        assert!(Caller::for_sid("S-1-5-18").is_none());
    }

    #[test]
    fn windows_paths_and_profiles() {
        use windows::{parse_profile_path, plain_path};
        assert_eq!(plain_path(Path::new(r"\\?\C:\Users\ana")), r"C:\Users\ana");
        assert_eq!(plain_path(Path::new(r"\\?\UNC\nas\photos")), r"\\nas\photos");
        assert_eq!(plain_path(Path::new(r"D:\x")), r"D:\x");
        let out = "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\ProfileList\\\
                   S-1-5-21-1004336348-1177238915-682003330-1001\r\n    \
                   ProfileImagePath    REG_EXPAND_SZ    C:\\Users\\ana\r\n\r\n";
        assert_eq!(parse_profile_path(out, |_| None), Some(PathBuf::from(r"C:\Users\ana")));
        let env = |v: &str| (v == "SystemDrive").then(|| "D:".to_string());
        let expand = "    ProfileImagePath    REG_EXPAND_SZ    %SystemDrive%\\Users\\Ana Lopez\r\n";
        assert_eq!(parse_profile_path(expand, env), Some(PathBuf::from(r"D:\Users\Ana Lopez")));
        assert_eq!(parse_profile_path("    ProfileImagePath    REG_EXPAND_SZ    %Nope%\\x", env), None);
        assert_eq!(parse_profile_path("ERROR: The system was unable to find the specified registry key", env), None);
    }

    #[test]
    fn accounts_are_fenced_too() {
        // Off Windows no owner can be read, so an account caller is
        // refused everything but offered targets: the fence fails closed.
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("card.img");
        std::fs::write(&img, b"x").unwrap();
        let c = Caller::Account { sid: "S-1-5-21-1-2-3-1001".into(), home: None };
        assert!(c.is_restricted());
        assert_eq!(c.may_read(&img), Err(NOT_YOURS_TO_READ));
        assert_eq!(c.may_write_in(dir.path(), &[]), Err(NOT_YOURS_TO_WRITE));
        assert!(c.may_write_in(dir.path(), &[dir.path().to_path_buf()]).is_ok());
        c.hand_over(&img); // does nothing here, and must not fail
    }

    #[test]
    fn passwd_lines() {
        let text = "# comment\nroot:x:0:0:root:/root:/bin/bash\nana:x:1000:1001:Ana:/home/ana:/bin/zsh\n";
        assert_eq!(parse_passwd(text, 1000), Some((1001, PathBuf::from("/home/ana"))));
        assert_eq!(parse_passwd(text, 0), Some((0, PathBuf::from("/root"))));
        assert_eq!(parse_passwd(text, 5), None);
    }
}
