//! A syntax-only decoder for baseline (Huffman, sequential) JPEG scans.
//!
//! It decodes the Huffman codes of every block and counts MCUs, but never
//! computes a pixel. That is enough to tell whether the entropy data is the
//! scan the headers describe: every restart interval must hold exactly the
//! right number of MCUs and end on a byte boundary, and the whole scan must
//! end exactly at its marker. Data spliced in from elsewhere, even another
//! photo encoded with the same tables, loses bit synchronisation and fails
//! one of those tests. A general-purpose decoder doesn't check them: it pads
//! short data and ignores leftovers.

/// One Huffman table in the canonical form of ITU T.81 Annex C/F.
#[derive(Debug, Clone)]
pub(crate) struct Huff {
    /// Largest code of each length (index 1..=16); -1 when there is none.
    maxcode: [i32; 17],
    /// Index into `vals` of the first code of each length, minus that code.
    delta: [i32; 17],
    vals: Vec<u8>,
}

impl Huff {
    /// Build from a DHT table's 16 code counts and its symbol values.
    pub(crate) fn new(counts: &[u8], vals: &[u8]) -> Option<Self> {
        if counts.len() != 16 {
            return None;
        }
        let total: usize = counts.iter().map(|&c| usize::from(c)).sum();
        if total == 0 || total > 256 || vals.len() < total {
            return None;
        }
        let mut maxcode = [-1i32; 17];
        let mut delta = [0i32; 17];
        let mut code = 0i32;
        let mut k = 0i32;
        for len in 1..=16 {
            let n = i32::from(counts[len - 1]);
            if n > 0 {
                delta[len] = k - code;
                code += n;
                k += n;
                maxcode[len] = code - 1;
                // More codes than this length can hold.
                if code > (1 << len) {
                    return None;
                }
            }
            code <<= 1;
        }
        Some(Self { maxcode, delta, vals: vals[..total].to_vec() })
    }

    fn decode(&self, bits: &mut Bits<'_>) -> Result<u8, ()> {
        let mut code = 0i32;
        for len in 1..=16 {
            code = (code << 1) | i32::from(bits.bit()?);
            if code <= self.maxcode[len] {
                let i = usize::try_from(code + self.delta[len]).map_err(|_| ())?;
                return self.vals.get(i).copied().ok_or(());
            }
        }
        Err(())
    }
}

/// One component's part in a scan.
#[derive(Debug, Clone)]
pub(crate) struct ScanComp {
    pub h: u8,
    pub v: u8,
    pub dc: Huff,
    pub ac: Huff,
}

/// What one scan must contain.
#[derive(Debug, Clone)]
pub(crate) struct ScanSpec {
    /// Blocks of one MCU, in order, as indices into `comps`.
    blocks: Vec<usize>,
    comps: Vec<ScanComp>,
    /// MCUs in the scan.
    pub mcus: u64,
    /// Largest magnitude category: 11 for 8-bit samples, 15 for 12-bit.
    max_dc: u8,
}

impl ScanSpec {
    /// `frame` is every component's `(h, v)` from SOF; `comps` the scan's
    /// own components (with their frame index).
    pub(crate) fn new(
        width: u16,
        height: u16,
        precision: u8,
        frame: &[(u8, u8)],
        comps: Vec<(usize, ScanComp)>,
    ) -> Option<Self> {
        let hmax = u64::from(frame.iter().map(|f| f.0).max()?);
        let vmax = u64::from(frame.iter().map(|f| f.1).max()?);
        if hmax == 0 || vmax == 0 || comps.is_empty() || width == 0 || height == 0 {
            return None;
        }
        let (w, h) = (u64::from(width), u64::from(height));
        let mut blocks = Vec::new();
        let mcus = if comps.len() == 1 {
            // A non-interleaved scan: one block per MCU, over that
            // component's own (subsampled) size.
            let c = &comps[0].1;
            blocks.push(0);
            let cw = (w * u64::from(c.h)).div_ceil(hmax);
            let ch = (h * u64::from(c.v)).div_ceil(vmax);
            cw.div_ceil(8) * ch.div_ceil(8)
        } else {
            for (i, (_, c)) in comps.iter().enumerate() {
                for _ in 0..u32::from(c.h) * u32::from(c.v) {
                    blocks.push(i);
                }
            }
            if blocks.len() > 10 {
                return None;
            }
            w.div_ceil(8 * hmax) * h.div_ceil(8 * vmax)
        };
        let comps = comps.into_iter().map(|(_, c)| c).collect();
        let max_dc = if precision > 8 { 15 } else { 11 };
        Some(Self { blocks, comps, mcus, max_dc })
    }

