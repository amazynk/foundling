//! AFF4 Standard disk images (`.aff4`): a ZIP (or ZIP64) holding an RDF
//! description (`information.turtle`), a map of the disk, and image streams
//! in chunked "bevies" (stored, zlib/DEFLATE, Snappy or LZ4).
//!
//! Adapted from binal (`src/formats/forensics/aff4_content.rs`), Copyright
//! (c) 2026 the binal authors, used under the MIT licence (see
//! `docs/THIRD-PARTY.md`). As in binal, one container holding one linear
//! `Image → Map → ImageStream` is read; map gaps read from the map's gap
//! stream (zeros by default). Images striped over several containers and
//! encrypted streams are refused.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use foundling_block::{BlockSource, FileSource, ReadError};

use crate::cache::Cache;
use crate::disk::{Disk, Files, Map, Piece, damaged};
use crate::util::{human, inflate, le16, le32, le64};
use crate::{Ctx, Error, Format, Layer, display_name};

/// binal's limits.
const MAX_MEMBERS: u64 = 1 << 20;
const MAX_CENTRAL_DIRECTORY: u64 = 256 << 20;
const MAX_TURTLE: u64 = 16 << 20;
const MAX_INFLATED_MEMBER: u64 = 64 << 20;
const MAX_CHUNK: u64 = 64 << 20;
const MAX_MAP_ENTRIES: u64 = 16 << 20;

/// A ZIP member: where its bytes are.
#[derive(Debug, Clone, Copy)]
struct Member {
    pos: u64,
    size: u64,
    method: u16,
    unpacked: u64,
}

/// Whether the file is a ZIP that holds an AFF4 description.
pub(crate) fn is_aff4(f: &FileSource) -> bool {
    let mut m = [0u8; 4];
    if f.read_at(0, &mut m).is_err() || m != *b"PK\x03\x04" {
        return false;
    }
    zip_members(f).is_ok_and(|z| z.contains_key("information.turtle"))
}

fn zip_members(f: &FileSource) -> Result<HashMap<String, Member>, String> {
    let len = f.len();
    let tail_len = len.min(65_557);
    let mut tail = vec![0u8; tail_len as usize];
    f.read_at(len - tail_len, &mut tail).map_err(|e| e.to_string())?;
    let e =
        (0..tail.len().saturating_sub(21)).rev().find(|&i| le32(&tail, i) == 0x0605_4b50).ok_or("no ZIP directory")?;
    let mut count = u64::from(le16(&tail, e + 10));
    let mut cd_size = u64::from(le32(&tail, e + 12));
    let mut cd_off = u64::from(le32(&tail, e + 16));
    if (count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_off == 0xFFFF_FFFF)
        && e >= 20
        && le32(&tail, e - 20) == 0x0706_4b50
    {
        let at = le64(&tail, e - 12);
        let mut z = [0u8; 56];
        f.read_at(at, &mut z).map_err(|e| e.to_string())?;
        if le32(&z, 0) != 0x0606_4b50 {
            return Err("damaged ZIP64 directory".into());
        }
        count = le64(&z, 32);
        cd_size = le64(&z, 40);
        cd_off = le64(&z, 48);
    }
    if count > MAX_MEMBERS || cd_size > MAX_CENTRAL_DIRECTORY {
        return Err("ZIP directory too large".into());
    }
    let mut cd = vec![0u8; cd_size as usize];
    f.read_at(cd_off, &mut cd).map_err(|e| e.to_string())?;
    let mut out = HashMap::new();
    let mut p = 0usize;
    for _ in 0..count {
        if le32(&cd, p) != 0x0201_4b50 {
            return Err("damaged ZIP directory entry".into());
        }
        let method = le16(&cd, p + 10);
        let mut size = u64::from(le32(&cd, p + 20));
        let mut unpacked = u64::from(le32(&cd, p + 24));
        let (nl, xl, cl) = (le16(&cd, p + 28) as usize, le16(&cd, p + 30) as usize, le16(&cd, p + 32) as usize);
        let mut local = u64::from(le32(&cd, p + 42));
        let name = String::from_utf8_lossy(cd.get(p + 46..p + 46 + nl).ok_or("ZIP name cut short")?).into_owned();
        // ZIP64 extra field: the 64-bit values, for the fields that are all ones.
        let extra = cd.get(p + 46 + nl..p + 46 + nl + xl).unwrap_or(&[]);
        let mut x = 0usize;
        while x + 4 <= extra.len() {
            let (id, l) = (le16(extra, x), le16(extra, x + 2) as usize);
            if id == 1 {
                let mut q = x + 4;
                for v in [&mut unpacked, &mut size, &mut local] {
                    if *v == 0xFFFF_FFFF {
                        *v = le64(extra, q);
                        q += 8;
                    }
                }
            }
            x += 4 + l;
        }
        let mut lh = [0u8; 30];
        f.read_at(local, &mut lh).map_err(|e| e.to_string())?;
        let pos = local + 30 + u64::from(le16(&lh, 26)) + u64::from(le16(&lh, 28));
        out.insert(name, Member { pos, size, method, unpacked });
        p += 46 + nl + xl + cl;
    }
    Ok(out)
}

