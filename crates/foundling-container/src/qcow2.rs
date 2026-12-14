//! QEMU QCOW2 (versions 2 and 3): ordinary and extended L2 tables,
//! compressed clusters (DEFLATE or zstd), zero clusters, and backing files.
//!
//! Adapted from binal (`src/formats/virtual_disk/virtual_disk_reader.rs`),
//! Copyright (c) 2026 the binal authors, used under the MIT licence (see
//! `docs/THIRD-PARTY.md`). Unlike binal, the backing file is looked up next
//! to the image by the name it stores.
//!
//! Layout (big-endian): header, L1 table of L2 table offsets, L2 tables of
//! cluster descriptors. Only the current state is read; internal snapshots
//! are left alone.

use std::path::Path;
use std::sync::Arc;

use foundling_block::{BlockSource, FileSource, ReadError, SharedSource};

use crate::cache::Cache;
use crate::disk::{Disk, Files, Map, Piece, damaged};
use crate::util::{be32, be64, human, inflate, unzstd};
use crate::{Ctx, Error, Format, Layer, display_name};

/// Largest L1 table read (32 Mi entries).
const MAX_L1_ENTRIES: u64 = 32 << 20;
const OFFSET_MASK: u64 = 0x00FF_FFFF_FFFF_FE00;

const INCOMPAT_DIRTY: u64 = 1;
const INCOMPAT_CORRUPT: u64 = 2;
const INCOMPAT_EXTERNAL_DATA: u64 = 4;
const INCOMPAT_COMPRESSION: u64 = 8;
const INCOMPAT_EXTENDED_L2: u64 = 16;

