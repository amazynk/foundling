//! XFS timestamps: seconds (signed 32-bit) and nanoseconds since 1970, or
//! with the "bigtime" feature, nanoseconds since 1901-12-13 20:45:52 UTC.

use foundling_core::Timestamp;

/// Seconds from 1901-12-13 20:45:52 to 1970-01-01 (2^31).
const BIGTIME_EPOCH_OFFSET: i64 = 1 << 31;

/// The 8-byte timestamp at the start of `b`.
pub fn decode(b: &[u8], bigtime: bool) -> Option<Timestamp> {
    let raw = crate::be64(b, 0)?;
    if bigtime {
        let secs = (raw / 1_000_000_000) as i64 - BIGTIME_EPOCH_OFFSET;
        civil(secs, (raw % 1_000_000_000) as u32)
    } else {
        civil(i64::from((raw >> 32) as u32 as i32), (raw & 0xffff_ffff) as u32)
    }
}

/// A calendar time, or `None` for zero or a date no file could have.
pub fn civil(secs: i64, nsec: u32) -> Option<Timestamp> {
    if secs <= 0 || nsec >= 1_000_000_000 {
        return None;
    }
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let year = yoe + era * 400 + i64::from(month <= 2);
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
        millis: (nsec / 1_000_000) as u16,
        utc_offset_minutes: Some(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_encodings() {
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(&1_700_000_000u32.to_be_bytes());
        let t = decode(&b, false).unwrap_or_else(|| panic!("decodes"));
        assert_eq!((t.year, t.month, t.day, t.hour), (2023, 11, 14, 22));
        let ns = (1_700_000_000u64 + (1 << 31)) * 1_000_000_000;
        let t = decode(&ns.to_be_bytes(), true).unwrap_or_else(|| panic!("decodes"));
        assert_eq!((t.year, t.month, t.day, t.hour), (2023, 11, 14, 22));
        assert_eq!(decode(&[0; 8], false), None);
    }
}
