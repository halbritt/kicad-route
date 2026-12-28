//! Reject empty outline queries without visiting the tree of polygon
//! edges and conservative curve bounds. The grid can only rule out a
//! collision. Containment and the actual clearance predicates are separate.
use super::{
    ControlFlow, CopperAabb, EdgeGeom, Failure, QueryBounds, StaticSpatialIndex, Sweep, WorkBudget,
};

pub(crate) struct OutlineIndex {
    edges: StaticSpatialIndex<EdgeGeom>,
    grid: Option<Occupancy>,
}

impl OutlineIndex {
    pub(crate) fn new(items: Vec<(u32, u32, CopperAabb, EdgeGeom)>, curved: bool) -> Self {
        // Curve subdivision can put hundreds of small edges in the
        // spatial tree. Leave polygon-only requests on their original path.
        let grid = if curved {
            Occupancy::new(items.iter().map(|e| e.2))
        } else {
            None
        };
        Self {
            edges: StaticSpatialIndex::new(items),
            grid,
        }
    }

    #[inline]
    pub(crate) fn visit_matching(
        &self,
        sweep: Sweep,
        work: &WorkBudget,
        visitor: impl FnMut(u32, &EdgeGeom) -> Result<ControlFlow<()>, Failure>,
    ) -> Result<ControlFlow<()>, Failure> {
        if let Some(grid) = &self.grid {
            work.charge(1)?;
            if sweep.clipped().is_none_or(|query| grid.vacant(query)) {
                return Ok(ControlFlow::Continue(()));
            }
        }
        self.edges.visit_matching(sweep, None, work, visitor)
    }
}

// Every swept box within this rectangle is inside the board and
// visits the same prefix of the outline index. Holes, curves and
// the original polygon edges are all present in the index.
impl OutlineIndex {
    pub(crate) fn interior(
        &self,
        inside: impl FnOnce([i64; 2]) -> bool,
    ) -> Option<(CopperAabb, u64)> {
        let entries = &self.edges.entries;
        if self.grid.is_none() && entries.len() > super::STATIC_LEAF_CAP {
            return None;
        }
        let bounds = entries
            .iter()
            .map(|entry| entry.copper)
            .reduce(CopperAabb::union)?;
        let mid = [0, 1].map(|k| bounds.min[k].midpoint(bounds.max[k]));
        let mut area = bounds;
        for entry in entries {
            let mut edge = entry.copper;
            if let Some(grid) = &self.grid {
                // Exclude the entire cells occupied by this edge.
                for k in 0..2 {
                    let mask = (1_u64 << grid.shift[k]) - 1;
                    let offset = |x: i64| x.abs_diff(grid.min[k]) & mask;
                    edge.min[k] -= offset(edge.min[k]) as i64;
                    edge.max[k] = edge.max[k].saturating_add((mask - offset(edge.max[k])) as i64);
                }
            }
            let [x, y] = [0, 1].map(|k| mid[k].abs_diff(mid[k].clamp(edge.min[k], edge.max[k])));
            if x == 0 && y == 0 {
                return None;
            }
            // Prefer the trim farther from the midpoint, relative to
            // the span of the corresponding board dimension.
            let k = usize::from(
                u128::from(x) * u128::from(bounds.max[1].abs_diff(bounds.min[1]))
                    < u128::from(y) * u128::from(bounds.max[0].abs_diff(bounds.min[0])),
            );
            if edge.max[k] < mid[k] {
                area.min[k] = area.min[k].max(edge.max[k] + 1);
            } else if edge.min[k] > mid[k] {
                area.max[k] = area.max[k].min(edge.min[k] - 1);
            } else {
                return None;
            }
        }
        let visits = if let Some(grid) = &self.grid {
            if !grid.vacant(area) {
                return None;
            }
            1
        } else {
            // Single leaf. The root is always visited, then entries
            // in min-x order through the first one past the query.
            // Confine all right endpoints to the same interval.
            let end = entries.partition_point(|e| e.copper.min[0] <= mid[0]);
            if end != 0 {
                area.min[0] = area.min[0].max(entries[end - 1].copper.min[0]);
            }
            if let Some(next) = entries.get(end) {
                area.max[0] = area.max[0].min(next.copper.min[0] - 1);
            }
            1 + (end + 1).min(entries.len()) as u64
        };
        inside(mid).then_some((area, visits))
    }
}

