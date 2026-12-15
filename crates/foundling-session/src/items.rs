//! Listing entries as the results screen shows them.

use foundling_api::{FileKind, FoundItem, ItemId, ItemState};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability, Timestamp};

/// What kind of file a name suggests.
pub fn kind_of(name: &str) -> FileKind {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" | "jpe" | "png" | "gif" | "bmp" | "tif" | "tiff" | "webp" | "heic" | "heif" | "avif" | "cr2"
        | "cr3" | "crw" | "nef" | "nrw" | "arw" | "srf" | "sr2" | "dng" | "raf" | "orf" | "rw2" | "rwl" | "pef"
        | "srw" | "x3f" | "mrw" | "dcr" | "kdc" | "3fr" | "mos" | "erf" | "mef" | "thm" | "psd" | "psb" | "jp2"
        | "jpx" | "jpm" | "j2k" | "j2c" | "jxl" | "mng" | "jng" | "ico" | "cur" | "icns" | "dpx" | "pbm" | "pgm"
        | "ppm" | "pnm" | "emf" | "wmf" | "svg" | "dcm" | "fits" | "ani" | "cdr" => FileKind::Photo,
        "mp4" | "m4v" | "mov" | "avi" | "mkv" | "3gp" | "3g2" | "mts" | "m2ts" | "m2t" | "mpg" | "mpeg" | "vob"
        | "tod" | "wmv" | "asf" | "webm" | "flv" | "ogv" | "rm" | "rmvb" | "dv" | "swf" | "lrv" | "insv" => {
            FileKind::Video
        }
        "mp3" | "wav" | "m4a" | "aac" | "flac" | "ogg" | "oga" | "opus" | "spx" | "wma" | "aif" | "aiff" | "aifc"
        | "amr" | "mka" | "weba" | "ape" | "wv" | "mid" | "midi" | "ra" | "caf" | "au" | "snd" | "dsf" | "dff"
        | "qcp" | "flp" | "als" | "xrns" => FileKind::Audio,
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "odg" | "rtf" | "txt"
        | "md" | "csv" | "epub" | "pages" | "numbers" | "key" | "eml" | "mbox" | "msg" | "pst" | "ost" | "dbx"
        | "vsd" | "vsdx" | "pub" | "wps" | "wpd" | "one" | "onetoc2" | "djvu" | "djv" | "mobi" | "azw" | "azw3"
        | "prc" | "xps" | "vcf" | "ics" | "html" | "htm" | "mdb" | "accdb" | "kdbx" | "kdb" | "ps" | "eps" | "chm"
        | "emlx" | "fb2" | "fodt" | "fods" | "fodp" | "fodg" | "sdw" | "sdc" | "sdd" | "sda" | "xlr" | "qpw" => {
            FileKind::Document
        }
        "kra" | "ora" | "xd" | "sketch" => FileKind::Photo,
        "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "tbz2" | "xz" | "txz" | "cab" | "jar" | "apk" | "iso"
        | "dmg" | "deb" | "rpm" | "wim" | "esd" | "arj" | "lzh" | "lha" | "sit" | "zst" | "lz4" | "lzo" | "par2"
        | "lzma" | "tlz" => FileKind::Archive,
        _ => FileKind::Other,
    }
}

/// Small previews (thumbnail caches, camera `.THM` files, tiny icons) that
/// the results screen hides by default.
pub fn is_tiny(kind: FileKind, name: &str, folder: Option<&str>, size: u64) -> bool {
    let n = name.to_ascii_lowercase();
    let thumb_folder = folder.is_some_and(|f| {
        f.split('/')
            .any(|c| matches!(c.to_ascii_lowercase().as_str(), ".thumbnails" | "thumbnails" | ".thumbs" | "thumbs"))
    });
    (kind == FileKind::Photo && (size < 32 * 1024 || thumb_folder))
        || n.ends_with(".thm")
        || n == "thumbs.db"
        || n.starts_with(".thumbdata")
        || n.starts_with("._")
}

/// Whether an entry belongs in the results.
pub fn wanted(e: &Entry, include_live: bool) -> bool {
    wanted_with(e, include_live, false)
}

