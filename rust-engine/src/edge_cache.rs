//! Per-store memoization for symmetric swept edges and vias without pending
//! holes. Attachment, direction and path-history tests stay in the caller.
use crate::budget::WorkBudget;
use crate::model::{Failure, Point, ViaKind};
use std::cell::{Cell, OnceCell};
use std::hash::{Hash, Hasher};

#[derive(Debug, Default)]
pub(crate) struct EdgeCache {
    generation: u32,
    edges: Table<EdgeKey, bool>,
    vias: Table<ViaKey, Option<(i64, i64)>>,
}

type Table<K, V> = OnceCell<Box<[Cell<Option<Entry<K, V>>>]>>;

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
struct EdgeKey {
    a: u64,
    b: u64,
    net: u32,
    layer: u8,
}

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
struct ViaKey {
    at: u64,
    net: u32,
    start: u8,
    end: u8,
    kind: ViaKind,
}

#[derive(Clone, Copy, Debug)]
struct Entry<K, V> {
    key: K,
    generation: u32,
    units: u32,
    generated: bool,
    value: V,
}

// Most queries lie in the admitted coordinate range. An outlying probe must
// run the full check rather than aliasing a packed point.
#[inline]
fn compact(p: Point) -> Option<u64> {
    Some((i32::try_from(p[0]).ok()? as u64) << 32 | i32::try_from(p[1]).ok()? as u32 as u64)
}

