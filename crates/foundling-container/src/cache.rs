//! A small byte-budgeted cache for decoded chunks and mapping tables, so
//! sequential reads decode each compressed chunk (or load each table) once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use foundling_block::ReadError;

#[derive(Debug)]
pub(crate) struct Cache {
    budget: usize,
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    map: HashMap<u64, (Arc<[u8]>, u64)>,
    bytes: usize,
    tick: u64,
}

impl Cache {
    /// A cache holding up to `budget` bytes.
    pub fn new(budget: usize) -> Self {
        Self { budget, inner: Mutex::new(Inner::default()) }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The bytes for `key`, made by `make` if they aren't cached. A failure
    /// isn't cached: a retry reads again.
    pub fn get_or(&self, key: u64, make: impl FnOnce() -> Result<Vec<u8>, ReadError>) -> Result<Arc<[u8]>, ReadError> {
        {
            let mut g = self.lock();
            g.tick += 1;
            let tick = g.tick;
            if let Some((data, t)) = g.map.get_mut(&key) {
                *t = tick;
                return Ok(data.clone());
            }
        }
        let data: Arc<[u8]> = make()?.into();
        let mut g = self.lock();
        g.tick += 1;
        let tick = g.tick;
        if data.len() <= self.budget {
            g.bytes += data.len();
            if let Some((old, _)) = g.map.insert(key, (data.clone(), tick)) {
                g.bytes -= old.len();
            }
            while g.bytes > self.budget {
                let Some((&oldest, _)) = g.map.iter().min_by_key(|(_, (_, t))| *t) else { break };
                if let Some((old, _)) = g.map.remove(&oldest) {
                    g.bytes -= old.len();
                }
            }
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_least_recently_used() {
        let c = Cache::new(10);
        let mut made = 0;
        for k in [1u64, 2, 1, 3, 1, 2] {
            c.get_or(k, || {
                made += 1;
                Ok(vec![k as u8; 4])
            })
            .unwrap_or_else(|_| Arc::from(vec![]));
        }
        // 1 and 2 fit; 3 pushes out 2 (1 was used more recently); then 2 again.
        assert_eq!(made, 4);
    }
}
