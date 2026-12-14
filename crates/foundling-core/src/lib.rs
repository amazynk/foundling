//! Foundling's recovery model.
//!
//! Filesystem readers and carvers produce a [`Listing`]: a forest of
//! [`Entry`]s. Each entry describes a file or folder. Its contents are an
//! **extent list**, byte ranges on the volume, rather than copied bytes.
//! That means previews are instant, nothing gets copied until the user
//! restores, and duplicates can be spotted by comparing extents.
//!
//! Each entry also carries the [`Evidence`] behind it and a
//! [`Recoverability`] verdict worked out from that evidence, so the UI can
//! say *why* Foundling believes a file is intact.

use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};

pub mod decmpfs;
pub mod lznt1;
pub mod lzo;
pub mod pieces;
mod read;
mod restore;
pub use read::{MAX_COMPRESSION_UNIT, read_at};
pub use restore::{RestoreError, RestoreReport, restore_to};

/// A byte range on the volume a listing was produced from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Extent {
    pub offset: u64,
    pub len: u64,
}

impl Extent {
    pub fn end(&self) -> u64 {
        self.offset + self.len
    }
}

/// Append `e` to `list`, merging it with the last extent if they're adjacent.
pub fn push_extent(list: &mut Vec<Extent>, e: Extent) {
    if e.len == 0 {
        return;
    }
    if let Some(last) = list.last_mut()
        && last.end() == e.offset
    {
        last.len += e.len;
        return;
    }
    list.push(e);
}

/// Index of an entry within its [`Listing`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EntryId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    File,
    Directory,
}

/// How an entry was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Present in the live filesystem.
    Live,
    /// Marked deleted, found in a directory Foundling could reach.
    Deleted,
    /// Found by scanning, with no surviving link to the live tree (for
    /// example a folder left over from before a quick format).
    Orphaned,
    /// A placeholder folder Foundling created to hold orphans.
    Synthetic,
    /// Found by its content (carving): no filesystem record survives, so
    /// the original name and folder are unknown.
    Carved,
}

/// A calendar timestamp as the filesystem recorded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Timestamp {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub millis: u16,
    /// Offset from UTC in minutes, when the filesystem records it.
    pub utc_offset_minutes: Option<i16>,
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )?;
        if let Some(off) = self.utc_offset_minutes {
            let sign = if off < 0 { '-' } else { '+' };
            let off = off.unsigned_abs();
            write!(f, " {sign}{:02}:{:02}", off / 60, off % 60)?;
        }
        Ok(())
    }
}