pub(crate) fn open(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let bad = |m: &str| Error::Damaged(format!("{name} is a QCOW2 disk, but {m}."));
    let mut h = vec![0u8; 512.min(file.len() as usize)];
    file.read_at(0, &mut h).map_err(|_| bad("its header is cut short"))?;
    let version = be32(&h, 4);
    if version == 1 {
        return open_v1(path, file, ctx);
    }
    if !(2..=3).contains(&version) || h.len() < 72 {
        return Err(Error::Unsupported(format!(
            "{name} is a QCOW2 disk of a version Foundling doesn't know ({version})."
        )));
    }
    let backing_off = be64(&h, 8);
    let backing_len = be32(&h, 16);
    let cluster_bits = be32(&h, 20);
    let size = be64(&h, 24);
    let crypt = be32(&h, 32);
    let l1_size = u64::from(be32(&h, 36));
    let l1_off = be64(&h, 40);
    let snapshots = be32(&h, 60);
    let (incompat, header_len) = if version >= 3 { (be64(&h, 72), be32(&h, 100)) } else { (0, 72) };
    let compression_type = if version >= 3 && header_len > 104 { h.get(104).copied().unwrap_or(0) } else { 0 };
    if !(9..=21).contains(&cluster_bits) {
        return Err(bad(&format!("its cluster size (2^{cluster_bits}) makes no sense")));
    }
    if crypt != 0 {
        return Err(Error::Unsupported(format!(
            "{name} is encrypted (QCOW2 encryption), which Foundling can't open. Decrypt it with qemu-img first."
        )));
    }
    // Header extensions: the external data file's name.
    let mut data_file_name = None;
    if incompat & INCOMPAT_EXTERNAL_DATA != 0 {
        let mut ext = vec![0u8; 4096];
        let at = u64::from(header_len.max(72));
        let have = file.len().saturating_sub(at).min(4096) as usize;
        ext.truncate(have);
        file.read_at(at, &mut ext).map_err(|_| bad("its header extensions are cut short"))?;
        let mut p = 0usize;
        while p + 8 <= ext.len() {
            let (t, l) = (be32(&ext, p), be32(&ext, p + 4) as usize);
            if t == 0 {
                break;
            }
            if t == 0x4441_5441 {
                data_file_name = ext.get(p + 8..p + 8 + l).map(|b| String::from_utf8_lossy(b).into_owned());
            }
            p += 8 + l.div_ceil(8) * 8;
        }
        if data_file_name.is_none() {
            return Err(Error::Unsupported(format!(
                "{name} keeps its data in a separate file, but doesn't say which, so it can't be read."
            )));
        }
    }
    let known =
        INCOMPAT_DIRTY | INCOMPAT_CORRUPT | INCOMPAT_EXTERNAL_DATA | INCOMPAT_COMPRESSION | INCOMPAT_EXTENDED_L2;
    if incompat & !known != 0 {
        return Err(Error::Unsupported(format!("{name} uses a QCOW2 feature Foundling doesn't know.")));
    }
    if incompat & INCOMPAT_COMPRESSION == 0 && compression_type != 0 || compression_type > 1 {
        return Err(Error::Unsupported(format!("{name} uses a compression method Foundling doesn't know.")));
    }
    if incompat & INCOMPAT_DIRTY != 0 {
        ctx.note(format!("{name} wasn't closed cleanly (QCOW2 dirty flag); its data is read as it is."));
    }
    if incompat & INCOMPAT_CORRUPT != 0 {
        ctx.note(format!("QEMU marked {name} as damaged; some parts may not read."));
    }
    if snapshots > 0 {
        ctx.note(format!("{name} has {snapshots} internal snapshots; only its current state is read."));
    }
    let cluster = 1u64 << cluster_bits;
    let extended = incompat & INCOMPAT_EXTENDED_L2 != 0;
    let entry = if extended { 16 } else { 8 };
    let l2_entries = cluster / entry;
    let needed = size.div_ceil(cluster * l2_entries);
    if l1_size < needed {
        return Err(bad("its L1 table is too small for the disk"));
    }
    if l1_size > MAX_L1_ENTRIES {
        return Err(Error::Unsupported(format!("{name}'s L1 table is larger than Foundling reads.")));
    }
    let raw = {
        let mut v = vec![0u8; (needed * 8) as usize];
        file.read_at(l1_off, &mut v).map_err(|_| bad("its L1 table is cut short"))?;
        v
    };
    let l1: Vec<u64> = raw.as_chunks::<8>().0.iter().map(|c| u64::from_be_bytes(*c)).collect();

    // The backing file.
    let backing_name = if backing_off != 0 && backing_len > 0 {
        if backing_len > 1023 {
            return Err(bad("its backing file name is too long"));
        }
        let mut b = vec![0u8; backing_len as usize];
        file.read_at(backing_off, &mut b).map_err(|_| bad("its backing file name is cut short"))?;
        Some(String::from_utf8_lossy(&b).into_owned())
    } else {
        None
    };
    log::info!(
        "{name}: QCOW2 v{version}, {} ({} clusters{}{}), backing {backing_name:?}",
        human(size),
        human(cluster),
        if extended { ", extended L2" } else { "" },
        if compression_type == 1 { ", zstd" } else { "" }
    );
    let parent: Option<SharedSource> = match &backing_name {
        Some(b) => {
            let p = ctx.find(path, std::slice::from_ref(b), "backing file")?;
            Some(ctx.open_parent(&p, None)?)
        }
        None => None,
    };
    let mut list = vec![(path.to_path_buf(), file)];
    if let Some(d) = &data_file_name {
        let p = ctx.find(path, std::slice::from_ref(d), "data file")?;
        let f = ctx.open_file(&p)?;
        list.push((p, f));
    }
    let variant = format!(
        "v{version}{}{}",
        if backing_name.is_some() { ", with a backing file" } else { "" },
        if data_file_name.is_some() { ", external data file" } else { "" }
    );
    ctx.chain.push(format!("{name}: QCOW2 {variant}, {}", human(size)));
    let external = data_file_name.is_some();
    let files = Arc::new(Files::new(list));
    let map = Qcow2Map {
        files: files.clone(),
        size,
        cluster_bits,
        extended,
        zstd: compression_type == 1,
        l1,
        has_parent: parent.is_some(),
        external,
        cache: Cache::new(32 << 20),
    };
    let disk = Disk { name: path.display().to_string(), len: size, sector: 512, files, map: Box::new(map), parent };
    Ok(Layer { source: Arc::new(disk), format: Format::Qcow2, variant })
}

#[derive(Debug)]
struct Qcow2Map {
    files: Arc<Files>,
    size: u64,
    cluster_bits: u32,
    extended: bool,
    zstd: bool,
    l1: Vec<u64>,
    has_parent: bool,
    /// Data clusters live in file 1, at their host offsets.
    external: bool,
    /// L2 tables and decompressed clusters.
    cache: Cache,
}

