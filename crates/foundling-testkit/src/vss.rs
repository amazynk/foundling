//! Windows Volume Shadow Copies on an NTFS image.
//!
//! Written from libyal's public description of the format (*Volume Shadow
//! Snapshot (VSS) format*), sharing no code with `foundling-vss`: the
//! header at 0x1E00, a catalog block with a type 2 and a type 3 entry per
//! store, and for each store a header block, a block list of 32-byte
//! descriptors, a bitmap of blocks that weren't in use, and the saved
//! 16 KiB blocks.
//!
//! [`write()`] lays out exactly the stores it's given (for forwarders,
//! overlays and damage). [`ShadowedNtfs`] does what Windows does: it keeps
//! the store area as a file in "System Volume Information", and while a
//! copy exists, each 16 KiB block in use at the time is saved into the
//! newest store before its first change.
//!
//! ```
//! use foundling_testkit::ntfs::{Layout, NtfsImage};
//! use foundling_testkit::vss::ShadowedNtfs;
//! let mut img = NtfsImage::format(16 << 20, 4096, "C");
//! let f = img.add_file(img.root(), "a.txt", &[7u8; 20_000], Layout::Contiguous);
//! let mut v = ShadowedNtfs::new(img, 2 << 20);
//! v.snapshot();
//! v.change(|img| img.delete(f));
//! let bytes = v.finish();
//! assert_eq!(&bytes[0x1E00..0x1E04], &[0x6B, 0x87, 0x08, 0x38]);
//! ```

use std::collections::{BTreeMap, HashSet};

use crate::ntfs::{Layout, Node, NtfsImage};

/// The unit Windows saves in.
pub const BLOCK: u64 = 0x4000;
/// `{3808876b-c176-4e48-b7ae-04046e6cc752}`, as stored.
pub const IDENTIFIER: [u8; 16] =
    [0x6B, 0x87, 0x08, 0x38, 0x76, 0xC1, 0x48, 0x4E, 0xB7, 0xAE, 0x04, 0x04, 0x6E, 0x6C, 0xC7, 0x52];
/// The store file's name: the identifier, then the store's own.
pub const STORE_FILE: &str = "{3808876b-c176-4e48-b7ae-04046e6cc752}";
const HEADER: usize = 0x1E00;

/// One block descriptor, before layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Descriptor {
    /// The whole block at `orig` was saved: these 16 KiB.
    Saved { orig: u64, data: Vec<u8> },
    /// Only the sectors set in `sectors` (bit 0: the first 512 bytes) were
    /// saved; `data` is a whole block, of which those sectors are used.
    Overlay { orig: u64, sectors: u32, data: Vec<u8> },
    /// Read block `orig` from the next newer store at `to`.
    Forward { orig: u64, to: u64 },
    /// Written as given.
    Raw { orig: u64, rel: u64, data_offset: u64, flags: u32, sectors: u32 },
}

/// One store, before layout.
#[derive(Debug, Clone, Default)]
pub struct StoreSpec {
    /// When the copy was made (FILETIME).
    pub created: u64,
    pub store_id: [u8; 16],
    pub shadow_id: [u8; 16],
    pub descriptors: Vec<Descriptor>,
    /// Block numbers (offset / 16 KiB) not in use when the copy was made.
    /// `None` writes no bitmap.
    pub not_in_use: Option<Vec<u64>>,
}

/// Where [`write()`] put things, for tests that damage them.
#[derive(Debug, Clone, Default)]
pub struct Written {
    pub catalog: u64,
    pub stores: Vec<WrittenStore>,
}

#[derive(Debug, Clone, Default)]
pub struct WrittenStore {
    pub header: u64,
    pub block_list: u64,
    pub bitmap: u64,
    /// Where each descriptor's saved data went (0 for forwarders and raw).
    pub data: Vec<u64>,
}

fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

/// A 16 KiB block with its 128-byte header.
fn block(ty: u32, rel: u64, at: u64, next: u64) -> Vec<u8> {
    let mut b = vec![0u8; BLOCK as usize];
    b[..16].copy_from_slice(&IDENTIFIER);
    put32(&mut b, 16, 1);
    put32(&mut b, 20, ty);
    put64(&mut b, 24, rel);
    put64(&mut b, 32, at);
    put64(&mut b, 40, next);
    b
}

/// A simple bump allocator over the store area.
struct Area {
    next: u64,
    end: u64,
}

impl Area {
    fn take(&mut self) -> u64 {
        let at = self.next;
        assert!(at + BLOCK <= self.end, "the shadow copy area is full");
        self.next += BLOCK;
        at
    }
}