/// One fact supporting (or weakening) an entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Evidence {
    /// The metadata record's own checksum matched.
    MetadataChecksumValid,
    /// The metadata record's checksum did *not* match: it's probably been
    /// partly overwritten.
    MetadataChecksumInvalid,
    /// The file name's hash matched the stored hash.
    NameHashValid,
    NameHashInvalid,
    /// The filesystem marks the data as contiguous, so its location is exact.
    ContiguousByFlag,
    /// The allocation chain survived and was followed.
    ChainFollowed,
    /// The chain was gone or inconsistent, so the data was assumed to be
    /// contiguous from the first cluster.
    ContiguityAssumed,
    /// Another deleted record claims bytes in this placement.
    ContestedPlacement,
    /// A valid object ends before its directory record says it should.
    UnexplainedTail {
        parsed: u64,
    },
    /// Some of the file's clusters are now in use by other data.
    ClustersInUse {
        in_use: u64,
        total: u64,
    },
    /// Bytes past `valid` were never written; they read back as zeros.
    ValidDataLength {
        valid: u64,
    },
    /// Where the file's data should be lies outside the volume.
    DataOutOfRange,
    /// The record itself is marked deleted, as opposed to being found inside
    /// a lost or deleted folder while still marked live.
    MarkedDeleted,
    /// Found by content as this format.
    CarvedAs {
        format: String,
    },
    /// The file's internal structure is complete and consistent (lengths,
    /// offsets, per-chunk checksums).
    StructureValid,
    /// The file was fully decoded (e.g. every JPEG pixel) without error.
    ContentDecoded,
    /// The content stops making sense at this file offset: overwritten,
    /// fragmented, or truncated from here on.
    DamagedFrom {
        offset: u64,
    },
    /// The content failed to decode, but the position of the damage is unknown.
    DecodeFailed,
    /// Some of the file's clusters also belong to a file that was written
    /// later, or that was still live when the data was lost.
    OverlapsNewerFile {
        clusters: u64,
    },
    /// Deleting the file overwrote the first character of its name, and no
    /// long name survived to restore it, so `substitute` stands in for it.
    FirstCharacterUnknown {
        substitute: char,
    },
    /// While assuming contiguous data, this many clusters were skipped
    /// because another file holds them (the file was written around them).
    SkippedClustersInUse {
        clusters: u64,
    },
    /// The file's data is stored in a form Foundling can't turn back into
    /// the original bytes (for example Windows' EFS encryption, which needs
    /// the owner's keys). It is never restored, so it can't come back as zeros or garbage.
    Unsupported {
        /// Why, in plain words, e.g. "encrypted by Windows (EFS); it can only
        /// be opened on the Windows account that encrypted it".
        reason: String,
    },
    /// File bytes `offset..offset + len` were never allocated on disk (a
    /// sparse file). They read as zeros and take no extent; the extents
    /// continue with the data after the hole.
    SparseHole {
        offset: u64,
        len: u64,
    },
    /// Deleting the file also erased part of the record of where its data
    /// starts (Windows does this on FAT32 memory cards and USB sticks). The
    /// start was worked out again from what's on the disk: `candidates`
    /// places fitted the part that survived, and one was clearly right.
    StartLocationRestored {
        candidates: u32,
    },
    /// Deleting the file erased part of the record of where its data starts,
    /// and more than one place on the disk fits what survived. The most
    /// likely place is used, but the file may come back as the wrong data.
    StartLocationUncertain {
        candidates: u32,
    },
    /// A folder's later parts were found apart from its first part (the
    /// folder grew while files were being added) and joined back to it,
    /// because the evidence tying them together was strong.
    FolderPartsJoined {
        parts: u32,
    },
    /// The data is stored compressed with LZNT1 (NTFS's "Compress contents
    /// to save disk space"), in units of `unit` bytes of the file.
    ///
    /// The extents and [`Evidence::SparseHole`]s then describe how the data
    /// is *stored*, unit by unit: a unit that is all on disk is stored as
    /// is, one that is partly a hole holds LZNT1 data in its first part,
    /// and one that is all hole is zeros. [`read_at`] and [`restore_to`]
    /// decompress it; [`Entry::spans`] alone gives the stored bytes.
    Lznt1 {
        unit: u64,
    },
    /// The file was stored in `fragments` pieces with no record of where
    /// they went. Foundling found the pieces and put them back together,
    /// and checked that the joined file is whole (for a photo: every part
    /// of the image decodes).
    Reassembled {
        fragments: u32,
    },
    /// The data is stored compressed by macOS ("decmpfs", used by HFS+ and
    /// APFS alike), with the `com.apple.decmpfs` header's `compression_type`.
    ///
    /// The extents then hold the compressed stream, not the file's bytes:
    /// for the types kept inside the attribute (1 plain, 9 plain after a
    /// 0xCC byte, 3 zlib,
    /// 7 LZVN), the attribute's bytes after its 16-byte header; for the
    /// types kept in the resource fork (4 zlib, 8 LZVN), the whole resource
    /// fork. [`Entry::size`] is the uncompressed size. [`read_at`] and
    /// [`restore_to`] decompress it (see [`decmpfs`]); readers mark types
    /// [`decmpfs::is_supported`] rejects as [`Evidence::Unsupported`].
    Decmpfs {
        compression_type: u32,
    },
    /// The name's link to this file was erased, and the name was matched to
    /// it by where the file was stored (ext4: the file's inode number sits
    /// among those of the folder's other files, and the folder had exactly
    /// one such lost name and one such file). Likely, but a guess: check
    /// the name before relying on it.
    NameMatchedByPosition,
    /// An earlier version: it comes from an earlier copy of the volume
    /// that Windows kept (a Volume Shadow Copy, made by System Restore,
    /// Windows Backup or "Previous Versions"), made at `taken`. The file
    /// was deleted or changed since; this is how it was then. Its extents
    /// point to where those bytes are now: the blocks Windows saved before
    /// they were overwritten, and the ones unchanged since.
    ShadowCopy {
        taken: Option<Timestamp>,
    },
    /// The file is stored as a list of pieces, some of them compressed
    /// (Linux's Btrfs with zlib, zstd or LZO compression; see [`pieces`]).
    ///
    /// The extents then hold the pieces' *stored* bytes, in file order, so
    /// the space they take is known; [`Entry::spans`] alone doesn't give
    /// the file's bytes. [`read_at`] and [`restore_to`] decode the pieces.
    Pieces {
        pieces: Vec<pieces::Piece>,
    },
    /// Found by content, and its structure stops cleanly, but nothing in
    /// the file records that it ends there (a stream of frames with no end
    /// marker): it may have gone on in a piece stored elsewhere, so it
    /// isn't promised whole.
    EndUncertain,
}

