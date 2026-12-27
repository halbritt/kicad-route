//! Exact swept-copper tests. Distances are compared as integer fractions;
//! no raster sampling, floating point tolerances, or square roots.
use crate::model::{
    BoardOutline, CopperGraphic, DrillShape, GraphicShape, MaskAperture, Pad, PadGeometry, Point,
    RuleArea, Shape, Track, Via,
};
pub(crate) fn sub(a: Point, b: Point) -> [i128; 2] {
    [
        i128::from(a[0]) - i128::from(b[0]),
        i128::from(a[1]) - i128::from(b[1]),
    ]
}
pub(crate) fn dot(a: [i128; 2], b: [i128; 2]) -> i128 {
    a[0] * b[0] + a[1] * b[1]
}
pub(crate) fn cross(a: [i128; 2], b: [i128; 2]) -> i128 {
    a[0] * b[1] - a[1] * b[0]
}
fn sq(v: i128) -> i128 {
    v.checked_mul(v)
        .expect("validated coordinate range bounds squares")
}
fn compare(a: i128, b: i128, inclusive: bool) -> bool {
    if inclusive {
        a <= b
    } else {
        a < b
    }
}

// For an axial segment (including a point) the bounding box is the
// segment itself. The nearest points of two closed boxes can be chosen
// independently along x and y. Keep the original doubled-distance test
// so a half-nanometre gap and a zero-gap touch remain distinguishable.
#[inline]
fn boxes_near(a: Point, b: Point, lo: Point, hi: Point, gap2: i128, inclusive: bool) -> bool {
    let delta = |i: usize| {
        let left = a[i].min(b[i]).max(lo[i]);
        let right = a[i].max(b[i]).min(hi[i]);
        i128::from(left.saturating_sub(right).max(0))
    };
    let (x, y) = (delta(0), delta(1));
    // With all three nonnegative values below 2^30, four times the sum
    // of two squares is strictly below 2^63. Keep the wide path for
    // larger clearances and probes well beyond the board.
    if ((x | y | gap2) as u128) < 1 << 30 {
        let (x, y, d) = (x as i64, y as i64, gap2 as i64);
        // Subtracting one implements a strict integer bound even at zero.
        return 4 * (x * x + y * y) <= d * d - i64::from(!inclusive);
    }
    compare(4 * (x * x + y * y), sq(gap2), inclusive)
}

// An interior projection has squared distance area² / length², where
// area is the cross product and length2 is the squared segment length.
#[inline]
fn normal_near(area: i128, length2: i128, gap2: i128, inclusive: bool) -> bool {
    compare(
        4 * sq(area),
        sq(gap2)
            .checked_mul(length2)
            .expect("validated geometry product"),
        inclusive,
    )
}

// gap2 is twice the physical distance, retaining odd-nm half widths exactly.
#[inline]
pub fn point_near_segment(p: Point, a: Point, b: Point, gap2: i128, inclusive: bool) -> bool {
    if gap2 < 0 {
        return false;
    }
    if a[0] == b[0] || a[1] == b[1] {
        return boxes_near(a, b, p, p, gap2, inclusive);
    }
    let v = sub(b, a);
    let w = sub(p, a);
    let len2 = dot(v, v);
    let projection = dot(w, v);
    if len2 == 0 || projection <= 0 {
        return compare(4 * dot(w, w), sq(gap2), inclusive);
    }
    if projection >= len2 {
        let e = sub(p, b);
        return compare(4 * dot(e, e), sq(gap2), inclusive);
    }
    normal_near(cross(v, w), len2, gap2, inclusive)
}
pub(crate) fn orientation(a: Point, b: Point, c: Point) -> i128 {
    cross(sub(b, a), sub(c, a))
}
fn on(a: Point, b: Point, p: Point) -> bool {
    (0..2).all(|i| p[i] >= a[i].min(b[i]) && p[i] <= a[i].max(b[i]))
}
#[inline]
pub fn intersects(a: Point, b: Point, c: Point, d: Point) -> bool {
    let (o1, o2, o3, o4) = (
        orientation(a, b, c),
        orientation(a, b, d),
        orientation(c, d, a),
        orientation(c, d, b),
    );
    (o1 == 0 && on(a, b, c))
        || (o2 == 0 && on(a, b, d))
        || (o3 == 0 && on(c, d, a))
        || (o4 == 0 && on(c, d, b))
        || (o1.signum() * o2.signum() < 0 && o3.signum() * o4.signum() < 0)
}
#[inline]
pub fn segments_near(a: Point, b: Point, c: Point, d: Point, gap2: i128, inclusive: bool) -> bool {
    if gap2 < 0 {
        return false;
    }
    if a == b {
        return point_near_segment(a, c, d, gap2, inclusive);
    }
    if c == d {
        return point_near_segment(c, a, b, gap2, inclusive);
    }
    if c[0] == d[0] || c[1] == d[1] {
        let lo = [c[0].min(d[0]), c[1].min(d[1])];
        let hi = [c[0].max(d[0]), c[1].max(d[1])];
        return segment_near_rect(a, b, lo, hi, gap2, inclusive);
    }
    if a[0] == b[0] || a[1] == b[1] {
        let lo = [a[0].min(b[0]), a[1].min(b[1])];
        let hi = [a[0].max(b[0]), a[1].max(b[1])];
        return segment_near_rect(c, d, lo, hi, gap2, inclusive);
    }
    // Minimize distance to CD along the full line through A and B.
    // Distance to a convex segment is convex, so a minimum falling
    // outside AB can be clamped to its nearer endpoint.
    let v = sub(b, a);
    let x = sub(c, a);
    let y = sub(d, a);
    let first = cross(v, x);
    let last = cross(v, y);
    if (first < 0 && last > 0) || (first > 0 && last < 0) {
        // CD cuts the line at A + t v, t = cross(x,y)/(last-first).
        let (num, den) = if last > first {
            (cross(x, y), last - first)
        } else {
            (cross(y, x), first - last)
        };
        if num < 0 {
            return point_near_segment(a, c, d, gap2, inclusive);
        }
        if num > den {
            return point_near_segment(b, c, d, gap2, inclusive);
        }
        return gap2 > 0 || inclusive;
    }
    // Both endpoints are on one side. Project the closer one. In
    // the parallel case either endpoint gives a minimum on the line.
    let (w, area) = if first.unsigned_abs() <= last.unsigned_abs() {
        (x, first)
    } else {
        (y, last)
    };
    let t = dot(v, w);
    if t <= 0 {
        return point_near_segment(a, c, d, gap2, inclusive);
    }
    let length = dot(v, v);
    if t >= length {
        return point_near_segment(b, c, d, gap2, inclusive);
    }
    normal_near(area, length, gap2, inclusive)
}
#[inline]
pub fn segment_near_rect(
    a: Point,
    b: Point,
    lo: Point,
    hi: Point,
    gap2: i128,
    inclusive: bool,
) -> bool {
    if gap2 < 0 {
        return false;
    }
    let close = boxes_near(a, b, lo, hi, gap2, inclusive);
    if !close || a[0] == b[0] || a[1] == b[1] {
        return close;
    }
    // A diagonal has just one supporting corner on each side. An interior
    // minimum must either cross the box or have its normal through the
    // nearest supporting corner. All other minima occur at a segment end.
    let (x0, x1) = if b[1] > a[1] {
        (hi[0], lo[0])
    } else {
        (lo[0], hi[0])
    };
    let (y0, y1) = if b[0] > a[0] {
        (lo[1], hi[1])
    } else {
        (hi[1], lo[1])
    };
    let v = sub(b, a);
    let min = sub([x0, y0], a);
    let first = cross(v, min);
    let (w, area) = if first > 0 {
        (min, first)
    } else {
        let max = sub([x1, y1], a);
        let last = cross(v, max);
        if last >= 0 {
            // The infinite line meets the box. Either the segment does
            // too, or both coordinate gaps are minimized by the same
            // endpoint in the direction of that intersection.
            return true;
        }
        (max, last)
    };
    // Distance to a convex set along a line is convex. Clamp the
    // supporting corner's projection, then evaluate just that minimum.
    let t = dot(v, w);
    if t <= 0 {
        return boxes_near(a, a, lo, hi, gap2, inclusive);
    }
    let length = dot(v, v);
    if t >= length {
        return boxes_near(b, b, lo, hi, gap2, inclusive);
    }
    normal_near(area, length, gap2, inclusive)
}
#[inline]
pub(crate) fn track_near_core(
    a: Point,
    b: Point,
    width: i64,
    clearance: i64,
    lo: Point,
    hi: Point,
    radius: i64,
    inclusive: bool,
) -> bool {
    let gap2 = i128::from(width) + 2 * (i128::from(clearance) + i128::from(radius));
    segment_near_rect(a, b, lo, hi, gap2, inclusive)
}
#[inline]
pub(crate) fn track_near_core_2x(
    a: Point,
    b: Point,
    width: i64,
    clearance: i64,
    lo2: Point,
    hi2: Point,
    radius2: i64,
    inclusive: bool,
) -> bool {
    let a2 = [a[0] * 2, a[1] * 2];
    let b2 = [b[0] * 2, b[1] * 2];
    let gap4 = 2 * i128::from(width) + 4 * i128::from(clearance) + 2 * i128::from(radius2);
    segment_near_rect(a2, b2, lo2, hi2, gap4, inclusive)
}
#[inline]
pub fn point_in_convex_poly(p: Point, verts: &[Point]) -> bool {
    if verts.len() < 3 {
        return false;
    }
    let n = verts.len();
    (0..n).all(|i| cross(sub(verts[(i + 1) % n], verts[i]), sub(p, verts[i])) >= 0)
}
#[inline]
pub fn track_near_convex_poly(
    a: Point,
    b: Point,
    width: i64,
    clearance: i64,
    verts: &[Point],
    radius: i64,
    inclusive: bool,
) -> bool {
    let gap2 = i128::from(width) + 2 * (i128::from(clearance) + i128::from(radius));
    if gap2 < 0 || verts.len() < 3 {
        return false;
    }
    if point_in_convex_poly(a, verts) || point_in_convex_poly(b, verts) {
        return gap2 > 0 || inclusive;
    }
    let n = verts.len();
    (0..n).any(|i| segments_near(a, b, verts[i], verts[(i + 1) % n], gap2, inclusive))
}
pub(crate) fn is_ccw_convex_polygon(verts: &[Point]) -> bool {
    let n = verts.len();
    if !(3..=64).contains(&n) {
        return false;
    }
    for i in 0..n {
        let a = verts[i];
        let b = verts[(i + 1) % n];
        let c = verts[(i + 2) % n];
        if cross(sub(b, a), sub(c, b)) <= 0 {
            return false;
        }
    }
    let k = (0..n)
        .min_by_key(|&i| (verts[i][1], verts[i][0]))
        .expect("nonempty");
    for j in 1..(n - 1) {
        let p = verts[(k + j) % n];
        let q = verts[(k + j + 1) % n];
        if cross(sub(p, verts[k]), sub(q, verts[k])) <= 0 {
            return false;
        }
    }
    true
}
pub(crate) fn is_valid_closed_ring(ring: &[Point]) -> bool {
    let n = ring.len();
    if n < 3 {
        return false;
    }
    // At 4096 vertices the wide span array alone occupies 256 KiB.
    if n >= 4096 && ring.iter().flatten().all(|&v| v.unsigned_abs() < 1 << 30) {
        return check_compact_spans(ring);
    }
    check_wide_spans(ring)
}

// Each delta fits a signed 32-bit word. Products for the oriented area
// and line offset fit in 61 bits before subtraction. Accumulate the area
// in the same wide type as the general path.
fn check_compact_spans(ring: &[Point]) -> bool {
    let mut area2 = 0i128;
    let mut spans = Vec::with_capacity(ring.len());
    let mut a = ring[ring.len() - 1];
    for &b in ring {
        let dx = (b[0] - a[0]) as i32;
        let dy = (b[1] - a[1]) as i32;
        if dx == 0 && dy == 0 {
            return false;
        }
        area2 += i128::from(a[0] * b[1] - b[0] * a[1]);
        let (mut u, mut v) = (dx.unsigned_abs(), dy.unsigned_abs());
        while v != 0 {
            (u, v) = (v, u % v);
        }
        let direction = [dx / u as i32, dy / u as i32];
        let offset = i64::from(direction[0]) * a[1] - i64::from(direction[1]) * a[0];
        let axis = usize::from(dx == 0);
        // Group identical oriented lines, then sort by interval start.
        // A collision can only add a potential overlap: any such group
        // falls back to the exact line test below. Bias the two signed
        // endpoints to make unsigned order match coordinate order.
        let line = (offset as u64)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .wrapping_add(((direction[0] as u32 as u64) << 32) | direction[1] as u32 as u64);
        let lo = (a[axis].min(b[axis]) as i32 as u32) ^ 0x8000_0000;
        let hi = (a[axis].max(b[axis]) as i32 as u32) ^ 0x8000_0000;
        spans.push((u128::from(line) << 64) | (u128::from(lo) << 32) | u128::from(hi));
        a = b;
    }
    if area2 == 0 {
        return false;
    }
    spans.sort_unstable();
    // Non-overlapping neighbors imply disjoint intervals throughout
    // each group, including any subset with the same exact line.
    spans
        .windows(2)
        .all(|w| w[0] >> 64 != w[1] >> 64 || w[0] as u32 <= (w[1] >> 32) as u32)
        || check_wide_spans(ring)
}

fn check_wide_spans(ring: &[Point]) -> bool {
    let n = ring.len();
    let mut area2: i128 = 0;
    let mut spans = Vec::with_capacity(n);
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        if a == b {
            return false;
        }
        area2 += i128::from(a[0]) * i128::from(b[1]) - i128::from(b[0]) * i128::from(a[1]);
        let [dx, dy] = sub(b, a);
        let divisor = gcd_u128(dx.unsigned_abs(), dy.unsigned_abs()) as i128;
        let direction = [dx / divisor, dy / divisor];
        let offset = cross(direction, [i128::from(a[0]), i128::from(a[1])]);
        let axis = usize::from(dx == 0);
        spans.push((
            (direction, offset),
            a[axis].min(b[axis]),
            a[axis].max(b[axis]),
        ));
    }
    if area2 == 0 {
        return false;
    }
    // KiCad can fracture holes with an out-and-back cut. Its two directions
    // cancel in the point-in-polygon test. Traversing a perimeter twice in
    // the same direction can erase an entire copper island in that test.
    spans.sort_unstable();
    spans.windows(2).all(|pair| {
        let (line, _, end) = pair[0];
        let (next_line, start, _) = pair[1];
        line != next_line || end <= start
    })
}
pub(crate) fn is_valid_simple_ring(ring: &[Point]) -> bool {
    is_simple_ring_by(ring, intersects)
}

