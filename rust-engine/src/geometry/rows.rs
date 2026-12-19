//! A horizontal ray only meets edges whose closed y-interval covers its row.
//! Index the immutable outline by row ranges. Store very long edges once,
//! so the total number of references stays linear even for a comb shape.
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
    bottom: i64,
    top: i64,
    step: i64,
    rows: Vec<Vec<u32>>,
    long: Vec<u32>,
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
            bottom: lo[1],
            top: hi[1],
            step,
            rows: vec![Vec::new(); n],
            long: Vec::new(),
        };
        for (i, &a) in ring.iter().enumerate() {
            let b = ring[(i + 1) % ring.len()];
            let first = index.row(a[1].min(b[1]));
            let last = index.row(a[1].max(b[1]));
            let id = u32::try_from(i).expect("bounded ring size");
            if last - first >= 4 {
                index.long.push(id);
            } else {
                for ids in &mut index.rows[first..=last] {
                    ids.push(id);
                }
            }
        }
        index
    }

    fn row(&self, y: i64) -> usize {
        ((y - self.bottom) / self.step) as usize
    }

    fn location(&self, p: Point, ring: &[Point]) -> Location {
        if p[1] < self.bottom || p[1] > self.top || ring.len() < 3 {
            return Location::Outside;
        }
        let edges = self.rows[self.row(p[1])]
            .iter()
            .chain(&self.long)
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
