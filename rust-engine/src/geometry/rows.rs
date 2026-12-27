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
    fn buckets(&self, y: i64) -> impl Iterator<Item = &[u32]> {
        let mut row = self.row(y);
        self.levels.iter().map(move |rows| {
            let ids = &rows[row];
            row /= 4;
            ids.as_slice()
        })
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
        let edges = self.buckets(p[1]).flatten().map(|&i| {
            let i = i as usize;
            (ring[i], ring[if i + 1 == ring.len() { 0 } else { i + 1 }])
        });
        locate(p, edges)
    }
}

/// One immutable fill during one row of the connectivity walk. Adjacent
/// edges usually occupy a small region. A box covers a chunk and the vertex
/// just before it, including the closing edge for the first chunk.
pub(crate) struct FillContacts<'a> {
    pub(super) outer: &'a [Point],
    pub(super) holes: &'a [Vec<Point>],
    pub(super) bounds: (Point, Point),
    scans_left: u8,
    blocks: Vec<(Point, Point)>,
}

const BLOCK: usize = 16;

impl<'a> FillContacts<'a> {
    pub(super) fn single(outer: &'a [Point], holes: &'a [Vec<Point>]) -> Self {
        Self {
            outer,
            holes,
            bounds: super::ring_bounds(outer),
            scans_left: 0,
            blocks: Vec::new(),
        }
    }

    pub(crate) fn new(
        poly: &'a OutlinePolygon,
        bounds: crate::spatial::CopperAabb,
        capacity: usize,
    ) -> Self {
        let n = poly.outer.len();
        // A box costs four 64-bit entries. For short or seldom queried
        // rings and when the index would not fit, use the direct scan.
        let scans_left = if n >= 4 * BLOCK && n.div_ceil(BLOCK) <= capacity / 4 {
            4
        } else {
            0
        };
        Self {
            outer: &poly.outer,
            holes: &poly.holes,
            bounds: (bounds.min, bounds.max),
            scans_left,
            blocks: Vec::new(),
        }
    }

    pub(super) fn prepare(&mut self) {
        if self.scans_left == 0 {
            return;
        }
        self.scans_left -= 1;
        if self.scans_left != 0 {
            return;
        }
        let mut prev = self.outer[self.outer.len() - 1];
        self.blocks = self
            .outer
            .chunks(BLOCK)
            .map(|chunk| {
                let (mut lo, mut hi) = super::ring_bounds(chunk);
                for k in 0..2 {
                    lo[k] = lo[k].min(prev[k]);
                    hi[k] = hi[k].max(prev[k]);
                }
                prev = chunk[chunk.len() - 1];
                (lo, hi)
            })
            .collect();
    }

