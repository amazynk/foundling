//! FAT timestamps: a DOS date and time in local time, with an optional
//! count of 10 ms units for the creation time.

use foundling_core::Timestamp;

/// Decode a DOS date, time and 10 ms count (0–199).
///
/// Returns `None` for a zero date or impossible values. Those are common in
/// damaged entries, and showing them as dates would mislead. FAT stores
/// local time with no offset, so `utc_offset_minutes` is `None`.
pub fn decode(date: u16, time: u16, ten_ms: u8) -> Option<Timestamp> {
    if date == 0 {
        return None;
    }
    let day = (date & 0x1F) as u8;
    let month = ((date >> 5) & 0x0F) as u8;
    let year = 1980 + (date >> 9);
    let double_seconds = (time & 0x1F) as u8;
    let minute = ((time >> 5) & 0x3F) as u8;
    let hour = (time >> 11) as u8;
    if double_seconds > 29 || minute > 59 || hour > 23 || !(1..=31).contains(&day) || !(1..=12).contains(&month) {
        return None;
    }
    let ten_ms = if ten_ms > 199 { 0 } else { ten_ms };
    Some(Timestamp {
        year,
        month,
        day,
        hour,
        minute,
        second: double_seconds * 2 + ten_ms / 100,
        millis: u16::from(ten_ms % 100) * 10,
        utc_offset_minutes: None,
    })
}

/// Whether `date` is zero or a possible date.
pub fn plausible_date(date: u16) -> bool {
    date == 0 || decode(date, 0, 0).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_with_tenths() {
        // 2023-05-06 07:08:09.50
        let date = (43 << 9) | (5 << 5) | 6;
        let time = (7 << 11) | (8 << 5) | 4;
        let t = decode(date, time, 150).unwrap();
        assert_eq!((t.year, t.month, t.day, t.hour, t.minute, t.second, t.millis), (2023, 5, 6, 7, 8, 9, 500));
        assert_eq!(t.utc_offset_minutes, None);
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(decode(0, 0, 0), None);
        assert_eq!(decode(0xFFFF, 0, 0), None);
        assert_eq!(decode((44 << 9) | (13 << 5) | 1, 0, 0), None);
        assert!(!plausible_date((44 << 9) | (1 << 5)));
        assert!(plausible_date(0));
    }
}
