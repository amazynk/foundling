//! Why a format turned a candidate down, for the run's log.
//!
//! [`crate::Format::carve`] returns `None` when a header match isn't really
//! a file. A format can say why on the way out with [`not`] (or [`or`]):
//! the reason is kept for this thread until the carving loop reads it, so
//! the trait needs no extra return type. Unexplained refusals count as
//! [`FAILED_VALIDATION`].

use std::cell::Cell;

/// The structure (markers, chunks, boxes) doesn't hold together.
pub const FAILED_VALIDATION: &str = "failed validation";
/// Below the smallest size the format allows (a few frames, a few words).
pub const TOO_SMALL: &str = "too small";
/// It stops before anything usable: cut off, overwritten or fragmented
/// right after its header.
pub const TRUNCATED: &str = "truncated";
/// A checksum in its first part doesn't match.
pub const CHECKSUM: &str = "checksum failed";
/// Its length came out as zero.
pub const EMPTY: &str = "empty";
/// The per-search limit for a format that could flood the results.
pub const LIMIT: &str = "limit reached";

thread_local! {
    static WHY: Cell<Option<&'static str>> = const { Cell::new(None) };
}

/// Say why, and return `None`.
pub fn not<T>(why: &'static str) -> Option<T> {
    WHY.with(|w| w.set(Some(why)));
    None
}

/// `o`, saying why when it's `None`.
pub fn or<T>(o: Option<T>, why: &'static str) -> Option<T> {
    if o.is_none() {
        WHY.with(|w| w.set(Some(why)));
    }
    o
}

/// Forget any reason (before asking a format).
pub(crate) fn clear() {
    WHY.with(|w| w.set(None));
}

/// The reason given since [`clear`], or [`FAILED_VALIDATION`].
pub(crate) fn take() -> &'static str {
    WHY.with(|w| w.take()).unwrap_or(FAILED_VALIDATION)
}
