//! Compare the fill behind an outer signal against its accepted refill.
use crate::{
    geometry,
    model::{Failure, Point, Status},
    seg_aabb,
    spatial::StaticSpatialIndex,
    Engine,
};
use std::ops::ControlFlow;

type Edges = StaticSpatialIndex<(usize, [Point; 2])>;

pub(super) struct Boundaries {
    front: Edges,
    back: Edges,
}

impl Boundaries {
    pub(super) fn build(e: &Engine) -> Result<Self, Failure> {
        let mut total = 0usize;
        let mut index = |layer: &str| -> Result<Edges, Failure> {
            let mut items = Vec::new();
            for zone in &e.input.zones {
                e.work.charge_each(1 + zone.layer_fills.len() as u64)?;
                for face in zone.layer_fills.iter().filter(|f| f.layer == layer) {
                    for poly in &face.polygons {
                        for ring in std::iter::once(&poly.outer).chain(&poly.holes) {
                            let Some(&last) = ring.last() else {
                                return Err(e
                                    .work
                                    .failure(Status::Unroutable, "empty fill boundary"));
                            };
                            total = total.saturating_add(ring.len());
                            e.work.search_storage(total.saturating_mul(4))?;
                            e.work.charge_each(1 + ring.len() as u64 * 2)?;
                            let ring_id = items.len();
                            let mut a = last;
                            for &b in ring {
                                let id = u32::try_from(items.len()).map_err(|_| {
                                    e.work.failure(
                                        Status::AdmissionExceeded,
                                        "too many boundary edges",
                                    )
                                })?;
                                items.push((id, zone.net, seg_aabb(a, b, 0), (ring_id, [a, b])));
                                a = b;
                            }
                        }
                    }
                }
            }
            let n = items.len() as u64;
            e.work.charge_each(n * (2 + n.max(1).ilog2() as u64))?;
            Ok(Edges::new(items))
        };
        Ok(Self {
            front: index(e.layer_name(1))?,
            back: index(e.layer_name(e.layer_count() - 2))?,
        })
    }

    pub(super) fn clear(
        &self,
        e: &Engine,
        layer: usize,
        [a, b, c, bend]: [Point; 4],
    ) -> Result<bool, Failure> {
        let a = common_tip(a, b, bend);
        let c = common_tip(c, b, bend);
        self.compare(e, layer, &[a, b, c], &[a, bend, c])
    }

    // Between the retained arm tips, replace all three sides of
    // a U-turn by one segment. Check the complete crossing order.
    pub(super) fn shorter_u_turn(
        &self,
        e: &Engine,
        layer: usize,
        path: [Point; 4],
    ) -> Result<bool, Failure> {
        self.compare(e, layer, &path, &[path[0], path[3]])
    }

    fn compare(
        &self,
        e: &Engine,
        layer: usize,
        before: &[Point],
        after: &[Point],
    ) -> Result<bool, Failure> {
        let edges = if layer == 0 {
            &self.front
        } else if layer + 1 == e.layer_count() {
            &self.back
        } else {
            return Ok(false);
        };
        let Some(old) = crossings(e, edges, before)? else {
            return Ok(false);
        };
        let Some(new) = crossings(e, edges, after)? else {
            return Ok(false);
        };
        Ok(preserves(&old, &new))
    }
}

// Clip off a shared straight portion at a terminal. Its crossings are
// identical even if the length of the following path is not.
fn common_tip(p: Point, b: Point, m: Point) -> Point {
    if geometry::orientation(p, b, m) == 0 && super::junctions::dot(b, p, m) > 0 {
        if p[0].abs_diff(b[0]).max(p[1].abs_diff(b[1]))
            <= p[0].abs_diff(m[0]).max(p[1].abs_diff(m[1]))
        {
            b
        } else {
            m
        }
    } else {
        p
    }
}

#[derive(Clone, Copy)]
struct Crossing {
    ring: usize,
    lo: u64,
    hi: u64,
}

// Bound the path distance to each proper crossing. Reject contacts
// at vertices, coincident edges and unresolved crossing order.
fn crossings(e: &Engine, edges: &Edges, path: &[Point]) -> Result<Option<Vec<Crossing>>, Failure> {
    let mut hits = Vec::new();
    let mut before = Crossing {
        ring: usize::MAX,
        lo: 0,
        hi: 0,
    };
    for segment in path.windows(2) {
        let (a, b) = (segment[0], segment[1]);
        if a == b {
            continue;
        }
        e.work.charge_each(4)?;
        let lo = super::length(a, b, false);
        let hi = super::length(a, b, true);
        let flow =
            edges.visit_matching(seg_aabb(a, b, 0), None, &e.work, |_, &(ring, [p, q])| {
                e.work.charge_each(8)?;
                if !geometry::intersects(a, b, p, q) {
                    return Ok(ControlFlow::Continue(()));
                }
                let x = geometry::orientation(p, q, a).unsigned_abs();
                let y = geometry::orientation(p, q, b).unsigned_abs();
                if x == 0
                    || y == 0
                    || geometry::orientation(a, b, p) == 0
                    || geometry::orientation(a, b, q) == 0
                {
                    return Ok(ControlFlow::Break(()));
                }
                // The intersection lies x/(x+y) of the way along ab.
                // Coordinates are bounded by MAX_NM. Even the product
                // of the segment length and twice the area fits in u128.
                e.work.search_storage((hits.len() + 2).saturating_mul(2))?;
                hits.push(Crossing {
                    ring,
                    lo: before.lo + (u128::from(lo) * x / (x + y)) as u64,
                    hi: before.hi + (u128::from(hi) * x).div_ceil(x + y) as u64,
                });
                Ok(ControlFlow::Continue(()))
            })?;
        if flow.is_break() {
            return Ok(None);
        }
        before.lo += lo;
        before.hi += hi;
    }
    let n = hits.len() as u64;
    e.work.charge_each(1 + n * (4 + n.max(1).ilog2() as u64))?;
    hits.sort_unstable_by_key(|h| h.lo);
    hits.push(before);
    Ok(Some(hits))
}

// Same start and same sequence of rings imply the same coverage
// between crossings. Bound every interval separately, including both
// ends. This also protects runs across more than one polygon or hole.
fn preserves(old: &[Crossing], new: &[Crossing]) -> bool {
    if old.len() != new.len() {
        return false;
    }
    let (mut last_old, mut last_new) = (0, 0);
    let mut ceiling = 0;
    for (a, b) in old.iter().zip(new) {
        if a.ring != b.ring
            || a.lo <= last_old
            || b.lo <= ceiling
            || b.hi - last_new > a.lo - last_old
        {
            return false;
        }
        last_old = a.hi;
        last_new = b.lo;
        ceiling = b.hi;
    }
    true
}