    fn mcu(&self, bits: &mut Bits<'_>) -> Result<(), ()> {
        for &b in &self.blocks {
            let c = &self.comps[b];
            let s = c.dc.decode(bits)?;
            if s > self.max_dc {
                return Err(());
            }
            bits.skip(s)?;
            let mut k = 1u32;
            while k < 64 {
                let rs = c.ac.decode(bits)?;
                let (r, s) = (u32::from(rs >> 4), rs & 15);
                if s == 0 {
                    if r == 15 {
                        k += 16;
                        continue;
                    }
                    break; // end of block
                }
                k += r;
                if k > 63 || s > self.max_dc - 1 {
                    return Err(());
                }
                bits.skip(s)?;
                k += 1;
            }
            if k > 64 {
                return Err(());
            }
        }
        Ok(())
    }
}

/// Bits of entropy-coded data with byte stuffing (`FF 00`) removed. Any
/// other `FF xx` ends the data.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    byte: u8,
    left: u8,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, byte: 0, left: 0 }
    }

    fn bit(&mut self) -> Result<u8, ()> {
        if self.left == 0 {
            let &b = self.data.get(self.pos).ok_or(())?;
            if b == 0xFF {
                if self.data.get(self.pos + 1) != Some(&0) {
                    return Err(());
                }
                self.pos += 1;
            }
            self.pos += 1;
            self.byte = b;
            self.left = 8;
        }
        self.left -= 1;
        Ok((self.byte >> self.left) & 1)
    }

    fn skip(&mut self, n: u8) -> Result<(), ()> {
        for _ in 0..n {
            self.bit()?;
        }
        Ok(())
    }

    /// Everything was used, apart from the padding bits of the last byte.
    fn at_end(&self) -> bool {
        self.pos >= self.data.len()
    }

    /// The unused bits of the last byte: `None` if there are none, else
    /// whether they're all ones (as the standard asks).
    fn padding_ones(&self) -> Option<bool> {
        (self.left > 0).then(|| {
            let mask = (1u8 << self.left) - 1;
            self.byte & mask == mask
        })
    }
}

/// Check a whole scan's entropy data (from just after the SOS header to the
/// marker that ends it, restart markers included). `restart` is the restart
/// interval in MCUs, 0 for none. On failure, returns the offset into `data`
/// where the data stops fitting.
///
/// Encoders fill the last byte of each interval with one-bits. Where an
/// image does that, an interval padded otherwise didn't end where its
/// encoder ended it, which catches most of the splices whose codes happen
/// to fall into step again.
pub(crate) fn verify_scan(data: &[u8], spec: &ScanSpec, restart: u16) -> Result<(), u64> {
    let mut pads = Pads::default();
    let r = verify_intervals(data, spec, restart, &mut pads);
    match (r, pads.first_other) {
        (Err(e), _) => Err(e),
        (Ok(()), Some(at)) if pads.ones > 0 => Err(at),
        (Ok(()), _) => Ok(()),
    }
}

#[derive(Default)]
struct Pads {
    /// Intervals padded with ones.
    ones: u64,
    /// The start of the first interval padded with anything else.
    first_other: Option<u64>,
}

