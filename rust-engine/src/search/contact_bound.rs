//! Lower bounds on the grid moves needed to contact supported copper.
use crate::budget::WorkBudget;
use crate::components::Copper;
use crate::geometry;
use crate::model::{Failure, Point};

/// The supporting line of a slanted trace or oval. A cardinal grid step
/// changes the signed cross product by at most grid * max(|dx|, |dy|).
struct SlantedCapsule {
    origin: Point,
    delta: Point,
    length_ceil: u64,
    radius: i64,
}

impl SlantedCapsule {
    fn for_copper(copper: Copper<'_>) -> Option<Self> {
        let (start, end, width) = match copper {
            Copper::Track(t) => (t.start, t.end, t.width_nm),
            Copper::Pad(p) => match p.shape {
                crate::model::Shape::Capsule {
                    start_nm,
                    end_nm,
                    width_nm,
                } => (start_nm, end_nm, width_nm),
                _ => return None,
            },
            _ => return None,
        };
        let delta: Point = std::array::from_fn(|k| end[k] - start[k]);
        if delta.contains(&0) {
            return None;
        }
        let squared = delta.iter().map(|v| i128::from(*v).pow(2) as u128).sum();
        let length = u128::isqrt(squared);
        Some(Self {
            origin: start,
            delta,
            length_ceil: (length + u128::from(length * length < squared)) as u64,
            radius: (width + 1) / 2,
        })
    }

    fn steps(&self, p: Point, contact_radius: i64, grid: i64) -> u64 {
        let [dx, dy] = self.delta.map(i128::from);
        let det = dx * i128::from(p[1] - self.origin[1]) - dy * i128::from(p[0] - self.origin[0]);
        // Round the supporting strip outward to include the full endpoint cap.
        let strip = u128::from(self.length_ceil) * (self.radius + contact_radius) as u128;
        let gap = det.unsigned_abs().saturating_sub(strip);
        gap.div_ceil(dx.unsigned_abs().max(dy.unsigned_abs()) * grid as u128) as u64
    }
}

/// Copper envelopes are invariant throughout a component join. Computing a
/// filled ring's bounds during every queue expansion would rescan its vertices.
pub(super) struct TargetBounds<'a> {
    pub(super) copper: Copper<'a>,
    pub(super) lo: Point,
    pub(super) hi: Point,
    pub(super) mask: u32,
    slanted: Option<SlantedCapsule>,
    circle_limit: [std::sync::OnceLock<(i64, u64)>; 2],
    fill_rows: std::sync::OnceLock<Box<geometry::PolygonRows>>,
}

impl<'a> TargetBounds<'a> {
    pub(super) fn new(
        copper: Copper<'a>,
        stackup: &[String],
        work: &WorkBudget,
    ) -> Result<Self, Failure> {
        use crate::model::{GraphicShape, Shape};
        match copper {
            Copper::ZoneFill { poly, .. } => work.charge(poly.outer.len() as u64)?,
            Copper::Graphic(g) => match &g.shape {
                GraphicShape::Polygon { outer, holes, .. } => {
                    work.charge(outer.len() as u64)?;
                    for ring in holes {
                        work.charge(ring.len() as u64)?;
                    }
                }
                _ => (),
            },
            Copper::Pad(pad) => {
                let parts = pad.shape.parts();
                if parts.len() > 1 {
                    work.charge(parts.len() as u64)?;
                }
                for part in parts {
                    if let Shape::ConvexPolygon { vertices, .. } = part {
                        work.charge(vertices.len() as u64)?;
                    }
                }
            }
            _ => (),
        }
        let slanted = SlantedCapsule::for_copper(copper);
        if slanted.is_some() {
            work.charge(1)?;
        }
        let (lo, hi) = copper.copper_bounds();
        Ok(Self {
            copper,
            lo,
            hi,
            mask: copper.layer_mask(stackup),
            slanted,
            circle_limit: Default::default(),
            fill_rows: Default::default(),
        })
    }
    pub(super) fn touches_via_span(
        &self,
        via: &crate::model::Via,
        mask: u32,
        work: &WorkBudget,
    ) -> Result<bool, Failure> {
        work.charge(self.copper.primitive_count())?;
        // Even a tangent contact needs intersecting closed envelopes.
        // Round the via radius outward for odd diameters.
        let r = (via.diameter_nm + 1) / 2;
        if self.mask & mask == 0
            || (0..2).any(|i| via.at[i] + r < self.lo[i] || via.at[i] - r > self.hi[i])
        {
            return Ok(false);
        }
        if let Copper::ZoneFill { poly, .. } = self.copper {
            if poly.outer.len() >= 64 {
                let rows = self
                    .fill_rows
                    .get_or_init(|| Box::new(geometry::PolygonRows::new(poly)));
                return Ok(geometry::via_lands_on_indexed_fill(via, poly, rows));
            }
        }
        Ok(self.copper.via_contact(via))
    }

    /// Native center contact used by both fanout and coarse routing candidates.
    pub(super) fn surface_contact(
        &self,
        allowed: &[bool],
        work: &WorkBudget,
    ) -> Result<Option<(Point, usize)>, Failure> {
        let Copper::Pad(pad) = self.copper else {
            return Ok(None);
        };
        if pad.drill.is_some() || self.mask.count_ones() != 1 {
            return Ok(None);
        }
        let layer = self.mask.trailing_zeros() as usize;
        if !allowed[layer] {
            return Ok(None);
        }
        Ok(Self::contact_center(pad, work)?.map(|center| (center, layer)))
    }

