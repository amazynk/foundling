//! HFS+ dates: seconds since 1904-01-01 00:00 UTC (catalog dates are UTC;
//! only the volume header's creation date is local time).

use foundling_core::Timestamp;

/// Seconds between 1904-01-01 and 1970-01-01.
pub const EPOCH_OFFSET: i64 = 2_082_844_800;

/// Days since 1970-01-01 to a civil date (proleptic Gregorian).
pub(crate) fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A catalog date, or `None` for 0 (never set).
pub fn decode(secs: u32) -> Option<Timestamp> {
    if secs == 0 {
        return None;
    }
    let unix = i64::from(secs) - EPOCH_OFFSET;
    let (y, mo, d) = civil(unix.div_euclid(86_400));
    let s = unix.rem_euclid(86_400);
    Some(Timestamp {
        year: u16::try_from(y).ok()?,
        month: mo as u8,
        day: d as u8,
        hour: (s / 3600) as u8,
        minute: (s / 60 % 60) as u8,
        second: (s % 60) as u8,
        millis: 0,
        utc_offset_minutes: Some(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        // 2023-11-14 22:13:20 UTC is Unix 1_700_000_000.
        let t = decode((1_700_000_000 + EPOCH_OFFSET) as u32).unwrap_or_else(|| panic!("date"));
        assert_eq!((t.year, t.month, t.day, t.hour, t.minute, t.second), (2023, 11, 14, 22, 13, 20));
        assert_eq!(decode(0), None);
        let t = decode(1).unwrap_or_else(|| panic!("date"));
        assert_eq!((t.year, t.month, t.day), (1904, 1, 1));
    }
}