const SIDE: usize = 64;
const STRIDE: usize = SIDE + 1;
const _: () = assert!(2 * SIDE * SIDE <= u16::MAX as usize);

struct Occupancy {
    min: [i64; 2],
    shift: [u32; 2],
    prefix: Box<[u16]>,
}

impl Occupancy {
    fn new(bounds: impl Iterator<Item = CopperAabb> + Clone) -> Option<Self> {
        let all = bounds.clone().reduce(CopperAabb::union)?;
        // Power-of-two cell spans. Keep all the low bits on a short axis.
        let shift = std::array::from_fn(|k| {
            let span = all.min[k].abs_diff(all.max[k]);
            (u64::BITS - span.leading_zeros()).saturating_sub(SIDE.ilog2())
        });
        let mut grid = Self {
            min: all.min,
            shift,
            prefix: vec![0; STRIDE * STRIDE].into_boxed_slice(),
        };
        // Apply every inclusive edge box in four updates, even for a
        // long diagonal. These are the exact boxes passed to the tree,
        // including the chord error and the full radius of each circle.
        let mut delta = vec![0i64; STRIDE * STRIDE];
        for edge in bounds {
            let [a, b, c, d] = grid.corners(edge);
            delta[a] += 1;
            delta[b] -= 1;
            delta[c] -= 1;
            delta[d] += 1;
        }
        // The first prefix sum recovers the number of active boxes.
        // The second counts each occupied cell once. At most SIDE^2
        // cells contribute, independent of the number of edges.
        for y in 0..SIDE {
            let mut line = 0;
            let mut cells = 0;
            for x in 0..SIDE {
                let i = y * STRIDE + x;
                line += delta[i];
                delta[i] = line + if y == 0 { 0 } else { delta[i - STRIDE] };
                debug_assert!(delta[i] >= 0);
                cells += u16::from(delta[i] > 0);
                grid.prefix[i + STRIDE + 1] = grid.prefix[i + 1] + cells;
            }
        }
        Some(grid)
    }

    #[inline]
    fn corners(&self, b: CopperAabb) -> [usize; 4] {
        // Clamping is monotone. Boxes that touch, even exactly at a
        // cell boundary, always share the cell containing the contact.
        let cell = |v: i64, k: usize| {
            let offset = v.max(self.min[k]).abs_diff(self.min[k]);
            (offset >> self.shift[k]).min(SIDE as u64 - 1) as usize
        };
        let x = cell(b.min[0], 0);
        let y = cell(b.min[1], 1) * STRIDE;
        let right = cell(b.max[0], 0) + 1;
        let bottom = (cell(b.max[1], 1) + 1) * STRIDE;
        [y + x, y + right, bottom + x, bottom + right]
    }
    #[inline]
    fn vacant(&self, query: CopperAabb) -> bool {
        let [a, b, c, d] = self.corners(query);
        self.prefix[a] + self.prefix[d] == self.prefix[b] + self.prefix[c]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Limits, Status};

    fn bounds(min: [i64; 2], max: [i64; 2]) -> CopperAabb {
        CopperAabb { min, max }
    }

