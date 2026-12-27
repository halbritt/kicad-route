//! Give a narrow tilted terminal a short departure along its own axis.
//! An orthogonal grid step can hit a neighbor before it leaves the pad.
use super::{geometry, search::PathEdge, Copper, Engine, Failure, Pad, Point, Shape};

#[derive(Clone, Copy)]
struct Axis {
    center: Point,
    edge: Point,
    major: usize,
}

fn sub(a: Point, b: Point) -> Point {
    [a[0] - b[0], a[1] - b[1]]
}

fn dot(a: Point, b: Point) -> i128 {
    i128::from(a[0]) * i128::from(b[0]) + i128::from(a[1]) * i128::from(b[1])
}

impl Axis {
    fn narrow(pad: &Pad, width: i64) -> Option<Self> {
        if pad.drill.is_some() || pad.layers.len() != 1 {
            return None;
        }
        let Shape::ConvexPolygon {
            vertices,
            radius_nm: 0,
        } = &pad.shape
        else {
            return None;
        };
        let [a, b, c, d] = vertices.as_slice() else {
            return None;
        };
        let u = sub(*b, *a);
        let v = sub(*c, *b);
        if sub(*c, *d) != u || sub(*d, *a) != v {
            return None;
        }
        let (mut edge, small) = if dot(u, u) > dot(v, v) {
            (u, v)
        } else {
            (v, u)
        };
        let w = i128::from(width) * i128::from(width);
        // The ordinary search already follows a horizontal, vertical
        // or diagonal long side without stepping toward a neighbour.
        if edge.contains(&0)
            || edge[0].abs() == edge[1].abs()
            || dot(small, small) >= w
            || dot(edge, edge) <= w
        {
            return None;
        }
        // Independently rounded coordinates can shift a side by one
        // nanometre per axis. Reject larger deviations from a rectangle.
        let limit = u
            .into_iter()
            .chain(v)
            .map(|x| i128::from(x.abs()))
            .sum::<i128>()
            + 2;
        if dot(u, v).abs() > limit {
            return None;
        }
        let major = usize::from(edge[1].abs() > edge[0].abs());
        if edge[major] < 0 {
            edge = edge.map(|v| -v);
        }
        Some(Self {
            center: pad.copper_center(),
            edge,
            major,
        })
    }

    // Offset by n integer units on the major axis, rounding the other
    // coordinate once. Return the unscaled transverse error for ranking.
    fn project(&self, n: i64) -> (Point, i128) {
        let a = self.major;
        let b = 1 - a;
        let m = self.edge[a].abs();
        let cross = i128::from(n.abs()) * i128::from(self.edge[b].abs());
        let k = ((cross + i128::from(m / 2)) / i128::from(m)) as i64;
        let mut p = self.center;
        p[a] += n;
        p[b] += k * n.signum() * self.edge[b].signum();
        (p, (cross - i128::from(k) * i128::from(m)).abs())
    }

    fn candidate(&self, dir: i64, pair: bool, offset: i64) -> (Point, Point) {
        let start = self.project(offset).0;
        // Give a two-pad connection space to turn outside its bank. On
        // a tree, stop at the end of the land to leave room for branches.
        let end = if pair {
            [start[0] + dir * self.edge[0], start[1] + dir * self.edge[1]]
        } else {
            self.project(dir * ((self.edge[self.major].abs() + 1) / 2))
                .0
        };
        (start, end)
    }
}

pub(super) fn eligible(p: &Pad, rules: &crate::rules::EffectiveRules) -> bool {
    if p.net == 0
        || p.drill.is_some()
        || !matches!(&p.shape, Shape::ConvexPolygon { vertices, radius_nm: 0 } if vertices.len() == 4)
    {
        return false;
    }
    let [face] = p.layers.as_slice() else {
        return false;
    };
    rules
        .track_width_for(p.net, face)
        .is_ok_and(|w| Axis::narrow(p, w).is_some())
}

