//! Turning MFT records into a [`Listing`].
//!
//! 1. Every record of `$MFT` is read, live or deleted. A base record's
//!    attributes are gathered from it and, through its `$ATTRIBUTE_LIST`,
//!    from its extension records.
//! 2. Optionally, free clusters are searched for `FILE` records that are no
//!    longer part of `$MFT` (left over from before a quick format).
//! 3. The tree is built from each record's parent reference. A reference
//!    only counts if its sequence number fits the parent: equal for a live
//!    folder, or one less for a deleted one (freeing a record bumps it).
//!    Files whose folder is gone are grouped under "Lost folders".
//! 4. Clusters are given one rightful owner: records in use now beat
//!    everything, then in-use records beat deleted ones, then newer beats
//!    older. Deleted files are then classified against the owners and
//!    `$Bitmap`.

use foundling_block::diag::Tally;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::{ControlFlow, Range};

use foundling_block::read_tolerant;
use foundling_core::{EntryId, EntryKind, Evidence, Extent, Listing, NewEntry, Origin, Recoverability, push_extent};

use crate::attr::{FileName, StandardInfo, file_attr, parse_attribute_list};
use crate::record::{FIXUP_BLOCK, FileRef, Form, NonResidentHeader, attributes, ty};
use crate::runlist::{Run, Runlist, decode};
use crate::time;
use crate::volume::{LoadedRecord, MFT_CHUNK, NtfsVolume, ScanOptions, ScanProgress, Seg, rec};

/// Something about a file Foundling can't restore faithfully, with a
/// plain-language explanation.
///
/// Ordinary Windows compression (LZNT1) isn't one: it's decompressed (see
/// [`foundling_core::Evidence::Lznt1`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limitation {
    /// Compressed with settings Windows never uses (clusters over 4 KiB,
    /// or a nonsensical unit size): most likely a damaged record.
    Compressed,
    /// EFS encryption. The clusters hold ciphertext.
    Encrypted,
}

impl Limitation {
    pub fn message(&self) -> String {
        match self {
            Self::Compressed => "compressed by Windows in an unusual way Foundling can't read".into(),
            Self::Encrypted => {
                "encrypted by Windows (EFS); it can only be opened on the Windows account that encrypted it".into()
            }
        }
    }
}

/// A scan's listing plus the limitations found along the way.
#[derive(Debug, Clone, Default)]
pub struct ScanResult {
    pub listing: Listing,
    /// Entries whose data can't be restored as listed, and why. Their
    /// recoverability is [`Recoverability::Damaged`] (or worse).
    pub limitations: Vec<(EntryId, Limitation)>,
    /// The MFT record each entry read from `$MFT` came from (records found
    /// only in free space aren't listed).
    pub records: Vec<(EntryId, RecordId)>,
}

/// Which MFT record an entry came from, and in which life of it: freeing
/// a record bumps its sequence number, and reusing it keeps the new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RecordId {
    pub number: u64,
    pub seq: u16,
    pub in_use: bool,
}

impl RecordId {
    /// The sequence number the file had while it existed: a deleted
    /// record's was bumped once when it was freed.
    pub fn life(&self) -> u16 {
        if self.in_use || self.seq == 0 {
            self.seq
        } else if self.seq == 1 {
            u16::MAX
        } else {
            self.seq - 1
        }
    }
}

/// Bytes of free space read at a time by the orphan scan.
const ORPHAN_CHUNK: u64 = 4 << 20;
/// An attribute list is at most 256 KiB in practice.
const MAX_ATTRIBUTE_LIST: u64 = 1 << 20;
/// More extension records than this for one file is corruption.
const MAX_SEGMENTS: usize = 4096;

/// One unnamed `$DATA` attribute (or a piece of one, for files whose
/// runlist is spread over extension records).
#[derive(Debug, Clone)]
pub(crate) enum DataPiece {
    Resident { len: u64, extents: Vec<Extent> },
    NonResident { header: NonResidentHeader, runs: Runlist, compressed: bool, encrypted: bool },
}

impl DataPiece {
    pub fn start_vcn(&self) -> u64 {
        match self {
            Self::Resident { .. } => 0,
            Self::NonResident { header, .. } => header.start_vcn,
        }
    }
}

/// A file's attributes, gathered from its base record and its extension
/// records.
#[derive(Debug, Clone, Default)]
pub(crate) struct Assembled {
    pub std_info: Option<StandardInfo>,
    pub names: Vec<FileName>,
    pub data: Vec<DataPiece>,
    /// Every allocated run of every non-resident attribute, data included:
    /// clusters this record claims.
    pub claims: Vec<Run>,
    pub has_index_root: bool,
    pub has_attribute_list: bool,
    /// The attribute list was read whole and every record it names was found.
    pub list_complete: bool,
    /// Small resident values the volume record needs (name, version).
    pub small_values: Vec<(u32, Vec<u8>)>,
}

