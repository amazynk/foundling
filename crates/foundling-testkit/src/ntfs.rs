//! An NTFS image builder that can delete, reuse records, tear writes and
//! quick-format.
//!
//! It is written from the on-disk format description again, sharing no
//! code with `foundling-ntfs`: records, the update sequence, attributes and
//! runlists are all encoded here independently, so a misreading on one side
//! is caught by the other. Images open with the real `ntfsinfo` and
//! `ntfscat` (see `tests/ntfs_tools.rs`).
//!
//! What it deliberately doesn't do: directory indexes are empty apart from
//! the root's `$Secure` entry (Foundling builds the tree from parent
//! references, and the real tools are queried by record number), and
//! `$LogFile` is blank.
//!
//! ```
//! use foundling_testkit::ntfs::{Layout, NtfsImage};
//! let mut img = NtfsImage::format(8 << 20, 4096, "DISK");
//! let docs = img.mkdir(img.root(), "Documents");
//! let f = img.add_file(docs, "letter.txt", b"Dear ...", Layout::Resident);
//! img.delete(f);
//! let bytes = img.into_bytes();
//! assert_eq!(&bytes[3..11], b"NTFS    ");
//! ```

const SECTOR: u64 = 512;
const RECORD: usize = 1024;
/// Records in the MFT after formatting. User files start here, as with
/// Windows and ntfs-3g.
const FIRST_USER_RECORD: u64 = 64;
/// The MFT zone holds this many records before it would need to grow.
const MFT_CAPACITY: u64 = 512;
/// 2024-06-01 12:00:00 UTC as a FILETIME.
pub const BASE_TIME: u64 = (1_717_243_200 + 11_644_473_600) * 10_000_000;
const SECOND: u64 = 10_000_000;

const ROOT: u64 = 5;

mod at {
    pub const STANDARD_INFORMATION: u32 = 0x10;
    pub const ATTRIBUTE_LIST: u32 = 0x20;
    pub const FILE_NAME: u32 = 0x30;
    pub const VOLUME_NAME: u32 = 0x60;
    pub const VOLUME_INFORMATION: u32 = 0x70;
    pub const DATA: u32 = 0x80;
    pub const INDEX_ROOT: u32 = 0x90;
    pub const BITMAP: u32 = 0xB0;
}

/// A file or folder handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Node(usize);

/// One piece of a hand-made runlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece {
    /// `clusters` clusters starting at cluster `lcn`.
    At { lcn: u64, clusters: u64 },
    /// A hole of `clusters` clusters that reads as zeros.
    Sparse { clusters: u64 },
}

/// Where a file's data goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Layout {
    /// Inside the MFT record itself (small files).
    Resident,
    /// First-fit contiguous run of clusters.
    Contiguous,
    /// Contiguous, starting at this cluster.
    At(u64),
    /// Exactly these pieces, in file order (fragmented or sparse files).
    Pieces(Vec<Piece>),
}

/// The `$FILE_NAME` namespace for a file's long name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameKind {
    /// One name, valid for both Win32 and DOS (the default).
    Win32AndDos,
    /// A long Win32 name, plus this 8.3 alias in its own DOS-namespace
    /// attribute, written *first* (so a reader must prefer the long one).
    Win32WithDos(&'static str),
    /// A POSIX name, as Linux drivers write.
    Posix,
}

/// Less common file properties.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOptions {
    pub name_kind: NameKind,
    /// Put the data attribute(s) in extension records, listed by an
    /// `$ATTRIBUTE_LIST` in the base record. A runlist with two or more
    /// pieces is split over two extension records.
    pub attribute_list: bool,
    /// Store the data NTFS-compressed (LZNT1), unit by unit as Windows
    /// does: a unit that shrinks is stored in fewer clusters followed by a
    /// hole, one that doesn't is stored as is, and one of zeros is a hole.
    /// Only for [`Layout::Contiguous`].
    pub compressed: bool,
    /// Flag the data as EFS-encrypted (the bytes are stored raw).
    pub encrypted: bool,
    /// The initialized size, if less than the data size.
    pub initialized: Option<u64>,
}

impl Default for FileOptions {
    fn default() -> Self {
        Self {
            name_kind: NameKind::Win32AndDos,
            attribute_list: false,
            compressed: false,
            encrypted: false,
            initialized: None,
        }
    }
}

/// Volume-level choices made at format time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FormatOptions {
    /// Split the MFT zone in two runs far apart, so records past the first
    /// 64 live elsewhere on the volume.
    pub fragmented_mft: bool,
}

#[derive(Debug, Clone)]
struct FileRec {
    record: u64,
    /// Extension records holding the data, when `attribute_list` is set,
    /// with their sequence numbers when the file was made.
    ext: Vec<(u64, u16)>,
    /// Sequence number while the file exists (freeing bumps it).
    seq: u16,
    parent: Option<Node>,
    /// The parent's sequence number when this file was made.
    parent_seq: u16,
    name: String,
    is_dir: bool,
    resident: Option<Vec<u8>>,
    pieces: Vec<Piece>,
    size: u64,
    opts: FileOptions,
    time: u64,
    deleted: bool,
}

/// An NTFS image being built in memory: 512-byte sectors, 1024-byte records.
#[derive(Debug, Clone)]
pub struct NtfsImage {
    bytes: Vec<u8>,
    cs: u64,
    total_sectors: u64,
    clusters: u64,
    label: String,
    opts: FormatOptions,
    /// The MFT zone, as (first cluster, clusters) pieces.
    mft_zone: Vec<(u64, u64)>,
    mft_lcn: u64,
    mirr_lcn: u64,
    bitmap_lcn: u64,
    /// Records `$MFT` currently covers.
    mft_records: u64,
    used: Vec<bool>,
    reserved: Vec<bool>,
    record_in_use: Vec<bool>,
    record_seq: Vec<u16>,
    files: Vec<FileRec>,
    usn: u16,
    clock: u64,
    /// Give new files the lowest free record, as NTFS does. Off by default
    /// so tests choose when old records get overwritten.
    pub reuse_records: bool,
}

// ---------------------------------------------------------------------------
// Encoding helpers

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}
fn align8(n: usize) -> usize {
    n.div_ceil(8) * 8
}
fn file_ref(record: u64, seq: u16) -> u64 {
    record | (u64::from(seq) << 48)
}
fn bump(seq: u16) -> u16 {
    if seq == u16::MAX { 1 } else { seq + 1 }
}

