//! Identify connected generated signals whose removal can open an exit.
//! No geometry is edited here. Recheck each draft and rejoin every displaced
//! signal before considering any result for publication.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct Cut {
    pub(crate) remove: BTreeSet<String>,
    pub(crate) nets: Vec<u32>,
    pub(crate) restore: Vec<u32>,
}

struct Scope {
    eligible: BTreeSet<u32>,
    solo: BTreeSet<String>,
}

impl Scope {
    /// The enclosing strategy requires an original board without routed
    /// copper. The provisional request only contains tracks and vias
    /// generated in this trial. Check connectivity again before any cut.
    fn new(e: &Engine, gaps: &BTreeMap<u32, usize>) -> R<Self> {
        let count = e.input.pads.len()
            + e.copper.input().len()
            + e.copper.input_vias().len()
            + e.input.nets.len()
            + e.input.zones.len()
            + e.input.graphics.len()
            + gaps.len();
        let log = u64::from(count.max(1).ilog2()) + 2;
        e.work.search_storage(12 * count)?;
        e.work.charge((16 + log) * count as u64)?;
        let mut fixed = BTreeSet::from([0]);
        fixed.extend(gaps.keys().copied());
        fixed.extend(e.input.zones.iter().map(|z| z.net));
        fixed.extend(e.input.graphics.iter().map(|g| g.net));
        let mut candidates = BTreeSet::new();
        for (net, locked) in e
            .copper
            .input()
            .iter()
            .map(|t| (t.net, t.locked))
            .chain(e.copper.input_vias().iter().map(|v| (v.net, v.locked)))
        {
            if locked {
                fixed.insert(net);
            } else {
                candidates.insert(net);
            }
        }
        let pads = e.input.pads.iter().map(|p| p.net).collect::<BTreeSet<_>>();
        let mut eligible = BTreeSet::new();
        for &net in candidates.difference(&fixed) {
            if pads.contains(&net) && e.components(net)?.len() == 1 {
                eligible.insert(net);
            }
        }
        let mut solo = BTreeSet::new();
        for (&net, &open) in gaps {
            if net == 0 || open == 0 {
                return Err(miss("unassigned native gap"));
            }
            let groups = e.components(net)?;
            if groups.len() != open.saturating_add(1) {
                return Err(miss("native component count differs"));
            }
            for group in groups {
                e.work.charge((log + 2) * group.len() as u64)?;
                if let Some(p) = sole_landing(&group, net) {
                    solo.insert(p.id.clone());
                }
            }
        }
        Ok(Self { eligible, solo })
    }
}
pub(crate) fn plane_access(
    e: &mut Engine,
    net: u32,
    gaps: &BTreeMap<u32, usize>,
    expanded: &mut u64,
) -> R<Cut> {
    if gaps.len() != 1
        || !gaps.contains_key(&net)
        || e.layer_count() != 2
        || !e
            .input
            .zones
            .iter()
            .any(|z| z.net == net && z.refillable && !z.locked)
    {
        return Err(miss("no isolated plane"));
    }
    let limit = e.limits().max_work;
    let ceiling = limit / 3;
    if e.work_used() >= ceiling {
        return Err(miss("no remaining access work"));
    }
    e.work.set_max_work(ceiling);
    let result = Scope::new(e, gaps).and_then(|scope| propose(e, net, &scope, expanded));
    e.work.set_max_work(limit);
    result
}

