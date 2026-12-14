//! Filtering rules shared across `scan` and `recover` (extensions, path
//! globs, byte size bounds, date bounds, and intact-only filtering).

use anyhow::{Result, bail};
#[cfg(test)]
use foundling_core::Recoverability;
use foundling_core::{Entry, Timestamp};
use jiff::civil::{Date, DateTime};
use jiff::tz::Offset;

/// Filtering options for `scan` and `recover`.
#[derive(clap::Args, Debug, Default, Clone)]
pub struct FilterArgs {
    /// Only include these extensions, e.g. `jpg,cr3,mp4` or `mp3,flac,eml`.
    #[arg(long, value_delimiter = ',', value_name = "EXT,...")]
    pub only: Vec<String>,
    /// Exclude these extensions, e.g. `tmp,lnk,ini`.
    #[arg(long, value_delimiter = ',', value_name = "EXT,...")]
    pub exclude: Vec<String>,
    /// Only include entries whose path (or filename if the pattern has no `/`)
    /// matches this glob (`*`, `?`), case-insensitively. Repeatable.
    #[arg(long = "match", value_name = "GLOB")]
    pub match_globs: Vec<String>,
    /// Exclude entries whose path (or filename if the pattern has no `/`)
    /// matches this glob (`*`, `?`), case-insensitively. Repeatable.
    #[arg(long = "exclude-path", value_name = "GLOB")]
    pub exclude_globs: Vec<String>,
    /// Only include files at least this large (e.g. `10K`, `5MiB`, `2G`).
    #[arg(long, value_name = "SIZE")]
    pub min_size: Option<String>,
    /// Only include files at most this large (e.g. `500MB`, `4GiB`).
    #[arg(long, value_name = "SIZE")]
    pub max_size: Option<String>,
    /// Only include files modified or created on/after `YYYY-MM-DD` or `YYYY-MM-DDTHH:MM:SS`.
    #[arg(long, value_name = "DATE")]
    pub since: Option<String>,
    /// Only include files modified or created on/before `YYYY-MM-DD` or `YYYY-MM-DDTHH:MM:SS`.
    #[arg(long, value_name = "DATE")]
    pub until: Option<String>,
    /// Only include files supported by their records or verified content.
    #[arg(long)]
    pub only_intact: bool,
}

type DateKey = i64;

/// Validated, pre-normalized filter predicate.
#[derive(Debug, Clone, Default)]
pub struct CompiledFilter {
    only_exts: Vec<String>,
    exclude_exts: Vec<String>,
    match_globs: Vec<String>,
    exclude_globs: Vec<String>,
    min_size: Option<u64>,
    max_size: Option<u64>,
    since: Option<DateKey>,
    until: Option<DateKey>,
    only_intact: bool,
}

impl FilterArgs {
    /// Validate size and date expressions and normalize extensions/globs.
    pub fn compile(&self) -> Result<CompiledFilter> {
        let min_size = self.min_size.as_deref().map(parse_size).transpose()?;
        let max_size = self.max_size.as_deref().map(parse_size).transpose()?;
        if let (Some(lo), Some(hi)) = (min_size, max_size)
            && lo > hi
        {
            bail!("--min-size ({lo} bytes) cannot be larger than --max-size ({hi} bytes)");
        }
        let since = self.since.as_deref().map(|s| parse_date_bound(s, false)).transpose()?;
        let until = self.until.as_deref().map(|s| parse_date_bound(s, true)).transpose()?;
        if let (Some(lo), Some(hi)) = (since, until)
            && lo > hi
        {
            bail!("--since date is later than --until date");
        }
        let norm = |xs: &[String], flag: &str| -> Result<Vec<String>> {
            xs.iter()
                .map(|s| {
                    let clean = s.trim().trim_start_matches('.').to_ascii_lowercase();
                    if clean.is_empty() {
                        bail!("empty file extension in {flag}");
                    }
                    Ok(clean)
                })
                .collect()
        };
        Ok(CompiledFilter {
            only_exts: norm(&self.only, "--only")?,
            exclude_exts: norm(&self.exclude, "--exclude")?,
            match_globs: self.match_globs.clone(),
            exclude_globs: self.exclude_globs.clone(),
            min_size,
            max_size,
            since,
            until,
            only_intact: self.only_intact,
        })
    }
}

