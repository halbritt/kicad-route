//! KiCad outlines for a single circle or four axis-aligned sides joined
//! by tangent quarter circles. Unknown geometry and ambiguous rounding go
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

pub(super) struct Rounded {
    bounds: Bounds,
    r: i64,
}

// Radial directions at the start of each quarter in clockwise screen order.
const DIRECTIONS: [Point; 4] = [[0, -1], [1, 0], [0, 1], [-1, 0]];

fn offset(c: Point, i: usize, x: i64, y: i64) -> Point {
    let a = DIRECTIONS[i];
    let b = DIRECTIONS[(i + 1) % 4];
    [c[0] + a[0] * x + b[0] * y, c[1] + a[1] * x + b[1] * y]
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
            if arcs.len() == 4 || arcs.insert((a, b), pair("mid")?).is_some() {
                return Err(fallback());
            }
        } else if seen.contains("mid") || lines.len() == 4 || !lines.insert((a, b)) {
            return Err(fallback());
        }
    }
    if arcs.len() != 4 || lines.len() != 4 {
        return Err(fallback());
    }
    let &(a, b) = arcs.keys().next().unwrap();
    let r = b[0] - a[0];
    // Stay on KiCad's snapped-centre grid and away from the drawing origin
    // and the endpoint merge tolerance.
    if !(100_000..=20_000_000).contains(&r)
        || (0..2).any(|i| min[i] < r || max[i] - min[i] < 2 * r + 1_000_000)
    {
        return Err(fallback());
    }
    let shape = Rounded {
        bounds: Bounds { min, max },
        r,
    };
    let corners = shape.centers();
    let diagonal = r as f64 * FRAC_1_SQRT_2;
    let d = diagonal.round() as i64;
    // Some generators truncate absolute coordinates instead of rounding
    // them. Require a single convention on all four corners and keep every
    // component within 0.7 nm of ideal. The radial error is then at most
    // sqrt(2) * 0.7 nm, strictly inside KiCad's 1 nm centre snap tolerance.
    let mut rounded = true;
    let mut truncated = (0.3..=0.7).contains(&diagonal.fract());
    for (i, &c) in corners.iter().enumerate() {
        let start = offset(c, i, r, 0);
        let end = offset(c, i, 0, r);
        let next = (i + 1) % 4;
        let mid = arcs.remove(&ordered(start, end)).ok_or_else(fallback)?;
        rounded &= mid == offset(c, i, d, d);
        if truncated {
            let floor = diagonal.floor() as i64;
            let delta = offset([0, 0], i, floor, floor);
            // floor(-x) = -floor(x) - 1 for the nonintegral diagonal.
            truncated = (0..2).all(|j| mid[j] == c[j] + delta[j] - i64::from(delta[j] < 0));
        }
        if !(rounded || truncated)
            || !lines.remove(&ordered(end, offset(corners[next], next, r, 0)))
        {
            return Err(fallback());
        }
    }
    Ok(shape)
}

impl Rounded {
    fn centers(&self) -> [Point; 4] {
        let [x0, y0] = self.bounds.min.map(|a| a + self.r);
        let [x1, y1] = self.bounds.max.map(|a| a - self.r);
        [[x1, y0], [x1, y1], [x0, y1], [x0, y0]]
    }

    pub(super) fn outline(
        self,
        max_error: Option<i64>,
    ) -> Result<(Bounds, Option<BoardOutline>), FormatError> {
        let mut quarter = arc_points(self.r, max_error, FRAC_PI_4)?;
        quarter.insert(0, [self.r, 0]);
        quarter.push([0, self.r]);
        let mut outer = Vec::with_capacity(quarter.len() * 4);
        for (i, center) in self.centers().into_iter().enumerate() {
            outer.extend(quarter.iter().map(|&[x, y]| offset(center, i, x, y)));
        }
        outer.rotate_left(1);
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