#[derive(Default)]
struct Cost {
    material: u64,
    anchors: Vec<Point>,
}
struct Lead<'a> {
    hits: Vec<&'a str>,
    pad: String,
    remove: Vec<u32>,
}
fn close(a: Point, b: Point, c: Point, d: Point, margin: i64) -> bool {
    (0..2).all(|i| {
        a[i].min(b[i]) <= c[i].max(d[i]) + margin && c[i].min(d[i]) <= a[i].max(b[i]) + margin
    })
}
fn propose(e: &Engine, net: u32, scope: &Scope, used: &mut u64) -> R<Cut> {
    let work = &e.work;
    let layers = e.all_layers_slice();
    let bound = e.remaining_max_expansions / 4;
    let quota = bound / (16 * scope.solo.len().max(1) as u64);
    let mut eligible = scope
        .eligible
        .iter()
        .map(|&n| (n, Cost::default()))
        .collect::<BTreeMap<_, _>>();
    let mut nobj = 0;
    for pad in &e.input.pads {
        work.charge(12)?;
        if let Some(c) = eligible.get_mut(&pad.net) {
            c.anchors.push(pad.copper_center());
        }
        nobj += 1;
    }
    for t in e.copper.tracks() {
        work.charge(14)?;
        if let Some(c) = eligible.get_mut(&t.net) {
            if t.locked {
                return Err(miss("protected track"));
            }
            let delta = [0, 1].map(|k| t.start[k].abs_diff(t.end[k]) as u128);
            c.material += (delta[0] * delta[0] + delta[1] * delta[1]).isqrt() as u64;
        }
        nobj += 1;
    }
    for v in e.copper.vias() {
        work.charge(12)?;
        if let Some(c) = eligible.get_mut(&v.net) {
            if v.locked {
                return Err(miss("protected via"));
            }
            c.material += v.diameter_nm as u64;
        }
        nobj += 1;
    }
    let held = nobj * 4 + eligible.len() * 16;
    work.search_storage(held)?;
    for c in eligible.values_mut() {
        if c.anchors.is_empty() {
            return Err(miss("unanchored signal"));
        }
        work.charge(c.anchors.len() as u64 * (8 + u64::from(c.anchors.len().ilog2())))?;
        c.anchors.sort_unstable();
    }
    // Stable geometric ranks. Avoid board names, object UUIDs and net numbers as priorities.
    let mut order = eligible.keys().copied().collect::<Vec<_>>();
    work.charge((nobj as u64) * (2 + u64::from(order.len().max(1).ilog2())))?;
    order.sort_by(|i, j| eligible[i].anchors.cmp(&eligible[j].anchors));
    let rank = order
        .iter()
        .enumerate()
        .map(|(i, &n)| (n, i))
        .collect::<BTreeMap<_, _>>();
    let mut offers = Vec::new();
    let mut cut_storage = 0usize;
    let mut options = BTreeSet::new();

    let mut possible = BTreeSet::new();
    {
        let groups = e.update_groups(net, Some(held))?;
        let closed = super::planes::trapped(e, net, &groups, held)?;
        work.charge(groups.len() as u64 * 12)?;
        for (g, c) in groups.into_iter().zip(closed) {
            work.charge(g.len() as u64)?;
            if c {
                if let Some(pad) = sole_landing(&g, net) {
                    possible.insert(pad.id.as_str());
                }
            }
        }
    }
    for pad in &e.input.pads {
        work.charge(4)?;
        if pad.net != net || !scope.solo.contains(&pad.id) || (!possible.contains(pad.id.as_str()))
        {
            continue;
        }
        let mask = Copper::Pad(pad).layer_mask(layers);
        if mask.count_ones() != 1 || pad.drill.is_some() {
            continue;
        }
        let face = mask.trailing_zeros() as usize;
        let Some(route) = e.edge_plan(net, face)? else {
            continue;
        };
        let Some(plan) = e.via_plan(net, 0, 1, ViaKind::Through, 0)? else {
            continue;
        };
        let width = route.width_nm;
        let diam = plan.diam;
        let pitch = (width + e.effective_rules.net(net).clearance_nm + 2) / 3;
        if pitch <= 0 || diam <= 0 {
            return Err(miss("invalid via pitch"));
        }
        let (lo, hi) = pad.copper_bounds();
        let center = pad.copper_center();
        let reach = (0..2)
            .map(|i| (hi[i] - center[i]).max(center[i] - lo[i]))
            .max()
            .unwrap()
            + 2 * diam;
        let extra = reach + diam + e.effective_rules.max_hole_clearance_nm;
        let by = |kind, other, on, local| {
            e.effective_rules
                .pair_clearance(net, kind, other, on, &layers[face], local)
        };
        let thru = |other, on, local| {
            layers
                .iter()
                .map(|l| {
                    e.effective_rules
                        .pair_clearance(net, DruItemKind::Via, other, on, l, local)
                })
                .max()
                .unwrap()
        };
        let mut lands = vec![];
        for p in &e.input.pads {
            work.charge(5)?;
            let (a, b) = p.copper_bounds();
            let track = by(
                DruItemKind::Track,
                p.net,
                DruItemKind::Pad,
                p.local_clearance_nm,
            );
            let via = if p.net == net {
                0
            } else {
                thru(p.net, DruItemKind::Pad, p.local_clearance_nm)
            };
            if close(center, center, a, b, extra + track.max(via)) {
                lands.push((
                    p,
                    track,
                    via,
                    p.net != net && Copper::Pad(p).layer_mask(layers) & mask != 0,
                ));
            }
        }
        let mut traces = vec![];
        for t in e.copper.tracks() {
            work.charge(4)?;
            if t.net == net {
                continue;
            }
            let cl = by(DruItemKind::Track, t.net, DruItemKind::Track, None);
            let via = thru(t.net, DruItemKind::Track, None);
            if close(
                center,
                center,
                t.start,
                t.end,
                extra + t.width_nm + cl.max(via),
            ) {
                traces.push((
                    t.net,
                    t.start,
                    t.end,
                    t.width_nm,
                    t.layer == layers[face],
                    cl,
                    via,
                    t.id.as_str(),
                ));
            }
        }
        for v in e.copper.vias() {
            work.charge(4)?;
            let cl = by(DruItemKind::Track, v.net, DruItemKind::Via, None);
            let via = if v.net == net {
                0
            } else {
                thru(v.net, DruItemKind::Via, None)
            };
            if close(
                center,
                center,
                v.at,
                v.at,
                extra + v.diameter_nm + cl.max(via),
            ) {
                traces.push((
                    v.net,
                    v.at,
                    v.at,
                    v.diameter_nm,
                    v.net != net,
                    cl,
                    via,
                    v.id.as_str(),
                ));
            }
        }
        let mut sites = vec![];
        let mut free = 0;
        let dirs = [
            (1, 0),
            (1, 1),
            (0, 1),
            (-1, 1),
            (-1, 0),
            (-1, -1),
            (0, -1),
            (1, -1),
        ];
        let full = (reach / pitch) as u64;
        let probes = quota.min(full);
        'direction: for (dx, dy) in dirs {
            'site: for sample in 0..probes {
                let step = 1 + ((2 * sample + 1) * full / (2 * probes)) as i64;
                if *used >= bound {
                    return Err(Failure::new(
                        Status::BudgetExhausted,
                        "terminal inventory states",
                    ));
                }
                *used += 1;
                work.charge(14)?;
                let r = pitch * step;
                let u = if dx != 0 && dy != 0 {
                    ((r as u128 * r as u128 / 2).isqrt()) as i64
                } else {
                    r
                };
                let p = [center[0] + dx * u, center[1] + dy * u];
                if let Some(out) = &e.input.board_outline {
                    if !e.inside_outline(p, out)
                        || e.near_outline(center, p, width, route.edge_clearance)?
                        || e.near_outline(p, p, diam, plan.edge_clearance)?
                    {
                        continue;
                    }
                }
                for &(pad, cl, via, same_face) in &lands {
                    work.charge(3 + 2 * pad.shape.parts().len() as u64)?;
                    if geometry::track_near_pad(p, p, diam, via, pad, pad.net == net)
                        || (same_face && geometry::track_near_pad(center, p, width, cl, pad, false))
                    {
                        continue 'site;
                    }
                }
                let mut remove = Vec::new();
                let mut hits = Vec::new();
                for &(other, a, b, w, face, cl, via, id) in &traces {
                    work.charge(4)?;
                    if (face
                        && geometry::segments_near(
                            center,
                            p,
                            a,
                            b,
                            (width + w + 2 * cl) as i128,
                            false,
                        ))
                        || geometry::point_near_segment(
                            p,
                            a,
                            b,
                            (diam + w + 2 * via) as i128,
                            other == net,
                        )
                    {
                        work.charge(12)?;
                        if !eligible.contains_key(&other) {
                            continue 'site;
                        }
                        work.charge(4)?;
                        hits.push(id);
                        if !remove.contains(&other) {
                            remove.push(other)
                        }
                        if remove.len() > 2 {
                            continue 'site;
                        }
                    }
                }
                if remove.is_empty() {
                    free += 1;
                    break 'direction;
                }
                remove.sort_unstable();
                cut_storage += hits.len() + 5;
                sites.push(Lead {
                    hits,
                    pad: pad.id.clone(),
                    remove,
                });
                work.search_storage(
                    held + cut_storage
                        + 10 * (offers.len() + sites.len() + lands.len() + traces.len()),
                )?;
            }
        }
        if free > 0 {
            continue;
        }
        work.charge(sites.len() as u64 * 20)?;
        for o in sites {
            options.insert(o.remove.clone());
            offers.push(o)
        }
    }
    let singles = options
        .iter()
        .filter(|s| s.len() == 1)
        .cloned()
        .collect::<Vec<_>>();
    for (i, a) in singles.iter().enumerate() {
        for b in &singles[i + 1..] {
            work.charge(20)?;
            options.insert(vec![a[0], b[0]]);
            work.search_storage(held + 10 * options.len() + 10 * offers.len())?;
        }
    }
    // A sample is blocked on a side if copper on a different, retained net
    // would conflict with that side's alternate track. Record all blockers once.
    let direct = options.iter().flatten().copied().collect::<BTreeSet<_>>();
    let mut inventory = BTreeMap::new();
    let mut extra = cut_storage + offers.len() * 8 + options.len() * 6;
    let terminal_states = *used;
    let per_net = bound.saturating_sub(terminal_states) / (2 * direct.len().max(1) as u64);
    if per_net == 0 && !direct.is_empty() {
        return Err(Failure::new(Status::BudgetExhausted, "no path samples"));
    }
    for n in direct {
        let mut path = 0u64;
        let mut position = 0u64;
        for t in e.copper.tracks() {
            work.charge(2)?;
            if t.net != n {
                continue;
            }
            work.charge(8)?;
            let delta = [0, 1].map(|k| t.start[k].abs_diff(t.end[k]) as u128);
            path += (delta[0] * delta[0] + delta[1] * delta[1]).isqrt() as u64;
        }
        let marker = |x: u64| {
            ((x as u128 * per_net as u128 + (path / 2) as u128) / path.max(1) as u128) as u64
        };

        let cl = e.effective_rules.net(n).clearance_nm;
        let mut samples = Vec::new();
        for t in e.copper.tracks() {
            work.charge(1)?;
            if t.net != n {
                continue;
            }
            let a = t.start;
            let b = t.end;
            let width = t.width_nm;
            let pitch = width + cl;
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let len = ((dx as i128 * dx as i128 + dy as i128 * dy as i128) as u128).isqrt() as i64;
            if len == 0 || pitch <= 0 {
                continue;
            }
            work.charge(16)?;
            let end = position + len as u64;
            let count = (((len + pitch - 1) / pitch) as u64).min(marker(end) - marker(position));
            position = end;
            if count == 0 {
                continue;
            }

            let face = e
                .layer_index(&t.layer)
                .ok_or_else(|| miss("unknown face"))?;
            let mut local = vec![];
            let mut lands = vec![];
            for o in e.copper.tracks() {
                work.charge(2)?;
                if o.net == n || t.layer != o.layer {
                    continue;
                }
                let gap = e.effective_rules.pair_clearance(
                    n,
                    DruItemKind::Track,
                    o.net,
                    DruItemKind::Track,
                    &t.layer,
                    None,
                );
                let r = width + o.width_nm + 2 * gap;
                if close(a, b, o.start, o.end, pitch + (r + 1) / 2) {
                    local.push((o.net, o.start, o.end, r));
                }
            }
            for o in e.copper.vias() {
                work.charge(2)?;
                if o.net == n {
                    continue;
                }
                let gap = e.effective_rules.pair_clearance(
                    n,
                    DruItemKind::Track,
                    o.net,
                    DruItemKind::Via,
                    &t.layer,
                    None,
                );
                let r = width + o.diameter_nm + 2 * gap;
                if close(a, b, o.at, o.at, pitch + (r + 1) / 2) {
                    local.push((o.net, o.at, o.at, r));
                }
            }
            for p in &e.input.pads {
                work.charge(3)?;
                if p.net == n || Copper::Pad(p).layer_mask(layers) & (1 << face) == 0 {
                    continue;
                }
                let gap = e.effective_rules.pair_clearance(
                    n,
                    DruItemKind::Track,
                    p.net,
                    DruItemKind::Pad,
                    &t.layer,
                    p.local_clearance_nm,
                );
                let (lo, hi) = p.copper_bounds();
                if close(a, b, lo, hi, pitch + (width + 1) / 2 + gap) {
                    lands.push((p, gap));
                }
            }
            work.search_storage(held + extra + local.len() * 6 + lands.len() * 3)?;
            for i in 0..count {
                let mut sides = [Vec::new(), Vec::new()];
                for (j, dir) in [-1i128, 1].into_iter().enumerate() {
                    if *used >= bound {
                        return Err(Failure::new(Status::BudgetExhausted, "lateral samples"));
                    }
                    *used += 1;
                    work.charge(18)?;
                    let p: [i64; 2] = std::array::from_fn(|k| {
                        a[k] + ((b[k] - a[k]) as i128 * (2 * i + 1) as i128 / (2 * count) as i128
                            + dir * pitch as i128 * [-dy, dx][k] as i128 / len as i128)
                            as i64
                    });
                    for &(o, gap) in &lands {
                        work.charge(2 + o.shape.parts().len() as u64)?;
                        if geometry::track_near_pad(p, p, width, gap, o, false) {
                            sides[j].push(0);
                            break;
                        }
                    }
                    if sides[j].is_empty() {
                        for &(other, u, v, r) in &local {
                            work.charge(3)?;
                            if geometry::point_near_segment(p, u, v, r as i128, false) {
                                sides[j].push(other);
                            }
                        }
                    }
                    extra += sides[j].len() + 3;
                    work.search_storage(held + extra + local.len() * 6 + lands.len() * 3)?;
                }
                samples.push((len as u64 / count, sides));
            }
        }
        if path != position {
            return Err(miss("invalid material"));
        }
        inventory.insert(n, samples);
    }
    let mut scored = vec![];
    for set in options {
        work.charge(36 + offers.len() as u64 * 16)?;
        let matching = offers
            .iter()
            .filter(|o| o.remove.iter().all(|n| set.contains(n)))
            .collect::<Vec<_>>();
        let pads = matching.iter().map(|o| &o.pad).collect::<BTreeSet<_>>();
        let mut order = vec![];
        for n in &set {
            let mut bins = [0u64; 3];
            for (l, sides) in &inventory[n] {
                work.charge(10 + 2 * (sides[0].len() + sides[1].len()) as u64)?;
                let blocked = sides
                    .iter()
                    .filter(|b| b.iter().any(|v| !set.contains(v)))
                    .count();
                bins[blocked] += *l;
            }
            let total = bins.iter().sum::<u64>().max(1);
            let ratio = |d: u64| ((d as u128 * 1_000_000) / total as u128) as u64;
            let p = (ratio(bins[2]), ratio(bins[1] + bins[2]));
            order.push((Reverse(p), rank[n], *n));
        }
        order.sort();
        let worst = order[0].0 .0;
        let material = set.iter().map(|n| eligible[n].material).sum::<u64>();
        let mut geom = set.iter().map(|n| rank[n]).collect::<Vec<_>>();
        geom.sort_unstable();
        let seq = order.iter().map(|o| o.2).collect::<Vec<_>>();
        let score = (Reverse(pads.len()), worst, material, geom);
        scored.push((score, seq));
    }
    work.charge(scored.len() as u64 * (24 + 3 * u64::from(scored.len().max(1).ilog2())))?;
    scored.sort_by(|x, y| x.0.cmp(&y.0));
    // Only the first option is tried. Keep the generated copper tied to pads
    // after the cut. Never modify an input item or admit an orphan component.

    let (_, set) = scored
        .into_iter()
        .next()
        .ok_or_else(|| miss("no recoverable plane exit"))?;
    let mut cuts = BTreeSet::<&str>::new();
    let mut pads = Vec::new();
    let log = u64::from(nobj.max(1_usize).ilog2()) + 2;
    work.charge(offers.len() as u64 * 6 + e.input.pads.len() as u64 * 2)?;
    let mut grouped: BTreeMap<&str, Vec<&Lead>> = BTreeMap::new();
    for o in &offers {
        work.charge(8 + log)?;
        if o.remove.iter().all(|n| set.contains(n)) {
            grouped.entry(&o.pad).or_default().push(o);
        }
    }
    work.search_storage(held + extra + offers.len() * 6 + cut_storage + 20 * nobj)?;
    for pad in &e.input.pads {
        work.charge(log)?;
        let Some(rows) = grouped.get(pad.id.as_str()) else {
            continue;
        };
        let mut best = None;
        for o in rows {
            work.charge(8 + o.hits.len() as u64 * (log + 1))?;
            let key = (
                o.hits.len(),
                o.hits.iter().filter(|&&id| !cuts.contains(id)).count(),
            );
            if best.is_none_or(|(k, _)| key < k) {
                best = Some((key, *o))
            }
        }
        let o = best.ok_or_else(|| miss("missing exit"))?.1;
        work.charge(6 + o.hits.len() as u64 * log)?;
        cuts.extend(o.hits.iter().copied());
        pads.push(&o.pad);
    }
    let direct = cuts.iter().copied().collect::<Vec<_>>();
    let mut jobs = vec![];
    let mut move_nets = vec![];
    for &n in &set {
        if !eligible.contains_key(&n) {
            return Err(miss("protected connection"));
        }
        let mut items = vec![];
        let mut touched = false;
        work.charge(nobj as u64 * (log + 4))?;
        for p in &e.input.pads {
            if p.net == n {
                items.push(Copper::Pad(p))
            }
        }
        for t in e.copper.tracks().filter(|t| t.net == n) {
            if t.locked {
                return Err(miss("protected track"));
            }
            if cuts.contains(t.id.as_str()) {
                touched = true
            } else {
                items.push(Copper::Track(t))
            }
        }
        for v in e.copper.vias().filter(|v| v.net == n) {
            if v.locked {
                return Err(miss("protected via"));
            }
            if cuts.contains(v.id.as_str()) {
                touched = true
            } else {
                items.push(Copper::Via(v))
            }
        }
        if !touched {
            continue;
        }
        move_nets.push(n);
        let mut count = 0;
        work.charge(items.len() as u64 * (log + 8))?;
        for group in components::partition(items, layers, work, &e.jumper_groups, |_, _| false)? {
            if group.iter().any(|c| matches!(c, Copper::Pad(_))) {
                count += 1;
            } else {
                for item in group {
                    cuts.insert(match item {
                        Copper::Track(t) => t.id.as_str(),
                        Copper::Via(v) => v.id.as_str(),
                        _ => return Err(miss("protected object")),
                    });
                }
            }
        }
        if count == 0 {
            return Err(miss("missing anchor"));
        }
        if count > 1 {
            jobs.push(n)
        }
    }
    if move_nets.is_empty() {
        return Err(miss("no generated obstacles"));
    }
    work.charge(16 * (pads.len() + cuts.len() + direct.len()) as u64)?;
    Ok(Cut {
        remove: cuts.into_iter().map(String::from).collect(),
        nets: move_nets,
        restore: jobs,
    })
}
fn sole_landing<'a>(group: &[Copper<'a>], net: u32) -> Option<&'a Pad> {
    let mut landing = None;
    for &part in group {
        match part {
            Copper::Pad(pad) if pad.net == net && landing.is_none() => landing = Some(pad),
            Copper::ZoneFill { zone, .. } if zone.net == net && zone.refillable && !zone.locked => {
                ()
            }
            _ => return None,
        }
    }
    landing
}
mod adjacent;
pub(crate) use adjacent::adjacent;

#[test]
fn landing_may_share_an_unlocked_island_but_no_other_physical_contact() {
    let q = super::tests::fixture();
    let pad = Copper::Pad(&q.pads[0]);
    let zone = &q.zones[0];
    let poly = &zone.layer_fills[0].polygons[0];
    let island = Copper::ZoneFill {
        zone,
        layer_idx: 0,
        poly,
    };
    let check = |items: &[Copper<'_>]| sole_landing(items, 1).is_some();
    assert!(check(&[pad]));
    assert!(check(&[island, pad]));
    assert!(check(&[pad, island]));
    assert!(!check(&[island]));
    assert!(!check(&[pad, island, Copper::Pad(&q.pads[2])]));
    assert!(!check(&[pad, Copper::Track(&q.tracks[0])]));
    let mut locked = zone.clone();
    locked.locked = true;
    assert!(!check(&[
        pad,
        Copper::ZoneFill {
            zone: &locked,
            layer_idx: 0,
            poly
        }
    ]));
    locked.locked = false;
    locked.net = 2;
    assert!(!check(&[
        pad,
        Copper::ZoneFill {
            zone: &locked,
            layer_idx: 0,
            poly
        }
    ]));
}
