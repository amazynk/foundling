//! ZIP containers (Office Open XML, OpenDocument): the member list from the
//! central directory, or, when that's damaged or missing (a carved file
//! cut short), from walking the local headers. Stored and deflated members
//! only, each inflated to at most [`INFLATE_MAX`] bytes.

use crate::ctx::{Ctx, INFLATE_MAX, find, inflate, le16, le32};

const LOCAL: &[u8; 4] = b"PK\x03\x04";
const CENTRAL: &[u8; 4] = b"PK\x01\x02";
const END: &[u8; 4] = b"PK\x05\x06";
/// Largest central directory read.
const CD_MAX: u64 = 4 << 20;
/// Most members listed.
const MEMBERS_MAX: usize = 5000;

#[derive(Debug, Clone)]
pub(crate) struct Member {
    pub name: String,
    method: u16,
    /// Compressed size, when known.
    comp: Option<u64>,
    local: u64,
}

/// The members of the ZIP file, central directory first.
pub(crate) fn members(ctx: &Ctx<'_>) -> Vec<Member> {
    let m = central(ctx).unwrap_or_default();
    if !m.is_empty() { m } else { walk_local(ctx) }
}

fn central(ctx: &Ctx<'_>) -> Option<Vec<Member>> {
    let size = ctx.size();
    let tail_len = size.min(65_557);
    let tail = ctx.head(size - tail_len, tail_len as usize);
    let mut at = None;
    let mut from = 0;
    while let Some(p) = find(&tail, END, from) {
        at = Some(p);
        from = p + 1;
    }
    let e = &tail[at?..];
    let cd_size = u64::from(le32(e, 12)?);
    let cd_off = u64::from(le32(e, 16)?);
    if cd_size == 0 || cd_size > CD_MAX || cd_off.checked_add(cd_size)? > size {
        return None;
    }
    let cd = ctx.head(cd_off, cd_size as usize);
    let mut out = Vec::new();
    let mut p = 0usize;
    while out.len() < MEMBERS_MAX && cd.get(p..p + 4) == Some(CENTRAL) && ctx.step() {
        let method = le16(&cd, p + 10)?;
        let comp = le32(&cd, p + 20)?;
        let n = usize::from(le16(&cd, p + 28)?);
        let extra = usize::from(le16(&cd, p + 30)?);
        let comment = usize::from(le16(&cd, p + 32)?);
        let local = le32(&cd, p + 42)?;
        let Some(name) = cd.get(p + 46..p + 46 + n) else { break };
        out.push(Member {
            name: String::from_utf8_lossy(name).into_owned(),
            method,
            // Zip64 sizes: found from the local header instead.
            comp: (comp != u32::MAX).then_some(u64::from(comp)),
            local: u64::from(local),
        });
        p += 46 + n + extra + comment;
    }
    Some(out)
}

fn walk_local(ctx: &Ctx<'_>) -> Vec<Member> {
    let mut out = Vec::new();
    let mut off = 0u64;
    while out.len() < MEMBERS_MAX && ctx.step() {
        let Some(h) = ctx.bytes(off, 30) else { break };
        if &h[..4] != LOCAL {
            break;
        }
        let (Some(flags), Some(method), Some(comp), Some(n), Some(extra)) =
            (le16(&h, 6), le16(&h, 8), le32(&h, 18), le16(&h, 26), le16(&h, 28))
        else {
            break;
        };
        let Some(name) = ctx.bytes(off + 30, usize::from(n)) else { break };
        let data = off + 30 + u64::from(n) + u64::from(extra);
        let comp = if flags & 8 != 0 && comp == 0 || comp == u32::MAX { None } else { Some(u64::from(comp)) };
        let len = comp.or_else(|| next_header(ctx, data).map(|e| e - data));
        out.push(Member { name: String::from_utf8_lossy(&name).into_owned(), method, comp: len, local: off });
        match len {
            Some(l) => off = data.saturating_add(l),
            None => break,
        }
        // Skip a data descriptor.
        if let Some(d) = ctx.bytes(off, 4)
            && d == *b"PK\x07\x08"
        {
            off += 16;
        }
    }
    out
}

/// The offset of the next local or central header after `from` (for
/// members whose size is only in a data descriptor).
fn next_header(ctx: &Ctx<'_>, from: u64) -> Option<u64> {
    const STEP: usize = 64 << 10;
    let mut off = from;
    for _ in 0..(INFLATE_MAX / STEP) {
        let d = ctx.head(off, STEP + 3);
        if d.len() < 4 {
            return None;
        }
        let a = find(&d, LOCAL, 0);
        let b = find(&d, CENTRAL, 0);
        if let Some(p) = [a, b].into_iter().flatten().min() {
            let mut end = off + p as u64;
            // The data descriptor before it isn't data.
            if end >= from + 16
                && let Some(dd) = ctx.bytes(end - 16, 4)
                && dd == *b"PK\x07\x08"
            {
                end -= 16;
            }
            return Some(end);
        }
        if d.len() < STEP + 3 {
            return None;
        }
        off += STEP as u64;
    }
    None
}

/// A member's contents, at most `cap` bytes, cut where the data stops
/// being readable; and whether it is complete.
pub(crate) fn read(ctx: &Ctx<'_>, m: &Member, cap: usize) -> Option<(Vec<u8>, bool)> {
    let h = ctx.bytes(m.local, 30)?;
    if &h[..4] != LOCAL {
        return None;
    }
    let data = m.local + 30 + u64::from(le16(&h, 26)?) + u64::from(le16(&h, 28)?);
    let comp = match m.comp {
        Some(c) => c,
        None => next_header(ctx, data).map(|e| e - data)?,
    };
    let cap = cap.min(INFLATE_MAX);
    match m.method {
        0 => {
            let want = comp.min(cap as u64) as usize;
            let d = ctx.head(data, want);
            let whole = d.len() as u64 == comp;
            Some((d, whole))
        }
        8 => {
            let want = comp.min(INFLATE_MAX as u64) as usize;
            let raw = ctx.head(data, want);
            let (out, ok) = inflate(&raw, false, cap);
            Some((out, ok))
        }
        _ => None,
    }
}
