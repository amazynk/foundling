//! MFT records ("FILE records"): the update sequence, the header, and the
//! attribute list inside.
//!
//! A record is written in 512-byte blocks. Before writing, NTFS replaces
//! the last two bytes of every block with the record's *update sequence
//! number* (USN) and saves the original bytes in the update sequence array
//! (USA) near the start of the record. On reading, every block must end in
//! the USN. A block that doesn't was not written together with the rest: a
//! torn write, or a stale sector. Its contents can't be trusted.

use std::ops::Range;

use crate::{le16, le32, le64};

/// Fixups always work in 512-byte strides, whatever the sector size.
pub const FIXUP_BLOCK: usize = 512;

pub const SIGNATURE: &[u8; 4] = b"FILE";
/// What `chkdsk` writes over a record it found to be corrupt.
pub const SIGNATURE_BAAD: &[u8; 4] = b"BAAD";

pub const FLAG_IN_USE: u16 = 0x0001;
pub const FLAG_DIRECTORY: u16 = 0x0002;

/// A reference to an MFT record: 48-bit record number plus the 16-bit
/// sequence number the record had when the reference was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileRef {
    pub record: u64,
    pub seq: u16,
}

impl FileRef {
    pub fn from_u64(v: u64) -> Self {
        Self { record: v & 0x0000_FFFF_FFFF_FFFF, seq: (v >> 48) as u16 }
    }

    /// Whether this reference points at the record with sequence number
    /// `target_seq` and state `target_in_use`.
    ///
    /// Freeing a record increments its sequence number. So a reference made
    /// before a record was deleted sees the deleted record one number on,
    /// and a reference to a record that was since reused for something else
    /// doesn't match at all. Sequence 0 means "unchecked" (NTFS 1.x).
    pub fn matches(&self, target_seq: u16, target_in_use: bool) -> bool {
        if self.seq == 0 || self.seq == target_seq {
            return true;
        }
        !target_in_use && next_seq(self.seq) == target_seq
    }
}

/// The sequence number after `s`, as NTFS increments it on free (skipping 0).
pub fn next_seq(s: u16) -> u16 {
    match s.wrapping_add(1) {
        0 => 1,
        n => n,
    }
}

/// Why a buffer isn't a usable record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    #[error("no FILE signature")]
    NotARecord,
    #[error("record marked bad by chkdsk")]
    MarkedBad,
    #[error("update sequence array out of place")]
    BadUpdateSequence,
    #[error("the record's first block is torn")]
    HeaderTorn,
    #[error("implausible record header")]
    BadHeader,
}

impl RecordError {
    /// Why, for the log.
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotARecord => "bad magic (no FILE signature)",
            Self::MarkedBad => "marked bad by chkdsk",
            Self::BadUpdateSequence => "update sequence (fixup) array out of place",
            Self::HeaderTorn => "first block torn (fixup mismatch) or unreadable",
            Self::BadHeader => "implausible record header",
        }
    }
}

/// What applying the update sequence found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fixups {
    pub usa_offset: usize,
    pub usn: u16,
    /// Indices of the 512-byte blocks whose last two bytes didn't match the
    /// USN. Their contents are stale and must not be used.
    pub torn: Vec<usize>,
}

impl Fixups {
    pub fn is_intact(&self) -> bool {
        self.torn.is_empty()
    }

    /// Whether the record bytes in `range` avoid every torn block.
    pub fn range_ok(&self, range: Range<usize>) -> bool {
        if range.is_empty() {
            return true;
        }
        let first = range.start / FIXUP_BLOCK;
        let last = (range.end - 1) / FIXUP_BLOCK;
        !self.torn.iter().any(|&b| (first..=last).contains(&b))
    }

    /// Record offset of the USA slot holding the original last two bytes
    /// of block `block`.
    pub fn saved_bytes_offset(&self, block: usize) -> usize {
        self.usa_offset + 2 + 2 * block
    }
}

