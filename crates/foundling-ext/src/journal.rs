//! The ext3/ext4 journal (jbd2), read for the older copies of metadata
//! blocks it still holds.
//!
//! The journal is a circular log. Each transaction is a descriptor block
//! listing which file system blocks follow (tags), the copies themselves,
//! and a commit block. Once a transaction is written to its home blocks the
//! journal is free to overwrite it, but until that happens the copies stay.
//! Deleting a file on ext4 rewrites its inode (extent tree emptied, size 0)
//! and its folder's block, but the copies from when the file was written
//! are often still in the journal: that's where `extundelete` and
//! `ext4magic` find deleted files, and so does Foundling.
//!
//! Every block of the log is examined, not just the live part, and a
//! transaction counts as committed only if its descriptors and commit block
//! line up with the same sequence number; copies from torn ones are kept
//! too, marked as such. With journal checksums (v2/v3, which
//! `metadata_csum` turns on), each copy's checksum is checked too.

use crate::be32;
use crate::crc::crc32c;

pub const MAGIC: u32 = 0xC03B_3998;

mod block_type {
    pub const DESCRIPTOR: u32 = 1;
    pub const COMMIT: u32 = 2;
    pub const SB_V1: u32 = 3;
    pub const SB_V2: u32 = 4;
    pub const REVOKE: u32 = 5;
}

mod incompat {
    pub const BIT64: u32 = 0x2;
    pub const CSUM_V2: u32 = 0x8;
    pub const CSUM_V3: u32 = 0x10;
    pub const FAST_COMMIT: u32 = 0x20;
}

mod tag_flag {
    pub const ESCAPE: u32 = 1;
    pub const SAME_UUID: u32 = 2;
    pub const LAST_TAG: u32 = 8;
}

/// The journal's own superblock (journal block 0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalSb {
    pub block_size: u32,
    /// Blocks in the journal.
    pub maxlen: u32,
    /// The first block of the log.
    pub first: u32,
    pub sequence: u32,
    /// Where replay would start; 0 when the journal is clean.
    pub start: u32,
    pub incompat: u32,
    pub uuid: [u8; 16],
    pub fast_commit_blocks: u32,
}

impl JournalSb {
    pub fn parse(b: &[u8]) -> Option<Self> {
        if be32(b, 0)? != MAGIC {
            return None;
        }
        let ty = be32(b, 4)?;
        if ty != block_type::SB_V1 && ty != block_type::SB_V2 {
            return None;
        }
        let v2 = ty == block_type::SB_V2;
        let mut uuid = [0u8; 16];
        if v2 {
            uuid.copy_from_slice(b.get(0x30..0x40)?);
        }
        let incompat = if v2 { be32(b, 0x28)? } else { 0 };
        let sb = Self {
            block_size: be32(b, 0xC)?,
            maxlen: be32(b, 0x10)?,
            first: be32(b, 0x14)?,
            sequence: be32(b, 0x18)?,
            start: be32(b, 0x1C)?,
            incompat,
            uuid,
            fast_commit_blocks: if incompat & incompat::FAST_COMMIT != 0 {
                match be32(b, 0x54)? {
                    0 => 256,
                    n => n,
                }
            } else {
                0
            },
        };
        let sane = sb.block_size.is_power_of_two()
            && (1024..=65536).contains(&sb.block_size)
            && sb.first >= 1
            && sb.first < sb.log_end();
        sane.then_some(sb)
    }

    /// One past the last block of the log (fast-commit blocks come after).
    pub fn log_end(&self) -> u32 {
        self.maxlen.saturating_sub(self.fast_commit_blocks)
    }

    fn has(&self, f: u32) -> bool {
        self.incompat & f != 0
    }

    fn csum_v2or3(&self) -> bool {
        self.has(incompat::CSUM_V2) || self.has(incompat::CSUM_V3)
    }

    fn tag_bytes(&self) -> usize {
        if self.has(incompat::CSUM_V3) {
            return 16;
        }
        let mut sz = 12;
        if self.has(incompat::CSUM_V2) {
            sz += 2;
        }
        if self.has(incompat::BIT64) { sz } else { sz - 4 }
    }

    /// The seed of the per-block checksums.
    pub fn csum_seed(&self) -> u32 {
        crc32c(!0, &self.uuid)
    }

