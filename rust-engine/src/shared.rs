//! A few large, deterministic computations common to strategies on one
//! BoardModel. The mutex protects only the directory. Unrelated requests
//! can run concurrently, including calls into the device.
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) type Slot<V> = Arc<OnceLock<Option<V>>>;

struct Entry<K, V> {
    key: K,
    cost: usize,
    slot: Slot<V>,
}

pub(crate) struct Directory<K, V>(Mutex<Vec<Entry<K, V>>>);

impl<K, V> Default for Directory<K, V> {
    fn default() -> Self {
        Self(Mutex::new(Vec::new()))
    }
}

impl<K: Eq, V> Directory<K, V> {
    /// Compare the complete key. No eviction or cross-board reuse.
    /// A full directory leaves the ordinary per-strategy path available.
    pub(crate) fn slot(&self, key: K, cost: usize, limit: usize) -> Option<Slot<V>> {
        if cost > limit {
            return None;
        }
        let mut entries = self.0.lock().ok()?;
        if let Some(hit) = entries.iter().find(|e| e.key == key) {
            return Some(Arc::clone(&hit.slot));
        }
        if entries.len() >= 24 || entries.iter().map(|e| e.cost).sum::<usize>() > limit - cost {
            return None;
        }
        let slot = Arc::new(OnceLock::new());
        entries.push(Entry {
            key,
            cost,
            slot: Arc::clone(&slot),
        });
        Some(slot)
    }
}

#[test]
fn concurrent_readers_share_one_result_even_at_capacity() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let cache = Directory::default();
    let builds = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                let slot = cache.slot(7, 4, 4).unwrap();
                assert_eq!(
                    *slot.get_or_init(|| Some(builds.fetch_add(1, Ordering::Relaxed))),
                    Some(0)
                );
            });
        }
    });
    assert_eq!(builds.into_inner(), 1);
    assert!(cache.slot(8, 1, 4).is_none());
    assert!(cache.slot(7, 4, 3).is_none());
    assert!(cache.slot(8, 1, 5).unwrap().get().is_none());
}
