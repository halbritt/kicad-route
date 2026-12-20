// Independent exact geometry for small oracle worlds. Each core is a
// closed box or a diagonal segment, expanded by a circular radius.
use crate::model::{Pad, Point, Shape, Track};
#[derive(Clone, Copy, Debug)]
pub struct Body {
    pub lo: Point,
    pub hi: Point,
    pub radius2: i64,
    is_track: bool,
    diagonal: Option<[Point; 2]>,
}
impl Body {
    pub fn pad(p: &Pad) -> Self {
        match p.shape {
            Shape::Circle { radius_nm: r } => Self {
                lo: p.at,
                hi: p.at,
                is_track: false,
                diagonal: None,
                radius2: 2 * r,
            },
            Shape::RoundRect {
                half_size_nm: h,
                radius_nm: r,
            } => Self {
                lo: [p.at[0] - h[0] + r, p.at[1] - h[1] + r],
                hi: [p.at[0] + h[0] - r, p.at[1] + h[1] - r],
                is_track: false,
                diagonal: None,
                radius2: 2 * r,
            },
            Shape::Rect { half_size_nm: h } => Self {
                lo: [p.at[0] - h[0], p.at[1] - h[1]],
                hi: [p.at[0] + h[0], p.at[1] + h[1]],
                is_track: false,
                diagonal: None,
                radius2: 0,
            },
            Shape::Union { .. }
            | Shape::BoxExact { .. }
            | Shape::Capsule { .. }
            | Shape::ConvexPolygon { .. } => {
                unimplemented!("use 2x/polygon oracle for M3.1 shapes")
            }
        }
    }
    pub fn track(t: &Track) -> Self {
        Self::segment(t.start, t.end, t.width_nm)
    }
    pub fn segment(a: Point, b: Point, radius2: i64) -> Self {
        let axial = a[0] == b[0] || a[1] == b[1];
        assert!(axial || a[0].abs_diff(b[0]) == a[1].abs_diff(b[1]));
        Self {
            lo: [a[0].min(b[0]), a[1].min(b[1])],
            hi: [a[0].max(b[0]), a[1].max(b[1])],
            radius2,
            is_track: true,
            diagonal: (!axial).then_some([a, b]),
        }
    }
    pub fn distance4(self, other: Self) -> i64 {
        let a = [self.lo, self.hi];
        let b = [other.lo, other.hi];
        match (self.diagonal, other.diagonal) {
            (None, None) => 4 * gap_squared(a, b),
            (Some(x), Some(y)) => 2 * gap_squared(rotate(x), rotate(y)),
            (Some(x), None) => diagonal_to_box(x, b),
            (None, Some(y)) => diagonal_to_box(y, a),
        }
    }
    pub fn contacts(self, other: Self) -> bool {
        if self.radius2 == 0 && other.radius2 == 0 {
            return (0..2).all(|k| self.hi[k].min(other.hi[k]) - self.lo[k].max(other.lo[k]) >= 1);
        }
        let radius2 = 2 * (self.radius2 / 2 + other.radius2 / 2 - 1);
        radius2 >= 0 && self.distance4(other) <= radius2 * radius2
    }
    /// For a rounded box, the minimum total span equals the shorter
    /// core dimension plus the diameter. The cap must penetrate by the
    /// smaller feature radius. All distances below are doubled.
    pub fn accepts_landing(self, cap: Self) -> bool {
        let distance4 = self.distance4(cap);
        let own = 2 * (self.radius2 / 2);
        let incoming = 2 * (cap.radius2 / 2);
        let span = if self.is_track {
            0
        } else {
            (self.hi[0] - self.lo[0]).min(self.hi[1] - self.lo[1])
        };
        let required = (own + span).min(incoming).max(2);
        let reach = own + incoming - required;
        reach >= 0 && distance4 <= reach * reach && self.contacts(cap)
    }
    pub fn accepts_clipped(self, cap: Self) -> bool {
        if self.is_track {
            self.accepts_landing(cap)
        } else {
            self.contacts(cap)
        }
    }
    pub fn violates(self, other: Self, clearance: i64) -> bool {
        let radius2 = self.radius2 + other.radius2 + 2 * clearance;
        self.distance4(other) < radius2 * radius2
    }
}

fn gap_squared([a, b]: [Point; 2], [c, d]: [Point; 2]) -> i64 {
    (0..2)
        .map(|k| (a[k] - d[k]).max(c[k] - b[k]).max(0).pow(2))
        .sum()
}

fn bounds(a: Point, b: Point) -> [Point; 2] {
    [
        [0, 1].map(|k| a[k].min(b[k])),
        [0, 1].map(|k| a[k].max(b[k])),
    ]
}

// Integral rotation scales squared lengths by two. Both diagonal
// directions become axial, including half-integer closest points.
fn rotate([a, b]: [Point; 2]) -> [Point; 2] {
    let uv = |[x, y]: Point| [x + y, x - y];
    bounds(uv(a), uv(b))
}

fn diagonal_to_box([a, b]: [Point; 2], rect: [Point; 2]) -> i64 {
    let [[x, y], [u, v]] = rect;
    let rotated = rotate([a, b]);
    let projected = [[x + y, x - v], [u + v, u - y]];
    // Check for an interior crossing along all separating axes before
    // considering the vertex-to-edge distances of the disjoint cores.
    if gap_squared(bounds(a, b), rect) == 0 && gap_squared(rotated, projected) == 0 {
        return 0;
    }
    let ends = [a, b].map(|p| 4 * gap_squared([p, p], rect));
    let corners =
        [[x, y], [u, y], [x, v], [u, v]].map(|p| 2 * gap_squared(rotate([p, p]), rotated));
    ends.into_iter().chain(corners).min().unwrap()
}
