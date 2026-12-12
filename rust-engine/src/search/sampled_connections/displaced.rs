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
    let groups = terminal_groups(engine, net)?;
    for (k, subset) in [0, 1, 2, 4, 3, 5, 6, 8, 7].iter().enumerate() {
        if *expanded >= stop {
            break;
        }
        if *subset >= 1 << nearby.len() || (depth == 0 && *subset != 0) {
            continue;
        }
        let victims: Vec<_> = nearby
            .iter()
            .enumerate()
            .filter_map(|(i, &n)| (subset & (1 << i) != 0).then_some(n))
            .collect();
        let end = stop.min(
            *expanded + ((stop - *expanded) / (4usize.saturating_sub(k).max(1) as u64)).max(24),
        );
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
                        }
                    }
                }
                let mut fixed = pinned.clone();
                fixed.insert(net);
                fixed.extend(&victims);
                for (v, before, _) in old {
                    while required_components(tx.engine, v)? > before {
                        if !rescue(
                            tx.engine,
                            v,
                            active,
                            &fixed,
                            expanded,
                            stop,
                            salt + 113,
                            depth.saturating_sub(1),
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
    let active: BTreeSet<_> = units
        .iter()
        .filter_map(|u| {
            if let RouteUnitId::SingleNet(n) = u.id {
                u.rippable_by_single.then_some(n)
            } else {
                None
            }
        })
        .collect();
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