    /// Whether a logged copy's contents match its tag checksum.
    pub fn copy_checksum_ok(&self, l: &Logged, data: &[u8]) -> Option<bool> {
        let want = l.tag_csum?;
        let mut c = crc32c(self.csum_seed(), &l.seq.to_be_bytes());
        c = crc32c(c, data);
        Some(if self.has(incompat::CSUM_V3) { c == want } else { c & 0xFFFF == want })
    }

    /// The journal block after `j`, wrapping around the log.
    fn next(&self, j: u32) -> u32 {
        let n = j + 1;
        if n >= self.log_end() { self.first } else { n }
    }

    /// `j` advanced by `n` blocks, wrapping.
    fn advance(&self, j: u32, n: u32) -> u32 {
        let len = self.log_end() - self.first;
        if len == 0 {
            return j;
        }
        self.first + (j - self.first + n % len) % len
    }
}

/// A file system block's copy in the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Logged {
    pub fs_block: u64,
    /// The transaction's sequence number.
    pub seq: u32,
    /// The journal block holding the copy.
    pub jblock: u32,
    /// The copy's first four bytes were the journal's magic and were
    /// zeroed in the log; put them back before use.
    pub escaped: bool,
    /// The transaction's commit block was found.
    pub committed: bool,
    pub tag_csum: Option<u32>,
}

/// What a header block in the log is.
#[derive(Debug, Clone, Copy)]
struct Header {
    ty: u32,
    seq: u32,
}

/// Every copy the log describes. `read(j, buf)` fills `buf` with journal
/// blocks starting at `j` (as many as fit) and says whether that worked.
pub fn scan(sb: &JournalSb, read: &mut dyn FnMut(u32, &mut [u8]) -> bool) -> Vec<Logged> {
    const CHUNK_BLOCKS: u32 = 256;
    let bs = sb.block_size as usize;
    let end = sb.log_end();
    let mut headers: Vec<Option<Header>> = vec![None; end as usize];
    let mut pending: Vec<(u32, Header, Vec<Tag>)> = Vec::new();
    let mut buf = vec![0u8; CHUNK_BLOCKS as usize * bs];
    let mut j = sb.first;
    while j < end {
        let n = CHUNK_BLOCKS.min(end - j);
        let chunk = &mut buf[..n as usize * bs];
        if !read(j, chunk) {
            // Fall back to single blocks so one bad sector loses one block.
            for k in 0..n {
                let one = &mut chunk[k as usize * bs..(k as usize + 1) * bs];
                if !read(j + k, one) {
                    one.fill(0);
                }
            }
        }
        for k in 0..n {
            let b = &chunk[k as usize * bs..(k as usize + 1) * bs];
            if be32(b, 0) != Some(MAGIC) {
                continue;
            }
            let (Some(ty), Some(seq)) = (be32(b, 4), be32(b, 8)) else { continue };
            let h = Header { ty, seq };
            headers[(j + k) as usize] = Some(h);
            if ty == block_type::DESCRIPTOR {
                pending.push((j + k, h, parse_tags(sb, b)));
            }
        }
        j += n;
    }

    let counts: std::collections::HashMap<u32, u32> =
        pending.iter().map(|(at, _, tags)| (*at, tags.len() as u32)).collect();
    let mut out = Vec::new();
    for (at, h, tags) in pending {
        let committed = committed(sb, &headers, &counts, at, h.seq);
        let mut data = sb.next(at);
        for (fs_block, flags, csum) in tags {
            out.push(Logged {
                fs_block,
                seq: h.seq,
                jblock: data,
                escaped: flags & tag_flag::ESCAPE != 0,
                committed,
                tag_csum: csum,
            });
            data = sb.next(data);
        }
    }
    out
}

/// Whether the transaction whose descriptor is at `at` reaches a commit
/// block with its sequence number, through its own descriptor and revoke
/// blocks only.
fn committed(
    sb: &JournalSb,
    headers: &[Option<Header>],
    counts: &std::collections::HashMap<u32, u32>,
    at: u32,
    seq: u32,
) -> bool {
    let mut j = at;
    for _ in 0..4096 {
        let Some(h) = headers.get(j as usize).copied().flatten() else { return false };
        if h.seq != seq {
            return false;
        }
        match h.ty {
            block_type::COMMIT => return true,
            block_type::DESCRIPTOR => {
                // Its copies follow; they carry no header.
                let n = counts.get(&j).copied().unwrap_or(0);
                j = sb.advance(j, n + 1);
            }
            block_type::REVOKE => j = sb.next(j),
            _ => return false,
        }
    }
    false
}

