//! One-time tokens that let a connecting helper prove it was started by us.

use crate::IpcError;

const TOKEN_BYTES: usize = 32;

fn random_hex(n: usize) -> Result<String, IpcError> {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).map_err(|e| IpcError::Spawn(format!("no secure random numbers available: {e}")))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// A fresh 256-bit token as 64 lowercase hex digits.
pub(crate) fn new_token() -> Result<String, IpcError> {
    random_hex(TOKEN_BYTES)
}

/// A short random name for a private folder.
#[cfg(unix)]
pub(crate) fn random_name() -> Result<String, IpcError> {
    random_hex(8)
}

/// Whether `given` equals `expected`, in time that depends only on the
/// length (which is public: tokens are always 64 hex digits).
pub(crate) fn tokens_match(expected: &str, given: &[u8]) -> bool {
    let expected = expected.as_bytes();
    if expected.len() != given.len() || expected.is_empty() {
        return false;
    }
    let diff = expected.iter().zip(given).fold(0u8, |acc, (a, b)| acc | (a ^ b));
    std::hint::black_box(diff) == 0
}

/// A token as the helper receives it on its command line: 64 hex digits.
pub(crate) fn looks_like_token(s: &str) -> bool {
    s.len() == TOKEN_BYTES * 2 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn tokens_are_random_hex() {
        let a = new_token().unwrap();
        let b = new_token().unwrap();
        assert!(looks_like_token(&a));
        assert_ne!(a, b);
        assert!(!looks_like_token("abc"));
        assert!(!looks_like_token(&"g".repeat(64)));
    }

    #[test]
    fn matching() {
        let t = new_token().unwrap();
        assert!(tokens_match(&t, t.as_bytes()));
        let mut wrong = t.clone().into_bytes();
        wrong[63] = if wrong[63] == b'0' { b'1' } else { b'0' };
        assert!(!tokens_match(&t, &wrong));
        assert!(!tokens_match(&t, &t.as_bytes()[..63]));
        assert!(!tokens_match(&t, b""));
        assert!(!tokens_match("", b""));
    }
}
