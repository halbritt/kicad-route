//! A horizontal ray only meets edges whose closed y-interval covers its row.
//! Choose a row scale for each edge. Even a comb shape needs at most
//! four references per edge, and unrelated rows can skip long edges too.
use super::orientation;
use crate::model::{OutlinePolygon, Point};

#[derive(PartialEq, Eq)]
enum Crossing {
    None,
    Toggle,
    Boundary,
}

#[inline]
fn crossing(p: Point, a: Point, b: Point) -> Crossing {
    if p[1] < a[1].min(b[1]) || p[1] > a[1].max(b[1]) || p[0] > a[0].max(b[0]) {
        return Crossing::None;
    }
    // Use a half-open interval for parity. Keep the upper endpoint for
    // the boundary test, even though it contributes no crossing.
    let spans = (a[1] > p[1]) != (b[1] > p[1]);
    let right = if p[0] < a[0].min(b[0]) {
        true
    } else {
        let side = orientation(a, b, p);
        if side == 0 {
            return Crossing::Boundary;
        }
        (side > 0) == (b[1] > a[1])
    };
    if spans && right {
        Crossing::Toggle
    } else {
        Crossing::None
    }
}

#[derive(PartialEq, Eq)]
enum Location {
    Outside,
    Inside,
    Boundary,
}

#[inline]
fn locate(p: Point, edges: impl Iterator<Item = (Point, Point)>) -> Location {
    let mut inside = false;
    for (a, b) in edges {
        match crossing(p, a, b) {
            Crossing::None => (),
            Crossing::Toggle => inside = !inside,
            Crossing::Boundary => return Location::Boundary,
        }
    }
    if inside {
        Location::Inside
    } else {
        Location::Outside
    }
}

#[inline]
pub(super) fn point_in_ring<const SCALE: i64>(p: Point, ring: &[Point]) -> bool {
    if ring.len() < 3 {
        return false;
    }
    let double = |pt: Point| pt.map(|v| v * SCALE);
    let mut previous = double(ring[ring.len() - 1]);
    let edges = ring.iter().map(|&v| {
        let b = double(v);
        (std::mem::replace(&mut previous, b), b)
    });
    locate(p, edges) != Location::Outside
}

struct RingRows {
    lo: Point,
    hi: Point,
    interior: [Point; 2],
    step: i64,
    levels: Vec<Vec<Vec<u32>>>,
}

// An open rectangle around the midpoint can often certify almost the
// whole board. Keep every edge's bounding box outside it, cutting the
// side that leaves the larger fraction of the original span. One parity
// test then suffices for every point strictly inside the rectangle.
fn interior(ring: &[Point], lo: Point, hi: Point) -> [Point; 2] {
    const EMPTY: [Point; 2] = [[0; 2]; 2];
    if ring.len() < 3 {
        return EMPTY;
    }
    let mid = [lo[0].midpoint(hi[0]), lo[1].midpoint(hi[1])];
    let mut inside = [lo, hi];
    let mut a = ring[ring.len() - 1];
    for &b in ring {
        let boundary = |k: usize| mid[k].clamp(a[k].min(b[k]), a[k].max(b[k]));
        let x = mid[0].abs_diff(boundary(0));
        let y = mid[1].abs_diff(boundary(1));
        if x == 0 && y == 0 {
            return EMPTY;
        }
        let k = usize::from(
            u128::from(x) * u128::from(hi[1].abs_diff(lo[1]))
                < u128::from(y) * u128::from(hi[0].abs_diff(lo[0])),
        );
        let cut = boundary(k);
        if cut < mid[k] {
            inside[0][k] = inside[0][k].max(cut);
        } else {
            inside[1][k] = inside[1][k].min(cut);
        }
        a = b;
    }
    if point_in_ring::<1>(mid, ring) {
        inside
    } else {
        EMPTY
    }
}

