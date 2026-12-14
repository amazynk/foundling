//! Disk image containers and virtual machine disks, read as the disk inside.
//!
//! People recover from more than raw copies: a virtual machine's disk
//! (VHD, VHDX, VMDK, QCOW2, VDI), a lab image (E01/Ex01), a Mac disk image
//! (DMG, `.sparseimage`, `.sparsebundle`) or a raw copy split into pieces
//! (`.001`, `.002`, …). [`open`] recognises them by their content (split raw
//! images by name, since raw data has no header) and returns the **guest
//! disk** as an ordinary read-only [`BlockSource`], so discovery, partitions,
//! file systems and carving work on it unchanged.
//!
//! - **Holes read as zeros**, and the source says so
//!   ([`BlockSource::known_zeros`]): the blank check and carving skip them.
//! - **Differencing disks and backing files** are followed when the parent
//!   sits next to the child, found by the file name the child stores (its
//!   folders are ignored: only the child's own folder is looked in). A VDI
//!   stores only its parent's UUID: the `.vdi` with that UUID is looked for
//!   in the child's folder and one folder up. A parent that isn't there is
//!   named in the error.
//! - **Damaged container data** (a bad table entry, a chunk that won't
//!   decompress, a truncated file) fails only the reads that need it, with
//!   [`ReadError::Io`](foundling_block::ReadError::Io) (`InvalidData`) at the guest offset, so Foundling's
//!   usual unreadable-area handling applies. Nothing panics.
//! - **Budgets.** Every table, descriptor and compressed chunk has an explicit
//!   size limit, kept from the readers this crate is adapted from.
//!
//! Parts of the format readers are adapted from binal (MIT licence); see
//! `docs/THIRD-PARTY.md`.

use std::fmt;
use std::path::{Path, PathBuf};

use foundling_block::{BlockSource, FileSource, SharedSource};

mod aff;
mod aff4;
mod cache;
mod disk;
mod ewf;
mod parallels;
mod qcow2;
mod qed;
mod sparse;
mod split;
mod udif;
mod util;
mod vdi;
mod vhd;
mod vhdx;
mod vmdk;

/// The container formats Foundling opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Format {
    /// Microsoft Virtual PC / Hyper-V `.vhd` (fixed, dynamic, differencing).
    Vhd,
    /// Hyper-V `.vhdx` (fixed, dynamic, differencing).
    Vhdx,
    /// VMware `.vmdk` (sparse, stream-optimized, flat, split, snapshots).
    Vmdk,
    /// QEMU `.qcow2` (with backing files, compressed clusters).
    Qcow2,
    /// QEMU's original `.qcow` (version 1).
    Qcow,
    /// QEMU Enhanced Disk `.qed`.
    Qed,
    /// Parallels `.hdd` / `.hds`.
    Parallels,
    /// Advanced Forensic Format `.aff` / `.afd` / `.afm`.
    Aff,
    /// AFF4 `.aff4` disk images.
    Aff4,
    /// VirtualBox `.vdi` (fixed, dynamic, differencing).
    Vdi,
    /// Expert Witness `.E01` / `.Ex01` (and `.s01`), all segments.
    Ewf,
    /// Apple `.dmg` (UDIF: raw, zlib, bzip2, ADC, LZFSE, LZMA chunks).
    Dmg,
    /// Apple `.sparseimage`.
    SparseImage,
    /// Apple `.sparsebundle` (a folder of bands).
    SparseBundle,
    /// A raw image split into numbered pieces (`.001`, `.002`, …).
    SplitRaw,
}

