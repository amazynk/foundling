//! Apple sparse disk images: `.sparseimage` (one file of bands with a band
//! table in its header) and `.sparsebundle` (a folder of band files).
//! Bands that were never written read as zeros.
//!
//! Adapted from binal (`src/formats/disk_image/sparseimage_reader.rs` and
//! `sparsebundle_reader.rs`), Copyright (c) 2026 the binal authors, used under
//! the MIT licence (see `docs/THIRD-PARTY.md`). As in binal, sparseimages whose
//! header continues elsewhere (an unvalidated extension) and encrypted or
//! unknown-version bundles are refused.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use foundling_block::{BlockSource, FileSource, ReadError};

use crate::disk::{Disk, Files, Map, Piece, damaged};
use crate::util::{be32, be64, human};
use crate::{Ctx, Error, Format, Layer, display_name};

const SECTOR: u64 = 512;
const HEADER: u64 = 4096;
const TABLE_AT: usize = 64;
const TABLE_ENTRIES: usize = (HEADER as usize - TABLE_AT) / 4;
const MAX_INFO_PLIST: u64 = 1 << 20;
const MAX_BANDS: usize = 262_144;
const MIN_BAND: u64 = 1 << 20;
const MAX_BAND: u64 = 8 << 30;
const OPEN_BANDS: usize = 64;

pub(crate) fn open_image(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let bad = |m: &str| Error::Damaged(format!("{name} is a sparse disk image, but {m}."));
    let mut h = vec![0u8; HEADER as usize];
    file.read_at(0, &mut h).map_err(|_| bad("its header is cut short"))?;
    let version = be32(&h, 4);
    if version != 3 {
        return Err(Error::Unsupported(format!(
            "{name} is a sparse image of a version Foundling doesn't know ({version})."
        )));
    }
    if be64(&h, 20) != 0 {
        return Err(Error::Unsupported(format!(
            "{name} is a sparse image whose band table continues past its header, which Foundling can't read yet. \
             Convert it with Disk Utility (or `hdiutil convert -format UDRW`) first."
        )));
    }
    let band = u64::from(be32(&h, 8)) * SECTOR;
    let sectors = be64(&h, 28);
    if band == 0 || sectors == 0 {
        return Err(bad("its geometry makes no sense"));
    }
    let size = sectors * SECTOR;
    let logical = size.div_ceil(band);
    let mut bands = BTreeMap::new();
    for slot in 0..TABLE_ENTRIES {
        let v = u64::from(be32(&h, TABLE_AT + slot * 4));
        if v == 0 {
            continue;
        }
        let b = v - 1;
        if b >= logical {
            return Err(bad("its band table points past the disk"));
        }
        if bands.insert(b, HEADER + slot as u64 * band).is_some() {
            return Err(bad("its band table lists a band twice"));
        }
    }
    log::info!("{name}: sparseimage, {} in bands of {}, {} stored", human(size), human(band), bands.len());
    ctx.chain.push(format!("{name}: sparse image, {}", human(size)));
    let files = Arc::new(Files::one(path.to_path_buf(), file));
    let map = ImageMap { size, band, bands, file_len: files.len_of(0) };
    let disk =
        Disk { name: path.display().to_string(), len: size, sector: 512, files, map: Box::new(map), parent: None };
    Ok(Layer { source: Arc::new(disk), format: Format::SparseImage, variant: "sparseimage".into() })
}

#[derive(Debug)]
struct ImageMap {
    size: u64,
    band: u64,
    /// Logical band → file offset.
    bands: BTreeMap<u64, u64>,
    file_len: u64,
}

impl Map for ImageMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let b = offset / self.band;
        let within = offset % self.band;
        let left = want.min(self.band - within).min(self.size - offset);
        Ok(match self.bands.get(&b) {
            None => Piece::Zero(left),
            // The last stored band may end early: the rest was never written.
            Some(&at) if at + within >= self.file_len => Piece::Zero(left),
            Some(&at) => Piece::Stored { file: 0, pos: at + within, len: left.min(self.file_len - at - within) },
        })
    }
}

// ------------------------------------------------------------ bundles

/// A value from a small XML property list.
fn plist_value(xml: &str, key: &str) -> Option<String> {
    let k = xml.find(&format!("<key>{key}</key>"))?;
    let rest = &xml[k + key.len() + 11..];
    let a = rest.find('>')? + 1;
    let b = rest[a..].find('<')? + a;
    Some(rest[a..b].trim().to_string())
}

fn info(dir: &Path) -> Option<(String, PathBuf)> {
    for n in ["Info.plist", "Info.bckup"] {
        let p = dir.join(n);
        let Ok(m) = std::fs::symlink_metadata(&p) else { continue };
        if !m.is_file() || m.len() > MAX_INFO_PLIST {
            continue;
        }
        if let Ok(t) = std::fs::read_to_string(&p) {
            return Some((t, p));
        }
    }
    None
}

/// Whether `dir` is a sparse bundle.
pub(crate) fn is_bundle(dir: &Path) -> bool {
    info(dir).is_some_and(|(t, _)| t.contains("com.apple.diskimage.sparsebundle"))
}

