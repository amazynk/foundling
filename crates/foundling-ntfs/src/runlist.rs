//! Runlists ("mapping pairs"): where a non-resident attribute's clusters are.
//!
//! Each run starts with a header byte. Its low nibble is the size of the
//! run length in bytes, its high nibble the size of the cluster offset. The
//! length is unsigned. The offset is *signed* and relative to the previous
//! run's first cluster, so fragments can lie before or after each other. An
//! offset size of zero means a sparse run: no clusters, reads as zeros. A
//! zero header byte ends the list.

/// One run of clusters, in file order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    /// First virtual cluster (cluster index within the attribute).
    pub vcn: u64,
    /// First logical cluster on the volume, or `None` for a sparse run.
    pub lcn: Option<u64>,
    /// Length in clusters, never zero.
    pub len: u64,
}

impl Run {
    pub fn end_vcn(&self) -> u64 {
        self.vcn + self.len
    }
}

/// Why decoding stopped before the terminating zero byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RunlistError {
    #[error("runlist runs off the end of its attribute")]
    Truncated,
    #[error("run header {0:#04x} has an invalid field size")]
    BadHeader(u8),
    #[error("run of zero length")]
    ZeroLength,
    #[error("run starts before cluster 0")]
    NegativeLcn,
    #[error("run position overflows")]
    Overflow,
}

/// A decoded runlist. Runs decoded before an error are kept, so a damaged
/// list still yields what it can, but `error` says it's incomplete.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Runlist {
    pub runs: Vec<Run>,
    pub error: Option<RunlistError>,
}

impl Runlist {
    pub fn is_complete(&self) -> bool {
        self.error.is_none()
    }

    /// Clusters described, sparse ones included.
    pub fn clusters(&self) -> u64 {
        self.runs.iter().map(|r| r.len).fold(0u64, u64::saturating_add)
    }
}

/// Little-endian integer of `n` (1..=8) bytes, sign-extended if `signed`.
fn read_var(b: &[u8], signed: bool) -> i128 {
    let mut v: u64 = 0;
    for (i, &byte) in b.iter().enumerate() {
        v |= u64::from(byte) << (8 * i);
    }
    let bits = 8 * b.len() as u32;
    if signed && bits < 64 && b.last().is_some_and(|&x| x & 0x80 != 0) {
        v |= u64::MAX << bits;
        i128::from(v as i64)
    } else if signed {
        i128::from(v as i64)
    } else {
        i128::from(v)
    }
}

/// Decode the mapping pairs in `data`, numbering clusters from `start_vcn`.
pub fn decode(data: &[u8], start_vcn: u64) -> Runlist {
    let mut out = Runlist::default();
    let mut pos = 0usize;
    let mut vcn = start_vcn;
    let mut lcn: i128 = 0;
    loop {
        let Some(&header) = data.get(pos) else {
            out.error = Some(RunlistError::Truncated);
            return out;
        };
        if header == 0 {
            return out;
        }
        let len_size = usize::from(header & 0x0F);
        let off_size = usize::from(header >> 4);
        if !(1..=8).contains(&len_size) || off_size > 8 {
            out.error = Some(RunlistError::BadHeader(header));
            return out;
        }
        let Some(len_bytes) = data.get(pos + 1..pos + 1 + len_size) else {
            out.error = Some(RunlistError::Truncated);
            return out;
        };
        let Some(off_bytes) = data.get(pos + 1 + len_size..pos + 1 + len_size + off_size) else {
            out.error = Some(RunlistError::Truncated);
            return out;
        };
        pos += 1 + len_size + off_size;

        let len = read_var(len_bytes, false);
        if len == 0 {
            out.error = Some(RunlistError::ZeroLength);
            return out;
        }
        let Ok(len) = u64::try_from(len) else {
            out.error = Some(RunlistError::Overflow);
            return out;
        };
        let run_lcn = if off_size == 0 {
            None
        } else {
            lcn += read_var(off_bytes, true);
            if lcn < 0 {
                out.error = Some(RunlistError::NegativeLcn);
                return out;
            }
            match u64::try_from(lcn) {
                Ok(l) if l.checked_add(len).is_some() => Some(l),
                _ => {
                    out.error = Some(RunlistError::Overflow);
                    return out;
                }
            }
        };
        let Some(next_vcn) = vcn.checked_add(len) else {
            out.error = Some(RunlistError::Overflow);
            return out;
        };
        out.runs.push(Run { vcn, lcn: run_lcn, len });
        vcn = next_vcn;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(vcn: u64, lcn: Option<u64>, len: u64) -> Run {
        Run { vcn, lcn, len }
    }

    #[test]
    fn decodes_signed_deltas_and_sparse_runs() {
        // 0x18 clusters at 0x5634; 0x10 sparse; 0x08 at 0x5634 - 0x34 (negative delta);
        // 0x01 at +0x100.
        let data = [0x21, 0x18, 0x34, 0x56, 0x01, 0x10, 0x11, 0x08, 0xCC, 0x21, 0x01, 0x00, 0x01, 0x00];
        let rl = decode(&data, 0);
        assert!(rl.is_complete());
        assert_eq!(
            rl.runs,
            vec![
                run(0, Some(0x5634), 0x18),
                run(0x18, None, 0x10),
                run(0x28, Some(0x5634 - 0x34), 0x08),
                run(0x30, Some(0x5634 - 0x34 + 0x100), 0x01)
            ]
        );
        assert_eq!(rl.clusters(), 0x31);
    }

    #[test]
    fn high_bit_offsets_need_a_zero_byte_to_stay_positive() {
        // 0x80 as a one-byte offset is -128; 0x80 0x00 is +128.
        assert_eq!(decode(&[0x21, 1, 0x80, 0x00, 0], 0).runs, vec![run(0, Some(128), 1)]);
        assert_eq!(decode(&[0x11, 1, 0x80, 0], 0).error, Some(RunlistError::NegativeLcn));
    }

    #[test]
    fn keeps_runs_before_damage() {
        let rl = decode(&[0x11, 4, 10, 0x11, 0, 5, 0], 7);
        assert_eq!(rl.runs, vec![run(7, Some(10), 4)]);
        assert_eq!(rl.error, Some(RunlistError::ZeroLength));
        assert_eq!(decode(&[0x11, 4], 0).error, Some(RunlistError::Truncated));
        assert_eq!(decode(&[0x11, 4, 10], 0).error, Some(RunlistError::Truncated));
        assert_eq!(decode(&[0x09, 1, 0], 0).error, Some(RunlistError::BadHeader(0x09)));
        assert_eq!(decode(&[0x91, 1, 0], 0).error, Some(RunlistError::BadHeader(0x91)));
    }

    #[test]
    fn rejects_overflow() {
        let mut data = vec![0x88];
        data.extend([0xFF; 8]); // length -1 as signed, 2^64-1 unsigned
        data.extend([0x7F; 8]);
        data.push(0);
        let rl = decode(&data, 0);
        assert!(rl.error.is_some());
        let rl = decode(&[0x11, 2, 1, 0], u64::MAX - 1);
        assert_eq!(rl.error, Some(RunlistError::Overflow));
    }
}