    /// A uniform native plated pad can end a route on each copper layer
    /// present in its padstack. A mounting hole has no copper layer mask.
    pub(super) fn plated_contact(
        &self,
        work: &WorkBudget,
    ) -> Result<Option<(Point, u32)>, Failure> {
        let Copper::Pad(pad) = self.copper else {
            return Ok(None);
        };
        if pad.drill.is_none() || self.mask == 0 {
            return Ok(None);
        }
        Ok(Self::contact_center(pad, work)?.map(|center| (center, self.mask)))
    }

    fn contact_center(
        pad: &crate::model::Pad,
        work: &WorkBudget,
    ) -> Result<Option<Point>, Failure> {
        work.charge(pad.shape.parts().len() as u64)?;
        for part in pad.shape.parts() {
            if let crate::model::Shape::ConvexPolygon { vertices, .. } = part {
                work.charge(2 * vertices.len() as u64)?;
            }
        }
        let center = pad.copper_center();
        Ok(geometry::point_in_pad(center, pad).then_some(center))
    }

    fn route_radius(&self, width: i64) -> i64 {
        match self.copper {
            Copper::Pad(_) | Copper::Track(_) | Copper::Via(_) => {
                (width / 2 - geometry::CONTACT_OVERLAP_NM).max(0)
            }
            Copper::Graphic(_) | Copper::ZoneFill { .. } => (width + 1) / 2,
        }
    }

    fn circle(&self) -> Option<(Point, i64)> {
        match self.copper {
            Copper::Pad(pad) => match pad.shape {
                crate::model::Shape::Circle { radius_nm } => Some((pad.at, radius_nm)),
                _ => None,
            },
            Copper::Via(via) => Some((via.at, (via.diameter_nm + 1) / 2)),
            _ => None,
        }
    }

    fn diagonal_limit(&self, rad: i64, route_radius: i64) -> u64 {
        // The heuristic considers the widest legal contact and the track on
        // this layer. Cache both radii, computing any others exactly.
        let compute = || {
            let r = (rad.max(0) + route_radius) as u128;
            let d = 2 * r * r;
            u64::try_from(d)
                .map(u64::isqrt)
                .unwrap_or_else(|_| d.isqrt() as u64)
        };
        let &(radius, cached) = self.circle_limit[0].get_or_init(|| (route_radius, compute()));
        if radius == route_radius {
            cached
        } else {
            let &(other, limit) = self.circle_limit[1].get_or_init(|| (route_radius, compute()));
            if other == route_radius {
                limit
            } else {
                compute()
            }
        }
    }

    /// Re-express the circular bound as an adjustment to the sum of the
    /// two signed gaps to the expanded box. Return no shortcut for slanted
    /// capsules, which also require a supporting-line calculation.
    pub(super) fn box_margins(&self, width: i64) -> Option<(i64, i64)> {
        if self.slanted.is_some() {
            return None;
        }
        let radius = self.route_radius(width);
        let Some((at, rad)) = self.circle() else {
            return Some((radius, 0));
        };
        if rad < 0
            || (0..2).any(|i| {
                at[i].checked_sub(rad) != Some(self.lo[i])
                    || at[i].checked_add(rad) != Some(self.hi[i])
            })
        {
            return None;
        }
        let limit = self.diagonal_limit(rad, radius) as i64;
        Some((radius, 2 * (rad + radius) - limit))
    }

    /// Lower bound to a superset of all endpoint-cap contacts with this target.
    /// Each orthogonal edge moves at most `grid` in one axis, including a shortened
    /// final edge. The sum of ceil(axis gap / grid) therefore cannot exceed the
    /// remaining step cost. Pad, track, and via contacts floor the route half-width
    /// and require one nm of overlap. Use their reachable endpoint bounds, so
    /// an edge that can only reach a tangent still needs one more step. For circular pads
    /// and vias, Cauchy-Schwarz also bounds `|dx| + |dy| <= isqrt(2 * R_sum^2)`.
    /// Ignoring obstacles and rounding outward can only decrease this bound. Each
    /// bound changes by at most one across an edge; the minimum over all targets is
    /// also consistent and is zero at every accepted contact endpoint.
    pub(super) fn contact_steps(&self, p: Point, width: i64, grid: i64) -> u64 {
        let route_radius = self.route_radius(width);
        let lo: Point = std::array::from_fn(|k| self.lo[k] - route_radius);
        let hi: Point = std::array::from_fn(|k| self.hi[k] + route_radius);
        let aabb_steps: u64 = (0..2)
            .map(|k| {
                let gap = (lo[k] - p[k]).max(p[k] - hi[k]).max(0);
                ((gap + grid - 1) / grid) as u64
            })
            .sum();
        if let Some((center, rad)) = self.circle() {
            let limit = self.diagonal_limit(rad, route_radius);
            let distance = p[0].abs_diff(center[0]) + p[1].abs_diff(center[1]);
            return aabb_steps.max(distance.saturating_sub(limit).div_ceil(grid as u64));
        }
        self.slanted.as_ref().map_or(aabb_steps, |line| {
            aabb_steps.max(line.steps(p, route_radius, grid))
        })
    }
}

#[cfg(test)]
pub(super) fn contact_steps(p: Point, target: Copper<'_>, width: i64, grid: i64) -> u64 {
    let (lo, hi) = target.copper_bounds();
    TargetBounds {
        copper: target,
        slanted: SlantedCapsule::for_copper(target),
        circle_limit: Default::default(),
        fill_rows: Default::default(),
        lo,
        hi,
        mask: 0,
    }
    .contact_steps(p, width, grid)
}
