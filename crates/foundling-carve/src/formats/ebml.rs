//! Matroska and WebM (EBML): MKV, MKA, WebM.
//!
//! An EBML header (with DocType `matroska` or `webm`), then one Segment.
//! The Segment's children chain by their sizes; a Segment of unknown size
//! (a live recording, as browsers write WebM) ends where the chain does.
//! Checks: the Info and Tracks elements are there, every block inside every
//! Cluster belongs to a track listed in Tracks, and the SeekHead's entries
//! point at the elements they name. That rejects glued-together pieces.
//! Named from the Segment's DateUTC and Title.

use foundling_core::Timestamp;

use super::{chain_end_known, timestamp_from_secs};
use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Ebml;

const MAX_LEN: u64 = 64 << 30;
const UNKNOWN: u64 = u64::MAX;

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const INFO: u32 = 0x1549_A966;
const TRACKS: u32 = 0x1654_AE6B;
const CLUSTER: u32 = 0x1F43_B675;
const CUES: u32 = 0x1C53_BB6B;
const CHAPTERS: u32 = 0x1043_A770;
const TAGS: u32 = 0x1254_C367;
const ATTACHMENTS: u32 = 0x1941_A469;
const VOID: u32 = 0xEC;
const CRC32: u32 = 0xBF;
const SEGMENT_CHILDREN: [u32; 10] = [SEEK_HEAD, INFO, TRACKS, CLUSTER, CUES, CHAPTERS, TAGS, ATTACHMENTS, VOID, CRC32];
/// What may sit inside a Cluster.
const CLUSTER_CHILDREN: [u32; 9] = [0xE7, 0xA3, 0xA0, 0xA7, 0xAB, 0x5854, 0xAF, VOID, CRC32];
/// Seconds from 1970 to 2001-01-01, Matroska's epoch.
const MKV_EPOCH: i64 = 978_307_200;
/// Blocks checked against the track list, at most.
const MAX_BLOCKS: u32 = 200_000;

#[derive(Debug, Clone, Copy)]
struct El {
    id: u32,
    /// Offset of the payload, relative to the file start.
    data: u64,
    size: u64,
}

/// Read an element ID (marker bits kept) at `at`.
fn read_id(r: &Reader<'_>, at: u64) -> Option<(u32, u64)> {
    let b0 = r.u8(at)?;
    let n = b0.leading_zeros() as u64 + 1;
    if n > 4 {
        return None;
    }
    let mut id = u32::from(b0);
    for i in 1..n {
        id = (id << 8) | u32::from(r.u8(at + i)?);
    }
    Some((id, n))
}

/// Read a size (marker bit removed) at `at`; all ones is "unknown".
fn read_size(r: &Reader<'_>, at: u64) -> Option<(u64, u64)> {
    let b0 = r.u8(at)?;
    if b0 == 0 {
        return None;
    }
    let n = b0.leading_zeros() as u64 + 1;
    let mut v = u64::from(b0) & (0xFF >> n);
    let mut ones = v == (0xFF >> n);
    for i in 1..n {
        let b = r.u8(at + i)?;
        ones &= b == 0xFF;
        v = (v << 8) | u64::from(b);
    }
    Some((if ones { UNKNOWN } else { v }, n))
}

fn element(r: &Reader<'_>, start: u64, pos: u64) -> Option<El> {
    let (id, a) = read_id(r, start + pos)?;
    let (size, b) = read_size(r, start + pos + a)?;
    Some(El { id, data: pos + a + b, size })
}

fn uint(r: &Reader<'_>, start: u64, e: &El) -> Option<u64> {
    (e.size <= 8).then(|| (0..e.size).try_fold(0u64, |v, i| Some((v << 8) | u64::from(r.u8(start + e.data + i)?))))?
}

/// The children of `parent` (a known-size master element).
fn children(r: &Reader<'_>, start: u64, parent: &El, max: usize) -> Vec<El> {
    let mut out = Vec::new();
    let end = parent.data.saturating_add(parent.size);
    let mut pos = parent.data;
    while pos < end && out.len() < max {
        let Some(e) = element(r, start, pos) else { break };
        if e.size == UNKNOWN || e.data + e.size > end {
            break;
        }
        pos = e.data + e.size;
        out.push(e);
    }
    out
}

