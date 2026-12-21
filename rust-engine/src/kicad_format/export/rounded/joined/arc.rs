//! Approximate a close-to-quarter arc after KiCad joins the incoming line.
//! Keep the drawing's own control points separately for edge clearance.
use super::{fallback, round, FormatError, Point, PI};

fn slope(a: Point, b: Point) -> Result<(f64, f64), FormatError> {
    let dx = (b[0] - a[0]) as f64;
    let dy = (b[1] - a[1]) as f64;
    if dx == 0.0 || dy == 0.0 {
        return Err(fallback());
    }
    Ok((dy / dx, 0.25 * (dx.powi(-2) + dy.powi(-2))))
}

// Intersect the perpendicular bisectors, then test the 100 nm and
// 10 nm grids in order. The variances propagate a half-unit error
// in each coordinate. KiCad 10's x tolerance has the sign of x.
fn center(a: Point, m: Point, b: Point) -> Result<Point, FormatError> {
    let (p, vp) = slope(a, m)?;
    let (q, vq) = slope(m, b)?;
    let u = (a[0] + m[0]) as f64;
    let v = (m[0] + b[0]) as f64;
    let den = 2.0 * (q - p);
    let h = p * q * (a[1] - b[1]) as f64;
    let x = (h + q * u - p * v) / den;
    let z = u / 2.0 - x;
    let y = (a[1] + m[1]) as f64 / 2.0 + z / p;
    if !x.is_finite() || !y.is_finite() || x.abs() < 1e-5 || z.abs() < 1e-5 || u == 0. || v == 0. {
        return Err(fallback());
    }
    if x > 0.0 {
        let var = h * h * (vp + vq)
            + (q * u).powi(2) * vq
            + (p * v).powi(2) * vp
            + 0.5 * ((p * q).powi(2) + p * p + q * q);
        let vx = (var + 4.0 * x * x * (p * p * vp + q * q * vq)) / (den * den);
        let vy = (0.125 + vx + z * z * vp) / (p * p) + 0.125;
        for step in [100.0, 10.0] {
            let [tx, ty] = [x, y].map(|s| ((s + step * 0.5) / step).floor() * step);
            let dx = vx.sqrt() - (tx - x).abs();
            let dy = vy.sqrt() - (ty - y).abs();
            if dx.abs() < 1e-5 || dy.abs() < 1e-5 {
                return Err(fallback());
            }
            if dx > 0. && dy > 0. {
                return Ok([tx as i64, ty as i64]);
            }
        }
    }
    Ok([round(x)?, round(y)?])
}

// The radius used for the error bound is truncated to integer nm.
// The radius for the vertices keeps the original fractional part.
// In particular, do not round a slightly long sweep down to 90°.
pub(super) fn samples(a: Point, m: Point, b: Point, error: i64) -> Result<Vec<Point>, FormatError> {
    let c = center(a, m, b)?;
    let rel = |v: Point| [v[0] - c[0], v[1] - c[1]];
    let [x, y] = rel(a);
    let [u, v] = rel(b);
    let r = ((x * x + y * y) as f64).sqrt();
    let ri = r.trunc();
    if !(1_000..=50_000).contains(&error) || ri < 20. * error as f64 {
        return Err(fallback());
    }
    let angle = (y as f64).atan2(x as f64);
    let cross = x * v - y * u;
    let dot = x * u + y * v;
    let sweep = (cross as f64).atan2(dot as f64);
    if (sweep.abs() - PI / 2.).abs() > 0.001 {
        return Err(fallback());
    }
    let half_step = (1. - error as f64 / ri).acos();
    let count = round(sweep.abs() / (2. * half_step))?;
    let full = count as f64 * 2. * PI / sweep.abs();
    let axis = (x == 0 || y == 0) && (u == 0 || v == 0);
    let sides = if axis {
        4 * count
    } else {
        if (full - full.round()).abs() < 1e-9 {
            return Err(fallback());
        }
        full as i64
    };
    let radius = r + round(ri * (1. / (PI / sides as f64).cos() - 1.))? as f64 / 2.;
    (0..count)
        .map(|i| {
            let f = angle + sweep * (2 * i + 1) as f64 / (2 * count) as f64;
            let (sine, cosine) = f.sin_cos();
            Ok([
                round(c[0] as f64 + radius * cosine)?,
                round(c[1] as f64 + radius * sine)?,
            ])
        })
        .collect()
}
