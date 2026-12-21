//! KiCad outlines for circles, rectangles and orthogonal loops with
//! tangent quarter circles. Unknown geometry and ambiguous rounding go
//! back to pcbnew.
use super::*;
use std::f64::consts::{FRAC_1_SQRT_2, FRAC_PI_4, PI};

fn fallback() -> FormatError {
    FormatError::fallback(
        FallbackReason::ComplexEdgeCutsOutline,
        "complex or ambiguous curved Edge.Cuts outline requires pcbnew",
    )
}

fn round(v: f64) -> Result<i64, FormatError> {
    if (v.fract().abs() - 0.5).abs() < 1e-6 {
        Err(fallback())
    } else {
        Ok(v.round() as i64)
    }
}

// Mid-angles on the mean of the inscribed and circumscribed radii,
// with the outer radius rounded to nanometers first.
fn arc_points(
    r: i64,
    max_error: Option<i64>,
    half_angle: f64,
    center: Point,
) -> Result<Vec<Point>, FormatError> {
    let error = max_error
        .filter(|&e| (1_000..=50_000).contains(&e) && 20 * e <= r)
        .ok_or_else(fallback)?;
    let r = r as f64;
    let n = round(half_angle / (1.0 - error as f64 / r).acos())?;
    let step = half_angle / n as f64;
    let radius = (r + round(r / step.cos())? as f64) / 2.0;
    (0..n)
        .map(|k| {
            let i = 2 * k + 1;
            if half_angle == PI {
                // KiCad uses exact sine/cosine on the axes and rounds
                // the absolute coordinate, including half-nanometer ties.
                let [x, y] = center;
                if 2 * i == n {
                    return Ok([x, (y as f64 + radius).round() as i64]);
                }
                if i == n {
                    return Ok([(x as f64 - radius).round() as i64, y]);
                }
                if 2 * i == 3 * n {
                    return Ok([x, (y as f64 - radius).round() as i64]);
                }
            }
            let (sin, cos) = (i as f64 * step).sin_cos();
            Ok([
                center[0] + round(radius * cos)?,
                center[1] + round(radius * sin)?,
            ])
        })
        .collect()
}

pub(super) struct Circle {
    center: Point,
    end: Point,
    r: i64,
}

fn circle(node: &SexprNode<'_>) -> Result<Circle, FormatError> {
    let (center, end) = primitive_points(node, "center", fallback)?;
    if center
        .into_iter()
        .chain(end)
        .any(|v| v.unsigned_abs() > 500_000_000)
    {
        return Err(fallback());
    }
    // KiCad rounds the distance to a whole nanometer before subdivision.
    let dx = (end[0] - center[0]) as f64;
    let dy = (end[1] - center[1]) as f64;
    let r = round(dx.hypot(dy))?;
    if !(1..=100_000_000).contains(&r) {
        return Err(fallback());
    }
    Ok(Circle { center, end, r })
}

impl Circle {
    fn ring(&self, max_error: Option<i64>) -> Result<(Bounds, Vec<Point>), FormatError> {
        let mut ring = arc_points(self.r, max_error, PI, self.center)?;
        // KiCad starts the full turn on the positive x-axis, regardless
        // of which point on the circle supplied the radius.
        ring.insert(0, [self.center[0] + self.r, self.center[1]]);
        let mut min = [i64::MAX; 2];
        let mut max = [i64::MIN; 2];
        for p in &ring {
            for j in 0..2 {
                min[j] = min[j].min(p[j]);
                max[j] = max[j].max(p[j]);
            }
        }
        Ok((Bounds { min, max }, ring))
    }
}

pub(super) enum Primitives {
    Disk(Circle),
    Rectangle(Bounds, Vec<Bounds>, Vec<Circle>),
}

