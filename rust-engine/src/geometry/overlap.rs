//! Positive-area contact between filled regions. Sweep the edges once, testing
//! proper crossings at entry and exact fill intervals between vertex rows.
use super::{
    crossing_intervals, intervals_overlap_rational, orientation, ring_bounds, subtract_holes,
    Interval, Point, Rational,
};

#[derive(Copy, Clone)]
struct Edge {
    low: Point,
    high: Point,
    polygon: usize,
    ring: usize,
}

impl Edge {
    fn crosses(self, other: Self) -> bool {
        let (a, b, c, d) = (self.low, self.high, other.low, other.high);
        if a[0].max(b[0]) < c[0].min(d[0]) || c[0].max(d[0]) < a[0].min(b[0]) {
            return false;
        }
        orientation(a, b, c).signum() * orientation(a, b, d).signum() < 0
            && orientation(c, d, a).signum() * orientation(c, d, b).signum() < 0
    }

    // py is twice the ordinate of an interior slab sample. Since the active
    // edges ascend strictly, every denominator is positive. The coordinate
    // bound keeps products of these unreduced fractions within i128.
    fn crossing(self, py: i128) -> Rational {
        let [x, y] = self.low.map(i128::from);
        let [u, v] = self.high.map(i128::from);
        (2 * x * (v - y) + (py - 2 * y) * (u - x), v - y)
    }
}

fn slab(active: &mut [Edge], py: i128, scratch: &mut Vec<Rational>) -> Vec<Interval> {
    active.sort_unstable_by_key(|e| e.ring);
    if active.first().is_none_or(|edge| edge.ring != 0) {
        return Vec::new();
    }
    let mut rings = active.chunk_by(|a, b| a.ring == b.ring).map(|ring| {
        scratch.clear();
        scratch.extend(ring.iter().map(|e| e.crossing(py)));
        crossing_intervals(scratch)
    });
    subtract_holes(rings.next().unwrap(), rings)
}

fn sweep_events(
    polygons: [(&[Point], &[Vec<Point>]); 2],
    first: i64,
    last: i64,
) -> (Vec<i64>, Vec<Edge>) {
    let mut rows = Vec::new();
    let mut edges = Vec::new();
    for (polygon, (outer, holes)) in polygons.into_iter().enumerate() {
        for (ring, points) in std::iter::once(outer)
            .chain(holes.iter().map(Vec::as_slice))
            .enumerate()
        {
            // Keep a vertex event when either incident edge survives.
            // Always keep the first vertex for the closing edge.
            let mut previous = true;
            for (&a, &b) in points.iter().zip(points.iter().cycle().skip(1)) {
                let (low, high) = if a[1] <= b[1] { (a, b) } else { (b, a) };
                let keep = high[1] >= first && low[1] <= last;
                if previous || keep {
                    rows.push(a[1]);
                }
                previous = keep;
                if !keep {
                    continue;
                }
                edges.push(Edge {
                    low,
                    high,
                    polygon,
                    ring,
                });
            }
        }
    }
    (rows, edges)
}

pub fn filled_polygons_overlap(
    outer_a: &[Point],
    holes_a: &[Vec<Point>],
    outer_b: &[Point],
    holes_b: &[Vec<Point>],
) -> bool {
    let (alo, ahi) = ring_bounds(outer_a);
    let (blo, bhi) = ring_bounds(outer_b);
    let bottom = alo[1].max(blo[1]);
    let top = ahi[1].min(bhi[1]);
    if bottom >= top || ahi[0] <= blo[0] || bhi[0] <= alo[0] {
        return false;
    }
    // Crossings require both edges at the same ordinate. Include hole
    // extents too, so pruning does not assume valid nesting. Keep the
    // original endpoints for exact orientations and slab interpolation.
    let extent = |lo: Point, hi: Point, holes: &[Vec<Point>]| {
        holes
            .iter()
            .flatten()
            .fold((lo[1], hi[1]), |(a, b), p| (a.min(p[1]), b.max(p[1])))
    };
    let (a0, a1) = extent(alo, ahi, holes_a);
    let (b0, b1) = extent(blo, bhi, holes_b);
    let (mut rows, mut edges) = sweep_events(
        [(outer_a, holes_a), (outer_b, holes_b)],
        a0.max(b0),
        a1.min(b1),
    );
    rows.sort_unstable();
    rows.dedup();
    edges.sort_unstable_by_key(|edge| edge.low[1]);
    let mut active: [Vec<Edge>; 2] = Default::default();
    let mut cursor = 0;
    let mut scratch = Vec::new();
    for row in rows.windows(2) {
        let y = row[0];
        // A departing edge can only touch a new edge at an endpoint. A
        // horizontal edge can properly cross a continuing edge, so test it
        // once at this row but never include it in the next open slab.
        for set in &mut active {
            set.retain(|edge| edge.high[1] > y);
        }
        while cursor < edges.len() && edges[cursor].low[1] == y {
            let e = edges[cursor];
            cursor += 1;
            if active[1 - e.polygon].iter().any(|&other| e.crosses(other)) {
                return true;
            }
            if e.high[1] > y {
                active[e.polygon].push(e);
            }
        }
        if y < bottom || y >= top || active.iter().any(Vec::is_empty) {
            continue;
        }
        let py = i128::from(y) + i128::from(row[1]);
        let a = slab(&mut active[0], py, &mut scratch);
        if !a.is_empty() && intervals_overlap_rational(&a, &slab(&mut active[1], py, &mut scratch))
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::exhaustive_overlap;

    #[test]
    fn sweep_keeps_both_endpoints_of_spanning_edges_and_boundary_contacts() {
        let mut strip = vec![[-3, -40], [3, -40], [3, 40], [-3, 40]];
        strip.extend((-39..40).rev().map(|y| [-3, y]));
        let probe = [[0, -1], [5, -1], [5, 1], [0, 1]];
        for polygons in [
            (strip.as_slice(), probe.as_slice()),
            (probe.as_slice(), strip.as_slice()),
        ] {
            let (a, b) = polygons;
            let (rows, edges) = sweep_events([(a, &[]), (b, &[])], -1, 1);
            // Four probe edges, four short edges touching [-1, 1],
            // and one edge that spans the band without a vertex in it.
            assert_eq!(edges.len(), 9);
            for edge in edges {
                assert!(rows.contains(&edge.low[1]));
                assert!(rows.contains(&edge.high[1]));
            }
            assert!(filled_polygons_overlap(a, &[], b, &[]));
        }
    }

    #[test]
    fn sweep_matches_full_scan_across_holes_and_horizontal_edges() {
        let frame = [[-15, -100], [15, -100], [15, 100], [-15, 100]];
        let cuts = [
            vec![[-12, -90], [-2, -90], [-2, 90], [-12, 90]],
            vec![[2, -5], [7, -85], [13, -5], [9, 70]],
        ];
        for y in [-101, -100, -92, -90, -86, -6, -5, 0, 68, 89, 90, 98, 100] {
            for x in -19..=16 {
                for mut probe in [
                    [[x, y], [x + 3, y], [x + 3, y + 2], [x, y + 2]],
                    [[x, y], [x + 3, y - 2], [x + 5, y + 1], [x + 1, y + 1]],
                ] {
                    let expected = exhaustive_overlap(&frame, &cuts, &probe, &[]);
                    assert_eq!(
                        filled_polygons_overlap(&frame, &cuts, &probe, &[]),
                        expected
                    );
                    probe.reverse();
                    assert_eq!(
                        filled_polygons_overlap(&probe, &[], &frame, &cuts),
                        expected
                    );
                }
            }
        }
    }
}