/// The volume ranges holding a resident value. Where the value crosses
/// the end of a 512-byte block, its two bytes are in the update sequence
/// array on disk, not in place, and the extents say so.
fn resident_extents(r: &LoadedRecord, value: Range<usize>) -> Option<Vec<Extent>> {
    let mut out = Vec::new();
    let mut push = |rec_off: usize, len: usize| -> Option<()> {
        let vol = r.vol_offset(rec_off)?;
        // A piece never crosses a segment: segments split at cluster
        // boundaries, which are multiples of 512 bytes.
        r.vol_offset(rec_off + len - 1)?;
        push_extent(&mut out, Extent { offset: vol, len: len as u64 });
        Some(())
    };
    let mut pos = value.start;
    while pos < value.end {
        let block = pos / FIXUP_BLOCK;
        let fix = block * FIXUP_BLOCK + FIXUP_BLOCK - 2;
        if pos < fix {
            let end = value.end.min(fix);
            push(pos, end - pos)?;
            pos = end;
        } else {
            let end = value.end.min(fix + 2);
            push(r.fixups.saved_bytes_offset(block) + (pos - fix), end - pos)?;
            pos = end;
        }
    }
    Some(out)
}

/// Read a non-resident value of at most `cap` bytes. `None` if any of it is
/// unreadable or not allocated.
fn read_nonresident(vol: &NtfsVolume, runs: &Runlist, size: u64, cap: u64) -> Option<Vec<u8>> {
    if size > cap || !runs.is_complete() {
        return None;
    }
    let cs = vol.boot().cluster_size();
    let mut out = vec![0u8; size as usize];
    let mut covered = 0u64;
    for r in &runs.runs {
        let start = r.vcn.checked_mul(cs)?;
        if start >= size {
            break;
        }
        let n = r.len.saturating_mul(cs).min(size - start);
        let off = vol.boot().cluster_offset(r.lcn?)?;
        let rep = read_tolerant(&**vol.source(), off, &mut out[start as usize..(start + n) as usize]);
        if !rep.is_complete() {
            return None;
        }
        covered = covered.max(start + n);
    }
    (covered >= size).then_some(out)
}

fn collect(r: &LoadedRecord, out: &mut Assembled) {
    for a in attributes(&r.buf, &r.header, &r.fixups) {
        let unnamed = a.name.is_empty();
        match &a.form {
            Form::Resident { value } => {
                let v = &r.buf[value.clone()];
                match a.ty {
                    ty::STANDARD_INFORMATION if out.std_info.is_none() => out.std_info = StandardInfo::parse(v),
                    ty::FILE_NAME => out.names.extend(FileName::parse(v)),
                    ty::DATA if unnamed => {
                        if let Some(extents) = resident_extents(r, value.clone()) {
                            out.data.push(DataPiece::Resident { len: v.len() as u64, extents });
                        }
                    }
                    ty::INDEX_ROOT if a.name == "$I30" => out.has_index_root = true,
                    ty::VOLUME_NAME | ty::VOLUME_INFORMATION => out.small_values.push((a.ty, v.to_vec())),
                    _ => {}
                }
            }
            Form::NonResident(h) => {
                let runs = decode(&r.buf[h.runlist.clone()], h.start_vcn);
                out.claims.extend(runs.runs.iter().filter(|r| r.lcn.is_some()));
                if a.ty == ty::DATA && unnamed {
                    out.data.push(DataPiece::NonResident {
                        header: h.clone(),
                        runs,
                        compressed: a.is_compressed(),
                        encrypted: a.is_encrypted(),
                    });
                }
            }
        }
    }
}

/// Gather a base record's attributes, following its `$ATTRIBUTE_LIST` to
/// extension records obtained through `fetch`.
pub(crate) fn assemble(
    vol: &NtfsVolume,
    base: &LoadedRecord,
    fetch: &mut dyn FnMut(FileRef) -> Option<LoadedRecord>,
) -> Assembled {
    let mut out = Assembled { list_complete: true, ..Assembled::default() };
    collect(base, &mut out);

    let list = attributes(&base.buf, &base.header, &base.fixups).into_iter().find(|a| a.ty == ty::ATTRIBUTE_LIST);
    let Some(list) = list else { return out };
    out.has_attribute_list = true;
    let value = match &list.form {
        Form::Resident { value } => Some(base.buf[value.clone()].to_vec()),
        Form::NonResident(h) => {
            read_nonresident(vol, &decode(&base.buf[h.runlist.clone()], h.start_vcn), h.data_size, MAX_ATTRIBUTE_LIST)
        }
    };
    let Some(value) = value else {
        out.list_complete = false;
        return out;
    };
    let (entries, complete) = parse_attribute_list(&value);
    out.list_complete &= complete;
    let mut seen = HashSet::new();
    for e in entries {
        if e.segment.record == base.number || !seen.insert(e.segment.record) {
            continue;
        }
        if seen.len() > MAX_SEGMENTS {
            out.list_complete = false;
            break;
        }
        let ext = fetch(e.segment).filter(|x| {
            x.header.base.is_some_and(|b| b.record == base.number && b.matches(base.header.seq, base.header.in_use()))
        });
        match ext {
            Some(x) => collect(&x, &mut out),
            None => out.list_complete = false,
        }
    }
    out
}

/// Which MFT a record came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Space {
    /// The volume's current `$MFT`.
    Current,
    /// Found in free space: an older MFT's record.
    Old,
}