impl Format {
    /// The name people know it by.
    pub fn name(self) -> &'static str {
        match self {
            Self::Vhd => "VHD",
            Self::Vhdx => "VHDX",
            Self::Vmdk => "VMDK",
            Self::Qcow2 => "QCOW2",
            Self::Qcow => "QCOW",
            Self::Qed => "QED",
            Self::Parallels => "Parallels",
            Self::Aff => "AFF",
            Self::Aff4 => "AFF4",
            Self::Vdi => "VDI",
            Self::Ewf => "E01",
            Self::Dmg => "DMG",
            Self::SparseImage => "sparse image",
            Self::SparseBundle => "sparse bundle",
            Self::SplitRaw => "split raw image",
        }
    }

    /// A virtual machine's disk (as opposed to a disk image).
    pub fn is_virtual_machine_disk(self) -> bool {
        matches!(
            self,
            Self::Vhd | Self::Vhdx | Self::Vmdk | Self::Qcow2 | Self::Qcow | Self::Qed | Self::Parallels | Self::Vdi
        )
    }
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What was opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerInfo {
    pub format: Format,
    /// The kind within the format, e.g. "dynamic", "streamOptimized",
    /// "UDZO (zlib)", "Ex01, 2 segments".
    pub variant: String,
    /// Size of the guest disk in bytes.
    pub disk_size: u64,
    /// The guest disk's logical sector size.
    pub sector_size: u32,
    /// Every file read: this one, then its segments, extents and parents.
    pub files: Vec<PathBuf>,
    /// One line per layer, newest first ("child.vhd: differencing VHD").
    pub chain: Vec<String>,
    /// Anything worth knowing (a dirty image, snapshots not read, …).
    pub notes: Vec<String>,
}

impl ContainerInfo {
    /// "VMDK (streamOptimized), 64 MiB disk".
    pub fn summary(&self) -> String {
        format!("{} ({}), {} disk", self.format, self.variant, util::human(self.disk_size))
    }
}

/// A container opened as its guest disk.
#[derive(Debug, Clone)]
pub struct Opened {
    /// The guest disk, read-only.
    pub source: SharedSource,
    pub info: ContainerInfo,
}

/// A check run on every other file a container makes Foundling read
/// (segments, extents, parents, bands) before it's opened. The privileged
/// helper uses it to stay inside the person's own rights.
pub type FileCheck<'a> = &'a (dyn Fn(&Path) -> Result<(), String> + Sync);

/// How to open.
#[derive(Clone, Copy, Default)]
pub struct OpenOptions<'a> {
    /// Called for each companion file before it's opened. `None` allows all.
    pub check: Option<FileCheck<'a>>,
}

impl fmt::Debug for OpenOptions<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenOptions").field("check", &self.check.is_some()).finish()
    }
}

/// Why a container couldn't be opened. Every message is meant for the
/// person using Foundling, in plain words.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A kind or feature Foundling doesn't read (yet), e.g. an encrypted DMG.
    #[error("{0}")]
    Unsupported(String),
    /// The container's own records are damaged beyond use.
    #[error("{0}")]
    Damaged(String),
    /// A file it needs (a parent disk, a segment, an extent) isn't there.
    #[error("{what} needs {missing}, which isn't in the same folder ({dir}). Put it next to {what} and try again.")]
    Missing { what: String, missing: String, dir: String },
    /// A companion file the check refused.
    #[error("{0}")]
    NotAllowed(String),
    #[error("can't read {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl Error {
    /// What kind of trouble, for the log (the message itself names files,
    /// which are the person's own).
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Unsupported(_) => "unsupported version or feature",
            Self::Damaged(_) => "damaged (bad signature, checksum or sizes in its records)",
            Self::Missing { .. } => "a file it needs is missing",
            Self::NotAllowed(_) => "a file it needs was refused",
            Self::Io { .. } => "unreadable",
        }
    }
}

/// Which container `path` is, by its content (and, for split raw images, its
/// name), or `None` for a plain file or device. Reads a few KiB (and a ZIP's
/// directory, to look for AFF4).
pub fn detect(path: &Path) -> Option<Format> {
    if path.is_dir() {
        if parallels::is_bundle(path) {
            return Some(Format::Parallels);
        }
        if aff::is_afd(path) {
            return Some(Format::Aff);
        }
        return sparse::is_bundle(path).then_some(Format::SparseBundle);
    }
    let file = FileSource::open(path).ok()?;
    sniff(path, &file).ok().flatten()
}

