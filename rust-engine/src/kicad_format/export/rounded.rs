//! KiCad outlines for circles, rectangles and orthogonal loops with
//! tangent quarter circles and semicircular slots. Leave unknown geometry
//! and ambiguous rounding to pcbnew.
use super::*;
use std::f64::consts::{FRAC_1_SQRT_2, FRAC_PI_2, FRAC_PI_4, PI};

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
    from: Point,
    to: Point,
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
            // KiCad uses exact sine/cosine on the axes and rounds
            // the absolute coordinate, including half-nanometer ties.
            let axis = if half_angle == FRAC_PI_2 && i == n || half_angle == PI && 2 * i == n {
                Some(to)
            } else if half_angle == PI && i == n {
                Some(from.map(|v| -v))
            } else if half_angle == PI && 2 * i == 3 * n {
                Some(to.map(|v| -v))
            } else {
                None
            };
            if let Some(dir) = axis {
                return Ok(std::array::from_fn(|j| {
                    (center[j] as f64 + dir[j] as f64 * radius).round() as i64
                }));
            }
            let (sin, cos) = (i as f64 * step).sin_cos();
            let x = round(radius * cos)?;
            let y = round(radius * sin)?;
            Ok(std::array::from_fn(|j| center[j] + from[j] * x + to[j] * y))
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
    fn curve(&self) -> OutlineCurve {
        OutlineCurve::Circle {
            center: self.center,
            radius_nm: self.r,
        }
    }

    fn ring(&self, max_error: Option<i64>) -> Result<(Bounds, Vec<Point>), FormatError> {
        let mut ring = arc_points(self.r, max_error, PI, self.center, [1, 0], [0, 1])?;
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
    Separate(Vec<Bounds>),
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
    // Disjoint, closed rectangles are separate islands of material.
    // Keep nesting, mixed drawings and near contacts on their own paths.
    if lines.is_empty()
        && circles.is_empty()
        && (2..=MAX_EDGES).contains(&rectangles.len())
        && rectangles.iter().enumerate().all(|(i, a)| {
            (0..2).all(|k| a.max[k] - a.min[k] > OUTLINE_GAP_NM)
                && rectangles[..i].iter().all(|b| apart(a, b, OUTLINE_GAP_NM))
        })
    {
        return Ok(Primitives::Separate(rectangles));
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

fn apart(a: &Bounds, b: &Bounds, gap: i64) -> bool {
    (0..2).any(|k| a.min[k] > b.max[k] + gap || b.min[k] > a.max[k] + gap)
}

fn window_error() -> FormatError {
    FormatError::fallback(
        FallbackReason::FootprintEdgeCuts,
        "ambiguous footprint opening on Edge.Cuts requires pcbnew",
    )
}

pub(super) fn add_window(
    footprint: &SexprNode<'_>,
    shape: &SexprNode<'_>,
    windows: &mut Vec<Bounds>,
) -> Result<(), FormatError> {
    if windows.len() >= MAX_EDGES
        || footprint.find_children("layer").count() != 1
        || !matches!(node_layer_name(footprint), Some("F.Cu" | "B.Cu"))
    {
        return Err(window_error());
    }
    let (origin, angle) = orthogonal_placement(footprint).ok_or_else(window_error)?;
    let (a, b) = primitive_points(shape, "start", window_error)?;
    // The saved local coordinates already reflect the footprint side.
    // A quarter turn can reverse either pair of opposite corners.
    let a = transform_pt(a, origin, angle);
    let b = transform_pt(b, origin, angle);
    let bounds = Bounds {
        min: [a[0].min(b[0]), a[1].min(b[1])],
        max: [a[0].max(b[0]), a[1].max(b[1])],
    };
    if (0..2).any(|k| bounds.max[k] - bounds.min[k] <= CHAIN_NM)
        || windows.iter().any(|prev| !apart(prev, &bounds, CHAIN_NM))
    {
        return Err(window_error());
    }
    windows.push(bounds);
    Ok(())
}

// The preliminary check does not know the project's arc tolerance yet.
// Keep the validated perimeter until we can generate its actual chords.
pub(super) enum WindowFrame {
    Straight(Primitives),
    Curved(Rounded, Vec<Bounds>),
}

impl WindowFrame {
    pub(super) fn outline(
        self,
        max_error: Option<i64>,
    ) -> Result<(Bounds, Option<BoardOutline>), FormatError> {
        match self {
            Self::Straight(rect) => rect.outline(max_error),
            Self::Curved(rounded, windows) => rounded.with_cutouts(max_error, windows),
        }
    }
}

// Closed footprint rectangles are holes only when there is one independently
// recognized perimeter. Keep the entire window beyond every corner radius,
// with room for KiCad's endpoint chaining tolerance.
pub(super) fn window_frame(
    root: &SexprNode<'_>,
    windows: Vec<Bounds>,
) -> Result<WindowFrame, FormatError> {
    let version = root.find_child("version").map(|v| v.children());
    if root.find_children("version").count() != 1
        || !matches!(version, Some([v]) if v.is_atom("20241229") || v.is_atom("20260206"))
    {
        return Err(window_error());
    }
    let inside = |bounds: Bounds, inset: i64| {
        let gap = CHAIN_NM + inset;
        windows.iter().all(|hole| {
            (0..2).all(|k| hole.min[k] > bounds.min[k] + gap && hole.max[k] < bounds.max[k] - gap)
        })
    };
    if has_edge_arcs(root) {
        let rounded = parse(root).map_err(|_| window_error())?;
        let Perimeter::Aligned(outside, holes) = &rounded.geometry else {
            return Err(window_error());
        };
        let inset = outside.corner_inset().map_err(|_| window_error())?;
        if !holes.is_empty() || !rounded.circles.is_empty() || !inside(outside.bounds, inset) {
            return Err(window_error());
        }
        Ok(WindowFrame::Curved(rounded, windows))
    } else {
        let Primitives::Rectangle(bounds, holes, circles) =
            primitives(root).map_err(|_| window_error())?
        else {
            return Err(window_error());
        };
        if !holes.is_empty() || !circles.is_empty() || !inside(bounds, 0) {
            return Err(window_error());
        }
        Ok(WindowFrame::Straight(Primitives::Rectangle(
            bounds, windows, circles,
        )))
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
        let single = |outer, holes| vec![OutlinePolygon { outer, holes }];
        let (bounds, polygons, mut curves) = match self {
            Self::Separate(mut parts) => {
                // Clipper scans the largest y first, left to right on ties.
                parts.sort_unstable_by_key(|b| (-b.max[1], b.min[0]));
                let mut bounds = parts[0];
                let mut polygons = Vec::with_capacity(parts.len());
                for part in parts {
                    for i in 0..2 {
                        bounds.min[i] = bounds.min[i].min(part.min[i]);
                        bounds.max[i] = bounds.max[i].max(part.max[i]);
                    }
                    polygons.push(OutlinePolygon {
                        outer: rectangle_ring(part),
                        holes: Vec::new(),
                    });
                }
                (bounds, polygons, Vec::new())
            }
            Self::Disk(c) => {
                let (bounds, mut ring) = c.ring(max_error)?;
                // The full disk starts just after the rightmost vertex
                // at minimum y. The extra vertex is on the positive x-axis.
                let n = ring.len() - 1;
                ring.rotate_left(3 * n / 4 + 2);
                (bounds, single(ring, Vec::new()), vec![c.curve()])
            }
            Self::Rectangle(bounds, rectangles, circles) => {
                let curves = circles.iter().map(Circle::curve).collect();
                let holes = cutouts(bounds, rectangles, circles, max_error)?;
                (bounds, single(rectangle_ring(bounds), holes), curves)
            }
        };
        curves.sort_unstable();
        Ok((bounds, Some(BoardOutline { curves, polygons })))
    }
}

fn hole_ring(mut ring: Vec<Point>) -> Vec<Point> {
    // A hole winds clockwise and closes at the leftmost vertex
    // on the final scan line, including horizontal spans.
    ring.reverse();
    let last = (0..ring.len())
        .min_by_key(|&i| (ring[i][1], ring[i][0]))
        .unwrap();
    ring.rotate_left(last + 1);
    ring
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
    let mut add = |b: Bounds, scan: (i64, i64), ring: Vec<Point>| {
        if boxes.iter().any(|a| !apart(a, &b, OUTLINE_GAP_NM)) {
            return Err(fallback());
        }
        boxes.push(b);
        holes.push((scan, hole_ring(ring)));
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
const CHAIN_NM: i64 = 10_000;
mod joined;

pub(super) struct Rounded {
    geometry: Perimeter,
    circles: Vec<Circle>,
    curves: Vec<OutlineCurve>,
}

enum Perimeter {
    Aligned(Contour, Vec<Contour>),
    Joined(Box<joined::Joined>),
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Piece {
    start: Point,
    end: Point,
    mid: Option<Point>,
}

struct Contour {
    bounds: Bounds,
    sections: Vec<(Point, Option<Turn>)>,
}

struct Turn {
    center: Point,
    radius: i64,
    from: Point,
    to: Point,
    half_angle: f64,
}

fn ordered(a: Point, b: Point) -> (Point, Point) {
    (a.min(b), a.max(b))
}

// Connectivity ignores direction, but KiCad can replace the control point
// of a reversed drawing. Keep its source order until the turn is known.
type Edges<'a> = BTreeMap<(Point, Point), &'a Piece>;

fn read_edges(root: &SexprNode<'_>) -> Result<(Vec<Piece>, Vec<Circle>), FormatError> {
    let mut pieces = Vec::new();
    let mut circles = Vec::new();
    for n in root
        .children()
        .iter()
        .filter(|n| node_layer_name(n) == Some("Edge.Cuts"))
    {
        if circles.len() + pieces.len() >= MAX_EDGES {
            return Err(fallback());
        }
        let is_arc = match n.head() {
            Some("gr_circle") => {
                circles.push(circle(n)?);
                continue;
            }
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

        let point = |tag| primitive_point(n.find_child(tag).ok_or_else(fallback)?, fallback);
        let start = point("start")?;
        let end = point("end")?;
        if start == end
            || start
                .into_iter()
                .chain(end)
                .any(|v| !(-500_000_000..=500_000_000).contains(&v))
        {
            return Err(fallback());
        }
        let mid = if is_arc {
            Some(point("mid")?)
        } else if seen.contains("mid") {
            return Err(fallback());
        } else {
            None
        };
        pieces.push(Piece { start, end, mid });
    }
    if pieces.iter().all(|p| p.mid.is_none()) {
        return Err(fallback());
    }
    Ok((pieces, circles))
}

struct Midpoints {
    rounded: bool,
    truncated: bool,
}

impl Midpoints {
    fn turn(
        &mut self,
        a: Point,
        b: Point,
        mid: Point,
        enter: Point,
        exit: Point,
    ) -> Result<Turn, FormatError> {
        if enter == exit.map(|v| -v) {
            // A semicircle must turn into a slot. Its extreme point
            // must be the exact midpoint on the incoming tangent.
            let center: Point = std::array::from_fn(|i| (a[i] + b[i]) / 2);
            let from = [-enter[1], enter[0]];
            let radius = (a[0] - center[0]) * from[0] + (a[1] - center[1]) * from[1];
            if !(100_000..=20_000_000).contains(&radius)
                || (0..2).any(|i| {
                    a[i] != center[i] + from[i] * radius || mid[i] != center[i] + enter[i] * radius
                })
            {
                return Err(fallback());
            }
            Ok(Turn {
                center,
                radius,
                from,
                to: enter,
                half_angle: FRAC_PI_2,
            })
        } else {
            let radius = (a[0] - b[0]).abs();
            if !(100_000..=20_000_000).contains(&radius)
                || enter[0] * exit[0] + enter[1] * exit[1] != 0
            {
                return Err(fallback());
            }
            let center: Point = std::array::from_fn(|i| a[i] + exit[i] * radius);
            if (0..2).any(|i| b[i] != center[i] + enter[i] * radius) {
                return Err(fallback());
            }
            // Use the same midpoint convention for every quarter arc.
            // A 0.7 nm maximum error per axis keeps the radial error
            // inside KiCad's 1 nm centre snap tolerance.
            let d = radius as f64 * FRAC_1_SQRT_2;
            self.truncated &= (0.3..=0.7).contains(&d.fract());
            for i in 0..2 {
                let part = (enter[i] - exit[i]) as f64 * d;
                self.rounded &= mid[i] == center[i] + part.round() as i64;
                self.truncated &= mid[i] == center[i] + part.floor() as i64;
            }
            if !(self.rounded || self.truncated) {
                return Err(fallback());
            }
            Ok(Turn {
                center,
                radius,
                from: exit.map(|v| -v),
                to: enter,
                half_angle: FRAC_PI_4,
            })
        }
    }
}

impl Turn {
    fn loaded_midpoint(&self, start: Point, mid: Point, end: Point) -> Point {
        use crate::geometry::{cross, sub};
        // EDA_SHAPE::GetArcMid preserves the drawing's cached midpoint
        // unless KiCad swapped the endpoints. For a backwards quarter
        // turn it rotates the radius by 45 degrees around the snapped
        // center. A slot's exact midpoint is unchanged in either direction.
        if self.half_angle == FRAC_PI_4 && cross(sub(start, self.center), sub(end, self.center)) < 0
        {
            let d = (self.radius as f64 * FRAC_1_SQRT_2).round() as i64;
            std::array::from_fn(|i| self.center[i] + (self.from[i] + self.to[i]) * d)
        } else {
            mid
        }
    }
}

fn trace_contour(
    start: Point,
    remaining: &mut BTreeSet<Point>,
    neighbors: &BTreeMap<Point, Vec<Point>>,
    edges: &Edges<'_>,
    midpoints: &mut Midpoints,
    curves: &mut Vec<OutlineCurve>,
) -> Result<Contour, FormatError> {
    // Every vertex has exactly two incident edges.
    let other = |p, from| {
        let pair = &neighbors[&p];
        if pair[0] == from {
            pair[1]
        } else {
            pair[0]
        }
    };
    let mut min = start;
    let mut max = start;
    let mut a = start;
    let mut b = *neighbors[&start]
        .iter()
        .find(|p| p[1] == a[1] && p[0] > a[0])
        .ok_or_else(fallback)?;
    let mut sections = Vec::new();
    loop {
        if !remaining.remove(&a) {
            return Err(fallback());
        }
        for j in 0..2 {
            min[j] = min[j].min(a[j]);
            max[j] = max[j].max(a[j]);
        }
        let next = other(b, a);
        let edge = edges[&ordered(a, b)];
        let turn = if let Some(mid) = edge.mid {
            // Tangent unit vectors from the adjoining lines fix the
            // center and orientation, even for concave corners.
            if edges[&ordered(other(a, b), a)].mid.is_some()
                || edges[&ordered(b, next)].mid.is_some()
            {
                return Err(fallback());
            }
            let enter = direction(other(a, b), a)?;
            let exit = direction(b, next)?;
            let turn = midpoints.turn(a, b, mid, enter, exit)?;
            let (start, end) = ordered(a, b);
            let mid = turn.loaded_midpoint(edge.start, mid, edge.end);
            curves.push(OutlineCurve::Arc { start, mid, end });
            Some(turn)
        } else {
            let dir = direction(a, b)?;
            // Reject a reversal but retain intermediate points along a straight edge.
            if edges[&ordered(b, next)].mid.is_none() && direction(b, next)? == dir.map(|x| -x) {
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
    if sections.iter().any(|(_, q)| {
        q.as_ref()
            .is_some_and(|q| min.iter().any(|&v| v < q.radius))
    }) {
        return Err(fallback());
    }

    Ok(Contour {
        bounds: Bounds { min, max },
        sections,
    })
}

pub(super) fn parse(root: &SexprNode<'_>) -> Result<Rounded, FormatError> {
    let (pieces, circles) = read_edges(root)?;
    let mut edges = Edges::new();
    for p in &pieces {
        if edges.insert(ordered(p.start, p.end), p).is_some() {
            return Err(fallback());
        }
    }
    if pieces.iter().any(|p| {
        p.start
            .into_iter()
            .chain(p.end)
            .any(|v| v < 0 || v % 100 != 0)
    }) {
        if !circles.is_empty() {
            return Err(fallback());
        }
        let shape = joined::Joined::parse(&pieces)?;
        // Joined rejects backwards drawings, so these controls are cached.
        let mut curves: Vec<_> = edges
            .iter()
            .filter_map(|(&(start, end), p)| p.mid.map(|mid| OutlineCurve::Arc { start, mid, end }))
            .collect();
        curves.sort_unstable();
        return Ok(Rounded {
            geometry: Perimeter::Joined(Box::new(shape)),
            circles,
            curves,
        });
    }
    let mut neighbors: BTreeMap<Point, Vec<Point>> = BTreeMap::new();
    for &(a, b) in edges.keys() {
        neighbors.entry(a).or_default().push(b);
        neighbors.entry(b).or_default().push(a);
    }
    if neighbors.values().any(|v| v.len() != 2) {
        return Err(fallback());
    }
    // KiCad records individual drawings in arbitrary order and direction.
    // Follow each loop clockwise from its upper-left tangent.
    let mut remaining: BTreeSet<_> = neighbors.keys().copied().collect();
    let mut midpoints = Midpoints {
        rounded: true,
        truncated: true,
    };
    let mut curves: Vec<_> = circles.iter().map(Circle::curve).collect();
    let mut contours = Vec::new();
    while let Some(&start) = remaining.iter().min_by_key(|p| (p[1], p[0])) {
        contours.push(trace_contour(
            start,
            &mut remaining,
            &neighbors,
            &edges,
            &mut midpoints,
            &mut curves,
        )?);
    }
    curves.sort_unstable();
    // Restrict multiple loops to rounded rectangles. Keep every window
    // inside the part of the perimeter clear of all four corner arcs.
    let mut contours = contours.into_iter();
    let outer = contours.next().ok_or_else(fallback)?;
    let mut contours: Vec<_> = contours.collect();
    if !circles.is_empty() {
        if !contours.is_empty() {
            return Err(fallback());
        }
        outer.check_circle_gaps(&circles)?;
    }
    if !contours.is_empty() {
        let inset = outer.corner_inset()? + CHAIN_NM;
        for (i, hole) in contours.iter().enumerate() {
            hole.corner_inset()?;
            let b = &hole.bounds;
            if (0..2).any(|k| {
                b.min[k] <= outer.bounds.min[k] + inset || b.max[k] >= outer.bounds.max[k] - inset
            }) || contours[..i].iter().any(|c| !apart(b, &c.bounds, CHAIN_NM))
            {
                return Err(fallback());
            }
        }
        contours.sort_unstable_by_key(|c| (-c.bounds.max[1], c.bounds.min[0]));
    }
    Ok(Rounded {
        geometry: Perimeter::Aligned(outer, contours),
        circles,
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

impl Contour {
    // Each straight section or tangent quarter turn lies in the box
    // between its ends. Semicircular slots extend outside that box.
    // Keep circular cutouts away from both the curve and its chords.
    fn check_circle_gaps(&self, circles: &[Circle]) -> Result<(), FormatError> {
        for (i, (start, turn)) in self.sections.iter().enumerate() {
            if turn.as_ref().is_some_and(|t| t.half_angle != FRAC_PI_4) {
                return Err(fallback());
            }
            let end = self.sections[(i + 1) % self.sections.len()].0;
            let section = Bounds {
                min: std::array::from_fn(|j| start[j].min(end[j])),
                max: std::array::from_fn(|j| start[j].max(end[j])),
            };
            for c in circles {
                let disk = Bounds {
                    min: c.center.map(|v| v - c.r),
                    max: c.center.map(|v| v + c.r),
                };
                if !apart(&section, &disk, CHAIN_NM) {
                    return Err(fallback());
                }
            }
        }
        Ok(())
    }

    fn corner_inset(&self) -> Result<i64, FormatError> {
        let mut inset = 0;
        if self.sections.len() != 8 {
            return Err(fallback());
        }
        for (i, (_, q)) in self.sections.iter().enumerate() {
            match q {
                None if i % 2 == 0 => {}
                Some(q)
                    if i % 2 == 1
                        && q.half_angle == FRAC_PI_4
                        && q.from[0] * q.to[1] - q.from[1] * q.to[0] == 1 =>
                {
                    inset = inset.max(q.radius);
                }
                _ => return Err(fallback()),
            }
        }
        Ok(inset)
    }

    fn ring(self, max_error: Option<i64>) -> Result<Vec<Point>, FormatError> {
        let mut ring = Vec::with_capacity(self.sections.len());
        for (point, turn) in self.sections {
            ring.push(point);
            if let Some(q) = turn {
                ring.extend(arc_points(
                    q.radius,
                    max_error,
                    q.half_angle,
                    q.center,
                    q.from,
                    q.to,
                )?);
            }
            if ring.len() > 4096 {
                return Err(fallback());
            }
        }
        if !stable_outline_ring(&ring)
            || ring
                .iter()
                .any(|p| (0..2).any(|j| p[j] < self.bounds.min[j] || p[j] > self.bounds.max[j]))
        {
            return Err(fallback());
        }
        Ok(ring)
    }
}

impl Rounded {
    pub(super) fn outline(
        self,
        max_error: Option<i64>,
    ) -> Result<(Bounds, Option<BoardOutline>), FormatError> {
        self.with_cutouts(max_error, Vec::new())
    }

    fn with_cutouts(
        self,
        max_error: Option<i64>,
        rectangles: Vec<Bounds>,
    ) -> Result<(Bounds, Option<BoardOutline>), FormatError> {
        let (bounds, outer, holes) = match self.geometry {
            Perimeter::Aligned(outside, windows) => {
                let bounds = outside.bounds;
                let mut outer = outside.ring(max_error)?;
                // Disjoint disks can still be outside a concave perimeter.
                if self
                    .circles
                    .iter()
                    .any(|c| !geometry::point_in_simple_polygon(c.center, &outer))
                {
                    return Err(fallback());
                }
                // Start just past the first connected run along the top.
                let count = outer.iter().take_while(|p| p[1] == bounds.min[1]).count();
                outer.rotate_left(count);
                let mut holes = cutouts(bounds, rectangles, self.circles, max_error)?;
                for hole in windows {
                    holes.push(hole_ring(hole.ring(max_error)?));
                }
                (bounds, outer, holes)
            }
            Perimeter::Joined(shape) => {
                let (bounds, outer) = shape.polygon(max_error)?;
                (bounds, outer, Vec::new())
            }
        };
        Ok((
            bounds,
            Some(BoardOutline {
                curves: self.curves,
                polygons: vec![OutlinePolygon { outer, holes }],
            }),
        ))
    }
}