pub(crate) fn open_bundle(dir: &Path, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(dir);
    let bad = |m: &str| Error::Damaged(format!("{name} is a sparse bundle, but {m}."));
    let root_ok = std::fs::symlink_metadata(dir).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir());
    if !root_ok {
        return Err(Error::NotAllowed(format!("{name} isn't a plain folder, so Foundling won't read it.")));
    }
    let (xml, info_path) = info(dir).ok_or_else(|| bad("its Info.plist is missing"))?;
    if !std::fs::symlink_metadata(&info_path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file()) {
        return Err(Error::NotAllowed(format!("Info.plist in {name} isn't a plain file, so Foundling won't read it.")));
    }
    // The person must be allowed to read the bundle: its Info.plist stands for it.
    let _ = ctx.open_file(&info_path)?;
    let owner = owner_of(&info_path);
    if plist_value(&xml, "bundle-backingstore-version").as_deref() != Some("1") {
        return Err(Error::Unsupported(format!("{name} is a sparse bundle of a version Foundling doesn't know.")));
    }
    if dir.join("token").symlink_metadata().is_ok_and(|m| m.len() > 0) || xml.contains("encrypted") {
        return Err(Error::Unsupported(format!(
            "{name} is an encrypted sparse bundle. Open it on a Mac with its password, then copy the files out."
        )));
    }
    let size: u64 = plist_value(&xml, "size").and_then(|v| v.parse().ok()).ok_or_else(|| bad("its size is missing"))?;
    let band: u64 =
        plist_value(&xml, "band-size").and_then(|v| v.parse().ok()).ok_or_else(|| bad("its band size is missing"))?;
    if !(MIN_BAND..=MAX_BAND).contains(&band) || !band.is_multiple_of(SECTOR) || size == 0 {
        return Err(bad("its geometry makes no sense"));
    }
    let logical = size.div_ceil(band);
    let bands_dir = dir.join("bands");
    let bands_ok = std::fs::symlink_metadata(&bands_dir).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
        && owner_of(&bands_dir) == owner;
    if !bands_ok {
        return Err(Error::NotAllowed(format!(
            "bands in {name} isn't a plain folder of the same owner, so Foundling won't read it."
        )));
    }
    let mut bands = HashMap::new();
    let rd = std::fs::read_dir(&bands_dir).map_err(|_| bad("its bands folder is missing"))?;
    for (n, e) in rd.flatten().enumerate() {
        if n >= MAX_BANDS {
            return Err(Error::Unsupported(format!("{name} has more band files than Foundling reads.")));
        }
        let fname = e.file_name().to_string_lossy().into_owned();
        let Ok(i) = u64::from_str_radix(&fname, 16) else { continue };
        if fname != format!("{i:x}") || i >= logical {
            continue;
        }
        let p = e.path();
        let ok = std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) && owner_of(&p) == owner;
        if !ok {
            return Err(Error::NotAllowed(format!(
                "{} in {name} isn't a plain file of the same owner, so Foundling won't read it.",
                display_name(&p)
            )));
        }
        bands.insert(i, p);
    }
    log::info!("{name}: sparsebundle, {} in bands of {}, {} stored", human(size), human(band), bands.len());
    ctx.chain.push(format!("{name}: sparse bundle, {}", human(size)));
    let map = BundleMap { size, band, bands, open: Mutex::new(HashMap::new()) };
    let disk = Disk {
        name: dir.display().to_string(),
        len: size,
        sector: 512,
        files: Arc::new(Files::default()),
        map: Box::new(map),
        parent: None,
    };
    Ok(Layer { source: Arc::new(disk), format: Format::SparseBundle, variant: "sparsebundle".into() })
}

#[cfg(unix)]
fn owner_of(p: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(p).ok().map(|m| m.uid())
}

#[cfg(not(unix))]
fn owner_of(_: &Path) -> Option<u32> {
    None
}

#[derive(Debug)]
struct BundleMap {
    size: u64,
    band: u64,
    bands: HashMap<u64, PathBuf>,
    open: Mutex<HashMap<u64, Arc<FileSource>>>,
}

impl BundleMap {
    fn band_file(&self, b: u64, p: &Path, guest: u64) -> Result<Arc<FileSource>, ReadError> {
        let mut open = self.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(f) = open.get(&b) {
            return Ok(f.clone());
        }
        let f = Arc::new(FileSource::open(p).map_err(|source| ReadError::Io { offset: guest, source })?);
        if open.len() >= OPEN_BANDS {
            open.clear();
        }
        open.insert(b, f.clone());
        Ok(f)
    }
}

impl Map for BundleMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let b = offset / self.band;
        let within = offset % self.band;
        let left = want.min(self.band - within).min(self.size - offset).min(16 << 20);
        let Some(p) = self.bands.get(&b) else { return Ok(Piece::Zero(left)) };
        let f = self.band_file(b, p, offset)?;
        // A short band: the rest was never written.
        if within >= f.len() {
            return Ok(Piece::Zero(left));
        }
        let n = left.min(f.len() - within);
        let mut v = vec![0u8; n as usize];
        f.read_at(within, &mut v).map_err(|e| match e {
            ReadError::BadSector { .. } => ReadError::BadSector { offset },
            other => damaged(offset, format!("band {b:x} can't be read: {other}")),
        })?;
        Ok(Piece::Bytes { data: v.into(), start: 0, len: n })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn bundle_rejects_symlinked_bands_folder() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let bundle = dir.path().join("disk.sparsebundle");
        let real_bands = dir.path().join("real_bands");
        std::fs::create_dir(&bundle)?;
        std::fs::create_dir(&real_bands)?;
        let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
<key>band-size</key><integer>8388608</integer>
<key>bundle-backingstore-version</key><string>1</string>
<key>diskimage-bundle-type</key><string>com.apple.diskimage.sparsebundle</string>
<key>size</key><integer>16777216</integer>
</dict></plist>"#;
        std::fs::write(bundle.join("Info.plist"), plist)?;
        std::os::unix::fs::symlink(&real_bands, bundle.join("bands"))?;
        let mut ctx = Ctx::new(crate::OpenOptions::default());
        let res = open_bundle(&bundle, &mut ctx);
        assert!(matches!(res, Err(Error::NotAllowed(_))));
        Ok(())
    }
}