/// Write a VSS header at 0x1E00 of `vol`, and a catalog and `stores`
/// (oldest first) into `vol[area..area + area_len]`.
pub fn write(vol: &mut [u8], area: u64, area_len: u64, stores: &[StoreSpec]) -> Written {
    let mut a = Area { next: area, end: area + area_len };
    let vol_len = vol.len() as u64;
    let mut out = Written { catalog: a.take(), stores: Vec::new() };
    let put_block = |vol: &mut [u8], at: u64, b: &[u8]| vol[at as usize..(at + BLOCK) as usize].copy_from_slice(b);

    for s in stores {
        let mut w = WrittenStore { header: a.take(), ..Default::default() };
        // Store header: block header, then the store information.
        let mut h = block(4, 0, w.header, 0);
        put64(&mut h, 48, 0x48);
        h[128 + 16..128 + 32].copy_from_slice(&s.shadow_id);
        h[128 + 32..128 + 48].copy_from_slice(&s.store_id);
        put32(&mut h, 128 + 56, 0x0042_000D);
        put_block(vol, w.header, &h);

        // Saved data first, to know where it went.
        let mut descs: Vec<[u8; 32]> = Vec::new();
        for d in &s.descriptors {
            let mut e = [0u8; 32];
            let mut data_at = 0;
            match d {
                Descriptor::Saved { orig, data } | Descriptor::Overlay { orig, data, .. } => {
                    data_at = a.take();
                    let mut b = data.clone();
                    b.resize(BLOCK as usize, 0);
                    put_block(vol, data_at, &b);
                    put64(&mut e, 0, *orig);
                    put64(&mut e, 8, data_at - area);
                    put64(&mut e, 16, data_at);
                    if let Descriptor::Overlay { sectors, .. } = d {
                        put64(&mut e, 8, 1);
                        put32(&mut e, 24, 2);
                        put32(&mut e, 28, *sectors);
                    }
                }
                Descriptor::Forward { orig, to } => {
                    put64(&mut e, 0, *orig);
                    put64(&mut e, 8, *to);
                    put32(&mut e, 24, 1);
                }
                Descriptor::Raw { orig, rel, data_offset, flags, sectors } => {
                    put64(&mut e, 0, *orig);
                    put64(&mut e, 8, *rel);
                    put64(&mut e, 16, *data_offset);
                    put32(&mut e, 24, *flags);
                    put32(&mut e, 28, *sectors);
                }
            }
            w.data.push(data_at);
            descs.push(e);
        }
        // The block list: 508 descriptors a block, chained.
        let per = (BLOCK as usize - 128) / 32;
        let chunks: Vec<&[[u8; 32]]> = if descs.is_empty() { vec![&[]] } else { descs.chunks(per).collect() };
        let at: Vec<u64> = chunks.iter().map(|_| a.take()).collect();
        w.block_list = at[0];
        for (i, c) in chunks.iter().enumerate() {
            let next = at.get(i + 1).copied().unwrap_or(0);
            let mut b = block(3, (i as u64) * BLOCK, at[i], next);
            for (k, e) in c.iter().enumerate() {
                b[128 + k * 32..128 + (k + 1) * 32].copy_from_slice(e);
            }
            put_block(vol, at[i], &b);
        }
        // The bitmap: a bit per block, set where it wasn't in use.
        if let Some(free) = &s.not_in_use {
            let mut bits = vec![0u8; vol_len.div_ceil(BLOCK).div_ceil(8) as usize];
            for &n in free {
                if let Some(b) = bits.get_mut((n / 8) as usize) {
                    *b |= 1 << (n % 8);
                }
            }
            let per = BLOCK as usize - 128;
            let chunks: Vec<&[u8]> = bits.chunks(per).collect();
            let at: Vec<u64> = chunks.iter().map(|_| a.take()).collect();
            w.bitmap = at[0];
            for (i, c) in chunks.iter().enumerate() {
                let mut b = block(6, (i as u64) * BLOCK, at[i], at.get(i + 1).copied().unwrap_or(0));
                b[128..128 + c.len()].copy_from_slice(c);
                put_block(vol, at[i], &b);
            }
        }
        out.stores.push(w);
    }

    // The catalog: a type 2 and a type 3 entry per store.
    let mut cat = block(2, 0, out.catalog, 0);
    for (i, (s, w)) in stores.iter().zip(&out.stores).enumerate() {
        let e2 = 128 + i * 256;
        let e3 = e2 + 128;
        assert!(e3 + 128 <= BLOCK as usize, "too many stores for one catalog block");
        put64(&mut cat, e2, 2);
        put64(&mut cat, e2 + 8, vol_len);
        cat[e2 + 16..e2 + 32].copy_from_slice(&s.store_id);
        put64(&mut cat, e2 + 32, i as u64 + 1);
        put64(&mut cat, e2 + 40, 0x40);
        put64(&mut cat, e2 + 48, s.created);
        put64(&mut cat, e3, 3);
        put64(&mut cat, e3 + 8, w.block_list);
        cat[e3 + 16..e3 + 32].copy_from_slice(&s.store_id);
        put64(&mut cat, e3 + 32, w.header);
        put64(&mut cat, e3 + 48, w.bitmap);
        put64(&mut cat, e3 + 64, area_len);
    }
    put_block(vol, out.catalog, &cat);

    // The volume header.
    let h = &mut vol[HEADER..HEADER + 512];
    h.fill(0);
    h[..16].copy_from_slice(&IDENTIFIER);
    put32(h, 16, 1);
    put32(h, 20, 1);
    put64(h, 24, HEADER as u64);
    put64(h, 32, HEADER as u64);
    put64(h, 48, out.catalog);
    h[64..80].copy_from_slice(&[0x11; 16]);
    out
}