impl RingRows {
    fn new(ring: &[Point]) -> Self {
        let (lo, hi) = super::ring_bounds(ring);
        let n = (ring.len() / 8).clamp(1, 4096);
        let step = if ring.is_empty() {
            1
        } else {
            (hi[1] - lo[1]) / n as i64 + 1
        };
        let mut index = Self {
            lo,
            hi,
            interior: interior(ring, lo, hi),
            step,
            levels: vec![vec![Vec::new(); n]],
        };
        for (i, &a) in ring.iter().enumerate() {
            let b = ring[(i + 1) % ring.len()];
            let mut first = index.row(a[1].min(b[1]));
            let mut last = index.row(a[1].max(b[1]));
            let id = u32::try_from(i).expect("bounded ring size");
            let mut level = 0;
            while last - first >= 4 {
                first /= 4;
                last /= 4;
                level += 1;
                if level == index.levels.len() {
                    let n = index.levels[level - 1].len().div_ceil(4);
                    index.levels.push(vec![Vec::new(); n]);
                }
            }
            for ids in &mut index.levels[level][first..=last] {
                ids.push(id);
            }
        }
        index
    }

    fn row(&self, y: i64) -> usize {
        ((y - self.lo[1]) / self.step) as usize
    }

    #[inline]
    fn location(&self, p: Point, ring: &[Point]) -> Location {
        let [a, b] = self.interior;
        if (p[0] > a[0]) & (p[1] > a[1]) & (p[0] < b[0]) & (p[1] < b[1]) {
            return Location::Inside;
        }
        if (p[0] < self.lo[0]) | (p[0] > self.hi[0]) | (p[1] < self.lo[1]) | (p[1] > self.hi[1])
            || ring.len() < 3
        {
            return Location::Outside;
        }
        // Each edge occurs in just one level. Querying one row at each
        // level sees every crossing exactly once, including a vertex on
        // a row boundary. Parity is independent of traversal order.
        let mut row = self.row(p[1]);
        let edges = self
            .levels
            .iter()
            .flat_map(|rows| {
                let ids = &rows[row];
                row /= 4;
                ids
            })
            .map(|&i| {
                let i = i as usize;
                (ring[i], ring[if i + 1 == ring.len() { 0 } else { i + 1 }])
            });
        locate(p, edges)
    }
}

pub(crate) struct PolygonRows {
    outer: RingRows,
    holes: Vec<RingRows>,
}

impl PolygonRows {
    pub(crate) fn new(poly: &OutlinePolygon) -> Self {
        Self {
            outer: RingRows::new(&poly.outer),
            holes: poly.holes.iter().map(|h| RingRows::new(h)).collect(),
        }
    }

    pub(crate) fn contains(&self, p: Point, poly: &OutlinePolygon) -> bool {
        self.outer.location(p, &poly.outer) != Location::Outside
            && self
                .holes
                .iter()
                .zip(&poly.holes)
                .all(|(index, h)| index.location(p, h) == Location::Outside)
    }