/// How a file's data is laid out, as far as it can be trusted.
#[derive(Debug, Clone, Default)]
struct DataLayout {
    size: u64,
    extents: Vec<Extent>,
    /// Clusters holding the file's data, in file order.
    clusters: Vec<Range<u64>>,
    evidence: Vec<Evidence>,
    limitation: Option<Limitation>,
    /// The layout breaks off here (a gap in the runlist): verdict Damaged.
    broken: bool,
}

#[derive(Debug, Clone)]
struct Item {
    space: Space,
    number: u64,
    seq: u16,
    in_use: bool,
    is_dir: bool,
    name: Option<FileName>,
    std_info: Option<StandardInfo>,
    record_offset: Option<u64>,
    intact: bool,
    layout: DataLayout,
    claims: Vec<Range<u64>>,
    entry: Option<EntryId>,
    /// The file's other hard links: one name per other folder it's in.
    links: Vec<FileName>,
    /// For a hard link's copy of an item: the item it copies. It shares
    /// the data, but claims no clusters of its own.
    link_of: Option<usize>,
}

impl Item {
    fn hidden_by_number(&self) -> bool {
        self.number < rec::FIRST_USER
    }

    /// When the data was last written, as best the record says. A copied
    /// file keeps its old modification time but gets a new creation time.
    fn written(&self) -> u64 {
        let si = self.std_info.unwrap_or_default();
        si.modified.max(si.created)
    }
}

fn layout_data(vol: &NtfsVolume, a: &Assembled, name: Option<&FileName>, si_attrs: u32) -> DataLayout {
    let cs = vol.boot().cluster_size();
    let total_clusters = vol.boot().cluster_count();
    let mut l = DataLayout::default();
    let mut pieces: Vec<&DataPiece> = a.data.iter().collect();
    pieces.sort_by_key(|p| p.start_vcn());

    if let Some(DataPiece::Resident { len, extents }) = pieces.iter().find(|p| matches!(p, DataPiece::Resident { .. }))
    {
        l.size = *len;
        l.extents = extents.clone();
        return l;
    }
    let Some(DataPiece::NonResident { header: first, compressed, encrypted, .. }) =
        pieces.first().filter(|p| p.start_vcn() == 0)
    else {
        // No data attribute survived. Only an empty file is fine like that.
        // The name's copy of the size is shown, but never more than the
        // volume could hold.
        l.size = name.map_or(0, |n| n.real_size).min(vol.boot().volume_bytes());
        if l.size > 0 || !a.list_complete {
            l.broken = true;
        }
        return l;
    };
    l.size = first.data_size;
    let mut needed = l.size.div_ceil(cs);
    let mut claims_only = false;
    // Compressed data is laid out in whole units: read the runlist to the
    // end of the last one, since whether a unit is compressed depends on
    // all of it. (Only the data attribute's own flag counts: a file can
    // be marked compressed while its data was written before that.)
    let mut unit_clusters: Option<u64> = None;
    if *encrypted || si_attrs & file_attr::ENCRYPTED != 0 {
        l.limitation = Some(Limitation::Encrypted);
        claims_only = true;
    } else if *compressed {
        match compression_unit_clusters(cs, first.compression_unit) {
            Some(n) => {
                unit_clusters = Some(n);
                needed = needed.next_multiple_of(n);
                l.evidence.push(Evidence::Lznt1 { unit: n * cs });
            }
            None => {
                l.limitation = Some(Limitation::Compressed);
                claims_only = true;
            }
        }
    }

    if let Some(lim) = l.limitation {
        // Never restored, so it can't come back as zeros or ciphertext.
        l.evidence.push(Evidence::Unsupported { reason: lim.message() });
    }

    let mut vcn = 0u64;
    let mut extents_open = !claims_only;
    // Where the extents stopped describing the file, if they did.
    let mut closed_at: Option<u64> = None;
    let mut complete = true;
    'pieces: for p in &pieces {
        let DataPiece::NonResident { header, runs, .. } = p else { continue };
        if vcn >= needed {
            break;
        }
        if header.start_vcn != vcn {
            complete = false;
            break;
        }
        for r in &runs.runs {
            if vcn >= needed {
                break 'pieces;
            }
            let take = r.len.min(needed - vcn);
            match r.lcn {
                None => {
                    // A sparse hole: zeros with no clusters. Restored as zeros.
                    if extents_open {
                        let (offset, len) = (vcn * cs, take * cs);
                        match l.evidence.last_mut() {
                            Some(Evidence::SparseHole { offset: o, len: n }) if *o + *n == offset => *n += len,
                            _ => l.evidence.push(Evidence::SparseHole { offset, len }),
                        }
                    }
                }
                Some(lcn) => {
                    let end = (lcn + take).min(total_clusters);
                    if end < lcn + take {
                        if !l.evidence.contains(&Evidence::DataOutOfRange) {
                            l.evidence.push(Evidence::DataOutOfRange);
                        }
                        if extents_open {
                            l.broken = true;
                        }
                    }
                    if lcn < end {
                        l.clusters.push(lcn..end);
                        if extents_open {
                            push_extent(&mut l.extents, Extent { offset: lcn * cs, len: (end - lcn) * cs });
                        }
                    }
                    if end < lcn + take && extents_open {
                        extents_open = false;
                        closed_at = Some((vcn + (end.saturating_sub(lcn))) * cs);
                    }
                }
            }
            vcn += take;
        }
        // A runlist that ends early or a gap before the next piece breaks
        // the file here.
        if !runs.is_complete() {
            complete = false;
            break;
        }
    }
    if let Some(n) = unit_clusters
        && complete
        && vcn < needed
        && vcn >= l.size.div_ceil(cs)
        && extents_open
    {
        // A runlist may stop short of the last unit's end: like a hole,
        // that marks the unit as compressed.
        let (offset, len) = (vcn.saturating_mul(cs), (needed - vcn).saturating_mul(cs));
        match l.evidence.last_mut() {
            Some(Evidence::SparseHole { offset: o, len: k }) if *o + *k == offset => *k += len,
            _ => l.evidence.push(Evidence::SparseHole { offset, len }),
        }
        debug_assert!(needed.is_multiple_of(n));
        vcn = needed;
    }
    if vcn < needed {
        complete = false;
    }
    let mut good = closed_at.unwrap_or(vcn.saturating_mul(cs)).min(l.size);
    if let Some(n) = unit_clusters {
        // A compressed unit is only good whole.
        good -= good % (n * cs);
    }
    // A size that neither the runlist nor the volume could hold is
    // corruption, not a file: never let it turn into a restore that writes
    // zeros forever. (Sparse files may legitimately be larger than the
    // volume, within reason.)
    let backed: u64 = pieces
        .iter()
        .filter_map(|p| if let DataPiece::NonResident { runs, .. } = p { Some(runs.clusters()) } else { None })
        .fold(0u64, u64::saturating_add)
        .saturating_mul(cs);
    let vol_bytes = vol.boot().volume_bytes();
    if l.size > vol_bytes && (l.size > backed || backed > vol_bytes.saturating_mul(64)) {
        l.size = good;
        if !l.evidence.contains(&Evidence::DataOutOfRange) {
            l.evidence.push(Evidence::DataOutOfRange);
        }
        l.broken = true;
    }
    if !complete {
        if l.limitation.is_none() {
            l.evidence.push(Evidence::DamagedFrom { offset: good });
            l.broken = true;
        }
    } else if !claims_only {
        // NTFS keeps a deleted file's runlist, so its clusters are known
        // exactly: the equivalent of a surviving allocation chain.
        l.evidence.push(Evidence::ChainFollowed);
    }
    if !claims_only && first.initialized_size < l.size {
        l.evidence.push(Evidence::ValidDataLength { valid: first.initialized_size });
    }
    l
}

