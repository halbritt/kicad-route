//! Index narrow track probes while a congestion history has the same keys.
//! Prices are read by the caller, so changing a price needs no rebuild.
use crate::{budget::WorkBudget, model::Failure};
use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use std::sync::{
    atomic::{AtomicU32, Ordering::Relaxed},
    OnceLock,
};

type Key = (u8, i64, i64);

#[derive(Default, Debug)]
pub(super) struct Rows {
    keys: BTreeSet<Key>,
    queries: AtomicU32,
    columns: OnceLock<Option<Columns>>,
}

impl Clone for Rows {
    fn clone(&self) -> Self {
        Self {
            keys: self.keys.clone(),
            ..Self::default()
        }
    }
}

impl Rows {
    #[cfg(test)]
    pub(super) fn keys(&self) -> &BTreeSet<Key> {
        &self.keys
    }

    pub(super) fn edit(&mut self) -> &mut BTreeSet<Key> {
        *self.queries.get_mut() = 0;
        self.columns.take();
        &mut self.keys
    }

    fn index(&self, work: &WorkBudget) -> Option<&Columns> {
        if let Some(columns) = self.columns.get() {
            return columns.as_ref();
        }
        let count = self.keys.len();
        if count < 16 || count > work.limits().max_search_entries {
            return None;
        }
        // Amortize the ordered walk across repeated probes. Races only
        // affect when we build. The set is immutable during a probe.
        let probes = self.queries.load(Relaxed);
        if probes < (count / 16) as u32 {
            self.queries.store(probes + 1, Relaxed);
            return None;
        }
        self.columns
            .get_or_init(|| Columns::build(&self.keys))
            .as_ref()
    }

    pub(super) fn clear(
        &self,
        work: &WorkBudget,
        layer: u8,
        xs: RangeInclusive<i64>,
        ys: RangeInclusive<i64>,
        mut clear: impl FnMut(i64, i64) -> bool,
    ) -> Result<bool, Failure> {
        let (first, last) = xs.into_inner();
        let (low, high) = (*ys.start(), *ys.end());
        // Limit the number of individual columns even for a sparse set.
        if first.abs_diff(last) <= 8 {
            if let Some(index) = self.index(work) {
                return index.scan(work, layer, first..=last, ys, clear);
            }
        }
        for &(_, x, y) in self.keys.range((layer, first, low)..=(layer, last, high)) {
            work.charge(1)?;
            if ys.contains(&y) && !clear(x, y) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[derive(Debug, Default)]
struct Layer {
    start: i64,
    offsets: Vec<u32>,
}

#[derive(Debug, Default)]
struct Columns {
    layers: Vec<Layer>,
    y: Vec<i64>,
}

impl Columns {
    // Each column has a slice of sorted Y values. Append a sentinel
    // offset at the end of each layer. Keep the ordinary ordered walk
    // if representing the gaps would cost more than the index saves.
    fn build(keys: &BTreeSet<Key>) -> Option<Self> {
        let mut result = Self::default();
        result.y.reserve(keys.len());
        let mut columns = 0;
        for &(l, x, y) in keys {
            let layer = usize::from(l);
            if layer >= result.layers.len() {
                if let Some(last) = result.layers.last_mut() {
                    last.offsets.push(result.y.len() as u32);
                }
                result.layers.resize_with(layer + 1, Layer::default);
                result.layers[layer].start = x;
            }
            let row = &mut result.layers[layer];
            let off = u16::try_from(x.abs_diff(row.start)).ok()? as usize;
            if off >= row.offsets.len() {
                columns += off + 1 - row.offsets.len();
                if columns > 2 * keys.len() + 1024 {
                    return None;
                }
                row.offsets.resize(off + 1, result.y.len() as u32);
            }
            result.y.push(y);
        }
        if let Some(last) = result.layers.last_mut() {
            last.offsets.push(result.y.len() as u32);
        }
        Some(result)
    }

    // The ordered range starts at (first, low) and ends at (last, high).
    // Every Y value in an interior column counts, even outside the track.
    // Pay for skipped cells before the next potential hit or the final
    // return. charge_each preserves intermediate polls and work exhaustion.
    fn scan(
        &self,
        work: &WorkBudget,
        layer: u8,
        xs: RangeInclusive<i64>,
        ys: RangeInclusive<i64>,
        mut clear: impl FnMut(i64, i64) -> bool,
    ) -> Result<bool, Failure> {
        let Some(row) = self.layers.get(usize::from(layer)) else {
            return Ok(true);
        };
        let (first, last) = xs.into_inner();
        let (low, high) = ys.into_inner();
        let mut pending = 0;
        for x in first.max(row.start)..=last {
            let off = x.abs_diff(row.start);
            if off >= row.offsets.len().saturating_sub(1) as u64 {
                break;
            }
            let off = off as usize;
            let col = &self.y[row.offsets[off] as usize..row.offsets[off + 1] as usize];
            let Some((&min_y, tail)) = col.split_first() else {
                continue;
            };
            let mut i = if low <= min_y {
                0
            } else if low > col[col.len() - 1] {
                col.len()
            } else {
                1 + tail.partition_point(|a| *a < low)
            };
            if x != first {
                pending += i;
            }
            while i < col.len() && col[i] <= high {
                work.charge_each((pending + 1) as u64)?;
                pending = 0;
                if !clear(x, col[i]) {
                    return Ok(false);
                }
                i += 1;
            }
            if x != last {
                pending += col.len() - i;
            }
        }
        work.charge_each(pending as u64)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Limits;

    #[test]
    fn narrow_ranges_keep_the_same_visit_order_and_work_at_every_limit() {
        let mut rows = Rows::default();
        for l in [0, 2] {
            for x in [-3, -2, 0, 1, 3, 4] {
                for y in [-7, -1, 0, 2, 8] {
                    rows.edit().insert((l, x, y));
                }
            }
        }
        let setup = WorkBudget::new(Limits::default());
        for _ in 0..8 {
            rows.index(&setup);
        }
        assert!(rows.index(&setup).is_some());
        for (layer, xs, ys) in [
            (0, -3..=3, -1..=2),
            (2, -3..=-3, 0..=2),
            (2, -2..=4, 3..=7),
            (1, -4..=4, -9..=9),
            (0, -1..=6, -9..=1),
        ] {
            for limit in 0..=35 {
                let probe = |r: &Rows| {
                    let w = WorkBudget::new(Limits {
                        max_work: limit,
                        ..Default::default()
                    });
                    let mut trace = Vec::new();
                    let result = r
                        .clear(&w, layer, xs.clone(), ys.clone(), |x, y| {
                            trace.push((x, y, w.used()));
                            (x, y) != (1, 2)
                        })
                        .map_err(|e| (e.status, e.work_used));
                    (trace, result, w.used())
                };
                // A clone starts with an empty cache and uses the ordered range.
                assert_eq!(
                    probe(&rows),
                    probe(&rows.clone()),
                    "{layer} {xs:?} {ys:?} {limit}"
                );
            }
        }
    }

    #[test]
    fn sparse_columns_fall_back_without_allocating_the_coordinate_span() {
        let sparse = BTreeSet::from([(0, i64::MIN, 0), (0, i64::MAX, 0)]);
        assert!(Columns::build(&sparse).is_none());
        let gaps = BTreeSet::from([(0, 10, 0), (0, 3100, 0)]);
        assert!(Columns::build(&gaps).is_none());
    }
}
