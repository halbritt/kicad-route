use super::*;
use crate::spatial::SweptAabb;
use std::collections::BTreeMap;
use std::ops::ControlFlow;
fn copper(engine: &Engine, net: u32) -> Result<Vec<PathEdge>, Failure> {
    let mut edges = Vec::new();
    for t in engine.copper.net_generated_tracks(net) {
        edges.push(PathEdge::Track {
            start: t.start,
            end: t.end,
            layer: engine.layer_index(&t.layer).unwrap() as u8,
        });
    }
    for v in engine.copper.net_generated_vias(net) {
        edges.push(PathEdge::Via(PlacedViaKey {
            at: v.at,
            start_layer: 0,
            end_layer: (engine.layer_count() - 1) as u8,
            kind: 0,
        }));
    }
    engine.work.charge(edges.len() as u64)?;
    Ok(edges)
}
fn conflicts(engine: &Engine, net: u32, path: &[PathEdge]) -> Result<BTreeSet<u32>, Failure> {
    let mut victims = BTreeSet::new();
    for &edge in path {
        let (p, q, lo, hi) = match edge {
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
            let sweep = SweptAabb::swept(p, q, w, clr);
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
                        p,
                        q,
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
                            p,
                            q,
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
struct Proposal {
    net: u32,
    path: Vec<PathEdge>,
    victims: BTreeSet<u32>,
}
fn pass_miss() -> Failure {
    Failure::new(
        Status::Unroutable,
        "local repack did not improve connectivity",
    )
}
fn counts(engine: &Engine, net: u32) -> Result<usize, Failure> {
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
    exp: &mut u64,
    stop: u64,
    salt: u64,
    depth: u8,
) -> Result<bool, Failure> {
    if *exp >= stop {
        return Ok(false);
    }
    let old_count = counts(engine, net)?;
    if old_count < 2 {
        return Ok(false);
    }
    let mut nearby = Vec::new();
    for (n, _, _, _) in displace::nearby(engine, net, active)? {
        if n != net && !pinned.contains(&n) && !nearby.contains(&n) {
            nearby.push(n);
        }
        if nearby.len() == 4 {
            break;
        }
    }
    let groups = roots(engine, net)?;
    for (k, subset) in [0, 1, 2, 4, 3, 5, 6, 8, 7].iter().enumerate() {
        if *exp >= stop {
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
        let end =
            stop.min(*exp + ((stop - *exp) / (4usize.saturating_sub(k).max(1) as u64)).max(24));
        let trial = engine
            .transaction(|tx| -> Result<(), Failure> {
                let mut old = Vec::new();
                for &v in &victims {
                    old.push((v, counts(tx.engine, v)?, copper(tx.engine, v)?));
                    tx.engine.remove_generated_net(v)?;
                }
                let Some(edges) = connect(
                    tx.engine,
                    net,
                    &groups,
                    exp,
                    end,
                    salt + k as u64 * 41,
                    k as u64,
                )?
                else {
                    return Err(pass_miss());
                };
                tx.engine.insert_edges(net, edges)?;
                if counts(tx.engine, net)? >= old_count {
                    return Err(pass_miss());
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
                    while counts(tx.engine, v)? > before {
                        if !rescue(
                            tx.engine,
                            v,
                            active,
                            &fixed,
                            exp,
                            stop,
                            salt + 113,
                            depth.saturating_sub(1),
                        )? {
                            return Err(pass_miss());
                        }
                    }
                }
                Ok(())
            })
            .map_err(Failure::from);
        match trial {
            Ok(()) => return Ok(true),
            Err(e) if e.status == Status::Unroutable => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}
fn repack(
    engine: &mut Engine,
    plans: &[&Proposal],
    active: &BTreeSet<u32>,
    exp: &mut u64,
    stop: u64,
    round: u64,
) -> Result<usize, Failure> {
    let mut victims = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for &p in plans {
        victims.extend(conflicts(engine, p.net, &p.path)?);
        targets.insert(p.net);
    }
    if victims.len() > 6 || !victims.is_disjoint(&targets) || !victims.is_subset(active) {
        return Ok(0);
    }
    let mut before = BTreeMap::new();
    let mut old = Vec::new();
    for &v in victims.union(&targets) {
        before.insert(v, counts(engine, v)?);
    }
    for &v in &victims {
        old.push((v, copper(engine, v)?));
    }
    let trial = engine
        .transaction(|tx| -> Result<usize, Failure> {
            for &v in &victims {
                tx.engine.remove_generated_net(v)?;
            }
            for p in plans {
                tx.engine.insert_edges(p.net, p.path.clone())?;
                if counts(tx.engine, p.net)? >= before[&p.net] {
                    return Err(pass_miss());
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
                let mut n = counts(tx.engine, net)?;
                let end = stop.min(*exp + tx.engine.surface_search_share.unwrap_or(64));
                while n > before[&net] && *exp < end {
                    let current = tx.engine.components(net)?.len();
                    let groups = roots(tx.engine, net)?;
                    let Some(edges) = connect(
                        tx.engine,
                        net,
                        &groups,
                        exp,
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
                    n = counts(tx.engine, net)?;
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
                after += counts(tx.engine, v)?;
            }
            if after >= before.values().sum::<usize>() {
                for &(net, _) in &old {
                    while counts(tx.engine, net)? > before[&net] {
                        let end = stop.min(*exp + tx.engine.surface_search_share.unwrap_or(64) * 3);
                        if !rescue(
                            tx.engine,
                            net,
                            active,
                            &fixed,
                            exp,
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
                after += counts(tx.engine, v)?;
            }
            if after >= total {
                return Err(pass_miss());
            }
            Ok(total - after)
        })
        .map_err(Failure::from);
    match trial {
        Ok(gain) => Ok(gain),
        Err(e) if e.status == Status::Unroutable => Ok(0),
        Err(e) => Err(e),
    }
}
// Keep just the crossing on the candidate receiver path while finding a new
// donor topology. Roll back the temporary reservation, retain the donor route
// and then solve the receiver against the repaired donor.
fn joint_corridor(
    engine: &mut Engine,
    plan: &Proposal,
    expanded: &mut u64,
    limit: u64,
    round: u64,
) -> Result<usize, Failure> {
    let current = conflicts(engine, plan.net, &plan.path)?;
    if current.len() != 1 || *expanded >= limit {
        return Ok(0);
    }
    let donor = *current.first().unwrap();
    let donor_before = counts(engine, donor)?;
    let receiver_before = counts(engine, plan.net)?;
    if receiver_before < 2 {
        return Ok(0);
    }
    let old = copper(engine, donor)?;
    let crossing = plan
        .path
        .iter()
        .copied()
        .find_map(|edge| match conflicts(engine, plan.net, &[edge]) {
            Ok(set) if set.contains(&donor) => Some(Ok(edge)),
            Ok(_) => None,
            Err(err) => Some(Err(err)),
        })
        .transpose()?;
    let Some(crossing) = crossing else {
        return Ok(0);
    };
    let share = engine.surface_search_share.unwrap_or(64);
    let mut repaired = None;
    let donor_search = engine
        .transaction(|tx| -> Result<(), Failure> {
            tx.engine.remove_generated_net(donor)?;
            tx.engine.insert_edges(plan.net, vec![crossing])?;
            for &edge in &old {
                if let Err(err) = tx.engine.insert_edges(donor, vec![edge]) {
                    if err.status != Status::Unroutable {
                        return Err(err);
                    }
                }
            }
            let end = limit.min(*expanded + share * 2);
            while counts(tx.engine, donor)? > donor_before && *expanded < end {
                if !displace::join(
                    tx.engine,
                    donor,
                    expanded,
                    end,
                    round * 751 + donor as u64,
                    round,
                )? {
                    break;
                }
            }
            if counts(tx.engine, donor)? <= donor_before {
                repaired = Some(copper(tx.engine, donor)?);
            }
            Err(pass_miss()) // Always discard the speculative reservation.
        })
        .map_err(Failure::from);
    if let Err(err) = donor_search {
        if err.status != Status::Unroutable {
            return Err(err);
        }
    }
    let Some(repaired) = repaired else {
        return Ok(0);
    };
    let trial = engine
        .transaction(|tx| -> Result<(), Failure> {
            tx.engine.remove_generated_net(donor)?;
            for edge in repaired {
                tx.engine.insert_edges(donor, vec![edge])?;
            }
            if counts(tx.engine, donor)? > donor_before {
                return Err(pass_miss());
            }
            if let Err(err) = tx.engine.insert_edges(plan.net, plan.path.clone()) {
                if err.status != Status::Unroutable {
                    return Err(err);
                }
                let end = limit.min(*expanded + share * 2);
                if !displace::join(
                    tx.engine,
                    plan.net,
                    expanded,
                    end,
                    round * 307 + plan.net as u64,
                    round,
                )? {
                    return Err(pass_miss());
                }
            }
            if counts(tx.engine, plan.net)? >= receiver_before {
                return Err(pass_miss());
            }
            Ok(())
        })
        .map_err(Failure::from);
    match trial {
        Ok(()) => Ok(1),
        Err(err) if err.status == Status::Unroutable => Ok(0),
        Err(err) => Err(err),
    }
}
pub(super) fn pass(
    engine: &mut Engine,
    units: &[UnitSpec],
    exp: &mut u64,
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
    for &net in &active {
        if counts(engine, net)? > 1 {
            terminals.push((net, roots(engine, net)?));
        }
    }
    if terminals.is_empty() {
        return Ok(0);
    }
    let mut options = Vec::new();
    let states = limit.saturating_sub(*exp) / 2;
    let per_net = states / (terminals.len() as u64);
    // Retain the real disconnected endpoints. Propose paths with just the
    // original board and protected units present. Roll back every removal.
    let plan = engine
        .transaction(|tx| -> Result<(), Failure> {
            for &v in &active {
                tx.engine.remove_generated_net(v)?;
            }
            for (net, groups) in &terminals {
                let end = limit.min(*exp + per_net);
                for k in 0..3 {
                    let stop = end.min(*exp + per_net / 3);
                    if stop <= *exp {
                        break;
                    }
                    if let Some(path) = connect(
                        tx.engine,
                        *net,
                        groups,
                        exp,
                        stop,
                        round * 971 + *net as u64 * 31 + k * 127,
                        round + k,
                    )? {
                        options.push((*net, path));
                    }
                }
            }
            Err(pass_miss())
        })
        .map_err(Failure::from);
    if let Err(e) = plan {
        if e.status != Status::Unroutable {
            return Err(e);
        }
    }
    let mut proposals = Vec::new();
    for (net, path) in options {
        let victims = conflicts(engine, net, &path)?;
        if victims.len() <= 6 && victims.is_subset(&active) {
            proposals.push(Proposal { net, path, victims });
        }
    }
    proposals.sort_by_key(|p| (p.victims.len(), p.path.len(), p.net));
    let mut solved = BTreeSet::new();
    let mut gains = 0;
    for (i, p) in proposals.iter().enumerate() {
        if solved.contains(&p.net) {
            continue;
        }
        if *exp >= limit {
            break;
        }
        if !p.victims.is_empty() {
            let mate = proposals[i + 1..]
                .iter()
                .filter(|q| {
                    q.net != p.net
                        && !solved.contains(&q.net)
                        && !q.victims.contains(&p.net)
                        && !p.victims.contains(&q.net)
                        && !p.victims.is_disjoint(&q.victims)
                })
                .min_by_key(|q| (q.victims.difference(&p.victims).count(), q.path.len()));
            if let Some(q) = mate {
                let gained = repack(engine, &[p, q], &active, exp, limit, round)?;
                if gained > 0 {
                    gains += gained;
                    solved.extend([p.net, q.net]);
                    continue;
                }
            }
        }
        let mut gained = repack(engine, &[p], &active, exp, limit, round)?;
        if gained == 0 && p.victims.len() == 1 {
            gained = joint_corridor(engine, p, exp, limit, round)?;
        }
        if gained > 0 {
            gains += gained;
            solved.insert(p.net);
        }
    }

    Ok(gains)
}
