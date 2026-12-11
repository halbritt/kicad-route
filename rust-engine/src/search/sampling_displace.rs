use super::*;
use crate::spatial::SweptAabb;
use std::collections::BTreeMap;
use std::ops::ControlFlow;
type Key = (u32, u8, Point, Point);
pub(super) fn nearby(
    engine: &Engine,
    net: u32,
    units: &BTreeSet<u32>,
) -> Result<Vec<Key>, Failure> {
    let mut candidates = BTreeMap::new();
    for group in engine.components(net)? {
        let Some(pad) = group.iter().find_map(|&c| match c {
            Copper::Pad(p) if p.drill.is_none() => Some(p),
            _ => None,
        }) else {
            continue;
        };
        let p = pad.copper_center();
        let mask = Copper::Pad(pad).layer_mask(engine.all_layers_slice());
        let (a, b) = pad.copper_bounds();
        let span = (b[0] - a[0]).max(b[1] - a[1]);
        let Ok((dia, _)) =
            engine
                .effective_rules
                .via_dims_for(net, false, engine.all_layers_slice())
        else {
            continue;
        };
        let clearance = engine.effective_rules.net(net).clearance_nm;
        let reach = span + dia + clearance * 2;
        let query = SweptAabb::swept(p, p, 0, reach);
        for l in 0..engine.layer_count() {
            let _ = engine.copper.visit_generated_layer_candidates(
                l,
                query,
                Some(net),
                &engine.work,
                |other, t| {
                    if !units.contains(&other) {
                        return Ok(ControlFlow::Continue(()));
                    }
                    let dx = (t.end[0] - t.start[0]) as f64;
                    let dy = (t.end[1] - t.start[1]) as f64;
                    let frac = (((p[0] - t.start[0]) as f64 * dx
                        + (p[1] - t.start[1]) as f64 * dy)
                        / (dx * dx + dy * dy).max(1.))
                    .clamp(0., 1.);
                    let sx = p[0] as f64 - (t.start[0] as f64 + frac * dx);
                    let sy = p[1] as f64 - (t.start[1] as f64 + frac * dy);
                    let d = (sx * sx + sy * sy).sqrt() as i64;
                    if d >= reach {
                        return Ok(ControlFlow::Continue(()));
                    }
                    let weight = (reach - d) as u64 * if mask & (1 << l) != 0 { 2 } else { 1 };
                    *candidates
                        .entry((other, l as u8, t.start, t.end))
                        .or_insert(0u64) += weight;
                    Ok(ControlFlow::Continue(()))
                },
            )?;
        }
    }
    let mut v: Vec<_> = candidates.into_iter().collect();
    v.sort_by_key(|(k, w)| (std::cmp::Reverse(*w), *k));
    Ok(v.into_iter().map(|(k, _)| k).collect())
}
pub(super) fn join(
    engine: &mut Engine,
    net: u32,
    exp: &mut u64,
    end: u64,
    salt: u64,
    round: u64,
) -> Result<bool, Failure> {
    let groups = roots(engine, net)?;
    let n = groups.len();
    if n <= 1 {
        return Ok(false);
    }
    if *exp >= end {
        return Ok(false);
    }
    let Some(edges) = connect(engine, net, &groups, exp, end, salt, round)? else {
        return Ok(false);
    };
    match engine.insert_edges(net, edges) {
        Ok(()) => Ok(engine.components(net)?.len() < n),
        Err(e) if e.status == Status::Unroutable => Ok(false),
        Err(e) => Err(e),
    }
}
pub(super) fn exchange(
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
    let mut saved = 0;
    let share = engine.surface_search_share.unwrap_or(0);
    for &net in &active {
        if *exp >= limit {
            break;
        }
        let before = engine.components(net)?.len();
        if before <= 1 {
            continue;
        }
        let list = nearby(engine, net, &active)?;
        if list.is_empty() {
            continue;
        }
        let (other, layer, a, b) = list[round as usize % list.len()];
        let victim = engine.components(other)?.len();
        let salt = round * 1237 + net as u64;
        let end = limit.min(*exp + share);
        let failed = || Failure::new(Status::Unroutable, "no gain in local displacement");
        let result = engine
            .transaction(|tx| -> Result<(), Failure> {
                let layer_name = tx.engine.layer_name(layer as usize).to_owned();
                if !tx
                    .engine
                    .copper
                    .remove_one_track(other, &layer_name, a, b, &tx.engine.work)?
                {
                    return Err(failed());
                }
                if !join(tx.engine, net, exp, end, salt, round)? {
                    return Err(failed());
                }
                let remain = tx.engine.components(other)?.len();
                if remain > victim {
                    if !join(tx.engine, other, exp, end, salt + 17, round)?
                        || tx.engine.components(other)?.len() > victim
                    {
                        return Err(failed());
                    }
                }
                Ok(())
            })
            .map_err(Failure::from);
        match result {
            Ok(()) => saved += 1,
            Err(e) if e.status == Status::Unroutable => {}
            Err(e) => return Err(e),
        }
    }
    Ok(saved)
}
