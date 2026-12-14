//! exFAT timestamps: a DOS-style date/time plus 10 ms increments and a UTC offset.

use foundling_core::Timestamp;

/// Decode a timestamp field, its 10 ms increment byte and its UTC-offset byte.
///
/// Returns `None` for zero or impossible values. Those are common in
/// damaged entries, and showing them as dates would mislead.
pub fn decode(ts: u32, ten_ms: u8, utc: u8) -> Option<Timestamp> {
    if ts == 0 {
        return None;
    }
    let double_seconds = (ts & 0x1F) as u8;
    let minute = ((ts >> 5) & 0x3F) as u8;
    let hour = ((ts >> 11) & 0x1F) as u8;
    let day = ((ts >> 16) & 0x1F) as u8;
    let month = ((ts >> 21) & 0x0F) as u8;
    let year = 1980 + ((ts >> 25) & 0x7F) as u16;
    if double_seconds > 29 || minute > 59 || hour > 23 || !(1..=31).contains(&day) || !(1..=12).contains(&month) {
        return None;
    }
    let ten_ms = ten_ms.min(199);
    let second = double_seconds * 2 + ten_ms / 100;
    let millis = u16::from(ten_ms % 100) * 10;
    let utc_offset_minutes = (utc & 0x80 != 0).then(|| {
        // Signed 7-bit count of 15-minute increments.
        let raw = i16::from(utc & 0x7F);
        let signed = if raw >= 0x40 { raw - 0x80 } else { raw };
        signed * 15
    });
    Some(Timestamp { year, month, day, hour, minute, second, millis, utc_offset_minutes })
}

/// Encode a timestamp as `(timestamp, 10ms increment, utc offset)`.
pub fn encode(t: &Timestamp) -> (u32, u8, u8) {
    let ts = (u32::from(t.year.saturating_sub(1980)) & 0x7F) << 25
        | (u32::from(t.month) & 0x0F) << 21
        | (u32::from(t.day) & 0x1F) << 16
        | (u32::from(t.hour) & 0x1F) << 11
        | (u32::from(t.minute) & 0x3F) << 5
        | u32::from(t.second / 2) & 0x1F;
    let ten_ms = (t.second % 2) * 100 + (t.millis / 10).min(99) as u8;
    let utc = match t.utc_offset_minutes {
        Some(m) => 0x80 | (((m / 15) as i8) as u8 & 0x7F),
        None => 0,
    };
    (ts, ten_ms, utc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let t = Timestamp {
            year: 2024,
            month: 7,
            day: 14,
            hour: 18,
            minute: 3,
            second: 59,
            millis: 420,
            utc_offset_minutes: Some(-300),
        };
        let (ts, ms, utc) = encode(&t);
        assert_eq!(decode(ts, ms, utc), Some(t));
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(decode(0, 0, 0), None);
        assert_eq!(decode(0xFFFF_FFFF, 0, 0), None);
    }
}