/// The fewest bytes that hold `v` as a two's-complement number.
fn signed_bytes(v: i64) -> Vec<u8> {
    let all = v.to_le_bytes();
    for n in 1..=8 {
        let shift = 64 - 8 * n as u32;
        let back = if shift == 0 { v } else { (v << shift) >> shift };
        if back == v {
            return all[..n].to_vec();
        }
    }
    all.to_vec()
}

/// Encode mapping pairs. Both fields are written as minimal signed
/// numbers, so a length or offset with its top bit set gets an extra byte.
fn encode_runs(pieces: &[Piece]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut prev: i64 = 0;
    for p in pieces {
        match *p {
            Piece::At { lcn, clusters } => {
                let len = signed_bytes(clusters as i64);
                let off = signed_bytes(lcn as i64 - prev);
                out.push((off.len() as u8) << 4 | len.len() as u8);
                out.extend(len);
                out.extend(off);
                prev = lcn as i64;
            }
            Piece::Sparse { clusters } => {
                let len = signed_bytes(clusters as i64);
                out.push(len.len() as u8);
                out.extend(len);
            }
        }
    }
    out.push(0);
    out
}

fn piece_clusters(p: &Piece) -> u64 {
    match *p {
        Piece::At { clusters, .. } | Piece::Sparse { clusters } => clusters,
    }
}

/// A record being assembled, before its update sequence is applied.
struct RecordBuilder {
    buf: Vec<u8>,
    pos: usize,
    next_id: u16,
}

/// Bytes before the first attribute: header, then the USA (USN + 2 slots).
const FIRST_ATTR: usize = 0x38;

impl RecordBuilder {
    fn new() -> Self {
        Self { buf: vec![0; RECORD], pos: FIRST_ATTR, next_id: 0 }
    }

    fn room(&self, len: usize) -> bool {
        self.pos + len + 8 <= RECORD
    }

    fn start(&mut self, ty: u32, len: usize, non_resident: bool, name: &str, flags: u16) -> (usize, u16) {
        assert!(self.room(len), "attribute {ty:#x} doesn't fit in the record");
        let a = self.pos;
        let id = self.next_id;
        self.next_id += 1;
        put32(&mut self.buf, a, ty);
        put32(&mut self.buf, a + 4, len as u32);
        self.buf[a + 8] = u8::from(non_resident);
        self.buf[a + 9] = name.encode_utf16().count() as u8;
        put16(&mut self.buf, a + 12, flags);
        put16(&mut self.buf, a + 14, id);
        self.pos += len;
        (a, id)
    }

    /// A resident attribute; returns its id.
    fn resident(&mut self, ty: u32, name: &str, value: &[u8], flags: u16) -> u16 {
        let name_b = utf16(name);
        let value_off = align8(0x18 + name_b.len());
        let len = align8(value_off + value.len());
        let (a, id) = self.start(ty, len, false, name, flags);
        put16(&mut self.buf, a + 10, 0x18);
        self.buf[a + 0x18..a + 0x18 + name_b.len()].copy_from_slice(&name_b);
        put32(&mut self.buf, a + 0x10, value.len() as u32);
        put16(&mut self.buf, a + 0x14, value_off as u16);
        self.buf[a + 0x16] = u8::from(ty == at::FILE_NAME);
        self.buf[a + value_off..a + value_off + value.len()].copy_from_slice(value);
        id
    }

    /// A non-resident attribute covering `pieces` from `start_vcn`.
    #[allow(clippy::too_many_arguments)]
    fn non_resident(
        &mut self,
        ty: u32,
        name: &str,
        pieces: &[Piece],
        start_vcn: u64,
        sizes: (u64, u64, u64),
        flags: u16,
        compression_unit: u16,
    ) -> u16 {
        let name_b = utf16(name);
        // Compressed and sparse attributes carry an extra "compressed size".
        let long = flags & 0x80FF != 0;
        let name_off = if long { 0x48 } else { 0x40 };
        let runs_off = align8(name_off + name_b.len());
        let runs = encode_runs(pieces);
        let len = align8(runs_off + runs.len());
        let (a, id) = self.start(ty, len, true, name, flags);
        let clusters: u64 = pieces.iter().map(piece_clusters).sum();
        put16(&mut self.buf, a + 10, name_off as u16);
        self.buf[a + name_off..a + name_off + name_b.len()].copy_from_slice(&name_b);
        put64(&mut self.buf, a + 0x10, start_vcn);
        put64(&mut self.buf, a + 0x18, (start_vcn + clusters).saturating_sub(1));
        put16(&mut self.buf, a + 0x20, runs_off as u16);
        put16(&mut self.buf, a + 0x22, compression_unit);
        let (alloc, size, init) = sizes;
        put64(&mut self.buf, a + 0x28, alloc);
        put64(&mut self.buf, a + 0x30, size);
        put64(&mut self.buf, a + 0x38, init);
        if long {
            put64(&mut self.buf, a + 0x40, alloc);
        }
        self.buf[a + runs_off..a + runs_off + runs.len()].copy_from_slice(&runs);
        id
    }

    /// Fill in the header and end marker. The update sequence is applied
    /// when the record is written.
    fn finish(mut self, number: u64, seq: u16, flags: u16, base: u64, links: u16) -> Vec<u8> {
        let b = &mut self.buf;
        b[0..4].copy_from_slice(b"FILE");
        put16(b, 0x04, 0x30);
        put16(b, 0x06, (RECORD / 512 + 1) as u16);
        put64(b, 0x08, 0);
        put16(b, 0x10, seq);
        put16(b, 0x12, links);
        put16(b, 0x14, FIRST_ATTR as u16);
        put16(b, 0x16, flags);
        put32(b, 0x18, (self.pos + 8) as u32);
        put32(b, 0x1C, RECORD as u32);
        put64(b, 0x20, base);
        put16(b, 0x28, self.next_id);
        put32(b, 0x2C, number as u32);
        put32(b, self.pos, 0xFFFF_FFFF);
        self.buf
    }
}

fn standard_information(time: u64, attrs: u32) -> Vec<u8> {
    let mut v = vec![0u8; 0x48];
    for o in [0, 8, 16, 24] {
        put64(&mut v, o, time);
    }
    put32(&mut v, 0x20, attrs);
    v
}

