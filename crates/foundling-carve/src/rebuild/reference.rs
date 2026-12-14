//! Reading the reference movie's `moov`: every track's boxes as they are
//! (to copy into the rebuilt index) and its sample tables (to learn from).

use super::RebuildError;

/// The most samples a reference track is read with.
const MAX_SAMPLES: usize = 1 << 22;

/// One box in a byte slice: type, payload range, whole range.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Bx {
    pub ty: [u8; 4],
    pub body: (usize, usize),
    pub whole: (usize, usize),
}

/// The boxes in `d[from..to]`.
pub(crate) fn boxes(d: &[u8], from: usize, to: usize) -> Vec<Bx> {
    let mut out = Vec::new();
    let mut p = from;
    let to = to.min(d.len());
    while p + 8 <= to && out.len() < 4096 {
        let size = u32::from_be_bytes([d[p], d[p + 1], d[p + 2], d[p + 3]]) as usize;
        let ty = [d[p + 4], d[p + 5], d[p + 6], d[p + 7]];
        let (size, header) = match size {
            0 => (to - p, 8),
            1 => {
                let Some(b) = d.get(p + 8..p + 16) else { break };
                let Ok(s) = usize::try_from(u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
                else {
                    break;
                };
                (s, 16)
            }
            s => (s, 8),
        };
        if size < header || p.checked_add(size).is_none_or(|e| e > to) {
            break;
        }
        out.push(Bx { ty, body: (p + header, p + size), whole: (p, p + size) });
        p += size;
    }
    out
}

fn find(d: &[u8], from: usize, to: usize, ty: &[u8; 4]) -> Option<Bx> {
    boxes(d, from, to).into_iter().find(|b| &b.ty == ty)
}

fn be32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(at..at + 4)?.try_into().ok()?))
}

fn be64(d: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(d.get(at..at + 8)?.try_into().ok()?))
}

/// How a track's sample sizes are given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Sizes {
    Fixed { size: u32, count: u32 },
    Table(Vec<u32>),
}

impl Sizes {
    pub fn count(&self) -> usize {
        match self {
            Self::Fixed { count, .. } => *count as usize,
            Self::Table(t) => t.len(),
        }
    }

    pub fn get(&self, i: usize) -> Option<u32> {
        match self {
            Self::Fixed { size, count } => (i < *count as usize).then_some(*size),
            Self::Table(t) => t.get(i).copied(),
        }
    }
}

/// One track of the reference, with the boxes the rebuilt index copies.
#[derive(Debug, Clone)]
pub(crate) struct RefTrack {
    pub handler: [u8; 4],
    pub track_id: u32,
    /// Payloads (after the box header) of `tkhd` and `mdhd`.
    pub tkhd: Vec<u8>,
    pub mdhd: Vec<u8>,
    /// Whole boxes: `hdlr`, the media header (`vmhd`, `smhd`, …), `dinf`, `stsd`.
    pub hdlr: Vec<u8>,
    pub mhd: Option<Vec<u8>>,
    pub dinf: Option<Vec<u8>>,
    pub stsd: Vec<u8>,
    pub timescale: u32,
    /// The first sample entry's format (`avc1`, `mp4a`, `sowt`…) and its
    /// whole box.
    pub format: [u8; 4],
    pub entry: Vec<u8>,
    pub stts: Vec<(u32, u32)>,
    pub has_ctts: bool,
    /// The composition offsets (count, offset), when there are any.
    pub ctts: Vec<(u32, i64)>,
    pub stss: Option<Vec<u32>>,
    pub stsc: Vec<(u32, u32)>,
    pub sizes: Sizes,
    pub chunks: Vec<u64>,
    /// The media time of the edit list's first real entry.
    pub media_time: Option<i64>,
}

impl RefTrack {
    /// (chunk offset, samples in it) for every chunk.
    pub fn chunk_counts(&self) -> Option<Vec<(u64, u32)>> {
        let mut out = Vec::with_capacity(self.chunks.len());
        let mut total = 0usize;
        for (i, &off) in self.chunks.iter().enumerate() {
            let chunk = u32::try_from(i + 1).ok()?;
            let at = self.stsc.partition_point(|e| e.0 <= chunk).checked_sub(1)?;
            let per = self.stsc.get(at)?.1;
            total = total.checked_add(per as usize)?;
            if total > MAX_SAMPLES {
                return None;
            }
            out.push((off, per));
        }
        (total == self.sizes.count()).then_some(out)
    }

