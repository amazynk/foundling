//! BitLocker recovery keys: 48 digits in 8 blocks of 6, as Microsoft shows
//! them ("123456-234567-…"). Each block is a multiple of 11; divided by 11
//! it is one 16-bit part of the 128-bit key. That makes typos easy to catch
//! before spending a second on the key derivation.

use zeroize::Zeroizing;

/// Why a recovery key can't be right.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecoveryKeyError {
    /// Not 48 digits (dashes and spaces aside).
    #[error("a BitLocker recovery key has 48 digits, in 8 groups of 6; this has {digits}")]
    Length { digits: usize },
    /// Something other than digits, dashes and spaces.
    #[error("a BitLocker recovery key has only digits (and dashes between the groups)")]
    NotDigits,
    /// Group `group` (1 to 8) can't be part of a recovery key: there's a
    /// typo in it.
    #[error("group {group} of the recovery key has a typo: check those 6 digits")]
    Group { group: usize },
}

/// Whether `s` looks like an attempt at a recovery key rather than a
/// password: only digits, dashes and spaces, and at least 40 digits.
pub fn looks_like_recovery_key(s: &str) -> bool {
    let digits = s.chars().filter(char::is_ascii_digit).count();
    digits >= 40 && s.chars().all(|c| c.is_ascii_digit() || c == '-' || c.is_whitespace())
}

/// The 16 key bytes of a recovery key typed with or without dashes or
/// spaces. Never logs or keeps the digits.
pub fn parse_recovery_key(s: &str) -> Result<Zeroizing<[u8; 16]>, RecoveryKeyError> {
    if !s.chars().all(|c| c.is_ascii_digit() || c == '-' || c.is_whitespace()) {
        return Err(RecoveryKeyError::NotDigits);
    }
    let digits: Zeroizing<Vec<u8>> = Zeroizing::new(s.bytes().filter(u8::is_ascii_digit).map(|b| b - b'0').collect());
    if digits.len() != 48 {
        return Err(RecoveryKeyError::Length { digits: digits.len() });
    }
    let mut out = Zeroizing::new([0u8; 16]);
    for (i, g) in digits.chunks(6).enumerate() {
        let v = g.iter().fold(0u32, |a, &d| a * 10 + u32::from(d));
        if v % 11 != 0 || v / 11 > 0xFFFF {
            return Err(RecoveryKeyError::Group { group: i + 1 });
        }
        out[2 * i..2 * i + 2].copy_from_slice(&((v / 11) as u16).to_le_bytes());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const KEY: &str = "235818-357951-253979-013365-241120-245575-342914-591910";

    #[test]
    fn accepts_dashes_spaces_or_nothing() {
        let a = parse_recovery_key(KEY).unwrap();
        assert_eq!(*parse_recovery_key(&KEY.replace('-', "")).unwrap(), *a);
        assert_eq!(*parse_recovery_key(&KEY.replace('-', " ")).unwrap(), *a);
        assert_eq!(*parse_recovery_key(&format!("  {KEY}\n")).unwrap(), *a);
        assert_eq!(&a[..2], &(235818u32 / 11).to_le_bytes()[..2]);
        assert!(looks_like_recovery_key(KEY));
        assert!(!looks_like_recovery_key("anaconda"));
    }

    #[test]
    fn says_which_group_has_the_typo() {
        let typo = KEY.replacen("357951", "357952", 1);
        assert_eq!(parse_recovery_key(&typo).unwrap_err(), RecoveryKeyError::Group { group: 2 });
        assert_eq!(parse_recovery_key("1234").unwrap_err(), RecoveryKeyError::Length { digits: 4 });
        assert_eq!(parse_recovery_key("12345x").unwrap_err(), RecoveryKeyError::NotDigits);
        // A multiple of 11 that's too large for 16 bits.
        let big = KEY.replacen("235818", "999999", 1);
        assert_eq!(parse_recovery_key(&big).unwrap_err(), RecoveryKeyError::Group { group: 1 });
    }
}