/// Whether an entry belongs in the results, optionally keeping `NameOnly`
/// entries whose space has already been reused.
pub fn wanted_with(e: &Entry, include_live: bool, include_overwritten: bool) -> bool {
    if e.is_dir() || (e.recoverability == Recoverability::NameOnly && !include_overwritten) {
        return false;
    }
    match e.origin {
        Origin::Deleted | Origin::Orphaned | Origin::Carved => true,
        Origin::Live => include_live,
        Origin::Synthetic => false,
    }
}

/// `2026-06-14T15:02:11`.
pub fn iso(t: &Timestamp) -> String {
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", t.year, t.month, t.day, t.hour, t.minute, t.second)
}

/// The results-screen view of `e`. `camera` comes from carved metadata.
pub fn found_item(id: ItemId, listing: &Listing, e: &Entry, camera: Option<&str>) -> FoundItem {
    let kind = kind_of(&e.name);
    let carved = e.origin == Origin::Carved;
    let earlier = Evidence::shadow_copy(&e.evidence);
    let folder = if carved {
        None
    } else {
        let p = listing.path(e.id);
        // An earlier version sits in "Earlier versions/<copy>/…"; its own
        // folder is what's below that.
        let skip = if earlier.is_some() && p.len() > 2 { 2 } else { 0 };
        Some(p[skip..p.len().saturating_sub(1)].join("/"))
    };
    let damaged = e.evidence.iter().any(|v| matches!(v, Evidence::DamagedFrom { .. } | Evidence::DecodeFailed));
    let state = match e.recoverability {
        Recoverability::Full if e.appears_complete() => {
            if carved {
                ItemState::NameLost
            } else {
                ItemState::Complete
            }
        }
        _ if !damaged && e.confidence() == foundling_core::Confidence::Unverified => ItemState::Unverified,
        _ => ItemState::MayBeDamaged,
    };
    FoundItem {
        volume_offset: None,
        id,
        kind,
        name: e.name.clone(),
        tiny: is_tiny(kind, &e.name, folder.as_deref(), e.size),
        folder,
        size: e.size,
        state,
        date: e.modified.or(e.created).as_ref().map(iso),
        camera: camera.map(str::to_string),
        reassembled: e.evidence.iter().any(|v| matches!(v, Evidence::Reassembled { .. })),
        pieces: e
            .evidence
            .iter()
            .find_map(|v| match v {
                Evidence::Reassembled { fragments } => Some(*fragments),
                _ => None,
            })
            .unwrap_or(0),
        name_guessed: e.evidence.contains(&Evidence::NameMatchedByPosition),
        repairable: kind == FileKind::Video
            && e.recoverability != Recoverability::NameOnly
            && e.size > 0
            && (damaged || matches!(e.recoverability, Recoverability::Damaged | Recoverability::Partial { .. }))
            && is_repairable_movie(&e.name),
        earlier_version: earlier.map(|t| t.as_ref().map(iso).unwrap_or_default()),
        name_only: e.recoverability == Recoverability::NameOnly,
    }
}

/// Whether an MP4/MOV movie has no index (`moov`) at its top level, or an
/// AVI none (`idx1`, or OpenDML's `indx` with entries): the camera stopped
/// before writing it, so it won't play as it is. Reads only the box and
/// chunk headers (a few bytes each; an AVI's header list, at most 1 MiB).
/// `false` when it can't be told.
pub fn lacks_index(source: &dyn foundling_block::BlockSource, e: &Entry) -> bool {
    if is_avi_name(&e.name) {
        return avi_lacks_index(source, e);
    }
    if !is_bmff_movie(&e.name) || e.size < 16 {
        return false;
    }
    let mut pos = 0u64;
    let mut seen_mdat = false;
    for _ in 0..64 {
        if pos + 8 > e.size {
            break;
        }
        let mut h = [0u8; 16];
        let n = (e.size - pos).min(16) as usize;
        if !foundling_core::read_at(source, e, pos, &mut h[..n]).is_empty() {
            return false;
        }
        let ty = &h[4..8];
        if !ty.iter().all(|c| c.is_ascii_alphanumeric() || *c == b' ') {
            break;
        }
        match ty {
            b"moov" => return false,
            b"mdat" => seen_mdat = true,
            _ => {}
        }
        let size = match u32::from_be_bytes([h[0], h[1], h[2], h[3]]) {
            0 => break,
            1 if n == 16 => u64::from_be_bytes([h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]]),
            s => u64::from(s),
        };
        if size < 8 {
            break;
        }
        pos = pos.saturating_add(size);
    }
    seen_mdat
}