/// Check the ring and test each pair of nonadjacent edges with overlapping
/// bounding boxes. The predicate must reject all intersections.
pub(crate) fn is_simple_ring_by(
    ring: &[Point],
    conflict: impl Fn(Point, Point, Point, Point) -> bool,
) -> bool {
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let mut area2: i128 = 0;
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        if a == b {
            return false;
        }
        area2 += i128::from(a[0]) * i128::from(b[1]) - i128::from(b[0]) * i128::from(a[1]);
        let prev = ring[(i + n - 1) % n];
        let e1 = sub(a, prev);
        let e2 = sub(b, a);
        if cross(e1, e2) == 0 && dot(e1, e2) < 0 {
            return false;
        }
    }
    if area2 == 0 {
        return false;
    }
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        let amin_x = a[0].min(b[0]);
        let amax_x = a[0].max(b[0]);
        let amin_y = a[1].min(b[1]);
        let amax_y = a[1].max(b[1]);
        for j in (i + 2)..n {
            if i == 0 && j == n - 1 {
                continue;
            }
            let c = ring[j];
            let d = ring[(j + 1) % n];
            if c[0].max(d[0]) < amin_x
                || c[0].min(d[0]) > amax_x
                || c[1].max(d[1]) < amin_y
                || c[1].min(d[1]) > amax_y
            {
                continue;
            }
            if conflict(a, b, c, d) {
                return false;
            }
        }
    }
    true
}
pub(crate) fn rings_cross(r1: &[Point], r2: &[Point]) -> bool {
    let n1 = r1.len();
    let n2 = r2.len();
    for i in 0..n1 {
        let a = r1[i];
        let b = r1[(i + 1) % n1];
        let amin_x = a[0].min(b[0]);
        let amax_x = a[0].max(b[0]);
        let amin_y = a[1].min(b[1]);
        let amax_y = a[1].max(b[1]);
        for j in 0..n2 {
            let c = r2[j];
            let d = r2[(j + 1) % n2];
            if c[0].max(d[0]) < amin_x
                || c[0].min(d[0]) > amax_x
                || c[1].max(d[1]) < amin_y
                || c[1].min(d[1]) > amax_y
            {
                continue;
            }
            if intersects(a, b, c, d) {
                return true;
            }
        }
    }
    false
}
pub(crate) fn is_valid_arc(start: Point, mid: Point, end: Point) -> bool {
    if start == mid || mid == end || start == end {
        return false;
    }
    orientation(start, mid, end) != 0 || dot(sub(mid, start), sub(end, mid)) > 0
}

const MAX_ARC_CENTER_OFFSET_NM: i128 = 100_000_000_000_000;

/// Numerators and common signed denominator of the circumcenter, relative to start.
fn arc_center(m: [i128; 2], b: [i128; 2]) -> ([i128; 2], i128) {
    let m2 = dot(m, m);
    let b2 = dot(b, b);
    (
        [m2 * b[1] - b2 * m[1], b2 * m[0] - m2 * b[0]],
        2 * cross(m, b),
    )
}

pub(crate) fn is_ultra_large_major_arc(start: Point, mid: Point, end: Point) -> bool {
    if dot(sub(start, mid), sub(end, mid)) < 0 {
        return false;
    }
    let (start, end) = (start.min(end), start.max(end));
    let ([x, y], d) = arc_center(sub(mid, start), sub(end, start));
    d != 0 && x.abs().max(y.abs()) / d.abs() > MAX_ARC_CENTER_OFFSET_NM
}

pub fn point_in_simple_polygon(p: Point, verts: &[Point]) -> bool {
    point_in_ring::<1>(p, verts)
}

mod rows;
use rows::point_in_ring;
pub(crate) use rows::{FillContacts, PolygonRows};

pub fn point_in_polygon_with_holes(p: Point, outer: &[Point], holes: &[Vec<Point>]) -> bool {
    point_in_simple_polygon(p, outer) && !holes.iter().any(|h| point_in_simple_polygon(p, h))
}
pub fn point_in_board_outline(p: Point, outline: &BoardOutline) -> bool {
    outline
        .polygons
        .iter()
        .any(|poly| point_in_polygon_with_holes(p, &poly.outer, &poly.holes))
}
#[inline]
pub fn track_near_pad(
    a: Point,
    b: Point,
    width: i64,
    clearance: i64,
    p: &Pad,
    inclusive: bool,
) -> bool {
    track_near_pad_shape(a, b, width, clearance, p.geometry(), inclusive)
}

fn track_near_pad_shape(
    a: Point,
    b: Point,
    width: i64,
    clearance: i64,
    p: PadGeometry<'_>,
    inclusive: bool,
) -> bool {
    match p.shape {
        Shape::Union { .. } => p
            .parts()
            .any(|part| track_near_pad_shape(a, b, width, clearance, part, inclusive)),
        Shape::Circle { radius_nm } => {
            track_near_core(a, b, width, clearance, p.at, p.at, *radius_nm, inclusive)
        }
        Shape::Rect { half_size_nm } => track_near_core(
            a,
            b,
            width,
            clearance,
            [p.at[0] - half_size_nm[0], p.at[1] - half_size_nm[1]],
            [p.at[0] + half_size_nm[0], p.at[1] + half_size_nm[1]],
            0,
            inclusive,
        ),
        Shape::RoundRect {
            half_size_nm: h,
            radius_nm: r,
        } => track_near_core(
            a,
            b,
            width,
            clearance,
            [p.at[0] - (h[0] - r), p.at[1] - (h[1] - r)],
            [p.at[0] + (h[0] - r), p.at[1] + (h[1] - r)],
            *r,
            inclusive,
        ),
        Shape::BoxExact {
            center_2x,
            half_size_2x,
            radius_2x,
        } => {
            let core_half = [half_size_2x[0] - radius_2x, half_size_2x[1] - radius_2x];
            track_near_core_2x(
                a,
                b,
                width,
                clearance,
                [center_2x[0] - core_half[0], center_2x[1] - core_half[1]],
                [center_2x[0] + core_half[0], center_2x[1] + core_half[1]],
                *radius_2x,
                inclusive,
            )
        }
        Shape::Capsule {
            start_nm,
            end_nm,
            width_nm,
        } => {
            let gap2 = i128::from(width) + i128::from(*width_nm) + 2 * i128::from(clearance);
            segments_near(a, b, *start_nm, *end_nm, gap2, inclusive)
        }
        Shape::ConvexPolygon {
            vertices,
            radius_nm,
        } => track_near_convex_poly(a, b, width, clearance, vertices, *radius_nm, inclusive),
    }
}
// Native integer-nm contact rounding can leave a sub-nm diagonal overlap open.
// Require a full 1 nm of overlap after flooring each track half-width. This
// changes connectivity only: clearance calls retain full widths and gap rules.
pub(crate) const CONTACT_OVERLAP_NM: i64 = 1;

pub fn track_connects_pad(t: &Track, p: &Pad) -> bool {
    track_contacts_pad_shape(t, p.geometry(), CONTACT_OVERLAP_NM)
}

/// A wide route can land on a narrower pad without engulfing the entire pad.
fn pad_landing_depth(part: PadGeometry<'_>, route_radius: i64) -> i64 {
    let pad_radius = match part.shape {
        Shape::Circle { radius_nm } => *radius_nm,
        Shape::Rect { half_size_nm: h }
        | Shape::RoundRect {
            half_size_nm: h, ..
        } => h[0].min(h[1]),
        Shape::BoxExact {
            half_size_2x: h, ..
        } => h[0].min(h[1]) / 2,
        Shape::Capsule { width_nm, .. } => width_nm / 2,
        Shape::ConvexPolygon { .. } => {
            // The smaller axial extent bounds the polygon's intrinsic width from above.
            let (lo, hi) = part.copper_bounds();
            ((hi[0] - lo[0]).min(hi[1] - lo[1]) + 1) / 2
        }
        Shape::Union { .. } => unreachable!("landing depth applies to a single copper primitive"),
    };
    route_radius.min(pad_radius).max(CONTACT_OVERLAP_NM)
}

pub(crate) fn track_lands_on_pad(t: &Track, p: &Pad) -> bool {
    p.geometry()
        .parts()
        .any(|part| track_contacts_pad_shape(t, part, pad_landing_depth(part, t.width_nm / 2)))
}

fn track_contacts_pad_shape(t: &Track, p: PadGeometry<'_>, depth: i64) -> bool {
    let w = (t.width_nm / 2) * 2;
    match p.shape {
        Shape::Union { .. } => p
            .parts()
            .any(|part| track_contacts_pad_shape(t, part, depth)),
        Shape::Circle { .. }
        | Shape::Rect { .. }
        | Shape::RoundRect { .. }
        | Shape::ConvexPolygon { .. } => track_near_pad_shape(t.start, t.end, w, -depth, p, true),
        Shape::BoxExact {
            center_2x,
            half_size_2x,
            radius_2x,
        } => {
            let r2 = (radius_2x / 2) * 2;
            let half2 = [
                (half_size_2x[0] / 2) * 2 - r2,
                (half_size_2x[1] / 2) * 2 - r2,
            ];
            track_near_core_2x(
                t.start,
                t.end,
                w,
                -depth,
                [center_2x[0] - half2[0], center_2x[1] - half2[1]],
                [center_2x[0] + half2[0], center_2x[1] + half2[1]],
                r2,
                true,
            )
        }
        Shape::Capsule {
            start_nm,
            end_nm,
            width_nm,
        } => {
            let gap2 = i128::from(w) + i128::from((width_nm / 2) * 2) - 2 * i128::from(depth);
            segments_near(t.start, t.end, *start_nm, *end_nm, gap2, true)
        }
    }
}

pub fn tracks_connect(a: &Track, b: &Track) -> bool {
    let gap2 = 2
        * (i128::from(a.width_nm / 2) + i128::from(b.width_nm / 2)
            - i128::from(CONTACT_OVERLAP_NM));
    segments_near(a.start, a.end, b.start, b.end, gap2, true)
}

/// At a routed junction the narrower trace reaches into the wider copper
/// by its own radius. Two barely overlapping round caps form a narrow neck.
pub(crate) fn tracks_land_together(a: &Track, b: &Track) -> bool {
    let ra = a.width_nm / 2;
    let rb = b.width_nm / 2;
    let distance = ra.max(rb).min(ra + rb - CONTACT_OVERLAP_NM);
    segments_near(
        a.start,
        a.end,
        b.start,
        b.end,
        2 * i128::from(distance),
        true,
    )
}

fn sat_convex_polys_overlap_2x_1nm(a2: &[Point], b2: &[Point]) -> bool {
    let check_edges = |poly: &[Point], other: &[Point]| -> bool {
        let n = poly.len();
        for i in 0..n {
            let e0 = poly[i];
            let e1 = poly[(i + 1) % n];
            let e = sub(e1, e0);
            let out_n = [e[1], -e[0]];
            let n2 = dot(out_n, out_n);
            let max_pen = other
                .iter()
                .map(|&q| dot(sub(e0, q), out_n))
                .max()
                .unwrap_or(0);
            if max_pen <= 0 || sq(max_pen) < 4 * n2 {
                return false;
            }
        }
        true
    };
    check_edges(a2, b2) && check_edges(b2, a2)
}

pub fn sat_convex_polys_overlap_1nm(a: &[Point], b: &[Point]) -> bool {
    if a.len() < 3 || b.len() < 3 {
        return false;
    }
    let a2: Vec<Point> = a.iter().map(|p| [p[0] * 2, p[1] * 2]).collect();
    let b2: Vec<Point> = b.iter().map(|p| [p[0] * 2, p[1] * 2]).collect();
    sat_convex_polys_overlap_2x_1nm(&a2, &b2)
}

enum ConnCore2x {
    Box { lo2: Point, hi2: Point },
    Capsule { a2: Point, b2: Point },
    Poly { verts2: Vec<Point> },
}

impl ConnCore2x {
    fn from_primitive(p: PadGeometry<'_>) -> (Self, i64) {
        Self::with_dimensions(p, |v| (v / 2) * 2)
    }

    fn with_dimensions(p: PadGeometry<'_>, dimension_2x: impl Fn(i64) -> i64) -> (Self, i64) {
        match p.shape {
            Shape::Union { .. } => unreachable!("contact cores represent single primitives"),
            Shape::Circle { radius_nm } => (
                Self::Box {
                    lo2: [p.at[0] * 2, p.at[1] * 2],
                    hi2: [p.at[0] * 2, p.at[1] * 2],
                },
                radius_nm * 2,
            ),
            Shape::Rect { half_size_nm: h } => (
                Self::Box {
                    lo2: [(p.at[0] - h[0]) * 2, (p.at[1] - h[1]) * 2],
                    hi2: [(p.at[0] + h[0]) * 2, (p.at[1] + h[1]) * 2],
                },
                0,
            ),
            Shape::RoundRect {
                half_size_nm: h,
                radius_nm: r,
            } => (
                Self::Box {
                    lo2: [(p.at[0] - (h[0] - r)) * 2, (p.at[1] - (h[1] - r)) * 2],
                    hi2: [(p.at[0] + (h[0] - r)) * 2, (p.at[1] + (h[1] - r)) * 2],
                },
                r * 2,
            ),
            Shape::BoxExact {
                center_2x,
                half_size_2x,
                radius_2x,
            } => {
                let r2 = dimension_2x(*radius_2x);
                let half2 = [
                    dimension_2x(half_size_2x[0]) - r2,
                    dimension_2x(half_size_2x[1]) - r2,
                ];
                (
                    Self::Box {
                        lo2: [center_2x[0] - half2[0], center_2x[1] - half2[1]],
                        hi2: [center_2x[0] + half2[0], center_2x[1] + half2[1]],
                    },
                    r2,
                )
            }
            Shape::Capsule {
                start_nm,
                end_nm,
                width_nm,
            } => (
                Self::Capsule {
                    a2: [start_nm[0] * 2, start_nm[1] * 2],
                    b2: [end_nm[0] * 2, end_nm[1] * 2],
                },
                dimension_2x(*width_nm),
            ),
            Shape::ConvexPolygon {
                vertices,
                radius_nm,
            } => (
                Self::Poly {
                    verts2: vertices.iter().map(|v| [v[0] * 2, v[1] * 2]).collect(),
                },
                radius_nm * 2,
            ),
        }
    }

    fn contains_point(&self, pt: Point) -> bool {
        match self {
            Self::Box { lo2, hi2 } => {
                pt[0] >= lo2[0] && pt[0] <= hi2[0] && pt[1] >= lo2[1] && pt[1] <= hi2[1]
            }
            Self::Capsule { .. } => false,
            Self::Poly { verts2 } => point_in_convex_poly(pt, verts2),
        }
    }

    fn vertices(&self) -> Vec<Point> {
        match *self {
            Self::Box { lo2, hi2 } => {
                if lo2 == hi2 {
                    vec![lo2]
                } else {
                    vec![lo2, [hi2[0], lo2[1]], hi2, [lo2[0], hi2[1]]]
                }
            }
            Self::Capsule { a2, b2 } => vec![a2, b2],
            Self::Poly { ref verts2 } => verts2.clone(),
        }
    }

