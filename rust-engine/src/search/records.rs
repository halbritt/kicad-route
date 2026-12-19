//! Costs, settlement and predecessor links describe the same search key.
//! Keep one hash table per direction. A separate dense arena avoids copying
//! large path edges on every rehash. Admission still counts each logical
//! entry independently, including roots which do not have predecessors.
use rustc_hash::FxHashMap;
use std::hash::Hash;

const ROOT: u32 = u32::MAX;

struct Record {
    cost: u64,
    parent: u32,
    settled: bool,
}

/// Stored roots and arrivals are on the board. A speculative probe
/// can leave it, in which case it must miss rather than alias a key.
pub(super) trait Key: Copy {
    type Index: Eq + Hash;
    fn index(self) -> Option<Self::Index>;
}

#[cfg(test)]
impl Key for i32 {
    type Index = Self;
    fn index(self) -> Option<Self> {
        Some(self)
    }
}
impl Key for super::State {
    type Index = Self;
    fn index(self) -> Option<Self> {
        Some(self)
    }
}
pub(super) struct Records<K: Key, P> {
    records: FxHashMap<K::Index, Record>,
    parents: Vec<P>,
    settled: usize,
}

impl<K: Key, P> Records<K, P> {
    pub fn new() -> Self {
        Self {
            records: FxHashMap::default(),
            parents: Vec::new(),
            settled: 0,
        }
    }
    pub fn len(&self) -> usize {
        self.records.len()
    }
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
    pub fn parents(&self) -> usize {
        self.parents.len()
    }
    pub fn settled(&self) -> usize {
        self.settled
    }
    pub fn contains_key(&self, key: &K) -> bool {
        key.index().is_some_and(|k| self.records.contains_key(&k))
    }
    pub fn get(&self, key: &K) -> Option<&u64> {
        self.records.get(&key.index()?).map(|r| &r.cost)
    }
    pub fn parent(&self, key: &K) -> Option<&P> {
        self.parents
            .get(self.records.get(&key.index()?)?.parent as usize)
    }
    pub fn add_root(&mut self, key: K) {
        self.records.insert(
            key.index().expect("admitted root"),
            Record {
                cost: 0,
                parent: ROOT,
                settled: false,
            },
        );
    }
    pub fn pending(&self, key: &K, cost: u64) -> bool {
        key.index()
            .and_then(|k| self.records.get(&k))
            .is_some_and(|r| !r.settled && r.cost == cost)
    }
    pub fn settle(&mut self, key: &K, cost: u64) -> bool {
        let Some(r) = key.index().and_then(|k| self.records.get_mut(&k)) else {
            return false;
        };
        if r.settled || r.cost != cost {
            return false;
        }
        r.settled = true;
        self.settled += 1;
        true
    }
    /// Additional queue, cost and parent entries for an improvement.
    /// Reverse seeds may lower an existing cost without reopening the key.
    #[inline]
    pub fn extra(&self, key: &K, cost: u64, seed: bool) -> Option<usize> {
        match key.index().and_then(|k| self.records.get(&k)) {
            None => Some(3),
            Some(r) if r.cost <= cost || (!seed && r.settled) => None,
            Some(r) => Some(1 + usize::from(r.parent == ROOT)),
        }
    }
    #[inline]
    pub fn update(&mut self, key: K, cost: u64, parent: P) -> bool {
        let previous = self.records.len();
        let r = self
            .records
            .entry(key.index().expect("legal arrival within board bounds"))
            .or_insert(Record {
                cost,
                parent: ROOT,
                settled: false,
            });
        r.cost = cost;
        if r.parent == ROOT {
            // The search storage ceiling is below u32::MAX.
            r.parent = self.parents.len() as u32;
            self.parents.push(parent);
        } else {
            self.parents[r.parent as usize] = parent;
        }
        self.records.len() != previous
    }
}

/// A position normally settles once. Keep an ordered list only if
/// incomparable path histories or later improvements bring it back.
pub(super) enum History<T> {
    One(T),
    Several(Vec<T>),
}
impl<T: Copy> History<T> {
    pub(super) fn as_slice(&self) -> &[T] {
        match self {
            Self::One(v) => std::slice::from_ref(v),
            Self::Several(entries) => entries,
        }
    }
    pub(super) fn push(&mut self, entry: T) {
        match self {
            Self::One(first) => *self = Self::Several(vec![*first, entry]),
            Self::Several(entries) => entries.push(entry),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_position_keeps_history_and_comparison_order() {
        let mut visits = History::One(3);
        assert_eq!(visits.as_slice(), [3]);
        for visit in [2, 3, 1] {
            visits.push(visit);
        }
        assert_eq!(visits.as_slice(), [3, 2, 3, 1]);
    }

    #[test]
    fn keep_logical_storage_and_settlement_on_replacement_and_stale_pop() {
        let mut index = Records::new();
        index.add_root(7);
        assert_eq!(index.parent(&7), None);
        assert_eq!(index.extra(&2, 31, false), Some(3));
        assert!(index.update(2, 31, 7));
        assert_eq!(index.extra(&2, 29, false), Some(1));
        assert!(!index.update(2, 29, 3));
        assert_eq!(index.parent(&2), Some(&3));
        assert_eq!((index.len(), index.parents()), (2, 1));
        assert!(!index.settle(&2, 31));
        assert!(index.pending(&2, 29));
        assert!(index.settle(&2, 29));
        assert_eq!(index.extra(&2, 18, false), None);
        assert_eq!(index.extra(&2, 18, true), Some(1));
        index.update(2, 18, 4);
        assert!(!index.pending(&2, 18));
        assert_eq!(index.settled(), 1);
        assert_eq!(index.parents(), 1);
    }
}