impl Engine {
    pub(super) fn departure(
        &self,
        net: u32,
        groups: &[Vec<Copper<'_>>],
        expanded: &mut u64,
        budget: &mut crate::negotiate::TrialBudget<'_>,
    ) -> Result<Option<PathEdge>, Failure> {
        if groups.len() < 2 || *expanded >= budget.current_limit {
            return Ok(None);
        }
        // A departure is optional. It may use the current trial's
        // allowance, but cannot extend that trial or run past recovery.
        budget.check_before_expand(self, *expanded, None)?;
        let pair = groups.len() == 2
            && groups
                .iter()
                .all(|g| matches!(g.as_slice(), [Copper::Pad(_)]));
        self.work.charge(groups.len() as u64)?;
        for (index, group) in groups.iter().enumerate() {
            let [Copper::Pad(pad)] = group.as_slice() else {
                continue;
            };
            let [face] = pad.layers.as_slice() else {
                continue;
            };
            let Some(layer) = self.layer_index(face) else {
                continue;
            };
            let Some(plan) = self.edge_plan(net, layer)? else {
                continue;
            };
            let width = plan.width_nm;
            let Some(axis) = Axis::narrow(pad, width) else {
                continue;
            };
            self.work.charge(12)?;
            // Prefer the side facing the nearest component. Its copper
            // envelope is a direction hint, never a legality test.
            let mut towards = axis.center;
            let mut distance = i128::MAX;
            for (j, other) in groups.iter().enumerate() {
                if j == index {
                    continue;
                }
                self.work.charge(other.len() as u64 + 1)?;
                for item in other {
                    let (lo, hi) = item.copper_bounds();
                    let pt = std::array::from_fn(|i| axis.center[i].clamp(lo[i], hi[i]));
                    let delta = sub(pt, axis.center);
                    let score = dot(delta, delta);
                    if score < distance {
                        distance = score;
                        towards = pt;
                    }
                }
            }
            let sign = if dot(sub(towards, axis.center), axis.edge) >= 0 {
                1
            } else {
                -1
            };
            for dir in [sign, -sign] {
                // Search symmetric stations in the inner three quarters of
                // the pad. The tiny integer offsets distinguish coincident
                // clearance boundaries after a rotation. Every segment
                // goes through the original width, layer and obstacle checks.
                let stations = if pair { 1 } else { 4 };
                for station in 0..stations {
                    let center = (station * axis.edge[axis.major].abs() + 4) / 8;
                    if *expanded >= budget.current_limit {
                        return Ok(None);
                    }
                    budget.check_before_expand(self, *expanded, None)?;
                    // A one-micrometre window contains at most 1001 integer
                    // projections. Account for construction and sorting up
                    // front, then test up to 64 offsets on each side.
                    let bound = 500.min(axis.edge[axis.major] / 8);
                    self.work.charge((2 * bound + 1) as u64 * 26)?;
                    let mut offsets = (-bound..=bound)
                        .filter_map(|delta| {
                            let n = center + delta;
                            (n >= 0).then(|| (axis.project(n).1, delta.abs(), n))
                        })
                        .collect::<Vec<_>>();
                    offsets.sort_unstable();
                    for (_, _, n) in offsets.into_iter().take(64) {
                        for offset in [-n, n] {
                            if *expanded >= budget.current_limit {
                                return Ok(None);
                            }
                            let (start, end) = axis.candidate(dir, pair, offset);
                            self.work.charge(12)?;
                            if start != end && geometry::point_in_pad(start, pad) {
                                budget.check_before_expand(self, *expanded, None)?;
                                *expanded += 1;
                                if self.legal_edge_on(net, layer, start, end)? {
                                    return Ok(Some(PathEdge::Track {
                                        start,
                                        end,
                                        layer: layer as u8,
                                    }));
                                }
                            }
                            if n == 0 {
                                break;
                            }
                        }
                    }
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests;