pub(super) fn primitives(root: &SexprNode<'_>) -> Result<Primitives, FormatError> {
    let rectangle_error = || {
        FormatError::fallback(
            FallbackReason::EdgeCutsGraphicPrimitive,
            "complex or mixed Edge.Cuts rectangle requires Python/pcbnew export",
        )
    };
    let mut rectangles = Vec::new();
    let mut lines = Vec::new();
    let mut circles = Vec::new();
    for node in root
        .children()
        .iter()
        .filter(|n| node_layer_name(n) == Some("Edge.Cuts"))
    {
        match node.head() {
            Some("gr_rect") => {
                if rectangles.len() > MAX_EDGES {
                    return Err(rectangle_error());
                }
                let (min, max) = primitive_points(node, "start", rectangle_error)?;
                if min[0] >= max[0] || min[1] >= max[1] {
                    return Err(rectangle_error());
                }
                rectangles.push(Bounds { min, max });
            }
            Some("gr_line") if lines.len() < 4 => {
                lines.push(primitive_points(node, "start", fallback)?);
            }
            Some("gr_circle") if circles.len() < MAX_EDGES => circles.push(circle(node)?),
            _ if !rectangles.is_empty() => return Err(rectangle_error()),
            _ => return Err(fallback()),
        }
    }
    if !lines.is_empty() {
        let bounds = try_rectangular_edge_cuts(&lines).ok_or_else(|| {
            if rectangles.is_empty() {
                fallback()
            } else {
                rectangle_error()
            }
        })?;
        // KiCad can join the last line to an unused closed shape before it
        // closes the loop. Its endpoint search includes both the start and
        // end of rectangles and circles (DEFAULT_CHAINING_EPSILON_MM = 0.01).
        const CHAIN_NM: i64 = 10_000;
        let near_corner = |p: Point| {
            (0..2).all(|i| {
                (p[i] - bounds.min[i])
                    .abs()
                    .min((p[i] - bounds.max[i]).abs())
                    <= CHAIN_NM
            })
        };
        if (0..2).any(|i| bounds.max[i] - bounds.min[i] <= CHAIN_NM)
            || rectangles
                .iter()
                .any(|r| near_corner(r.min) || near_corner(r.max))
            || circles
                .iter()
                .any(|c| near_corner(c.center) || near_corner(c.end))
        {
            return Err(fallback());
        }
        rectangles.push(bounds);
    }
    // File order does not identify the perimeter. A rectangle containing
    // all other rectangles must be the only one with maximum width.
    if let Some((i, _)) = rectangles
        .iter()
        .enumerate()
        .max_by_key(|(_, b)| b.max[0] - b.min[0])
    {
        let outer = rectangles.swap_remove(i);
        if rectangles.len() + circles.len() > MAX_EDGES
            || rectangles.iter().any(|b| {
                (0..2).any(|j| {
                    b.max[j] - b.min[j] <= OUTLINE_GAP_NM
                        || b.min[j] - OUTLINE_GAP_NM <= outer.min[j]
                        || b.max[j] + OUTLINE_GAP_NM >= outer.max[j]
                })
            })
        {
            return Err(rectangle_error());
        }
        Ok(Primitives::Rectangle(outer, rectangles, circles))
    } else if circles.len() == 1 {
        Ok(Primitives::Disk(circles.remove(0)))
    } else {
        Err(fallback())
    }
}

fn rectangle_ring(bounds: Bounds) -> Vec<Point> {
    let (min, max) = (bounds.min, bounds.max);
    vec![max, [min[0], max[1]], min, [max[0], min[1]]]
}

impl Primitives {
    pub(super) fn outline(
        self,
        max_error: Option<i64>,
    ) -> Result<(Bounds, Option<BoardOutline>), FormatError> {
        let curve = |c: &Circle| OutlineCurve::Circle {
            center: c.center,
            radius_nm: c.r,
        };
        let mut curves: Vec<_> = match &self {
            Self::Disk(c) => vec![curve(c)],
            Self::Rectangle(_, _, circles) => circles.iter().map(curve).collect(),
        };
        curves.sort_unstable();
        let (bounds, outer, holes) = match self {
            Self::Disk(c) => {
                let (bounds, mut ring) = c.ring(max_error)?;
                // The full disk starts just after the rightmost vertex
                // at minimum y. The extra vertex is on the positive x-axis.
                let n = ring.len() - 1;
                ring.rotate_left(3 * n / 4 + 2);
                (bounds, ring, Vec::new())
            }
            Self::Rectangle(bounds, rectangles, circles) => {
                // KiCad retains the explicit rectangle, even without cutouts.
                (
                    bounds,
                    rectangle_ring(bounds),
                    cutouts(bounds, rectangles, circles, max_error)?,
                )
            }
        };
        Ok((
            bounds,
            Some(BoardOutline {
                curves,
                polygons: vec![OutlinePolygon { outer, holes }],
            }),
        ))
    }
}