impl Evidence {
    /// When the earlier copy this entry comes from was made, if it comes
    /// from one (see [`Evidence::ShadowCopy`]): `Some(None)` when the date
    /// is unknown.
    pub fn shadow_copy(evidence: &[Evidence]) -> Option<Option<Timestamp>> {
        evidence.iter().find_map(|e| match e {
            Evidence::ShadowCopy { taken } => Some(*taken),
            _ => None,
        })
    }
}

/// Foundling's verdict on how much of an entry can be got back, based on
/// the evidence so far.
///
/// It's worked out from metadata and allocation state. Decoding the content
/// to check it (JPEG, MP4…) will refine it later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "tier", rename_all = "snake_case")]
pub enum Recoverability {
    /// All of the data should still be there.
    Full,
    /// Bytes can be saved, but their placement or contents lack corroboration.
    Unverified,
    /// Part of the data has been reused by other files.
    Partial { intact_percent: u8 },
    /// The name and details survive, but the data has been overwritten.
    NameOnly,
    /// Found, but damaged in a way that can't be measured. It may open partly.
    Damaged,
}

impl fmt::Display for Recoverability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full => f.write_str("full"),
            Self::Unverified => f.write_str("unverified"),
            Self::Partial { intact_percent } => write!(f, "partial ({intact_percent}%)"),
            Self::NameOnly => f.write_str("name only"),
            Self::Damaged => f.write_str("damaged"),
        }
    }
}

impl Recoverability {
    /// The verdict for data where `in_use` of `total` units have been reused.
    pub fn from_reuse(in_use: u64, total: u64) -> Self {
        if total == 0 || in_use == 0 {
            Self::Full
        } else if in_use >= total {
            Self::NameOnly
        } else {
            let pct = ((total - in_use) * 100 / total).min(99) as u8;
            Self::Partial { intact_percent: pct }
        }
    }
}

/// The strength of the evidence behind a result. Even a successful decode
/// cannot prove that a file originally belonged to a particular name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    ContentVerified,
    LikelyComplete,
    Unverified,
    Partial,
    Damaged,
    NameOnly,
}

/// A recovered (or live) file or folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub id: EntryId,
    pub parent: Option<EntryId>,
    pub name: String,
    pub kind: EntryKind,
    pub origin: Origin,
    /// Logical size in bytes.
    pub size: u64,
    /// Where the data lives on the volume, in file order.
    pub extents: Vec<Extent>,
    pub created: Option<Timestamp>,
    pub modified: Option<Timestamp>,
    pub accessed: Option<Timestamp>,
    pub recoverability: Recoverability,
    pub evidence: Vec<Evidence>,
    /// Byte offset of the metadata record this entry came from, for
    /// inspection in a hex view.
    pub record_offset: Option<u64>,
}