impl Format for Ebml {
    fn name(&self) -> &'static str {
        "ebml"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x1A])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[..4] == [0x1A, 0x45, 0xDF, 0xA3] && h[4] != 0
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let hdr = element(r, start, 0)?;
        if hdr.id != 0x1A45_DFA3 || hdr.size == UNKNOWN || hdr.size > 4096 {
            return None;
        }
        let mut doctype = None;
        for e in children(r, start, &hdr, 32) {
            if e.id == 0x4282 && e.size <= 32 {
                doctype = r.bytes(start + e.data, e.size as usize);
            }
        }
        let doctype = doctype?;
        let webm = match doctype.split(|&b| b == 0).next()? {
            b"webm" => true,
            b"matroska" => false,
            _ => return None,
        };
        let seg = element(r, start, hdr.data + hdr.size)?;
        if seg.id != SEGMENT {
            return None;
        }
        let seg_end = if seg.size == UNKNOWN { avail } else { seg.data.saturating_add(seg.size) };
        let mut truncated = seg_end > avail;
        let seg_end = seg_end.min(avail);

        // Walk the Segment's children.
        let mut top: Vec<El> = Vec::new();
        let mut pos = seg.data;
        let mut broken_at = None;
        let mut clusters = 0u32;
        let mut cluster_bad = None;
        let mut tracks: Vec<u64> = Vec::new();
        let mut audio_only = true;
        let mut blocks = 0u32;
        let mut last_top = pos;
        while pos < seg_end {
            last_top = pos;
            let Some(mut e) = element(r, start, pos).filter(|e| SEGMENT_CHILDREN.contains(&e.id)) else {
                broken_at = Some(pos);
                break;
            };
            if e.size == UNKNOWN {
                if e.id != CLUSTER {
                    broken_at = Some(pos);
                    break;
                }
                // A cluster of unknown size ends where its children do.
                let mut p = e.data;
                while p < seg_end {
                    match element(r, start, p) {
                        Some(c) if CLUSTER_CHILDREN.contains(&c.id) && c.size != UNKNOWN => {
                            p = c.data + c.size;
                            // A last block the input cuts off.
                            if p > seg_end {
                                truncated = true;
                                break;
                            }
                        }
                        _ => break,
                    }
                }
                e.size = p.min(seg_end) - e.data;
            }
            if e.data + e.size > seg_end {
                truncated = true;
                top.push(El { size: seg_end - e.data, ..e });
                pos = seg_end;
                break;
            }
            match e.id {
                TRACKS => {
                    for t in children(r, start, &e, 1000).iter().filter(|t| t.id == 0xAE) {
                        for f in children(r, start, t, 1000) {
                            match f.id {
                                0xD7 => tracks.extend(uint(r, start, &f)),
                                0x83 => audio_only &= uint(r, start, &f) == Some(2),
                                _ => {}
                            }
                        }
                    }
                }
                CLUSTER => {
                    clusters += 1;
                    if cluster_bad.is_none() && blocks < MAX_BLOCKS {
                        for c in children(r, start, &e, 100_000) {
                            let block_track = match c.id {
                                0xA3 => read_size(r, start + c.data).map(|v| v.0),
                                0xA0 => children(r, start, &c, 64)
                                    .iter()
                                    .find(|b| b.id == 0xA1)
                                    .and_then(|b| read_size(r, start + b.data).map(|v| v.0)),
                                _ => continue,
                            };
                            blocks += 1;
                            if !block_track.is_some_and(|t| tracks.contains(&t)) {
                                cluster_bad.get_or_insert(c.data);
                                break;
                            }
                        }
                    }
                }
                _ => {}
            }
            top.push(e);
            pos = e.data + e.size;
        }
        let has = |id: u32| top.iter().any(|e| e.id == id);
        if !has(INFO) || !has(TRACKS) || tracks.is_empty() {
            return None;
        }
        let end = if seg.size == UNKNOWN { broken_at.unwrap_or(pos) } else { pos };
        let seek_ok = seek_head_ok(r, start, seg.data, &top);
        let check = if truncated {
            Check::DamagedFrom { intact: end }
        } else if let Some(at) = broken_at.filter(|_| seg.size != UNKNOWN) {
            Check::DamagedFrom { intact: at }
        } else if let Some(at) = cluster_bad {
            Check::DamagedFrom { intact: at }
        } else if clusters == 0 || !seek_ok {
            Check::DecodeFailed
        } else {
            Check::StructureOk
        };
        let len = if seg.size == UNKNOWN || truncated { end } else { seg_end };
        let (ext, category) = match (webm, audio_only) {
            (true, true) => ("weba", Category::Audio),
            (true, false) => ("webm", Category::Video),
            (false, true) => ("mka", Category::Audio),
            (false, false) => ("mkv", Category::Video),
        };
        // A segment of unknown size (a live recording) records no end.
        let open = seg.size == UNKNOWN && !chain_end_known(start + last_top, start + end);
        let mut c = Carved::new(len, ext, category, check).end_uncertain_if(open);
        if let Some(info) = top.iter().find(|e| e.id == INFO) {
            for f in children(r, start, info, 100) {
                match f.id {
                    0x4461 if f.size == 8 => c.taken = date_utc(r.u64be(start + f.data)?),
                    0x7BA9 if f.size <= 200 => {
                        let t = String::from_utf8_lossy(&r.bytes(start + f.data, f.size as usize)?).trim().to_string();
                        c.title = (!t.is_empty()).then_some(t);
                    }
                    _ => {}
                }
            }
        }
        Some(c)
    }
}

/// Every SeekHead entry (within the part that was found) must point at an
/// element with the ID it names.
fn seek_head_ok(r: &Reader<'_>, start: u64, seg_data: u64, top: &[El]) -> bool {
    let Some(end) = top.last().map(|e| e.data + e.size) else { return true };
    for sh in top.iter().filter(|e| e.id == SEEK_HEAD) {
        for seek in children(r, start, sh, 1000).iter().filter(|e| e.id == 0x4DBB) {
            let kids = children(r, start, seek, 8);
            let id = kids
                .iter()
                .find(|e| e.id == 0x53AB)
                .and_then(|e| (e.size <= 4).then(|| r.bytes(start + e.data, e.size as usize)).flatten());
            let at = kids.iter().find(|e| e.id == 0x53AC).and_then(|e| uint(r, start, e));
            let (Some(id), Some(at)) = (id, at) else { return false };
            let target = seg_data + at;
            if target >= end {
                continue;
            }
            let want = id.iter().fold(0u32, |v, &b| (v << 8) | u32::from(b));
            if read_id(r, start + target).map(|v| v.0) != Some(want) {
                return false;
            }
        }
    }
    true
}

/// Matroska's DateUTC: nanoseconds since 2001-01-01, signed.
fn date_utc(ns: u64) -> Option<Timestamp> {
    timestamp_from_secs((ns as i64).div_euclid(1_000_000_000) + MKV_EPOCH, 0)
}