    fn boundary_segments(&self) -> Vec<(Point, Point)> {
        match *self {
            Self::Box { lo2, hi2 } => {
                if lo2 == hi2 {
                    vec![(lo2, lo2)]
                } else {
                    let c = [lo2, [hi2[0], lo2[1]], hi2, [lo2[0], hi2[1]]];
                    (0..4).map(|i| (c[i], c[(i + 1) % 4])).collect()
                }
            }
            Self::Capsule { a2, b2 } => vec![(a2, b2)],
            Self::Poly { ref verts2 } => {
                let n = verts2.len();
                (0..n).map(|i| (verts2[i], verts2[(i + 1) % n])).collect()
            }
        }
    }
}

/// Conservative contact: at least one whole nm of overlap, including corners.
pub fn pads_touch(a: &Pad, b: &Pad) -> bool {
    a.geometry()
        .parts()
        .any(|pa| b.geometry().parts().any(|pb| primitives_touch(pa, pb)))
}

pub(crate) fn union_is_connected(
    p: &Pad,
    work: &crate::budget::WorkBudget,
) -> Result<bool, crate::model::Failure> {
    let parts = p.shape.parts();
    let mut connected = [false; crate::model::MAX_PAD_PRIMITIVES];
    connected[0] = true;
    let mut pending = vec![0];
    while let Some(i) = pending.pop() {
        for (j, next) in parts.iter().enumerate() {
            if connected[j] {
                continue;
            }
            work.charge(1)?;
            if primitives_touch(
                PadGeometry {
                    at: p.at,
                    shape: &parts[i],
                },
                PadGeometry {
                    at: p.at,
                    shape: next,
                },
            ) {
                connected[j] = true;
                pending.push(j);
            }
        }
    }
    Ok(connected[..parts.len()].iter().all(|&c| c))
}

fn primitives_touch(a: PadGeometry<'_>, b: PadGeometry<'_>) -> bool {
    let (ca, ra2) = ConnCore2x::from_primitive(a);
    let (cb, rb2) = ConnCore2x::from_primitive(b);
    if ra2 == 0 && rb2 == 0 {
        return match (ca, cb) {
            (ConnCore2x::Box { lo2: alo, hi2: ahi }, ConnCore2x::Box { lo2: blo, hi2: bhi }) => {
                (0..2).all(|k| {
                    i128::from(ahi[k].min(bhi[k])) - i128::from(alo[k].max(blo[k]))
                        >= 2 * i128::from(CONTACT_OVERLAP_NM)
                })
            }
            (ConnCore2x::Capsule { .. }, _) | (_, ConnCore2x::Capsule { .. }) => false,
            (ca, cb) => {
                let va = ca.vertices();
                let vb = cb.vertices();
                va.len() >= 3 && vb.len() >= 3 && sat_convex_polys_overlap_2x_1nm(&va, &vb)
            }
        };
    }
    let gap_2x = i128::from(ra2) + i128::from(rb2) - 2 * i128::from(CONTACT_OVERLAP_NM);
    if gap_2x < 0 {
        return false;
    }
    if let (ConnCore2x::Box { lo2: alo, hi2: ahi }, ConnCore2x::Box { lo2: blo, hi2: bhi }) =
        (&ca, &cb)
    {
        let distance2: i128 = (0..2)
            .map(|k| {
                let d = (i128::from(alo[k]) - i128::from(bhi[k]))
                    .max(i128::from(blo[k]) - i128::from(ahi[k]))
                    .max(0);
                d * d
            })
            .sum();
        return distance2 <= gap_2x * gap_2x;
    }
    let va = ca.vertices();
    let vb = cb.vertices();
    if va.iter().any(|&p| cb.contains_point(p)) || vb.iter().any(|&p| ca.contains_point(p)) {
        return true;
    }
    let gap4 = 2 * gap_2x;
    let sa = ca.boundary_segments();
    let sb = cb.boundary_segments();
    sa.iter().any(|&(p, q)| {
        sb.iter()
            .any(|&(r, s)| segments_near(p, q, r, s, gap4, true))
    })
}

fn isqrt_u128(n: u128) -> u128 {
    if n < 2 {
        return n;
    }
    let mut x = 1u128 << ((128 - n.leading_zeros()).div_ceil(2));
    loop {
        let next = (x + n / x) >> 1;
        if next >= x {
            return x;
        }
        x = next;
    }
}

/// Two halves (start to mid, mid to end), each bisected five times.
pub(crate) const MAX_ARC_CHORDS: usize = 2 * 32;

/// Subdivide a circular arc `(start, mid, end)` into conservative chords plus
/// a sagitta upper bound (in nm) strictly enclosing the true circular arc.
pub fn arc_to_conservative_chords(start: Point, mid: Point, end: Point) -> (Vec<Point>, i64) {
    if start == end || start == mid || mid == end {
        return (vec![start, end], 0);
    }
    // Subdivide the same way in both directions, including rounding at exact half nanometres.
    if start > end {
        let (mut points, sag) = arc_to_conservative_chords(end, mid, start);
        points.reverse();
        return (points, sag);
    }
    let m = sub(mid, start);
    let ([ux, uy], d) = arc_center(m, sub(end, start));
    if d == 0 {
        return (vec![start, end], 0);
    }
    let center_offset = ux.abs().max(uy.abs()) / d.abs();
    if center_offset > MAX_ARC_CENTER_OFFSET_NM {
        // Validation rejects major arcs at this extent. For half-chord h and
        // radius R the minor sagitta is h²/(R + sqrt(R²-h²)) <= h²/(2R-h).
        // Use a lower bound on R without squaring an ultra-large radius.
        let em = sub(end, mid);
        let h2 = (dot(m, m).max(dot(em, em)) as u128).div_ceil(4);
        let h_upper = isqrt_u128(h2) + 1;
        let sag = h2.div_ceil(2 * center_offset as u128 - h_upper);
        return (vec![start, mid, end], sag as i64);
    }

    // Retain fractional nanometres while constructing angular bisectors. Within
    // the supported radius, squared lengths and the scaled circumcenter fit i128.
    const S: i128 = 4096;
    let center = [ux * S / d, uy * S / d];
    let radius = isqrt_u128(dot(center, center) as u128) as i128;
    let radial = |p| {
        let v = sub(p, start);
        [v[0] * S - center[0], v[1] * S - center[1]]
    };
    let normal = |v: [i128; 2]| {
        if d > 0 {
            [v[1], -v[0]]
        } else {
            [-v[1], v[0]]
        }
    };
    let on_circle = |v: [i128; 2]| {
        // Normalize *after* scaling, even for a one-nanometre chord. The
        // floored square root then has relative error below 2^-59.
        let bits = v[0].abs().max(v[1].abs()).ilog2();
        let shift = 59u32.saturating_sub(bits);
        let v = [v[0] << shift, v[1] << shift];
        let len = isqrt_u128(dot(v, v) as u128) as i128;
        [radius * v[0] / len, radius * v[1] / len]
    };
    let vertex = |v: [i128; 2]| -> Point {
        std::array::from_fn(|k| {
            let coord = center[k] + v[k];
            start[k] + ((coord + coord.signum() * (S / 2)) / S) as i64
        })
    };

    let mut points = vec![start];
    for (p, q) in [(start, mid), (mid, end)] {
        // The oriented chord normal is the exact radial direction of the
        // arc midpoint, including a major arc with almost coincident ends.
        let mut rays = [[0; 2]; MAX_ARC_CHORDS / 2 + 1];
        rays[0] = radial(p);
        rays[16] = on_circle(normal(sub(q, p)));
        rays[32] = radial(q);
        for half in [8, 4, 2, 1] {
            for j in (half..32).step_by(2 * half) {
                let a = rays[j - half];
                let b = rays[j + half];
                // All remaining subarcs are minor. Choose a well-conditioned
                // bisector: neither the sum near zero sweep nor the rotated
                // difference near a half turn can cancel.
                let dir = if dot(a, b) >= 0 {
                    [a[0] + b[0], a[1] + b[1]]
                } else {
                    normal([b[0] - a[0], b[1] - a[1]])
                };
                rays[j] = on_circle(dir);
            }
        }
        points.extend(rays[1..32].iter().map(|&v| vertex(v)));
        points.push(q);
    }
    points.dedup();

    // Each constructed vertex is within 1 nm of its exact angular position:
    // center/radius truncation and four stable bisectors contribute < 0.1 nm
    // before nearest-nm rounding (at most sqrt(1/2) nm). Hence the ideal
    // chord is at most 2 nm longer. Its sagitta plus the 1 nm vertex error
    // bounds distances in both directions between each chord and its arc.
    let longest2 = points
        .windows(2)
        .map(|w| {
            let v = sub(w[1], w[0]);
            dot(v, v) as u128
        })
        .max()
        .unwrap();
    let l = isqrt_u128(longest2) + 3;
    let q = (l * l).div_ceil(4);
    let r = (radius / S).saturating_sub(1).max(0) as u128;
    let sag = if q >= r * r {
        // Even for a tiny radius each ideal final subarc is minor.
        (radius / S + 2) as u128
    } else {
        r - isqrt_u128(r * r - q)
    };
    (points, (sag + 1) as i64)
}

#[inline]
pub fn track_near_drill(
    a: Point,
    b: Point,
    width: i64,
    clearance: i64,
    at: Point,
    drill: &DrillShape,
    inclusive: bool,
) -> bool {
    match *drill {
        DrillShape::Circle { diameter_nm } => {
            let gap2 = i128::from(width) + i128::from(diameter_nm) + 2 * i128::from(clearance);
            point_near_segment(at, a, b, gap2, inclusive)
        }
        DrillShape::Capsule {
            start_nm,
            end_nm,
            width_nm,
        } => {
            let gap2 = i128::from(width) + i128::from(width_nm) + 2 * i128::from(clearance);
            segments_near(a, b, start_nm, end_nm, gap2, inclusive)
        }
    }
}

#[inline]
pub fn track_near_circle(
    a: Point,
    b: Point,
    width: i64,
    clearance: i64,
    center: Point,
    radius_nm: i64,
    shape_width: i64,
    filled: bool,
    inclusive: bool,
) -> bool {
    let outer_gap2 = i128::from(width)
        + 2 * i128::from(clearance)
        + 2 * i128::from(radius_nm)
        + i128::from(shape_width);
    if !point_near_segment(center, a, b, outer_gap2, inclusive) {
        return false;
    }
    if filled {
        return true;
    }
    if i128::from(width) + i128::from(shape_width) + 2 * i128::from(clearance) < 0 {
        return false;
    }
    let inner2 = 2 * i128::from(radius_nm)
        - i128::from(shape_width)
        - i128::from(width)
        - 2 * i128::from(clearance);
    if inner2 <= 0 {
        return true;
    }
    let va = sub(a, center);
    let vb = sub(b, center);
    let inner_sq = sq(inner2);
    let cmp_gt = |d2: i128| {
        if inclusive {
            4 * d2 >= inner_sq
        } else {
            4 * d2 > inner_sq
        }
    };
    cmp_gt(dot(va, va)) || cmp_gt(dot(vb, vb))
}

pub fn track_near_mask(
    a: Point,
    b: Point,
    width: i64,
    mask_clearance: i64,
    mask: &MaskAperture,
    inclusive: bool,
) -> bool {
    let clr = mask.expansion_nm + mask_clearance;
    match &mask.shape {
        GraphicShape::Segment {
            start,
            end,
            width_nm,
        } => {
            let gap2 = i128::from(width) + i128::from(*width_nm) + 2 * i128::from(clr);
            segments_near(a, b, *start, *end, gap2, inclusive)
        }
        GraphicShape::Arc {
            start,
            mid,
            end,
            width_nm,
        } => {
            let (chords, sag) = arc_to_conservative_chords(*start, *mid, *end);
            let gap2 = i128::from(width) + i128::from(*width_nm) + 2 * i128::from(clr + sag);
            chords
                .windows(2)
                .any(|w| segments_near(a, b, w[0], w[1], gap2, inclusive))
        }
        GraphicShape::Circle {
            center,
            radius_nm,
            width_nm,
            filled,
        } => track_near_circle(
            a, b, width, clr, *center, *radius_nm, *width_nm, *filled, inclusive,
        ),
        GraphicShape::Polygon {
            outer,
            holes,
            width_nm,
            filled,
        } => {
            if *filled
                && (point_in_polygon_with_holes(a, outer, holes)
                    || point_in_polygon_with_holes(b, outer, holes))
            {
                return true;
            }
            let gap2 = i128::from(width) + i128::from(*width_nm) + 2 * i128::from(clr);
            let check_ring = |ring: &[Point]| {
                let n = ring.len();
                (0..n).any(|i| segments_near(a, b, ring[i], ring[(i + 1) % n], gap2, inclusive))
            };
            check_ring(outer) || holes.iter().any(|h| check_ring(h))
        }
    }
}

/// Both the exact defining points and the shrunk chord envelope certify a
/// centerline distance to the finite arc.
fn track_within_arc(
    t: &Track,
    start: Point,
    mid: Point,
    end: Point,
    body_reach: i64,
    endpoint_reach: i64,
) -> bool {
    let within =
        |p, distance| point_near_segment(p, t.start, t.end, 2 * i128::from(distance), true);
    if within(start, endpoint_reach) || within(end, endpoint_reach) || within(mid, body_reach) {
        return true;
    }
    let (chords, sag) = arc_to_conservative_chords(start, mid, end);
    if body_reach < sag {
        // A thin stroke may have no certified chord interior. Its rounded
        // subdivision vertices still lie within 1 nm of the true arc.
        return chords.iter().any(|&p| within(p, body_reach - 1));
    }
    chords.windows(2).any(|w| {
        segments_near(
            t.start,
            t.end,
            w[0],
            w[1],
            2 * i128::from(body_reach - sag),
            true,
        )
    })
}

pub(crate) fn track_lands_on_graphic(t: &Track, g: &CopperGraphic) -> bool {
    track_contacts_graphic(t, g, true)
}

pub fn track_connects_graphic(t: &Track, g: &CopperGraphic) -> bool {
    track_contacts_graphic(t, g, false)
}