    fn edges<'b>(
        &'b self,
        mut keep: impl FnMut(Point, Point) -> bool + 'b,
    ) -> impl Iterator<Item = (Point, Point)> + 'b {
        let ring = self.outer;
        self.blocks
            .iter()
            .enumerate()
            .filter_map(move |(i, &(lo, hi))| {
                if !keep(lo, hi) {
                    return None;
                }
                let start = i * BLOCK;
                let mut prev = ring[if i == 0 { ring.len() - 1 } else { start - 1 }];
                Some(
                    ring[start..(start + BLOCK).min(ring.len())]
                        .iter()
                        .map(move |&end| (std::mem::replace(&mut prev, end), end)),
                )
            })
            .flatten()
    }

    pub(super) fn contains<const SCALE: i64>(&self, p: Point) -> bool {
        let inside = if self.blocks.is_empty() {
            point_in_ring::<SCALE>(p, self.outer)
        } else {
            // A ray to the right can only meet blocks at this height and
            // not entirely to its left. Never round a half-unit query.
            let edges = self
                .edges(|lo, hi| {
                    p[1] >= lo[1] * SCALE && p[1] <= hi[1] * SCALE && p[0] <= hi[0] * SCALE
                })
                .map(|(a, b)| (a.map(|v| v * SCALE), b.map(|v| v * SCALE)));
            locate(p, edges) != Location::Outside
        };
        inside && !self.holes.iter().any(|h| point_in_ring::<SCALE>(p, h))
    }

    pub(super) fn any_edge(
        &self,
        bounds: (Point, Point),
        mut test: impl FnMut(Point, Point) -> bool,
    ) -> bool {
        let outer = if self.blocks.is_empty() {
            super::any_ring_edge(self.outer, bounds, &mut test)
        } else {
            self.edges(|lo, hi| super::bounds_overlap((lo, hi), bounds))
                .any(|(a, b)| super::edge_overlaps_bounds(a, b, bounds) && test(a, b))
        };
        outer
            || self
                .holes
                .iter()
                .any(|h| super::any_ring_edge(h, bounds, &mut test))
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

    /// Same strict interior as fill_landing_ranges, clipped to the inclusive
    /// integer window. Only the parity of crossings outside the window can
    /// affect its interior. Keep coincident boundaries separate from parity.
    pub(crate) fn horizontal_landings(
        &self,
        poly: &OutlinePolygon,
        y: i64,
        (left, right): (i64, i64),
        work: &crate::budget::WorkBudget,
    ) -> Result<Vec<(i64, i64)>, crate::model::Failure> {
        let sort_cost = |n: usize| n as u64 * (1 + n.max(1).ilog2() as u64);
        let lo = i128::from(left) * 2;
        let hi = i128::from(right) * 2;
        let mut boundary = Vec::new();
        let mut scan = |index: &RingRows, ring: &[Point]| -> Result<_, crate::model::Failure> {
            work.charge(1)?;
            if y < index.lo[1]
                || y > index.hi[1]
                || right < index.lo[0]
                || left > index.hi[0]
                || ring.is_empty()
            {
                return Ok(Vec::new());
            }
            let mut crossings = Vec::new();
            let (mut before, mut after) = (false, false);
            work.charge(index.levels.len() as u64)?;
            for ids in index.buckets(y) {
                work.charge(ids.len() as u64)?;
                for &id in ids {
                    let i = id as usize;
                    let a = ring[i];
                    let b = ring[if i + 1 == ring.len() { 0 } else { i + 1 }];
                    if a[1] == y {
                        let end = if b[1] == y { b[0] } else { a[0] };
                        let x = (a[0].min(end), a[0].max(end));
                        if x.0 <= right && x.1 >= left {
                            boundary.push(x);
                        }
                    }
                    if let Some((n, d)) = super::slab_crossing(a, b, i128::from(y) * 2, 0) {
                        if n < lo * d {
                            before = !before;
                        } else if n > hi * d {
                            after = !after;
                        } else {
                            crossings.push((n, d));
                        }
                    }
                }
            }
            // A half nanometre beyond each bound includes the endpoint
            // after strict integer rounding without adding another point.
            if before {
                crossings.push((lo - 1, 1));
            }
            if after {
                crossings.push((hi + 1, 1));
            }
            work.charge(sort_cost(crossings.len()))?;
            Ok(super::crossing_intervals(&mut crossings))
        };
        let mut ranges = scan(&self.outer, &poly.outer)?;
        for (index, hole) in self.holes.iter().zip(&poly.holes) {
            if ranges.is_empty() {
                break;
            }
            let cut = scan(index, hole)?;
            if !cut.is_empty() {
                work.charge((ranges.len() + cut.len()) as u64)?;
                ranges = super::subtract_holes(ranges, std::iter::once(cut));
            }
        }
        work.charge(sort_cost(boundary.len()) + ranges.len() as u64)?;
        Ok(super::integer_landings(ranges, boundary))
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
    fn fill_blocks_keep_tangencies_closing_edges_and_holes_in_order() {
        for n in [63usize, 64, 65, 79, 80, 81, 145] {
            let poly = OutlinePolygon {
                outer: (0..n as i64).map(|i| [i - 40, i * 7 % 31 - 13]).collect(),
                holes: vec![vec![[-9, -6], [5, -4], [-1, 6]]],
            };
            let need = 4 * n.div_ceil(BLOCK);
            for capacity in [need - 1, need] {
                let mut fill = FillContacts::new(&poly, crate::ring_aabb(&poly.outer), capacity);
                for _ in 0..3 {
                    fill.prepare();
                    assert!(fill.blocks.is_empty());
                }
                fill.prepare();
                assert_eq!(!fill.blocks.is_empty(), n >= 64 && capacity == need);
                for &point in poly.outer.iter().chain(&poly.holes[0]) {
                    for bounds in [(point, point), (point, [point[0] + 7, point[1] + 3])] {
                        let mut hits = Vec::new();
                        assert!(!fill.any_edge(bounds, |a, b| {
                            hits.push((a, b));
                            false
                        }));
                        let mut expected = Vec::new();
                        for ring in std::iter::once(&poly.outer).chain(&poly.holes) {
                            for j in 0..ring.len() {
                                let a = ring[(j + ring.len() - 1) % ring.len()];
                                let b = ring[j];
                                if (0..2).all(|k| {
                                    a[k].min(b[k]) <= bounds.1[k] && a[k].max(b[k]) >= bounds.0[k]
                                }) {
                                    expected.push((a, b));
                                }
                            }
                        }
                        assert_eq!(hits, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn repeated_fill_queries_match_plain_scans_at_both_scales() {
        // Narrow notches on both sides of y=0, long vertical edges and a
        // retraced connection. Half-nanometre coordinates exercise BoxExact.
        let mut outer = vec![[-50, -36], [50, -36], [50, 27]];
        for x in (-23..=23).rev().map(|i| 2 * i) {
            outer.extend([[x + 1, 27], [x, -5 + x % 11], [x - 1, 27]]);
        }
        outer.extend([
            [-50, 27],
            [-50, 1],
            [-60, 1],
            [-60, -6],
            [-67, -6],
            [-67, 6],
            [-60, 6],
            [-60, 1],
            [-50, 1],
        ]);
        let mut poly = OutlinePolygon {
            outer,
            holes: vec![vec![[-15, -30], [8, -19], [10, -31]]],
        };
        for _ in 0..2 {
            let bounds = crate::ring_aabb(&poly.outer);
            let mut indexed = FillContacts::new(&poly, bounds, 10_000);
            let mut limited = FillContacts::new(&poly, bounds, 0);
            for x in -138..=104 {
                for y in -75..=56 {
                    indexed.prepare();
                    limited.prepare();
                    let p = [x, y];
                    let expected = point_in_ring::<2>(p, &poly.outer)
                        && !poly.holes.iter().any(|h| point_in_ring::<2>(p, h));
                    assert_eq!(indexed.contains::<2>(p), expected, "{p:?}");
                    assert_eq!(limited.contains::<2>(p), expected);
                    if x % 2 == 0 && y % 2 == 0 {
                        assert_eq!(indexed.contains::<1>([x / 2, y / 2]), expected);
                    }
                }
            }
            assert!(!indexed.blocks.is_empty());
            assert!(limited.blocks.is_empty());
            poly.outer.reverse();
            poly.holes[0].reverse();
        }
    }

    #[test]
    fn horizontal_landings_match_exact_slabs_clipped_after_rounding() {
        use crate::budget::WorkBudget;
        use crate::geometry::fill_landing_ranges;
        let mut comb = vec![[-50, -17], [50, -17], [50, 27]];
        for i in (-23..=23).rev() {
            let x = 2 * i;
            comb.extend([[x + 1, 27], [x, 5 + i % 4], [x - 1, 27]]);
        }
        comb.push([-50, 27]);
        let shapes = [
            OutlinePolygon {
                outer: comb,
                holes: vec![
                    vec![[-25, -7], [-23, 2], [-11, -8]],
                    vec![[0, -9], [9, -9], [9, 0], [0, 0]],
                ],
            },
            OutlinePolygon {
                outer: vec![[-21, 1], [0, -13], [37, -11], [13, 21], [0, 21]],
                holes: vec![vec![[-8, 0], [0, 0], [3, 3], [2, 8], [-8, 5]]],
            },
            // Two lobes with a retraced link, as in a fractured fill.
            OutlinePolygon {
                outer: vec![
                    [-50, 0],
                    [-50, -17],
                    [-2, -17],
                    [-2, 0],
                    [9, 0],
                    [9, -5],
                    [27, -5],
                    [27, 11],
                    [9, 11],
                    [9, 0],
                    [-2, 0],
                    [-2, 18],
                    [-50, 18],
                ],
                holes: vec![],
            },
        ];
        for mut poly in shapes {
            for _ in 0..2 {
                let index = PolygonRows::new(&poly);
                for y in -18..=28 {
                    let full = fill_landing_ranges(&poly, 0, y);
                    for x in [
                        -51, -50, -23, -8, -3, -2, -1, 0, 1, 7, 9, 10, 21, 35, 50, 51,
                    ] {
                        for end in [x, x + 1, x + 5, x + 19, 52] {
                            let expected: Vec<_> = full
                                .iter()
                                .map(|&(a, b)| (a.max(x), b.min(end)))
                                .filter(|&(a, b)| a <= b)
                                .collect();
                            let work = WorkBudget::new(Default::default());
                            let got = index
                                .horizontal_landings(&poly, y, (x, end), &work)
                                .unwrap();
                            assert_eq!(got, expected, "window {x}..={end}, y={y}");
                            assert!(work.used() > 0);
                        }
                    }
                }
                poly.outer.reverse();
                for h in &mut poly.holes {
                    h.reverse();
                }
            }
        }
    }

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
