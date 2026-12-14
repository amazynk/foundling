//! Plain-words formatting: sizes, counts, dates and durations.

use foundling_api::{DriveGroup, DriveInfo, DriveKind, FileKind, Storage};

use crate::tr::{number_marks, tr, trf, trn};

/// "64 GB", "5.3 MB", "820 GB", "18 KB". Decimal units, like drive makers use
/// (and their local names: "Go" in French).
pub fn size(bytes: u64) -> String {
    let units: [(f64, &str); 4] = [(1e12, tr("TB")), (1e9, tr("GB")), (1e6, tr("MB")), (1e3, tr("KB"))];
    let b = bytes as f64;
    for (scale, unit) in units {
        if b >= scale {
            let v = b / scale;
            return if v < 10.0 {
                let s = format!("{v:.1}");
                let s = s.strip_suffix(".0").unwrap_or(&s).replace('.', number_marks().1);
                format!("{s} {unit}")
            } else {
                format!("{} {unit}", v.round() as u64)
            };
        }
    }
    format!("{} {}", u8::from(bytes != 0), tr("KB"))
}

/// "1,204" ("1.204" in German).
pub fn thousands(n: u64) -> String {
    let sep = number_marks().0;
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3 * sep.len());
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push_str(sep);
        }
        out.push(c);
    }
    out
}

/// "about 12 min", "about 2 hours", "less than a minute".
pub fn duration(secs: u64) -> String {
    let mins = secs.div_ceil(60);
    if secs < 60 {
        tr("less than a minute").into()
    } else if mins < 90 {
        trn("about {n} min", "about {n} min", mins as usize, &[])
    } else {
        let hours = (secs as f64 / 3600.0).round() as u64;
        trn("about {n} hour", "about {n} hours", hours as usize, &[])
    }
}

/// How long a video lasts: "45 s", "3 min 12 s", "1 h 5 min".
pub fn length(ms: u64) -> String {
    let secs = ms / 1000;
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        trf("{h} h {m} min", &[("h", &h), ("m", &m)])
    } else if m > 0 {
        trf("{m} min {s} s", &[("m", &m), ("s", &s)])
    } else {
        trf("{s} s", &[("s", &s)])
    }
}

/// A calendar date parsed from the contract's ISO 8601 local time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

/// For names of files and folders: always English.
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// Month names as shown, in the language in use.
fn month_shown(month: u32) -> &'static str {
    match month {
        1 => tr("Jan"),
        2 => tr("Feb"),
        3 => tr("Mar"),
        4 => tr("Apr"),
        5 => tr("May"),
        6 => tr("Jun"),
        7 => tr("Jul"),
        8 => tr("Aug"),
        9 => tr("Sep"),
        10 => tr("Oct"),
        11 => tr("Nov"),
        _ => tr("Dec"),
    }
}

/// Short weekday names, Monday first.
fn weekday_shown(i: usize) -> &'static str {
    match i {
        0 => tr("Mon"),
        1 => tr("Tue"),
        2 => tr("Wed"),
        3 => tr("Thu"),
        4 => tr("Fri"),
        5 => tr("Sat"),
        _ => tr("Sun"),
    }
}

impl Date {
    /// Parses "2026-06-14" or "2026-06-14T15:02:11".
    pub fn parse(s: &str) -> Option<Date> {
        let d = s.get(..10)?;
        let mut parts = d.split('-');
        let year = parts.next()?.parse().ok()?;
        let month: u32 = parts.next()?.parse().ok()?;
        let day: u32 = parts.next()?.parse().ok()?;
        ((1..=12).contains(&month) && (1..=31).contains(&day)).then_some(Date { year, month, day })
    }

    /// Days since 1970-01-01 (Howard Hinnant's algorithm).
    pub fn days_since_epoch(self) -> i64 {
        let y = i64::from(self.year) - i64::from(self.month <= 2);
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let m = i64::from(self.month);
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn from_days_since_epoch(z: i64) -> Date {
        let z = z + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = (yoe + era * 400 + i64::from(month <= 2)) as i32;
        Date { year, month, day }
    }

    /// Today, in the computer's own time zone: the same date the session
    /// names the save folder with.
    pub fn today() -> Date {
        let (year, month, day) = foundling_session::today();
        Date { year: year as i32, month, day }
    }

    fn month_name(self) -> &'static str {
        MONTHS.get(self.month as usize - 1).copied().unwrap_or("")
    }