fn cutouts(
    rect: Bounds,
    rectangles: Vec<Bounds>,
    circles: Vec<Circle>,
    max_error: Option<i64>,
) -> Result<Vec<Vec<Point>>, FormatError> {
    let count = circles.len() + rectangles.len();
    let mut boxes = Vec::<Bounds>::with_capacity(count);
    let mut holes = Vec::with_capacity(count);
    let mut add = |b: Bounds, scan: (i64, i64), mut ring: Vec<Point>| {
        if boxes.iter().any(|a| {
            (0..2).all(|i| {
                a.min[i] <= b.max[i] + OUTLINE_GAP_NM && b.min[i] <= a.max[i] + OUTLINE_GAP_NM
            })
        }) {
            return Err(fallback());
        }
        boxes.push(b);
        // A hole winds clockwise and closes at the leftmost vertex
        // on the final scan line, including horizontal spans.
        ring.reverse();
        let last = (0..ring.len())
            .min_by_key(|&i| (ring[i][1], ring[i][0]))
            .unwrap();
        ring.rotate_left(last + 1);
        holes.push((scan, ring));
        Ok(())
    };
    for b in rectangles {
        add(b, (-b.max[1], b.min[0]), rectangle_ring(b))?;
    }
    for c in circles {
        let (mut b, ring) = c.ring(max_error)?;
        let scan = (-b.max[1], c.center[0]);
        // Keep both the exact circle and its rounded approximation
        // away from other edges that KiCad might split or merge.
        for i in 0..2 {
            b.min[i] = b.min[i].min(c.center[i] - c.r);
            b.max[i] = b.max[i].max(c.center[i] + c.r);
            if b.min[i] - OUTLINE_GAP_NM <= rect.min[i] || b.max[i] + OUTLINE_GAP_NM >= rect.max[i]
            {
                return Err(fallback());
            }
        }
        add(b, scan, ring)?;
    }
    // Clipper starts contours at maximum y, breaking ties by ascending x.
    // Tied boxes overlap in y, so any x inside each gives the same order.
    holes.sort_unstable_by_key(|(scan, _)| *scan);
    Ok(holes.into_iter().map(|(_, ring)| ring).collect())
}

const MAX_EDGES: usize = 512;
pub(super) struct Rounded {
    bounds: Bounds,
    sections: Vec<(Point, Option<Quarter>)>,
    curves: Vec<OutlineCurve>,
}

struct Quarter {
    center: Point,
    radius: i64,
    from: Point,
    to: Point,
}

fn ordered(a: Point, b: Point) -> (Point, Point) {
    (a.min(b), a.max(b))
}