/// Clusters per compression unit, for a data attribute's `compression_unit`
/// (a power of two). Windows uses 16 clusters and never compresses with
/// clusters over 4 KiB; anything else that still makes sense is accepted,
/// up to [`foundling_core::MAX_COMPRESSION_UNIT`].
fn compression_unit_clusters(cluster_size: u64, exponent: u16) -> Option<u64> {
    if cluster_size > 4096 || !(1..=8).contains(&exponent) {
        return None;
    }
    let n = 1u64 << exponent;
    (n * cluster_size <= foundling_core::MAX_COMPRESSION_UNIT).then_some(n)
}

/// Pick the name to show: a long Windows name over a POSIX one over the
/// 8.3 alias. Among hard links, the first wins.
fn best_name<'a>(names: impl IntoIterator<Item = &'a FileName>) -> Option<&'a FileName> {
    names.into_iter().enumerate().max_by_key(|(i, n)| (n.namespace.preference(), std::cmp::Reverse(*i))).map(|(_, n)| n)
}

/// A file's hard links in folders other than `primary`'s: the best name in
/// each. (A second name in the same folder adds nothing worth listing.)
fn other_links(names: &[FileName], primary: &FileName) -> Vec<FileName> {
    let mut parents: Vec<FileRef> = names.iter().map(|n| n.parent).filter(|p| *p != primary.parent).collect();
    parents.sort_unstable();
    parents.dedup();
    parents.iter().filter_map(|p| best_name(names.iter().filter(|n| n.parent == *p)).cloned()).collect()
}