/// Check the signature and apply the update sequence in place.
///
/// Every block is checked independently. Blocks that fail are reported in
/// [`Fixups::torn`] and left as they are. The record is only rejected
/// outright when the first block, which holds the header, is torn.
pub fn apply_fixups(buf: &mut [u8]) -> Result<Fixups, RecordError> {
    match buf.get(0..4) {
        Some(s) if s == SIGNATURE => {}
        Some(s) if s == SIGNATURE_BAAD => return Err(RecordError::MarkedBad),
        _ => return Err(RecordError::NotARecord),
    }
    let usa_offset = usize::from(le16(buf, 4).ok_or(RecordError::BadUpdateSequence)?);
    let usa_count = usize::from(le16(buf, 6).ok_or(RecordError::BadUpdateSequence)?);
    let blocks = buf.len() / FIXUP_BLOCK;
    // The USA holds the USN plus one saved pair per block, and it must sit
    // inside the first block, before that block's own fixup bytes.
    if blocks == 0
        || usa_count != blocks + 1
        || usa_offset < 0x28
        || usa_offset % 2 != 0
        || usa_offset + 2 * usa_count > FIXUP_BLOCK - 2
    {
        return Err(RecordError::BadUpdateSequence);
    }
    let usn = le16(buf, usa_offset).ok_or(RecordError::BadUpdateSequence)?;
    let mut torn = Vec::new();
    for block in 0..blocks {
        let end = (block + 1) * FIXUP_BLOCK;
        let saved = usa_offset + 2 + 2 * block;
        if buf[end - 2..end] == usn.to_le_bytes() {
            buf.copy_within(saved..saved + 2, end - 2);
        } else {
            torn.push(block);
        }
    }
    if torn.first() == Some(&0) {
        return Err(RecordError::HeaderTorn);
    }
    Ok(Fixups { usa_offset, usn, torn })
}

/// The fixed part of a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordHeader {
    pub lsn: u64,
    pub seq: u16,
    pub link_count: u16,
    pub first_attr: usize,
    pub flags: u16,
    pub bytes_used: usize,
    pub bytes_allocated: usize,
    /// For extension records, the base record they belong to.
    pub base: Option<FileRef>,
    /// The record's own number, stored by Windows XP and later.
    pub number: Option<u32>,
}

impl RecordHeader {
    pub fn parse(buf: &[u8], fixups: &Fixups) -> Result<Self, RecordError> {
        let bad = RecordError::BadHeader;
        let first_attr = usize::from(le16(buf, 0x14).ok_or(bad)?);
        let bytes_used = le32(buf, 0x18).ok_or(bad)? as usize;
        let bytes_allocated = le32(buf, 0x1C).ok_or(bad)? as usize;
        if first_attr < fixups.usa_offset || first_attr % 8 != 0 || first_attr + 4 > buf.len() {
            return Err(bad);
        }
        let base = FileRef::from_u64(le64(buf, 0x20).ok_or(bad)?);
        Ok(Self {
            lsn: le64(buf, 0x08).ok_or(bad)?,
            seq: le16(buf, 0x10).ok_or(bad)?,
            link_count: le16(buf, 0x12).ok_or(bad)?,
            first_attr,
            flags: le16(buf, 0x16).ok_or(bad)?,
            // A damaged "bytes used" mustn't stop us reading what's there.
            bytes_used: bytes_used.clamp(first_attr, buf.len()),
            bytes_allocated,
            base: (base.record != 0).then_some(base),
            number: (fixups.usa_offset >= 0x30).then(|| le32(buf, 0x2C)).flatten(),
        })
    }

    pub fn in_use(&self) -> bool {
        self.flags & FLAG_IN_USE != 0
    }

    pub fn is_dir(&self) -> bool {
        self.flags & FLAG_DIRECTORY != 0
    }
}

/// Attribute type codes.
pub mod ty {
    pub const STANDARD_INFORMATION: u32 = 0x10;
    pub const ATTRIBUTE_LIST: u32 = 0x20;
    pub const FILE_NAME: u32 = 0x30;
    pub const VOLUME_NAME: u32 = 0x60;
    pub const VOLUME_INFORMATION: u32 = 0x70;
    pub const DATA: u32 = 0x80;
    pub const INDEX_ROOT: u32 = 0x90;
    pub const INDEX_ALLOCATION: u32 = 0xA0;
    pub const BITMAP: u32 = 0xB0;
    pub const END: u32 = 0xFFFF_FFFF;
}

/// Attribute flags.
pub const ATTR_COMPRESSION_MASK: u16 = 0x00FF;
pub const ATTR_ENCRYPTED: u16 = 0x4000;
pub const ATTR_SPARSE: u16 = 0x8000;