fn track_contacts_graphic(t: &Track, g: &CopperGraphic, routed: bool) -> bool {
    // An unfilled zero-width graphic has no copper to receive a new trace.
    if routed
        && matches!(
            g.shape,
            GraphicShape::Segment { width_nm: 0, .. }
                | GraphicShape::Arc { width_nm: 0, .. }
                | GraphicShape::Circle {
                    width_nm: 0,
                    filled: false,
                    ..
                }
                | GraphicShape::Polygon {
                    width_nm: 0,
                    filled: false,
                    ..
                }
        )
    {
        return false;
    }
    let rt = t.width_nm / 2;
    let wt = 2 * rt;
    // A stroke-to-stroke junction overlaps by the smaller radius. For a
    // filled surface the new centerline reaches the actual copper boundary.
    let depth = |stroke_width: i64, filled: bool| {
        if routed && filled {
            rt.max(CONTACT_OVERLAP_NM)
        } else if routed {
            rt.min(stroke_width / 2).max(CONTACT_OVERLAP_NM)
        } else {
            CONTACT_OVERLAP_NM
        }
    };
    match &g.shape {
        GraphicShape::Segment {
            start,
            end,
            width_nm,
        } => {
            let gap2 = i128::from(wt) + i128::from((width_nm / 2) * 2)
                - 2 * i128::from(depth(*width_nm, false));
            segments_near(t.start, t.end, *start, *end, gap2, true)
        }
        GraphicShape::Arc {
            start,
            mid,
            end,
            width_nm,
        } => {
            let distance = t.width_nm / 2 + width_nm / 2 - CONTACT_OVERLAP_NM;
            if routed {
                let body = (width_nm / 2).min(distance);
                track_within_arc(t, *start, *mid, *end, body, rt.min(distance).max(body))
            } else {
                track_within_arc(t, *start, *mid, *end, distance, distance)
            }
        }
        GraphicShape::Circle {
            center,
            radius_nm,
            width_nm,
            filled,
        } => track_near_circle(
            t.start,
            t.end,
            wt,
            -depth(*width_nm, *filled),
            *center,
            *radius_nm,
            (*width_nm / 2) * 2,
            *filled,
            true,
        ),
        GraphicShape::Polygon {
            outer,
            holes,
            width_nm,
            filled,
        } => {
            if *filled
                && wt >= 2 * CONTACT_OVERLAP_NM
                && (point_in_polygon_with_holes(t.start, outer, holes)
                    || point_in_polygon_with_holes(t.end, outer, holes))
            {
                return true;
            }
            let gap2 = i128::from(wt) + i128::from((width_nm / 2) * 2)
                - 2 * i128::from(depth(*width_nm, *filled));
            let check_ring = |ring: &[Point]| {
                let n = ring.len();
                (0..n)
                    .any(|i| segments_near(t.start, t.end, ring[i], ring[(i + 1) % n], gap2, true))
            };
            check_ring(outer) || holes.iter().any(|h| check_ring(h))
        }
    }
}

pub fn holes_near(
    a_at: Point,
    a_shape: &DrillShape,
    b_at: Point,
    b_shape: &DrillShape,
    min_hole_to_hole_nm: i64,
    inclusive: bool,
) -> bool {
    match (a_shape, b_shape) {
        (DrillShape::Circle { diameter_nm: da }, DrillShape::Circle { diameter_nm: db }) => {
            let gap2 = i128::from(*da) + i128::from(*db) + 2 * i128::from(min_hole_to_hole_nm);
            point_near_segment(a_at, b_at, b_at, gap2, inclusive)
        }
        (
            DrillShape::Circle { diameter_nm: da },
            DrillShape::Capsule {
                start_nm,
                end_nm,
                width_nm,
            },
        )
        | (
            DrillShape::Capsule {
                start_nm,
                end_nm,
                width_nm,
            },
            DrillShape::Circle { diameter_nm: da },
        ) => {
            let gap2 =
                i128::from(*da) + i128::from(*width_nm) + 2 * i128::from(min_hole_to_hole_nm);
            point_near_segment(a_at, *start_nm, *end_nm, gap2, inclusive)
        }
        (
            DrillShape::Capsule {
                start_nm: a0,
                end_nm: a1,
                width_nm: wa,
            },
            DrillShape::Capsule {
                start_nm: b0,
                end_nm: b1,
                width_nm: wb,
            },
        ) => {
            let gap2 = i128::from(*wa) + i128::from(*wb) + 2 * i128::from(min_hole_to_hole_nm);
            segments_near(*a0, *a1, *b0, *b1, gap2, inclusive)
        }
    }
}

// A segment cannot meet a closed rectangle if both endpoints are
// strictly outside the same side. Retain tangencies and the closing edge.
fn edge_overlaps_bounds(a: Point, b: Point, (lo, hi): (Point, Point)) -> bool {
    (0..2).all(|i| a[i].max(b[i]) >= lo[i] && a[i].min(b[i]) <= hi[i])
}

fn any_ring_edge(
    ring: &[Point],
    bounds: (Point, Point),
    mut test: impl FnMut(Point, Point) -> bool,
) -> bool {
    let Some(&last) = ring.last() else {
        return false;
    };
    let mut prev = last;
    ring.iter().any(|&d| {
        let c = std::mem::replace(&mut prev, d);
        edge_overlaps_bounds(c, d, bounds) && test(c, d)
    })
}

pub fn track_near_polygon_rings(
    a: Point,
    b: Point,
    width_nm: i64,
    clearance_nm: i64,
    outer: &[Point],
    holes: &[Vec<Point>],
    inclusive: bool,
) -> bool {
    let gap2 = i128::from(width_nm) + 2 * i128::from(clearance_nm);
    if gap2 < 0 {
        return false;
    }
    let radius = i64::try_from(gap2 / 2).unwrap_or(i64::MAX);
    let lo: Point = std::array::from_fn(|i| a[i].min(b[i]).saturating_sub(radius));
    let hi: Point = std::array::from_fn(|i| a[i].max(b[i]).saturating_add(radius));
    // With integral endpoints, an integer separation exceeding the
    // floored radius on either axis also exceeds the exact gap.
    let check_ring = |ring: &[Point]| {
        any_ring_edge(ring, (lo, hi), |c, d| {
            segments_near(a, b, c, d, gap2, inclusive)
        })
    };
    check_ring(outer) || holes.iter().any(|h| check_ring(h))
}

pub fn track_near_filled_polygon(
    a: Point,
    b: Point,
    width_nm: i64,
    clearance_nm: i64,
    outer: &[Point],
    holes: &[Vec<Point>],
    inclusive: bool,
) -> bool {
    if point_in_polygon_with_holes(a, outer, holes)
        || (a != b && point_in_polygon_with_holes(b, outer, holes))
    {
        let gap2 = i128::from(width_nm) + 2 * i128::from(clearance_nm);
        return gap2 > 0 || inclusive;
    }
    track_near_polygon_rings(a, b, width_nm, clearance_nm, outer, holes, inclusive)
}

pub fn track_near_rule_area_poly(
    a: Point,
    b: Point,
    width_nm: i64,
    outer: &[Point],
    holes: &[Vec<Point>],
) -> bool {
    if point_in_polygon_with_holes(a, outer, holes) || point_in_polygon_with_holes(b, outer, holes)
    {
        return true;
    }
    track_near_polygon_rings(a, b, width_nm, 0, outer, holes, false)
}

pub fn via_near_rule_area_poly(
    at: Point,
    diameter_nm: i64,
    outer: &[Point],
    holes: &[Vec<Point>],
) -> bool {
    track_near_rule_area_poly(at, at, diameter_nm, outer, holes)
}

pub fn track_near_rule_area(a: Point, b: Point, width_nm: i64, ra: &RuleArea) -> bool {
    if track_near_rule_area_poly(a, b, width_nm, &ra.outer, &ra.holes) {
        return true;
    }
    ra.extra_polygons
        .iter()
        .any(|p| track_near_rule_area_poly(a, b, width_nm, &p.outer, &p.holes))
}

pub fn via_near_rule_area(at: Point, diameter_nm: i64, ra: &RuleArea) -> bool {
    track_near_rule_area(at, at, diameter_nm, ra)
}

pub fn track_connects_via(t: &Track, v: &Via) -> bool {
    let wt = (t.width_nm / 2) * 2;
    let wv = (v.diameter_nm / 2) * 2;
    let gap2 = i128::from(wt) + i128::from(wv) - 2 * i128::from(CONTACT_OVERLAP_NM);
    point_near_segment(v.at, t.start, t.end, gap2, true)
}

/// A newly routed junction carries at least the radius of the narrower item
/// into the other item's copper. Native connectivity alone also admits two
/// rounded edges that overlap by only a nanometre.
pub(crate) fn track_lands_on_via(t: &Track, v: &Via) -> bool {
    let track_radius = t.width_nm / 2;
    let via_radius = v.diameter_nm / 2;
    let distance = track_radius
        .max(via_radius)
        .min(track_radius + via_radius - CONTACT_OVERLAP_NM);
    point_near_segment(v.at, t.start, t.end, 2 * i128::from(distance), true)
}

/// A finished junction has a track endpoint on the via or the via center
/// on the track. A long segment can graze the via midway even when neither
/// anchor is connected. A search prefix may cross the via before clipping.
pub(crate) fn via_anchored_on_track(v: &Via, t: &Track) -> bool {
    if !track_lands_on_via(t, v) {
        return false;
    }
    // Copper wholly inside the drilled opening cannot join the land. Check
    // the farthest trace cap as well as the outer-circle contact above.
    let outside = via_track_reach(v, t.width_nm);
    if outside > 0
        && [t.start, t.end]
            .iter()
            .all(|p| point_near_segment(*p, v.at, v.at, 2 * i128::from(outside), false))
    {
        return false;
    }
    let track_width = 2 * i128::from(t.width_nm / 2);
    let via_diameter = 2 * i128::from(v.diameter_nm / 2);
    point_near_segment(v.at, t.start, t.end, track_width, true)
        || point_near_segment(t.start, v.at, v.at, via_diameter, true)
        || point_near_segment(t.end, v.at, v.at, via_diameter, true)
}

/// Minimum distance a track cap center must reach from the drill center.
pub(crate) fn via_track_reach(v: &Via, width_nm: i64) -> i64 {
    let bore = (v.drill_nm + 1) / 2;
    let wall = v.diameter_nm / 2 - bore;
    let radius = width_nm / 2;
    bore + radius.min((wall + 1) / 2).max(CONTACT_OVERLAP_NM) - radius
}

/// The geometry of the outer via land is a round cap. Layer spans are
/// checked by the caller before applying a planar contact predicate.
fn via_land(v: &Via) -> Track {
    Track {
        id: String::new(),
        net: v.net,
        start: v.at,
        end: v.at,
        width_nm: v.diameter_nm,
        locked: false,
        layer: String::new(),
    }
}

pub fn via_connects_pad(v: &Via, p: &Pad) -> bool {
    track_connects_pad(&via_land(v), p)
}

pub fn via_connects_graphic(v: &Via, g: &CopperGraphic) -> bool {
    track_connects_graphic(&via_land(v), g)
}

/// A surface must reach copper on the via wall as well as the outer land.
fn via_ring_radius(v: &Via) -> i64 {
    (v.diameter_nm + v.drill_nm + 2) / 4
}

fn via_ring(v: &Via) -> CopperGraphic {
    CopperGraphic {
        id: String::new(),
        net: v.net,
        layer: String::new(),
        shape: GraphicShape::Circle {
            center: v.at,
            radius_nm: via_ring_radius(v),
            // The native overlap predicate subtracts a nanometre from this
            // stroke radius, leaving its centerline as the witness.
            width_nm: 2 * CONTACT_OVERLAP_NM,
            filled: false,
        },
    }
}

/// Drilling through a terminal must leave some of its actual copper outside
/// the hole. For a convex core swept by a circle, the farthest point is one
/// core vertex plus the sweep radius. Every primitive of a union must fit.
pub(crate) fn drill_removes_pad(at: Point, drill: i64, pad: &Pad) -> bool {
    let center2 = at.map(|x| 2 * x);
    pad.geometry().parts().all(|part| {
        let (core, round2) = ConnCore2x::with_dimensions(part, |v| v);
        let reach2 = drill - round2;
        reach2 >= 0
            && core.vertices().iter().all(|&v| {
                let d = sub(v, center2);
                dot(d, d) <= sq(i128::from(reach2))
            })
    })
}

pub(crate) fn via_lands_on_pad(v: &Via, p: &Pad) -> bool {
    // A connected union may cover the bore with one primitive and reach the
    // annulus with another. Both witnesses are on the same admitted pad.
    let bore = (v.drill_nm + 1) / 2;
    let wall = v.diameter_nm / 2 - bore;
    wall >= CONTACT_OVERLAP_NM
        && track_lands_on_pad(&via_land(v), p)
        && p.geometry().parts().any(|part| {
            // A narrow pad can land anywhere across a wide annulus. The pad
            // must extend beyond the bore by its own radius or half the wall.
            let outside = bore + pad_landing_depth(part, (wall + 1) / 2);
            let (core, round2) = ConnCore2x::from_primitive(part);
            let required2 = 2 * outside - round2;
            let center2 = v.at.map(|q| 2 * q);
            required2 <= 0
                || core.vertices().iter().any(|&q| {
                    let delta = sub(q, center2);
                    dot(delta, delta) >= sq(i128::from(required2))
                })
        })
}

pub(crate) fn via_lands_on_graphic(v: &Via, g: &CopperGraphic) -> bool {
    track_lands_on_graphic(&via_land(v), g) && graphics_connect(&via_ring(v), g)
}

pub(crate) fn via_lands_on_filled_polygon(v: &Via, outer: &[Point], holes: &[Vec<Point>]) -> bool {
    track_lands_on_filled_polygon(&via_land(v), outer, holes)
        && graphic_connects_filled_polygon(&via_ring(v), outer, holes)
}

pub(crate) fn via_lands_on_indexed_fill(
    v: &Via,
    poly: &crate::model::OutlinePolygon,
    rows: &PolygonRows,
) -> bool {
    if v.diameter_nm < 2 * CONTACT_OVERLAP_NM || !rows.covers_center(v.at, poly) {
        return false;
    }
    if !poly.holes.is_empty() {
        return graphic_connects_filled_polygon(&via_ring(v), &poly.outer, &poly.holes);
    }

    // With the center covered, a single closed ring reaches the via wall
    // exactly when some vertex reaches the witness radius. Segments between
    // vertices strictly inside the disk stay inside. Otherwise the boundary
    // meets the circle (including tangency) or lies wholly outside it, in
    // which case the entire disk shares the center's inside classification.
    let radius2 = sq(i128::from(via_ring_radius(v)));
    poly.outer.iter().any(|&p| {
        let delta = sub(p, v.at);
        dot(delta, delta) >= radius2
    })
}

pub(crate) fn vias_land_together(a: &Via, b: &Via) -> bool {
    if !track_lands_on_via(&via_land(a), b) {
        return false;
    }
    let outer_a = a.diameter_nm / 2;
    let outer_b = b.diameter_nm / 2;
    let bore_a = (a.drill_nm + 1) / 2;
    let bore_b = (b.drill_nm + 1) / 2;
    let depth = ((outer_a - bore_a).min(outer_b - bore_b) + 1) / 2;
    let inner_gap = (bore_a + depth - outer_b).max(bore_b + depth - outer_a);
    depth >= CONTACT_OVERLAP_NM
        && (inner_gap <= 0
            || !point_near_segment(a.at, b.at, b.at, 2 * i128::from(inner_gap), false))
}