fn merge_ranges(mut v: Vec<Range<u64>>) -> Vec<Range<u64>> {
    v.retain(|r| !r.is_empty());
    v.sort_by_key(|r| r.start);
    let mut out: Vec<Range<u64>> = Vec::with_capacity(v.len());
    for r in v {
        match out.last_mut() {
            Some(l) if r.start <= l.end => l.end = l.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

fn make_item(vol: &NtfsVolume, space: Space, r: &LoadedRecord, a: &Assembled) -> Option<Item> {
    let name = best_name(&a.names).cloned();
    let si_attrs = a.std_info.map_or(0, |s| s.attributes);
    let is_dir = r.header.is_dir() || a.has_index_root || name.as_ref().is_some_and(|n| n.is_dir());
    let layout = if is_dir { DataLayout::default() } else { layout_data(vol, a, name.as_ref(), si_attrs) };
    // A record with neither a name nor data is an empty slot.
    if name.is_none() && (is_dir || layout.size == 0) {
        return None;
    }
    let mut claims: Vec<Range<u64>> =
        a.claims.iter().filter_map(|r| r.lcn.map(|l| l..l.saturating_add(r.len))).collect();
    claims.extend(layout.clusters.iter().cloned());
    Some(Item {
        space,
        number: r.number,
        seq: r.header.seq,
        in_use: r.header.in_use(),
        is_dir,
        std_info: a.std_info,
        record_offset: r.vol_offset(0),
        intact: r.fixups.is_intact() && a.list_complete,
        layout,
        claims: merge_ranges(claims),
        entry: None,
        links: match &name {
            Some(n) if !is_dir => other_links(&a.names, n),
            _ => Vec::new(),
        },
        name,
        link_of: None,
    })
}

/// Where an item hangs in the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Parent {
    Root,
    Item(usize),
    /// The folder with this record number is gone (or was reused).
    Lost(Space, u64),
    /// No name survived.
    Nameless(Space),
}

/// Slice a chunk's segments and missing ranges down to one record.
fn slice_record(segs: &[Seg], missing: &[Range<usize>], at: usize, len: usize) -> (Vec<Seg>, Vec<Range<usize>>) {
    let end = at + len;
    let s = segs
        .iter()
        .filter_map(|s| {
            let a = s.rec_off.max(at);
            let b = (s.rec_off + s.len).min(end);
            (a < b).then(|| Seg { rec_off: a - at, vol_off: s.vol_off + (a - s.rec_off) as u64, len: b - a })
        })
        .collect();
    let m = missing
        .iter()
        .filter_map(|m| {
            let a = m.start.max(at);
            let b = m.end.min(end);
            (a < b).then(|| a - at..b - at)
        })
        .collect();
    (s, m)
}

struct Scanner<'a> {
    vol: &'a NtfsVolume,
    items: Vec<Item>,
    stopped: bool,
}

impl NtfsVolume {
    /// Scan the volume: every MFT record, live or deleted, then optionally
    /// records left in free space. The listing comes with the limitations
    /// found (encrypted files, and files compressed with settings Windows
    /// never uses).
    pub fn scan_detailed(
        &self,
        opts: ScanOptions,
        progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
    ) -> ScanResult {
        let mut s = Scanner { vol: self, items: Vec::new(), stopped: false };
        s.read_mft(progress);
        if opts.orphan_scan && !s.stopped {
            s.orphan_scan(progress);
        }
        s.into_result()
    }
}

impl Scanner<'_> {
    fn read_mft(&mut self, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) {
        let vol = self.vol;
        let rs = vol.record_size();
        let total = vol.mft.records;
        let per_chunk = (MFT_CHUNK / rs as u64).max(1);
        let mut buf = vec![0u8; per_chunk as usize * rs];
        let mut n = 0u64;
        let mut skipped = Tally::new(module_path!(), "NTFS: MFT records skipped");
        let mut blank = 0u64;
        while n < total {
            if progress(ScanProgress::ReadingMft { done_records: n, total_records: total }).is_break() {
                skipped.log(log::Level::Info);
                self.stopped = true;
                return;
            }
            let count = per_chunk.min(total - n);
            let chunk = &mut buf[..count as usize * rs];
            let (segs, missing) = vol.read_mft(n * rs as u64, chunk);
            for i in 0..count as usize {
                let number = n + i as u64;
                let at = i * rs;
                let (rsegs, rmissing) = slice_record(&segs, &missing, at, rs);
                let parsed = LoadedRecord::parse(number, chunk[at..at + rs].to_vec(), rsegs, &rmissing);
                let r = match vol.prefer_mirror(number, parsed) {
                    Ok(r) => r,
                    // Records never used since the format are blank: nothing lost there.
                    Err(_) if rmissing.is_empty() && chunk[at..at + rs].iter().all(|&b| b == 0) => {
                        blank += 1;
                        continue;
                    }
                    Err(e) => {
                        let why = if rmissing.is_empty() { e.reason() } else { "unreadable" };
                        skipped.note("", why, || format!("record {number}"));
                        continue;
                    }
                };
                if r.header.base.is_some() {
                    continue; // extension records are read with their base
                }
                let a = assemble(vol, &r, &mut |x| vol.fetch(x));
                if let Some(item) = make_item(vol, Space::Current, &r, &a) {
                    self.items.push(item);
                }
            }
            n += count;
        }
        log::debug!("NTFS: read {total} MFT records; {blank} never used");
        skipped.log(log::Level::Info);
        let _ = progress(ScanProgress::ReadingMft { done_records: total, total_records: total });
    }

    /// Search free clusters for MFT records that aren't part of `$MFT`.
    fn orphan_scan(&mut self, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) {
        let vol = self.vol;
        let boot = vol.boot();
        let cs = boot.cluster_size();
        let rs = vol.record_size();
        let mft: Vec<Range<u64>> =
            vol.mft_runs().iter().filter_map(|r| r.lcn.map(|l| l..l.saturating_add(r.len))).collect();
        let readable = vol.readable_clusters();
        let free: Vec<Range<u64>> = vol
            .free_clusters()
            .into_iter()
            .filter(|r| r.start < readable)
            .map(|r| r.start..r.end.min(readable))
            .collect();
        let space = subtract(free, &merge_ranges(mft));
        let total: u64 = space.iter().map(|r| r.end - r.start).sum();
        let mut done = 0u64;
        let mut found: HashMap<u64, LoadedRecord> = HashMap::new();
        let per_chunk = (ORPHAN_CHUNK / cs).max(1);
        let mut buf = Vec::new();

        'ranges: for range in &space {
            let mut c = range.start;
            while c < range.end {
                if progress(ScanProgress::OrphanScan { done_clusters: done, total_clusters: total }).is_break() {
                    self.stopped = true;
                    break 'ranges;
                }
                let n = per_chunk.min(range.end - c);
                let Some(off) = boot.cluster_offset(c) else { break };
                buf.resize((n * cs) as usize, 0);
                read_tolerant(&**vol.source(), off, &mut buf);
                let mut at = 0usize;
                while at + rs <= buf.len() {
                    if &buf[at..at + 4] != crate::record::SIGNATURE {
                        at += FIXUP_BLOCK;
                        continue;
                    }
                    let seg = Seg { rec_off: 0, vol_off: off + at as u64, len: rs };
                    match LoadedRecord::parse(0, buf[at..at + rs].to_vec(), vec![seg], &[]) {
                        Ok(mut r) => {
                            if let Some(num) = r.header.number {
                                r.number = u64::from(num);
                                // Two copies of one record: keep the later one.
                                match found.get(&r.number) {
                                    Some(old) if old.header.lsn >= r.header.lsn => {}
                                    _ => {
                                        found.insert(r.number, r);
                                    }
                                }
                            }
                            at += rs;
                        }
                        Err(_) => at += FIXUP_BLOCK,
                    }
                }
                done += n;
                c += n;
            }
        }

        let mut numbers: Vec<u64> = found.keys().copied().collect();
        numbers.sort_unstable();
        for num in numbers {
            let Some(r) = found.get(&num) else { continue };
            if r.header.base.is_some() || num < rec::FIRST_USER {
                continue;
            }
            let a = assemble(vol, r, &mut |x| {
                found.get(&x.record).filter(|e| x.matches(e.header.seq, e.header.in_use())).cloned()
            });
            if let Some(item) = make_item(vol, Space::Old, r, &a) {
                self.items.push(item);
            }
        }
        if !self.stopped {
            let _ = progress(ScanProgress::OrphanScan { done_clusters: total, total_clusters: total });
        }
    }

    fn parent_of(&self, i: usize, index: &HashMap<(Space, u64), usize>) -> Parent {
        let it = &self.items[i];
        let Some(name) = &it.name else { return Parent::Nameless(it.space) };
        let p = name.parent;
        if p.record == rec::ROOT {
            // The old root was overwritten by the new one.
            return if it.space == Space::Current { Parent::Root } else { Parent::Lost(it.space, rec::ROOT) };
        }
        match index.get(&(it.space, p.record)) {
            Some(&j) if j != i && self.items[j].is_dir && p.matches(self.items[j].seq, self.items[j].in_use) => {
                Parent::Item(j)
            }
            _ => Parent::Lost(it.space, p.record),
        }
    }

    fn into_result(mut self) -> ScanResult {
        // A file with hard links in several folders is listed in each, all
        // sharing its data.
        for i in 0..self.items.len() {
            for name in std::mem::take(&mut self.items[i].links) {
                let mut link = self.items[i].clone();
                link.name = Some(name);
                link.claims = Vec::new();
                link.link_of = Some(i);
                self.items.push(link);
            }
        }
        let mut index: HashMap<(Space, u64), usize> = HashMap::new();
        for (i, it) in self.items.iter().enumerate() {
            if it.link_of.is_none() {
                index.insert((it.space, it.number), i);
            }
        }
        let parents: Vec<Parent> = (0..self.items.len()).map(|i| self.parent_of(i, &index)).collect();
        let mut children: BTreeMap<Parent, Vec<usize>> = BTreeMap::new();
        for (i, p) in parents.iter().enumerate() {
            children.entry(*p).or_default().push(i);
        }

        // The filesystem's own records, and everything under `$Extend`,
        // aren't shown.
        let mut hidden = vec![false; self.items.len()];
        let mut stack: Vec<usize> = (0..self.items.len()).filter(|&i| self.items[i].hidden_by_number()).collect();
        while let Some(i) = stack.pop() {
            if std::mem::replace(&mut hidden[i], true) {
                continue;
            }
            stack.extend(children.get(&Parent::Item(i)).into_iter().flatten());
        }

        let mut res = ScanResult::default();
        let mut emitted = hidden.clone();
        self.emit_under(&mut res, &children, &mut emitted, Parent::Root, None, Ctx::LIVE);

        let mut lost_top: Option<EntryId> = None;
        let mut groups = 0usize;
        let lost_keys: Vec<Parent> =
            children.keys().copied().filter(|k| matches!(k, Parent::Lost(..) | Parent::Nameless(_))).collect();
        for key in lost_keys {
            if children.get(&key).is_none_or(|c| c.iter().all(|&i| emitted[i])) {
                continue;
            }
            let top = *lost_top.get_or_insert_with(|| res.listing.push(NewEntry::synthetic_dir(None, "Lost folders")));
            groups += 1;
            let name = match key {
                Parent::Lost(Space::Current, r) => format!("Folder {groups} (record {r})"),
                Parent::Lost(Space::Old, r) if r == rec::ROOT => "Earlier top folder".to_string(),
                Parent::Lost(Space::Old, r) => format!("Earlier folder {groups} (record {r})"),
                _ => "Files with no name".to_string(),
            };
            let g = res.listing.push(NewEntry::synthetic_dir(Some(top), name));
            self.emit_under(&mut res, &children, &mut emitted, key, Some(g), Ctx::LOST);
        }
        // Anything left is only reachable through a parent cycle.
        while let Some(i) = (0..self.items.len()).find(|&i| !emitted[i]) {
            let top = *lost_top.get_or_insert_with(|| res.listing.push(NewEntry::synthetic_dir(None, "Lost folders")));
            let g = res
                .listing
                .push(NewEntry::synthetic_dir(Some(top), format!("Folder (record {})", self.items[i].number)));
            self.emit_from(&mut res, &children, &mut emitted, vec![(i, Some(g), Ctx::LOST)]);
        }

        self.resolve_overlaps(&mut res.listing);
        res
    }

    fn emit_under(
        &mut self,
        res: &mut ScanResult,
        children: &BTreeMap<Parent, Vec<usize>>,
        emitted: &mut [bool],
        key: Parent,
        parent: Option<EntryId>,
        ctx: Ctx,
    ) {
        let start = children.get(&key).into_iter().flatten().rev().map(|&i| (i, parent, ctx)).collect();
        self.emit_from(res, children, emitted, start);
    }

    /// Emit items and their subtrees, depth first. Iterative, so a very
    /// deep (or hostile) tree can't overflow the stack.
    fn emit_from(
        &mut self,
        res: &mut ScanResult,
        children: &BTreeMap<Parent, Vec<usize>>,
        emitted: &mut [bool],
        mut queue: Vec<(usize, Option<EntryId>, Ctx)>,
    ) {
        while let Some((i, parent, ctx)) = queue.pop() {
            if let Some((id, child_ctx)) = self.emit(res, emitted, i, parent, ctx) {
                queue.extend(
                    children.get(&Parent::Item(i)).into_iter().flatten().rev().map(|&c| (c, Some(id), child_ctx)),
                );
            }
        }
    }

    /// Push one item's entry. Returns its id and the context for its children.
    fn emit(
        &mut self,
        res: &mut ScanResult,
        emitted: &mut [bool],
        i: usize,
        parent: Option<EntryId>,
        ctx: Ctx,
    ) -> Option<(EntryId, Ctx)> {
        if std::mem::replace(&mut emitted[i], true) {
            return None;
        }
        let it = &self.items[i];
        let deleted = ctx.deleted || !it.in_use;
        let origin = if it.space == Space::Old {
            Origin::Orphaned
        } else if deleted {
            Origin::Deleted
        } else if ctx.lost {
            Origin::Orphaned
        } else {
            Origin::Live
        };
        let mut evidence =
            vec![if it.intact { Evidence::MetadataChecksumValid } else { Evidence::MetadataChecksumInvalid }];
        evidence.extend(it.layout.evidence.iter().cloned());
        if !it.in_use {
            evidence.push(Evidence::MarkedDeleted);
        }
        let si = it.std_info;
        let fname = it.name.as_ref();
        let pick = |s: Option<u64>, f: Option<u64>| s.and_then(time::decode).or_else(|| f.and_then(time::decode));
        let name = match fname {
            Some(n) => n.name.clone(),
            None => format!("Record {}", it.number),
        };
        let entry = NewEntry {
            parent,
            name,
            kind: if it.is_dir { EntryKind::Directory } else { EntryKind::File },
            origin,
            size: if it.is_dir { 0 } else { it.layout.size },
            extents: if it.is_dir { Vec::new() } else { it.layout.extents.clone() },
            created: pick(si.map(|s| s.created), fname.map(|n| n.created)),
            modified: pick(si.map(|s| s.modified), fname.map(|n| n.modified)),
            accessed: pick(si.map(|s| s.accessed), fname.map(|n| n.accessed)),
            recoverability: Recoverability::Full,
            evidence,
            record_offset: it.record_offset,
        };
        let id = res.listing.push(entry);
        if it.space == Space::Current {
            res.records.push((id, RecordId { number: it.number, seq: it.seq, in_use: it.in_use }));
        }
        if let Some(l) = it.layout.limitation {
            res.limitations.push((id, l));
        }
        self.items[i].entry = Some(id);
        Some((id, Ctx { deleted, lost: ctx.lost }))
    }

    /// Give each cluster one rightful owner, and work out how much of each
    /// deleted or orphaned file is still its own.
    ///
    /// `$Bitmap` only knows today's allocations. After a quick format it
    /// can't show that a file deleted *before* the format was overwritten
    /// by another one, but the records themselves can.
    fn resolve_overlaps(&self, listing: &mut Listing) {
        let rank = |it: &Item| (it.in_use && it.space == Space::Current, it.in_use, it.written(), it.number);
        let ranks: Vec<_> = self.items.iter().map(rank).collect();

        // Sweep over every claimed range, tracking which items cover each
        // elementary segment.
        let mut events: Vec<(u64, bool, usize)> = Vec::new();
        for (i, it) in self.items.iter().enumerate() {
            for r in &it.claims {
                events.push((r.start, true, i));
                events.push((r.end, false, i));
            }
        }
        events.sort_unstable_by_key(|&(pos, start, i)| (pos, start, i));
        let candidate = |i: usize| candidate_of(&self.items[i]);
        let mut lost: HashMap<usize, Vec<Range<u64>>> = HashMap::new();
        let mut active: BTreeMap<(_, usize), u32> = BTreeMap::new();
        let mut k = 0;
        while k < events.len() {
            let pos = events[k].0;
            while k < events.len() && events[k].0 == pos {
                let (_, start, i) = events[k];
                let key = (ranks[i], i);
                if start {
                    *active.entry(key).or_default() += 1;
                } else if let Some(c) = active.get_mut(&key) {
                    *c -= 1;
                    if *c == 0 {
                        active.remove(&key);
                    }
                }
                k += 1;
            }
            let Some(next) = events.get(k).map(|e| e.0) else { break };
            if active.len() > 1
                && let Some((&(_, owner), _)) = active.last_key_value()
            {
                for &(_, i) in active.keys() {
                    if i != owner && candidate(i) {
                        lost.entry(i).or_default().push(pos..next);
                    }
                }
            }
        }

        for (i, it) in self.items.iter().enumerate() {
            if !candidate(i) || it.link_of.is_some() {
                continue;
            }
            let Some(id) = it.entry else { continue };
            let data = merge_ranges(it.layout.clusters.clone());
            let total: u64 = data.iter().map(|r| r.end - r.start).sum();
            let lost_ranges = merge_ranges(lost.remove(&i).unwrap_or_default());
            let overlapped = intersect_len(&data, &lost_ranges);
            let mut in_use = overlapped;
            for r in subtract(data.clone(), &lost_ranges) {
                in_use += self.vol.allocated_in(r).unwrap_or(0);
            }
            let Some(e) = listing.entries.get_mut(id.0 as usize) else { continue };
            if in_use > 0 {
                e.evidence.push(Evidence::ClustersInUse { in_use, total });
            }
            if overlapped > 0 {
                e.evidence.push(Evidence::OverlapsNewerFile { clusters: overlapped });
            }
            let r = Recoverability::from_reuse(in_use, total);
            e.recoverability = match r {
                Recoverability::NameOnly => r,
                _ if it.layout.broken || it.layout.limitation.is_some() => Recoverability::Damaged,
                // A torn record has been partly overwritten itself, so its
                // pointers can't be fully trusted.
                Recoverability::Full if !it.intact => Recoverability::Partial { intact_percent: 50 },
                other => other,
            };
        }
        // Live files that can't be restored as listed say so too.
        for it in &self.items {
            if let Some(id) = it.entry
                && !candidate_of(it)
                && !it.is_dir
                && it.link_of.is_none()
                && (it.layout.broken || it.layout.limitation.is_some())
                && let Some(e) = listing.entries.get_mut(id.0 as usize)
            {
                e.recoverability = Recoverability::Damaged;
            }
        }
        // Hard links say what the file they share says.
        for it in &self.items {
            if let (Some(id), Some(of)) = (it.entry, it.link_of)
                && let Some(src) = self.items[of].entry.and_then(|s| listing.get(s))
            {
                let (r, ev) = (src.recoverability, src.evidence.clone());
                if let Some(e) = listing.entries.get_mut(id.0 as usize) {
                    e.recoverability = r;
                    e.evidence = ev;
                }
            }
        }
    }
}