    /// "Sat 14 Jun 2026", in the language in use.
    pub fn long(self) -> String {
        let wd = (self.days_since_epoch() + 3).rem_euclid(7) as usize; // 1970-01-01 was a Thursday
        trf(
            "{weekday} {day} {month} {year}",
            &[
                ("weekday", &weekday_shown(wd)),
                ("day", &self.day),
                ("month", &month_shown(self.month)),
                ("year", &self.year),
            ],
        )
    }

    /// "11 Nov 2026", always in English: it's part of folder names.
    pub fn short(self) -> String {
        format!("{} {} {}", self.day, self.month_name(), self.year)
    }
}

/// "Sat 14 Jun 2026, 15:02" from "2026-06-14T15:02:11", or "Date unknown".
pub fn date_time(iso: Option<&str>) -> String {
    let Some(d) = iso.and_then(Date::parse) else { return tr("Date unknown").into() };
    match iso.and_then(|i| i.get(11..16)) {
        Some(t) if t.as_bytes().get(2) == Some(&b':') => trf("{date}, {time}", &[("date", &d.long()), ("time", &t)]),
        _ => d.long(),
    }
}

/// What a sentence calls the drive: "the card", "the stick" or "the
/// drive". Sentences about it are written out whole for each noun, never
/// with the word put into them, so every language can give each its own
/// article, gender and case ("die Karte", "der Stick", "das Laufwerk").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Noun {
    Card,
    Stick,
    Drive,
}

impl Noun {
    pub fn of(kind: DriveKind) -> Noun {
        match kind {
            DriveKind::SdCard => Noun::Card,
            DriveKind::UsbStick => Noun::Stick,
            _ => Noun::Drive,
        }
    }

    /// The sentence for this noun out of the three written out.
    pub fn pick<T>(self, card: T, stick: T, drive: T) -> T {
        match self {
            Noun::Card => card,
            Noun::Stick => stick,
            Noun::Drive => drive,
        }
    }
}

/// "SD card", "SSD · USB".
pub fn kind_words(kind: DriveKind) -> &'static str {
    match kind {
        DriveKind::SdCard => tr("SD card"),
        DriveKind::UsbStick => tr("USB stick"),
        DriveKind::ExternalSsd => tr("SSD · USB"),
        DriveKind::ExternalHdd => tr("hard drive · USB"),
        DriveKind::InternalSsd => tr("internal SSD"),
        DriveKind::InternalHdd => tr("internal hard drive"),
        DriveKind::Image => tr("disk image"),
        DriveKind::Unknown => tr("drive"),
    }
}

/// "64 GB SD card", the part that is safe to share (no name, no serial).
pub fn drive_short(d: &DriveInfo) -> String {
    match &d.group {
        Some(DriveGroup::Assembled { storage, .. }) if d.size > 0 => {
            trf("{size} {kind}", &[("size", &size(d.size)), ("kind", &storage_name(*storage))])
        }
        Some(DriveGroup::Assembled { storage, .. }) => storage_name(*storage).to_string(),
        _ => size_and_kind(d.size, d.kind),
    }
}

/// What to call storage Foundling puts together from several disks.
pub fn storage_name(s: Storage) -> &'static str {
    match s {
        Storage::Nas => tr("NAS storage"),
        Storage::Lvm => tr("Linux storage (LVM)"),
        Storage::Btrfs => tr("Linux storage (Btrfs)"),
        Storage::Raid => tr("RAID storage"),
        Storage::Xfs => tr("Linux storage (XFS)"),
    }
}