/// An id for store `i`.
fn store_id(i: usize, tag: u8) -> [u8; 16] {
    let mut id = [tag; 16];
    id[..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
    id
}

#[derive(Debug, Clone)]
struct Snap {
    created: u64,
    saved: BTreeMap<u64, Vec<u8>>,
    not_in_use: HashSet<u64>,
}

/// An NTFS image whose changes Windows keeps earlier copies of.
#[derive(Debug, Clone)]
pub struct ShadowedNtfs {
    pub img: NtfsImage,
    area: Node,
    area_len: u64,
    snaps: Vec<Snap>,
}

impl ShadowedNtfs {
    /// Make room for the stores: a file of `area_len` bytes in "System
    /// Volume Information", as Windows keeps them.
    pub fn new(mut img: NtfsImage, area_len: u64) -> Self {
        let svi = img.mkdir(img.root(), "System Volume Information");
        let name = format!("{STORE_FILE}{{00000000-0000-0000-0000-000000000001}}");
        let area = img.add_file(svi, &name, &vec![0u8; area_len as usize], Layout::Contiguous);
        Self { img, area, area_len, snaps: Vec::new() }
    }

    /// Make an earlier copy now, timed by the image's clock.
    pub fn snapshot(&mut self) -> u64 {
        let cs = self.img.cluster_size();
        let blocks = (self.img.bytes().len() as u64).div_ceil(BLOCK);
        let not_in_use = (0..blocks)
            .filter(|&b| {
                let first = b * BLOCK / cs;
                let last = ((b + 1) * BLOCK).div_ceil(cs);
                // The boot area always counts as in use.
                b > 0 && (first..last).all(|c| !self.img.cluster_in_use(c))
            })
            .collect();
        let created = (self.img.now() + 10_000_000).max(self.snaps.last().map_or(0, |s| s.created + 10_000_000));
        self.snaps.push(Snap { created, saved: BTreeMap::new(), not_in_use });
        created
    }

    /// Change the volume. Each block in use when the newest copy was made
    /// is saved into its store before its first change.
    pub fn change(&mut self, f: impl FnOnce(&mut NtfsImage)) {
        let before = self.img.bytes().to_vec();
        f(&mut self.img);
        let Some(s) = self.snaps.last_mut() else { return };
        let after = self.img.bytes();
        for (n, (old, new)) in before.chunks(BLOCK as usize).zip(after.chunks(BLOCK as usize)).enumerate() {
            let n = n as u64;
            if old != new && !s.not_in_use.contains(&n) && !s.saved.contains_key(&(n * BLOCK)) {
                s.saved.insert(n * BLOCK, old.to_vec());
            }
        }
    }

    /// The store area's place on the volume.
    pub fn area(&self) -> (u64, u64) {
        let first = self.img.clusters(self.area)[0];
        (self.img.cluster_off(first), self.area_len)
    }

    /// Write the stores and return the volume.
    pub fn finish(self) -> Vec<u8> {
        self.finish_with().0
    }

    /// [`Self::finish`], with where the structures went.
    pub fn finish_with(self) -> (Vec<u8>, Written) {
        let (at, len) = self.area();
        let stores: Vec<StoreSpec> = self
            .snaps
            .iter()
            .enumerate()
            .map(|(i, s)| StoreSpec {
                created: s.created,
                store_id: store_id(i, 0xA5),
                shadow_id: store_id(i, 0x5A),
                // Highest block first: a saved copy of block 0 (the boot
                // sector) followed by one of the MFT's first block would
                // look like a volume to a search for boot sectors.
                descriptors: s
                    .saved
                    .iter()
                    .rev()
                    .map(|(&orig, data)| Descriptor::Saved { orig, data: data.clone() })
                    .collect(),
                not_in_use: Some(s.not_in_use.iter().copied().collect()),
            })
            .collect();
        let mut bytes = self.img.into_bytes();
        let w = write(&mut bytes, at, len, &stores);
        (bytes, w)
    }
}
