//! Remove a generated layer change whose return path closes a redundant loop.
//! Keep the original layout unless all terminals and retained conductors stay
//! connected and each surviving junction still supports its incident ends.
use crate::{
    components::Copper,
    geometry,
    model::{Failure, Point, Shape, Status, Track, ViaKind},
    Engine, TransactionError,
};
use std::collections::{BTreeMap, BTreeSet};

fn bit(index: usize) -> u128 {
    1u128 << index
}

fn take(set: &mut u128) -> usize {
    let index = set.trailing_zeros() as usize;
    *set &= *set - 1;
    index
}

// The contact matrix is bounded to one mask per object. Decline a larger
// net without changing the normal routing or storage limits.
struct Contacts<'a> {
    items: Vec<Copper<'a>>,
    neighbors: Vec<u128>,
    tracks: usize,
    metal: usize,
}

fn connected(neighbors: &[u128], live: u128) -> bool {
    if live == 0 {
        return false;
    }
    let mut queue = bit(live.trailing_zeros() as usize);
    let mut seen = queue;
    while queue != 0 {
        let adjacent = neighbors[take(&mut queue)] & live & !seen;
        seen |= adjacent;
        queue |= adjacent;
    }
    seen == live
}

impl Contacts<'_> {
    fn anchored(&self, point: Point, mut adjacent: u128) -> bool {
        while adjacent != 0 {
            let supports = match self.items[take(&mut adjacent)] {
                Copper::Track(t) => geometry::point_near_segment(point, t.start, t.end, 0, true),
                Copper::Via(v) => point == v.at,
                Copper::Pad(p) => geometry::point_in_pad(point, p),
                _ => false,
            };
            if supports {
                return true;
            }
        }
        false
    }

    fn crosses_layers(&self, mut adjacent: u128) -> bool {
        let mut first = None;
        while adjacent != 0 {
            if let Copper::Track(t) = self.items[take(&mut adjacent)] {
                if first.is_some_and(|l| l != t.layer.as_str()) {
                    return true;
                }
                first = Some(t.layer.as_str());
            }
        }
        false
    }

    fn supported(&self, mut touched: u128, live: u128) -> bool {
        touched &= live;
        while touched != 0 {
            let i = take(&mut touched);
            let remaining = self.neighbors[i] & live;
            match self.items[i] {
                Copper::Track(t)
                    if !self.anchored(t.start, remaining) || !self.anchored(t.end, remaining) =>
                {
                    return false
                }
                Copper::Via(_) if !self.crosses_layers(remaining) => return false,
                _ => (),
            }
        }
        true
    }

    // Peel only tracks incident to this cut. All their surviving neighbors
    // must already touch one another. No terminal or other via can be peeled.
    fn without_via(&self, live: u128, via: usize) -> Option<u128> {
        // Only a layer change can close an interlayer return path.
        if !self.crosses_layers(self.neighbors[via] & live) {
            return None;
        }
        let mut keep = live & !bit(via);
        if !connected(&self.neighbors, keep) {
            return None;
        }
        let mut touched = self.neighbors[via] & keep;
        let mut pending = touched;
        while pending != 0 {
            let k = take(&mut pending);
            if k >= self.tracks {
                continue;
            }
            let adjacent = self.neighbors[k] & keep;
            let mut test = adjacent;
            let mut clique = true;
            while test != 0 {
                let i = take(&mut test);
                if test & !self.neighbors[i] != 0 {
                    clique = false;
                    break;
                }
            }
            if clique {
                keep &= !bit(k);
                pending |= adjacent;
                touched |= adjacent;
            }
        }
        (self.supported(touched, keep) && connected(&self.neighbors, keep)).then_some(keep)
    }
}

struct Cut {
    tracks: Vec<Track>,
    vias: Vec<String>,
}

impl Cut {
    fn apply(self, e: &mut Engine, net: u32) -> Result<(), Failure> {
        for id in self.vias {
            if !e.copper.remove_one_via(net, &id, &e.work)? {
                return Err(Failure::new(
                    Status::InternalError,
                    "missing generated loop via",
                ));
            }
        }
        for t in self.tracks {
            if !e
                .copper
                .remove_one_track(net, &t.layer, t.start, t.end, &e.work)?
            {
                return Err(Failure::new(
                    Status::InternalError,
                    "missing generated loop track",
                ));
            }
        }
        if e.components(net)?.len() != 1 {
            return Err(Failure::new(
                Status::Unroutable,
                "loop removal separated copper",
            ));
        }
        Ok(())
    }
}

// Charge the search for a proof separately from the ordinary transactional
// removal and component checks. Reaching this local stop simply declines a
// new proposal. Errors from the enclosing work budget always propagate.
fn reserve(e: &Engine, stop: u64, units: u64) -> Result<bool, Failure> {
    if units > stop.saturating_sub(e.work.used()) {
        return Ok(false);
    }
    e.work.charge_each(units)?;
    Ok(true)
}