impl Entry {
    /// Reconsider allocation estimates in light of placement, content and
    /// read evidence. Also applies to entries restored from older manifests.
    pub fn confidence(&self) -> Confidence {
        use Confidence::*;
        match self.recoverability {
            Recoverability::NameOnly => return NameOnly,
            Recoverability::Damaged => return Damaged,
            Recoverability::Partial { .. } => return Partial,
            Recoverability::Full | Recoverability::Unverified => {}
        }
        if self.evidence.iter().any(|v| {
            matches!(
                v,
                Evidence::DamagedFrom { .. }
                    | Evidence::DecodeFailed
                    | Evidence::DataOutOfRange
                    | Evidence::EndUncertain
                    | Evidence::Unsupported { .. }
            )
        }) {
            return Damaged;
        }
        if self.recoverability == Recoverability::Unverified
            || self.evidence.iter().any(|v| {
                matches!(
                    v,
                    Evidence::UnexplainedTail { .. }
                        | Evidence::StartLocationUncertain { .. }
                        | Evidence::ClustersInUse { .. }
                        | Evidence::OverlapsNewerFile { .. }
                        | Evidence::MetadataChecksumInvalid
                )
            })
        {
            return Unverified;
        }
        if self.evidence.contains(&Evidence::ContentDecoded) {
            return ContentVerified;
        }
        if self.origin == Origin::Carved
            || self.evidence.iter().any(|v| {
                matches!(
                    v,
                    Evidence::ContiguityAssumed
                        | Evidence::ContestedPlacement
                        | Evidence::StartLocationRestored { .. }
                        | Evidence::Reassembled { .. }
                )
            })
        {
            return Unverified;
        }
        LikelyComplete
    }

    /// Never let additional evidence upgrade a known loss.
    pub fn refine_recoverability(&mut self) {
        self.recoverability = match self.confidence() {
            Confidence::Unverified => Recoverability::Unverified,
            Confidence::Damaged => Recoverability::Damaged,
            _ => self.recoverability,
        };
    }

    pub fn appears_complete(&self) -> bool {
        matches!(self.confidence(), Confidence::ContentVerified | Confidence::LikelyComplete)
    }

    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Directory
    }

    /// Why the data can't be restored, if it's stored in a form Foundling
    /// doesn't decode (see [`Evidence::Unsupported`]).
    pub fn unsupported(&self) -> Option<&str> {
        self.evidence.iter().find_map(|e| match e {
            Evidence::Unsupported { reason } => Some(reason.as_str()),
            _ => None,
        })
    }

    /// The unit size, in bytes, if the data is stored compressed (see
    /// [`Evidence::Lznt1`]).
    pub fn compression_unit(&self) -> Option<u64> {
        self.evidence.iter().find_map(|e| match e {
            Evidence::Lznt1 { unit } => Some(*unit),
            _ => None,
        })
    }

    /// The decmpfs compression type, if macOS stored the data compressed
    /// (see [`Evidence::Decmpfs`]).
    pub fn decmpfs_type(&self) -> Option<u32> {
        self.evidence.iter().find_map(|e| match e {
            Evidence::Decmpfs { compression_type } => Some(*compression_type),
            _ => None,
        })
    }

    /// The pieces the file is stored as, if it's stored that way (see
    /// [`Evidence::Pieces`]).
    pub fn pieces(&self) -> Option<&[pieces::Piece]> {
        self.evidence.iter().find_map(|e| match e {
            Evidence::Pieces { pieces } => Some(pieces.as_slice()),
            _ => None,
        })
    }

    /// The file's contents in order: runs of volume bytes, and zero-filled
    /// holes for sparse files (see [`Evidence::SparseHole`]).
    pub fn spans(&self) -> Vec<Span> {
        let mut holes: Vec<(u64, u64)> = self
            .evidence
            .iter()
            .filter_map(|e| match e {
                Evidence::SparseHole { offset, len } if *len > 0 => Some((*offset, *len)),
                _ => None,
            })
            .collect();
        holes.sort_unstable();
        let mut out = Vec::new();
        let mut exts = self.extents.iter().copied();
        let mut cur: Option<Extent> = None;
        let mut pos = 0u64;
        for (offset, len) in holes {
            // Data up to the hole, splitting an extent if the hole falls
            // inside it.
            while pos < offset {
                let Some(e) = cur.take().or_else(|| exts.next()) else { break };
                let take = e.len.min(offset - pos);
                out.push(Span::Data(Extent { offset: e.offset, len: take }));
                if take < e.len {
                    cur = Some(Extent { offset: e.offset + take, len: e.len - take });
                }
                pos += take;
            }
            if pos < offset {
                // No data reaches the hole: what's left is simply missing.
                break;
            }
            let end = offset.saturating_add(len);
            if end > pos {
                out.push(Span::Zeros(end - pos));
                pos = end;
            }
        }
        out.extend(cur.into_iter().chain(exts).map(Span::Data));
        out
    }

    /// The bytes that hold real data. Bytes past this read as zeros.
    pub fn valid_size(&self) -> u64 {
        self.evidence
            .iter()
            .find_map(|e| match e {
                Evidence::ValidDataLength { valid } => Some(*valid),
                _ => None,
            })
            .unwrap_or(self.size)
            .min(self.size)
    }
}