fn file_name_value(parent: u64, name: &str, ns: u8, time: u64, sizes: (u64, u64), flags: u32) -> Vec<u8> {
    let units = utf16(name);
    let mut v = vec![0u8; 0x42 + units.len()];
    put64(&mut v, 0, parent);
    for o in [8, 16, 24, 32] {
        put64(&mut v, o, time);
    }
    put64(&mut v, 0x28, sizes.0);
    put64(&mut v, 0x30, sizes.1);
    put32(&mut v, 0x38, flags);
    v[0x40] = (units.len() / 2) as u8;
    v[0x41] = ns;
    v[0x42..].copy_from_slice(&units);
    v
}

/// An empty `$I30` index root: one end entry, no index blocks.
fn empty_index_root(cs: u64) -> Vec<u8> {
    index_root(cs, &[])
}

/// A small `$I30` index root holding `entries` (file reference and
/// `$FILE_NAME` value, already in collation order), then the end entry.
fn index_root(cs: u64, entries: &[(u64, Vec<u8>)]) -> Vec<u8> {
    let mut list = Vec::new();
    for (fref, key) in entries {
        let len = align8(0x10 + key.len());
        let mut e = vec![0u8; len];
        put64(&mut e, 0, *fref);
        put16(&mut e, 8, len as u16);
        put16(&mut e, 10, key.len() as u16);
        e[0x10..0x10 + key.len()].copy_from_slice(key);
        list.extend(e);
    }
    let mut end = vec![0u8; 0x10];
    put16(&mut end, 8, 0x10);
    put16(&mut end, 12, 0x02); // last entry
    list.extend(end);
    let mut v = vec![0u8; 0x20];
    put32(&mut v, 0x00, at::FILE_NAME);
    put32(&mut v, 0x04, 1); // collate file names
    put32(&mut v, 0x08, 4096);
    v[0x0C] = if cs <= 4096 { (4096 / cs) as u8 } else { (-12i8) as u8 };
    put32(&mut v, 0x10, 0x10); // entries start, relative to this header
    put32(&mut v, 0x14, (0x10 + list.len()) as u32); // used
    put32(&mut v, 0x18, (0x10 + list.len()) as u32); // allocated
    v.extend(list);
    v
}

/// `$AttrDef`: the attribute types this volume knows about.
fn attr_def_table() -> Vec<u8> {
    // (name, type, flags, min, max)
    let defs: [(&str, u32, u32, u64, i64); 16] = [
        ("$STANDARD_INFORMATION", 0x10, 0x40, 0x30, 0x48),
        ("$ATTRIBUTE_LIST", 0x20, 0x80, 0, -1),
        ("$FILE_NAME", 0x30, 0x42, 0x44, 0x242),
        ("$OBJECT_ID", 0x40, 0x40, 0, 0x100),
        ("$SECURITY_DESCRIPTOR", 0x50, 0x80, 0, -1),
        ("$VOLUME_NAME", 0x60, 0x40, 2, 0x100),
        ("$VOLUME_INFORMATION", 0x70, 0x40, 0x0C, 0x0C),
        ("$DATA", 0x80, 0x00, 0, -1),
        ("$INDEX_ROOT", 0x90, 0x40, 0, -1),
        ("$INDEX_ALLOCATION", 0xA0, 0x80, 0, -1),
        ("$BITMAP", 0xB0, 0x80, 0, -1),
        ("$REPARSE_POINT", 0xC0, 0x80, 0, 0x4000),
        ("$EA_INFORMATION", 0xD0, 0x40, 8, 8),
        ("$EA", 0xE0, 0x00, 0, 0x10000),
        ("$LOGGED_UTILITY_STREAM", 0x100, 0x80, 0, 0x10000),
        ("", 0, 0, 0, 0),
    ];
    let mut v = vec![0u8; 0xA0 * defs.len()];
    for (i, (name, ty, flags, min, max)) in defs.iter().enumerate() {
        let o = i * 0xA0;
        let n = utf16(name);
        v[o..o + n.len()].copy_from_slice(&n);
        put32(&mut v, o + 0x80, *ty);
        put32(&mut v, o + 0x88, u32::from(*ty == 0x30)); // collation
        put32(&mut v, o + 0x8C, *flags);
        put64(&mut v, o + 0x90, *min);
        put64(&mut v, o + 0x98, *max as u64);
    }
    v
}

/// `$UpCase`: maps each UTF-16 unit to its upper case. Only ASCII and
/// Latin-1 letters are mapped here; that's all the tests use.
fn upcase_table() -> Vec<u8> {
    (0u32..65536)
        .map(|u| match u {
            0x61..=0x7A | 0xE0..=0xFE if u != 0xF7 => u - 0x20,
            0xFF => 0x178,
            _ => u,
        })
        .flat_map(|u| (u as u16).to_le_bytes())
        .collect()
}

impl NtfsImage {
    /// Format a fresh volume of `size` bytes.
    pub fn format(size: u64, cluster_size: u64, label: &str) -> Self {
        Self::format_with(size, cluster_size, label, FormatOptions::default())
    }

    pub fn format_with(size: u64, cluster_size: u64, label: &str, opts: FormatOptions) -> Self {
        assert!(cluster_size.is_power_of_two() && (512..=65536).contains(&cluster_size));
        assert!(size.is_multiple_of(SECTOR));
        let total_sectors = size / SECTOR - 1;
        let clusters = total_sectors / (cluster_size / SECTOR);
        let mut img = Self {
            bytes: vec![0; size as usize],
            cs: cluster_size,
            total_sectors,
            clusters,
            label: label.to_string(),
            opts,
            mft_zone: Vec::new(),
            mft_lcn: 0,
            mirr_lcn: 0,
            bitmap_lcn: 0,
            mft_records: 0,
            used: vec![false; clusters as usize],
            reserved: vec![false; clusters as usize],
            record_in_use: Vec::new(),
            record_seq: Vec::new(),
            files: Vec::new(),
            usn: 0,
            clock: BASE_TIME,
            reuse_records: false,
        };
        img.plan_layout();
        img.write_fresh_metadata();
        img
    }

    fn clusters_for(&self, bytes: u64) -> u64 {
        bytes.div_ceil(self.cs)
    }

