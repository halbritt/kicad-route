//! At a given coordinate on one component, all layers share the same
//! geometric distance and endpoint tie breaks. Two such sets pay one grid
//! step iff they are disjoint. Keep one terminal per component and point.
use super::{distance, BTreeSet, Failure, Minimum, Point};
use crate::{budget::WorkBudget, model::MAX_NM};

mod tree;

#[repr(C)]
#[cfg_attr(feature = "cuda", repr(align(16)))]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Terminal {
    x: i32,
    y: i32,
    pub(super) group: u32,
    layers: u32,
}
const _: () = assert!(std::mem::size_of::<Terminal>() == 16);
#[cfg(feature = "cuda")]
const _: () = assert!(std::mem::align_of::<Terminal>() == 16);
const _: () = assert!(MAX_NM <= i32::MAX as i64 / 4);

impl Terminal {
    pub(super) fn at(self) -> Point {
        [self.x.into(), self.y.into()]
    }
    pub(super) fn cost(self, other: Self, grid: u64) -> u64 {
        distance(self.at(), other.at()) + (self.layers & other.layers == 0) as u64 * grid
    }
}

// One row covers every terminal in the target component. Split at
// row boundaries to keep a large component from forcing a scalar loop.
fn charge_rows(work: &WorkBudget, rows: u64, units: u64) -> Result<(), Failure> {
    if units == 1 {
        return work.charge_each(rows);
    }
    if rows <= 8 {
        for _ in 0..rows {
            work.charge(units)?;
        }
    } else if !work.try_replay(rows * units) {
        charge_rows(work, rows / 2, units)?;
        charge_rows(work, rows - rows / 2, units)?;
    }
    Ok(())
}

// The packed and original offsets differ when a coordinate occurs
// on more than one layer. Both counts are at most 32,768.
struct Offset {
    point: usize,
    terminals: u64,
}