/// A piece of a file's contents, in file order (see [`Entry::spans`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Span {
    /// These volume bytes.
    Data(Extent),
    /// This many zero bytes that take no space on the volume.
    Zeros(u64),
}

/// Everything found on one volume.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Listing {
    pub entries: Vec<Entry>,
}

/// Fields for a new entry; [`Listing::push`] fills in the id.
#[derive(Debug, Clone)]
pub struct NewEntry {
    pub parent: Option<EntryId>,
    pub name: String,
    pub kind: EntryKind,
    pub origin: Origin,
    pub size: u64,
    pub extents: Vec<Extent>,
    pub created: Option<Timestamp>,
    pub modified: Option<Timestamp>,
    pub accessed: Option<Timestamp>,
    pub recoverability: Recoverability,
    pub evidence: Vec<Evidence>,
    pub record_offset: Option<u64>,
}

impl NewEntry {
    /// A synthetic folder with no data, used to group orphans.
    pub fn synthetic_dir(parent: Option<EntryId>, name: impl Into<String>) -> Self {
        Self {
            parent,
            name: name.into(),
            kind: EntryKind::Directory,
            origin: Origin::Synthetic,
            size: 0,
            extents: Vec::new(),
            created: None,
            modified: None,
            accessed: None,
            recoverability: Recoverability::Full,
            evidence: Vec::new(),
            record_offset: None,
        }
    }
}

impl Listing {
    pub fn push(&mut self, e: NewEntry) -> EntryId {
        let id = EntryId(self.entries.len() as u32);
        self.entries.push(Entry {
            id,
            parent: e.parent,
            name: e.name,
            kind: e.kind,
            origin: e.origin,
            size: e.size,
            extents: e.extents,
            created: e.created,
            modified: e.modified,
            accessed: e.accessed,
            recoverability: e.recoverability,
            evidence: e.evidence,
            record_offset: e.record_offset,
        });
        id
    }

    pub fn get(&self, id: EntryId) -> Option<&Entry> {
        self.entries.get(id.0 as usize)
    }

    /// Change an entry's parent, e.g. once an orphan folder's owner is found.
    pub fn reparent(&mut self, id: EntryId, parent: Option<EntryId>) {
        if let Some(e) = self.entries.get_mut(id.0 as usize) {
            e.parent = parent;
        }
    }