pub(super) fn parse(root: &SexprNode<'_>) -> Result<Rounded, FormatError> {
    let mut lines = BTreeSet::new();
    let mut arcs = BTreeMap::new();
    let mut min = [i64::MAX; 2];
    let mut max = [i64::MIN; 2];
    for n in root
        .children()
        .iter()
        .filter(|n| node_layer_name(n) == Some("Edge.Cuts"))
    {
        let is_arc = match n.head() {
            Some("gr_arc") => true,
            Some("gr_line") => false,
            _ => return Err(fallback()),
        };
        let mut seen = BTreeSet::new();
        for field in n.children() {
            let name = field.head().ok_or_else(fallback)?;
            if !seen.insert(name)
                || !matches!(
                    name,
                    "start"
                        | "end"
                        | "mid"
                        | "stroke"
                        | "width"
                        | "layer"
                        | "tstamp"
                        | "uuid"
                        | "locked"
                )
            {
                return Err(fallback());
            }
        }
        let pair = |tag| {
            let p = n
                .find_child(tag)
                .filter(|v| v.children().len() == 2)
                .ok_or_else(fallback)?;
            parse_xy_pair(p).map_err(|_| fallback())
        };
        let (a, b) = ordered(pair("start")?, pair("end")?);
        for p in [a, b] {
            for j in 0..2 {
                if p[j] % 100 != 0 || !(0..=500_000_000).contains(&p[j]) {
                    return Err(fallback());
                }
                min[j] = min[j].min(p[j]);
                max[j] = max[j].max(p[j]);
            }
        }
        if is_arc {
            if arcs.len() == MAX_EDGES || arcs.insert((a, b), pair("mid")?).is_some() {
                return Err(fallback());
            }
        } else if seen.contains("mid") || lines.len() == MAX_EDGES || !lines.insert((a, b)) {
            return Err(fallback());
        }
    }
    if arcs.is_empty() || arcs.len() + lines.len() > MAX_EDGES {
        return Err(fallback());
    }

    // KiCad records individual drawings in arbitrary order and direction.
    // Follow exactly one loop clockwise from its upper-left tangent.
    let mut neighbors: BTreeMap<Point, Vec<Point>> = BTreeMap::new();
    for &(a, b) in lines.iter().chain(arcs.keys()) {
        if a == b {
            return Err(fallback());
        }
        neighbors.entry(a).or_default().push(b);
        neighbors.entry(b).or_default().push(a);
    }
    if neighbors.values().any(|v| v.len() != 2 || v[0] == v[1]) {
        return Err(fallback());
    }
    let start = *neighbors
        .keys()
        .min_by_key(|p| (p[1], p[0]))
        .ok_or_else(fallback)?;
    let mut a = start;
    let mut b = *neighbors[&start]
        .iter()
        .find(|p| p[1] == a[1] && p[0] > a[0])
        .ok_or_else(fallback)?;
    let mut sections = Vec::with_capacity(neighbors.len());
    let mut rounded = true;
    let mut truncated = true;
    for _ in 0..neighbors.len() {
        let other = |p, from| {
            let pair = &neighbors[&p];
            if pair[0] == from {
                pair[1]
            } else {
                pair[0]
            }
        };
        let next = other(b, a);
        let turn = if let Some(&mid) = arcs.get(&ordered(a, b)) {
            // The preceding and following lines fix the two radial unit
            // vectors, including for an inside (concave) quarter circle.
            let enter = direction(other(a, b), a)?;
            let exit = direction(b, next)?;
            let radius = (a[0] - b[0]).abs();
            if !(100_000..=20_000_000).contains(&radius)
                || min.iter().any(|v| *v < radius)
                || enter[0] * exit[0] + enter[1] * exit[1] != 0
            {
                return Err(fallback());
            }
            let center: Point = std::array::from_fn(|i| a[i] + exit[i] * radius);
            if (0..2).any(|i| b[i] != center[i] + enter[i] * radius) {
                return Err(fallback());
            }
            // A board must consistently round or truncate the absolute
            // midpoint. A 0.7 nm maximum error per axis keeps the radial
            // error inside KiCad's 1 nm centre snap tolerance.
            let d = radius as f64 * FRAC_1_SQRT_2;
            truncated &= (0.3..=0.7).contains(&d.fract());
            for i in 0..2 {
                let part = (enter[i] - exit[i]) as f64 * d;
                rounded &= mid[i] == center[i] + part.round() as i64;
                truncated &= mid[i] == center[i] + part.floor() as i64;
            }
            if !(rounded || truncated) {
                return Err(fallback());
            }
            Some(Quarter {
                center,
                radius,
                from: exit.map(|v| -v),
                to: enter,
            })
        } else {
            let dir = direction(a, b)?;
            // Collinear edges can be simplified away by KiCad.
            if lines.contains(&ordered(b, next)) && direction(b, next)?[0].abs() == dir[0].abs() {
                return Err(fallback());
            }
            None
        };
        sections.push((a, turn));
        a = b;
        b = next;
        if a == start {
            break;
        }
    }
    if sections.len() != neighbors.len() {
        return Err(fallback());
    }
    let mut curves: Vec<_> = arcs
        .into_iter()
        .map(|((start, end), mid)| OutlineCurve::Arc { start, mid, end })
        .collect();
    curves.sort_unstable();
    Ok(Rounded {
        bounds: Bounds { min, max },
        sections,
        curves,
    })
}

fn direction(a: Point, b: Point) -> Result<Point, FormatError> {
    let d = [b[0] - a[0], b[1] - a[1]];
    if (d[0] != 0 && d[1] != 0) || d[0].abs().max(d[1].abs()) < 100_000 {
        return Err(fallback());
    }
    Ok(d.map(i64::signum))
}

impl Rounded {
    pub(super) fn outline(
        self,
        max_error: Option<i64>,
    ) -> Result<(Bounds, Option<BoardOutline>), FormatError> {
        let mut outer = Vec::with_capacity(self.sections.len());
        for (point, turn) in self.sections {
            outer.push(point);
            if let Some(q) = turn {
                for [x, y] in arc_points(q.radius, max_error, FRAC_PI_4, [0, 0])? {
                    outer.push(std::array::from_fn(|i| {
                        q.center[i] + q.from[i] * x + q.to[i] * y
                    }));
                }
            }
            if outer.len() > 4096 {
                return Err(fallback());
            }
        }
        if !geometry::is_valid_simple_ring(&outer) {
            return Err(fallback());
        }
        // The top horizontal line is first. KiCad starts the simplified
        // contour immediately after its right endpoint.
        outer.rotate_left(2);
        Ok((
            self.bounds,
            Some(BoardOutline {
                curves: self.curves,
                polygons: vec![OutlinePolygon {
                    outer,
                    holes: vec![],
                }],
            }),
        ))
    }
}