/// Open `path` as the disk inside it. `Ok(None)`: it isn't a container
/// (a raw image or a device): open it as a plain file.
pub fn open(path: &Path, opts: &OpenOptions<'_>) -> Result<Option<Opened>, Error> {
    let mut ctx = Ctx::new(*opts);
    let layer = match ctx.open_any(path, None) {
        Ok(Some(layer)) => layer,
        Ok(None) => {
            log::debug!("container: no container signature in {}; reading it as a raw image", path.display());
            return Ok(None);
        }
        Err(e) => {
            let what = ctx.format.map_or("disk image", Format::name);
            log::info!("container: the {what} couldn't be opened: {} ({} layers in)", e.reason(), ctx.chain.len());
            log::debug!("container: {}: {e}", path.display());
            return Err(e);
        }
    };
    let info = ContainerInfo {
        format: layer.format,
        variant: layer.variant,
        disk_size: layer.source.len(),
        sector_size: layer.source.sector_size(),
        files: ctx.files,
        chain: ctx.chain,
        notes: ctx.notes,
    };
    log::info!("container {}: {}", path.display(), info.summary());
    for c in &info.chain {
        log::info!("container layer: {c}");
    }
    for n in &info.notes {
        log::warn!("container note: {n}");
    }
    if info.files.len() > 1 {
        log::info!("container files: {:?}", info.files);
    }
    Ok(Some(Opened { source: layer.source, info }))
}

/// Open `path` as a container if it is one, else as a plain file, as
/// `FileSource::open` would.
pub fn open_or_raw(path: &Path, opts: &OpenOptions<'_>) -> Result<(SharedSource, Option<ContainerInfo>), Error> {
    match open(path, opts)? {
        Some(o) => Ok((o.source, Some(o.info))),
        None => {
            let f = FileSource::open(path).map_err(|source| Error::Io { path: path.to_path_buf(), source })?;
            Ok((std::sync::Arc::new(f), None))
        }
    }
}

/// The file extensions of the formats here, for an "Open…" dialog's
/// filter (lowercase, no dot). Raw images (`img`, `dd`, `raw`, `bin`,
/// `iso`) are listed too.
pub const EXTENSIONS: &[&str] = &[
    "img",
    "dd",
    "raw",
    "bin",
    "iso",
    "000",
    "001",
    "vhd",
    "avhd",
    "vhdx",
    "avhdx",
    "vmdk",
    "qcow2",
    "qcow",
    "qed",
    "vdi",
    "hdd",
    "hds",
    "e01",
    "ex01",
    "s01",
    "aff",
    "afd",
    "afm",
    "aff4",
    "dmg",
    "sparseimage",
    "sparsebundle",
];

// ------------------------------------------------------------ opening

/// One opened layer.
pub(crate) struct Layer {
    pub source: SharedSource,
    pub format: Format,
    pub variant: String,
}

/// Most layers in one chain (binal's limit).
const MAX_LAYERS: usize = 64;

/// Shared state while opening one container and everything it refers to.
pub(crate) struct Ctx<'a> {
    opts: OpenOptions<'a>,
    pub files: Vec<PathBuf>,
    pub chain: Vec<String>,
    pub notes: Vec<String>,
    depth: usize,
    /// The format of the outermost file, once recognised.
    format: Option<Format>,
}

impl<'a> Ctx<'a> {
    fn new(opts: OpenOptions<'a>) -> Self {
        Self { opts, files: Vec::new(), chain: Vec::new(), notes: Vec::new(), depth: 0, format: None }
    }

