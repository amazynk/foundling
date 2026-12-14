//! Search only the unused tail of one preallocated video. The active
//! recording must have a complete, independently determined end.

use crate::{
    Carved, CarvedFile, Category, Check, FileCheck, Format, Reader, SearchSpace, check_file, formats, rebuild,
};
use foundling_block::BlockSource;
use std::ops::ControlFlow;

pub fn recording_tail(
    src: &dyn BlockSource,
    space: &SearchSpace,
    format: &dyn Format,
    valid: u64,
    budget: &mut u64,
    out: &mut Vec<CarvedFile>,
    poll: &mut dyn FnMut() -> ControlFlow<()>,
) -> ControlFlow<()> {
    let active = SearchSpace::chain(space.extents(0, valid.min(space.len())).iter().map(|x| x.offset..x.end()));
    let reader = Reader::new(src, &active);
    // Most recordings have no spare space. Walk the outer box headers
    // first, before checking every sample of a potentially long movie.
    if valid == space.len() {
        let end = match format.name() {
            "iso-bmff" => formats::bmff::top_boxes(&reader, 0).1,
            "riff" => u64::from(reader.u32le(4).unwrap_or_default()) + 8,
            _ => 0,
        };
        if space.len().saturating_sub(end) < 1024 {
            return ControlFlow::Continue(());
        }
    }
    let FileCheck::Parsed(current) = check_file(format, &reader) else { return ControlFlow::Continue(()) };
    if current.category != Category::Video
        || !matches!(current.check, Check::Verified | Check::StructureOk)
        || current.end_uncertain
        || current.len > valid
        || reader.first_missing(&active.extents(0, current.len)).is_some()
    {
        return ControlFlow::Continue(());
    }
    let Some(start) = current.len.checked_next_multiple_of(512) else { return ControlFlow::Continue(()) };
    let n = space.len().saturating_sub(start).min(256 << 20).min(*budget);
    if n < 1024 {
        return ControlFlow::Continue(());
    }
    *budget -= n;
    let tail = SearchSpace::chain(space.extents(start, n).iter().map(|x| x.offset..x.end()));
    let r = Reader::new(src, &tail);
    let mut at = 0;
    let mut tries = 64;
    let mut next_poll = 0;
    while at + 32 <= n && tries > 0 {
        if at >= next_poll {
            poll()?;
            next_poll = at + (1 << 20);
        }
        let Some(h) = r.array::<32>(at) else { break };
        let mut result = None;
        if &h[4..8] == b"mdat" {
            tries -= 1;
            if let Some(len) = rebuild::orphan_media(&r, at) {
                result = Some(Carved::new(len, "mp4", Category::Video, Check::DecodeFailed));
            }
        } else if &h[4..8] == b"ftyp" || h.starts_with(b"RIFF") || h.starts_with(&[0x30, 0x26, 0xb2, 0x75]) {
            tries -= 1;
            if let Some(f) =
                formats::all().iter().find(|f| matches!(f.name(), "iso-bmff" | "riff" | "asf") && f.matches(&h))
            {
                result = f.carve(&r, at).filter(|c| {
                    c.category == Category::Video
                        && !c.end_uncertain
                        && matches!(c.check, Check::StructureOk | Check::Verified)
                });
            }
        }
        if let Some(carved) = result.filter(|c| c.len > 0 && c.len <= n - at)
            && let Some(offset) = tail.to_physical(at)
        {
            let extents = tail.extents(at, carved.len);
            if r.first_missing(&extents).is_none() {
                at += carved.len.next_multiple_of(512);
                out.push(CarvedFile { format: "video-slack", offset, extents, carved, fragments: 1 });
                continue;
            }
        }
        at += 512;
    }
    ControlFlow::Continue(())
}