// ------------------------------------------------------------ turtle

/// Subject → (predicate local name → objects).
type Graph = HashMap<String, HashMap<String, Vec<String>>>;

fn local(term: &str, prefixes: &HashMap<String, String>) -> String {
    if let Some(t) = term.strip_prefix('<').and_then(|t| t.strip_suffix('>')) {
        t.to_string()
    } else if let Some((p, rest)) = term.split_once(':').filter(|(p, _)| prefixes.contains_key(*p)) {
        format!("{}{rest}", prefixes[p])
    } else {
        term.to_string()
    }
}

fn short(uri: &str) -> &str {
    uri.rsplit(['#', '/']).find(|s| !s.is_empty()).unwrap_or(uri)
}

fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = text.chars().peekable();
    while let Some(&c) = it.peek() {
        if c.is_whitespace() {
            it.next();
        } else if c == '#' {
            while it.next().is_some_and(|c| c != '\n') {}
        } else if c == '<' {
            let mut t = String::new();
            for c in it.by_ref() {
                t.push(c);
                if c == '>' {
                    break;
                }
            }
            out.push(t);
        } else if c == '"' {
            it.next();
            let mut t = String::new();
            while let Some(c) = it.next() {
                if c == '\\' {
                    if let Some(n) = it.next() {
                        t.push(n);
                    }
                } else if c == '"' {
                    break;
                } else {
                    t.push(c);
                }
            }
            // Drop a datatype or language tag.
            if it.peek() == Some(&'^') || it.peek() == Some(&'@') {
                while it.peek().is_some_and(|c| !c.is_whitespace() && !matches!(c, ';' | ',')) {
                    it.next();
                }
            }
            out.push(format!("\"{t}"));
        } else if matches!(c, ';' | ',') {
            out.push(c.to_string());
            it.next();
        } else {
            let mut t = String::new();
            while let Some(&c) = it.peek() {
                if c.is_whitespace() || matches!(c, ';' | ',') {
                    break;
                }
                t.push(c);
                it.next();
            }
            // A statement's final dot sticks to the last word.
            if t.len() > 1 && t.ends_with('.') && !t.ends_with("..") {
                t.pop();
                out.push(t);
                out.push(".".into());
            } else {
                out.push(t);
            }
        }
    }
    out
}