/// A descriptor tag: (file system block, flags, checksum).
type Tag = (u64, u32, Option<u32>);

/// A descriptor's tags.
fn parse_tags(sb: &JournalSb, b: &[u8]) -> Vec<Tag> {
    let v3 = sb.has(incompat::CSUM_V3);
    let v2 = sb.has(incompat::CSUM_V2);
    let bit64 = sb.has(incompat::BIT64);
    let tb = sb.tag_bytes();
    let limit = if sb.csum_v2or3() { b.len() - 4 } else { b.len() };
    let mut out = Vec::new();
    let mut pos = 12;
    while pos + tb <= limit {
        let Some(lo) = be32(b, pos) else { break };
        let (flags, hi, csum) = if v3 {
            (be32(b, pos + 4).unwrap_or(0), be32(b, pos + 8).unwrap_or(0), be32(b, pos + 12))
        } else {
            let csum16 = u32::from(u16::from_be_bytes([b[pos + 4], b[pos + 5]]));
            let flags = u32::from(u16::from_be_bytes([b[pos + 6], b[pos + 7]]));
            let hi = if bit64 { be32(b, pos + 8).unwrap_or(0) } else { 0 };
            (flags, hi, v2.then_some(csum16))
        };
        let hi = if bit64 { u64::from(hi) } else { 0 };
        out.push((u64::from(lo) | hi << 32, flags, csum));
        pos += tb;
        if flags & tag_flag::SAME_UUID == 0 {
            pos += 16;
        }
        if flags & tag_flag::LAST_TAG != 0 {
            break;
        }
    }
    out
}

/// Undo the journal's escaping of a copy whose first word was its magic.
pub fn unescape(l: &Logged, data: &mut [u8]) {
    if l.escaped && data.len() >= 4 {
        data[..4].copy_from_slice(&MAGIC.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jsb(incompat: u32) -> JournalSb {
        JournalSb {
            block_size: 1024,
            maxlen: 64,
            first: 1,
            sequence: 7,
            start: 0,
            incompat,
            uuid: [1; 16],
            fast_commit_blocks: 0,
        }
    }

    fn header(b: &mut [u8], ty: u32, seq: u32) {
        b[0..4].copy_from_slice(&MAGIC.to_be_bytes());
        b[4..8].copy_from_slice(&ty.to_be_bytes());
        b[8..12].copy_from_slice(&seq.to_be_bytes());
    }

    #[test]
    fn finds_committed_copies_and_wraps() {
        let sb = jsb(0);
        let mut log = vec![0u8; 64 * 1024];
        // Transaction 5: descriptor at 62, copies of fs blocks 100 and 200
        // at 63 and (wrapping) 1, commit at 2.
        {
            let d = &mut log[62 * 1024..63 * 1024];
            header(d, block_type::DESCRIPTOR, 5);
            d[12..16].copy_from_slice(&100u32.to_be_bytes());
            d[18..20].copy_from_slice(&0u16.to_be_bytes()); // flags: uuid follows
            let p = 12 + 8 + 16;
            d[p..p + 4].copy_from_slice(&200u32.to_be_bytes());
            d[p + 6..p + 8].copy_from_slice(&((tag_flag::SAME_UUID | tag_flag::LAST_TAG) as u16).to_be_bytes());
        }
        header(&mut log[2 * 1024..3 * 1024], block_type::COMMIT, 5);
        // A stray descriptor whose commit was overwritten.
        header(&mut log[10 * 1024..11 * 1024], block_type::DESCRIPTOR, 3);
        let mut read = |j: u32, buf: &mut [u8]| {
            let s = j as usize * 1024;
            buf.copy_from_slice(&log[s..s + buf.len()]);
            true
        };
        let got = scan(&sb, &mut read);
        let five: Vec<(u64, u32, bool)> =
            got.iter().filter(|l| l.seq == 5).map(|l| (l.fs_block, l.jblock, l.committed)).collect();
        assert_eq!(five, [(100, 63, true), (200, 1, true)]);
    }
}
