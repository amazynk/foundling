//! Making thumbnails for the results grid.
//!
//! A large photo takes a few hundred milliseconds to decode, and the window
//! asks for every card that scrolls into view. So thumbnails are made on
//! several threads, newest request first: after a fast scroll, the cards on
//! screen now come before the ones scrolled past.

use std::sync::{Arc, Condvar, Mutex};

use foundling_api::{Event, FactLabel, ItemId, Message, PictureSource, Preview, Thumbnail};

use crate::control::lock;
use crate::job::Results;

#[derive(Debug, Default)]
struct Queue {
    waiting: Vec<(ItemId, u32)>,
    closed: bool,
}

#[derive(Debug, Default)]
struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    stats: Mutex<Stats>,
}

/// How thumbnails are going, for the log.
#[derive(Debug, Default)]
struct Stats {
    made: u64,
    /// No picture (not a picture, or it doesn't decode); text or facts may
    /// still have been sent.
    none: u64,
    /// Asked for an item that isn't known (any more).
    unknown: u64,
    total: std::time::Duration,
    slowest: std::time::Duration,
}

/// Thumbnails taking longer than this are logged one by one.
const SLOW_THUMB: std::time::Duration = std::time::Duration::from_secs(2);

/// The thumbnail threads. Dropping it lets them finish and exit.
#[derive(Debug)]
pub struct Thumbnailer {
    shared: Arc<Shared>,
}

impl Thumbnailer {
    pub fn start(results: Arc<Mutex<Results>>, events: std::sync::mpsc::Sender<Event>) -> Self {
        // Leave a core for the search and the window.
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get().saturating_sub(1)).clamp(1, 4);
        Self::with_threads(threads, results, events)
    }

    fn with_threads(threads: usize, results: Arc<Mutex<Results>>, events: std::sync::mpsc::Sender<Event>) -> Self {
        let shared = Arc::new(Shared::default());
        for _ in 0..threads {
            let (shared, results, events) = (shared.clone(), results.clone(), events.clone());
            std::thread::spawn(move || work(&shared, &results, &events));
        }
        Self { shared }
    }

    pub fn request(&self, item: ItemId, max_side: u32) {
        let mut q = lock(&self.shared.queue);
        // Asked again: move it to the front.
        q.waiting.retain(|(i, _)| *i != item);
        q.waiting.push((item, max_side));
        drop(q);
        self.shared.ready.notify_one();
    }
}

impl Drop for Thumbnailer {
    fn drop(&mut self) {
        lock(&self.shared.queue).closed = true;
        self.shared.ready.notify_all();
    }
}

fn work(shared: &Shared, results: &Mutex<Results>, events: &std::sync::mpsc::Sender<Event>) {
    loop {
        let (item, max_side) = {
            let mut q = lock(&shared.queue);
            loop {
                if q.closed {
                    return;
                }
                if let Some(next) = q.waiting.pop() {
                    break next;
                }
                q = shared.ready.wait(q).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let Some((src, entry)) = lock(results).lookup(item) else {
            lock(&shared.stats).unknown += 1;
            log::debug!("thumbnail for unknown item {}", item.0);
            continue;
        };
        let t0 = std::time::Instant::now();
        let preview = foundling_preview::preview(&*src, &entry, max_side);
        let took = t0.elapsed();
        let (thumb, extra) = match preview {
            Some(p) => {
                let picture = p.source.map(|s| match s {
                    foundling_preview::PictureSource::Image => PictureSource::Image,
                    foundling_preview::PictureSource::VideoFrame => PictureSource::VideoFrame,
                    foundling_preview::PictureSource::Embedded => PictureSource::Embedded,
                    foundling_preview::PictureSource::Page => PictureSource::Page,
                });
                // A photo's own picture says it all; anything else has text or facts to add.
                let facts = facts(p.facts);
                let note = p.note.map(|n| {
                    if n != foundling_preview::VIDEO_NOTE {
                        log::warn!("preview note without a message: {n:?}");
                    }
                    Message::VideoNoPicture
                });
                let extra = (p.text.is_some() || !facts.is_empty() || note.is_some()).then_some(Preview {
                    item,
                    picture,
                    text: p.text,
                    damaged: p.damaged,
                    facts,
                    note,
                });
                (p.thumb, extra)
            }
            None => (None, None),
        };
        {
            let mut st = lock(&shared.stats);
            if thumb.is_some() {
                st.made += 1;
            } else {
                st.none += 1;
            }
            st.total += took;
            st.slowest = st.slowest.max(took);
            let n = st.made + st.none;
            if n.is_multiple_of(100) {
                log::info!(
                    "thumbnails: {} made, {} without a preview, {} unknown items; average {} ms, slowest {} ms",
                    st.made,
                    st.none,
                    st.unknown,
                    st.total.as_millis() / u128::from(n),
                    st.slowest.as_millis()
                );
            }
        }
        if took >= SLOW_THUMB {
            log::info!("slow thumbnail: item {} ({} bytes) took {} ms", item.0, entry.size, took.as_millis());
        }
        if thumb.is_none() && extra.is_none() {
            log::debug!("no preview for item {} ({} bytes, {:?})", item.0, entry.size, entry.recoverability);
        }
        let no_thumb = thumb.is_none();
        if let Some(t) = thumb {
            let thumb = Thumbnail {
                item,
                width: t.width,
                height: t.height,
                rgba: t.rgba,
                damaged_from_row: t.damaged_from_row,
            };
            if events.send(Event::Thumbnail(thumb)).is_err() {
                return;
            }
        }
        if let Some(p) = extra {
            if events.send(Event::Preview(p)).is_err() {
                return;
            }
        } else if no_thumb && max_side > 256 {
            let empty = Preview { item, picture: None, text: None, damaged: false, facts: Vec::new(), note: None };
            if events.send(Event::Preview(empty)).is_err() {
                return;
            }
        }
    }
}

/// The facts a preview read, with their labels for the window. A label it
/// doesn't know is logged and left out.
fn facts(facts: Vec<(String, String)>) -> Vec<(FactLabel, String)> {
    facts
        .into_iter()
        .filter_map(|(k, v)| match FactLabel::from_english(&k) {
            Some(l) => Some((l, v)),
            None => {
                log::warn!("preview fact {k:?} has no label for the window; left out");
                None
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_request_first_and_repeats_move_to_the_front() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let t = Thumbnailer::with_threads(0, Arc::default(), tx);
        for i in [1, 2, 3, 1] {
            t.request(ItemId(i), 256);
        }
        let order: Vec<u32> = lock(&t.shared.queue).waiting.iter().rev().map(|(i, _)| i.0).collect();
        assert_eq!(order, [1, 3, 2]);
    }
}