fn propose(e: &Engine, net: u32, pins: &[usize], stop: u64) -> Result<Option<Cut>, Failure> {
    let (tracks, holes) = e.copper.generated_counts(net);
    let metal = tracks + holes;
    let n = metal + pins.len();
    if n > u128::BITS as usize
        || n * 6 > e.limits().max_search_entries
        || !reserve(e, stop, metal as u64)?
    {
        return Ok(None);
    }
    let traces = e.copper.net_generated_tracks(net);
    let vias = e.copper.net_generated_vias(net);
    if traces
        .iter()
        .any(|t| t.locked || t.width_nm != traces[0].width_nm)
        || vias.iter().any(|v| v.locked || v.kind != ViaKind::Through)
    {
        return Ok(None);
    }
    if !reserve(e, stop, (4 * n) as u64)? {
        return Ok(None);
    }
    let mut items = Vec::with_capacity(n);
    items.extend(traces.into_iter().map(Copper::Track));
    items.extend(vias.into_iter().map(Copper::Via));
    items.extend(pins.iter().map(|&i| Copper::Pad(&e.input.pads[i])));
    let mut neighbors = vec![0u128; n];
    let mut costs = vec![1u64; n];
    for i in metal..n {
        if let Copper::Pad(pad) = items[i] {
            for part in pad.shape.parts() {
                let units = 1 + match part {
                    Shape::ConvexPolygon { vertices, .. } => vertices.len() as u64,
                    _ => 0,
                };
                if !reserve(e, stop, units)? {
                    return Ok(None);
                }
                costs[i] += units;
            }
        }
    }
    // Leave out pad-to-pad links and jumper equivalences. This proof relies
    // only on durable landings of the generated copper.
    let mut probe = (4 * n) as u64;
    for i in 0..metal {
        for j in i + 1..n {
            if !reserve(e, stop, costs[j])? {
                return Ok(None);
            }
            if !items[i].touches(items[j], e.all_layers_slice(), |_, _| false) {
                continue;
            }
            neighbors[i] |= bit(j);
            neighbors[j] |= bit(i);
            probe += 2 * (costs[i] + costs[j]);
        }
    }
    // Each popped neighbor can put another item back on the queue only
    // when it is peeled, at most once per incident edge. Count a full
    // adjacency scan for every such visit and each endpoint test.
    for row in &neighbors {
        probe += (1 + u64::from(row.count_ones())).pow(2);
    }
    let graph = Contacts {
        items,
        neighbors,
        tracks,
        metal,
    };
    let all = u128::MAX >> (u128::BITS - n as u32);
    if !reserve(e, stop, n as u64)? || !connected(&graph.neighbors, all) {
        return Ok(None);
    }
    let mut live = all;
    for via in (graph.tracks..graph.metal).rev() {
        if !reserve(e, stop, probe)? {
            break;
        }
        if let Some(keep) = graph.without_via(live, via) {
            live = keep;
        }
    }
    if live == all || !reserve(e, stop, n as u64)? {
        return Ok(None);
    }
    // Native connectivity can also notice a glancing contact between the
    // deleted and retained copper. It cannot prove a landing, but any
    // surviving ends there need the same independent support as above.
    let mut grazed = 0;
    let mut changed = all & !live;
    while changed != 0 {
        let i = take(&mut changed);
        let mut check = live & !graph.neighbors[i];
        while check != 0 {
            let j = take(&mut check);
            if !reserve(e, stop, costs[j])? {
                return Ok(None);
            }
            if graph.items[i].touches(graph.items[j], e.all_layers_slice(), |_, _| true) {
                grazed |= bit(j);
            }
        }
    }
    if grazed != 0 && (!reserve(e, stop, probe)? || !graph.supported(grazed, live)) {
        return Ok(None);
    }
    let mut cut = Cut {
        tracks: vec![],
        vias: vec![],
    };
    let mut removed = all & !live;
    while removed != 0 {
        match graph.items[take(&mut removed)] {
            Copper::Track(t) => cut.tracks.push(t.clone()),
            Copper::Via(v) => cut.vias.push(v.id.clone()),
            _ => unreachable!("a detour can remove only generated tracks and vias"),
        }
    }
    Ok(Some(cut))
}

pub(super) fn shorten(
    e: &mut Engine,
    pads: &BTreeMap<u32, Vec<usize>>,
    fixed: &BTreeSet<u32>,
    via_nets: &BTreeSet<u32>,
) -> Result<(), Failure> {
    if (e.layer_count() > 2 && e.has_multilayer_refill)
        || e.input
            .routing_options
            .as_ref()
            .is_some_and(|o| o.pair_impedance_ohm.is_some())
    {
        return Ok(());
    }
    let stop = e.work.used() + e.work.remaining() / 8;
    for &net in via_nets {
        if !reserve(e, stop, 4)? {
            break;
        }
        if net == 0
            || fixed.contains(&net)
            || e.effective_rules.whole_net_length_limit(net).is_some()
            || !e.copper.can_replace_branch(net, &e.work)
        {
            continue;
        }
        let Some(pins) = pads.get(&net) else { continue };
        if pins.len() < 2 || pins.len() >= u128::BITS as usize {
            continue;
        }
        let Some(edit) = propose(e, net, pins, stop)? else {
            continue;
        };
        match e.transaction(|tx| edit.apply(tx.engine, net)) {
            Ok(()) => (),
            Err(TransactionError::Operation(f)) if f.status == Status::Unroutable => (),
            Err(other) => return Err(other.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
