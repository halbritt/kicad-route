//! At a given coordinate on one component, all layers share the same
//! geometric distance and endpoint tie breaks. Two such sets pay one grid
//! step iff they are disjoint. Keep one terminal per component and point.
use super::{distance, BTreeSet, Failure, Minimum, Point};
use crate::{budget::WorkBudget, model::MAX_NM};

#[repr(C)]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Terminal {
    x: i32,
    y: i32,
    pub(super) group: u32,
    layers: u32,
}
const _: () = assert!(std::mem::size_of::<Terminal>() == 16);
const _: () = assert!(MAX_NM <= i32::MAX as i64 / 4);

impl Terminal {
    pub(super) fn at(self) -> Point {
        [self.x.into(), self.y.into()]
    }
    pub(super) fn cost(self, other: Self, grid: u64) -> u64 {
        distance(self.at(), other.at()) + (self.layers & other.layers == 0) as u64 * grid
    }
}

pub(super) struct Packed {
    pub(super) points: Vec<Terminal>,
    offsets: Vec<usize>,
}

impl Packed {
    pub(super) fn new(groups: &[BTreeSet<(Point, u8)>], work: &WorkBudget) -> Option<Self> {
        let n = groups.iter().map(BTreeSet::len).sum::<usize>();
        if n > 32_768
            || groups.len() > 32_768
            || n + 2 * groups.len() + 1 > work.limits().max_search_entries
        {
            return None;
        }
        let mut points: Vec<Terminal> = Vec::with_capacity(n);
        let mut offsets = Vec::with_capacity(groups.len() + 1);
        for (i, group) in groups.iter().enumerate() {
            offsets.push(points.len());
            for &(p, layer) in group {
                let layers = 1u32.checked_shl(layer.into())?;
                if let Some(last) = points.last_mut() {
                    if last.group == i as u32 && last.at() == p {
                        last.layers |= layers;
                        continue;
                    }
                }
                if p.iter().any(|v| v.unsigned_abs() > MAX_NM as u64) {
                    return None;
                }
                points.push(Terminal {
                    x: p[0] as i32,
                    y: p[1] as i32,
                    group: i as u32,
                    layers,
                });
            }
        }
        offsets.push(points.len());
        Some(Self { points, offsets })
    }

    #[cfg(feature = "cuda")]
    pub(super) fn comparisons(&self) -> u64 {
        // Dispatch from the actual cross-component pairs left to compare.
        // The original count is still used by the work budget.
        self.offsets
            .windows(2)
            .map(|a| (a[0] * (a[1] - a[0])) as u64)
            .sum()
    }

    pub(super) fn cpu(
        &self,
        groups: &[BTreeSet<(Point, u8)>],
        grid: u64,
        work: &WorkBudget,
        comparisons: u64,
    ) -> Result<Vec<Option<Minimum>>, Failure> {
        let mut minima = vec![None; groups.len()];
        let paid = work.try_replay(comparisons);
        for (i, a) in self.offsets.windows(2).enumerate() {
            for (j, b) in self.offsets.windows(2).enumerate().skip(i + 1) {
                let units = groups[j].len() as u64;
                for &p in &self.points[a[0]..a[1]] {
                    // Each original source layer charged once for the entire
                    // uncompressed target group, including partial failures.
                    if !paid {
                        let count = p.layers.count_ones();
                        if !work.try_replay(units * u64::from(count)) {
                            for _ in 0..count {
                                work.charge(units)?;
                            }
                        }
                    }
                    for &q in &self.points[b[0]..b[1]] {
                        let cost = p.cost(q, grid);
                        let forward = (cost, p.at(), q.at(), i);
                        let reverse = (cost, q.at(), p.at(), j);
                        if minima[i].is_none_or(|v| forward < v) {
                            minima[i] = Some(forward);
                        }
                        if minima[j].is_none_or(|v| reverse < v) {
                            minima[j] = Some(reverse);
                        }
                    }
                }
            }
        }
        Ok(minima)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{comparison_count, nearest_components, scalar_minima};
    use super::*;
    use crate::{
        budget::RouteControl,
        model::{Limits, Status},
    };
    use std::{
        cell::Cell,
        time::{Duration, Instant},
    };

    fn terminals() -> Vec<BTreeSet<(Point, u8)>> {
        let mut groups = vec![BTreeSet::new(); 8];
        for (i, group) in groups.iter_mut().enumerate().skip(1) {
            for x in -4_i64..=4 {
                for layer in 0..32_u8 {
                    if (i + layer as usize) % 3 == 0 || layer == 31 && i % 2 == 0 {
                        group.insert(([x * 401, (i % 4) as i64 * 301], layer));
                    }
                }
            }
        }
        groups.insert(3, BTreeSet::new());
        groups
    }

    #[test]
    fn masks_preserve_both_endpoint_ties_and_disjoint_layer_costs() {
        let groups = terminals();
        let comparisons = comparison_count(&groups);
        for grid in [0, 1, 200, 1_000_000] {
            let work = WorkBudget::new(Limits::default());
            let packed = Packed::new(&groups, &work).unwrap();
            assert_eq!(packed.points.len(), 7 * 9);
            let expected = scalar_minima(&groups, grid, &work).unwrap();
            assert_eq!(work.used(), comparisons);
            let actual = packed.cpu(&groups, grid, &work, comparisons).unwrap();
            assert_eq!(actual, expected);
            assert_eq!(work.used(), 2 * comparisons);
            assert_eq!(
                nearest_components(&groups, grid, &work, comparisons).unwrap(),
                expected
            );
            assert_eq!(work.used(), 3 * comparisons);
        }
    }

    #[test]
    fn original_row_charges_preserve_exhaustion_and_cancellation() {
        thread_local! { static POLLS: Cell<u32> = const { Cell::new(0) }; }
        let groups = terminals();
        let comparisons = comparison_count(&groups);
        let run = |compact: bool, limit: u64, cancel: bool| {
            POLLS.with(|c| c.set(0));
            let control = cancel.then_some(RouteControl {
                deadline: Instant::now() + Duration::from_secs(60),
                cancelled: || {
                    POLLS.with(|c| {
                        c.set(c.get() + 1);
                        c.get() == 3
                    })
                },
            });
            let work = WorkBudget::with_control(
                Limits {
                    max_work: limit,
                    ..Limits::default()
                },
                control,
            );
            let err = if compact {
                Packed::new(&groups, &work)
                    .unwrap()
                    .cpu(&groups, 151, &work, comparisons)
            } else {
                scalar_minima(&groups, 151, &work)
            }
            .unwrap_err();
            assert_eq!(
                err.status,
                if cancel {
                    Status::Cancelled
                } else {
                    Status::WorkExhausted
                }
            );
            (err.work_used, work.used(), POLLS.with(Cell::get))
        };
        for limit in [1, 95, 96, 1024, 8191, 8192, comparisons - 1] {
            assert_eq!(run(true, limit, false), run(false, limit, false));
        }
        assert_eq!(run(true, comparisons, true), run(false, comparisons, true));
    }

    #[test]
    fn packing_declines_out_of_range_or_oversized_storage() {
        let mut groups = terminals();
        let limited = WorkBudget::new(Limits {
            max_search_entries: 10,
            ..Limits::default()
        });
        assert!(Packed::new(&groups, &limited).is_none());
        let work = WorkBudget::new(Limits::default());
        groups[0].insert(([0, 0], 32));
        assert!(Packed::new(&groups, &work).is_none());
        groups[0].clear();
        groups[0].insert(([0, -MAX_NM - 1], 0));
        assert!(Packed::new(&groups, &work).is_none());
    }
}