    /// Where the fixed system areas go. Same every time for a given size,
    /// like `mkntfs`, which is what lets a quick format land on the old MFT.
    fn plan_layout(&mut self) {
        let boot = self.clusters_for(8192);
        self.mft_lcn = self.clusters_for(16384).max(boot);
        let zone = self.clusters_for(MFT_CAPACITY * RECORD as u64);
        self.mft_zone = if self.opts.fragmented_mft {
            let first = self.clusters_for(FIRST_USER_RECORD * RECORD as u64);
            let second_lcn = self.clusters * 3 / 4;
            vec![(self.mft_lcn, first), (second_lcn, zone - first)]
        } else {
            vec![(self.mft_lcn, zone)]
        };
        self.mirr_lcn = self.clusters / 2;
    }

    fn mark(&mut self, lcn: u64, n: u64, used: bool) {
        for c in lcn..lcn + n {
            self.used[c as usize] = used;
        }
    }

    /// First-fit run of `n` free clusters outside the reserved areas.
    fn find_free(&self, n: u64) -> u64 {
        let mut run = 0u64;
        for c in 0..self.clusters {
            if self.used[c as usize] || self.reserved[c as usize] {
                run = 0;
            } else {
                run += 1;
                if run == n {
                    return c + 1 - n;
                }
            }
        }
        panic!("no room for {n} contiguous clusters");
    }

    fn alloc(&mut self, n: u64) -> u64 {
        let lcn = self.find_free(n);
        self.mark(lcn, n, true);
        lcn
    }

    /// Byte offset of MFT record `n`, through the (possibly split) zone.
    fn record_pos(&self, n: u64) -> u64 {
        let mut pos = n * RECORD as u64;
        for &(lcn, len) in &self.mft_zone {
            let bytes = len * self.cs;
            if pos < bytes {
                return lcn * self.cs + pos;
            }
            pos -= bytes;
        }
        panic!("MFT record {n} is past the MFT zone");
    }

    /// Apply the update sequence and write record `n` (and its mirror copy).
    fn write_record(&mut self, n: u64, mut rec: Vec<u8>) {
        self.usn = if self.usn >= 0xFFFE { 1 } else { self.usn + 1 };
        put16(&mut rec, 0x30, self.usn);
        for block in 0..RECORD / 512 {
            let end = (block + 1) * 512;
            let slot = 0x32 + 2 * block;
            rec[slot] = rec[end - 2];
            rec[slot + 1] = rec[end - 1];
            put16(&mut rec, end - 2, self.usn);
        }
        let pos = self.record_pos(n) as usize;
        self.bytes[pos..pos + RECORD].copy_from_slice(&rec);
        if n < 4 {
            let m = (self.mirr_lcn * self.cs + n * RECORD as u64) as usize;
            self.bytes[m..m + RECORD].copy_from_slice(&rec);
        }
    }

    /// Write data into `pieces`, skipping holes.
    fn write_pieces(&mut self, pieces: &[Piece], data: &[u8]) {
        let mut pos = 0usize;
        for p in pieces {
            let n = (piece_clusters(p) * self.cs) as usize;
            if let Piece::At { lcn, .. } = *p {
                let off = (lcn * self.cs) as usize;
                let take = n.min(data.len().saturating_sub(pos));
                self.bytes[off..off + n].fill(0);
                self.bytes[off..off + take].copy_from_slice(&data[pos..pos + take]);
            }
            pos += n;
        }
    }

    /// A system file with non-resident data at `pieces`.
    fn system_record(&mut self, n: u64, name: &str, data: Option<(&[Piece], u64)>, extra: &dyn Fn(&mut RecordBuilder)) {
        let seq = n.max(1) as u16;
        let mut r = RecordBuilder::new();
        r.resident(at::STANDARD_INFORMATION, "", &standard_information(BASE_TIME, 0x06), 0);
        let alloc = data.map_or(0, |(p, _)| p.iter().map(piece_clusters).sum::<u64>() * self.cs);
        let size = data.map_or(0, |(_, s)| s);
        r.resident(
            at::FILE_NAME,
            "",
            &file_name_value(file_ref(ROOT, ROOT as u16), name, 3, BASE_TIME, (alloc, size), 0x06),
            0,
        );
        if let Some((pieces, size)) = data {
            r.non_resident(at::DATA, "", pieces, 0, (alloc, size, size), 0, 0);
        }
        extra(&mut r);
        let rec = r.finish(n, seq, 0x01, 0, 1);
        self.record_seq[n as usize] = seq;
        self.record_in_use[n as usize] = true;
        self.write_record(n, rec);
    }