fn parse_turtle(text: &str) -> Graph {
    let mut prefixes = HashMap::new();
    let mut g: Graph = HashMap::new();
    let toks = tokens(text);
    let mut i = 0;
    while i < toks.len() {
        if toks[i] == "@prefix" && i + 2 < toks.len() {
            let p = toks[i + 1].trim_end_matches(':').to_string();
            prefixes.insert(p, toks[i + 2].trim_matches(['<', '>']).to_string());
            i += 4;
            continue;
        }
        let subject = local(&toks[i], &prefixes);
        i += 1;
        while i < toks.len() && toks[i] != "." {
            let pred = if toks[i] == "a" { "type".to_string() } else { short(&local(&toks[i], &prefixes)).to_string() };
            i += 1;
            while i < toks.len() && !matches!(toks[i].as_str(), ";" | ".") {
                if toks[i] != "," {
                    let o = toks[i].strip_prefix('"').map_or_else(|| local(&toks[i], &prefixes), str::to_string);
                    g.entry(subject.clone()).or_default().entry(pred.clone()).or_default().push(o);
                }
                i += 1;
            }
            if i < toks.len() && toks[i] == ";" {
                i += 1;
            }
        }
        i += 1;
    }
    g
}

// ------------------------------------------------------------ opening

fn zip_name(urn: &str) -> String {
    urn.replace(':', "%3A").replace('/', "%2F")
}