    /// The most common sample duration.
    pub fn delta(&self) -> Option<u32> {
        self.stts.iter().max_by_key(|e| e.0).map(|e| e.1).filter(|&d| d > 0)
    }
}

/// What the reference's `moov` says.
#[derive(Debug, Clone)]
pub(crate) struct RefMovie {
    /// `mvhd` payload and the movie timescale.
    pub mvhd: Vec<u8>,
    pub timescale: u32,
    pub tracks: Vec<RefTrack>,
}

/// Read a `moov` box's payload.
pub(crate) fn parse_moov(m: &[u8]) -> Result<RefMovie, RebuildError> {
    let bad = RebuildError::ReferenceNotMovie;
    let mvhd = find(m, 0, m.len(), b"mvhd").ok_or(bad.clone())?;
    let mvhd = m[mvhd.body.0..mvhd.body.1].to_vec();
    let timescale = match mvhd.first() {
        Some(1) => be32(&mvhd, 20),
        _ => be32(&mvhd, 12),
    }
    .filter(|&t| t > 0)
    .ok_or(bad.clone())?;
    let mut tracks = Vec::new();
    for t in boxes(m, 0, m.len()).into_iter().filter(|b| &b.ty == b"trak") {
        if let Some(tr) = parse_trak(m, t) {
            tracks.push(tr);
        }
    }
    if tracks.is_empty() {
        return Err(bad);
    }
    Ok(RefMovie { mvhd, timescale, tracks })
}

fn parse_trak(m: &[u8], t: Bx) -> Option<RefTrack> {
    let tkhd = find(m, t.body.0, t.body.1, b"tkhd")?;
    let tkhd_v = m[tkhd.body.0..tkhd.body.1].to_vec();
    let track_id = if tkhd_v.first() == Some(&1) { be32(&tkhd_v, 20)? } else { be32(&tkhd_v, 12)? };
    let media_time = find(m, t.body.0, t.body.1, b"edts")
        .and_then(|e| find(m, e.body.0, e.body.1, b"elst"))
        .and_then(|l| first_edit(&m[l.body.0..l.body.1]));
    let mdia = find(m, t.body.0, t.body.1, b"mdia")?;
    let mdhd = find(m, mdia.body.0, mdia.body.1, b"mdhd")?;
    let mdhd_v = m[mdhd.body.0..mdhd.body.1].to_vec();
    let timescale = if mdhd_v.first() == Some(&1) { be32(&mdhd_v, 20)? } else { be32(&mdhd_v, 12)? };
    let hdlr = find(m, mdia.body.0, mdia.body.1, b"hdlr")?;
    let handler: [u8; 4] = m.get(hdlr.body.0 + 8..hdlr.body.0 + 12)?.try_into().ok()?;
    let minf = find(m, mdia.body.0, mdia.body.1, b"minf")?;
    let in_minf = boxes(m, minf.body.0, minf.body.1);
    let mhd = in_minf
        .iter()
        .find(|b| matches!(&b.ty, b"vmhd" | b"smhd" | b"gmhd" | b"nmhd" | b"sthd" | b"hmhd"))
        .map(|b| m[b.whole.0..b.whole.1].to_vec());
    let dinf = in_minf.iter().find(|b| &b.ty == b"dinf").map(|b| m[b.whole.0..b.whole.1].to_vec());
    let stbl = in_minf.iter().find(|b| &b.ty == b"stbl")?;
    let mut tr = RefTrack {
        handler,
        track_id,
        tkhd: tkhd_v,
        mdhd: mdhd_v,
        hdlr: m[hdlr.whole.0..hdlr.whole.1].to_vec(),
        mhd,
        dinf,
        stsd: Vec::new(),
        timescale,
        format: [0; 4],
        entry: Vec::new(),
        stts: Vec::new(),
        has_ctts: false,
        ctts: Vec::new(),
        stss: None,
        stsc: Vec::new(),
        sizes: Sizes::Table(Vec::new()),
        chunks: Vec::new(),
        media_time,
    };
    for b in boxes(m, stbl.body.0, stbl.body.1) {
        let body = &m[b.body.0..b.body.1];
        match &b.ty {
            b"stsd" => {
                tr.stsd = m[b.whole.0..b.whole.1].to_vec();
                let e = boxes(body, 8, body.len()).into_iter().next()?;
                tr.format = e.ty;
                tr.entry = body[e.whole.0..e.whole.1].to_vec();
            }
            b"stts" => tr.stts = pairs(body)?,
            b"ctts" => {
                tr.has_ctts = true;
                // Version 1 offsets are signed; version 0 ones are read as
                // signed too, as players do.
                tr.ctts = pairs(body)
                    .map(|v| v.into_iter().map(|(n, o)| (n, i64::from(o as i32))).collect())
                    .unwrap_or_default();
            }
            b"stss" => tr.stss = Some(table32(body, 4)?),
            b"stsc" => {
                let n = be32(body, 4)? as usize;
                if n > MAX_SAMPLES || body.len() < 8 + n * 12 {
                    return None;
                }
                tr.stsc = (0..n)
                    .map(|i| (be32(body, 8 + i * 12), be32(body, 12 + i * 12)))
                    .map(|(a, b)| (a.unwrap_or(0), b.unwrap_or(0)))
                    .collect();
            }
            b"stsz" => {
                let size = be32(body, 4)?;
                let count = be32(body, 8)?;
                if count as usize > MAX_SAMPLES {
                    return None;
                }
                tr.sizes = if size != 0 { Sizes::Fixed { size, count } } else { Sizes::Table(table32(body, 8)?) };
            }
            b"stco" => tr.chunks = table32(body, 4)?.into_iter().map(u64::from).collect(),
            b"co64" => {
                let n = be32(body, 4)? as usize;
                if n > MAX_SAMPLES || body.len() < 8 + n * 8 {
                    return None;
                }
                tr.chunks = (0..n).filter_map(|i| be64(body, 8 + i * 8)).collect();
            }
            _ => {}
        }
    }
    (!tr.stsd.is_empty() && timescale > 0).then_some(tr)
}