    /// Boot sectors, `$MFT` and the other system files, and an empty root.
    /// Written over whatever is there, as `mkntfs -Q` does: old records past
    /// the new MFT's first 64 survive.
    fn write_fresh_metadata(&mut self) {
        self.used.fill(false);
        self.reserved.fill(false);
        self.files.clear();
        self.record_in_use = vec![false; MFT_CAPACITY as usize];
        self.record_seq = vec![0; MFT_CAPACITY as usize];
        self.mft_records = FIRST_USER_RECORD;

        // Boot sector and its backup in the volume's last sector.
        let boot_clusters = self.clusters_for(8192);
        self.mark(0, boot_clusters, true);
        let boot = self.boot_sector();
        self.bytes[..512].copy_from_slice(&boot);
        let backup = (self.total_sectors * SECTOR) as usize;
        self.bytes[backup..backup + 512].copy_from_slice(&boot);

        // The MFT zone is kept free of file data. Only the part `$MFT`
        // covers is allocated.
        for &(lcn, len) in &self.mft_zone.clone() {
            for c in lcn..lcn + len {
                self.reserved[c as usize] = true;
            }
        }
        let mirr_clusters = self.clusters_for(4 * RECORD as u64);
        self.mark(self.mirr_lcn, mirr_clusters, true);
        let log_lcn = self.alloc(self.clusters_for(256 << 10));
        let log_clusters = self.clusters_for(256 << 10);
        let bitmap_bytes = align8(self.clusters.div_ceil(8) as usize) as u64;
        let bitmap_clusters = self.clusters_for(bitmap_bytes);
        self.bitmap_lcn = self.alloc(bitmap_clusters);
        let attrdef = attr_def_table();
        let attrdef_clusters = self.clusters_for(attrdef.len() as u64);
        let attrdef_lcn = self.alloc(attrdef_clusters);
        let upcase = upcase_table();
        let upcase_clusters = self.clusters_for(upcase.len() as u64);
        let upcase_lcn = self.alloc(upcase_clusters);
        let attrdef_pieces = [Piece::At { lcn: attrdef_lcn, clusters: attrdef_clusters }];
        self.write_pieces(&attrdef_pieces, &attrdef);
        let upcase_pieces = [Piece::At { lcn: upcase_lcn, clusters: upcase_clusters }];
        self.write_pieces(&upcase_pieces, &upcase);
        let log_pieces = [Piece::At { lcn: log_lcn, clusters: log_clusters }];
        self.write_pieces(&log_pieces, &[0xFF; 0]);

        // Records 16..64 are formatted but free.
        for n in 16..FIRST_USER_RECORD {
            let rec = RecordBuilder::new().finish(n, 0, 0, 0, 0);
            self.write_record(n, rec);
        }
        for n in 0..16 {
            self.record_in_use[n] = true;
            self.record_seq[n] = (n as u16).max(1);
        }
        self.sync_mft_allocation();

        let mirr = [Piece::At { lcn: self.mirr_lcn, clusters: mirr_clusters }];
        self.system_record(1, "$MFTMirr", Some((&mirr, 4 * RECORD as u64)), &|_| {});
        self.system_record(2, "$LogFile", Some((&log_pieces, 256 << 10)), &|_| {});
        let label = utf16(&self.label);
        self.system_record(3, "$Volume", None, &|r| {
            r.resident(at::VOLUME_NAME, "", &label, 0);
            let mut vi = vec![0u8; 12];
            vi[8] = 3;
            vi[9] = 1;
            r.resident(at::VOLUME_INFORMATION, "", &vi, 0);
            r.resident(at::DATA, "", &[], 0);
        });
        self.system_record(4, "$AttrDef", Some((&attrdef_pieces, attrdef.len() as u64)), &|_| {});
        // The root's index lists `$Secure`, which ntfs-3g looks up by path.
        // Other entries are left out: Foundling doesn't read indexes, and the
        // real tools are asked for files by record number.
        let secure = file_name_value(file_ref(ROOT, ROOT as u16), "$Secure", 3, BASE_TIME, (0, 0), 0x06);
        let root_index = index_root(self.cs, &[(file_ref(9, 9), secure)]);
        self.write_dir_record_with(ROOT, ROOT as u16, ".", file_ref(ROOT, ROOT as u16), BASE_TIME, 0x06, root_index);
        let bm = [Piece::At { lcn: self.bitmap_lcn, clusters: bitmap_clusters }];
        self.system_record(6, "$Bitmap", Some((&bm, bitmap_bytes)), &|_| {});
        let boot_pieces = [Piece::At { lcn: 0, clusters: boot_clusters }];
        self.system_record(7, "$Boot", Some((&boot_pieces, 8192)), &|_| {});
        self.system_record(8, "$BadClus", None, &|r| {
            r.resident(at::DATA, "", &[], 0);
        });
        self.system_record(9, "$Secure", None, &|_| {});
        self.system_record(10, "$UpCase", Some((&upcase_pieces, upcase.len() as u64)), &|_| {});
        self.write_dir_record(11, 11, "$Extend", file_ref(ROOT, ROOT as u16), BASE_TIME, 0x06);
        for n in 12..16u64 {
            let rec = RecordBuilder::new().finish(n, n as u16, 0x01, 0, 0);
            self.write_record(n, rec);
        }
        self.files.push(FileRec {
            record: ROOT,
            ext: Vec::new(),
            seq: ROOT as u16,
            parent: None,
            parent_seq: ROOT as u16,
            name: String::new(),
            is_dir: true,
            resident: None,
            pieces: Vec::new(),
            size: 0,
            opts: FileOptions::default(),
            time: BASE_TIME,
            deleted: false,
        });
        self.sync_bitmap();
    }