/// "8 TB · RAID 5, 3 of 3 disks", "RAID 5, 2 of 3 disks, one missing —
/// still readable": what storage made of several disks is made of.
pub fn storage_line(d: &DriveInfo) -> Option<String> {
    let Some(DriveGroup::Assembled { storage, level, found, of, stale }) = &d.group else { return None };
    let (found, of, stale) = (*found as usize, *of as usize, *stale as usize);
    let sz = size(d.size);
    let line = match (storage, level) {
        _ if of == 0 => trn("{n} disk found", "{n} disks found", found, &[]),
        (Storage::Btrfs, _) if found >= of => {
            trn("{size} · Btrfs on {n} disk", "{size} · Btrfs on {n} disks", found, &[("size", &sz)])
        }
        // Only put together when both its disks are here.
        (Storage::Xfs, _) => trn("{size} · XFS on {n} disk", "{size} · XFS on {n} disks", found, &[("size", &sz)]),
        (Storage::Btrfs, None) => trn(
            "{size} · Btrfs, {found} of {n} disk — partly readable",
            "{size} · Btrfs, {found} of {n} disks — partly readable",
            of,
            &[("size", &sz), ("found", &found)],
        ),
        (Storage::Nas | Storage::Raid | Storage::Btrfs, Some(level)) if found >= of => trn(
            "{size} · RAID {level}, {found} of {n} disk",
            "{size} · RAID {level}, {found} of {n} disks",
            of,
            &[("size", &sz), ("level", level), ("found", &found)],
        ),
        (Storage::Nas | Storage::Raid | Storage::Btrfs, Some(level)) => trn(
            "{size} · RAID {level}, {found} of {total} disks, one missing — still readable",
            "{size} · RAID {level}, {found} of {total} disks, {n} missing — still readable",
            of - found,
            &[("size", &sz), ("level", level), ("found", &found), ("total", &of)],
        ),
        _ if found >= of => trn("{size} · LVM on {n} disk", "{size} · LVM on {n} disks", found, &[("size", &sz)]),
        _ => trn(
            "{size} · LVM, {found} of {n} disk — partly readable",
            "{size} · LVM, {found} of {n} disks — partly readable",
            of,
            &[("size", &sz), ("found", &found)],
        ),
    };
    Some(if stale > 0 {
        trn(
            "{line} · {n} out-of-date disk left out",
            "{line} · {n} out-of-date disks left out",
            stale,
            &[("line", &line)],
        )
    } else {
        line
    })
}

/// "64 GB SD card".
pub fn size_and_kind(bytes: u64, kind: DriveKind) -> String {
    trf("{size} {kind}", &[("size", &size(bytes)), ("kind", &kind_words(kind))])
}

/// What to call a drive: its name ("SanDisk Extreme"), or, when it has
/// none, its size and kind ("64 GB SD card").
pub fn drive_name(d: &DriveInfo) -> String {
    match &d.group {
        Some(DriveGroup::Assembled { storage, .. }) if d.name.trim().is_empty() => storage_name(*storage).to_string(),
        _ => name_or(&d.name, d.size, d.kind),
    }
}

/// `name`, or its size and kind when it's empty.
pub fn name_or(name: &str, bytes: u64, kind: DriveKind) -> String {
    if name.trim().is_empty() { size_and_kind(bytes, kind) } else { name.to_string() }
}

/// What to call a place to save: "Your home folder", the volume's name,
/// or its kind.
pub fn target_name(t: &foundling_api::SaveTarget) -> String {
    if t.home {
        tr("Your home folder").into()
    } else if t.name.trim().is_empty() {
        let mut k = kind_words(t.kind).chars();
        k.next().map(|c| c.to_uppercase().collect::<String>() + k.as_str()).unwrap_or_default()
    } else {
        t.name.clone()
    }
}

/// "64 GB SD card · named “EOS_DIGITAL”".
pub fn drive_detail(d: &DriveInfo) -> String {
    let short = match &d.group {
        Some(DriveGroup::Assembled { .. }) => storage_line(d).unwrap_or_default(),
        Some(DriveGroup::Member { storage, complete }) => {
            let short = drive_short(d);
            let args: [(&str, &dyn std::fmt::Display); 1] = [("drive", &short)];
            match (storage, complete) {
                (Storage::Nas, true) => trf("{drive} · one of the disks of NAS storage", &args),
                (Storage::Nas, false) => trf("{drive} · one disk of NAS storage: connect its other disks too", &args),
                (Storage::Lvm, true) => trf("{drive} · one of the disks of Linux storage (LVM)", &args),
                (Storage::Lvm, false) => {
                    trf("{drive} · one disk of Linux storage (LVM): connect its other disks too", &args)
                }
                (Storage::Btrfs, true) => trf("{drive} · one of the disks of Linux storage (Btrfs)", &args),
                (Storage::Btrfs, false) => {
                    trf("{drive} · one disk of Linux storage (Btrfs): connect its other disks too", &args)
                }
                (Storage::Raid, true) => trf("{drive} · one of the disks of RAID storage", &args),
                (Storage::Raid, false) => trf("{drive} · one disk of RAID storage: connect its other disks too", &args),
                (Storage::Xfs, true) => trf("{drive} · one of the disks of Linux storage (XFS)", &args),
                (Storage::Xfs, false) => {
                    trf("{drive} · one disk of Linux storage (XFS): connect its other disks too", &args)
                }
            }
        }
        None => drive_short(d),
    };
    match d.labels.first() {
        Some(l) => trf("{drive} · named “{name}”", &[("drive", &short), ("name", l)]),
        None => short,
    }
}