pub(super) struct Packed {
    pub(super) points: Vec<Terminal>,
    offsets: Vec<Offset>,
    // Different groups can share a coordinate. Count each cross-group
    // comparison once, after merging the layers within a group.
    pub(super) point_pairs: u64,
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
        let mut terminals = 0;
        let mut point_pairs = 0;
        for (i, group) in groups.iter().enumerate() {
            let earlier = points.len();
            offsets.push(Offset {
                point: earlier,
                terminals,
            });
            terminals += group.len() as u64;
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
            point_pairs += (earlier * (points.len() - earlier)) as u64;
        }
        offsets.push(Offset {
            point: points.len(),
            terminals,
        });
        Some(Self {
            points,
            offsets,
            point_pairs,
        })
    }

    // Charge a whole strip of component pairs if it ends before the
    // next poll. Otherwise, find the first target component that could
    // cross it. Inside that pair preserve the uncompressed row size
    // and number of rows, including any partially charged prefix.
    pub(super) fn charge_pairs(&self, work: &WorkBudget, comparisons: u64) -> Result<(), Failure> {
        if work.try_replay(comparisons) {
            return Ok(());
        }
        let total = self.offsets.last().expect("final offset").terminals;
        // Isolated single-layer pads are common on an unrouted net.
        // With one terminal per component every scalar charge is one.
        if total == (self.offsets.len() - 1) as u64
            && self
                .offsets
                .iter()
                .enumerate()
                .all(|(i, o)| o.terminals == i as u64)
        {
            return work.charge_each(comparisons);
        }
        for (i, pair) in self.offsets.windows(2).enumerate() {
            let rows = pair[1].terminals - pair[0].terminals;
            if rows == 0 {
                continue;
            }
            let mut begin = pair[1].terminals;
            let mut ends = &self.offsets[i + 2..];
            while !ends.is_empty() && !work.try_replay(rows * (total - begin)) {
                // The full suffix just failed this test. At least one
                // target will remain after the affordable prefix.
                let skipped =
                    ends.partition_point(|end| work.can_batch(rows * (end.terminals - begin)));
                if skipped > 0 {
                    let stop = ends[skipped - 1].terminals;
                    work.charge(rows * (stop - begin))?;
                    begin = stop;
                    ends = &ends[skipped..];
                }
                let stop = ends[0].terminals;
                charge_rows(work, rows, stop - begin)?;
                begin = stop;
                ends = &ends[1..];
            }
        }
        Ok(())
    }

    pub(super) fn use_tree(&self, work: &WorkBudget) -> bool {
        // Only index a dense set of *different* component pairs.
        // A heavily wired net may have thousands of points but only
        // a few partners outside its dominant component.
        let n = self.points.len();
        n >= 256
            && self.point_pairs >= 96 * n as u64
            && self.points.capacity()
                + self.offsets.capacity()
                + (self.offsets.len() - 1)
                + tree::storage(n)
                <= work.limits().max_search_entries
    }

    pub(super) fn cpu(
        &self,
        groups: &[BTreeSet<(Point, u8)>],
        grid: u64,
        work: &WorkBudget,
        comparisons: u64,
    ) -> Result<Vec<Option<Minimum>>, Failure> {
        if grid <= MAX_NM as u64 && self.use_tree(work) {
            self.charge_pairs(work, comparisons)?;
            return Ok(tree::query(&self.points, groups.len(), grid));
        }
        let mut minima = vec![None; groups.len()];
        let paid = work.try_replay(comparisons);
        for (i, a) in self.offsets.windows(2).enumerate() {
            for (j, b) in self.offsets.windows(2).enumerate().skip(i + 1) {
                let units = groups[j].len() as u64;
                for &p in &self.points[a[0].point..a[1].point] {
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
                    for &q in &self.points[b[0].point..b[1].point] {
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
            assert_eq!(packed.point_pairs, 21 * 9 * 9);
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
    fn long_rows_and_empty_groups_preserve_the_last_charge_before_a_poll() {
        thread_local! { static POLLS: Cell<u32> = const { Cell::new(0) }; }
        for sizes in [[0, 8193, 0, 2, 1, 0], [3, 0, 8192, 1, 0, 4]] {
            let groups: Vec<BTreeSet<_>> = sizes
                .into_iter()
                .map(|n| (0..n).map(|i| ([i / 32, 0], (i % 32) as u8)).collect())
                .collect();
            let packed = Packed::new(&groups, &WorkBudget::new(Limits::default())).unwrap();
            let comparisons = comparison_count(&groups);
            for cap in [0, 8191, 8192, 8193, comparisons] {
                let run = |indexed: bool| {
                    POLLS.set(0);
                    let work = WorkBudget::with_control(
                        Limits {
                            max_work: cap,
                            ..Limits::default()
                        },
                        Some(RouteControl {
                            deadline: Instant::now() + Duration::from_secs(60),
                            cancelled: || POLLS.replace(POLLS.get() + 1) == 2,
                        }),
                    );
                    let result = if indexed {
                        packed.charge_pairs(&work, comparisons)
                    } else {
                        scalar_minima(&groups, 151, &work).map(|_| ())
                    };
                    let err = result.unwrap_err();
                    (err.status, err.work_used, work.used(), POLLS.get())
                };
                assert_eq!(run(true), run(false));
            }
        }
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

    #[test]
    fn dense_terminals_keep_full_ties_and_row_boundaries() {
        let mut groups = vec![BTreeSet::new(); 25];
        for i in 0..668i64 {
            let p = if i < 2 {
                [-MAX_NM + i * 2 * MAX_NM, 0]
            } else {
                [(i % 32 - 16) * 401, (i / 32 - 10) * 301]
            };
            let g = &mut groups[i as usize % 23];
            g.insert((p, (i % 11) as u8));
            if i % 3 == 0 {
                g.insert((p, 31));
            }
            if i % 71 == 0 {
                groups[(i as usize + 1) % 23].insert((p, 0));
            }
        }
        for groups in [
            groups,
            (0..346)
                .map(|i| BTreeSet::from([([i % 16, i / 16], 0)]))
                .collect(),
        ] {
            let comparisons = comparison_count(&groups);
            let work = WorkBudget::new(Limits::default());
            let packed = Packed::new(&groups, &work).unwrap();
            assert!(packed.use_tree(&work));
            for grid in [0, 151, MAX_NM as u64] {
                let expected = scalar_minima(&groups, grid, &work).unwrap();
                let used = work.used();
                let actual = packed.cpu(&groups, grid, &work, comparisons).unwrap();
                assert_eq!(actual, expected);
                assert_eq!(work.used() - used, comparisons);
            }
            let small = WorkBudget::new(Limits {
                max_search_entries: packed.points.capacity()
                    + packed.offsets.capacity()
                    + groups.len(),
                ..Limits::default()
            });
            assert!(!packed.use_tree(&small));
            assert_eq!(
                packed.cpu(&groups, 51, &small, comparisons).unwrap(),
                scalar_minima(&groups, 51, &small).unwrap()
            );
            thread_local! {static POLLS:Cell<u32>=const{Cell::new(0)};}
            let run = |packed_path: bool, max_work: u64| {
                POLLS.set(0);
                let work = WorkBudget::with_control(
                    Limits {
                        max_work,
                        ..Limits::default()
                    },
                    Some(RouteControl {
                        deadline: Instant::now() + Duration::from_secs(15),
                        cancelled: || POLLS.replace(POLLS.get() + 1) >= 2,
                    }),
                );
                let error = if packed_path {
                    packed.cpu(&groups, 101, &work, comparisons)
                } else {
                    scalar_minima(&groups, 101, &work)
                }
                .unwrap_err();
                (error.status, error.work_used, work.used(), POLLS.get())
            };
            for max_work in [0, 1, 32, 860, 8190, 8191, 8192, 8193, 8400, comparisons] {
                assert_eq!(run(true, max_work), run(false, max_work));
            }
        }
    }
}