    /// Open the container at `path`, or `None` if it has no container signature
    /// (a raw image, which the caller reads as it is).
    fn open_any(&mut self, path: &Path, expect: Option<Format>) -> Result<Option<Layer>, Error> {
        if self.depth >= MAX_LAYERS {
            return Err(Error::Unsupported(format!(
                "{} is the end of a chain of more than {MAX_LAYERS} disks; Foundling stops there.",
                display_name(path)
            )));
        }
        let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if self.files.iter().any(|f| f.canonicalize().is_ok_and(|g| g == canon)) {
            return Err(Error::Damaged(format!("{} refers back to itself as its own parent.", display_name(path))));
        }
        if path.is_dir() {
            self.files.push(path.to_path_buf());
            self.depth += 1;
            if sparse::is_bundle(path) {
                return sparse::open_bundle(path, self).map(Some);
            }
            if parallels::is_bundle(path) {
                return parallels::open_bundle(path, self).map(Some);
            }
            if aff::is_afd(path) {
                return aff::open_afd(path, self).map(Some);
            }
            self.files.pop();
            self.depth -= 1;
            return Ok(None);
        }
        let file = if self.depth == 0 { self.open_main(path)? } else { self.open_file(path)? };
        if let Some(e) = refusal(path, &file) {
            return Err(e);
        }
        let Some(format) = sniff(path, &file).map_err(|source| Error::Io { path: path.to_path_buf(), source })? else {
            return Ok(None);
        };
        if let Some(e) = expect
            && e != format
        {
            return Err(Error::Damaged(format!(
                "{} should be a {e} disk (it's the parent of a {e} disk), but it's a {format}.",
                display_name(path)
            )));
        }
        if self.depth == 0 {
            self.files.push(path.to_path_buf());
            self.format = Some(format);
        }
        log::debug!("container: {} has the signature of a {format} (layer {})", display_name(path), self.depth);
        self.depth += 1;
        let layer = match format {
            Format::Vhd => vhd::open(path, file, self)?,
            Format::Vhdx => vhdx::open(path, file, self)?,
            Format::Vmdk => vmdk::open(path, file, self)?,
            Format::Qcow2 | Format::Qcow => qcow2::open(path, file, self)?,
            Format::Vdi => vdi::open(path, file, self)?,
            Format::Ewf => ewf::open(path, file, self)?,
            Format::Dmg => udif::open(path, file, self)?,
            Format::SparseImage => sparse::open_image(path, file, self)?,
            Format::SparseBundle => return Ok(None),
            Format::SplitRaw => split::open(path, file, self)?,
            Format::Qed => qed::open(path, file, self)?,
            Format::Parallels => parallels::open(path, file, self)?,
            Format::Aff => aff::open(path, file, self)?,
            Format::Aff4 => aff4::open(path, file, self)?,
        };
        Ok(Some(layer))
    }

    /// Open a parent (backing) disk of the same format, or of any format
    /// (raw included) when `expect` is `None`.
    pub fn open_parent(&mut self, path: &Path, expect: Option<Format>) -> Result<SharedSource, Error> {
        let depth = self.depth;
        let r = self.open_any(path, expect);
        self.depth = depth;
        match r? {
            Some(l) => Ok(l.source),
            None if expect.is_none() => {
                // A raw backing file (QCOW2 allows it). `open_any` already
                // checked and listed it.
                let f = FileSource::open(path).map_err(|source| Error::Io { path: path.to_path_buf(), source })?;
                self.chain.push(format!("{}: raw image", display_name(path)));
                Ok(std::sync::Arc::new(f))
            }
            None => Err(Error::Damaged(format!(
                "{} should be a {} disk, but it isn't one.",
                display_name(path),
                expect.map(Format::name).unwrap_or("container")
            ))),
        }
    }

    /// The main file, which the caller already chose (and checked).
    fn open_main(&mut self, path: &Path) -> Result<FileSource, Error> {
        FileSource::open(path).map_err(|source| Error::Io { path: path.to_path_buf(), source })
    }

    /// Whether a companion file may be read: a regular file (not a link),
    /// passed by the check. Run before even peeking at it.
    pub fn allowed(&self, path: &Path) -> Result<(), Error> {
        let meta = std::fs::symlink_metadata(path).map_err(|source| Error::Io { path: path.to_path_buf(), source })?;
        if !meta.is_file() {
            return Err(Error::NotAllowed(format!(
                "{} isn't a plain file (it may be a link), so Foundling won't read it as part of this disk.",
                path.display()
            )));
        }
        if let Some(check) = self.opts.check {
            check(path).map_err(Error::NotAllowed)?;
        }
        Ok(())
    }

    /// A companion file: a regular file (not a link), passed by the check.
    pub fn open_file(&mut self, path: &Path) -> Result<FileSource, Error> {
        self.allowed(path)?;
        let f = FileSource::open(path).map_err(|source| Error::Io { path: path.to_path_buf(), source })?;
        self.files.push(path.to_path_buf());
        Ok(f)
    }

    /// The file a container names (`stored`, possibly with folders from the
    /// computer that made it), looked for in `beside`'s own folder only.
    pub fn sibling(beside: &Path, stored: &str) -> Option<PathBuf> {
        let name = stored.trim().trim_end_matches('\0').rsplit(['/', '\\']).next()?.trim();
        // `file:` URLs (Mac locators) and drive letters leave just the name.
        if name.is_empty() || name == "." || name == ".." || name.contains(':') {
            return None;
        }
        Some(beside.parent().unwrap_or(Path::new(".")).join(name))
    }