    /// Entries with no parent.
    pub fn roots(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|e| e.parent.is_none())
    }

    /// Map from parent to children, in discovery order.
    pub fn children_index(&self) -> HashMap<Option<EntryId>, Vec<EntryId>> {
        let mut idx: HashMap<Option<EntryId>, Vec<EntryId>> = HashMap::new();
        for e in &self.entries {
            idx.entry(e.parent).or_default().push(e.id);
        }
        idx
    }

    /// Path components from the root down to `id`, inclusive.
    ///
    /// Parent cycles are cut off, so corrupted metadata can't loop forever.
    pub fn path(&self, id: EntryId) -> Vec<&str> {
        let mut parts = Vec::new();
        let mut cur = Some(id);
        let mut guard = 0usize;
        while let Some(c) = cur
            && let Some(e) = self.get(c)
        {
            parts.push(e.name.as_str());
            cur = e.parent;
            guard += 1;
            if guard > self.entries.len() {
                break;
            }
        }
        parts.reverse();
        parts
    }

    /// Counts for summaries, split by origin. Only files are counted.
    pub fn stats(&self) -> ListingStats {
        let mut s = ListingStats::default();
        for e in self.entries.iter().filter(|e| !e.is_dir()) {
            let bucket = match e.origin {
                Origin::Live => &mut s.live,
                Origin::Deleted => &mut s.deleted,
                Origin::Orphaned => &mut s.orphaned,
                Origin::Carved => &mut s.carved,
                Origin::Synthetic => continue,
            };
            bucket.files += 1;
            // Sizes are what the metadata claims: a damaged one can be
            // near 2^64, and a summary must not overflow on it.
            bucket.bytes = bucket.bytes.saturating_add(e.size);
            match e.recoverability {
                Recoverability::Unverified => bucket.unverified += 1,
                Recoverability::Full => bucket.full += 1,
                Recoverability::Partial { .. } => bucket.partial += 1,
                Recoverability::NameOnly => bucket.name_only += 1,
                Recoverability::Damaged => bucket.damaged += 1,
            }
        }
        s
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct OriginStats {
    pub files: u64,
    pub bytes: u64,
    pub unverified: u64,
    pub full: u64,
    pub partial: u64,
    pub name_only: u64,
    pub damaged: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ListingStats {
    pub live: OriginStats,
    pub deleted: OriginStats,
    pub orphaned: OriginStats,
    pub carved: OriginStats,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuse_tiers() {
        assert_eq!(Recoverability::from_reuse(0, 10), Recoverability::Full);
        assert_eq!(Recoverability::from_reuse(10, 10), Recoverability::NameOnly);
        assert_eq!(Recoverability::from_reuse(3, 10), Recoverability::Partial { intact_percent: 70 });
        // Never report 100% for partially reused data.
        assert_eq!(Recoverability::from_reuse(1, 1000), Recoverability::Partial { intact_percent: 99 });
    }

    #[test]
    fn extents_merge() {
        let mut v = Vec::new();
        push_extent(&mut v, Extent { offset: 0, len: 10 });
        push_extent(&mut v, Extent { offset: 10, len: 5 });
        push_extent(&mut v, Extent { offset: 20, len: 5 });
        assert_eq!(v, vec![Extent { offset: 0, len: 15 }, Extent { offset: 20, len: 5 }]);
    }

    #[test]
    fn spans_interleave_holes() {
        let mut l = Listing::default();
        let mut e = NewEntry::synthetic_dir(None, "f");
        e.kind = EntryKind::File;
        e.extents = vec![Extent { offset: 1000, len: 30 }, Extent { offset: 5000, len: 10 }];
        e.evidence = vec![Evidence::SparseHole { offset: 40, len: 20 }, Evidence::SparseHole { offset: 10, len: 5 }];
        let id = l.push(e);
        let f = l.get(id).unwrap_or_else(|| panic!("pushed"));
        assert_eq!(
            f.spans(),
            vec![
                Span::Data(Extent { offset: 1000, len: 10 }),
                Span::Zeros(5),
                Span::Data(Extent { offset: 1010, len: 20 }),
                Span::Data(Extent { offset: 5000, len: 5 }),
                Span::Zeros(20),
                Span::Data(Extent { offset: 5005, len: 5 }),
            ]
        );
    }

    // Found by fuzzing (docs/fuzzing.md): deleted ext inodes whose size
    // field is damaged (near 2^64) overflowed the summary's byte count.
    #[test]
    fn stats_survive_huge_sizes() {
        let mut l = Listing::default();
        for _ in 0..2 {
            let mut e = NewEntry::synthetic_dir(None, "f");
            (e.kind, e.origin, e.size) = (EntryKind::File, Origin::Deleted, u64::MAX - 1);
            l.push(e);
        }
        let s = l.stats();
        assert_eq!((s.deleted.files, s.deleted.bytes), (2, u64::MAX));
    }

    #[test]
    fn path_survives_cycles() {
        let mut l = Listing::default();
        let a = l.push(NewEntry::synthetic_dir(None, "a"));
        let b = l.push(NewEntry::synthetic_dir(Some(a), "b"));
        l.reparent(a, Some(b));
        assert!(l.path(b).len() <= 3);
    }
}