impl CompiledFilter {
    /// Whether an entry at `path` passes all active filters.
    pub fn matches(&self, path: &str, entry: &Entry) -> bool {
        if self.only_intact && !entry.appears_complete() {
            return false;
        }
        if self.min_size.is_some_and(|m| entry.size < m) || self.max_size.is_some_and(|m| entry.size > m) {
            return false;
        }
        let ext = entry.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
        if !self.only_exts.is_empty() && !ext.as_ref().is_some_and(|e| self.only_exts.contains(e)) {
            return false;
        }
        if !self.exclude_exts.is_empty() && ext.as_ref().is_some_and(|e| self.exclude_exts.contains(e)) {
            return false;
        }
        if !self.match_globs.is_empty() && !self.match_globs.iter().any(|g| path_glob_matches(g, path, &entry.name)) {
            return false;
        }
        if self.exclude_globs.iter().any(|g| path_glob_matches(g, path, &entry.name)) {
            return false;
        }
        if self.since.is_some() || self.until.is_some() {
            let Some(key) = entry.modified.or(entry.created).and_then(ts_key) else {
                return false;
            };
            if self.since.is_some_and(|lo| key < lo) || self.until.is_some_and(|hi| key > hi) {
                return false;
            }
        }
        true
    }
}

fn ts_key(t: Timestamp) -> Option<DateKey> {
    let year = i16::try_from(t.year).ok()?;
    let month = i8::try_from(t.month).ok()?;
    let day = i8::try_from(t.day).ok()?;
    let hour = i8::try_from(t.hour).ok()?;
    let minute = i8::try_from(t.minute).ok()?;
    let second = i8::try_from(t.second).ok()?;
    let dt = DateTime::new(year, month, day, hour, minute, second, 0).ok()?;
    let offset_secs = i32::from(t.utc_offset_minutes.unwrap_or(0)).checked_mul(60)?;
    let offset = Offset::from_seconds(offset_secs).ok()?;
    Some(offset.to_timestamp(dt).ok()?.as_second())
}

fn path_glob_matches(pattern: &str, full_path: &str, name: &str) -> bool {
    if pattern.contains('/') { glob_match(pattern, full_path) } else { glob_match(pattern, name) }
}

/// Case-insensitive `*` and `?` wildcard match over Unicode scalars.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Parse a byte size like `512`, `10K`, `5MiB`, `1.5GB`, or `2T`.
pub fn parse_size(raw: &str) -> Result<u64> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("empty size value");
    }
    let split = s.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(s.len());
    let (num_str, unit_str) = s.split_at(split);
    if num_str.is_empty() {
        bail!("invalid size {raw:?}: missing number");
    }
    let mult: u64 = match unit_str.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kib" => 1024,
        "kb" => 1000,
        "m" | "mib" => 1024 * 1024,
        "mb" => 1000 * 1000,
        "g" | "gib" => 1024 * 1024 * 1024,
        "gb" => 1000 * 1000 * 1000,
        "t" | "tib" => 1024 * 1024 * 1024 * 1024,
        "tb" => 1000 * 1000 * 1000 * 1000,
        other => bail!("unknown size unit {other:?} in {raw:?} (use B, K/KiB/KB, M/MiB/MB, G/GiB/GB, or T/TiB/TB)"),
    };
    if !num_str.contains('.') {
        let n: u64 = num_str.parse().map_err(|_| anyhow::anyhow!("invalid or overflowing size {raw:?}"))?;
        return n.checked_mul(mult).ok_or_else(|| anyhow::anyhow!("size {raw:?} overflows u64"));
    }
    let f: f64 = num_str.parse().map_err(|_| anyhow::anyhow!("invalid number in size {raw:?}"))?;
    if !f.is_finite() || f < 0.0 {
        bail!("invalid size {raw:?}");
    }
    let bytes = (f * mult as f64).round();
    if !bytes.is_finite() || bytes < 0.0 || bytes >= 18446744073709551616.0 {
        bail!("size {raw:?} overflows u64");
    }
    Ok(bytes as u64)
}

fn parse_tz_offset(raw: &str) -> Result<(&str, i32)> {
    let s = raw.trim();
    if let Some(rest) = s.strip_suffix(['Z', 'z']) {
        return Ok((rest.trim_end(), 0));
    }
    if let Some(pos) = s.rfind(['+', '-']) {
        let sign = if s.as_bytes()[pos] == b'-' { -1i32 } else { 1i32 };
        let tz = &s[pos + 1..];
        let (hh, mm) = if let Some((h, m)) = tz.split_once(':') {
            (h, m)
        } else if tz.len() == 4 && tz.bytes().all(|b| b.is_ascii_digit()) {
            (&tz[..2], &tz[2..])
        } else {
            return Ok((s, 0));
        };
        if hh.len() != 2 || mm.len() != 2 {
            bail!("invalid timezone offset in {raw:?}");
        }
        let h: i32 = hh.parse().map_err(|_| anyhow::anyhow!("invalid timezone hour in {raw:?}"))?;
        let m: i32 = mm.parse().map_err(|_| anyhow::anyhow!("invalid timezone minute in {raw:?}"))?;
        if h > 23 || m > 59 {
            bail!("timezone offset out of range in {raw:?}");
        }
        return Ok((s[..pos].trim_end(), sign * (h * 3600 + m * 60)));
    }
    Ok((s, 0))
}