/// Whether an item's data needs classifying: a file shown in the listing
/// that isn't live in the current filesystem.
fn candidate_of(it: &Item) -> bool {
    !it.is_dir && it.entry.is_some() && !(it.in_use && it.space == Space::Current)
}

/// What an item's ancestors say about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ctx {
    deleted: bool,
    lost: bool,
}

impl Ctx {
    const LIVE: Self = Self { deleted: false, lost: false };
    const LOST: Self = Self { deleted: false, lost: true };
}

/// `a` minus `b`; both sorted and non-overlapping.
fn subtract(a: Vec<Range<u64>>, b: &[Range<u64>]) -> Vec<Range<u64>> {
    let mut out = Vec::new();
    let mut j = 0;
    for r in a {
        let mut start = r.start;
        while j < b.len() && b[j].end <= start {
            j += 1;
        }
        let mut k = j;
        while k < b.len() && b[k].start < r.end {
            if b[k].start > start {
                out.push(start..b[k].start);
            }
            start = start.max(b[k].end);
            k += 1;
        }
        if start < r.end {
            out.push(start..r.end);
        }
    }
    out
}

/// Total length of the overlap of two sorted, non-overlapping range lists.
fn intersect_len(a: &[Range<u64>], b: &[Range<u64>]) -> u64 {
    let (mut i, mut j, mut n) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        let s = a[i].start.max(b[j].start);
        let e = a[i].end.min(b[j].end);
        if s < e {
            n += e - s;
        }
        if a[i].end < b[j].end {
            i += 1;
        } else {
            j += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_arithmetic() {
        let a = vec![0..10, 20..30];
        let b = vec![5..8, 9..22, 29..40];
        assert_eq!(subtract(a.clone(), &b), vec![0..5, 8..9, 22..29]);
        assert_eq!(intersect_len(&a, &b), 3 + 1 + 2 + 1);
        assert_eq!(merge_ranges(vec![5..8, 0..3, 2..4, 8..9, 7..7]), vec![0..4, 5..9]);
        assert_eq!(subtract(vec![0..10], &[]), vec![0..10]);
    }
}