/// A kind of file: (one, several), for headings and tabs.
pub fn kind_names(kind: FileKind) -> (&'static str, &'static str) {
    match kind {
        FileKind::Photo => (tr("Photo"), tr("Photos")),
        FileKind::Video => (tr("Video"), tr("Videos")),
        FileKind::Audio => (tr("Sound"), tr("Sounds")),
        FileKind::Document => (tr("Document"), tr("Documents")),
        FileKind::Archive => (tr("Archive"), tr("Archives")),
        FileKind::Other => (tr("Other file"), tr("Other files")),
    }
}

/// A kind of file inside a sentence: "photos".
fn kind_in_sentence(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Photo => tr("photos"),
        FileKind::Video => tr("videos"),
        FileKind::Audio => tr("sounds"),
        FileKind::Document => tr("documents"),
        FileKind::Archive => tr("archives"),
        FileKind::Other => tr("other files"),
    }
}

/// "photos and videos", "files".
pub fn matters_words(kinds: &[FileKind]) -> String {
    let words: Vec<&str> = kinds.iter().map(|k| kind_in_sentence(*k)).collect();
    match words.len() {
        0 => tr("files").into(),
        1 => words[0].to_string(),
        n => trf("{list} and {last}", &[("list", &words[..n - 1].join(tr(", "))), ("last", &words[n - 1])]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nas(size: u64, group: DriveGroup) -> DriveInfo {
        DriveInfo {
            id: foundling_api::DriveId("foundling-assembled:md-1".into()),
            name: String::new(),
            kind: DriveKind::InternalHdd,
            size,
            labels: vec!["Photos".into()],
            file_systems: vec!["ext4".into()],
            system: false,
            in_use: false,
            group: Some(group),
        }
    }

    #[test]
    fn storage_made_of_several_disks_says_what_it_is() {
        let g = |level, found, of, stale| DriveGroup::Assembled { storage: Storage::Nas, level, found, of, stale };
        let d = nas(8_000_000_000_000, g(Some(5), 3, 3, 0));
        assert_eq!(drive_name(&d), "NAS storage");
        assert_eq!(drive_detail(&d), "8 TB · RAID 5, 3 of 3 disks · named “Photos”");
        assert_eq!(drive_short(&d), "8 TB NAS storage");
        let d = nas(8_000_000_000_000, g(Some(5), 2, 3, 0));
        assert_eq!(storage_line(&d).unwrap(), "8 TB · RAID 5, 2 of 3 disks, one missing — still readable");
        let d = nas(8_000_000_000_000, g(Some(6), 2, 4, 1));
        assert_eq!(
            storage_line(&d).unwrap(),
            "8 TB · RAID 6, 2 of 4 disks, 2 missing — still readable · 1 out-of-date disk left out"
        );
        let d = nas(2_000_000_000_000, g(Some(1), 1, 1, 0));
        assert_eq!(storage_line(&d).unwrap(), "2 TB · RAID 1, 1 of 1 disk");
        // Known only from what the system saw, before Foundling may read the disks.
        let d = nas(0, g(None, 2, 0, 0));
        assert_eq!(storage_line(&d).unwrap(), "2 disks found");
        assert_eq!(drive_short(&d), "NAS storage");
        let lvm = DriveGroup::Assembled { storage: Storage::Lvm, level: None, found: 1, of: 1, stale: 0 };
        assert_eq!(drive_name(&nas(500_000_000_000, lvm.clone())), "Linux storage (LVM)");
        assert_eq!(storage_line(&nas(500_000_000_000, lvm)).unwrap(), "500 GB · LVM on 1 disk");
        let mut member = nas(4_000_000_000_000, DriveGroup::Member { storage: Storage::Nas, complete: false });
        member.labels.clear();
        assert_eq!(
            drive_detail(&member),
            "4 TB internal hard drive · one disk of NAS storage: connect its other disks too"
        );
        let b = |level, found, of| DriveGroup::Assembled { storage: Storage::Btrfs, level, found, of, stale: 0 };
        let d = nas(3_000_000_000_000, b(Some(5), 3, 3));
        assert_eq!(drive_name(&d), "Linux storage (Btrfs)");
        assert_eq!(storage_line(&d).unwrap(), "3 TB · Btrfs on 3 disks");
        let d = nas(3_000_000_000_000, b(Some(5), 2, 3));
        assert_eq!(storage_line(&d).unwrap(), "3 TB · RAID 5, 2 of 3 disks, one missing — still readable");
        let d = nas(3_000_000_000_000, b(None, 2, 3));
        assert_eq!(storage_line(&d).unwrap(), "3 TB · Btrfs, 2 of 3 disks — partly readable");
        let r = DriveGroup::Assembled { storage: Storage::Raid, level: Some(1), found: 1, of: 2, stale: 0 };
        assert_eq!(drive_name(&nas(1_000_000_000_000, r.clone())), "RAID storage");
        assert_eq!(
            storage_line(&nas(1_000_000_000_000, r)).unwrap(),
            "1 TB · RAID 1, 1 of 2 disks, one missing — still readable"
        );
        let mut member = nas(1_000_000_000_000, DriveGroup::Member { storage: Storage::Raid, complete: true });
        member.labels.clear();
        assert_eq!(drive_detail(&member), "1 TB internal hard drive · one of the disks of RAID storage");
        let x = DriveGroup::Assembled { storage: Storage::Xfs, level: None, found: 2, of: 2, stale: 0 };
        assert_eq!(drive_name(&nas(2_000_000_000_000, x.clone())), "Linux storage (XFS)");
        assert_eq!(storage_line(&nas(2_000_000_000_000, x)).unwrap(), "2 TB · XFS on 2 disks");
        let mut member = nas(1_000_000_000_000, DriveGroup::Member { storage: Storage::Xfs, complete: false });
        member.labels.clear();
        assert_eq!(
            drive_detail(&member),
            "1 TB internal hard drive · one disk of Linux storage (XFS): connect its other disks too"
        );
    }

    #[test]
    fn sizes_read_like_a_person_would_say_them() {
        assert_eq!(size(64_000_000_000), "64 GB");
        assert_eq!(size(5_300_000), "5.3 MB");
        assert_eq!(size(5_000_000), "5 MB");
        assert_eq!(size(820_000_000_000), "820 GB");
        assert_eq!(size(1_000_000_000_000), "1 TB");
        assert_eq!(size(18_000), "18 KB");
        assert_eq!(size(12), "1 KB");
        assert_eq!(size(0), "0 KB");
    }

    #[test]
    fn counts_and_plurals() {
        assert_eq!(trn("{n} file", "{n} files", 1, &[]), "1 file");
        assert_eq!(trn("{n} file", "{n} files", 1204, &[]), "1,204 files");
        assert_eq!(thousands(1_000_000), "1,000,000");
        assert_eq!(thousands(999), "999");
    }

    #[test]
    fn lengths() {
        assert_eq!(length(45_400), "45 s");
        assert_eq!(length(192_000), "3 min 12 s");
        assert_eq!(length(3_900_000), "1 h 5 min");
    }

    #[test]
    fn durations() {
        assert_eq!(duration(30), "less than a minute");
        assert_eq!(duration(26 * 60), "about 26 min");
        assert_eq!(duration(7 * 3600), "about 7 hours");
        assert_eq!(duration(5390), "about 1 hour");
    }

    #[test]
    fn dates() {
        let d = Date::parse("2026-06-14T15:02:11").unwrap_or(Date { year: 0, month: 1, day: 1 });
        assert_eq!(d.long(), "Sun 14 Jun 2026");
        assert_eq!(Date::from_days_since_epoch(d.days_since_epoch()), d);
        assert_eq!(Date::from_days_since_epoch(0).short(), "1 Jan 1970");
        assert_eq!(date_time(Some("2026-11-11T09:05:00")), "Wed 11 Nov 2026, 09:05");
        assert_eq!(date_time(None), "Date unknown");
        assert_eq!(date_time(Some("garbage")), "Date unknown");
    }

    #[test]
    fn matters_list() {
        assert_eq!(matters_words(&[]), "files");
        assert_eq!(matters_words(&[FileKind::Photo]), "photos");
        assert_eq!(
            matters_words(&[FileKind::Photo, FileKind::Video, FileKind::Document]),
            "photos, videos and documents"
        );
    }
}