pub fn vias_connect(a: &Via, b: &Via) -> bool {
    let wa = (a.diameter_nm / 2) * 2;
    let wb = (b.diameter_nm / 2) * 2;
    let gap2 = i128::from(wa) + i128::from(wb) - 2 * i128::from(CONTACT_OVERLAP_NM);
    point_near_segment(a.at, b.at, b.at, gap2, true)
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

fn rat_lt(a: (i128, i128), b: (i128, i128)) -> bool {
    a.0 * b.1 < b.0 * a.1
}

type Rational = (i128, i128);
type Interval = (Rational, Rational);

fn ring_slab_intervals_2x_rational(
    ring: &[Point],
    py: i128,
    axis: usize,
) -> Vec<((i128, i128), (i128, i128))> {
    let n = ring.len();
    let mut crossings: Vec<(i128, i128)> = Vec::new();
    for i in 0..n {
        if let Some(x) = slab_crossing(ring[i], ring[(i + 1) % n], py, axis) {
            crossings.push(x);
        }
    }
    crossing_intervals(&mut crossings)
}

#[inline]
fn slab_crossing(a: Point, b: Point, py: i128, axis: usize) -> Option<Rational> {
    let ay = i128::from(a[1 - axis]) * 2;
    let by = i128::from(b[1 - axis]) * 2;
    if (ay > py) == (by > py) {
        return None;
    }
    let ax = i128::from(a[axis]) * 2;
    let bx = i128::from(b[axis]) * 2;
    let mut num = ax * (by - ay) + (py - ay) * (bx - ax);
    let mut den = by - ay;
    if den < 0 {
        num = -num;
        den = -den;
    }
    let g = gcd_u128(num.unsigned_abs(), den as u128) as i128;
    Some((num / g, den / g))
}

fn crossing_intervals(crossings: &mut [Rational]) -> Vec<Interval> {
    crossings.sort_unstable_by(|&(n1, d1), &(n2, d2)| (n1 * d2).cmp(&(n2 * d1)));
    let mut out = Vec::with_capacity(crossings.len() / 2);
    for pair in crossings.chunks_exact(2) {
        if rat_lt(pair[0], pair[1]) {
            out.push((pair[0], pair[1]));
        }
    }
    out
}

fn polygon_slab_intervals_2x_rational(
    outer: &[Point],
    holes: &[Vec<Point>],
    py: i128,
    axis: usize,
) -> Vec<((i128, i128), (i128, i128))> {
    subtract_holes(
        ring_slab_intervals_2x_rational(outer, py, axis),
        holes
            .iter()
            .map(|ring| ring_slab_intervals_2x_rational(ring, py, axis)),
    )
}

fn subtract_holes(
    mut intervals: Vec<Interval>,
    holes: impl Iterator<Item = Vec<Interval>>,
) -> Vec<Interval> {
    if intervals.is_empty() {
        return intervals;
    }
    for hole_ivs in holes {
        if hole_ivs.is_empty() {
            continue;
        }
        let mut next = Vec::with_capacity(intervals.len() + hole_ivs.len());
        let mut hi = 0;
        for (a0, a1) in intervals {
            let mut cur0 = a0;
            while hi < hole_ivs.len() && !rat_lt(cur0, hole_ivs[hi].1) {
                hi += 1;
            }
            while hi < hole_ivs.len() && rat_lt(hole_ivs[hi].0, a1) {
                let (h0, h1) = hole_ivs[hi];
                if rat_lt(cur0, h0) {
                    next.push((cur0, h0));
                }
                if rat_lt(h1, a1) {
                    cur0 = h1;
                    hi += 1;
                } else {
                    cur0 = a1;
                    break;
                }
            }
            if rat_lt(cur0, a1) {
                next.push((cur0, a1));
            }
        }
        intervals = next;
        if intervals.is_empty() {
            break;
        }
    }
    intervals
}

/// Preserve the exact horizontal crossings and coincident boundaries inside the band.
/// Any skipped chain lies wholly above or wholly below it. The chord between
/// that chain's retained endpoints therefore adds no crossing inside the band.
pub(crate) fn horizontal_band(
    poly: &crate::model::OutlinePolygon,
    lo: i64,
    hi: i64,
) -> crate::model::OutlinePolygon {
    fn retain(ring: &[Point], lo: i64, hi: i64) -> Vec<Point> {
        let mut result = Vec::new();
        let Some(&last) = ring.last() else {
            return result;
        };
        let mut previous = last[1];
        for (index, &point) in ring.iter().enumerate() {
            let next = ring[(index + 1) % ring.len()][1];
            let y = point[1];
            if previous.min(y).min(next) <= hi && previous.max(y).max(next) >= lo {
                result.push(point);
            }
            previous = y;
        }
        result
    }
    let outer = retain(&poly.outer, lo, hi);
    let holes = if outer.is_empty() {
        Vec::new()
    } else {
        poly.holes
            .iter()
            .map(|ring| retain(ring, lo, hi))
            .filter(|ring| !ring.is_empty())
            .collect()
    };
    crate::model::OutlinePolygon { outer, holes }
}

/// Inclusive integer-nm landing ranges along one orthogonal centerline.
pub(crate) fn fill_landing_ranges(
    poly: &crate::model::OutlinePolygon,
    axis: usize,
    line: i64,
) -> Vec<(i64, i64)> {
    let ranges =
        polygon_slab_intervals_2x_rational(&poly.outer, &poly.holes, 2 * i128::from(line), axis);
    // A scanline through a vertex or along a boundary must still land inside
    // copper, including when the coincident edge belongs to a hole.
    let mut boundary = Vec::new();
    for ring in std::iter::once(&poly.outer).chain(&poly.holes) {
        for (p, q) in ring.iter().zip(ring.iter().cycle().skip(1)) {
            if p[1 - axis] == line {
                let end = if q[1 - axis] == line {
                    q[axis]
                } else {
                    p[axis]
                };
                boundary.push((p[axis].min(end), p[axis].max(end)));
            }
        }
    }
    integer_landings(ranges, boundary)
}

fn integer_landings(ranges: Vec<Interval>, mut boundary: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    boundary.sort_unstable();
    let mut result = Vec::new();
    let mut j = 0;
    for ((a, da), (b, db)) in ranges {
        let mut lo = a.div_euclid(2 * da) as i64 + 1;
        let hi = -(-b).div_euclid(2 * db) as i64 - 1;
        while j < boundary.len() && boundary[j].0 <= hi {
            let (x, y) = boundary[j];
            if lo < x {
                result.push((lo, x - 1));
            }
            lo = lo.max(y + 1);
            if y > hi {
                break;
            }
            j += 1;
        }
        if lo <= hi {
            result.push((lo, hi));
        }
    }
    result
}

fn intervals_overlap_rational(
    a: &[((i128, i128), (i128, i128))],
    b: &[((i128, i128), (i128, i128))],
) -> bool {
    let (mut ia, mut ib) = (0, 0);
    while ia < a.len() && ib < b.len() {
        let (a0, a1) = a[ia];
        let (b0, b1) = b[ib];
        if rat_lt(a0, b1) && rat_lt(b0, a1) {
            return true;
        }
        if !rat_lt(b0, a1) {
            ia += 1;
        } else {
            ib += 1;
        }
    }
    false
}

mod overlap;
pub use overlap::filled_polygons_overlap;

#[cfg(test)]
fn exhaustive_overlap(
    outer_a: &[Point],
    holes_a: &[Vec<Point>],
    outer_b: &[Point],
    holes_b: &[Vec<Point>],
) -> bool {
    let (alo, ahi) = ring_bounds(outer_a);
    let (blo, bhi) = ring_bounds(outer_b);
    if ahi[0] <= blo[0] || bhi[0] <= alo[0] || ahi[1] <= blo[1] || bhi[1] <= alo[1] {
        return false;
    }
    for ra in std::iter::once(outer_a).chain(holes_a.iter().map(Vec::as_slice)) {
        for rb in std::iter::once(outer_b).chain(holes_b.iter().map(Vec::as_slice)) {
            let na = ra.len();
            let nb = rb.len();
            for i in 0..na {
                let a = ra[i];
                let b = ra[(i + 1) % na];
                for j in 0..nb {
                    let c = rb[j];
                    let d = rb[(j + 1) % nb];
                    let o1 = orientation(a, b, c);
                    let o2 = orientation(a, b, d);
                    let o3 = orientation(c, d, a);
                    let o4 = orientation(c, d, b);
                    if o1.signum() * o2.signum() < 0 && o3.signum() * o4.signum() < 0 {
                        return true;
                    }
                }
            }
        }
    }
    let y_lo = i128::from(alo[1].max(blo[1])) * 2;
    let y_hi = i128::from(ahi[1].min(bhi[1])) * 2;
    let mut ys: Vec<i128> = std::iter::once(outer_a)
        .chain(holes_a.iter().map(Vec::as_slice))
        .chain(std::iter::once(outer_b))
        .chain(holes_b.iter().map(Vec::as_slice))
        .flat_map(|ring| ring.iter().map(|p| i128::from(p[1]) * 2))
        .filter(|&y| y >= y_lo && y <= y_hi)
        .collect();
    ys.sort_unstable();
    ys.dedup();
    for w in ys.windows(2) {
        let py = (w[0] + w[1]) / 2;
        let ivs_a = polygon_slab_intervals_2x_rational(outer_a, holes_a, py, 0);
        if ivs_a.is_empty() {
            continue;
        }
        let ivs_b = polygon_slab_intervals_2x_rational(outer_b, holes_b, py, 0);
        if intervals_overlap_rational(&ivs_a, &ivs_b) {
            return true;
        }
    }
    false
}

fn unfilled_circle_connects_pad(center: Point, radius_nm: i64, width_nm: i64, p: &Pad) -> bool {
    unfilled_circle_near_pad(center, radius_nm, width_nm, -CONTACT_OVERLAP_NM, p, true)
}

fn unfilled_circle_near_pad(
    center: Point,
    radius_nm: i64,
    width_nm: i64,
    clearance: i64,
    p: &Pad,
    inclusive: bool,
) -> bool {
    unfilled_circle_near_pad_shape(
        center,
        radius_nm,
        width_nm,
        clearance,
        p.geometry(),
        inclusive,
    )
}

fn unfilled_circle_near_pad_shape(
    center: Point,
    radius_nm: i64,
    width_nm: i64,
    clearance: i64,
    p: PadGeometry<'_>,
    inclusive: bool,
) -> bool {
    let hw = width_nm / 2;
    let r_out = radius_nm + hw;
    let r_in = (radius_nm - hw).max(0);
    if r_in == 0 {
        return track_near_pad_shape(center, center, 2 * r_out, clearance, p, inclusive);
    }
    match p.shape {
        Shape::Union { .. } => p.parts().any(|part| {
            unfilled_circle_near_pad_shape(center, radius_nm, width_nm, clearance, part, inclusive)
        }),
        Shape::Circle { radius_nm: pr } => track_near_circle(
            p.at,
            p.at,
            2 * *pr,
            clearance,
            center,
            radius_nm,
            hw * 2,
            false,
            inclusive,
        ),
        Shape::Capsule {
            start_nm,
            end_nm,
            width_nm: pw,
        } => track_near_circle(
            *start_nm,
            *end_nm,
            (*pw / 2) * 2,
            clearance,
            center,
            radius_nm,
            hw * 2,
            false,
            inclusive,
        ),
        Shape::Rect { .. } | Shape::RoundRect { .. } | Shape::BoxExact { .. } => {
            let (ConnCore2x::Box { lo2, hi2 }, rp2) = ConnCore2x::from_primitive(p) else {
                unreachable!()
            };
            let c2 = [center[0] * 2, center[1] * 2];
            let gap4 = 4 * i128::from(r_out) + 2 * i128::from(rp2) + 4 * i128::from(clearance);
            if !segment_near_rect(c2, c2, lo2, hi2, gap4, inclusive) {
                return false;
            }
            let need2 = 2 * i128::from(r_in) - 2 * i128::from(clearance) - i128::from(rp2);
            if need2 <= 0 {
                return true;
            }
            let corners = [lo2, [hi2[0], lo2[1]], hi2, [lo2[0], hi2[1]]];
            corners.iter().any(|&v| {
                let d2 = dot(sub(v, c2), sub(v, c2));
                if inclusive {
                    d2 >= sq(need2)
                } else {
                    d2 > sq(need2)
                }
            })
        }
        Shape::ConvexPolygon {
            vertices,
            radius_nm: rp,
        } => {
            if !track_near_convex_poly(
                center,
                center,
                2 * r_out,
                clearance,
                vertices,
                *rp,
                inclusive,
            ) {
                return false;
            }
            let need = i128::from(r_in) - i128::from(clearance) - i128::from(*rp);
            need <= 0
                || vertices.iter().any(|&v| {
                    let d2 = dot(sub(v, center), sub(v, center));
                    if inclusive {
                        d2 >= sq(need)
                    } else {
                        d2 > sq(need)
                    }
                })
        }
    }
}

fn ring_bounds(ring: &[Point]) -> (Point, Point) {
    let mut lo = [i64::MAX, i64::MAX];
    let mut hi = [i64::MIN, i64::MIN];
    for p in ring {
        lo[0] = lo[0].min(p[0]);
        lo[1] = lo[1].min(p[1]);
        hi[0] = hi[0].max(p[0]);
        hi[1] = hi[1].max(p[1]);
    }
    (lo, hi)
}

fn bounds_overlap((alo, ahi): (Point, Point), (blo, bhi): (Point, Point)) -> bool {
    alo[0] <= bhi[0] && blo[0] <= ahi[0] && alo[1] <= bhi[1] && blo[1] <= ahi[1]
}

pub fn zone_fill_connects_pad(outer: &[Point], holes: &[Vec<Point>], p: &Pad) -> bool {
    FillContacts::single(outer, holes).connects_pad(p)
}

impl FillContacts<'_> {
    pub(crate) fn connects_pad(&mut self, p: &Pad) -> bool {
        self.prepare();
        self.connects_pad_shape(p.geometry())
    }

    fn connects_pad_shape(&self, p: PadGeometry<'_>) -> bool {
        let (outer, holes) = (self.outer, self.holes);
        if outer.len() < 3 {
            return false;
        }
        let bounds = p.copper_bounds();
        if !bounds_overlap(bounds, self.bounds) {
            return false;
        }
        let as_zero_track = |a: Point, b: Point| Track {
            id: String::new(),
            net: 0,
            layer: String::new(),
            start: a,
            end: b,
            width_nm: 0,
            locked: false,
        };
        // The depth and the integer rounding of exact boxes can only
        // shrink the pad. Its outward copper bounds cover either shape.
        let check_edges_zero = || {
            self.any_edge(bounds, |a, b| {
                track_contacts_pad_shape(&as_zero_track(a, b), p, CONTACT_OVERLAP_NM)
            })
        };
        let touches_rect = |lo2: Point, hi2: Point| {
            if lo2[0] > hi2[0] || lo2[1] > hi2[1] {
                return false;
            }
            let shrunk = || {
                self.any_edge(bounds, |a, b| {
                    segment_near_rect(a.map(|x| 2 * x), b.map(|x| 2 * x), lo2, hi2, 0, true)
                })
            };
            self.contains::<2>(lo2) || shrunk()
        };
        match p.shape {
            Shape::Union { .. } => p.parts().any(|part| self.connects_pad_shape(part)),
            Shape::Circle { radius_nm } => {
                if *radius_nm < CONTACT_OVERLAP_NM {
                    return false;
                }
                self.contains::<1>(p.at) || check_edges_zero()
            }
            Shape::Capsule {
                start_nm, width_nm, ..
            } => {
                if (*width_nm / 2) * 2 < 2 * CONTACT_OVERLAP_NM {
                    return false;
                }
                self.contains::<1>(*start_nm) || check_edges_zero()
            }
            Shape::RoundRect {
                half_size_nm,
                radius_nm,
            } if *radius_nm >= CONTACT_OVERLAP_NM
                && half_size_nm[0] >= *radius_nm
                && half_size_nm[1] >= *radius_nm =>
            {
                self.contains::<1>(p.at) || check_edges_zero()
            }
            Shape::BoxExact {
                center_2x,
                half_size_2x,
                radius_2x,
            } if (*radius_2x / 2) * 2 >= 2 * CONTACT_OVERLAP_NM
                && (half_size_2x[0] / 2) * 2 >= (*radius_2x / 2) * 2
                && (half_size_2x[1] / 2) * 2 >= (*radius_2x / 2) * 2 =>
            {
                self.contains::<2>(*center_2x) || check_edges_zero()
            }
            Shape::Rect { half_size_nm: h }
            | Shape::RoundRect {
                half_size_nm: h, ..
            } => {
                let lo2 = [
                    (p.at[0] - h[0]) * 2 + 2 * CONTACT_OVERLAP_NM,
                    (p.at[1] - h[1]) * 2 + 2 * CONTACT_OVERLAP_NM,
                ];
                let hi2 = [
                    (p.at[0] + h[0]) * 2 - 2 * CONTACT_OVERLAP_NM,
                    (p.at[1] + h[1]) * 2 - 2 * CONTACT_OVERLAP_NM,
                ];
                touches_rect(lo2, hi2)
            }
            Shape::BoxExact {
                center_2x,
                half_size_2x,
                ..
            } => {
                let half2 = [(half_size_2x[0] / 2) * 2, (half_size_2x[1] / 2) * 2];
                let lo2 = [
                    center_2x[0] - half2[0] + 2 * CONTACT_OVERLAP_NM,
                    center_2x[1] - half2[1] + 2 * CONTACT_OVERLAP_NM,
                ];
                let hi2 = [
                    center_2x[0] + half2[0] - 2 * CONTACT_OVERLAP_NM,
                    center_2x[1] + half2[1] - 2 * CONTACT_OVERLAP_NM,
                ];
                touches_rect(lo2, hi2)
            }
            Shape::ConvexPolygon {
                vertices,
                radius_nm,
            } => {
                if *radius_nm >= CONTACT_OVERLAP_NM {
                    (!vertices.is_empty() && self.contains::<1>(vertices[0])) || check_edges_zero()
                } else {
                    filled_polygons_overlap(vertices, &[], outer, holes)
                }
            }
        }
    }

    pub(crate) fn connects_via(&mut self, v: &Via) -> bool {
        self.connects_track(&via_land(v))
    }

    pub(crate) fn connects_track(&mut self, t: &Track) -> bool {
        let (outer, holes) = (self.outer, self.holes);
        if outer.len() < 3 || !bounds_overlap(t.copper_bounds(), self.bounds) {
            return false;
        }
        let wt = (t.width_nm / 2) * 2;
        if wt < 2 * CONTACT_OVERLAP_NM {
            return false;
        }
        self.prepare();
        if self.contains::<1>(t.start) || self.contains::<1>(t.end) {
            return true;
        }
        track_near_polygon_rings(t.start, t.end, wt, -CONTACT_OVERLAP_NM, outer, holes, true)
    }
}

