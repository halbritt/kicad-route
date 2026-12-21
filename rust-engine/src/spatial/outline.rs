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