/// Whether an AVI lacks its index: after its `movi` list (whose size the
/// camera may never have filled in) comes no `idx1`, and no stream header
/// holds an OpenDML super index with entries.
fn avi_lacks_index(source: &dyn foundling_block::BlockSource, e: &Entry) -> bool {
    let read = |pos: u64, n: usize| -> Option<Vec<u8>> {
        let mut b = vec![0u8; n];
        (pos.checked_add(n as u64)? <= e.size && foundling_core::read_at(source, e, pos, &mut b).is_empty())
            .then_some(b)
    };
    let le32 = |b: &[u8], o: usize| b.get(o..o + 4).map_or(0, |x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]));
    let Some(h) = read(0, 12) else { return false };
    if &h[..4] != b"RIFF" || &h[8..12] != b"AVI " {
        return false;
    }
    let mut pos = 12u64;
    for _ in 0..64 {
        let Some(c) = read(pos, 12) else { return false };
        let size = u64::from(le32(&c, 4));
        let Some(next) = pos.checked_add(8).and_then(|x| x.checked_add(size)).and_then(|x| x.checked_add(size & 1))
        else {
            return false;
        };
        match (&c[..4], &c[8..12]) {
            (b"LIST", b"hdrl") if size <= 1 << 20 => {
                let Some(off) = pos.checked_add(12) else { return false };
                let Some(body) = read(off, size.saturating_sub(4) as usize) else { return false };
                if odml_entries(&body) {
                    return false;
                }
            }
            (b"LIST", b"movi") => {
                if size < 4 || next.checked_add(8).is_none_or(|n| n > e.size) {
                    return true;
                }
                return read(next, 4).is_none_or(|t| &t[..] != b"idx1");
            }
            _ => {}
        }
        if !c[..4].iter().all(|b| b.is_ascii_alphanumeric() || *b == b' ' || *b == b'_') {
            return false;
        }
        pos = next;
    }
    false
}

/// Whether an AVI header list holds a stream with an OpenDML super index
/// (`indx`) that has entries.
fn odml_entries(hdrl: &[u8]) -> bool {
    odml_entries_at(hdrl, 0)
}

fn odml_entries_at(hdrl: &[u8], depth: usize) -> bool {
    const MAX_DEPTH: usize = 8;
    if depth >= MAX_DEPTH {
        return false;
    }
    let le32 = |b: &[u8], o: usize| b.get(o..o + 4).map_or(0, |x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]));
    let mut p = 0usize;
    while p.checked_add(8).is_some_and(|e| e <= hdrl.len()) {
        let size = le32(hdrl, p + 4) as usize;
        let Some(data_start) = p.checked_add(8) else { break };
        let body_end = data_start.saturating_add(size).min(hdrl.len());
        let body = hdrl.get(data_start..body_end).unwrap_or_default();
        if &hdrl[p..p + 4] == b"LIST"
            && let Some(rest) = body.strip_prefix(b"strl")
            && odml_entries_at(rest, depth + 1)
        {
            return true;
        }
        if &hdrl[p..p + 4] == b"indx" && le32(body, 4) > 0 {
            return true;
        }
        let Some(next) = data_start.checked_add(size).and_then(|x| x.checked_add(size & 1)) else {
            break;
        };
        if next <= p {
            break;
        }
        p = next;
    }
    false
}

fn is_avi_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, e)| e.eq_ignore_ascii_case("avi"))
}

/// Whether a file name is a movie whose lost index can be rebuilt (see
/// `foundling_engine::video`): an MP4/MOV-style movie, or an AVI (Motion
/// JPEG, as older cameras record it).
pub fn is_repairable_movie(name: &str) -> bool {
    is_bmff_movie(name) || is_avi_name(name)
}