    /// Find a parent by the names the child stores (first match wins).
    pub fn find(&self, child: &Path, names: &[String], what: &str) -> Result<PathBuf, Error> {
        for n in names {
            if let Some(p) = Self::sibling(child, n)
                && p.exists()
            {
                return Ok(p);
            }
        }
        let missing = names.iter().find_map(|n| n.trim().rsplit(['/', '\\']).next().filter(|s| !s.is_empty()));
        Err(Error::Missing {
            what: display_name(child),
            missing: match missing {
                Some(m) => format!("its {what} \"{m}\""),
                None => format!("its {what}"),
            },
            dir: child.parent().map(|d| d.display().to_string()).unwrap_or_default(),
        })
    }

    pub fn note(&mut self, n: impl Into<String>) {
        self.notes.push(n.into());
    }
}

/// The file name alone, for messages.
pub(crate) fn display_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

/// Containers recognised but not read, with what to do instead.
fn refusal(path: &Path, file: &FileSource) -> Option<Error> {
    let name = display_name(path);
    let mut head = [0u8; 8];
    let _ = file.read_at(0, &mut head);
    if &head == b"MComprHD" {
        return Some(Error::Unsupported(format!(
            "{name} is a MAME CHD image, which Foundling can't read yet. Turn it into a plain image with \
             `chdman extracthd -i {name} -o disk.img` and open that."
        )));
    }
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("vhds")) {
        return Some(Error::Unsupported(format!(
            "{name} is a Hyper-V VHD Set, which only lists the disk's files. Open the newest .avhdx (or the .vhdx) \
             file next to it instead."
        )));
    }
    None
}

/// Recognise the format from the first and last bytes (and the name, for
/// split raw images).
fn sniff(path: &Path, file: &FileSource) -> std::io::Result<Option<Format>> {
    let len = file.len();
    let mut head = vec![0u8; len.min(4096) as usize];
    file.read_at(0, &mut head).map_err(std::io::Error::other)?;
    let mut tail = [0u8; 512];
    let tail_ok = len >= 512 && file.read_at(len - 512, &mut tail).is_ok();
    let at = |b: &[u8], o: usize, m: &[u8]| b.get(o..o + m.len()) == Some(m);
    let f = if at(&head, 0, b"vhdxfile") {
        Some(Format::Vhdx)
    } else if at(&head, 0, b"KDMV") || at(&head, 0, b"COWD") || vmdk::is_descriptor(&head) {
        Some(Format::Vmdk)
    } else if at(&head, 0, b"QFI\xfb") {
        Some(if at(&head, 4, &1u32.to_be_bytes()) { Format::Qcow } else { Format::Qcow2 })
    } else if at(&head, 0, aff::MAGIC) {
        Some(Format::Aff)
    } else if at(&head, 0, b"QED\0") {
        Some(Format::Qed)
    } else if at(&head, 0, parallels::MAGIC_OLD) || at(&head, 0, parallels::MAGIC_NEW) {
        Some(Format::Parallels)
    } else if at(&head, 0x40, &0xBEDA_107Fu32.to_le_bytes()) {
        Some(Format::Vdi)
    } else if at(&head, 0, ewf::SIGNATURE)
        || at(&head, 0, ewf::SIGNATURE2)
        || at(&head, 0, b"LVF\x09\x0d\x0a\xff\0")
        || at(&head, 0, b"LEF2\r\n\x81\0")
    {
        Some(Format::Ewf)
    } else if at(&head, 0, b"sprs") {
        Some(Format::SparseImage)
    } else if at(&head, 0, b"encrcdsa") || (tail_ok && at(&tail, 512 - 8, b"cdsaencr")) {
        Some(Format::Dmg)
    } else if tail_ok && at(&tail, 0, b"conectix") {
        Some(Format::Vhd)
    } else if tail_ok && at(&tail, 0, b"koly") {
        Some(Format::Dmg)
    } else if at(&head, 0, b"conectix") && len >= 1024 {
        // A dynamic VHD whose footer at the end is gone: still a VHD.
        Some(Format::Vhd)
    } else if at(&head, 0, b"PK\x03\x04") && aff4::is_aff4(file) {
        Some(Format::Aff4)
    } else if split::is_split(path) {
        Some(Format::SplitRaw)
    } else {
        None
    };
    Ok(f)
}

#[cfg(test)]
mod tests;
