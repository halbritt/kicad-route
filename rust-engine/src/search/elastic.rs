use super::{Engine, Failure, PathEdge, PlacedViaKey, Point, ViaKind};
fn length(a: Point, b: Point) -> f64 {
    ((a[0] - b[0]) as f64).hypot((a[1] - b[1]) as f64)
}
fn interpolate(a: Point, b: Point, p: i64, q: i64) -> Point {
    std::array::from_fn(|i| a[i] + ((b[i] - a[i]) as i128 * p as i128 / q as i128) as i64)
}
fn relax(
    e: &Engine,
    n: u32,
    a: Point,
    b: Point,
    c: Point,
    la: u8,
    lc: u8,
    via: Option<PlacedViaKey>,
) -> Result<Point, Failure> {
    let dx = (c[0] - a[0]) as f64;
    let dy = (c[1] - a[1]) as f64;
    let dd = dx * dx + dy * dy;
    if dd == 0. {
        return Ok(b);
    }
    let t = ((((b[0] - a[0]) as f64) * dx + ((b[1] - a[1]) as f64) * dy) / dd).clamp(0., 1.);
    let target = [
        a[0] + (t * dx).round() as i64,
        a[1] + (t * dy).round() as i64,
    ];
    let min_gain = e.input.rules.grid_nm.max(1) / 6;
    if length(a, b) + length(b, c) - length(a, c) < min_gain as f64 {
        return Ok(b);
    }
    let feasible = |q: Point| -> Result<bool, Failure> {
        if q == a || q == c || q == b {
            return Ok(false);
        }
        if !e.legal_edge_on(n, la as usize, a, q)? || !e.legal_edge_on(n, lc as usize, q, c)? {
            return Ok(false);
        }
        if let Some(v) = via {
            if e.legal_via(
                n,
                q,
                v.start_layer as usize,
                v.end_layer as usize,
                ViaKind::Through,
                &[],
            )?
            .is_none()
            {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let mut best = b;
    let mut hi = 32;
    let mut lo = 0;
    if feasible(target)? {
        return Ok(target);
    }
    while lo + 1 < hi {
        let midway = (lo + hi) / 2;
        let p = interpolate(b, target, midway, 32);
        if feasible(p)? {
            lo = midway;
            best = p
        } else {
            hi = midway
        }
    }
    Ok(best)
}
pub(super) fn shorten(e: &Engine, n: u32, p: &mut [PathEdge]) -> Result<(), Failure> {
    for i in 0..p.len().saturating_sub(1) {
        let PathEdge::Track {
            start: a,
            end: b,
            layer: l,
        } = p[i]
        else {
            continue;
        };
        let (j, via) = match p[i + 1] {
            PathEdge::Track { .. } => (i + 1, None),
            PathEdge::Via(v) if v.kind == 0 && v.at == b && i + 2 < p.len() => (i + 2, Some(v)),
            _ => continue,
        };
        let PathEdge::Track {
            start,
            end: c,
            layer: m,
        } = p[j]
        else {
            continue;
        };
        if start != b || (via.is_none() && l != m) {
            continue;
        }
        let q = relax(e, n, a, b, c, l, m, via)?;
        if q != b {
            p[i] = PathEdge::Track {
                start: a,
                end: q,
                layer: l,
            };
            p[j] = PathEdge::Track {
                start: q,
                end: c,
                layer: m,
            };
            if let Some(v) = via {
                p[i + 1] = PathEdge::Via(PlacedViaKey { at: q, ..v });
            }
        }
    }
    Ok(())
}
