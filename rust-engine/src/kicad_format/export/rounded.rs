//! KiCad outlines for a single circle or an orthogonal loop with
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
fn arc_points(r: i64, max_error: Option<i64>, half_angle: f64) -> Result<Vec<Point>, FormatError> {
    let error = max_error
        .filter(|&e| (1_000..=50_000).contains(&e) && 20 * e <= r)
        .ok_or_else(fallback)?;
    let r = r as f64;
    let n = round(half_angle / (1.0 - error as f64 / r).acos())?;
    let step = half_angle / n as f64;
    let radius = (r + round(r / step.cos())? as f64) / 2.0;
    (0..n)
        .map(|k| {
            let (sin, cos) = ((2 * k + 1) as f64 * step).sin_cos();
            Ok([round(radius * cos)?, round(radius * sin)?])
        })
        .collect()
}

pub(super) struct Circle {
    center: Point,
    r: i64,
}

pub(super) fn circle(root: &SexprNode<'_>, node: &SexprNode<'_>) -> Result<Circle, FormatError> {
    let (center, end) = primitive_points(root, node, "center", fallback)?;
    if center
        .into_iter()
        .chain(end)
        .any(|v| v.unsigned_abs() > 500_000_000)
        || (center[0] != end[0] && center[1] != end[1])
    {
        return Err(fallback());
    }
    let r = (center[0] - end[0]).abs() + (center[1] - end[1]).abs();
    if !(1..=100_000_000).contains(&r) {
        return Err(fallback());
    }
    Ok(Circle { center, r })
}

impl Circle {
    pub(super) fn outline(
        self,
        max_error: Option<i64>,
    ) -> Result<(Bounds, Option<BoardOutline>), FormatError> {
        let mut outer = arc_points(self.r, max_error, PI)?;
        let n = outer.len();
        // KiCad starts the full turn on the positive x-axis, regardless
        // of which point on the circle supplied the radius.
        outer.insert(0, [self.r, 0]);
        let mut min = [i64::MAX; 2];
        let mut max = [i64::MIN; 2];
        for p in &mut outer {
            for j in 0..2 {
                p[j] += self.center[j];
                min[j] = min[j].min(p[j]);
                max[j] = max[j].max(p[j]);
            }
        }
        // The simplified ring starts immediately after the rightmost
        // vertex at minimum y. Keep the exact order in the request.
        outer.rotate_left(3 * n / 4 + 2);
        Ok((
            Bounds { min, max },
            Some(BoardOutline {
                polygons: vec![OutlinePolygon {
                    outer,
                    holes: vec![],
                }],
            }),
        ))
    }
}

const MAX_EDGES: usize = 512;
pub(super) struct Rounded {
    bounds: Bounds,
    sections: Vec<(Point, Option<Quarter>)>,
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
    Ok(Rounded {
        bounds: Bounds { min, max },
        sections,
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
                for [x, y] in arc_points(q.radius, max_error, FRAC_PI_4)? {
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
                polygons: vec![OutlinePolygon {
                    outer,
                    holes: vec![],
                }],
            }),
        ))
    }
}
