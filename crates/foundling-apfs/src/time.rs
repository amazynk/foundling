//! APFS timestamps: nanoseconds since 1970-01-01 UTC.

use foundling_core::Timestamp;

/// A timestamp, or `None` for zero or a date no file could have.
pub fn decode(ns: u64) -> Option<Timestamp> {
    if ns == 0 {
        return None;
    }
    let secs = (ns / 1_000_000_000) as i64;
    let millis = ((ns / 1_000_000) % 1000) as u16;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    if !(1970..=9999).contains(&year) {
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
        let t = decode(1_717_245_010_250_000_000).unwrap_or_else(|| panic!("decodes"));
        assert_eq!((t.year, t.month, t.day, t.hour, t.minute, t.second, t.millis), (2024, 6, 1, 12, 30, 10, 250));
        let leap = decode(951_782_400 * 1_000_000_000).unwrap_or_else(|| panic!("decodes"));
        assert_eq!((leap.year, leap.month, leap.day), (2000, 2, 29));
        assert_eq!(decode(0), None);
    }
}