const L2_KEY: u64 = 1 << 63;

impl Map for Qcow2Map {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let cluster = 1u64 << self.cluster_bits;
        let entry_size = if self.extended { 16 } else { 8 };
        let l2_entries = cluster / entry_size;
        let c = offset >> self.cluster_bits;
        let within = offset & (cluster - 1);
        let left = want.min(cluster - within).min(self.size - offset);
        let absent = if self.has_parent { Piece::Parent(left) } else { Piece::Zero(left) };
        let l1e = self.l1.get((c / l2_entries) as usize).copied().unwrap_or(0);
        let l2_off = l1e & OFFSET_MASK;
        if l2_off == 0 {
            return Ok(absent);
        }
        let l2 = self
            .cache
            .get_or(L2_KEY | l2_off, || self.files.read_vec(0, l2_off, cluster as usize, offset))
            .map_err(|e| damaged(offset, format!("a QCOW2 L2 table can't be read: {e}")))?;
        let at = ((c % l2_entries) * entry_size) as usize;
        let e = be64(&l2, at);
        if e & (1 << 62) != 0 {
            // Compressed: offset in the low bits, then the extra sector count.
            let x = 62 - (self.cluster_bits - 8);
            let host = e & ((1u64 << x) - 1);
            let sectors = (e >> x) & ((1u64 << (62 - x)) - 1);
            let len = (sectors + 1) * 512 - (host & 511);
            let data = self.cache.get_or(host & !L2_KEY, || {
                let packed =
                    self.files.read_vec(0, host, len.min(2 * cluster + 512) as usize, offset).or_else(|_| {
                        // The last compressed cluster may end with the file.
                        let have = self.files.len_of(0).saturating_sub(host).min(len);
                        self.files.read_vec(0, host, have as usize, offset)
                    })?;
                let out = if self.zstd {
                    unzstd(&packed, cluster as usize)
                } else {
                    inflate(&packed, false, cluster as usize).map(|mut v| {
                        v.resize(cluster as usize, 0);
                        v
                    })
                };
                out.map_err(|m| damaged(offset, format!("a compressed QCOW2 cluster is damaged: {m}")))
            })?;
            return Ok(Piece::Bytes { data, start: within as usize, len: left });
        }
        let host = e & OFFSET_MASK;
        if self.extended {
            let bitmap = be64(&l2, at + 8);
            let sub = cluster / 32;
            let first = within / sub;
            let state = |i: u64| -> u8 {
                if bitmap & (1 << (32 + i)) != 0 {
                    2 // reads as zeros
                } else if bitmap & (1 << i) != 0 {
                    1 // allocated
                } else {
                    0 // unallocated
                }
            };
            let s = state(first);
            let mut end = (first + 1) * sub;
            while end < within + left && state(end / sub) == s {
                end += sub;
            }
            let n = (end - within).min(left);
            return Ok(match s {
                2 => Piece::Zero(n),
                1 => Piece::Stored { file: usize::from(self.external), pos: host + within, len: n },
                _ if self.has_parent => Piece::Parent(n),
                _ => Piece::Zero(n),
            });
        }
        if e & 1 != 0 {
            return Ok(Piece::Zero(left));
        }
        // With an external data file, offset 0 is a real place (marked by
        // the "copied" bit).
        if host == 0 && !(self.external && e >> 63 != 0) {
            return Ok(absent);
        }
        Ok(Piece::Stored { file: usize::from(self.external), pos: host + within, len: left })
    }
}

// ------------------------------------------------------------ QCOW version 1