/// Whether a file name is an MP4/MOV-style movie, whose lost index can be
/// rebuilt (see `foundling_engine::video`).
pub fn is_bmff_movie(name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "qt" | "3gp" | "3g2" | "lrv")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_by_extension() {
        assert_eq!(kind_of("IMG_0001.JPG"), FileKind::Photo);
        assert_eq!(kind_of("clip.MOV"), FileKind::Video);
        assert_eq!(kind_of("a.cr3"), FileKind::Photo);
        assert_eq!(kind_of("Report.docx"), FileKind::Document);
        assert_eq!(kind_of("song.flac"), FileKind::Audio);
        assert_eq!(kind_of("00001.MTS"), FileKind::Video);
        assert_eq!(kind_of("P1000001.RW2"), FileKind::Photo);
        assert_eq!(kind_of("memo.amr"), FileKind::Audio);
        assert_eq!(kind_of("README"), FileKind::Other);
        assert_eq!(kind_of("Poster.psd"), FileKind::Photo);
        assert_eq!(kind_of("Re: Holiday.eml"), FileKind::Document);
        assert_eq!(kind_of("Meeting.msg"), FileKind::Document);
        assert_eq!(kind_of("Voice note.weba"), FileKind::Audio);
        assert_eq!(kind_of("Logo.svg"), FileKind::Photo);
        assert_eq!(kind_of("tool.deb"), FileKind::Archive);
        assert_eq!(kind_of("Morning run.fit"), FileKind::Other);
        assert_eq!(kind_of("messages, contacts.sqlite"), FileKind::Other);
    }

    /// An AVI whose camera never wrote its index lacks one; one with
    /// `idx1`, or with an OpenDML index, doesn't.
    #[test]
    fn an_avi_without_its_index_is_told_apart() {
        use foundling_core::{EntryKind, Extent, NewEntry};
        use foundling_testkit::avi::{AviCamera, avi};
        let check = |name: &str, bytes: &[u8]| {
            let mut l = Listing::default();
            let id = l.push(NewEntry {
                parent: None,
                name: name.into(),
                kind: EntryKind::File,
                origin: Origin::Deleted,
                size: bytes.len() as u64,
                extents: vec![Extent { offset: 0, len: bytes.len() as u64 }],
                created: None,
                modified: None,
                accessed: None,
                recoverability: Recoverability::Full,
                evidence: Vec::new(),
                record_offset: None,
            });
            let src = foundling_block::MemSource::new(bytes.to_vec());
            lacks_index(&src, l.get(id).unwrap())
        };
        let a = avi(1, AviCamera::compact(), 10);
        assert!(check("MVI_0001.AVI", &a.broken));
        assert!(!check("MVI_0001.AVI", &a.file));
        let mut odml = AviCamera::compact();
        odml.odml_index = true;
        let b = avi(2, odml, 10);
        assert!(!check("MVI_0002.avi", &b.file));
        assert!(check("MVI_0002.avi", &b.broken));
        // Not an AVI by name, or not by content.
        assert!(!check("MVI_0001.mp4", &a.broken));
        assert!(!check("MVI_0001.avi", &[0u8; 100]));
        assert!(is_repairable_movie("x.AVI") && is_repairable_movie("x.mov") && !is_repairable_movie("x.mkv"));
    }

    /// A name matched to its file by position reaches the window as a guess.
    #[test]
    fn a_name_matched_by_position_is_marked() {
        use foundling_core::{EntryKind, NewEntry};
        let mut l = Listing::default();
        let dir = l.push(NewEntry::synthetic_dir(None, "Pictures"));
        let mut file = |evidence: Vec<Evidence>| {
            l.push(NewEntry {
                parent: Some(dir),
                name: "beach.jpg".into(),
                kind: EntryKind::File,
                origin: Origin::Deleted,
                size: 1_000_000,
                extents: Vec::new(),
                created: None,
                modified: None,
                accessed: None,
                recoverability: Recoverability::Full,
                evidence,
                record_offset: None,
            })
        };
        let guessed = file(vec![Evidence::MarkedDeleted, Evidence::NameMatchedByPosition]);
        let read = file(vec![Evidence::MarkedDeleted]);
        let item = |id| found_item(ItemId(0), &l, l.get(id).unwrap(), None);
        assert!(item(guessed).name_guessed);
        assert_eq!(item(guessed).state, ItemState::Complete);
        assert!(!item(read).name_guessed);
    }

    /// An earlier version from a shadow copy shows its own folder and the
    /// copy's date.
    #[test]
    fn an_earlier_version_is_marked_with_its_date() {
        use foundling_core::{EntryKind, NewEntry, Timestamp};
        let mut l = Listing::default();
        let top = l.push(NewEntry::synthetic_dir(None, "Earlier versions"));
        let copy = l.push(NewEntry::synthetic_dir(Some(top), "2026-11-03 14.02.11"));
        let docs = l.push(NewEntry::synthetic_dir(Some(copy), "Documents"));
        let taken = Timestamp {
            year: 2026,
            month: 11,
            day: 3,
            hour: 14,
            minute: 2,
            second: 11,
            millis: 0,
            utc_offset_minutes: Some(0),
        };
        let id = l.push(NewEntry {
            parent: Some(docs),
            name: "Thesis.odt".into(),
            kind: EntryKind::File,
            origin: Origin::Deleted,
            size: 300_000,
            extents: Vec::new(),
            created: None,
            modified: None,
            accessed: None,
            recoverability: Recoverability::Full,
            evidence: vec![Evidence::ShadowCopy { taken: Some(taken) }],
            record_offset: None,
        });
        let it = found_item(ItemId(0), &l, l.get(id).unwrap(), None);
        assert_eq!(it.earlier_version.as_deref(), Some("2026-11-03T14:02:11"));
        assert_eq!(it.folder.as_deref(), Some("Documents"));
        assert_eq!(it.state, ItemState::Complete);
        let plain = found_item(ItemId(1), &l, l.get(docs).unwrap(), None);
        assert_eq!(plain.earlier_version, None);
    }

    #[test]
    fn tiny_previews() {
        assert!(is_tiny(FileKind::Photo, "a.jpg", None, 10_000));
        assert!(!is_tiny(FileKind::Photo, "a.jpg", None, 3_000_000));
        assert!(is_tiny(FileKind::Photo, "MVI_0001.THM", Some("DCIM/100CANON"), 50_000));
        assert!(is_tiny(FileKind::Photo, "x.png", Some("home/.thumbnails/large"), 90_000));
        assert!(is_tiny(FileKind::Other, "Thumbs.db", Some("Pictures"), 90_000));
        assert!(!is_tiny(FileKind::Document, "tiny.pdf", None, 900));
    }

    #[test]
    fn name_only_video_is_not_repairable_and_hostile_avi_does_not_overflow() {
        use foundling_core::{EntryKind, NewEntry};
        let mut l = Listing::default();
        let id = l.push(NewEntry {
            parent: None,
            name: "VID_0001.mp4".into(),
            kind: EntryKind::File,
            origin: Origin::Deleted,
            size: 100_000,
            extents: Vec::new(),
            created: None,
            modified: None,
            accessed: None,
            recoverability: Recoverability::NameOnly,
            evidence: Vec::new(),
            record_offset: None,
        });
        assert!(!found_item(ItemId(0), &l, l.get(id).unwrap(), None).repairable);

        // Deeply nested LIST strl is stopped cleanly by the recursion cap.
        let mut buf = Vec::new();
        for _ in 0..32 {
            buf.extend_from_slice(b"LIST\x00\x00\x00\x00strl");
        }
        let n = buf.len();
        for d in (0..32).rev() {
            let chunk_size = (n - d * 12 - 8) as u32;
            buf[d * 12 + 4..d * 12 + 8].copy_from_slice(&chunk_size.to_le_bytes());
        }
        assert!(!odml_entries(&buf));

        // Huge u32::MAX chunk size does not overflow or loop forever.
        let mut huge = Vec::from(&b"LIST\xff\xff\xff\xffstrl"[..]);
        huge.extend_from_slice(b"indx\x08\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00");
        let _ = odml_entries(&huge);
    }
}
