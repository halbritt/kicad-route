//! Shorten adjacent sample-tree edges while preserving the clearance of both tracks and their shared via.
use super::{Engine, Failure, PathEdge, PlacedViaKey, Point, ViaKind};
fn length(a: Point, b: Point) -> f64 {
    ((a[0] - b[0]) as f64).hypot((a[1] - b[1]) as f64)
}
fn interpolate(a: Point, b: Point, p: i64, q: i64) -> Point {
    std::array::from_fn(|i| a[i] + ((b[i] - a[i]) as i128 * p as i128 / q as i128) as i64)
}
fn shorten_bend(
    engine: &Engine,
    net: u32,
    start: Point,
    bend: Point,
    end: Point,
    first_layer: u8,
    second_layer: u8,
    via: Option<PlacedViaKey>,
) -> Result<Point, Failure> {
    let dx = (end[0] - start[0]) as f64;
    let dy = (end[1] - start[1]) as f64;
    let chord_squared = dx * dx + dy * dy;
    if chord_squared == 0. {
        return Ok(bend);
    }
    let t = ((((bend[0] - start[0]) as f64) * dx + ((bend[1] - start[1]) as f64) * dy)
        / chord_squared)
        .clamp(0., 1.);
    let target = [
        start[0] + (t * dx).round() as i64,
        start[1] + (t * dy).round() as i64,
    ];
    let min_gain = engine.input.rules.grid_nm.max(1) / 6;
    if length(start, bend) + length(bend, end) - length(start, end) < min_gain as f64 {
        return Ok(bend);
    }
    let feasible = |q: Point| -> Result<bool, Failure> {
        if q == start || q == end || q == bend {
            return Ok(false);
        }
        if !engine.legal_edge_on(net, first_layer as usize, start, q)?
            || !engine.legal_edge_on(net, second_layer as usize, q, end)?
        {
            return Ok(false);
        }
        if let Some(v) = via {
            if engine
                .legal_via(
                    net,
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
    let mut last_legal = bend;
    let mut hi = 32;
    let mut lo = 0;
    if feasible(target)? {
        return Ok(target);
    }
    // Find a legal intermediate landing when the straight chord is obstructed.
    while lo + 1 < hi {
        let fraction = (lo + hi) / 2;
        let p = interpolate(bend, target, fraction, 32);
        if feasible(p)? {
            lo = fraction;
            last_legal = p
        } else {
            hi = fraction
        }
    }
    Ok(last_legal)
}
pub(super) fn shorten(engine: &Engine, net: u32, path: &mut [PathEdge]) -> Result<(), Failure> {
    // Moving one bend changes the chord of its neighbor. Revisit adjacent
    // bends from the opposite end while the fixed obstacles remain valid.
    let passes = if engine.has_multilayer_refill {
        1
    } else {
        path.len()
    };
    for pass in 0..passes {
        let mut changed = false;
        for index in 0..path.len().saturating_sub(1) {
            engine.work.charge(1)?;
            let first = if pass % 2 == 0 {
                index
            } else {
                path.len() - 2 - index
            };
            let PathEdge::Track {
                start,
                end: bend,
                layer: first_layer,
            } = path[first]
            else {
                continue;
            };
            let (second, via) = match path[first + 1] {
                PathEdge::Track { .. } => (first + 1, None),
                PathEdge::Via(v) if v.kind == 0 && v.at == bend && first + 2 < path.len() => {
                    (first + 2, Some(v))
                }
                _ => continue,
            };
            let PathEdge::Track {
                start: next_start,
                end,
                layer: second_layer,
            } = path[second]
            else {
                continue;
            };
            if next_start != bend || (via.is_none() && first_layer != second_layer) {
                continue;
            }
            let landing = shorten_bend(
                engine,
                net,
                start,
                bend,
                end,
                first_layer,
                second_layer,
                via,
            )?;
            if landing != bend {
                changed = true;
                path[first] = PathEdge::Track {
                    start: start,
                    end: landing,
                    layer: first_layer,
                };
                path[second] = PathEdge::Track {
                    start: landing,
                    end: end,
                    layer: second_layer,
                };
                if let Some(v) = via {
                    path[first + 1] = PathEdge::Via(PlacedViaKey { at: landing, ..v });
                }
            }
        }
        if !changed {
            break;
        }
    }
    Ok(())
}