pub(crate) fn open(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let bad = |m: &str| Error::Damaged(format!("{name} is an AFF4 image, but {m}."));
    let members = zip_members(&file).map_err(|m| bad(&m))?;
    let files = Arc::new(Files::one(path.to_path_buf(), file));
    let member = |n: &str| -> Result<Vec<u8>, Error> {
        let m = members.get(n).ok_or_else(|| bad(&format!("{n} is missing")))?;
        read_member(&files, m, 0).map_err(|e| bad(&format!("{n} can't be read ({e})")))
    };
    let t = members.get("information.turtle").ok_or_else(|| bad("its description is missing"))?;
    if t.unpacked > MAX_TURTLE {
        return Err(bad("its description is too long"));
    }
    let g = parse_turtle(&String::from_utf8_lossy(&member("information.turtle")?));
    let types = |s: &str| {
        g.get(s)
            .and_then(|p| p.get("type"))
            .map(|v| v.iter().map(|t| short(t).to_string()).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let get = |s: &str, p: &str| g.get(s).and_then(|x| x.get(p)).and_then(|v| v.first()).cloned();
    if g.keys().any(|s| types(s).iter().any(|t| t.contains("Encrypted"))) {
        return Err(Error::Unsupported(format!("{name} holds an encrypted AFF4 stream, which Foundling can't open.")));
    }
    // Image → its data stream (a map, or a stream directly).
    let image = g.keys().find(|s| types(s).iter().any(|t| t == "Image" || t == "DiskImage")).cloned();
    let top = image
        .as_deref()
        .and_then(|i| get(i, "dataStream"))
        .or_else(|| g.keys().find(|s| types(s).contains(&"Map".to_string())).cloned());
    let top = top.ok_or_else(|| {
        Error::Unsupported(format!(
            "{name} is an AFF4 container without a disk image in it (it may hold copied files)."
        ))
    })?;
    let mut streams = HashMap::new();
    for s in g.keys().filter(|s| types(s).iter().any(|t| t == "ImageStream")) {
        let chunk: u64 = get(s, "chunkSize").and_then(|v| v.parse().ok()).unwrap_or(32 * 1024);
        let size: u64 =
            get(s, "size").and_then(|v| v.parse().ok()).ok_or_else(|| bad("an image stream has no size"))?;
        if chunk == 0 || chunk > MAX_CHUNK {
            return Err(bad("an image stream's chunk size makes no sense"));
        }
        let per_segment: u64 = get(s, "chunksInSegment").and_then(|v| v.parse().ok()).unwrap_or(u64::MAX);
        let method = get(s, "compressionMethod").unwrap_or_default().to_ascii_lowercase();
        streams.insert(s.clone(), Stream { urn: s.clone(), chunk, size, per_segment: per_segment.max(1), method });
    }
    let (entries, size, gap) = if types(&top).iter().any(|t| t == "Map") {
        let raw_map = member(&format!("{}/map", zip_name(&top)))?;
        let idx = String::from_utf8_lossy(&member(&format!("{}/idx", zip_name(&top)))?).into_owned();
        let targets: Vec<Target> = idx.lines().map(|l| target(l.trim(), &streams)).collect();
        if raw_map.len() as u64 / 28 > MAX_MAP_ENTRIES {
            return Err(Error::Unsupported(format!("{name}'s map is larger than Foundling reads.")));
        }
        let mut entries: Vec<Entry> = raw_map
            .as_chunks::<28>()
            .0
            .iter()
            .map(|e| Entry { at: le64(e, 0), len: le64(e, 8), target_at: le64(e, 16), target: le32(e, 24) as usize })
            .filter(|e| e.len > 0)
            .collect();
        entries.sort_by_key(|e| e.at);
        for w in entries.windows(2) {
            if w[0].at + w[0].len > w[1].at {
                return Err(bad("its map has overlapping ranges"));
            }
        }
        for e in &entries {
            match targets.get(e.target) {
                None => return Err(bad("its map points at a stream it doesn't list")),
                Some(Target::Missing(u)) => {
                    return Err(Error::Unsupported(format!(
                        "{name} is part of an AFF4 image split over several files ({u} isn't in it), which Foundling can't \
                         read yet."
                    )));
                }
                _ => {}
            }
        }
        let end = entries.last().map_or(0, |e| e.at + e.len);
        let size = get(&top, "size").and_then(|v| v.parse().ok()).unwrap_or(end);
        let gap = get(&top, "mapGapDefaultStream").map_or(Target::Zero, |u| target(&format!("<{u}>"), &streams));
        (entries.into_iter().map(|e| (e, targets[e.target].clone())).collect::<Vec<_>>(), size, gap)
    } else {
        let s = streams.get(&top).ok_or_else(|| bad("its image has no data"))?;
        (vec![(Entry { at: 0, len: s.size, target_at: 0, target: 0 }, Target::Stream(s.clone()))], s.size, Target::Zero)
    };
    let methods: Vec<&str> = streams.values().map(|s| short(&s.method)).collect();
    log::info!("{name}: AFF4, {} in {} map ranges, streams {:?}", human(size), entries.len(), methods);
    ctx.chain.push(format!("{name}: AFF4, {}", human(size)));
    let map = Aff4Map { files: files.clone(), members, size, entries, gap, cache: Cache::new(32 << 20) };
    let disk =
        Disk { name: path.display().to_string(), len: size, sector: 512, files, map: Box::new(map), parent: None };
    Ok(Layer { source: Arc::new(disk), format: Format::Aff4, variant: "AFF4".into() })
}

fn target(t: &str, streams: &HashMap<String, Stream>) -> Target {
    let u = t.trim_matches(['<', '>']);
    let s = short(u);
    if let Some(st) = streams.get(u) {
        return Target::Stream(st.clone());
    }
    if s == "Zero" {
        Target::Zero
    } else if s == "UnknownData" {
        Target::Pattern(b"UNKNOWN")
    } else if s == "UnreadableData" {
        Target::Unreadable
    } else if let Some(hex) = s.strip_prefix("SymbolicStream") {
        Target::Byte(u8::from_str_radix(hex, 16).unwrap_or(0))
    } else {
        Target::Missing(u.to_string())
    }
}

fn read_member(files: &Files, m: &Member, guest: u64) -> Result<Vec<u8>, ReadError> {
    let raw = files.read_vec(0, m.pos, m.size as usize, guest)?;
    match m.method {
        0 => Ok(raw),
        8 if m.unpacked <= MAX_INFLATED_MEMBER => {
            inflate(&raw, false, m.unpacked as usize).map_err(|e| damaged(guest, e))
        }
        _ => Err(damaged(guest, "a ZIP member uses a compression Foundling doesn't know")),
    }
}

#[derive(Debug, Clone)]
struct Stream {
    urn: String,
    chunk: u64,
    size: u64,
    per_segment: u64,
    method: String,
}

#[derive(Debug, Clone)]
enum Target {
    Stream(Stream),
    Zero,
    Byte(u8),
    Pattern(&'static [u8]),
    Unreadable,
    Missing(String),
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    at: u64,
    len: u64,
    target_at: u64,
    target: usize,
}

#[derive(Debug)]
struct Aff4Map {
    files: Arc<Files>,
    members: HashMap<String, Member>,
    size: u64,
    entries: Vec<(Entry, Target)>,
    gap: Target,
    cache: Cache,
}

impl Aff4Map {
    fn fill(&self, t: &Target, offset: u64, stream_at: u64, len: u64) -> Result<Piece, ReadError> {
        match t {
            Target::Zero => Ok(Piece::Zero(len)),
            Target::Byte(b) => Ok(Piece::Bytes { data: vec![*b; len as usize].into(), start: 0, len }),
            Target::Pattern(p) => {
                let v: Vec<u8> =
                    (offset..offset + len).map(|o| p[((o % (1 << 20)) % p.len() as u64) as usize]).collect();
                Ok(Piece::Bytes { data: v.into(), start: 0, len })
            }
            Target::Unreadable => Err(damaged(offset, "this part couldn't be read when the AFF4 image was made")),
            Target::Missing(u) => Err(damaged(offset, format!("this part is in another AFF4 file ({u})"))),
            Target::Stream(s) => {
                if stream_at >= s.size {
                    return Ok(Piece::Zero(len));
                }
                let c = stream_at / s.chunk;
                let within = stream_at % s.chunk;
                let n = len.min(s.chunk - within).min(s.size - stream_at);
                let key = c ^ (hash(&s.urn) << 40);
                let data = self.cache.get_or(key, || self.chunk(s, c, offset))?;
                if (data.len() as u64) < within + n {
                    return Err(damaged(offset, "an AFF4 chunk is shorter than it should be"));
                }
                Ok(Piece::Bytes { data, start: within as usize, len: n })
            }
        }
    }

    fn chunk(&self, s: &Stream, c: u64, guest: u64) -> Result<Vec<u8>, ReadError> {
        let seg = if s.per_segment == u64::MAX { 0 } else { c / s.per_segment };
        let in_seg = if s.per_segment == u64::MAX { c } else { c % s.per_segment };
        let bevy = format!("{}/{seg:08}", zip_name(&s.urn));
        let (Some(bm), Some(im)) = (self.members.get(&bevy), self.members.get(&format!("{bevy}.index"))) else {
            return Err(damaged(guest, format!("AFF4 segment {seg} is missing")));
        };
        let index = self.cache.get_or(hash(&bevy) | 1 << 63, || read_member(&self.files, im, guest))?;
        let e = (in_seg * 12) as usize;
        if index.len() < e + 12 {
            return Err(damaged(guest, "an AFF4 chunk isn't in its index"));
        }
        let (off, len) = (le64(&index, e), u64::from(le32(&index, e + 8)));
        let expected = s.chunk.min(s.size - c * s.chunk) as usize;
        if len > MAX_CHUNK || off + len > bm.size {
            return Err(damaged(guest, "an AFF4 chunk lies outside its segment"));
        }
        let raw = if bm.method == 0 {
            self.files.read_vec(0, bm.pos + off, len as usize, guest)?
        } else {
            let all = self.cache.get_or(hash(&bevy) | 1 << 62, || read_member(&self.files, bm, guest))?;
            all.get(off as usize..(off + len) as usize)
                .ok_or_else(|| damaged(guest, "an AFF4 chunk is cut short"))?
                .to_vec()
        };
        let full = s.chunk as usize;
        if (raw.len() == expected || raw.len() == full) && !s.method.contains("snappy") {
            let mut raw = raw;
            raw.truncate(expected);
            return Ok(raw);
        }
        let m = &s.method;
        let out = if m.contains("snappy") {
            unsnappy(&raw, full)
                .or_else(|e| if raw.len() == expected || raw.len() == full { Ok(raw.clone()) } else { Err(e) })
        } else if m.contains("lz4") {
            // pyaff4 puts the length in front of the block.
            let n = le32(&raw, 0) as usize;
            let body = if raw.len() > 4 && (n == expected || n == full) { &raw[4..] } else { &raw[..] };
            unlz4(body, full)
        } else if m.contains("1950") || m.contains("1951") || m.contains("deflate") || m.contains("zlib") {
            inflate(&raw, true, full).or_else(|_| inflate(&raw, false, full))
        } else if m.contains("stored") || m.contains("null") || m.is_empty() {
            Ok(raw)
        } else {
            Err(format!("it uses a compression Foundling doesn't know ({m})"))
        };
        // The last chunk may be written whole; only its start is the stream's.
        match out {
            Ok(mut v) if v.len() >= expected => {
                v.truncate(expected);
                Ok(v)
            }
            Ok(v) => Err(damaged(guest, format!("an AFF4 chunk holds {} bytes, not {expected}", v.len()))),
            Err(e) => Err(damaged(guest, format!("an AFF4 chunk is damaged: {e}"))),
        }
    }
}

fn hash(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)) & ((1 << 23) - 1)
}

impl Map for Aff4Map {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let i = self.entries.partition_point(|(e, _)| e.at + e.len <= offset);
        match self.entries.get(i) {
            Some((e, t)) if e.at <= offset => {
                let left = want.min(e.at + e.len - offset);
                self.fill(t, offset, e.target_at + (offset - e.at), left)
            }
            next => {
                let end = next.map_or(self.size, |(e, _)| e.at);
                let left = want.min(end - offset).min(self.size - offset);
                // The gap stream is read at the image offset.
                self.fill(&self.gap, offset, offset, left)
            }
        }
    }
}

