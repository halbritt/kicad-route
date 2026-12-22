//! Remove unnecessary layer changes on generated connections. Only a plated
//! terminal gives access to the other face without a separate via.
use crate::{
    components::Copper,
    diff_pair::elbow_options,
    geometry,
    model::{Failure, Point, Status},
    search::PathEdge,
    Engine, TransactionError,
};
use std::collections::{BTreeMap, BTreeSet};

// Round the old route down and the replacement up at every segment.
// This only rejects borderline ties. Coordinate limits bound both
// squares and the sum over all admitted copper items.
fn length(a: Point, b: Point, upper: bool) -> u64 {
    let x = a[0].abs_diff(b[0]);
    let y = a[1].abs_diff(b[1]);
    let sq = x * x + y * y;
    let d = sq.isqrt();
    d + u64::from(upper && d * d < sq)
}

struct Layer<'a> {
    e: &'a Engine,
    net: u32,
    layer: usize,
    width: i64,
    tracks: usize,
    max_length: u64,
    stop: u64,
}

type Proposal = Result<Option<Vec<PathEdge>>, Failure>;

impl Layer<'_> {
    fn test(&self, points: &[Point]) -> Proposal {
        if points.len() - 1 > self.tracks || self.e.work.used() >= self.stop {
            return Ok(None);
        }
        self.e.work.charge_each(3 * points.len() as u64)?;
        // The two elbows meeting at a projected corner must also make
        // a forward turn of at most 45 degrees. All legs are octilinear.
        if points.windows(3).any(|p| {
            let f = |k: usize| (p[1][k] - p[0][k]) * (p[2][k] - p[1][k]);
            f(0) + f(1) <= 0
        }) {
            return Ok(None);
        }
        let mut cost = 0;
        for segment in points.windows(2) {
            let d = length(segment[0], segment[1], true);
            if d <= self.width as u64 && length(segment[0], segment[1], false) < self.width as u64 {
                return Ok(None);
            }
            cost += d;
        }
        if cost > self.max_length {
            return Ok(None);
        }
        for p in points.windows(2) {
            if self.e.work.used() >= self.stop
                || !self.e.legal_edge_on(self.net, self.layer, p[0], p[1])?
            {
                return Ok(None);
            }
        }
        Ok(Some(
            points
                .windows(2)
                .map(|p| PathEdge::Track {
                    start: p[0],
                    end: p[1],
                    layer: self.layer as u8,
                })
                .collect(),
        ))
    }

    // Split the axial or the diagonal part of a shortest octilinear
    // path. The new route can clear an obstacle without becoming longer.
    fn shortest(&self, a: Point, b: Point) -> Proposal {
        for elbow in elbow_options(a, b) {
            if let Some(edges) = self.test(elbow.points())? {
                return Ok(Some(edges));
            }
        }
        for elbow in elbow_options(a, b) {
            let &[_, mid, _] = elbow.points() else {
                continue;
            };
            let [dx, dy] = [0, 1].map(|k| mid[k] - a[k]);
            let d = dx.abs().max(dy.abs());
            let sign = [dx.signum(), dy.signum()];
            self.e.work.charge_each(15)?;
            let w = self.width;
            let cuts = [d / 2, d / 4, d - d / 4, 2 * w, d - 2 * w];
            for (i, &s) in cuts.iter().enumerate() {
                if s < w || d - s < w || cuts[..i].contains(&s) {
                    continue;
                }
                let p = [0, 1].map(|k| a[k] + s * sign[k]);
                let q = [0, 1].map(|k| b[k] - (d - s) * sign[k]);
                if let Some(edges) = self.test(&[a, p, q, b])? {
                    return Ok(Some(edges));
                }
            }
        }
        Ok(None)
    }

    fn through(&self, a: Point, m: Point, b: Point) -> Proposal {
        for l in elbow_options(a, m) {
            for r in elbow_options(m, b) {
                self.e.work.charge_each(5)?;
                let mut path = [[0; 2]; 5];
                let n = l.points().len();
                path[..n].copy_from_slice(l.points());
                let end = n + r.points().len() - 1;
                path[n..end].copy_from_slice(&r.points()[1..]);
                if let Some(edges) = self.test(&path[..end])? {
                    return Ok(Some(edges));
                }
            }
        }
        Ok(None)
    }
}

// A previous trace may have landed slightly off-center. Reuse that
// endpoint only when its whole cap fits inside the centered plated hole.
// This can remove a short jog made just to hit the mathematical center.
fn old_landing(pad: &crate::model::Pad, old: &[&crate::model::Track], width: i64) -> Point {
    use crate::model::{DrillShape, Shape};
    let c = pad.copper_center();
    let (Shape::Circle { radius_nm }, Some(DrillShape::Circle { diameter_nm })) =
        (&pad.shape, pad.drill)
    else {
        return c;
    };
    if pad.at != c || *radius_nm < diameter_nm / 2 || diameter_nm <= width {
        return c;
    }
    let reach = ((diameter_nm - width) / 2) as u64;
    old.iter()
        .flat_map(|t| [t.start, t.end])
        .map(|p| (length(p, c, true), p))
        .filter(|(d, _)| *d <= reach)
        .min()
        .map_or(c, |(_, p)| p)
}