    #[test]
    fn every_rectangle_on_a_small_grid_matches_inclusive_intersection() {
        let edges = [
            bounds([-9, -5], [-9, 8]),
            bounds([-7, -5], [5, -4]),
            bounds([0, 4], [3, 7]),
            bounds([4, 3], [4, 3]),
            bounds([2, 6], [5, 8]),
        ];
        let grid = Occupancy::new(edges.into_iter()).unwrap();
        for x in -9..=5 {
            for xx in x..=5 {
                for y in -5..=8 {
                    for yy in y..=8 {
                        let q = bounds([x, y], [xx, yy]);
                        assert_eq!(
                            grid.vacant(q),
                            !edges.iter().any(|e| e.overlaps(q)),
                            "{q:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn repeated_edges_and_wide_probes_never_lose_a_boundary() {
        let left = bounds([i64::MIN, -1], [i64::MIN, 1]);
        let right = bounds([i64::MAX - 1, 0], [i64::MAX, 2]);
        let middle = bounds([0, 0], [0, 0]);
        let grid = Occupancy::new(std::iter::repeat_n(middle, 65536).chain([left, right])).unwrap();
        for b in [
            left,
            middle,
            right,
            bounds([i64::MIN; 2], [i64::MAX; 2]),
            bounds([-1, -1], [0, 0]),
        ] {
            assert!(!grid.vacant(b));
        }
        assert!(grid.vacant(bounds([-1, 0], [-1, 0])));
        assert!(grid.vacant(bounds([0, 1], [0, i64::MAX])));
        assert!(Occupancy::new(std::iter::empty()).is_none());
    }

    #[test]
    fn empty_sweeps_stop_after_one_charged_lookup_and_hits_still_visit_the_tree() {
        let items = [-4096, 4096]
            .into_iter()
            .enumerate()
            .map(|(i, x)| {
                let b = bounds([x - 32, -32], [x + 32, 32]);
                (
                    i as u32,
                    0,
                    b,
                    EdgeGeom::Circle {
                        center: [x as i32, 0],
                        radius_nm: 32,
                    },
                )
            })
            .collect::<Vec<_>>();
        let indexed = OutlineIndex::new(items.clone(), true);
        let old = OutlineIndex::new(items, false);
        let empty = Sweep([-20, 0], [20, 0], 5, 2);
        let tangent = Sweep([0, 0], [4060, 0], 5, 1);
        let budget = |max_work| {
            WorkBudget::new(Limits {
                max_work,
                ..Limits::default()
            })
        };
        let no_visit = |_: u32, _: &EdgeGeom| -> Result<ControlFlow<()>, Failure> {
            panic!("unexpected candidate")
        };
        let zero = budget(0);
        assert_eq!(
            indexed
                .visit_matching(empty, &zero, no_visit)
                .unwrap_err()
                .status,
            Status::WorkExhausted
        );
        assert_eq!(zero.used(), 0);
        let one = budget(1);
        assert!(indexed
            .visit_matching(empty, &one, no_visit)
            .unwrap()
            .is_continue());
        assert_eq!(one.used(), 1);
        assert_eq!(
            indexed
                .visit_matching(tangent, &budget(1), no_visit)
                .unwrap_err()
                .status,
            Status::WorkExhausted
        );
        let visit = |index: &OutlineIndex| {
            let work = budget(100);
            let mut ids = Vec::new();
            assert!(index
                .visit_matching(tangent, &work, |id, _| {
                    ids.push(id);
                    Ok(ControlFlow::Continue(()))
                })
                .unwrap()
                .is_continue());
            assert_eq!(ids, [1]);
            work.used()
        };
        assert_eq!(visit(&indexed), 1 + visit(&old));
    }
}

#[cfg(test)]
mod interior_tests {
    use super::*;
    use crate::{
        geometry::point_in_board_outline,
        model::{BoardOutline, Limits, OutlineCurve, OutlinePolygon},
        outline_index,
    };

    fn rect(a: i64, b: i64, c: i64, d: i64) -> Vec<[i64; 2]> {
        vec![[a, b], [a, d], [c, d], [c, b]]
    }
    fn polygon(vertices: Vec<[i64; 2]>) -> OutlinePolygon {
        OutlinePolygon {
            outer: vertices,
            holes: vec![],
        }
    }
    fn prove(out: &BoardOutline) -> Option<(CopperAabb, u64)> {
        let idx = outline_index(Some(out));
        let (area, visits) = idx.interior(|p| point_in_board_outline(p, out))?;
        assert!(visits > 0);
        for item in &idx.edges.entries {
            assert!(!item.copper.overlaps(area));
        }
        let mut points = vec![
            area.min,
            area.max,
            [area.max[0], area.min[1]],
            [area.min[0], area.max[1]],
        ];
        for x in area.min[0]..=area.max[0] {
            for y in area.min[1]..=area.max[1] {
                assert!(point_in_board_outline([x, y], out));
                if (x * 5 + y * 19).rem_euclid(31) == 0 {
                    points.push([x, y]);
                }
            }
        }
        let work = WorkBudget::new(Limits::default());
        for &a in &points {
            for &b in &points {
                for (width, gap) in [(0, 0), (1, 0), (2, 2), (5, 1)] {
                    let sweep = Sweep(a, b, width, gap);
                    let q = sweep.clipped().unwrap();
                    if !(0..2).all(|i| q.min[i] >= area.min[i] && q.max[i] <= area.max[i]) {
                        continue;
                    }
                    let used = work.used();
                    assert!(idx
                        .visit_matching(sweep, &work, |_, _| panic!("hit in certified area"))
                        .unwrap()
                        .is_continue());
                    assert_eq!(work.used() - used, visits);
                }
            }
        }
        Some((area, visits))
    }

    #[test]
    fn interior_covers_only_uniform_outline_visits() {
        let mut board = BoardOutline {
            polygons: vec![polygon(rect(-19, -13, 19, 14))],
            curves: vec![],
        };
        let (area, n) = prove(&board).unwrap();
        assert_eq!(area.min, [-18, -12]);
        assert_eq!(area.max, [18, 13]);
        assert_eq!(n, 5);
        for i in 0..4 {
            board.polygons[0].outer.rotate_left(1);
            if i % 2 == 0 {
                board.polygons[0].outer.reverse();
            }
            assert_eq!(prove(&board), Some((area, n)));
        }
        board.polygons[0].holes.push(rect(4, 4, 8, 9));
        assert!(prove(&board).is_some());
        board.polygons[0].holes.push(rect(-4, -4, 3, 3));
        assert!(prove(&board).is_none());
        board.polygons = vec![
            polygon(rect(-19, -13, -6, 14)),
            polygon(rect(6, -13, 19, 14)),
        ];
        assert!(prove(&board).is_none());
        board.polygons = vec![polygon(vec![[-9, 0], [0, -10], [10, 0], [0, 10]])];
        assert!(prove(&board).is_none());
    }

    #[test]
    fn interior_recognizes_curve_cells_and_odd_sweeps() {
        for span in [23, 36, 51, 69] {
            let mut board = BoardOutline {
                polygons: vec![polygon(rect(-span, -11, span, 12))],
                curves: vec![],
            };
            board.curves.push(OutlineCurve::Circle {
                center: [-span / 2, 0],
                radius_nm: 4,
            });
            let (r, n) = prove(&board).unwrap();
            assert_eq!(n, 1);
            assert!(r.min[0] > -span / 2 + 4);
            board.curves.push(OutlineCurve::Arc {
                start: [10, 0],
                mid: [14, 4],
                end: [18, 0],
            });
            let (r, n) = prove(&board).unwrap();
            assert_eq!(n, 1);
            assert!(r.max[0] < 10);
            board.curves.push(OutlineCurve::Circle {
                center: [0, 0],
                radius_nm: 1,
            });
            assert!(prove(&board).is_none());
        }
    }

    #[test]
    fn interior_preserves_poll_and_partial_work() {
        use crate::model::Status;
        let board = BoardOutline {
            polygons: vec![polygon(rect(-31, -18, 41, 17))],
            curves: vec![],
        };
        let idx = outline_index(Some(&board));
        let (_, cost) = idx.interior(|p| point_in_board_outline(p, &board)).unwrap();
        let control = crate::budget::RouteControl {
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(120),
            cancelled: || true,
        };
        let limited = WorkBudget::with_control(Limits::default(), Some(control));
        assert!(!limited.try_replay(cost));
        let err = idx
            .visit_matching(Sweep([-5, 0], [5, 0], 3, 1), &limited, |_, _| panic!())
            .unwrap_err();
        assert_eq!(err.status, Status::Cancelled);
        assert_eq!(limited.used(), 0);
        for cap in 0..=cost + 1 {
            let work = WorkBudget::new(Limits {
                max_work: cap,
                ..Limits::default()
            });
            if work.try_replay(cost) {
                assert!(cap >= cost);
            } else {
                assert_eq!(work.used(), 0);
                let err = idx
                    .visit_matching(Sweep([-5, 0], [5, 0], 3, 1), &work, |_, _| panic!())
                    .unwrap_err();
                assert_eq!(err.status, Status::WorkExhausted);
            }
            assert_eq!(work.used(), cap.min(cost));
        }
    }
}