/// One attribute's header, located within its record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawAttr {
    pub ty: u32,
    /// Offset of the attribute within the record.
    pub offset: usize,
    pub len: usize,
    pub name: String,
    pub flags: u16,
    pub id: u16,
    pub form: Form,
}

/// Where an attribute's value lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Form {
    /// Inside the record, at this record-relative byte range.
    Resident {
        value: Range<usize>,
    },
    NonResident(NonResidentHeader),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonResidentHeader {
    pub start_vcn: u64,
    pub last_vcn: u64,
    /// Record-relative range holding the mapping pairs.
    pub runlist: Range<usize>,
    pub compression_unit: u16,
    pub allocated_size: u64,
    pub data_size: u64,
    pub initialized_size: u64,
}

impl RawAttr {
    pub fn is_compressed(&self) -> bool {
        self.flags & ATTR_COMPRESSION_MASK != 0
            || matches!(&self.form, Form::NonResident(nr) if nr.compression_unit != 0 && self.flags & ATTR_SPARSE == 0)
    }

    pub fn is_encrypted(&self) -> bool {
        self.flags & ATTR_ENCRYPTED != 0
    }
}

/// Every attribute in a fixed-up record, in on-disk order.
///
/// Attributes that touch a torn block are left out: their bytes may be
/// from an older version of the record. Walking stops at the end marker,
/// at the end of the used area, or at the first header that doesn't make
/// sense.
pub fn attributes(buf: &[u8], header: &RecordHeader, fixups: &Fixups) -> Vec<RawAttr> {
    let mut out = Vec::new();
    let end = header.bytes_used.min(buf.len());
    let mut at = header.first_attr;
    // Each attribute takes at least 24 bytes, which bounds the loop too.
    while at + 8 <= end && out.len() < buf.len() / 24 {
        if !fixups.range_ok(at..at + 8) {
            break;
        }
        let Some(ty) = le32(buf, at) else { break };
        if ty == ty::END {
            break;
        }
        let Some(len) = le32(buf, at + 4).map(|l| l as usize) else { break };
        if len < 24 || len % 8 != 0 || at + len > end {
            break;
        }
        if fixups.range_ok(at..at + len)
            && let Some(attr) = parse_attr(&buf[..at + len], at, ty, len)
        {
            out.push(attr);
        }
        at += len;
    }
    out
}