pub fn track_connects_filled_polygon(t: &Track, outer: &[Point], holes: &[Vec<Point>]) -> bool {
    FillContacts::single(outer, holes).connects_track(t)
}

pub(crate) fn track_lands_on_filled_polygon(
    t: &Track,
    outer: &[Point],
    holes: &[Vec<Point>],
) -> bool {
    t.width_nm >= 2 * CONTACT_OVERLAP_NM
        && track_near_filled_polygon(t.start, t.end, 0, 0, outer, holes, true)
}

pub fn via_connects_filled_polygon(v: &Via, outer: &[Point], holes: &[Vec<Point>]) -> bool {
    track_connects_filled_polygon(&via_land(v), outer, holes)
}

pub fn graphic_connects_filled_polygon(
    g: &CopperGraphic,
    outer: &[Point],
    holes: &[Vec<Point>],
) -> bool {
    if outer.len() < 3 || !bounds_overlap(g.copper_bounds(), ring_bounds(outer)) {
        return false;
    }
    let as_track = |a: Point, b: Point, w: i64| Track {
        id: String::new(),
        net: g.net,
        layer: g.layer.clone(),
        start: a,
        end: b,
        width_nm: w,
        locked: false,
    };
    match &g.shape {
        GraphicShape::Segment {
            start,
            end,
            width_nm,
        } => track_connects_filled_polygon(&as_track(*start, *end, *width_nm), outer, holes),
        GraphicShape::Arc {
            start,
            mid,
            end,
            width_nm,
        } => {
            if [*start, *mid, *end].iter().any(|&pt| {
                track_connects_filled_polygon(&as_track(pt, pt, *width_nm), outer, holes)
            }) {
                return true;
            }
            let (chords, sag) = arc_to_conservative_chords(*start, *mid, *end);
            let w_shrunk = (*width_nm - 2 * sag).max(0);
            w_shrunk >= 2 * CONTACT_OVERLAP_NM
                && chords.windows(2).any(|w| {
                    track_connects_filled_polygon(&as_track(w[0], w[1], w_shrunk), outer, holes)
                })
        }
        GraphicShape::Circle {
            center,
            radius_nm,
            width_nm,
            filled,
        } => {
            if *filled {
                let r_eff = *radius_nm + *width_nm / 2;
                track_connects_filled_polygon(&as_track(*center, *center, 2 * r_eff), outer, holes)
            } else {
                let cw = (*width_nm / 2) * 2;
                if cw < 2 * CONTACT_OVERLAP_NM {
                    return false;
                }
                let check_ring = |ring: &[Point]| {
                    let n = ring.len();
                    (0..n).any(|i| {
                        track_near_circle(
                            ring[i],
                            ring[(i + 1) % n],
                            0,
                            -CONTACT_OVERLAP_NM,
                            *center,
                            *radius_nm,
                            cw,
                            false,
                            true,
                        )
                    })
                };
                check_ring(outer)
                    || holes.iter().any(|h| check_ring(h))
                    || [
                        [center[0] + *radius_nm, center[1]],
                        [center[0] - *radius_nm, center[1]],
                        [center[0], center[1] + *radius_nm],
                        [center[0], center[1] - *radius_nm],
                    ]
                    .into_iter()
                    .any(|pt| point_in_polygon_with_holes(pt, outer, holes))
            }
        }
        GraphicShape::Polygon {
            outer: go,
            holes: gh,
            width_nm,
            filled,
        } => {
            let wg = (*width_nm / 2) * 2;
            let check_g_ring = |ring: &[Point]| {
                let n = ring.len();
                (0..n).any(|i| {
                    track_connects_filled_polygon(
                        &as_track(ring[i], ring[(i + 1) % n], wg),
                        outer,
                        holes,
                    )
                })
            };
            check_g_ring(go)
                || gh.iter().any(|h| check_g_ring(h))
                || (*filled && filled_polygons_overlap(go, gh, outer, holes))
        }
    }
}

pub fn graphic_connects_pad(g: &CopperGraphic, p: &Pad) -> bool {
    let as_track = |a: Point, b: Point, w: i64| Track {
        id: String::new(),
        net: g.net,
        layer: g.layer.clone(),
        start: a,
        end: b,
        width_nm: w,
        locked: false,
    };
    match &g.shape {
        GraphicShape::Segment {
            start,
            end,
            width_nm,
        } => track_connects_pad(&as_track(*start, *end, *width_nm), p),
        GraphicShape::Arc {
            start,
            mid,
            end,
            width_nm,
        } => {
            if [*start, *mid, *end]
                .iter()
                .any(|&pt| track_connects_pad(&as_track(pt, pt, *width_nm), p))
            {
                return true;
            }
            let (chords, sag) = arc_to_conservative_chords(*start, *mid, *end);
            let w_shrunk = (*width_nm - 2 * sag).max(0);
            w_shrunk > 0
                && chords
                    .windows(2)
                    .any(|w| track_connects_pad(&as_track(w[0], w[1], w_shrunk), p))
        }
        GraphicShape::Circle {
            center,
            radius_nm,
            width_nm,
            filled,
        } => {
            if *filled {
                let synth = Pad {
                    id: String::new(),
                    net: g.net,
                    at: *center,
                    layers: vec![g.layer.clone()],
                    local_clearance_nm: None,
                    zone_connection: crate::model::PadZoneConnection::Inherited,
                    thermal_gap_nm: None,
                    thermal_spoke_width_nm: None,
                    thermal_spoke_angle_mdeg: None,
                    orientation_mdeg: 0,
                    footprint_ref: None,
                    pad_number: None,
                    fromto_id: None,
                    shape: Shape::Circle {
                        radius_nm: *radius_nm + *width_nm / 2,
                    },
                    drill: None,
                };
                pads_touch(&synth, p)
            } else {
                unfilled_circle_connects_pad(*center, *radius_nm, *width_nm, p)
            }
        }
        GraphicShape::Polygon {
            outer,
            holes,
            width_nm,
            filled,
        } => {
            if *filled && zone_fill_connects_pad(outer, holes, p) {
                return true;
            }
            let check_ring = |ring: &[Point]| {
                let n = ring.len();
                (0..n).any(|i| {
                    track_connects_pad(&as_track(ring[i], ring[(i + 1) % n], *width_nm), p)
                })
            };
            check_ring(outer) || holes.iter().any(|h| check_ring(h))
        }
    }
}

fn unfilled_circles_connect(ca: Point, ra: i64, wa: i64, cb: Point, rb: i64, wb: i64) -> bool {
    unfilled_circles_near(ca, ra, wa, cb, rb, wb, -CONTACT_OVERLAP_NM, true)
}

fn unfilled_circles_near(
    ca: Point,
    ra: i64,
    wa: i64,
    cb: Point,
    rb: i64,
    wb: i64,
    clearance: i64,
    inclusive: bool,
) -> bool {
    let ha = wa / 2;
    let hb = wb / 2;
    if i128::from(ha) + i128::from(hb) + i128::from(clearance) < 0 {
        return false;
    }
    let r_out_a = ra + ha;
    let r_in_a = ra - ha;
    let r_out_b = rb + hb;
    let r_in_b = rb - hb;
    let d2 = dot(sub(ca, cb), sub(ca, cb));
    let outer = i128::from(r_out_a) + i128::from(r_out_b) + i128::from(clearance);
    if outer < 0 || !compare(d2, sq(outer), inclusive) {
        return false;
    }
    let gap_a = i128::from(r_in_b) - i128::from(r_out_a) - i128::from(clearance);
    if gap_a > 0 && !compare(sq(gap_a), d2, inclusive) {
        return false;
    }
    let gap_b = i128::from(r_in_a) - i128::from(r_out_b) - i128::from(clearance);
    if gap_b > 0 && !compare(sq(gap_b), d2, inclusive) {
        return false;
    }
    true
}

pub fn graphics_connect(a: &CopperGraphic, b: &CopperGraphic) -> bool {
    let as_track = |s: Point, e: Point, w: i64, net: u32| Track {
        id: String::new(),
        net,
        layer: a.layer.clone(),
        start: s,
        end: e,
        width_nm: w,
        locked: false,
    };
    match (&a.shape, &b.shape) {
        (
            GraphicShape::Segment {
                start,
                end,
                width_nm,
            },
            _,
        ) => track_connects_graphic(&as_track(*start, *end, *width_nm, a.net), b),
        (_, GraphicShape::Segment { .. }) => graphics_connect(b, a),
        (
            GraphicShape::Arc {
                start: sa,
                mid: ma,
                end: ea,
                width_nm: wa,
            },
            GraphicShape::Arc {
                start: sb,
                mid: mb,
                end: eb,
                width_nm: wb,
            },
        ) => {
            if [*sa, *ma, *ea]
                .iter()
                .any(|&pt| track_connects_graphic(&as_track(pt, pt, *wa, a.net), b))
                || [*sb, *mb, *eb]
                    .iter()
                    .any(|&pt| track_connects_graphic(&as_track(pt, pt, *wb, b.net), a))
            {
                return true;
            }
            let (ca, sag_a) = arc_to_conservative_chords(*sa, *ma, *ea);
            let (cb, sag_b) = arc_to_conservative_chords(*sb, *mb, *eb);
            let gap2 = i128::from((*wa / 2) * 2) + i128::from((*wb / 2) * 2)
                - 2 * i128::from(CONTACT_OVERLAP_NM)
                - 2 * i128::from(sag_a)
                - 2 * i128::from(sag_b);
            gap2 >= 0
                && ca.windows(2).any(|u| {
                    cb.windows(2)
                        .any(|v| segments_near(u[0], u[1], v[0], v[1], gap2, true))
                })
        }
        (
            GraphicShape::Arc {
                start,
                mid,
                end,
                width_nm: aw,
            },
            GraphicShape::Circle {
                center,
                radius_nm,
                width_nm: cw,
                filled,
            },
        ) => {
            if [*start, *mid, *end]
                .iter()
                .any(|&pt| track_connects_graphic(&as_track(pt, pt, *aw, a.net), b))
            {
                return true;
            }
            let (chords, sag) = arc_to_conservative_chords(*start, *mid, *end);
            chords.windows(2).any(|w| {
                track_near_circle(
                    w[0],
                    w[1],
                    (*aw / 2) * 2,
                    -CONTACT_OVERLAP_NM - sag,
                    *center,
                    *radius_nm,
                    (*cw / 2) * 2,
                    *filled,
                    true,
                )
            })
        }
        (GraphicShape::Circle { .. }, GraphicShape::Arc { .. }) => graphics_connect(b, a),
        (
            GraphicShape::Arc {
                start,
                mid,
                end,
                width_nm: aw,
            },
            GraphicShape::Polygon {
                outer,
                holes,
                width_nm: pw,
                ..
            },
        ) => {
            if [*start, *mid, *end]
                .iter()
                .any(|&pt| track_connects_graphic(&as_track(pt, pt, *aw, a.net), b))
            {
                return true;
            }
            let (chords, sag) = arc_to_conservative_chords(*start, *mid, *end);
            let gap2 = i128::from((*aw / 2) * 2) + i128::from((*pw / 2) * 2)
                - 2 * i128::from(CONTACT_OVERLAP_NM)
                - 2 * i128::from(sag);
            if gap2 < 0 {
                return false;
            }
            let check_ring = |ring: &[Point]| {
                let n = ring.len();
                chords.windows(2).any(|w| {
                    (0..n)
                        .any(|i| segments_near(w[0], w[1], ring[i], ring[(i + 1) % n], gap2, true))
                })
            };
            check_ring(outer) || holes.iter().any(|h| check_ring(h))
        }
        (GraphicShape::Polygon { .. }, GraphicShape::Arc { .. }) => graphics_connect(b, a),
        (
            GraphicShape::Circle {
                center: ca,
                radius_nm: ra,
                width_nm: wa,
                filled: fa,
            },
            GraphicShape::Circle {
                center: cb,
                radius_nm: rb,
                width_nm: wb,
                filled: fb,
            },
        ) => match (*fa, *fb) {
            (true, true) | (true, false) => {
                let r_eff = *ra + *wa / 2;
                track_connects_graphic(&as_track(*ca, *ca, 2 * r_eff, a.net), b)
            }
            (false, true) => {
                let r_eff = *rb + *wb / 2;
                track_connects_graphic(&as_track(*cb, *cb, 2 * r_eff, b.net), a)
            }
            (false, false) => unfilled_circles_connect(*ca, *ra, *wa, *cb, *rb, *wb),
        },
        (
            GraphicShape::Circle {
                center,
                radius_nm,
                width_nm: cw,
                filled,
            },
            GraphicShape::Polygon {
                outer,
                holes,
                width_nm: pw,
                filled: poly_filled,
            },
        ) => {
            if *filled {
                let r_eff = *radius_nm + *cw / 2;
                return track_connects_graphic(&as_track(*center, *center, 2 * r_eff, a.net), b);
            }
            let check_ring = |ring: &[Point]| {
                let n = ring.len();
                (0..n).any(|i| {
                    track_connects_graphic(&as_track(ring[i], ring[(i + 1) % n], *pw, b.net), a)
                })
            };
            if check_ring(outer) || holes.iter().any(|h| check_ring(h)) {
                return true;
            }
            *poly_filled
                && (*cw / 2) * 2 >= 2 * CONTACT_OVERLAP_NM
                && [
                    [center[0] + *radius_nm, center[1]],
                    [center[0] - *radius_nm, center[1]],
                    [center[0], center[1] + *radius_nm],
                    [center[0], center[1] - *radius_nm],
                ]
                .into_iter()
                .any(|pt| point_in_polygon_with_holes(pt, outer, holes))
        }
        (GraphicShape::Polygon { .. }, GraphicShape::Circle { .. }) => graphics_connect(b, a),
        (
            GraphicShape::Polygon {
                outer: oa,
                holes: ha,
                width_nm: wa,
                filled: fa,
            },
            GraphicShape::Polygon {
                outer: ob,
                holes: hb,
                width_nm: wb,
                filled: fb,
            },
        ) => {
            let check_rings = |outer: &[Point],
                               holes: &[Vec<Point>],
                               w: i64,
                               net: u32,
                               other: &CopperGraphic| {
                let check_ring = |ring: &[Point]| {
                    let n = ring.len();
                    (0..n).any(|i| {
                        track_connects_graphic(&as_track(ring[i], ring[(i + 1) % n], w, net), other)
                    })
                };
                check_ring(outer) || holes.iter().any(|h| check_ring(h))
            };
            check_rings(oa, ha, *wa, a.net, b)
                || check_rings(ob, hb, *wb, b.net, a)
                || (*fa && *fb && filled_polygons_overlap(oa, ha, ob, hb))
        }
    }
}

