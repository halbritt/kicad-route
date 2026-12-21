//! Single rounded rectangles, including negative coordinates and small
//! discrepancies between line endpoints and quarter-circle endpoints.
//! KiCad chains the input drawings in the direction of the first one.
use super::*;

mod arc;

#[derive(Clone, Copy)]
struct Corner {
    from: Point,
    to: Point,
    drawing: Piece,
}

pub(super) struct Joined {
    turns: [Corner; 4],
    first: Piece,
    clockwise: bool,
}

fn pair(mut lines: Vec<(Point, Point)>, axis: usize) -> Result<[(Point, Point); 2], FormatError> {
    lines.sort_unstable_by_key(|&(a, _)| a[axis]);
    lines.try_into().map_err(|_| fallback())
}

fn close(a: Point, b: Point) -> bool {
    a[0].abs_diff(b[0]) <= 1 && a[1].abs_diff(b[1]) <= 1
}

impl Joined {
    pub(super) fn parse(items: &[Piece]) -> Result<Self, FormatError> {
        if items.len() != 8 {
            return Err(fallback());
        }
        let first = items[0];
        let mut horizontal = vec![];
        let mut vertical = vec![];
        let mut arcs = vec![];
        for &p in items {
            if p.mid.is_some() {
                arcs.push(p);
                continue;
            }
            let (a, b) = ordered(p.start, p.end);
            direction(a, b)?;
            if a[1] == b[1] {
                horizontal.push((a, b))
            } else {
                vertical.push((a, b))
            }
        }
        let [(tl, tr), (bl, br)] = pair(horizontal, 1)?;
        let [(lt, lb), (rt, rb)] = pair(vertical, 0)?;
        let lines = [(tl, tr), (rt, rb), (br, bl), (lb, lt)];
        let mut clockwise = true;
        let mut turns = Vec::new();
        for (i, &(start, a)) in lines.iter().enumerate() {
            if first.mid.is_none() && first.start == a {
                clockwise = false;
            }
            let (b, end) = lines[(i + 1) % 4];
            let incoming = direction(start, a)?;
            let outgoing = direction(b, end)?;
            let r = (a[0] - b[0]).abs();
            if !(100_000..=20_000_000).contains(&r) {
                return Err(fallback());
            }
            let c: Point = std::array::from_fn(|j| a[j] + r * outgoing[j]);
            if (0..2).any(|j| b[j] != c[j] + r * incoming[j]) {
                return Err(fallback());
            }
            // A reversed drawing loses its cached midpoint in pcbnew.
            // Defer those curves instead of substituting their controls.
            let id = arcs
                .iter()
                .position(|p| close(p.start, a) && close(p.end, b))
                .ok_or_else(fallback)?;
            let drawing = arcs.swap_remove(id);
            let mid = drawing.mid.ok_or_else(fallback)?;
            let delta = r as f64 * FRAC_1_SQRT_2;
            if (0..2).any(|j| {
                let ideal = c[j] as f64 + (incoming[j] - outgoing[j]) as f64 * delta;
                (mid[j] as f64 - ideal).abs() > 2.0
            }) {
                return Err(fallback());
            }
            turns.push(Corner {
                from: a,
                to: b,
                drawing,
            });
        }
        Ok(Self {
            turns: turns.try_into().map_err(|_| fallback())?,
            first,
            clockwise,
        })
    }

    pub(super) fn polygon(self, error: Option<i64>) -> Result<(Bounds, Vec<Point>), FormatError> {
        let error = error.ok_or_else(fallback)?;
        let mut ring = Vec::new();
        for t in self.turns {
            let Piece { start, end, mid } = t.drawing;
            let mid = mid.ok_or_else(fallback)?;
            let (a, b, next) = if self.clockwise {
                (
                    if self.first == t.drawing {
                        start
                    } else {
                        t.from
                    },
                    end,
                    t.to,
                )
            } else {
                (t.to, start, t.from)
            };
            let mut points = arc::samples(a, mid, b, error)?;
            // At closure KiCad has already flattened the last arc.
            // Move only the last endpoint to the seed line's start.
            let last = if self.first.mid.is_none() && self.first.start == next {
                next
            } else {
                b
            };
            if self.clockwise {
                ring.push(a);
                ring.extend(points);
                ring.push(last);
            } else {
                points.reverse();
                ring.push(last);
                ring.extend(points);
                ring.push(a);
            }
        }
        if !stable_outline_ring(&ring) {
            return Err(fallback());
        }
        let mut bounds = Bounds {
            min: ring[0],
            max: ring[0],
        };
        for p in &ring {
            for i in 0..2 {
                bounds.min[i] = bounds.min[i].min(p[i]);
                bounds.max[i] = bounds.max[i].max(p[i]);
            }
        }
        // Start after the topmost point. A horizontal top ends at the
        // right tangent, but a one-unit mismatch can lift the left one.
        if ring[0][1] == bounds.min[1] {
            ring.rotate_left(1)
        } else if ring.last().ok_or_else(fallback)?[1] != bounds.min[1] {
            return Err(fallback());
        }
        Ok((bounds, ring))
    }
}