fn parse_attr(buf: &[u8], at: usize, ty: u32, len: usize) -> Option<RawAttr> {
    let non_resident = *buf.get(at + 8)? != 0;
    let name_len = usize::from(*buf.get(at + 9)?);
    let name_off = usize::from(le16(buf, at + 10)?);
    let flags = le16(buf, at + 12)?;
    let id = le16(buf, at + 14)?;
    let name = if name_len == 0 {
        String::new()
    } else {
        if name_off + name_len * 2 > len {
            return None;
        }
        String::from_utf16_lossy(&crate::utf16_units(buf, at + name_off, name_len)?)
    };
    let form = if non_resident {
        if len < 0x40 {
            return None;
        }
        let runlist_off = usize::from(le16(buf, at + 0x20)?);
        if runlist_off < 0x40 || runlist_off > len {
            return None;
        }
        Form::NonResident(NonResidentHeader {
            start_vcn: le64(buf, at + 0x10)?,
            last_vcn: le64(buf, at + 0x18)?,
            runlist: at + runlist_off..at + len,
            compression_unit: le16(buf, at + 0x22)?,
            allocated_size: le64(buf, at + 0x28)?,
            data_size: le64(buf, at + 0x30)?,
            initialized_size: le64(buf, at + 0x38)?,
        })
    } else {
        let value_len = le32(buf, at + 0x10)? as usize;
        let value_off = usize::from(le16(buf, at + 0x14)?);
        if value_off < 0x18 || value_off.checked_add(value_len)? > len {
            return None;
        }
        Form::Resident { value: at + value_off..at + value_off + value_len }
    };
    Some(RawAttr { ty, offset: at, len, name, flags, id, form })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1024-byte record with the USA at 0x30, one attribute and fixups applied.
    fn record() -> Vec<u8> {
        let mut r = vec![0u8; 1024];
        r[0..4].copy_from_slice(SIGNATURE);
        r[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        r[6..8].copy_from_slice(&3u16.to_le_bytes());
        r[0x10..0x12].copy_from_slice(&7u16.to_le_bytes());
        r[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
        r[0x16..0x18].copy_from_slice(&FLAG_IN_USE.to_le_bytes());
        r[0x1C..0x20].copy_from_slice(&1024u32.to_le_bytes());
        r[0x2C..0x30].copy_from_slice(&42u32.to_le_bytes());
        // A resident attribute spanning the first block boundary.
        let a = 0x38;
        r[a..a + 4].copy_from_slice(&ty::DATA.to_le_bytes());
        r[a + 4..a + 8].copy_from_slice(&0x1F0u32.to_le_bytes());
        r[a + 0x10..a + 0x14].copy_from_slice(&0x1D0u32.to_le_bytes());
        r[a + 0x14..a + 0x16].copy_from_slice(&0x18u16.to_le_bytes());
        for i in 0..0x1D0 {
            r[a + 0x18 + i] = i as u8;
        }
        let end = a + 0x1F0;
        r[end..end + 4].copy_from_slice(&ty::END.to_le_bytes());
        r[0x18..0x1C].copy_from_slice(&((end + 8) as u32).to_le_bytes());
        // Protect: USN 0x0005, save the last two bytes of each block.
        r[0x30..0x32].copy_from_slice(&5u16.to_le_bytes());
        for b in 0..2 {
            let e = (b + 1) * 512;
            let (saved, tail) = (0x32 + 2 * b, [r[e - 2], r[e - 1]]);
            r[saved..saved + 2].copy_from_slice(&tail);
            r[e - 2..e].copy_from_slice(&5u16.to_le_bytes());
        }
        r
    }

    #[test]
    fn fixups_restore_the_original_bytes() {
        let mut r = record();
        let f = apply_fixups(&mut r).unwrap_or_else(|e| panic!("{e}"));
        assert!(f.is_intact());
        let h = RecordHeader::parse(&r, &f).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((h.seq, h.number, h.in_use(), h.base), (7, Some(42), true, None));
        let attrs = attributes(&r, &h, &f);
        assert_eq!(attrs.len(), 1);
        let Form::Resident { value } = &attrs[0].form else { panic!("resident expected") };
        // The bytes under the first block's fixup are back.
        assert_eq!(&r[value.clone()][..0x1D0], &(0..0x1D0).map(|i| i as u8).collect::<Vec<_>>()[..]);
    }

    #[test]
    fn torn_block_drops_only_what_it_touches() {
        let mut r = record();
        r[1022] ^= 0xFF; // block 1 never written
        let f = apply_fixups(&mut r).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(f.torn, vec![1]);
        let h = RecordHeader::parse(&r, &f).unwrap_or_else(|e| panic!("{e}"));
        // The attribute crosses into block 1, so it's dropped.
        assert!(attributes(&r, &h, &f).is_empty());
        assert!(f.range_ok(0..512) && !f.range_ok(500..513));

        let mut r = record();
        r[510] ^= 0xFF;
        assert_eq!(apply_fixups(&mut r), Err(RecordError::HeaderTorn));
    }

    #[test]
    fn rejects_bad_signatures_and_arrays() {
        let mut r = record();
        r[0..4].copy_from_slice(SIGNATURE_BAAD);
        assert_eq!(apply_fixups(&mut r), Err(RecordError::MarkedBad));
        let mut r = record();
        r[6] = 9;
        assert_eq!(apply_fixups(&mut r), Err(RecordError::BadUpdateSequence));
        let mut r = record();
        r[4] = 0xFF;
        r[5] = 0x01;
        assert_eq!(apply_fixups(&mut r), Err(RecordError::BadUpdateSequence));
        assert_eq!(apply_fixups(&mut [0u8; 3]), Err(RecordError::NotARecord));
    }

    #[test]
    fn sequence_matching() {
        let r = FileRef { record: 70, seq: 4 };
        assert!(r.matches(4, true));
        assert!(!r.matches(5, true), "reused for something else");
        assert!(r.matches(5, false), "deleted after the reference was made");
        assert!(!r.matches(6, false), "reused and deleted again");
        assert!(FileRef { record: 70, seq: 0xFFFF }.matches(1, false));
        assert_eq!(FileRef::from_u64(0x0005_0000_0000_0040), FileRef { record: 0x40, seq: 5 });
    }
}