/// Snappy (raw, not framed) into exactly `expected` bytes.
pub(crate) fn unsnappy(input: &[u8], expected: usize) -> Result<Vec<u8>, String> {
    let mut i = 0usize;
    let mut n = 0u64;
    for shift in (0..35).step_by(7) {
        let b = *input.get(i).ok_or("cut short")?;
        i += 1;
        n |= u64::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            break;
        }
    }
    if n as usize > expected {
        return Err(format!("it says it holds {n} bytes, more than {expected}"));
    }
    let expected = n as usize;
    let mut out: Vec<u8> = Vec::with_capacity(expected);
    while i < input.len() {
        let tag = input[i];
        i += 1;
        let (len, off) = match tag & 3 {
            0 => {
                let mut len = usize::from(tag >> 2) + 1;
                if len > 60 {
                    let k = len - 60;
                    let b = input.get(i..i + k).ok_or("cut short")?;
                    len = b.iter().rev().fold(0usize, |a, &x| (a << 8) | usize::from(x)) + 1;
                    i += k;
                }
                let lit = input.get(i..i + len).ok_or("cut short")?;
                if out.len() + len > expected {
                    return Err("too long".into());
                }
                out.extend_from_slice(lit);
                i += len;
                continue;
            }
            1 => {
                let b = *input.get(i).ok_or("cut short")?;
                i += 1;
                (usize::from((tag >> 2) & 7) + 4, (usize::from(tag >> 5) << 8) | usize::from(b))
            }
            2 => {
                let b = input.get(i..i + 2).ok_or("cut short")?;
                i += 2;
                (usize::from(tag >> 2) + 1, usize::from(le16(b, 0)))
            }
            _ => {
                let b = input.get(i..i + 4).ok_or("cut short")?;
                i += 4;
                (usize::from(tag >> 2) + 1, le32(b, 0) as usize)
            }
        };
        if off == 0 || off > out.len() || out.len() + len > expected {
            return Err("a copy points outside the data".into());
        }
        for _ in 0..len {
            out.push(out[out.len() - off]);
        }
    }
    if out.len() != expected {
        return Err("too short".into());
    }
    Ok(out)
}

