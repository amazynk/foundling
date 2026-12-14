//! Saying *why*, cheaply: reasons something was rejected, and tallies of
//! them for the run's log.
//!
//! A support log should explain what was missed and why without growing
//! with the drive. So readers count what they skip in a [`Tally`] (a count
//! per kind and reason, plus the first few examples) and log one summary
//! when they're done. Each individual case is logged only at `trace`, and
//! examples (which may name files: user data) only at `debug`. Nothing is
//! formatted unless its level is enabled.

use std::borrow::Cow;
use std::fmt;

use log::Level;

/// Why a structure (a boot sector, a superblock, a header, a record) was
/// rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reason {
    /// Its signature or magic number isn't there.
    BadMagic,
    /// Its checksum doesn't match.
    BadChecksum,
    /// A field holds a value no real one has.
    BadField,
    /// Sizes disagree: with each other, or with the space it's in.
    SizeMismatch,
    /// A version or feature Foundling can't read.
    Unsupported,
    /// It couldn't be read from the drive.
    Unreadable,
    /// It parses, but doesn't fit with the rest of the volume (wrong place,
    /// points outside the volume, a loop).
    Inconsistent,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadMagic => "bad magic",
            Self::BadChecksum => "checksum failed",
            Self::BadField => "implausible field",
            Self::SizeMismatch => "size mismatch",
            Self::Unsupported => "unsupported version",
            Self::Unreadable => "unreadable",
            Self::Inconsistent => "inconsistent",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A [`Reason`] plus what exactly was wrong (a field name, a version). The
/// detail never holds user data (names) or secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub reason: Reason,
    pub detail: Cow<'static, str>,
}

impl Rejection {
    pub fn new(reason: Reason, detail: impl Into<Cow<'static, str>>) -> Self {
        Self { reason, detail: detail.into() }
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.detail.is_empty() {
            f.write_str(self.reason.as_str())
        } else {
            write!(f, "{} ({})", self.reason, self.detail)
        }
    }
}

impl From<&crate::ReadError> for Rejection {
    fn from(e: &crate::ReadError) -> Self {
        let detail = match e {
            crate::ReadError::OutOfBounds { .. } => "past the end of the drive",
            crate::ReadError::BadSector { .. } => "bad sector",
            crate::ReadError::NotImaged { .. } => "not copied yet",
            crate::ReadError::Io { .. } => "I/O error",
        };
        Self::new(Reason::Unreadable, detail)
    }
}

/// How many examples a [`Tally`] keeps for the log.
pub const EXAMPLES: usize = 3;

/// Counts of what was skipped or dropped, per kind (a file format, a file
/// system) and reason, with the first [`EXAMPLES`] examples.
#[derive(Debug, Clone)]
pub struct Tally {
    target: &'static str,
    what: &'static str,
    counts: Vec<(&'static str, &'static str, u64)>,
    examples: Vec<String>,
}

impl Tally {
    /// `target` is the log target (pass `module_path!()`); `what` names
    /// what's counted, e.g. `"FAT folder entries skipped"`.
    pub const fn new(target: &'static str, what: &'static str) -> Self {
        Self { target, what, counts: Vec::new(), examples: Vec::new() }
    }

    /// Count one `reason` for `kind` (`""` when there's only one kind).
    /// `example` is only called when it will be logged: always at `trace`,
    /// and for the first few at `debug` (in the summary).
    pub fn note(&mut self, kind: &'static str, reason: &'static str, example: impl FnOnce() -> String) {
        match self.counts.iter_mut().find(|(k, r, _)| *k == kind && *r == reason) {
            Some(c) => c.2 += 1,
            None => self.counts.push((kind, reason, 1)),
        }
        let want_example = self.examples.len() < EXAMPLES && log::log_enabled!(target: self.target, Level::Debug);
        let ex = if log::log_enabled!(target: self.target, Level::Trace) {
            let ex = example();
            let sep = if kind.is_empty() { "" } else { " " };
            log::trace!(target: self.target, "{}: {kind}{sep}{reason}: {ex}", self.what);
            ex
        } else if want_example {
            example()
        } else {
            return;
        };
        if want_example && !ex.is_empty() {
            self.examples.push(ex);
        }
    }

    /// Everything counted.
    pub fn total(&self) -> u64 {
        self.counts.iter().map(|c| c.2).sum()
    }

    /// How many were counted for `kind` and `reason`.
    pub fn count(&self, kind: &str, reason: &str) -> u64 {
        self.counts.iter().filter(|(k, r, _)| *k == kind && *r == reason).map(|c| c.2).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }

    /// Add `other`'s counts (and examples, while there's room) to these.
    pub fn merge(&mut self, other: &Self) {
        for &(k, r, n) in &other.counts {
            match self.counts.iter_mut().find(|(k2, r2, _)| *k2 == k && *r2 == r) {
                Some(c) => c.2 += n,
                None => self.counts.push((k, r, n)),
            }
        }
        let room = EXAMPLES.saturating_sub(self.examples.len());
        self.examples.extend(other.examples.iter().take(room).cloned());
    }

    /// The counts as text, biggest first: `"jpeg too small ×12, png
    /// truncated ×3"`.
    pub fn counts_text(&self) -> String {
        let mut c = self.counts.clone();
        c.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(b.0)).then(a.1.cmp(b.1)));
        c.iter()
            .map(|(k, r, n)| if k.is_empty() { format!("{r} ×{n}") } else { format!("{k} {r} ×{n}") })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Log the summary at `level` (nothing when nothing was counted), and
    /// the examples at `debug`.
    pub fn log(&self, level: Level) {
        if self.counts.is_empty() || !log::log_enabled!(target: self.target, level) {
            return;
        }
        log::log!(target: self.target, level, "{}: {} ({})", self.what, self.total(), self.counts_text());
        if !self.examples.is_empty() {
            log::debug!(target: self.target, "{}, for example: {}", self.what, self.examples.join("; "));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_per_kind_and_reason() {
        let mut t = Tally::new("foundling_block::diag", "dropped");
        t.note("jpeg", "too small", || "a".into());
        t.note("jpeg", "too small", || "b".into());
        t.note("png", "truncated", || "c".into());
        assert_eq!(t.total(), 3);
        assert_eq!(t.count("jpeg", "too small"), 2);
        assert_eq!(t.counts_text(), "jpeg too small ×2, png truncated ×1");
        let mut u = Tally::new("foundling_block::diag", "dropped");
        u.merge(&t);
        u.merge(&t);
        assert_eq!(u.count("png", "truncated"), 2);
    }

    #[test]
    fn rejections_read_well() {
        assert_eq!(
            Rejection::new(Reason::BadField, "BytesPerSector").to_string(),
            "implausible field (BytesPerSector)"
        );
        assert_eq!(Rejection::new(Reason::BadMagic, "").to_string(), "bad magic");
    }
}