fn propose(e: &Engine, net: u32, pins: [usize; 2], stop: u64) -> Proposal {
    let [a, b] = pins.map(|n| &e.input.pads[n]);
    if a.drill.is_none() && b.drill.is_none() {
        return Ok(None);
    }
    let mask = |pad| Copper::Pad(pad).layer_mask(e.all_layers_slice());
    let common = mask(a) & mask(b);
    if common == 0 {
        return Ok(None);
    }
    for p in [a, b] {
        for q in p.shape.parts() {
            let visits = match q {
                crate::model::Shape::ConvexPolygon { vertices, .. } => 1 + vertices.len(),
                _ => 1,
            };
            e.work.charge_each(visits as u64)?;
        }
        if !geometry::point_in_pad(p.copper_center(), p) {
            return Ok(None);
        }
    }
    let (x, y) = (a.copper_center(), b.copper_center());
    if x == y {
        return Ok(None);
    }
    let old = e.copper.net_generated_tracks(net);
    let vias = e.copper.net_generated_vias(net);
    e.work.charge_each((4 * old.len() + vias.len()) as u64)?;
    let Some(first) = old.first() else {
        return Ok(None);
    };
    let width = first.width_nm;
    if old.iter().any(|t| t.locked || t.width_nm != width) || vias.iter().any(|v| v.locked) {
        return Ok(None);
    }
    let max_length = old
        .iter()
        .map(|t| length(t.start, t.end, false))
        .sum::<u64>();
    let used = old.iter().fold(0u32, |m, t| {
        m | Copper::Track(t).layer_mask(e.all_layers_slice())
    });
    let mut layers = used & common;
    while layers != 0 && e.work.used() < stop {
        e.work.charge(1)?;
        let layer = layers.trailing_zeros() as usize;
        layers &= layers - 1;
        if !e.layer_policy.track_allowed(net, layer)
            || e.effective_rules
                .track_width_for(net, e.layer_name(layer))?
                != width
        {
            continue;
        }
        let test = Layer {
            e,
            net,
            layer,
            width,
            tracks: old.len(),
            max_length,
            stop,
        };
        if let Some(edges) = test.shortest(x, y)? {
            return Ok(Some(edges));
        }
        if e.work.used() >= stop {
            return Ok(None);
        }
        e.work.charge_each(4 * old.len() as u64)?;
        let u = old_landing(a, &old, width);
        let v = old_landing(b, &old, width);
        if (u, v) != (x, y) && u != v {
            if let Some(edges) = test.shortest(u, v)? {
                return Ok(Some(edges));
            }
        }
        // A legal connector can follow the projection of an old segment
        // endpoint even when all shortest approaches are blocked.
        let mut tried = BTreeSet::new();
        for t in &old {
            for p in [t.start, t.end] {
                if e.work.used() >= stop {
                    return Ok(None);
                }
                e.work.charge(2 + u64::from(old.len().ilog2()))?;
                if p == x || p == y || !tried.insert(p) {
                    continue;
                }
                if let Some(edges) = test.through(x, p, y)? {
                    return Ok(Some(edges));
                }
            }
        }
    }
    Ok(None)
}

pub(super) fn shorten(
    e: &mut Engine,
    pads: &BTreeMap<u32, Vec<usize>>,
    fixed: &BTreeSet<u32>,
    via_nets: &BTreeSet<u32>,
) -> Result<(), Failure> {
    if via_nets.is_empty()
        || e.input
            .routing_options
            .as_ref()
            .is_some_and(|o| o.pair_impedance_ohm.is_some())
    {
        return Ok(());
    }
    // Leave most unused work for validation and subsequent operations.
    // This threshold stops speculative probes. It does not change the
    // work limit or suppress failures from an operation already started.
    let allowance = e.work.remaining() / 8;
    if allowance <= e.copper.generated_item_count() as u64 {
        return Ok(());
    }
    let stop = e.work.used() + allowance;
    for &net in via_nets {
        if e.work.used() >= stop {
            break;
        }
        e.work.charge_each(3)?;
        if net == 0
            || fixed.contains(&net)
            || e.effective_rules.whole_net_length_limit(net).is_some()
        {
            continue;
        }
        let Some(pins) = pads.get(&net) else { continue };
        // Replan only after a committed edit. Each success consumes a via.
        while e.work.used() < stop && e.copper.can_replace_branch(net, &e.work) {
            let (part, edges) = match pins.as_slice() {
                // Replacing an entire path can obstruct plane stitching on inner layers.
                &[a, b] if e.layer_count() <= 2 || !e.has_multilayer_refill => {
                    let Some(edges) = propose(e, net, [a, b], stop)? else {
                        break;
                    };
                    (None, edges)
                }
                pins if pins.len() > 2 => {
                    let Some((part, edges)) = branches::propose(e, net, pins, stop)? else {
                        break;
                    };
                    (Some(part), edges)
                }
                _ => break,
            };
            if e.work.used() >= stop {
                break;
            }
            let result = e.transaction(|tx| {
                let e = &mut *tx.engine;
                if let Some(branch) = part {
                    branch.remove(e, net)?;
                } else {
                    e.copper.remove_net(net, &e.work)?;
                }
                e.insert_edges(net, edges)?;
                if e.components(net)?.len() != 1 {
                    return Err(Failure::new(
                        Status::Unroutable,
                        "plated connection left disconnected copper",
                    ));
                }
                Ok(())
            });
            match result {
                Ok(()) => (),
                Err(TransactionError::Operation(f)) if f.status == Status::Unroutable => break,
                Err(f) => return Err(f.into()),
            }
        }
    }
    Ok(())
}

mod branches;
#[cfg(test)]
mod tests;