    fn boot_sector(&self) -> [u8; 512] {
        let mut s = [0u8; 512];
        s[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
        s[3..11].copy_from_slice(b"NTFS    ");
        put16(&mut s, 0x0B, SECTOR as u16);
        let spc = self.cs / SECTOR;
        s[0x0D] = if spc <= 0x80 { spc as u8 } else { (256 - u64::from(spc.trailing_zeros())) as u8 };
        s[0x15] = 0xF8;
        put16(&mut s, 0x18, 63);
        put16(&mut s, 0x1A, 255);
        s[0x24] = 0x80;
        s[0x26] = 0x80;
        put64(&mut s, 0x28, self.total_sectors);
        put64(&mut s, 0x30, self.mft_lcn);
        put64(&mut s, 0x38, self.mirr_lcn);
        s[0x40] = if RECORD as u64 >= self.cs { (RECORD as u64 / self.cs) as u8 } else { (-10i8) as u8 };
        s[0x44] = if self.cs <= 4096 { (4096 / self.cs) as u8 } else { (-12i8) as u8 };
        put64(&mut s, 0x48, 0x1234_5678_9ABC_DEF0);
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }

    /// The MFT's runs for `records` records, through the zone.
    fn mft_pieces(&self, records: u64) -> Vec<Piece> {
        let mut need = self.clusters_for(records * RECORD as u64);
        let mut out = Vec::new();
        for &(lcn, len) in &self.mft_zone {
            if need == 0 {
                break;
            }
            let n = len.min(need);
            out.push(Piece::At { lcn, clusters: n });
            need -= n;
        }
        out
    }

    /// Rewrite `$MFT`'s record (runs, MFT bitmap) after records change,
    /// and keep its clusters marked in `$Bitmap`.
    fn sync_mft_allocation(&mut self) {
        for (lcn, len) in self.mft_zone.clone() {
            self.mark(lcn, len, false);
        }
        let pieces = self.mft_pieces(self.mft_records);
        for p in &pieces {
            if let Piece::At { lcn, clusters } = *p {
                self.mark(lcn, clusters, true);
            }
        }
        let size = self.mft_records * RECORD as u64;
        let mut bitmap = vec![0u8; align8(self.mft_records.div_ceil(8) as usize)];
        for (i, &u) in self.record_in_use.iter().enumerate().take(self.mft_records as usize) {
            if u {
                bitmap[i / 8] |= 1 << (i % 8);
            }
        }
        self.system_record(0, "$MFT", Some((&pieces, size)), &|r| {
            let _ = r.resident(at::BITMAP, "", &bitmap, 0);
        });
        self.sync_bitmap();
    }

    fn sync_bitmap(&mut self) {
        let mut bm = vec![0u8; self.clusters.div_ceil(8) as usize];
        for (c, &u) in self.used.iter().enumerate() {
            if u {
                bm[c / 8] |= 1 << (c % 8);
            }
        }
        let off = (self.bitmap_lcn * self.cs) as usize;
        self.bytes[off..off + bm.len()].copy_from_slice(&bm);
    }

    fn write_dir_record(&mut self, n: u64, seq: u16, name: &str, parent: u64, time: u64, attrs: u32) {
        let index = empty_index_root(self.cs);
        self.write_dir_record_with(n, seq, name, parent, time, attrs, index);
    }

    #[allow(clippy::too_many_arguments)]
    fn write_dir_record_with(
        &mut self,
        n: u64,
        seq: u16,
        name: &str,
        parent: u64,
        time: u64,
        attrs: u32,
        index: Vec<u8>,
    ) {
        let mut r = RecordBuilder::new();
        r.resident(at::STANDARD_INFORMATION, "", &standard_information(time, attrs), 0);
        r.resident(at::FILE_NAME, "", &file_name_value(parent, name, 3, time, (0, 0), attrs | 0x1000_0000), 0);
        r.resident(at::INDEX_ROOT, "$I30", &index, 0);
        let rec = r.finish(n, seq, 0x03, 0, 1);
        self.write_record(n, rec);
    }

    /// Take a free record: the lowest one if reusing, else the next fresh.
    fn take_record(&mut self) -> (u64, u16) {
        let n = if self.reuse_records {
            (FIRST_USER_RECORD..MFT_CAPACITY).find(|&n| !self.record_in_use[n as usize])
        } else {
            let last = (FIRST_USER_RECORD..MFT_CAPACITY)
                .rev()
                .find(|&n| self.record_in_use[n as usize] || self.record_seq[n as usize] != 0);
            let next = last.map_or(FIRST_USER_RECORD, |l| l + 1);
            (next < MFT_CAPACITY).then_some(next)
        }
        .expect("MFT zone full");
        self.record_in_use[n as usize] = true;
        let seq = match self.record_seq[n as usize] {
            0 => 1,
            s => s,
        };
        self.record_seq[n as usize] = seq;
        if n >= self.mft_records {
            // Grow the MFT by 64 records at a time, as NTFS does.
            self.mft_records = (n + 1).div_ceil(64) * 64;
            for m in n + 1..self.mft_records {
                if self.record_seq[m as usize] == 0 {
                    let rec = RecordBuilder::new().finish(m, 0, 0, 0, 0);
                    self.write_record(m, rec);
                }
            }
        }
        (n, seq)
    }

    fn tick(&mut self) -> u64 {
        self.clock += SECOND;
        self.clock
    }

    // -----------------------------------------------------------------------
    // Public API

    pub fn root(&self) -> Node {
        Node(0)
    }

    pub fn cluster_size(&self) -> u64 {
        self.cs
    }

    pub fn cluster_count(&self) -> u64 {
        self.clusters
    }

    pub fn record_size(&self) -> usize {
        RECORD
    }

    pub fn cluster_off(&self, lcn: u64) -> u64 {
        lcn * self.cs
    }

    /// Whether cluster `lcn` holds anything: file data, system files or
    /// the MFT zone.
    pub fn cluster_in_use(&self, lcn: u64) -> bool {
        let i = lcn as usize;
        self.used.get(i).copied().unwrap_or(false) || self.reserved.get(i).copied().unwrap_or(false)
    }

    /// The time (a FILETIME) the volume's clock shows: the last file made.
    pub fn now(&self) -> u64 {
        self.clock
    }

    pub fn mft_lcn(&self) -> u64 {
        self.mft_lcn
    }

    pub fn mirror_lcn(&self) -> u64 {
        self.mirr_lcn
    }

    /// The MFT record number of a file.
    pub fn record_number(&self, n: Node) -> u64 {
        self.files[n.0].record
    }

    /// The extension records holding a file's data, if any.
    pub fn extension_records(&self, n: Node) -> Vec<u64> {
        self.files[n.0].ext.iter().map(|e| e.0).collect()
    }

    /// Byte offset of a file's base record in the image.
    pub fn record_offset(&self, n: Node) -> u64 {
        self.record_pos(self.files[n.0].record)
    }

    /// Byte offset of MFT record `number` in the image.
    pub fn record_offset_of(&self, number: u64) -> u64 {
        self.record_pos(number)
    }

    /// The clusters holding a file's data, in file order.
    pub fn clusters(&self, n: Node) -> Vec<u64> {
        self.files[n.0]
            .pieces
            .iter()
            .flat_map(|p| match *p {
                Piece::At { lcn, clusters } => (lcn..lcn + clusters).collect(),
                Piece::Sparse { .. } => Vec::new(),
            })
            .collect()
    }

    pub fn mkdir(&mut self, parent: Node, name: &str) -> Node {
        let time = self.tick();
        let (record, seq) = self.take_record();
        let parent_seq = self.files[parent.0].seq;
        self.files.push(FileRec {
            record,
            ext: Vec::new(),
            seq,
            parent: Some(parent),
            parent_seq,
            name: name.to_string(),
            is_dir: true,
            resident: None,
            pieces: Vec::new(),
            size: 0,
            opts: FileOptions::default(),
            time,
            deleted: false,
        });
        let parent_ref = file_ref(self.files[parent.0].record, parent_seq);
        self.write_dir_record(record, seq, name, parent_ref, time, 0);
        self.sync_mft_allocation();
        Node(self.files.len() - 1)
    }

    pub fn add_file(&mut self, parent: Node, name: &str, data: &[u8], layout: Layout) -> Node {
        self.add_file_with(parent, name, data, layout, FileOptions::default())
    }

    pub fn add_file_with(&mut self, parent: Node, name: &str, data: &[u8], layout: Layout, opts: FileOptions) -> Node {
        let time = self.tick();
        let (record, seq) = self.take_record();
        let clusters = self.clusters_for(data.len() as u64);
        let mut stored: Option<Vec<u8>> = None;
        let (resident, pieces) = match layout {
            Layout::Resident => (Some(data.to_vec()), Vec::new()),
            Layout::Contiguous if opts.compressed && clusters > 0 => {
                let (pieces, s) = self.compressed_pieces(data);
                stored = Some(s);
                (None, pieces)
            }
            Layout::Contiguous if clusters == 0 => (None, Vec::new()),
            Layout::Contiguous => (None, vec![Piece::At { lcn: self.alloc(clusters), clusters }]),
            Layout::At(lcn) => {
                self.mark(lcn, clusters, true);
                (None, vec![Piece::At { lcn, clusters }])
            }
            Layout::Pieces(p) => {
                let total: u64 = p.iter().map(piece_clusters).sum();
                assert!(total >= clusters, "pieces too short for the data");
                for piece in &p {
                    if let Piece::At { lcn, clusters } = *piece {
                        self.mark(lcn, clusters, true);
                    }
                }
                (None, p)
            }
        };
        if !pieces.is_empty() {
            self.write_pieces(&pieces, stored.as_deref().unwrap_or(data));
        }
        let ext = if opts.attribute_list {
            let n = if pieces.len() >= 2 { 2 } else { 1 };
            (0..n).map(|_| self.take_record()).collect()
        } else {
            Vec::new()
        };
        let parent_seq = self.files[parent.0].seq;
        self.files.push(FileRec {
            record,
            ext,
            seq,
            parent: Some(parent),
            parent_seq,
            name: name.to_string(),
            is_dir: false,
            resident,
            pieces,
            size: data.len() as u64,
            opts,
            time,
            deleted: false,
        });
        let node = Node(self.files.len() - 1);
        self.write_file(node);
        self.sync_mft_allocation();
        node
    }

    /// Allocate a compressed file unit by unit (16 clusters each). Returns
    /// its pieces and the bytes to write through them: each unit's stored
    /// form, padded to the unit.
    fn compressed_pieces(&mut self, data: &[u8]) -> (Vec<Piece>, Vec<u8>) {
        assert!(self.cs <= 4096, "NTFS only compresses with clusters up to 4 KiB");
        let unit = (16 * self.cs) as usize;
        let mut pieces = Vec::new();
        let mut stored = Vec::new();
        for chunk in data.chunks(unit) {
            let packed = crate::lznt1::compress(chunk);
            let n = (packed.len() as u64).div_ceil(self.cs);
            let at = stored.len();
            if chunk.iter().all(|&b| b == 0) {
                pieces.push(Piece::Sparse { clusters: 16 });
            } else if n < 16 {
                pieces.push(Piece::At { lcn: self.alloc(n), clusters: n });
                pieces.push(Piece::Sparse { clusters: 16 - n });
                stored.extend(packed);
            } else {
                pieces.push(Piece::At { lcn: self.alloc(16), clusters: 16 });
                stored.extend(chunk);
            }
            stored.resize(at + unit, 0);
        }
        (pieces, stored)
    }

    /// Write a file's base record (and extension records).
    fn write_file(&mut self, node: Node) {
        let f = self.files[node.0].clone();
        let in_use = if f.deleted { 0 } else { 0x01 };
        let seq = self.record_seq[f.record as usize];
        let parent_ref = file_ref(self.files[f.parent.map_or(0, |p| p.0)].record, f.parent_seq);
        let mut si_attrs = 0x20u32; // archive
        let mut data_flags = 0u16;
        let mut cu = 0u16;
        if f.opts.compressed {
            si_attrs |= 0x0800;
            data_flags |= 0x0001;
            cu = 4;
        }
        if f.opts.encrypted {
            si_attrs |= 0x4000;
            data_flags |= 0x4000;
        }
        // A compressed file's holes are part of its compression.
        if !f.opts.compressed && f.pieces.iter().any(|p| matches!(p, Piece::Sparse { .. })) {
            si_attrs |= 0x0200;
            data_flags |= 0x8000;
        }
        let alloc = f.pieces.iter().map(piece_clusters).sum::<u64>() * self.cs;
        let sizes = (alloc, f.size, f.opts.initialized.unwrap_or(f.size));

        let mut names: Vec<(String, u8)> = Vec::new();
        match f.opts.name_kind {
            NameKind::Win32AndDos => names.push((f.name.clone(), 3)),
            NameKind::Win32WithDos(short) => {
                names.push((short.to_string(), 2));
                names.push((f.name.clone(), 1));
            }
            NameKind::Posix => names.push((f.name.clone(), 0)),
        }

        // The data attribute(s): one, or two halves when split over two
        // extension records.
        let halves: Vec<(Vec<Piece>, u64)> = if f.ext.len() == 2 {
            let k = f.pieces.len() / 2;
            let first: u64 = f.pieces[..k].iter().map(piece_clusters).sum();
            vec![(f.pieces[..k].to_vec(), 0), (f.pieces[k..].to_vec(), first)]
        } else {
            vec![(f.pieces.clone(), 0)]
        };
        let write_data = |r: &mut RecordBuilder, half: usize| -> u16 {
            match &f.resident {
                Some(d) => r.resident(at::DATA, "", d, 0),
                None if f.pieces.is_empty() => r.resident(at::DATA, "", &[], 0),
                None => {
                    let (pieces, vcn) = &halves[half];
                    // Only the first piece of a split attribute carries sizes.
                    let s = if *vcn == 0 { sizes } else { (0, 0, 0) };
                    r.non_resident(at::DATA, "", pieces, *vcn, s, data_flags, cu)
                }
            }
        };

        let mut base = RecordBuilder::new();
        base.resident(at::STANDARD_INFORMATION, "", &standard_information(f.time, si_attrs), 0);
        if f.ext.is_empty() {
            for (name, ns) in &names {
                base.resident(
                    at::FILE_NAME,
                    "",
                    &file_name_value(parent_ref, name, *ns, f.time, (alloc, f.size), si_attrs),
                    0,
                );
            }
            write_data(&mut base, 0);
        } else {
            // Extension records first, to learn the data attributes' ids.
            let mut list: Vec<(u32, u64, u64, u16)> = Vec::new();
            // List entries keep the sequence numbers from when the file was
            // made: deleting doesn't rewrite the list.
            for (i, &(x, made_seq)) in f.ext.iter().enumerate() {
                let mut r = RecordBuilder::new();
                let id = write_data(&mut r, i);
                let xseq = self.record_seq[x as usize];
                list.push((at::DATA, halves.get(i).map_or(0, |h| h.1), file_ref(x, made_seq), id));
                let rec = r.finish(x, xseq, in_use, file_ref(f.record, f.seq), 0);
                self.write_record(x, rec);
            }
            // The base record: SI (id 0), the list (id 1), then the names.
            let fn_ids: Vec<u16> = (0..names.len() as u16).map(|i| i + 2).collect();
            let mut entries = vec![(at::STANDARD_INFORMATION, 0, file_ref(f.record, f.seq), 0u16)];
            entries.push((at::ATTRIBUTE_LIST, 0, file_ref(f.record, f.seq), 1));
            for id in &fn_ids {
                entries.push((at::FILE_NAME, 0, file_ref(f.record, f.seq), *id));
            }
            entries.extend(list);
            let mut value = Vec::new();
            for (ty, vcn, seg, id) in entries {
                let mut e = vec![0u8; 0x20];
                put32(&mut e, 0, ty);
                put16(&mut e, 4, 0x20);
                e[7] = 0x1A;
                put64(&mut e, 8, vcn);
                put64(&mut e, 0x10, seg);
                put16(&mut e, 0x18, id);
                value.extend(e);
            }
            base.resident(at::ATTRIBUTE_LIST, "", &value, 0);
            for (name, ns) in &names {
                base.resident(
                    at::FILE_NAME,
                    "",
                    &file_name_value(parent_ref, name, *ns, f.time, (alloc, f.size), si_attrs),
                    0,
                );
            }
        }
        // A Win32 name and its DOS alias count as one link.
        let rec = base.finish(f.record, seq, in_use, 0, 1);
        self.write_record(f.record, rec);
    }

    /// Delete a file, or a folder and everything in it, the way NTFS does:
    /// each record's in-use flag is cleared and its sequence number bumped,
    /// and its clusters are freed. Names, times and runlists stay.
    pub fn delete(&mut self, node: Node) {
        let children: Vec<Node> = (0..self.files.len())
            .filter(|&i| self.files[i].parent == Some(node) && !self.files[i].deleted)
            .map(Node)
            .collect();
        for c in children {
            self.delete(c);
        }
        let f = self.files[node.0].clone();
        assert!(f.parent.is_some(), "can't delete the root");
        for p in &f.pieces {
            if let Piece::At { lcn, clusters } = *p {
                self.mark(lcn, clusters, false);
            }
        }
        for r in std::iter::once(f.record).chain(f.ext.iter().map(|e| e.0)) {
            self.record_in_use[r as usize] = false;
            self.record_seq[r as usize] = bump(self.record_seq[r as usize]);
        }
        self.files[node.0].deleted = true;
        if f.is_dir {
            let seq = self.record_seq[f.record as usize];
            let parent_ref = file_ref(self.files[f.parent.map_or(0, |p| p.0)].record, f.parent_seq);
            let mut r = RecordBuilder::new();
            r.resident(at::STANDARD_INFORMATION, "", &standard_information(f.time, 0), 0);
            r.resident(at::FILE_NAME, "", &file_name_value(parent_ref, &f.name, 3, f.time, (0, 0), 0x1000_0000), 0);
            r.resident(at::INDEX_ROOT, "$I30", &empty_index_root(self.cs), 0);
            let rec = r.finish(f.record, seq, 0x02, 0, 1);
            self.write_record(f.record, rec);
        } else {
            self.write_file(node);
        }
        self.sync_mft_allocation();
    }

    /// Tear a file's base record: block `block` (0 or 1) no longer ends in
    /// the update sequence number, as if that sector was never written.
    pub fn tear(&mut self, node: Node, block: usize) {
        let off = self.record_offset(node) as usize + (block + 1) * 512 - 2;
        self.bytes[off] ^= 0x5A;
    }

    /// Overwrite bytes anywhere in the image.
    pub fn poke(&mut self, offset: u64, data: &[u8]) {
        let o = offset as usize;
        self.bytes[o..o + data.len()].copy_from_slice(data);
    }

    /// Format again over the existing contents, like `mkntfs -Q`: same
    /// layout, new system files, an empty root and a cleared bitmap. User
    /// records past the first 64 are left where they were.
    pub fn quick_format(&mut self) {
        self.write_fresh_metadata();
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// The volume as partition 1 of an MBR disk, starting `pad` bytes in
    /// (type 0x07, as Windows writes for NTFS). Both boot sectors record
    /// the partition's start in their "hidden sectors" field, as Windows does.
    pub fn into_mbr_disk(mut self, pad: u64) -> Vec<u8> {
        assert!(pad >= 512 && pad.is_multiple_of(512));
        let hidden = ((pad / SECTOR) as u32).to_le_bytes();
        let backup = (self.total_sectors * SECTOR) as usize;
        self.bytes[0x1C..0x20].copy_from_slice(&hidden);
        self.bytes[backup + 0x1C..backup + 0x20].copy_from_slice(&hidden);
        let mut disk = vec![0u8; pad as usize];
        let e = &mut disk[446..462];
        e[4] = 0x07;
        e[8..12].copy_from_slice(&((pad / SECTOR) as u32).to_le_bytes());
        e[12..16].copy_from_slice(&((self.bytes.len() as u64 / SECTOR) as u32).to_le_bytes());
        disk[510] = 0x55;
        disk[511] = 0xAA;
        disk.extend_from_slice(&self.bytes);
        disk
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_signed_encoding() {
        assert_eq!(signed_bytes(0x7F), vec![0x7F]);
        assert_eq!(signed_bytes(0x80), vec![0x80, 0x00]);
        assert_eq!(signed_bytes(-1), vec![0xFF]);
        assert_eq!(signed_bytes(-129), vec![0x7F, 0xFF]);
        assert_eq!(
            encode_runs(&[
                Piece::At { lcn: 0x100, clusters: 4 },
                Piece::Sparse { clusters: 2 },
                Piece::At { lcn: 0x80, clusters: 1 }
            ]),
            vec![0x21, 4, 0x00, 0x01, 0x01, 2, 0x11, 1, 0x80, 0]
        );
    }

    #[test]
    fn boot_sector_and_backup() {
        let img = NtfsImage::format(8 << 20, 4096, "T");
        let b = img.bytes();
        assert_eq!(&b[3..11], b"NTFS    ");
        assert_eq!(&b[..512], &b[b.len() - 512..]);
        assert_eq!(u64::from_le_bytes(b[0x28..0x30].try_into().unwrap()), (8 << 20) / 512 - 1);
        let mft = (img.mft_lcn() * 4096) as usize;
        assert_eq!(&b[mft..mft + 4], b"FILE");
    }
}
