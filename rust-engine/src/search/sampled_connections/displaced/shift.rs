use super::super::{distance, grouped, track};
use super::*;
use crate::search::sampling::signal_scan;
fn mend(e: &mut Engine, n: u32, old: usize, exp: &mut u64, stop: u64) -> Result<(), Failure> {
    loop {
        let groups = grouped(e, n, true)?;
        if groups.len() <= old {
            return Ok(());
        }
        if *exp >= stop {
            return Err(no_improvement());
        }
        let mut best = None;
        for (i, a) in groups.iter().enumerate() {
            for b in &groups[i + 1..] {
                e.work.charge((a.len() * b.len()) as u64)?;
                for &(p, l) in a {
                    for &(q, m) in b {
                        if l != m || p == q {
                            continue;
                        }
                        let key = (distance(p, q), l, p, q);
                        if best.is_none_or(|x| key < x) {
                            best = Some(key);
                        }
                    }
                }
            }
        }
        let Some((_, l, a, b)) = best else {
            return Err(no_improvement());
        };
        *exp += 1;
        let edges = if e.legal_edge_on(n, l as usize, a, b)? {
            vec![track(a, b, l)]
        } else {
            signal_scan::planar(
                e,
                n,
                l as usize,
                a,
                b,
                exp,
                stop,
                signal_scan::Planar::Repair,
            )?
            .ok_or_else(no_improvement)?
        };
        e.insert_edges(n, edges)?;
        if required_components(e, n)? >= groups.len() {
            return Err(no_improvement());
        }
    }
}
#[derive(Clone, Copy)]
struct Lead {
    net: u32,
    start: Point,
    axis: usize,
    sign: i64,
    edge: i64,
    layer: u8,
    target: Point,
}
fn try_shove(
    e: &mut Engine,
    lead: Lead,
    at: Point,
    active: &BTreeSet<u32>,
    exp: &mut u64,
    stop: u64,
) -> Result<bool, Failure> {
    let Lead {
        net,
        start,
        axis,
        sign,
        edge,
        layer,
        target,
    } = lead;
    let side = 1 - axis;
    let last = e.layer_count() - 1;
    let key = PlacedViaKey {
        at,
        start_layer: 0,
        end_layer: last as u8,
        kind: 0,
    };
    let mut bend = at;
    bend[axis] = edge;
    let escape = vec![
        track(start, bend, layer),
        track(bend, at, layer),
        PathEdge::Via(key),
    ];
    let mut affected = conflicts(e, net, &escape)?;
    if affected.is_empty() || !affected.is_subset(active) || affected.len() > MAX_DISPLACED_NETS {
        return Ok(false);
    }
    let width = e
        .effective_rules
        .track_width_for(net, e.layer_name(layer as usize))?;
    let gap = e.effective_rules.net(net).clearance_nm;
    let (diam, _) = e
        .effective_rules
        .via_dims_for(net, false, e.all_layers_slice())?;
    let mut moves = BTreeMap::new();
    let mut extra = BTreeSet::new();
    for &n in &affected {
        for edge0 in generated_edges(e, n)? {
            let PathEdge::Via(v) = edge0 else { continue };
            if v.kind != 0 {
                return Ok(false);
            }
            let (d, _) = e
                .effective_rules
                .via_dims_for(n, false, e.all_layers_slice())?;
            let clear = gap.max(e.effective_rules.net(n).clearance_nm);
            let min_sep = (d + width + 1) / 2 + clear;
            let vv = (d + diam + 1) / 2 + clear;
            if !crate::geometry::segments_near(v.at, v.at, bend, at, 2 * i128::from(min_sep), false)
                && !crate::geometry::segments_near(v.at, v.at, at, at, 2 * i128::from(vv), false)
            {
                continue;
            }
            if (v.at[axis] - start[axis]) * sign < 0 {
                return Ok(false);
            }
            let direction = (v.at[side] - at[side]).signum();
            if direction == 0 {
                return Ok(false);
            }
            let mut q = v.at;
            q[side] =
                at[side] + direction * ((v.at[side] - at[side]).abs().max(min_sep + width / 32));
            q[axis] = edge + sign * ((diam + 1) / 2 + gap);
            let moved = PathEdge::Via(PlacedViaKey { at: q, ..v });
            extra.extend(conflicts(e, n, &[moved])?);
            moves.insert((n, v.at), q);
        }
    }
    if moves.is_empty() {
        return Ok(false);
    }
    affected.extend(extra);
    if affected.len() > MAX_DISPLACED_NETS || !affected.is_subset(active) || affected.contains(&net)
    {
        return Ok(false);
    }
    let result = e
        .transaction(|tx| -> Result<(), Failure> {
            let e = &mut *tx.engine;
            let mut saved = Vec::new();
            for &n in &affected {
                saved.push((n, required_components(e, n)?, generated_edges(e, n)?));
                e.remove_generated_net(n)?;
            }
            e.insert_edges(net, escape)?;
            for (n, _, edges) in &saved {
                for &edge in edges {
                    e.work.charge(1 + moves.len().max(1).ilog2() as u64)?;
                    if let PathEdge::Via(mut v) = edge {
                        v.at = moves.get(&(*n, v.at)).copied().unwrap_or(v.at);
                        e.insert_edges(*n, vec![PathEdge::Via(v)])?;
                    }
                }
            }
            for (n, _, edges) in &saved {
                for &edge in edges {
                    e.work.charge(2 + 2 * moves.len().max(1).ilog2() as u64)?;
                    if let PathEdge::Track {
                        start: a,
                        end: b,
                        layer: l,
                    } = edge
                    {
                        let to = |p| moves.get(&(*n, p)).copied().unwrap_or(p);
                        let (u, v) = (to(a), to(b));
                        if u == v {
                            continue;
                        }
                        if let Err(err) = e.insert_edges(*n, vec![track(u, v, l)]) {
                            if err.status != Status::Unroutable {
                                return Err(err);
                            }
                        }
                    }
                }
            }
            for &(n, before, _) in &saved {
                mend(e, n, before, exp, stop)?;
                if required_components(e, n)? > before {
                    return Err(no_improvement());
                }
            }
            let allowed = crate::search::allowed_track_layers(e, net)?;
            let faces: Vec<_> = (0..=last)
                .filter(|&l| l != layer as usize && allowed[l])
                .collect();
            for (pos, l) in faces.iter().copied().enumerate() {
                let cap = *exp + stop.saturating_sub(*exp) / (faces.len() - pos) as u64;
                if *exp >= cap {
                    continue;
                }
                let Some(path) = signal_scan::planar(
                    e,
                    net,
                    l,
                    at,
                    target,
                    exp,
                    cap,
                    signal_scan::Planar::Escape,
                )?
                else {
                    continue;
                };
                e.insert_edges(net, path)?;
                if e.components(net)?.len() == 1 {
                    return Ok(());
                }
                return Err(no_improvement());
            }
            Err(no_improvement())
        })
        .map_err(Failure::from);
    match result {
        Ok(()) => Ok(true),
        Err(err) if err.status == Status::Unroutable => Ok(false),
        Err(err) => Err(err),
    }
}
pub(in crate::search::sampled_connections) fn solve(
    e: &mut Engine,
    units: &[UnitSpec],
    exp: &mut u64,
    limit: u64,
) -> Result<(), Failure> {
    if *exp >= limit || units.len() > e.limits().max_search_entries / 32 {
        return Ok(());
    }
    e.work.charge(
        (units.len() + e.input.zones.len()) as u64 * (1 + units.len().max(1).ilog2() as u64),
    )?;
    let mut active: BTreeSet<_> = units
        .iter()
        .filter_map(|u| match u.id {
            RouteUnitId::SingleNet(n) if u.rippable_by_single => Some(n),
            _ => None,
        })
        .collect();
    for z in &e.input.zones {
        if z.refillable {
            active.remove(&z.net);
        }
    }
    for &net in &active {
        if *exp >= limit || e.copper.has_generated_for_net(net) {
            continue;
        }
        let groups = e.components(net)?;
        if groups.len() != 2 {
            continue;
        }
        let ([Copper::Pad(x)], [Copper::Pad(y)]) = (groups[0].as_slice(), groups[1].as_slice())
        else {
            continue;
        };
        let (x, y) = if x.drill.is_some() { (y, x) } else { (x, y) };
        let mask = Copper::Pad(x).layer_mask(e.all_layers_slice());
        if !mask.is_power_of_two()
            || x.drill.is_some()
            || y.drill.is_none()
            || Copper::Pad(y).layer_mask(e.all_layers_slice()).count_ones() as usize
                != e.layer_count()
        {
            continue;
        }
        let layer = mask.trailing_zeros() as u8;
        if !crate::search::allowed_track_layers(e, net)?[layer as usize] {
            continue;
        }
        let (a, b) = (x.copper_center(), y.copper_center());
        if !crate::geometry::point_in_pad(a, x) || !crate::geometry::point_in_pad(b, y) {
            continue;
        }
        let (lo, hi) = x.copper_bounds();
        let axis = usize::from(hi[1] - lo[1] > hi[0] - lo[0]);
        let width = e
            .effective_rules
            .track_width_for(net, e.layer_name(layer as usize))?;
        let gap = e.effective_rules.net(net).clearance_nm;
        let pitch = width + gap;
        let (diam, _) = match e
            .effective_rules
            .via_dims_for(net, false, e.all_layers_slice())
        {
            Ok(v) => v,
            Err(f) if f.status == Status::Unroutable => continue,
            Err(f) => return Err(f),
        };
        let offsets = [-width / 2, width / 2, 0];
        'sites: for delta in [2 * pitch, pitch, 3 * pitch, 0] {
            for sign in [-1i64, 1] {
                let edge = if sign < 0 { lo[axis] } else { hi[axis] };
                let lead = Lead {
                    net,
                    start: a,
                    axis,
                    sign,
                    edge,
                    layer,
                    target: b,
                };
                for offset in offsets {
                    if *exp >= limit || e.work.remaining() < 5_000_000 {
                        break 'sites;
                    }
                    *exp += 1;
                    let mut at = a;
                    at[axis] = edge + sign * ((diam + 1) / 2 + gap + delta);
                    at[1 - axis] += offset;
                    if try_shove(e, lead, at, &active, exp, limit)? {
                        break 'sites;
                    }
                }
            }
        }
    }
    Ok(())
}
