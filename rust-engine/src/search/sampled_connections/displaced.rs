//! Negotiate paths that displace previously generated single-ended copper.
//! A speculative path or a failed victim repair rolls back through the engine
//! transaction. Only a net decrease in required component joins can commit.
use super::{
    connect, terminal_groups, Copper, Engine, Failure, PathEdge, PlacedViaKey, Point, RouteUnitId,
    Status, UnitSpec, ViaKind,
};
use std::collections::BTreeSet;
mod obstacles;
use crate::spatial::SweptAabb;
use std::collections::BTreeMap;
use std::ops::ControlFlow;
fn generated_edges(engine: &Engine, net: u32) -> Result<Vec<PathEdge>, Failure> {
    let tracks = engine.copper.net_generated_tracks(net);
    let vias = engine.copper.net_generated_vias(net);
    let count = tracks.len().saturating_add(vias.len());
    engine.work.search_storage(count)?;
    engine.work.charge(count as u64)?;
    let mut edges = Vec::with_capacity(count);
    let layer = |name: &str| {
        engine.layer_index(name).map(|n| n as u8).ok_or_else(|| {
            Failure::new(
                Status::InternalError,
                "generated copper references an unavailable layer",
            )
        })
    };
    for track in tracks {
        edges.push(PathEdge::Track {
            start: track.start,
            end: track.end,
            layer: layer(&track.layer)?,
        });
    }
    for via in vias {
        edges.push(PathEdge::Via(PlacedViaKey {
            at: via.at,
            start_layer: layer(&via.start_layer)?,
            end_layer: layer(&via.end_layer)?,
            kind: match via.kind {
                ViaKind::Through => 0,
                ViaKind::BlindBuried => 1,
                ViaKind::Micro => 2,
            },
        }));
    }
    Ok(edges)
}
fn conflicts(engine: &Engine, net: u32, path: &[PathEdge]) -> Result<BTreeSet<u32>, Failure> {
    let mut victims = BTreeSet::new();
    for &edge in path {
        let (candidate, other, lo, hi) = match edge {
            PathEdge::Track { start, end, layer } => (start, end, layer, layer),
            PathEdge::Via(v) => (v.at, v.at, v.start_layer, v.end_layer),
        };
        for l in lo..=hi {
            let layer = engine.layer_name(l as usize);
            let w = match edge {
                PathEdge::Track { .. } => engine.effective_rules.track_width_for(net, layer)?,
                _ => {
                    engine
                        .effective_rules
                        .via_dims_for(net, false, engine.all_layers_slice())?
                        .0
                }
            };
            let clr = engine
                .effective_rules
                .max_pair_clearance_nm
                .max(engine.effective_rules.max_hole_clearance_nm);
            let sweep = SweptAabb::swept(candidate, other, w, clr);
            let _ = engine.copper.visit_generated_layer_candidates(
                l as usize,
                sweep,
                Some(net),
                &engine.work,
                |n, t| {
                    let gap = engine
                        .effective_rules
                        .net(net)
                        .clearance_nm
                        .max(engine.effective_rules.net(n).clearance_nm);
                    if crate::geometry::segments_near(
                        candidate,
                        other,
                        t.start,
                        t.end,
                        i128::from(w + t.width_nm + 2 * gap),
                        false,
                    ) {
                        victims.insert(n);
                    }
                    Ok(ControlFlow::Continue(()))
                },
            )?;
            let _ = engine.copper.visit_generated_via_candidates(
                sweep,
                Some(net),
                &engine.work,
                |v, mask| {
                    let gap = engine
                        .effective_rules
                        .net(net)
                        .clearance_nm
                        .max(engine.effective_rules.net(v.net).clearance_nm);
                    if mask & (1 << l) != 0
                        && crate::geometry::segments_near(
                            candidate,
                            other,
                            v.at,
                            v.at,
                            i128::from(w + v.diameter_nm + 2 * gap),
                            false,
                        )
                    {
                        victims.insert(v.net);
                    }
                    Ok(ControlFlow::Continue(()))
                },
            )?;
        }
    }
    Ok(victims)
}
const MAX_DISPLACED_NETS: usize = 6;
struct Proposal {
    net: u32,
    path: Vec<PathEdge>,
    victims: BTreeSet<u32>,
}
fn no_improvement() -> Failure {
    Failure::new(
        Status::Unroutable,
        "local try_exchange did not improve connectivity",
    )
}
fn required_components(engine: &Engine, net: u32) -> Result<usize, Failure> {
    Ok(engine
        .components(net)?
        .iter()
        .filter(|g| {
            g.iter().any(|c| match c {
                Copper::Track(t) => engine.copper.is_input_id(&t.id),
                Copper::Via(v) => engine.copper.is_input_id(&v.id),
                _ => true,
            })
        })
        .count())
}
// Follow blockers at the endpoints of a displaced net. Every recursive
// transaction must restore the anchored connectivity of all of its victims.
fn rescue(
    engine: &mut Engine,
    net: u32,
    active: &BTreeSet<u32>,
    pinned: &BTreeSet<u32>,
    expanded: &mut u64,
    stop: u64,
    salt: u64,
    depth: u8,
    local_plan: bool,
) -> Result<bool, Failure> {
    if *expanded >= stop {
        return Ok(false);
    }
    let old_count = required_components(engine, net)?;
    if old_count < 2 {
        return Ok(false);
    }
    let mut nearby = Vec::new();
    for (n, _, _, _) in obstacles::nearby(engine, net, active)? {
        if n != net && !pinned.contains(&n) && !nearby.contains(&n) {
            nearby.push(n);
        }
        if nearby.len() == 4 {
            break;
        }
    }
    let channels = super::channel_search(engine);
    let groups = super::grouped(engine, net, channels)?;
    let mut candidates = vec![Vec::new()];
    let mut indices = vec![0usize];
    if depth > 0 && local_plan {
        candidates.extend(contact_sets(engine, net, active, pinned, expanded, stop)?);
    }

    for (position, bits) in [1usize, 2, 4, 3, 5, 6, 8, 7].into_iter().enumerate() {
        if bits >= 1 << nearby.len() || depth == 0 {
            continue;
        }
        let subset: Vec<u32> = nearby
            .iter()
            .enumerate()
            .filter_map(|(j, &n)| (bits & (1 << j) != 0).then_some(n))
            .collect();
        if local_plan {
            engine
                .work
                .charge(1 + candidates.len() as u64 * MAX_DISPLACED_NETS as u64)?;
            if candidates
                .iter()
                .any(|set| set.len() == subset.len() && subset.iter().all(|v| set.contains(v)))
            {
                continue;
            }
        }
        candidates.push(subset);
        indices.push(position + 1);
    }

    let count = candidates.len();
    for (i, victims) in candidates.into_iter().enumerate() {
        let k = if local_plan { i } else { indices[i] };
        if *expanded >= stop {
            break;
        }
        let divisor = if local_plan {
            count - k
        } else {
            4usize.saturating_sub(k).max(1)
        };
        let end = stop.min(*expanded + ((stop - *expanded) / divisor as u64).max(24));
        #[cfg(feature = "route-trace")]
        engine
            .work
            .enter("rescue", Some(RouteUnitId::SingleNet(net)), 0, *expanded);
        let trial = engine
            .transaction(|tx| -> Result<(), Failure> {
                let mut old = Vec::new();
                for &v in &victims {
                    old.push((
                        v,
                        required_components(tx.engine, v)?,
                        generated_edges(tx.engine, v)?,
                    ));
                    tx.engine.remove_generated_net(v)?;
                }
                let Some(edges) = connect(
                    tx.engine,
                    net,
                    &groups,
                    expanded,
                    end,
                    salt + k as u64 * 41,
                    k as u64,
                )?
                else {
                    return Err(no_improvement());
                };
                tx.engine.insert_edges(net, edges)?;
                if required_components(tx.engine, net)? >= old_count {
                    return Err(no_improvement());
                }
                for (v, _, edges) in &old {
                    for &edge in edges {
                        if let Err(e) = tx.engine.insert_edges(*v, vec![edge]) {
                            if e.status != Status::Unroutable {
                                return Err(e);
                            }
                            if channels {
                                keep_ends(tx.engine, *v, edge, expanded, end)?;
                            }
                        }
                    }
                }
                let mut fixed = pinned.clone();
                fixed.insert(net);
                fixed.extend(&victims);
                for (v, before, _) in old {
                    loop {
                        let now = required_components(tx.engine, v)?;
                        if now <= before {
                            break;
                        }
                        if !rescue(
                            tx.engine,
                            v,
                            active,
                            &fixed,
                            expanded,
                            stop,
                            salt + 113,
                            depth.saturating_sub(1),
                            local_plan,
                        )? {
                            return Err(no_improvement());
                        }
                    }
                }
                Ok(())
            })
            .map_err(Failure::from);
        #[cfg(feature = "route-trace")]
        engine.work.leave(
            *expanded,
            trial.as_ref().err().map_or(Status::Complete, |e| e.status),
            if trial.is_ok() { "commit" } else { "rollback" },
            None,
        );
        match trial {
            Ok(()) => return Ok(true),
            Err(e) if e.status == Status::Unroutable => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}
fn try_exchange(
    engine: &mut Engine,
    plans: &[&Proposal],
    active: &BTreeSet<u32>,
    expanded: &mut u64,
    stop: u64,
    round: u64,
) -> Result<usize, Failure> {
    let mut victims = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for &candidate in plans {
        victims.extend(conflicts(engine, candidate.net, &candidate.path)?);
        targets.insert(candidate.net);
    }
    if victims.len() > MAX_DISPLACED_NETS
        || !victims.is_disjoint(&targets)
        || !victims.is_subset(active)
    {
        return Ok(0);
    }
    let mut before = BTreeMap::new();
    let mut old = Vec::new();
    for &v in victims.union(&targets) {
        before.insert(v, required_components(engine, v)?);
    }
    for &v in &victims {
        old.push((v, generated_edges(engine, v)?));
    }
    #[cfg(feature = "route-trace")]
    engine.work.enter("exchange", None, 0, *expanded);
    let trial = engine
        .transaction(|tx| -> Result<usize, Failure> {
            for &v in &victims {
                tx.engine.remove_generated_net(v)?;
            }
            for candidate in plans {
                tx.engine
                    .insert_edges(candidate.net, candidate.path.clone())?;
                if required_components(tx.engine, candidate.net)? >= before[&candidate.net] {
                    return Err(no_improvement());
                }
            }
            for (v, edges) in &old {
                for &edge in edges {
                    if let Err(e) = tx.engine.insert_edges(*v, vec![edge]) {
                        if e.status != Status::Unroutable {
                            return Err(e);
                        }
                    }
                }
            }
            let mut step = 0;
            for &(net, _) in &old {
                let mut n = required_components(tx.engine, net)?;
                let end = stop.min(*expanded + tx.engine.surface_search_share.unwrap_or(64));
                while n > before[&net] && *expanded < end {
                    let current = tx.engine.components(net)?.len();
                    let groups = terminal_groups(tx.engine, net)?;
                    let Some(edges) = connect(
                        tx.engine,
                        net,
                        &groups,
                        expanded,
                        end,
                        round * 397 + net as u64 + step,
                        round + step,
                    )?
                    else {
                        break;
                    };
                    match tx.engine.insert_edges(net, edges) {
                        Ok(()) => {}
                        Err(e) if e.status == Status::Unroutable => break,
                        Err(e) => return Err(e),
                    }
                    n = required_components(tx.engine, net)?;
                    step += 1;
                    if tx.engine.components(net)?.len() >= current {
                        break;
                    }
                }
            }
            let mut fixed = victims.clone();
            fixed.extend(&targets);
            let mut after = 0;
            for &v in before.keys() {
                after += required_components(tx.engine, v)?;
            }
            if after >= before.values().sum::<usize>() {
                for &(net, _) in &old {
                    while required_components(tx.engine, net)? > before[&net] {
                        let end =
                            stop.min(*expanded + tx.engine.surface_search_share.unwrap_or(64) * 3);
                        if !rescue(
                            tx.engine,
                            net,
                            active,
                            &fixed,
                            expanded,
                            end,
                            round * 793 + net as u64,
                            2,
                            false,
                        )? {
                            break;
                        }
                    }
                }
            }
            let total = before.values().sum::<usize>();
            let mut after = 0;
            for &v in before.keys() {
                after += required_components(tx.engine, v)?;
            }
            if after >= total {
                return Err(no_improvement());
            }
            Ok(total - after)
        })
        .map_err(Failure::from);
    #[cfg(feature = "route-trace")]
    engine.work.leave(
        *expanded,
        trial.as_ref().err().map_or(Status::Complete, |e| e.status),
        if trial.is_ok() { "commit" } else { "rollback" },
        None,
    );
    match trial {
        Ok(gain) => Ok(gain),
        Err(e) if e.status == Status::Unroutable => Ok(0),
        Err(e) => Err(e),
    }
}
pub(super) fn repair(
    engine: &mut Engine,
    units: &[UnitSpec],
    expanded: &mut u64,
    limit: u64,
    round: u64,
) -> Result<usize, Failure> {
    let mut active: BTreeSet<_> = units
        .iter()
        .filter_map(|u| {
            if let RouteUnitId::SingleNet(n) = u.id {
                u.rippable_by_single.then_some(n)
            } else {
                None
            }
        })
        .collect();
    // Any net depending on a refill can change connectivity after a trace moves.
    // Exclude those nets as repair targets and at every level of displacement.
    if super::channel_search(engine) {
        engine.work.charge(engine.input.zones.len() as u64)?;
        for zone in &engine.input.zones {
            if zone.refillable {
                active.remove(&zone.net);
            }
        }
    }
    let mut terminals = Vec::new();
    let capacity = engine.input.limits.max_search_entries / 16;
    let mut stored_points = 0usize;
    if active.len() > capacity || *expanded >= limit {
        return Ok(0);
    }
    for &net in &active {
        if required_components(engine, net)? > 1 {
            let groups = terminal_groups(engine, net)?;
            for group in &groups {
                stored_points = stored_points.saturating_add(group.len());
            }
            if stored_points > capacity {
                return Ok(0);
            }
            terminals.push((net, groups));
        }
    }
    if terminals.is_empty() {
        return Ok(0);
    }
    let mut options = Vec::new();
    let mut stored_edges = 0usize;
    let states = limit.saturating_sub(*expanded) / 2;
    let per_net = states / (terminals.len() as u64);
    // Retain the real disconnected endpoints. Propose paths with just the
    // original board and protected units present. Roll back every removal.
    #[cfg(feature = "route-trace")]
    engine.work.enter("plan", None, 0, *expanded);
    let plan = engine
        .transaction(|tx| -> Result<(), Failure> {
            for &v in &active {
                tx.engine.remove_generated_net(v)?;
            }
            for (net, groups) in &terminals {
                let end = limit.min(*expanded + per_net);
                for k in 0..3 {
                    let stop = end.min(*expanded + per_net / 3);
                    if stop <= *expanded {
                        break;
                    }
                    if let Some(path) = connect(
                        tx.engine,
                        *net,
                        groups,
                        expanded,
                        stop,
                        round * 971 + *net as u64 * 31 + k * 127,
                        round + k,
                    )? {
                        stored_edges = stored_edges.saturating_add(path.len());
                        if stored_edges > capacity {
                            return Err(no_improvement());
                        }
                        options.push((*net, path));
                    }
                }
            }
            Err(no_improvement())
        })
        .map_err(Failure::from);
    #[cfg(feature = "route-trace")]
    engine.work.leave(
        *expanded,
        plan.as_ref().err().map_or(Status::Complete, |e| e.status),
        if plan.is_ok() { "commit" } else { "rollback" },
        None,
    );
    if let Err(e) = plan {
        if e.status != Status::Unroutable {
            return Err(e);
        }
    }
    let mut proposals = Vec::new();
    for (net, path) in options {
        let victims = conflicts(engine, net, &path)?;
        if victims.len() <= MAX_DISPLACED_NETS && victims.is_subset(&active) {
            proposals.push(Proposal { net, path, victims });
        }
    }
    engine
        .work
        .charge(proposals.len() as u64 * (1 + proposals.len().max(1).ilog2() as u64))?;
    proposals
        .sort_by_key(|candidate| (candidate.victims.len(), candidate.path.len(), candidate.net));
    let mut solved = BTreeSet::new();
    let mut gains = 0;
    for (i, candidate) in proposals.iter().enumerate() {
        if solved.contains(&candidate.net) {
            continue;
        }
        if *expanded >= limit {
            break;
        }
        if !candidate.victims.is_empty() {
            engine
                .work
                .charge((proposals.len() - i) as u64 * MAX_DISPLACED_NETS as u64)?;
            let mate = proposals[i + 1..]
                .iter()
                .filter(|other| {
                    other.net != candidate.net
                        && !solved.contains(&other.net)
                        && !other.victims.contains(&candidate.net)
                        && !candidate.victims.contains(&other.net)
                        && !candidate.victims.is_disjoint(&other.victims)
                })
                .min_by_key(|other| {
                    (
                        other.victims.difference(&candidate.victims).count(),
                        other.path.len(),
                    )
                });
            if let Some(other) = mate {
                let gained =
                    try_exchange(engine, &[candidate, other], &active, expanded, limit, round)?;
                if gained > 0 {
                    gains += gained;
                    solved.extend([candidate.net, other.net]);
                    continue;
                }
            }
        }
        let gained = try_exchange(engine, &[candidate], &active, expanded, limit, round)?;
        if gained > 0 {
            gains += gained;
            solved.insert(candidate.net);
        }
    }

    Ok(gains)
}

// Rank victim subsets that actually overlap a pad's short planar escape
// or the through-via landing at its end. These are hypotheses only.
// The existing transaction must legalize every edge and restore victims.
fn contact_sets(
    engine: &Engine,
    net: u32,
    active: &BTreeSet<u32>,
    pinned: &BTreeSet<u32>,
    expanded: &mut u64,
    stop: u64,
) -> Result<Vec<Vec<u32>>, Failure> {
    let mut choices = Vec::new();
    let last = engine.layer_count() - 1;
    if last == 0 || engine.limits().max_search_entries < 128 {
        return Ok(choices);
    }
    let (diameter, _) =
        match engine
            .effective_rules
            .via_dims_for(net, false, engine.all_layers_slice())
        {
            Ok(dims) => dims,
            Err(e) if e.status == Status::Unroutable => return Ok(choices),
            Err(e) => return Err(e),
        };
    let reach = (diameter + 1) / 2 + engine.effective_rules.net(net).clearance_nm;
    for group in engine.components(net)? {
        engine.work.charge(1)?;
        let [Copper::Pad(p)] = group.as_slice() else {
            continue;
        };
        if p.drill.is_some() {
            continue;
        }
        let mask = Copper::Pad(p).layer_mask(engine.all_layers_slice());
        if !mask.is_power_of_two() {
            continue;
        }
        let face = mask.trailing_zeros() as u8;
        let start = p.copper_center();
        let (lo, hi) = p.copper_bounds();
        let long = usize::from(hi[1] - lo[1] > hi[0] - lo[0]);
        for axis in [long, 1 - long] {
            for sign in [-1, 1] {
                if *expanded >= stop || choices.len() >= 6 {
                    return Ok(choices);
                }
                *expanded += 1;
                let mut at = start;
                at[axis] = if sign > 0 {
                    hi[axis] + reach
                } else {
                    lo[axis] - reach
                };
                let track = super::track(start, at, face);
                let via = PathEdge::Via(PlacedViaKey {
                    at,
                    start_layer: 0,
                    end_layer: last as u8,
                    kind: 0,
                });
                for path in [&[track, via][..], &[track][..]] {
                    let clash = conflicts(engine, net, path)?;
                    engine.work.charge(
                        1 + clash.len() as u64 * (3 + active.len().max(1).ilog2() as u64),
                    )?;
                    if clash.is_empty()
                        || clash.len() > MAX_DISPLACED_NETS
                        || !clash.is_disjoint(pinned)
                        || !clash.is_subset(active)
                    {
                        continue;
                    }
                    let set: Vec<_> = clash.into_iter().collect();
                    engine
                        .work
                        .charge(1 + choices.len() as u64 * MAX_DISPLACED_NETS as u64)?;
                    if !choices.contains(&set) {
                        choices.push(set);
                    }
                }
            }
        }
    }
    Ok(choices)
}

pub(super) fn local(
    engine: &mut Engine,
    units: &[UnitSpec],
    expanded: &mut u64,
    limit: u64,
    round: u64,
) -> Result<(), Failure> {
    if *expanded >= limit || units.len() > engine.limits().max_search_entries / 16 {
        return Ok(());
    }
    let log = 1 + units.len().max(1).ilog2() as u64;
    engine
        .work
        .charge((units.len() as u64 + engine.input.zones.len() as u64) * log)?;
    let mut active: BTreeSet<_> = units
        .iter()
        .filter_map(|u| match u.id {
            RouteUnitId::SingleNet(n) if u.rippable_by_single => Some(n),
            _ => None,
        })
        .collect();
    for zone in &engine.input.zones {
        if zone.refillable {
            active.remove(&zone.net);
        }
    }
    let mut pending = Vec::new();
    for &net in &active {
        let count = required_components(engine, net)?;
        if count > 1 {
            pending.push((count, net));
        }
    }
    engine.work.charge(pending.len() as u64 * log)?;
    pending.sort_unstable();
    let mut left = pending.len() as u64;
    for (_, net) in pending {
        if *expanded >= limit {
            break;
        }
        let end = *expanded + (limit - *expanded) / left;
        left -= 1;
        let pinned = BTreeSet::new();
        let salt = round * 127 + net as u64 * 271;
        rescue(engine, net, &active, &pinned, expanded, end, salt, 2, true)?;
    }
    Ok(())
}

// Keep only legal remainders from a generated edge that an exchange cut.
// Probe from either endpoint with a bounded binary search. Rounded sample
// points propose new copper and must go through ordinary insertion checks.
fn keep_ends(
    engine: &mut Engine,
    net: u32,
    edge: PathEdge,
    expanded: &mut u64,
    stop: u64,
) -> Result<(), Failure> {
    let PathEdge::Track { start, end, layer } = edge else {
        return Ok(());
    };
    let width = engine
        .effective_rules
        .track_width_for(net, engine.layer_name(layer as usize))?;
    let step = (width + engine.effective_rules.net(net).clearance_nm).max(1);
    let span = (start[0] - end[0]).abs().max((start[1] - end[1]).abs());
    if span < step {
        return Ok(());
    }
    let parts = (span / (step / 2).max(1)).clamp(2, 32);
    for (a, b) in [(start, end), (end, start)] {
        let point = |k: i64| std::array::from_fn(|t| a[t] + (b[t] - a[t]) * k / parts);
        let (mut lo, mut hi) = (0, parts);
        while hi > lo + 1 && *expanded < stop {
            let mid = (lo + hi) / 2;
            *expanded += 1;
            if engine.legal_edge_on(net, layer as usize, a, point(mid))? {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        if lo > 0 && span * lo >= width * parts {
            if let Err(e) = engine.insert_edges(net, vec![super::track(a, point(lo), layer)]) {
                if e.status != Status::Unroutable {
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}
pub(super) fn planar_pass(
    engine: &mut Engine,
    units: &[UnitSpec],
    expanded: &mut u64,
    limit: u64,
) -> Result<(), Failure> {
    use super::super::sampling::signal_scan;
    let mut pending = Vec::new();
    if units.len() > engine.limits().max_search_entries / 32 {
        return Ok(());
    }
    for u in units {
        engine.work.charge(1)?;
        let RouteUnitId::SingleNet(net) = u.id else {
            continue;
        };
        if !u.rippable_by_single || engine.copper.has_generated_for_net(net) {
            continue;
        }
        let groups = engine.components(net)?;
        if groups.len() != 2 {
            continue;
        }
        let ([Copper::Pad(x)], [Copper::Pad(y)]) = (groups[0].as_slice(), groups[1].as_slice())
        else {
            continue;
        };
        let (x, y) = if x.drill.is_some() { (y, x) } else { (x, y) };
        let mask = Copper::Pad(x).layer_mask(engine.all_layers_slice())
            & Copper::Pad(y).layer_mask(engine.all_layers_slice());
        if !mask.is_power_of_two() || x.drill.is_some() {
            continue;
        }
        let l = mask.trailing_zeros() as usize;
        let (a, b) = (x.copper_center(), y.copper_center());
        if !super::super::allowed_track_layers(engine, net)?[l]
            || !crate::geometry::point_in_pad(a, x)
            || !crate::geometry::point_in_pad(b, y)
        {
            continue;
        }
        pending.push((net, l, a, b));
    }
    let mut left = pending.len() as u64;
    for (net, l, a, b) in pending {
        if *expanded >= limit {
            break;
        }
        let end = *expanded + (limit - *expanded) / left;
        left -= 1;
        let path = signal_scan::planar(
            engine,
            net,
            l,
            a,
            b,
            expanded,
            end,
            signal_scan::Planar::Surface,
        )?;
        let mut accepted = false;
        if let Some(edges) = path {
            let result = engine
                .transaction(|tx| -> Result<(), Failure> {
                    tx.engine.insert_edges(net, edges)?;
                    if required_components(tx.engine, net)? != 1 {
                        return Err(no_improvement());
                    }
                    Ok(())
                })
                .map_err(Failure::from);
            match result {
                Ok(()) => accepted = true,
                Err(e) if e.status == Status::Unroutable => {}
                Err(e) => return Err(e),
            }
        }
        if accepted {
            let stop = end.min(*expanded + 256);
            let mut nets = BTreeSet::new();
            for z in &engine.input.zones {
                engine
                    .work
                    .charge((units.len() + z.layer_fills.len() + 1) as u64)?;
                if z.filled
                    && z.refillable
                    && z.layer_fills.len() > 1
                    && z.layer_fills
                        .iter()
                        .any(|fill| engine.layer_index(&fill.layer) == Some(l))
                    && units
                        .iter()
                        .any(|u| u.id == RouteUnitId::SingleNet(z.net) && u.rippable_by_single)
                {
                    nets.insert(z.net);
                }
            }
            for z in nets {
                signal_scan::islands(engine, z, l, expanded, stop)?;
            }
        }
    }
    Ok(())
}

mod shift;
pub(super) use shift::solve as shove;

// Preserve connectivity among all anchors, including all input tracks and vias.
// Consider generated copper only, ignoring zone-owned nets and constrained units.
pub(super) fn pare(
    e: &mut Engine,
    units: &[UnitSpec],
    exp: &mut u64,
    limit: u64,
) -> Result<(), Failure> {
    for u in units {
        if *exp >= limit || e.work.remaining() < 3_000_000 {
            return Ok(());
        }
        e.work.charge(1 + e.input.zones.len() as u64)?;
        let RouteUnitId::SingleNet(net) = u.id else {
            continue;
        };
        if !u.rippable_by_single
            || !e.copper.has_generated_for_net(net)
            || e.input.zones.iter().any(|z| z.net == net)
        {
            continue;
        }
        let edges = generated_edges(e, net)?;
        let count = edges.len();
        let mut parts: Vec<Copper<'_>> = e
            .copper
            .net_generated_tracks(net)
            .into_iter()
            .map(Copper::Track)
            .collect();
        parts.extend(
            e.copper
                .net_generated_vias(net)
                .into_iter()
                .map(Copper::Via),
        );
        let groups = e.components(net)?;
        for p in groups.into_iter().flatten() {
            e.work.charge(1)?;
            match p {
                Copper::Track(t) if !e.copper.is_input_id(&t.id) => {}
                Copper::Via(v) if !e.copper.is_input_id(&v.id) => {}
                _ => parts.push(p),
            }
        }
        let n = parts.len();
        if count == n
            || n > 256
            || count as u64 > limit - *exp
            || n * n + 8 * n > e.limits().max_search_entries
        {
            continue;
        }
        e.work.search_storage(n * n + 8 * n)?;
        let mut adjacent = vec![Vec::new(); n];
        for i in 0..n {
            for j in 0..i {
                let (a, b) = (parts[i], parts[j]);
                let cost = |c| match c {
                    Copper::Pad(p) => 1 + p.shape.parts().len() as u64,
                    _ => 1,
                };
                e.work.charge(cost(a) * cost(b))?;
                if a.touches(b, e.all_layers_slice(), |x, y| {
                    e.copper.is_input_id(x) && e.copper.is_input_id(y)
                }) {
                    adjacent[i].push(j);
                    adjacent[j].push(i);
                }
            }
        }
        let mut take = vec![true; n];
        for k in 0..count {
            *exp += 1;
            e.work.charge(n as u64)?;
            take[k] = false;
            let mut seen = vec![false; n];
            seen[count] = true;
            let mut stack = vec![count];
            while let Some(i) = stack.pop() {
                e.work.charge(1 + adjacent[i].len() as u64)?;
                for &j in &adjacent[i] {
                    if take[j] && !seen[j] {
                        seen[j] = true;
                        stack.push(j);
                    }
                }
            }
            if seen[count..].contains(&false) {
                take[k] = true;
            }
        }
        if !take.contains(&false) {
            crop(e, net, exp, limit)?;
            continue;
        }
        let keep: Vec<_> = edges
            .into_iter()
            .zip(take)
            .filter_map(|(x, k)| k.then_some(x))
            .collect();
        let res = e
            .transaction(|tx| -> Result<(), Failure> {
                tx.engine.remove_generated_net(net)?;
                tx.engine.insert_edges(net, keep)?;
                if tx.engine.components(net)?.len() != 1 {
                    return Err(no_improvement());
                }
                Ok(())
            })
            .map_err(Failure::from);
        match res {
            Ok(()) => {}
            Err(err) if err.status == Status::Unroutable => {}
            Err(err) => return Err(err),
        }
        crop(e, net, exp, limit)?;
    }
    Ok(())
}

// Removing a redundant branch can leave an overhang past its last contact.
// End each free overhang at the closest retained landing on the original run.
fn foot(p: Point, a: Point, b: Point) -> Option<Point> {
    let v = [i128::from(b[0] - a[0]), i128::from(b[1] - a[1])];
    let den = v[0] * v[0] + v[1] * v[1];
    let dot = i128::from(p[0] - a[0]) * v[0] + i128::from(p[1] - a[1]) * v[1];
    if dot <= 0 || dot >= den {
        return None;
    }
    Some(std::array::from_fn(|k| {
        a[k] + ((v[k] * dot + v[k].signum() * (den / 2)) / den) as i64
    }))
}
fn crop(e: &mut Engine, net: u32, exp: &mut u64, stop: u64) -> Result<(), Failure> {
    let edges = generated_edges(e, net)?;
    for edge in edges {
        let PathEdge::Track {
            start: mut a,
            end: mut b,
            layer: l,
        } = edge
        else {
            continue;
        };
        let lname = e.layer_name(l as usize).to_string();
        for side in 0..2 {
            if *exp >= stop {
                return Ok(());
            }
            let (from, to) = if side == 0 { (a, b) } else { (b, a) };
            let groups = e.components(net)?;
            if groups.len() != 1 {
                return Ok(());
            }
            let mut choice = None;
            let mut anchored = false;
            let mut propose = |p: Point| {
                if let Some(q) = foot(p, from, to) {
                    if from == q || to == q {
                        return;
                    }
                    let dist = (from[0] - q[0]).abs() + (from[1] - q[1]).abs();
                    choice = Some(choice.map_or((dist, q), |old: (i64, Point)| old.min((dist, q))));
                }
            };
            let track = groups[0].iter().find_map(|c| match c {
                Copper::Track(t)
                    if t.start == a
                        && t.end == b
                        && t.layer == lname
                        && !e.copper.is_input_id(&t.id) =>
                {
                    Some(*t)
                }
                _ => None,
            });
            e.work.charge(groups[0].len() as u64)?;
            let Some(t) = track else {
                break;
            };
            for &c in &groups[0] {
                e.work.charge(
                    1 + match c {
                        Copper::Pad(p) => p.shape.parts().len() as u64,
                        _ => 1,
                    },
                )?;
                if !Copper::Track(t).touches(c, e.all_layers_slice(), |_, _| false) {
                    continue;
                }
                match c {
                    Copper::Track(other) if other.id != t.id => {
                        anchored |= crate::geometry::point_near_segment(
                            from,
                            other.start,
                            other.end,
                            i128::from(other.width_nm),
                            true,
                        );
                        for p in [other.start, other.end] {
                            if crate::geometry::point_near_segment(
                                p,
                                a,
                                b,
                                i128::from(t.width_nm),
                                true,
                            ) {
                                propose(p);
                            }
                        }
                    }
                    Copper::Via(v) => {
                        anchored |= crate::geometry::point_near_segment(
                            from,
                            v.at,
                            v.at,
                            i128::from(v.diameter_nm),
                            true,
                        );
                        propose(v.at);
                    }
                    Copper::Pad(p) => {
                        anchored |= crate::geometry::point_in_pad(from, p);
                        propose(p.copper_center());
                    }
                    _ => {}
                }
                if anchored {
                    break;
                }
            }
            if anchored {
                continue;
            }
            let Some((_, q)) = choice else {
                continue;
            };
            let (x, y) = if side == 0 { (q, b) } else { (a, q) };
            *exp += 1;
            let res = e
                .transaction(|tx| -> Result<(), Failure> {
                    if !tx
                        .engine
                        .copper
                        .remove_one_track(net, &lname, a, b, &tx.engine.work)?
                    {
                        return Err(no_improvement());
                    }
                    tx.engine.insert_edges(
                        net,
                        vec![PathEdge::Track {
                            start: x,
                            end: y,
                            layer: l,
                        }],
                    )?;
                    if tx.engine.components(net)?.len() != 1 {
                        return Err(no_improvement());
                    }
                    Ok(())
                })
                .map_err(Failure::from);
            match res {
                Ok(()) => {
                    a = x;
                    b = y;
                }
                Err(err) if err.status == Status::Unroutable => {}
                Err(err) => return Err(err),
            }
        }
    }
    Ok(())
}