/// QEMU's original QCOW (version 1): big-endian header, L1/L2 tables, and
/// compressed clusters in raw DEFLATE. Adapted from binal's QCOW v1 reader
/// (same file); encrypted images are refused.
fn open_v1(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let bad = |m: &str| Error::Damaged(format!("{name} is a QCOW disk, but {m}."));
    let mut h = [0u8; 48];
    file.read_at(0, &mut h).map_err(|_| bad("its header is cut short"))?;
    let backing_off = be64(&h, 8);
    let backing_len = be32(&h, 16);
    let size = be64(&h, 24);
    let cluster_bits = u32::from(h[32]);
    let l2_bits = u32::from(h[33]);
    let crypt = be32(&h, 36);
    let l1_off = be64(&h, 40);
    if crypt != 0 {
        return Err(Error::Unsupported(format!("{name} is encrypted (QCOW encryption), which Foundling can't open.")));
    }
    if !(9..=16).contains(&cluster_bits) || !(6..=16).contains(&l2_bits) || size == 0 {
        return Err(bad("its geometry makes no sense"));
    }
    let shift = cluster_bits + l2_bits;
    let l1_size = size.div_ceil(1u64 << shift);
    if l1_size > MAX_L1_ENTRIES {
        return Err(Error::Unsupported(format!("{name}'s L1 table is larger than Foundling reads.")));
    }
    let mut raw = vec![0u8; (l1_size * 8) as usize];
    file.read_at(l1_off, &mut raw).map_err(|_| bad("its L1 table is cut short"))?;
    let l1: Vec<u64> = raw.as_chunks::<8>().0.iter().map(|c| u64::from_be_bytes(*c)).collect();
    let backing = if backing_off != 0 && backing_len > 0 && backing_len < 1024 {
        let mut b = vec![0u8; backing_len as usize];
        file.read_at(backing_off, &mut b).map_err(|_| bad("its backing file name is cut short"))?;
        Some(String::from_utf8_lossy(&b).into_owned())
    } else {
        None
    };
    log::info!("{name}: QCOW v1, {} ({} clusters), backing {backing:?}", human(size), human(1 << cluster_bits));
    let parent = match &backing {
        Some(b) => {
            let p = ctx.find(path, std::slice::from_ref(b), "backing file")?;
            Some(ctx.open_parent(&p, None)?)
        }
        None => None,
    };
    let variant = format!("v1{}", if backing.is_some() { ", with a backing file" } else { "" });
    ctx.chain.push(format!("{name}: QCOW {variant}, {}", human(size)));
    let files = Arc::new(Files::one(path.to_path_buf(), file));
    let map = Qcow1Map {
        files: files.clone(),
        size,
        cluster_bits,
        l2_bits,
        l1,
        has_parent: parent.is_some(),
        cache: Cache::new(32 << 20),
    };
    let disk = Disk { name: path.display().to_string(), len: size, sector: 512, files, map: Box::new(map), parent };
    Ok(Layer { source: Arc::new(disk), format: Format::Qcow, variant })
}

#[derive(Debug)]
struct Qcow1Map {
    files: Arc<Files>,
    size: u64,
    cluster_bits: u32,
    l2_bits: u32,
    l1: Vec<u64>,
    has_parent: bool,
    cache: Cache,
}

impl Map for Qcow1Map {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let cluster = 1u64 << self.cluster_bits;
        let c = offset >> self.cluster_bits;
        let within = offset & (cluster - 1);
        let left = want.min(cluster - within).min(self.size - offset);
        let absent = if self.has_parent { Piece::Parent(left) } else { Piece::Zero(left) };
        let l2_off = self.l1.get((c >> self.l2_bits) as usize).copied().unwrap_or(0);
        if l2_off == 0 {
            return Ok(absent);
        }
        let l2 = self
            .cache
            .get_or(L2_KEY | l2_off, || self.files.read_vec(0, l2_off, 8 << self.l2_bits, offset))
            .map_err(|e| damaged(offset, format!("a QCOW L2 table can't be read: {e}")))?;
        let e = be64(&l2, ((c & ((1 << self.l2_bits) - 1)) * 8) as usize);
        if e == 0 {
            return Ok(absent);
        }
        if e >> 63 == 0 {
            return Ok(Piece::Stored { file: 0, pos: e + within, len: left });
        }
        let mask = (1u64 << (63 - self.cluster_bits)) - 1;
        let host = e & mask;
        let csize = (e >> (63 - self.cluster_bits)) & (cluster - 1);
        let data = self.cache.get_or(host, || {
            let have = self.files.len_of(0).saturating_sub(host).min(csize.max(1));
            let packed = self.files.read_vec(0, host, have as usize, offset)?;
            inflate(&packed, false, cluster as usize)
                .map(|mut v| {
                    v.resize(cluster as usize, 0);
                    v
                })
                .map_err(|m| damaged(offset, format!("a compressed QCOW cluster is damaged: {m}")))
        })?;
        Ok(Piece::Bytes { data, start: within as usize, len: left })
    }
}