    // Zero-width landing is inclusive on every ring, including a hole rim.
    pub(super) fn covers_center(&self, p: Point, poly: &OutlinePolygon) -> bool {
        let mut inside = match self.outer.location(p, &poly.outer) {
            Location::Boundary => return true,
            Location::Inside => true,
            Location::Outside => false,
        };
        for (index, h) in self.holes.iter().zip(&poly.holes) {
            match index.location(p, h) {
                Location::Boundary => return true,
                Location::Inside => inside = false,
                Location::Outside => (),
            }
        }
        inside
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::{
        point_in_polygon_with_holes, via_lands_on_filled_polygon, via_lands_on_indexed_fill,
    };
    use crate::model::{Via, ViaKind};

    #[test]
    fn interior_never_hides_a_boundary_or_a_notch() {
        for ring in [
            vec![[-18, -17], [18, -17], [18, 17], [-18, 17]],
            vec![[0, -17], [18, 0], [0, 17], [-18, 0]],
            vec![
                [-18, -17],
                [18, -17],
                [18, 17],
                [3, 17],
                [2, -14],
                [-4, -14],
                [-5, 17],
                [-18, 17],
            ],
            vec![
                [-18, -17],
                [18, -17],
                [18, 17],
                [9, 17],
                [9, -9],
                [7, -10],
                [7, 17],
                [-18, 17],
            ],
            vec![[-17, -17], [18, 18], [-17, 18]],
            vec![[0, 0], [1, 0], [1, 1], [0, 1]],
            vec![],
        ] {
            let index = RingRows::new(&ring);
            for x in -20..=20 {
                for y in -20..=20 {
                    let expected = locate(
                        [x, y],
                        ring.iter()
                            .copied()
                            .zip(ring.iter().copied().cycle().skip(1)),
                    );
                    assert!(
                        index.location([x, y], &ring) == expected,
                        "{ring:?} at {x} {y}"
                    );
                }
            }
        }
    }

    #[test]
    fn coarse_rows_find_each_crossing_once_and_keep_linear_storage() {
        // A row count of 130 exercises the partial last row
        // at each level. Teeth vary in height and the opening edge spans
        // the whole index.
        let mut ring = vec![[0, -514]];
        for x in 0..260 {
            let depth = -((x * 71) % 509);
            ring.extend([
                [4 * x, 513],
                [4 * x + 2, 513],
                [4 * x + 2, depth],
                [4 * x + 4, depth],
            ]);
        }
        ring.push([1040, -514]);
        let index = RingRows::new(&ring);
        assert!(index.levels.len() >= 4);
        let count: usize = index.levels.iter().flatten().map(Vec::len).sum();
        assert!(count <= 4 * ring.len());
        for y in -515..=514 {
            let x = (y + 515) * 73 % 1043 - 1;
            for p in [[x, y], [0, y], [1040, y]] {
                let expected = locate(
                    p,
                    ring.iter()
                        .copied()
                        .zip(ring.iter().copied().cycle().skip(1)),
                );
                assert!(index.location(p, &ring) == expected, "{p:?}");
            }
        }
        for &v in &ring {
            assert!(index.location(v, &ring) == Location::Boundary, "{v:?}");
        }
    }

    #[test]
    fn indexed_via_wall_matches_circle_on_small_and_fractured_fills() {
        let mut via = Via {
            id: String::new(),
            net: 1,
            at: [0, 0],
            diameter_nm: 12,
            drill_nm: 8,
            start_layer: "F.Cu".into(),
            end_layer: "B.Cu".into(),
            kind: ViaKind::Through,
            locked: false,
        };
        for outer in [
            // The witness circle of radius 5 touches only the corners.
            vec![[-3, -4], [3, -4], [3, 4], [-3, 4]],
            vec![[0, 0], [2, 0], [2, 1], [9, 1], [1, 2], [1, 6], [0, 6]],
            // A doubled bridge connects the outside to the cutout.
            vec![
                [-9, -9],
                [9, -9],
                [9, 9],
                [-9, 9],
                [-9, 0],
                [-3, 0],
                [-3, 3],
                [3, 3],
                [3, -3],
                [-3, -3],
                [-3, 0],
                [-9, 0],
            ],
        ] {
            let poly = OutlinePolygon {
                outer,
                holes: vec![],
            };
            let rows = PolygonRows::new(&poly);
            for x in -10..=10 {
                for y in -10..=10 {
                    via.at = [x, y];
                    for diameter in [2, 5, 10, 12, 13, 14, 17, 41, 60] {
                        via.diameter_nm = diameter;
                        via.drill_nm = (diameter - 4).max(1);
                        assert_eq!(
                            via_lands_on_indexed_fill(&via, &poly, &rows),
                            via_lands_on_filled_polygon(&via, &poly.outer, &poly.holes),
                            "{x}, {y}, diameter {diameter}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn indexed_outline_and_drilled_land_keep_opposite_hole_rim_semantics() {
        let mut outer: Vec<_> = (-64..=64).map(|x| [x, 20 + (x & 1)]).collect();
        outer.extend([[64, -20], [-64, -20]]);
        let poly = OutlinePolygon {
            outer,
            holes: vec![
                vec![[-9, -12], [2, 10], [7, 7], [7, -15]],
                vec![[9, 0], [12, 4], [14, 0], [12, -4]],
            ],
        };
        let rows = PolygonRows::new(&poly);
        let mut via = Via {
            id: String::new(),
            net: 1,
            at: [0, 0],
            diameter_nm: 10,
            drill_nm: 4,
            start_layer: "F.Cu".into(),
            end_layer: "B.Cu".into(),
            kind: ViaKind::Through,
            locked: false,
        };
        for x in -66..=66 {
            for y in -23..=23 {
                via.at = [x, y];
                assert_eq!(
                    rows.contains(via.at, &poly),
                    point_in_polygon_with_holes(via.at, &poly.outer, &poly.holes)
                );
                assert_eq!(
                    via_lands_on_indexed_fill(&via, &poly, &rows),
                    via_lands_on_filled_polygon(&via, &poly.outer, &poly.holes),
                    "{x}, {y}"
                );
            }
        }
    }
}