pub fn mask_overlaps_pad(m: &MaskAperture, p: &Pad) -> bool {
    let exp = m.expansion_nm.max(0);
    match &m.shape {
        GraphicShape::Segment {
            start,
            end,
            width_nm,
        } => track_near_pad(*start, *end, *width_nm, exp, p, false),
        GraphicShape::Arc {
            start,
            mid,
            end,
            width_nm,
        } => {
            let (chords, sag) = arc_to_conservative_chords(*start, *mid, *end);
            chords
                .windows(2)
                .any(|w| track_near_pad(w[0], w[1], *width_nm, exp + sag, p, false))
        }
        GraphicShape::Circle {
            center,
            radius_nm,
            width_nm,
            filled,
        } => {
            if *filled {
                track_near_pad(*center, *center, 2 * *radius_nm + *width_nm, exp, p, false)
            } else {
                unfilled_circle_near_pad(*center, *radius_nm, *width_nm, exp, p, false)
            }
        }
        GraphicShape::Polygon {
            outer,
            holes,
            width_nm,
            filled,
        } => {
            if *filled && zone_fill_connects_pad(outer, holes, p) {
                return true;
            }
            let check_ring = |ring: &[Point]| {
                let n = ring.len();
                (0..n).any(|i| track_near_pad(ring[i], ring[(i + 1) % n], *width_nm, exp, p, false))
            };
            check_ring(outer) || holes.iter().any(|h| check_ring(h))
        }
    }
}

pub fn mask_overlaps_filled_polygon(
    m: &MaskAperture,
    outer: &[Point],
    holes: &[Vec<Point>],
) -> bool {
    if outer.len() < 3 {
        return false;
    }
    let exp = m.expansion_nm.max(0);
    match &m.shape {
        GraphicShape::Segment {
            start,
            end,
            width_nm,
        } => track_near_filled_polygon(*start, *end, *width_nm, exp, outer, holes, false),
        GraphicShape::Arc {
            start,
            mid,
            end,
            width_nm,
        } => {
            let (chords, sag) = arc_to_conservative_chords(*start, *mid, *end);
            chords.windows(2).any(|w| {
                track_near_filled_polygon(w[0], w[1], *width_nm, exp + sag, outer, holes, false)
            })
        }
        GraphicShape::Circle {
            center,
            radius_nm,
            width_nm,
            filled,
        } => {
            if *filled {
                track_near_filled_polygon(
                    *center,
                    *center,
                    2 * *radius_nm + *width_nm,
                    exp,
                    outer,
                    holes,
                    false,
                )
            } else {
                let check_ring = |ring: &[Point]| {
                    let n = ring.len();
                    (0..n).any(|i| {
                        track_near_circle(
                            ring[i],
                            ring[(i + 1) % n],
                            0,
                            exp,
                            *center,
                            *radius_nm,
                            *width_nm,
                            false,
                            false,
                        )
                    })
                };
                check_ring(outer)
                    || holes.iter().any(|h| check_ring(h))
                    || [
                        [center[0] + *radius_nm, center[1]],
                        [center[0] - *radius_nm, center[1]],
                        [center[0], center[1] + *radius_nm],
                        [center[0], center[1] - *radius_nm],
                    ]
                    .into_iter()
                    .any(|pt| point_in_polygon_with_holes(pt, outer, holes))
            }
        }
        GraphicShape::Polygon {
            outer: mo,
            holes: mh,
            width_nm,
            filled,
        } => {
            let check_m_ring = |ring: &[Point]| {
                let n = ring.len();
                (0..n).any(|i| {
                    track_near_filled_polygon(
                        ring[i],
                        ring[(i + 1) % n],
                        *width_nm,
                        exp,
                        outer,
                        holes,
                        false,
                    )
                })
            };
            if check_m_ring(mo) || mh.iter().any(|h| check_m_ring(h)) {
                return true;
            }
            if *filled {
                if filled_polygons_overlap(mo, mh, outer, holes) {
                    return true;
                }
                let check_poly_ring = |ring: &[Point]| {
                    let n = ring.len();
                    (0..n).any(|i| {
                        track_near_filled_polygon(
                            ring[i],
                            ring[(i + 1) % n],
                            *width_nm,
                            exp,
                            mo,
                            mh,
                            false,
                        )
                    })
                };
                return check_poly_ring(outer) || holes.iter().any(|h| check_poly_ring(h));
            }
            false
        }
    }
}

pub fn mask_overlaps_graphic(m: &MaskAperture, g: &CopperGraphic) -> bool {
    let exp = m.expansion_nm.max(0);
    match &g.shape {
        GraphicShape::Segment {
            start,
            end,
            width_nm,
        } => track_near_mask(*start, *end, *width_nm, 0, m, false),
        GraphicShape::Arc {
            start,
            mid,
            end,
            width_nm,
        } => {
            let (chords, sag) = arc_to_conservative_chords(*start, *mid, *end);
            chords
                .windows(2)
                .any(|w| track_near_mask(w[0], w[1], *width_nm + 2 * sag, 0, m, false))
        }
        GraphicShape::Circle {
            center,
            radius_nm,
            width_nm,
            filled: true,
        } => track_near_mask(*center, *center, 2 * *radius_nm + *width_nm, 0, m, false),
        GraphicShape::Circle {
            center,
            radius_nm,
            width_nm,
            filled: false,
        } => match &m.shape {
            GraphicShape::Segment {
                start,
                end,
                width_nm: mw,
            } => track_near_circle(
                *start, *end, *mw, exp, *center, *radius_nm, *width_nm, false, false,
            ),
            GraphicShape::Arc {
                start,
                mid,
                end,
                width_nm: mw,
            } => {
                let (chords, sag) = arc_to_conservative_chords(*start, *mid, *end);
                chords.windows(2).any(|w| {
                    track_near_circle(
                        w[0],
                        w[1],
                        *mw,
                        exp + sag,
                        *center,
                        *radius_nm,
                        *width_nm,
                        false,
                        false,
                    )
                })
            }
            GraphicShape::Circle {
                center: mc,
                radius_nm: mr,
                width_nm: mw,
                filled: true,
            } => track_near_circle(
                *mc,
                *mc,
                2 * *mr + *mw,
                exp,
                *center,
                *radius_nm,
                *width_nm,
                false,
                false,
            ),
            GraphicShape::Circle {
                center: mc,
                radius_nm: mr,
                width_nm: mw,
                filled: false,
            } => unfilled_circles_near(*mc, *mr, *mw, *center, *radius_nm, *width_nm, exp, false),
            GraphicShape::Polygon {
                outer,
                holes,
                width_nm: mw,
                filled,
            } => {
                let check_ring = |ring: &[Point]| {
                    let n = ring.len();
                    (0..n).any(|i| {
                        track_near_circle(
                            ring[i],
                            ring[(i + 1) % n],
                            *mw,
                            exp,
                            *center,
                            *radius_nm,
                            *width_nm,
                            false,
                            false,
                        )
                    })
                };
                check_ring(outer)
                    || holes.iter().any(|h| check_ring(h))
                    || (*filled
                        && [
                            [center[0] + *radius_nm, center[1]],
                            [center[0] - *radius_nm, center[1]],
                            [center[0], center[1] + *radius_nm],
                            [center[0], center[1] - *radius_nm],
                        ]
                        .into_iter()
                        .any(|pt| point_in_polygon_with_holes(pt, outer, holes)))
            }
        },
        GraphicShape::Polygon {
            outer,
            holes,
            width_nm,
            filled,
        } => {
            let check_ring = |ring: &[Point]| {
                let n = ring.len();
                (0..n).any(|i| track_near_mask(ring[i], ring[(i + 1) % n], *width_nm, 0, m, false))
            };
            check_ring(outer)
                || holes.iter().any(|h| check_ring(h))
                || (*filled && mask_overlaps_filled_polygon(m, outer, holes))
        }
    }
}

pub fn mask_apertures_overlap(a: &MaskAperture, b: &MaskAperture, web_nm: i64) -> bool {
    let mut grown = a.clone();
    grown.expansion_nm = a.expansion_nm.max(0) + b.expansion_nm.max(0) + web_nm.max(0);
    let g = CopperGraphic {
        id: String::new(),
        net: 0,
        layer: b.layer.clone(),
        shape: b.shape.clone(),
    };
    mask_overlaps_graphic(&grown, &g)
}

pub fn point_in_pad(pt: Point, p: &Pad) -> bool {
    point_in_pad_shape(pt, p.geometry())
}

fn point_in_pad_shape(pt: Point, p: PadGeometry<'_>) -> bool {
    match p.shape {
        Shape::Union { .. } => p.parts().any(|part| point_in_pad_shape(pt, part)),
        Shape::Circle { radius_nm } => {
            *radius_nm > 0 && track_near_core(pt, pt, 0, 0, p.at, p.at, *radius_nm, false)
        }
        Shape::Rect { half_size_nm: h } => {
            (i128::from(pt[0]) - i128::from(p.at[0])).abs() < i128::from(h[0])
                && (i128::from(pt[1]) - i128::from(p.at[1])).abs() < i128::from(h[1])
        }
        Shape::RoundRect {
            half_size_nm: h,
            radius_nm: r,
        } => {
            if *r <= 0 {
                (i128::from(pt[0]) - i128::from(p.at[0])).abs() < i128::from(h[0])
                    && (i128::from(pt[1]) - i128::from(p.at[1])).abs() < i128::from(h[1])
            } else {
                track_near_core(
                    pt,
                    pt,
                    0,
                    0,
                    [p.at[0] - (h[0] - r), p.at[1] - (h[1] - r)],
                    [p.at[0] + (h[0] - r), p.at[1] + (h[1] - r)],
                    *r,
                    false,
                )
            }
        }
        Shape::BoxExact {
            center_2x,
            half_size_2x,
            radius_2x,
        } => {
            if *radius_2x <= 0 {
                (2 * i128::from(pt[0]) - i128::from(center_2x[0])).abs()
                    < i128::from(half_size_2x[0])
                    && (2 * i128::from(pt[1]) - i128::from(center_2x[1])).abs()
                        < i128::from(half_size_2x[1])
            } else {
                let core_half = [half_size_2x[0] - radius_2x, half_size_2x[1] - radius_2x];
                track_near_core_2x(
                    pt,
                    pt,
                    0,
                    0,
                    [center_2x[0] - core_half[0], center_2x[1] - core_half[1]],
                    [center_2x[0] + core_half[0], center_2x[1] + core_half[1]],
                    *radius_2x,
                    false,
                )
            }
        }
        Shape::Capsule {
            start_nm,
            end_nm,
            width_nm,
        } => {
            *width_nm > 0 && segments_near(pt, pt, *start_nm, *end_nm, i128::from(*width_nm), false)
        }
        Shape::ConvexPolygon {
            vertices,
            radius_nm,
        } => {
            if *radius_nm <= 0 {
                let n = vertices.len();
                n >= 3
                    && (0..n).all(|i| {
                        cross(
                            sub(vertices[(i + 1) % n], vertices[i]),
                            sub(pt, vertices[i]),
                        ) > 0
                    })
            } else {
                track_near_convex_poly(pt, pt, 0, 0, vertices, *radius_nm, false)
            }
        }
    }
}

fn seg_dist2_rat(pt: Point, a: Point, b: Point) -> (u128, u128) {
    let v = sub(b, a);
    let w = sub(pt, a);
    let len2 = dot(v, v);
    let proj = dot(w, v);
    if len2 <= 0 || proj <= 0 {
        return (dot(w, w) as u128, 1);
    }
    if proj >= len2 {
        let e = sub(pt, b);
        return (dot(e, e) as u128, 1);
    }
    let c = cross(v, w).unsigned_abs();
    (c * c, len2 as u128)
}

fn rat_cmp(a: (u128, u128), b: (u128, u128)) -> std::cmp::Ordering {
    let (q1, r1) = (a.0 / a.1, a.0 % a.1);
    let (q2, r2) = (b.0 / b.1, b.0 % b.1);
    q1.cmp(&q2).then_with(|| (r1 * b.1).cmp(&(r2 * a.1)))
}

