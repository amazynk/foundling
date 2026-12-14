//! NTFS timestamps: 100-nanosecond intervals since 1601-01-01 00:00 UTC.

use foundling_core::Timestamp;

/// Seconds from 1601-01-01 to 1970-01-01.
const EPOCH_DIFF_SECS: i64 = 11_644_473_600;

/// Convert a FILETIME to a UTC [`Timestamp`].
///
/// Zero means "not set", and anything past the year 9999 is treated as
/// garbage rather than shown.
pub fn decode(filetime: u64) -> Option<Timestamp> {
    if filetime == 0 {
        return None;
    }
    let secs = (filetime / 10_000_000) as i64 - EPOCH_DIFF_SECS;
    let millis = ((filetime / 10_000) % 1000) as u16;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    if !(1601..=9999).contains(&year) {
        return None;
    }
    Some(Timestamp {
        year: year as u16,
        month,
        day,
        hour: (rem / 3600) as u8,
        minute: (rem % 3600 / 60) as u8,
        second: (rem % 60) as u8,
        millis,
        utc_offset_minutes: Some(0),
    })
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u8, u8) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        // 2024-06-01 12:30:10.250 UTC
        let unix = 1_717_245_010i64;
        let ft = (unix + EPOCH_DIFF_SECS) as u64 * 10_000_000 + 2_500_000;
        let t = decode(ft).unwrap_or_else(|| panic!("should decode"));
        assert_eq!((t.year, t.month, t.day, t.hour, t.minute, t.second, t.millis), (2024, 6, 1, 12, 30, 10, 250));
        assert_eq!(t.utc_offset_minutes, Some(0));
        let epoch = decode(1).unwrap_or_else(|| panic!("should decode"));
        assert_eq!((epoch.year, epoch.month, epoch.day), (1601, 1, 1));
        // Leap day.
        let leap = (951_782_400 + EPOCH_DIFF_SECS) as u64 * 10_000_000; // 2000-02-29
        let t = decode(leap).unwrap_or_else(|| panic!("should decode"));
        assert_eq!((t.year, t.month, t.day), (2000, 2, 29));
    }

    #[test]
    fn rejects_unset_and_absurd() {
        assert_eq!(decode(0), None);
        assert_eq!(decode(u64::MAX), None);
    }
}