/// LZ4 (a block, or a frame) into at most `expected` bytes.
pub(crate) fn unlz4(input: &[u8], expected: usize) -> Result<Vec<u8>, String> {
    if input.len() >= 7 && le32(input, 0) == 0x184D_2204 {
        let flg = input[4];
        let mut i = 7 + if flg & 8 != 0 { 8 } else { 0 } + if flg & 1 != 0 { 4 } else { 0 };
        let mut out = Vec::with_capacity(expected);
        loop {
            let n = le32(input, i) as usize;
            i += 4;
            if n == 0 {
                return Ok(out);
            }
            let (len, plain) = (n & 0x7FFF_FFFF, n & 0x8000_0000 != 0);
            let b = input.get(i..i + len).ok_or("cut short")?;
            if plain {
                out.extend_from_slice(b);
            } else {
                out.extend(unlz4_block(b, expected - out.len().min(expected))?);
            }
            i += len + if flg & 0x10 != 0 { 4 } else { 0 };
            if out.len() > expected {
                return Err("too long".into());
            }
        }
    }
    unlz4_block(input, expected)
}

fn unlz4_block(input: &[u8], max: usize) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::with_capacity(max);
    let mut i = 0usize;
    let more = |i: &mut usize, mut n: usize| -> Result<usize, String> {
        loop {
            let b = *input.get(*i).ok_or("cut short")?;
            *i += 1;
            n += usize::from(b);
            if b != 255 {
                return Ok(n);
            }
        }
    };
    while i < input.len() {
        let token = input[i];
        i += 1;
        let mut lit = usize::from(token >> 4);
        if lit == 15 {
            lit = more(&mut i, lit)?;
        }
        let l = input.get(i..i + lit).ok_or("cut short")?;
        if out.len() + lit > max {
            return Err("too long".into());
        }
        out.extend_from_slice(l);
        i += lit;
        if i >= input.len() {
            break;
        }
        let off = usize::from(le16(input, i));
        i += 2;
        let mut len = usize::from(token & 15);
        if len == 15 {
            len = more(&mut i, len)?;
        }
        len += 4;
        if off == 0 || off > out.len() || out.len() + len > max {
            return Err("a match points outside the data".into());
        }
        for _ in 0..len {
            out.push(out[out.len() - off]);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snappy_and_lz4() {
        // Snappy: length 7, literal "abc", copy len 4 off 3 … (1-byte offset form needs len ≥ 4).
        let s = [7u8, 0x08, b'a', b'b', b'c', 0x01, 3];
        assert_eq!(unsnappy(&s, 7).unwrap_or_default(), b"abcabca");
        // LZ4: literal "abcd" then a match of 4 at offset 4, then "e".
        let b = [0x40, b'a', b'b', b'c', b'd', 4, 0, 0x10, b'e'];
        assert_eq!(unlz4(&b, 9).unwrap_or_default(), b"abcdabcde");
        assert!(unlz4(&[0x00, 9, 0], 9).is_err());
    }

    #[test]
    fn turtle() {
        let g = parse_turtle(
            "@prefix aff4: <http://aff4.org/Schema#> .\n<aff4://x> a aff4:ImageStream ;\n  aff4:size \"12\"^^xsd:long ;\n  aff4:compressionMethod <https://code.google.com/p/lz4/> .\n",
        );
        assert_eq!(g["aff4://x"]["size"], vec!["12".to_string()]);
        assert_eq!(short(&g["aff4://x"]["type"][0]), "ImageStream");
    }
}