fn pad_dist2_rat(pt: Point, p: PadGeometry<'_>) -> (u128, u128) {
    match &p.shape {
        Shape::Capsule {
            start_nm, end_nm, ..
        } => seg_dist2_rat(pt, *start_nm, *end_nm),
        Shape::ConvexPolygon { vertices, .. } => {
            if point_in_convex_poly(pt, vertices) {
                return (0, 1);
            }
            let n = vertices.len();
            (0..n)
                .map(|i| seg_dist2_rat(pt, vertices[i], vertices[(i + 1) % n]))
                .min_by(|&x, &y| rat_cmp(x, y))
                .unwrap_or((u128::MAX, 1))
        }
        _ => (u128::MAX, 1),
    }
}

pub fn segment_pad_interior_candidates(a: Point, b: Point, p: &Pad) -> [Option<Point>; 2] {
    let pad = p.geometry();
    if !matches!(pad.shape, Shape::Union { .. }) {
        return segment_primitive_interior_candidates(a, b, pad);
    }
    // The intersection with a non-convex union may be several intervals.
    // Find interior contacts on each primitive before choosing the nearest and deepest.
    let mut near = None;
    let mut deep = None;
    let axis = usize::from(a[0] == b[0]);
    let distance = |pt: Point| (pt[axis] - a[axis]).abs();
    for part in pad.parts() {
        for pt in segment_primitive_interior_candidates(a, b, part)
            .into_iter()
            .flatten()
        {
            if near.is_none_or(|q| distance(pt) < distance(q)) {
                near = Some(pt);
            }
            if deep.is_none_or(|q| distance(pt) > distance(q)) {
                deep = Some(pt);
            }
        }
    }
    [deep, near.filter(|q| Some(*q) != deep)]
}

fn segment_primitive_interior_candidates(
    a: Point,
    b: Point,
    p: PadGeometry<'_>,
) -> [Option<Point>; 2] {
    if a == b {
        return [point_in_pad_shape(b, p).then_some(b), None];
    }
    let k = usize::from(a[0] == b[0]);
    let len = (b[k] - a[k]).abs();
    let dir = (b[k] - a[k]).signum();
    let pt_at = |d: i64| -> Point {
        let mut pt = a;
        pt[k] += d * dir;
        pt
    };
    let (plo, phi) = p.copper_bounds();
    if a[1 - k] < plo[1 - k] || a[1 - k] > phi[1 - k] {
        return [None, None];
    }
    let (d_min, d_max) = if dir > 0 {
        ((plo[k] - a[k]).max(1), (phi[k] - a[k]).min(len))
    } else {
        ((a[k] - phi[k]).max(1), (a[k] - plo[k]).min(len))
    };
    if d_min > d_max {
        return [None, None];
    }
    let mut best_d: Option<i64> = if point_in_pad_shape(b, p) {
        Some(len)
    } else {
        None
    };
    if best_d.is_none() {
        let d_center = ((p.copper_center()[k] - a[k]) * dir).clamp(d_min, d_max);
        let d_mid = d_min + (d_max - d_min) / 2;
        for cand in [d_center, d_mid, d_min, d_max] {
            if point_in_pad_shape(pt_at(cand), p) {
                best_d = Some(cand);
                break;
            }
        }
        if best_d.is_none()
            && matches!(p.shape, Shape::Capsule { .. } | Shape::ConvexPolygon { .. })
        {
            let mut lo = d_min;
            let mut hi = d_max;
            while hi - lo > 3 {
                let m1 = lo + (hi - lo) / 3;
                let m2 = hi - (hi - lo) / 3;
                if rat_cmp(pad_dist2_rat(pt_at(m1), p), pad_dist2_rat(pt_at(m2), p))
                    != std::cmp::Ordering::Greater
                {
                    hi = m2;
                } else {
                    lo = m1;
                }
            }
            for d in lo..=hi {
                if point_in_pad_shape(pt_at(d), p) {
                    best_d = Some(d);
                    break;
                }
            }
        }
    }
    let Some(d_deep) = best_d else {
        return [None, None];
    };
    let primary = pt_at(d_deep);
    let mut lo = d_min;
    let mut hi = d_deep;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if point_in_pad_shape(pt_at(mid), p) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let near = (lo < d_deep).then(|| pt_at(lo));
    [Some(primary), near]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_candidates_keep_closing_edges_and_tangencies() {
        let ring = [[-5, 0], [-5, 5], [5, 5], [5, 0]];
        let mut calls = Vec::new();
        assert!(!any_ring_edge(&ring, ([-1, -1], [1, 0]), |a, b| {
            calls.push((a, b));
            false
        }));
        assert_eq!(calls, [(ring[3], ring[0])]);
        assert!(!any_ring_edge(
            &[],
            ([-1, -1], [1, 1]),
            |_, _| unreachable!()
        ));
        for x in -7..=7 {
            for y in -7..=7 {
                let lo = [x, y];
                let hi = [x + 1, y + 3];
                let hits = |a, b| segment_near_rect(a, b, lo, hi, 0, true);
                let expected = (0..ring.len()).any(|i| hits(ring[i], ring[(i + 1) % ring.len()]));
                assert_eq!(any_ring_edge(&ring, (lo, hi), hits), expected);
            }
        }
    }

    #[test]
    fn compact_line_groups_match_wide_overlap_checks() {
        // Adjacent collinear spans may touch. The cut into the hole is
        // followed in both directions, which is also permitted.
        let mut ring: Vec<Point> = (-2048..=2048).map(|x| [x, -100]).collect();
        ring.extend([
            [2048, 110],
            [-2048, 110],
            [-2048, 0],
            [0, 0],
            [0, 50],
            [100, 50],
            [100, 0],
            [0, 0],
            [-2048, 0],
        ]);
        for axis in 0..2 {
            for _ in 0..2 {
                for shift in [0, (1 << 30) - 2049, -(1 << 30) + 2049, 1 << 30] {
                    let mut moved = ring.clone();
                    for p in &mut moved {
                        p[axis] += shift;
                    }
                    assert!(check_wide_spans(&moved));
                    assert!(is_valid_closed_ring(&moved));
                    let p = moved[0];
                    let q = moved[7];
                    moved.extend([p, q]);
                    assert!(!check_wide_spans(&moved));
                    assert!(!is_valid_closed_ring(&moved));
                }
                ring.reverse();
            }
            for p in &mut ring {
                p.swap(0, 1);
            }
        }
    }

    #[test]
    fn diagonal_segments_match_intersection_and_all_four_endpoints() {
        // Vary the slope and both ends of CD independently. This includes
        // parallel, collinear and crossing lines with the meeting point
        // before, on and after AB. Both orderings of CD occur in the grid.
        let points = (-3..=3)
            .flat_map(|x| (-3..=3).map(move |y| [x, y]))
            .collect::<Vec<Point>>();
        for (a, b) in [
            ([-2, -1], [2, 1]),
            ([2, -2], [0, 2]),
            ([1, 1], [-1, -1]),
            ([-3, 0], [-2, -2]),
        ] {
            for &c in &points {
                for &d in &points {
                    for gap in [0, 1, 2, 3, 4, 6, 9] {
                        for inclusive in [false, true] {
                            let want = (gap > 0 || inclusive)
                                && (intersects(a, b, c, d)
                                    || point_near_segment(a, c, d, gap, inclusive)
                                    || point_near_segment(b, c, d, gap, inclusive)
                                    || point_near_segment(c, a, b, gap, inclusive)
                                    || point_near_segment(d, a, b, gap, inclusive));
                            assert_eq!(
                                segments_near(a, b, c, d, gap, inclusive),
                                want,
                                "{a:?} {b:?}, {c:?} {d:?}, {gap} {inclusive}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn supporting_corner_distance_matches_four_edge_oracle() {
        let points = (-3..=3)
            .flat_map(|x| (-3..=3).map(move |y| [x, y]))
            .collect::<Vec<Point>>();
        for &(lo, hi) in &[
            ([-1, 0], [2, 2]),
            ([0, 2], [1, 2]),
            ([-3, -2], [-3, 2]),
            ([1, 1], [1, 1]),
            ([-4, -4], [4, 4]),
        ] {
            let inside = |p: Point| (0..2).all(|k| p[k] >= lo[k] && p[k] <= hi[k]);
            let corners = [lo, [hi[0], lo[1]], hi, [lo[0], hi[1]]];
            for &a in &points {
                for &b in &points {
                    for gap in 0..=7 {
                        for inc in [false, true] {
                            let want = (gap > 0 || inc)
                                && (inside(a)
                                    || inside(b)
                                    || (0..4).any(|i| {
                                        let (c, d) = (corners[i], corners[(i + 1) % 4]);
                                        intersects(a, b, c, d)
                                            || point_near_segment(a, c, d, gap, inc)
                                            || point_near_segment(b, c, d, gap, inc)
                                            || point_near_segment(c, a, b, gap, inc)
                                            || point_near_segment(d, a, b, gap, inc)
                                    }));
                            assert_eq!(
                                segment_near_rect(a, b, lo, hi, gap, inc),
                                want,
                                "{a:?} {b:?}, {lo:?} {hi:?}, {gap} {inc}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn ring_boundary_and_crossing_parity_match_separate_passes() {
        fn reference(p: Point, ring: &[Point]) -> bool {
            let edges = || ring.iter().zip(ring.iter().cycle().skip(1));
            if edges().any(|(&a, &b)| orientation(a, b, p) == 0 && on(a, b, p)) {
                return true;
            }
            edges()
                .filter(|&(&a, &b)| {
                    if (a[1] > p[1]) == (b[1] > p[1]) {
                        return false;
                    }
                    let lhs = (p[0] - a[0]) * (b[1] - a[1]);
                    let rhs = (p[1] - a[1]) * (b[0] - a[0]);
                    if b[1] > a[1] {
                        lhs < rhs
                    } else {
                        lhs > rhs
                    }
                })
                .count()
                % 2
                == 1
        }
        for ring in [
            vec![[-5, -5], [5, -5], [2, 0], [5, 5], [-5, 5], [-5, -5]],
            vec![[5, 3], [5, -2], [0, -2], [0, -5], [-4, -1], [-4, -1]],
            vec![[2, 0], [2, 0], [2, 0]],
        ] {
            let twice: Vec<_> = ring.iter().map(|&p| p.map(|x| x * 2)).collect();
            for x in -11..=11 {
                for y in -11..=11 {
                    let p = [x, y];
                    assert_eq!(point_in_simple_polygon(p, &ring), reference(p, &ring));
                    assert_eq!(point_in_ring::<2>(p, &ring), reference(p, &twice));
                }
            }
        }
    }

    #[test]
    fn axial_distance_matches_enumerating_integer_witnesses() {
        // Axial segments with integer endpoints always admit nearest integer
        // witnesses, even when their projections overlap along one axis.
        let line = |a: Point, b: Point| {
            (a[0].min(b[0])..=a[0].max(b[0]))
                .flat_map(move |x| (a[1].min(b[1])..=a[1].max(b[1])).map(move |y| [x, y]))
        };
        let axes = |p: Point| [p, [-3, p[1]], [p[0], 4], [3, p[1]], [p[0], -2]];
        for a in [[-2, 3], [1, 1], [0, -3]] {
            for b in axes(a) {
                for c in [[0, 0], [2, 3], [-3, -2]] {
                    for d in axes(c) {
                        let dist = line(a, b)
                            .flat_map(|p| {
                                line(c, d).map(move |q| {
                                    let v = sub(p, q);
                                    4 * dot(v, v)
                                })
                            })
                            .min()
                            .unwrap();
                        for gap in -1..=15 {
                            for inclusive in [false, true] {
                                let expect = gap >= 0 && compare(dist, gap * gap, inclusive);
                                assert_eq!(segments_near(a, b, c, d, gap, inclusive), expect);
                                if c == d {
                                    assert_eq!(point_near_segment(c, a, b, gap, inclusive), expect);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn polygon_sweep_matches_all_pairs_and_full_row_scans() {
        let square = vec![[-7, -7], [7, -7], [7, 7], [-7, 7]];
        let holes = vec![
            vec![[-5, -5], [-2, -5], [-2, 4], [-5, 4]],
            vec![[1, 1], [3, 5], [5, 1]],
        ];
        let shapes = [
            (square.clone(), holes.clone()),
            (square, vec![]),
            (holes[0].clone(), vec![]),
            (vec![[0, 0], [3, 1], [2, 3], [2, 1], [0, 4]], vec![]),
            (
                vec![[1, -6], [2, -5], [0, -5], [-3, 2], [-3, -5], [0, -5]],
                vec![],
            ),
        ];
        for (a, ha) in &shapes {
            for (b, hb) in &shapes {
                for x in -14..=14 {
                    for y in -14..=14 {
                        let shift = |ring: &Vec<Point>| {
                            ring.iter()
                                .rev()
                                .map(|p| [p[0] + x, p[1] + y])
                                .collect::<Vec<_>>()
                        };
                        let other = shift(b);
                        let cutouts = hb.iter().map(shift).collect::<Vec<_>>();
                        assert_eq!(
                            filled_polygons_overlap(a, ha, &other, &cutouts),
                            exhaustive_overlap(a, ha, &other, &cutouts),
                            "{a:?} {ha:?} {other:?} {cutouts:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn box_distances_keep_half_widths_across_narrow_arithmetic_limits() {
        let lim = 1i64 << 30;
        for x in [0, 3, lim / 2, lim - 1, lim, lim + 1] {
            for y in [0, 4, lim - 1, lim, lim + 1] {
                for gap in [0, 1, 9, 10, 11, lim - 1, lim, lim + 1, 3 * lim] {
                    for inclusive in [true, false] {
                        let (a, b, g) = (i128::from(x), i128::from(y), i128::from(gap));
                        let reference = compare(4 * (a * a + b * b), g * g, inclusive);
                        assert_eq!(
                            boxes_near([0, 0], [-10, 0], [x, y], [x + 1, y + 7], g, inclusive),
                            reference
                        );
                        assert_eq!(
                            boxes_near([x, y], [x, y + 7], [-10, 0], [0, 0], g, inclusive),
                            reference
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn point_near_segment_zero_gap_respects_inclusive_boundary() {
        assert!(point_near_segment([5, 0], [0, 0], [10, 0], 0, true));
        assert!(!point_near_segment([5, 0], [0, 0], [10, 0], 0, false));
        assert!(point_near_segment([0, 0], [0, 0], [10, 0], 0, true));
        assert!(!point_near_segment([0, 0], [0, 0], [10, 0], 0, false));
        assert!(point_near_segment([10, 0], [0, 0], [10, 0], 0, true));
        assert!(!point_near_segment([10, 0], [0, 0], [10, 0], 0, false));
        assert!(!point_near_segment([5, 1], [0, 0], [10, 0], 0, true));
        assert!(!point_near_segment([5, 0], [0, 0], [10, 0], -1, true));
        assert!(track_near_core(
            [0, 4],
            [10, 4],
            2,
            1,
            [2, 0],
            [8, 2],
            0,
            true
        ));
        assert!(!track_near_core(
            [0, 4],
            [10, 4],
            2,
            1,
            [2, 0],
            [8, 2],
            0,
            false
        ));
    }
}