impl EdgeCache {
    /// All insertions, removals, splits and their undo operations go
    /// through the store's raw mutations. Never roll this stamp back.
    pub(crate) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.edges.take();
            self.vias.take();
        }
    }

    #[inline]
    fn lookup<K: Copy + Eq + Hash, V: Copy>(
        &self,
        table: &Table<K, V>,
        capacity: usize,
        key: K,
        work: &WorkBudget,
        generated: &Cell<bool>,
        check: impl FnOnce() -> Result<V, Failure>,
    ) -> Result<V, Failure> {
        if work.limits().max_search_entries == 0 {
            return check();
        }
        let entries = table.get_or_init(|| {
            let size = 1 << work.limits().max_search_entries.min(capacity).ilog2();
            vec![Cell::new(None); size].into_boxed_slice()
        });
        let mut hash = rustc_hash::FxHasher::default();
        key.hash(&mut hash);
        let slot = &entries[hash.finish() as usize & (entries.len() - 1)];
        if let Some(entry) = slot.get() {
            if entry.generation == self.generation
                && entry.key == key
                && work.try_replay(u64::from(entry.units))
            {
                generated.set(entry.generated);
                return Ok(entry.value);
            }
        }
        let start = work.used();
        let value = check()?;
        if let Ok(units) = u32::try_from(work.used() - start) {
            slot.set(Some(Entry {
                key,
                generation: self.generation,
                units,
                generated: generated.get(),
                value,
            }));
        }
        Ok(value)
    }

    #[inline]
    pub(crate) fn query(
        &self,
        net: u32,
        layer: usize,
        a: Point,
        b: Point,
        work: &WorkBudget,
        generated: &Cell<bool>,
        check: impl FnOnce() -> Result<bool, Failure>,
    ) -> Result<bool, Failure> {
        let (Some(a), Some(b), Ok(layer)) = (compact(a), compact(b), u8::try_from(layer)) else {
            return check();
        };
        let key = EdgeKey {
            a: a.min(b),
            b: a.max(b),
            net,
            layer,
        };
        self.lookup(&self.edges, 4096, key, work, generated, check)
    }

    #[inline]
    pub(crate) fn via(
        &self,
        net: u32,
        at: Point,
        span: (usize, usize),
        kind: ViaKind,
        work: &WorkBudget,
        generated: &Cell<bool>,
        check: impl FnOnce() -> Result<Option<(i64, i64)>, Failure>,
    ) -> Result<Option<(i64, i64)>, Failure> {
        let (Some(at), Ok(start), Ok(end)) =
            (compact(at), u8::try_from(span.0), u8::try_from(span.1))
        else {
            return check();
        };
        self.lookup(
            &self.vias,
            2048,
            ViaKey {
                at,
                net,
                start,
                end,
                kind,
            },
            work,
            generated,
            check,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Track;
    use crate::model::{Limits, Status};
    use crate::state::CopperStore;

    #[test]
    fn via_replay_checks_span_kind_generation_and_control_boundaries() {
        use crate::budget::RouteControl;
        use std::time::{Duration, Instant};
        let mut cache = EdgeCache::default();
        let blocked = Cell::new(false);
        let work = WorkBudget::new(Limits::default());
        let at = [11, -53];
        let calc = |c: &EdgeCache, span, kind, value| {
            c.via(4, at, span, kind, &work, &blocked, || {
                work.charge(5)?;
                Ok(value)
            })
            .unwrap()
        };
        let dims = Some((7, 3));
        assert_eq!(calc(&cache, (0, 1), ViaKind::Micro, dims), dims);
        assert_eq!(calc(&cache, (0, 1), ViaKind::Micro, None), dims);
        assert_eq!(work.used(), 10);
        assert_eq!(calc(&cache, (0, 1), ViaKind::BlindBuried, None), None);
        assert_eq!(calc(&cache, (1, 2), ViaKind::BlindBuried, dims), dims);
        cache.invalidate();
        assert_eq!(calc(&cache, (1, 2), ViaKind::BlindBuried, None), None);
        let control = RouteControl {
            deadline: Instant::now() + Duration::from_secs(60),
            cancelled: || true,
        };
        let cancelling = WorkBudget::with_control(Limits::default(), Some(control));
        let err = cache
            .via(
                4,
                at,
                (1, 2),
                ViaKind::BlindBuried,
                &cancelling,
                &blocked,
                || {
                    cancelling.charge(5)?;
                    Ok(dims)
                },
            )
            .unwrap_err();
        assert_eq!(err.status, Status::Cancelled);
    }

    #[test]
    fn reverse_edge_replays_cost_and_blocker_but_partial_budget_runs_original_charges() {
        let work = WorkBudget::new(Limits {
            max_work: 12,
            ..Limits::default()
        });
        let cache = EdgeCache::default();
        let blocked = Cell::new(false);
        let (a, b) = ([7, 4], [7, -9]);
        let check = || {
            work.charge(2)?;
            work.charge(3)?;
            blocked.set(true);
            Ok(false)
        };
        assert!(!cache.query(2, 1, a, b, &work, &blocked, check).unwrap());
        blocked.set(false);
        assert!(!cache
            .query(2, 1, b, a, &work, &blocked, || unreachable!())
            .unwrap());
        assert!(blocked.get());
        assert_eq!(work.used(), 10);
        let failure = cache.query(2, 1, a, b, &work, &blocked, check).unwrap_err();
        assert_eq!(failure.status, Status::WorkExhausted);
        assert_eq!(failure.work_used, 12);
    }

    #[test]
    fn copper_addition_and_undo_each_invalidate_queries() {
        let mut store = CopperStore::new(vec![], Default::default(), &"a".repeat(64), 0);
        let work = WorkBudget::new(Limits::default());
        let blocked = Cell::new(false);
        let query = |c: &CopperStore, legal| {
            c.edge_cache
                .query(2, 0, [0, 0], [5, 0], &work, &blocked, || Ok(legal))
                .unwrap()
        };
        assert!(query(&store, true));
        store.begin(&work).unwrap();
        store
            .insert(
                Track {
                    id: String::new(),
                    net: 1,
                    start: [2, -1],
                    end: [2, 1],
                    width_nm: 1,
                    locked: false,
                    layer: "F.Cu".to_owned(),
                },
                &work,
            )
            .unwrap();
        assert!(!query(&store, false));
        store.rollback();
        assert!(query(&store, true));
    }
}