fn verify_intervals(data: &[u8], spec: &ScanSpec, restart: u16, pads: &mut Pads) -> Result<(), u64> {
    let per = if restart == 0 { spec.mcus } else { u64::from(restart) };
    let mut left = spec.mcus;
    let mut start = 0usize;
    let mut next_rst = 0u8;
    while left > 0 {
        // This interval runs to the next marker.
        let end = next_marker(data, start).unwrap_or(data.len());
        let interval = &data[start..end];
        let n = per.min(left);
        let mut bits = Bits::new(interval);
        for _ in 0..n {
            if spec.mcu(&mut bits).is_err() {
                return Err((start + bits.pos) as u64);
            }
        }
        if !bits.at_end() {
            // MCUs ended early: what follows isn't this scan's data.
            return Err((start + bits.pos) as u64);
        }
        match bits.padding_ones() {
            Some(true) => pads.ones += 1,
            Some(false) if pads.first_other.is_none() => pads.first_other = Some(start as u64),
            _ => {}
        }
        left -= n;
        if left == 0 {
            return if end == data.len() { Ok(()) } else { Err(end as u64) };
        }
        // A restart marker must follow, in sequence.
        match data.get(end + 1) {
            Some(&m) if restart > 0 && m == 0xD0 + next_rst => {
                next_rst = (next_rst + 1) % 8;
                start = end + 2;
            }
            _ => return Err(end as u64),
        }
    }
    Ok(())
}

/// How far [`verify_from`] got.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Progress {
    /// The scan ended exactly at the end of the data.
    pub done: bool,
    /// Where the data stops fitting: the end of the data when `done`, or
    /// when it ran out part-way through an interval that fit so far.
    pub at: u64,
    /// Restart intervals that fit completely, each ended by its marker in
    /// sequence (or, for the last one, by the end of the data).
    pub intervals: u64,
    /// Offsets of the restart markers passed, in order.
    pub rsts: Vec<u64>,
    /// Intervals padded with one-bits, and with anything else.
    pub pads_ones: u64,
    pub pads_other: u64,
}

/// Check entropy data that starts at the beginning of a restart interval
/// part-way through a scan: the interval whose marker must be
/// `0xD0 + next_rst`, with `mcus_left` MCUs still to come in the scan.
/// With `ones`, an interval padded with anything but one-bits doesn't fit
/// (the encoder pads with ones). Unlike [`verify_scan`] this needn't reach
/// the end of the scan: it reports how far the data fits, for joining a
/// photo's pieces one seam at a time. With `stop_after`, it stops once
/// that many intervals and their markers fit.
pub(crate) fn verify_from(
    data: &[u8],
    spec: &ScanSpec,
    restart: u16,
    next_rst: u8,
    mcus_left: u64,
    ones: bool,
    stop_after: Option<u64>,
) -> Progress {
    let mut p = Progress::default();
    let per = if restart == 0 { spec.mcus } else { u64::from(restart) };
    let mut left = mcus_left;
    let mut start = 0usize;
    let mut next_rst = next_rst % 8;
    while left > 0 {
        let end = next_marker(data, start).unwrap_or(data.len());
        let n = per.min(left);
        let mut bits = Bits::new(&data[start..end]);
        for _ in 0..n {
            if spec.mcu(&mut bits).is_err() {
                p.at = (start + bits.pos) as u64;
                return p;
            }
        }
        if !bits.at_end() {
            p.at = (start + bits.pos) as u64;
            return p;
        }
        match bits.padding_ones() {
            Some(true) => p.pads_ones += 1,
            Some(false) if ones => {
                p.at = start as u64;
                return p;
            }
            Some(false) => p.pads_other += 1,
            None => {}
        }
        left -= n;
        p.intervals += 1;
        if left == 0 {
            p.done = end == data.len();
            p.at = end as u64;
            return p;
        }
        match data.get(end + 1) {
            Some(&m) if restart > 0 && m == 0xD0 + next_rst => {
                p.rsts.push(end as u64);
                next_rst = (next_rst + 1) % 8;
                start = end + 2;
                if stop_after == Some(p.intervals) {
                    p.at = start as u64;
                    return p;
                }
            }
            _ => {
                p.at = end as u64;
                return p;
            }
        }
    }
    p.at = start as u64;
    p
}

/// Offset of the next `FF xx` marker (not stuffing or fill) at or after `from`.
fn next_marker(data: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 1 < data.len() {
        if data[i] == 0xFF {
            match data[i + 1] {
                0x00 => i += 2,
                0xFF => i += 1,
                _ => return Some(i),
            }
        } else {
            i += 1;
        }
    }
    None
}