/// A table of 32-bit numbers whose count is at `body[at..]`.
fn table32(body: &[u8], at: usize) -> Option<Vec<u32>> {
    let n = be32(body, at)? as usize;
    if n > MAX_SAMPLES || body.len() < at + 4 + n * 4 {
        return None;
    }
    (0..n).map(|i| be32(body, at + 4 + i * 4)).collect()
}

fn pairs(body: &[u8]) -> Option<Vec<(u32, u32)>> {
    let n = be32(body, 4)? as usize;
    if n > MAX_SAMPLES || body.len() < 8 + n * 8 {
        return None;
    }
    (0..n).map(|i| Some((be32(body, 8 + i * 8)?, be32(body, 12 + i * 8)?))).collect()
}

/// The media time of the first edit that isn't empty.
fn first_edit(elst: &[u8]) -> Option<i64> {
    let v = *elst.first()?;
    let n = be32(elst, 4)? as usize;
    let step = if v == 1 { 20 } else { 12 };
    for i in 0..n.min(64) {
        let at = 8 + i * step;
        let t = if v == 1 { be64(elst, at + 8)? as i64 } else { i64::from(be32(elst, at + 4)? as i32) };
        if t >= 0 {
            return Some(t);
        }
    }
    None
}

/// The payload of the first box of type `ty` among `entry`'s children,
/// after `skip` bytes of the sample entry's own fields.
pub(crate) fn child(entry: &[u8], skip: usize, ty: &[u8; 4]) -> Option<Vec<u8>> {
    // Also look one level down (QuickTime keeps `esds` inside `wave`).
    for b in boxes(entry, 8 + skip, entry.len()) {
        if &b.ty == ty {
            return Some(entry[b.body.0..b.body.1].to_vec());
        }
        if &b.ty == b"wave"
            && let Some(inner) = boxes(entry, b.body.0, b.body.1).into_iter().find(|c| &c.ty == ty)
        {
            return Some(entry[inner.body.0..inner.body.1].to_vec());
        }
    }
    None
}

/// The audio sample entry's fields after its 8-byte header: (version,
/// channels, bits per sample, bytes per frame when the entry says).
pub(crate) fn sound_entry(entry: &[u8]) -> Option<(u16, u16, u16, Option<u32>)> {
    let b = entry.get(8..)?;
    let version = u16::from_be_bytes([*b.get(8)?, *b.get(9)?]);
    let channels = u16::from_be_bytes([*b.get(16)?, *b.get(17)?]);
    let bits = u16::from_be_bytes([*b.get(18)?, *b.get(19)?]);
    let bpf = match version {
        1 => be32(b, 36),
        2 => {
            let bytes = be32(b, 56)?;
            let frames = be32(b, 60)?.max(1);
            Some(bytes / frames)
        }
        _ => None,
    };
    Some((version, channels, bits, bpf))
}

/// Where a sound entry's own fields end and its child boxes start.
pub(crate) fn sound_entry_len(version: u16) -> usize {
    match version {
        1 => 28 + 16,
        2 => 28 + 36,
        _ => 28,
    }
}