/// Parse `YYYY-MM-DD` or `YYYY-MM-DD[T| ]HH:MM(:SS)?(.fff)?([Z|±HH:MM])?`
/// into UTC epoch seconds.
pub fn parse_date_bound(raw: &str, end_of_day: bool) -> Result<DateKey> {
    let s = raw.trim();
    let (date_part, time_part) = match s.find(['T', 't', ' ']) {
        Some(pos) => (&s[..pos], Some(&s[pos + 1..])),
        None => (s, None),
    };
    let d: Vec<&str> = date_part.split('-').collect();
    if d.len() != 3 {
        bail!("invalid date {raw:?}: expected YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS");
    }
    let year: i16 = d[0].parse().map_err(|_| anyhow::anyhow!("invalid year in {raw:?}"))?;
    let month: i8 = d[1].parse().map_err(|_| anyhow::anyhow!("invalid month in {raw:?}"))?;
    let day: i8 = d[2].parse().map_err(|_| anyhow::anyhow!("invalid day in {raw:?}"))?;
    let date = Date::new(year, month, day).map_err(|_| anyhow::anyhow!("date out of range in {raw:?}"))?;

    let (hour, minute, second, offset_secs) = match time_part {
        None if end_of_day => (23i8, 59i8, 59i8, 0i32),
        None => (0i8, 0i8, 0i8, 0i32),
        Some(tp) => {
            let (tp_clean, offset_secs) = parse_tz_offset(tp)?;
            let t: Vec<&str> = tp_clean.split(':').collect();
            if t.len() < 2 || t.len() > 3 {
                bail!("invalid time in {raw:?}: expected HH:MM or HH:MM:SS");
            }
            let h: i8 = t[0].parse().map_err(|_| anyhow::anyhow!("invalid hour in {raw:?}"))?;
            let m: i8 = t[1].parse().map_err(|_| anyhow::anyhow!("invalid minute in {raw:?}"))?;
            let sec: i8 = if t.len() == 3 {
                let (sec_str, frac) = t[2].split_once('.').unwrap_or((t[2], ""));
                if !frac.is_empty() && !frac.bytes().all(|b| b.is_ascii_digit()) {
                    bail!("invalid fractional second in {raw:?}");
                }
                sec_str.parse().map_err(|_| anyhow::anyhow!("invalid second in {raw:?}"))?
            } else if end_of_day {
                59
            } else {
                0
            };
            (h, m, sec, offset_secs)
        }
    };
    let dt = DateTime::new(date.year(), date.month(), date.day(), hour, minute, second, 0)
        .map_err(|_| anyhow::anyhow!("time out of range in {raw:?}"))?;
    let offset = Offset::from_seconds(offset_secs).map_err(|_| anyhow::anyhow!("timezone out of range in {raw:?}"))?;
    let ts = offset.to_timestamp(dt).map_err(|_| anyhow::anyhow!("timestamp out of range in {raw:?}"))?;
    Ok(ts.as_second())
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundling_core::{EntryId, EntryKind, Origin};

    fn entry(name: &str, size: u64, recoverability: Recoverability, date: Option<(u16, u8, u8)>) -> Entry {
        Entry {
            id: EntryId(1),
            parent: None,
            name: name.into(),
            kind: EntryKind::File,
            origin: Origin::Deleted,
            size,
            extents: vec![],
            created: None,
            modified: date.map(|(year, month, day)| Timestamp {
                year,
                month,
                day,
                hour: 12,
                minute: 0,
                second: 0,
                millis: 0,
                utc_offset_minutes: None,
            }),
            accessed: None,
            recoverability,
            evidence: vec![],
            record_offset: None,
        }
    }

    #[test]
    fn size_and_date_parsing() {
        assert_eq!(parse_size("512").unwrap(), 512);
        assert_eq!(parse_size("10k").unwrap(), 10 * 1024);
        assert_eq!(parse_size("5MiB").unwrap(), 5 * 1024 * 1024);
        assert_eq!(parse_size("2GB").unwrap(), 2_000_000_000);
        assert_eq!(parse_size("1.5K").unwrap(), 1536);
        assert!(parse_size("abc").is_err());

        assert!(parse_size("18446744073709551616").is_err());

        let start = parse_date_bound("2026-06-14", false).unwrap();
        let mid = parse_date_bound("2026-06-14T08:30:15Z", false).unwrap();
        let mid_plus2 = parse_date_bound("2026-06-14T10:30:15+02:00", false).unwrap();
        let display_fmt = parse_date_bound("2026-06-14 08:30:15.500 +00:00", false).unwrap();
        let end = parse_date_bound("2026-06-14", true).unwrap();
        assert!(start < mid && mid < end);
        assert_eq!(mid, mid_plus2);
        assert_eq!(mid, display_fmt);
        assert!(parse_date_bound("2026-13-01", false).is_err());
        assert!(parse_date_bound("2026-02-31", false).is_err());
        assert!(parse_date_bound("2025-02-29", false).is_err());
        assert!(parse_date_bound("2024-02-29", false).is_ok());
    }

    #[test]
    fn glob_and_combined_filters() {
        assert!(glob_match("*.jpg", "IMG_001.JPG"));
        assert!(glob_match("dcim/*canon/img_0??.jpg", "DCIM/100CANON/IMG_042.JPG"));
        assert!(!glob_match("dcim/*/*.png", "DCIM/100CANON/IMG_042.JPG"));
        assert!(glob_match("*café*", "Photos/Café_01.jpg"));
        assert!(glob_match("*übung*", "Übung.pdf"));
        assert!(!path_glob_matches("temp*", "temp_backup/real.jpg", "real.jpg"));
        assert!(path_glob_matches("temp*", "root/temp_file.jpg", "temp_file.jpg"));

        assert!(FilterArgs { only: vec!["".into()], ..Default::default() }.compile().is_err());
        assert!(FilterArgs { only: vec![".".into()], ..Default::default() }.compile().is_err());

        // Timezone offsets on Timestamp are normalized against UTC bounds.
        let tz_filter = FilterArgs {
            since: Some("2026-06-14T10:00:00Z".into()),
            until: Some("2026-06-14T12:00:00Z".into()),
            ..Default::default()
        }
        .compile()
        .unwrap();
        let mut local_ts = entry("IMG_TZ.JPG", 1024, Recoverability::Full, Some((2026, 6, 14)));
        local_ts.modified.as_mut().unwrap().hour = 13;
        local_ts.modified.as_mut().unwrap().utc_offset_minutes = Some(120); // 11:00Z
        assert!(tz_filter.matches("IMG_TZ.JPG", &local_ts));
        local_ts.modified.as_mut().unwrap().utc_offset_minutes = Some(-120); // 15:00Z
        assert!(!tz_filter.matches("IMG_TZ.JPG", &local_ts));

        let args = FilterArgs {
            only: vec![".jpg".into(), "cr3".into()],
            exclude: vec!["tmp".into()],
            match_globs: vec!["DCIM/*/IMG_*".into()],
            exclude_globs: vec!["*thumb*".into()],
            min_size: Some("100K".into()),
            max_size: Some("10MiB".into()),
            since: Some("2026-06-01".into()),
            until: Some("2026-06-30".into()),
            only_intact: true,
        };
        let f = args.compile().unwrap();
        let good = entry("IMG_0010.JPG", 500_000, Recoverability::Full, Some((2026, 6, 15)));
        assert!(f.matches("DCIM/100CANON/IMG_0010.JPG", &good));

        // Re-evaluate old manifests even if their saved tier was full.
        let mut guessed = good.clone();
        guessed.evidence.push(foundling_core::Evidence::ContiguityAssumed);
        assert!(!f.matches("DCIM/100CANON/IMG_0010.JPG", &guessed));
        guessed.evidence.push(foundling_core::Evidence::ContentDecoded);
        assert!(f.matches("DCIM/100CANON/IMG_0010.JPG", &guessed));
        guessed.evidence.push(foundling_core::Evidence::UnexplainedTail { parsed: 400_000 });
        assert!(!f.matches("DCIM/100CANON/IMG_0010.JPG", &guessed));

        let thumb = entry("IMG_0010_thumb.JPG", 500_000, Recoverability::Full, Some((2026, 6, 15)));
        assert!(!f.matches("DCIM/100CANON/IMG_0010_thumb.JPG", &thumb));

        let small = entry("IMG_0011.JPG", 4_000, Recoverability::Full, Some((2026, 6, 15)));
        assert!(!f.matches("DCIM/100CANON/IMG_0011.JPG", &small));

        let old = entry("IMG_0012.JPG", 500_000, Recoverability::Full, Some((2026, 5, 20)));
        assert!(!f.matches("DCIM/100CANON/IMG_0012.JPG", &old));

        let partial =
            entry("IMG_0013.JPG", 500_000, Recoverability::Partial { intact_percent: 80 }, Some((2026, 6, 15)));
        assert!(!f.matches("DCIM/100CANON/IMG_0013.JPG", &partial));
    }
}
