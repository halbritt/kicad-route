//! Join a signal transactionally. A successful net can seed later
//! searches. A failed branch cannot displace an earlier successful net.
use super::*;

pub(crate) fn signals(
    e: &mut Engine,
    nets: &[u32],
    initial: bool,
    expanded: &mut u64,
) -> R<Vec<u32>> {
    if e.layer_count() != 2 || nets.is_empty() {
        return Err(miss("no signal pass"));
    }
    let state = crate::diff_pair::plan_diff_pairs(e)?;
    e.delay_profile_layers = crate::diff_pair::delay_profile_layers(e, &state);
    let div = if initial { 2 } else { 3 };
    let limit = e.batch_max_expansions();
    let mut cache = Atlas::default();
    e.work.search_storage(4 * nets.len())?;
    e.work
        .charge((nets.len() as u64) * (5 + nets.len().max(1).ilog2() as u64))?;
    let mut done = Vec::new();
    for (j, &net) in nets.iter().enumerate() {
        if net == 0
            || e.input.zones.iter().any(|z| z.net == net)
            || state.routed_pair_nets.contains(&net)
            || state
                .active_single_ended_nets
                .as_ref()
                .is_some_and(|ids| !ids.contains(&net))
            || e.copper.has_generated_for_net(net)
        {
            return Err(miss("signal unavailable"));
        }
        if *expanded >= limit {
            break;
        }
        let share = (limit - *expanded).div_ceil((nets.len() - j) as u64);
        let stop = *expanded + share;
        let count = e.components(net)?.len();
        if count < 2 {
            continue;
        }
        let mut result = join(e, net, expanded, stop, div, count, &mut cache);
        if count == 2
            && *expanded < stop
            && result
                .as_ref()
                .is_err_and(|f| f.status == Status::Unroutable)
        {
            result = sample_front(e, net, expanded, stop, div, cache.storage());
        }
        match result {
            Ok(()) => done.push(net),
            Err(f) if matches!(f.status, Status::Unroutable | Status::BudgetExhausted) => {}
            Err(f) => return Err(f),
        }
    }
    Ok(done)
}
fn join(
    e: &mut Engine,
    net: u32,
    expanded: &mut u64,
    stop: u64,
    div: i64,
    mut remain: usize,
    cache: &mut Atlas,
) -> R<()> {
    e.operation(|tx| {
        while remain > 1 {
            if *expanded >= stop {
                return Err(Failure::new(
                    Status::BudgetExhausted,
                    "signal allowance exhausted",
                ));
            }
            remain = leg(tx.engine, net, expanded, stop, div, cache, remain)?;
        }
        Ok(())
    })
}
/// Expand one component into the union of the others. The shortest
/// path can cross several disconnected pieces of the same net.
fn leg(
    e: &mut Engine,
    net: u32,
    expanded: &mut u64,
    stop: u64,
    div: i64,
    cache: &mut Atlas,
    expected: usize,
) -> R<usize> {
    let w = [
        e.effective_rules
            .track_width_for(net, &e.all_layers_slice()[0])?,
        e.effective_rules
            .track_width_for(net, &e.all_layers_slice()[1])?,
    ];
    let pitch = ((w[0].min(w[1]) + e.effective_rules.net(net).clearance_nm + 2 * div - 1)
        / (2 * div))
        .max(1)
        * 2;
    let mut parts = e.components(net)?;
    if parts.len() != expected || expected < 2 {
        return Err(miss("different component count"));
    }
    let total = parts.iter().map(Vec::len).sum::<usize>();
    e.work
        .search_storage(cache.storage() + parts.len() * 3 + 2 * total + 4)?;
    e.work.charge((parts.len() * 4 + total * 2) as u64)?;
    let groups = if parts.len() == 2 {
        parts
    } else {
        let i = parts
            .iter()
            .enumerate()
            .min_by_key(|(idx, p)| (p.len(), *idx))
            .ok_or_else(|| miss("no contacts"))?
            .0;
        let src = parts.remove(i);
        let mut remaining = Vec::with_capacity(total - src.len());
        for mut g in parts {
            remaining.append(&mut g);
        }
        vec![src, remaining]
    };
    let mut g = Graph::build(e, net, pitch, &groups, w, cache, 0)?;
    g.starts = std::mem::take(&mut g.points)
        .try_into()
        .map_err(|_| miss("missing signal end"))?;
    let path = g.walk(e, expanded, stop, true)?;
    let edges = g.extract(e, &path)?;
    let axis = g.orthogonal(e, &path, 4 * edges.len())?;
    drop(g);
    drop(path);
    e.work
        .search_storage(cache.storage() + total + 4 * (edges.len() + axis.len()) + 32)?;
    e.work.charge((edges.len() + axis.len()) as u64)?;
    let mut proposals = Vec::with_capacity(4);
    for path in [edges, axis] {
        let mut tee = path.clone();
        if normal(e, w, &groups, &mut tee)? > 0 {
            proposals.push(tee);
        }
        proposals.push(path);
    }
    drop(groups);
    for path in proposals {
        let inserted = e.operation(|tx| {
            tx.engine.insert_edges(net, path)?;
            let n = tx.engine.components(net)?.len();
            if n == 0 || n >= expected {
                return Err(miss("signal did not connect"));
            }
            Ok(n)
        });
        match inserted {
            Err(f) if f.status == Status::Unroutable => (),
            result => return result,
        }
    }
    Err(miss("no legal corridor"))
}
fn foot(p: Point, a: Point, b: Point) -> Option<Point> {
    let [x, y] = [0, 1].map(|k| i128::from(b[k]) - i128::from(a[k]));
    let [u, v] = [0, 1].map(|k| i128::from(p[k]) - i128::from(a[k]));
    let dot = u.checked_mul(x)?.checked_add(v.checked_mul(y)?)?;
    let norm = x.checked_mul(x)?.checked_add(y.checked_mul(y)?)?;
    if dot <= 0 || dot >= norm {
        return None;
    }
    let at = |base: i64, d: i128| {
        let off = dot.checked_mul(d)?;
        if off % norm != 0 {
            return None;
        }
        i64::try_from(i128::from(base) + off / norm).ok()
    };
    Some([at(a[0], x)?, at(a[1], y)?])
}
fn square(a: Point, b: Point) -> i128 {
    [0, 1]
        .into_iter()
        .map(|k| (i128::from(a[k]) - i128::from(b[k])).pow(2))
        .sum()
}
fn normal(
    e: &Engine,
    widths: [i64; 2],
    groups: &[Vec<Copper<'_>>],
    edges: &mut [PathEdge],
) -> R<usize> {
    let n = edges.len();
    if n < 2 {
        return Ok(0);
    }
    let mut edited = 0;
    for side in 0..2 {
        let i = if side == 0 { 0 } else { n - 1 };
        let PathEdge::Track { start, end, layer } = edges[i] else {
            continue;
        };
        let (p, q) = if side == 0 {
            (end, start)
        } else {
            (start, end)
        };
        let w = widths[layer as usize];
        let mut best = None;
        e.work.charge(4)?;
        for &item in &groups[side] {
            e.work.charge(2)?;
            let Copper::Track(t) = item else { continue };
            if t.layer != e.all_layers_slice()[layer as usize] {
                continue;
            }
            let (a, b) = (t.start, t.end);
            if p == a || p == b {
                continue;
            }
            e.work.charge(24)?;
            let Some(u) = foot(p, a, b) else { continue };
            let Some(v) = foot(q, a, b) else { continue };
            if p == u || q == u {
                continue;
            }
            let dist = square(p, u);
            let other = square(q, v);
            if dist > square(p, q) || 4 * dist.max(other) >= i128::from(w + t.width_nm).pow(2) {
                continue;
            }
            if 4 * other > i128::from(w.max(t.width_nm)).pow(2) {
                continue;
            }
            let key = (dist, u);
            if best.is_none_or(|old| key < old) {
                best = Some(key)
            }
        }
        if let Some((_, u)) = best {
            let (start, end) = if side == 0 { (u, p) } else { (p, u) };
            edges[i] = PathEdge::Track { start, end, layer };
            edited += 1;
        }
    }
    Ok(edited)
}

// A sampled wavefront can reach narrow openings missed by the rows.
// Every hop is checked, then the complete join is inserted in a transaction.
fn sample_front(
    e: &mut Engine,
    net: u32,
    expanded: &mut u64,
    stop: u64,
    div: i64,
    held: usize,
) -> Result<(), Failure> {
    use rustc_hash::FxHashMap;

    use std::{
        cmp::Reverse,
        collections::{BTreeSet, BinaryHeap},
    };
    type Node = (Point, usize);
    let miss = || Failure::new(Status::Unroutable, "sampling failed");
    if e.layer_count() != 2 || *expanded >= stop {
        return Err(miss());
    }
    let widths = [
        e.effective_rules
            .track_width_for(net, &e.all_layers_slice()[0])?,
        e.effective_rules
            .track_width_for(net, &e.all_layers_slice()[1])?,
    ];
    let clearance = e.effective_rules.net(net).clearance_nm;
    let pitch = ((widths[0].min(widths[1]) + clearance + div - 1) / div).max(1);
    let bounds = e.input.bounds;
    let origin = [0, 1].map(|k| bounds.min[k] + (bounds.max[k] - bounds.min[k]) % pitch / 2);
    let limit = e.input.limits.max_search_entries.saturating_sub(held) / 32;
    e.work.search_storage(held + 32 * limit)?;
    if limit < 2 {
        return Err(miss());
    }
    let groups = e.components(net)?;
    if groups.len() != 2 {
        return Err(miss());
    }
    let mut ends = [BTreeSet::new(), BTreeSet::new()];
    for (side, g) in groups.iter().enumerate() {
        for &c in g {
            e.work.charge(20)?;
            let mask = c.layer_mask(e.all_layers_slice());
            let (a, b) = c.copper_bounds();
            for layer in 0..2 {
                if (mask & (1 << layer)) == 0 || !e.layer_policy.track_allowed(net, layer) {
                    continue;
                }
                let layer_name = e.all_layers_slice()[layer].clone();
                let width_nm = widths[layer];
                let mut tip = Track {
                    id: String::new(),
                    net,
                    locked: false,
                    layer: layer_name,
                    width_nm,
                    start: [0, 0],
                    end: [0, 0],
                };
                let lo = [0, 1].map(|i| (a[i] - origin[i] - width_nm / 2).div_euclid(pitch).max(0));
                let hi = [0, 1].map(|i| {
                    ((b[i] + width_nm / 2).min(bounds.max[i]) - origin[i]).div_euclid(pitch)
                });
                for y in lo[1]..=hi[1] {
                    for x in lo[0]..=hi[0] {
                        e.work.charge(6)?;
                        let point = [origin[0] + pitch * x, origin[1] + pitch * y];
                        tip.start = point;
                        tip.end = point;
                        if c.touches_route(&tip, e.all_layers_slice(), &e.work)? {
                            e.work
                                .charge(3 + u64::from(ends[side].len().max(1).ilog2()))?;
                            if ends[side].len() >= limit / 2 {
                                return Err(miss());
                            }
                            ends[side].insert((point, layer));
                        }
                    }
                }
            }
        }
    }
    drop(groups);
    let estimate = |a: Node, b: Node| -> u64 {
        let dx = a.0[0].abs_diff(b.0[0]) / pitch as u64;
        let dy = a.0[1].abs_diff(b.0[1]) / pitch as u64;
        24 * dx.max(dy) + 10 * dx.min(dy) + u64::from(a.1 != b.1) * 40
    };
    let mut aim = [
        *ends[1].first().ok_or_else(miss)?,
        *ends[0].first().ok_or_else(miss)?,
    ];
    let mut best = u64::MAX;
    let full = ends[0].len() as u64 * ends[1].len() as u64;
    if ends[0].len() < 8 || ends[1].len() < 32 || full < 2048 {
        e.work.charge(5 * full)?;
        for &a in &ends[0] {
            for &b in &ends[1] {
                let d = estimate(a, b);
                if d < best {
                    best = d;
                    aim = [b, a];
                }
            }
        }
    } else {
        e.work
            .charge(8 * ends[1].len() as u64 + 2 * ends[0].len() as u64)?;
        let v = ends[1].iter().copied().collect::<Vec<_>>();
        let blocks = v
            .chunks(16)
            .map(|block| {
                let mut lo = block[0].0;
                let mut hi = lo;
                for &(p, _) in block {
                    for k in 0..2 {
                        lo[k] = lo[k].min(p[k]);
                        hi[k] = hi[k].max(p[k]);
                    }
                }
                (lo, hi, block)
            })
            .collect::<Vec<_>>();
        for &a in &ends[0] {
            e.work.charge(9 * blocks.len() as u64)?;
            for &(lo, hi, block) in &blocks {
                let closest = [0, 1].map(|k| a.0[k].clamp(lo[k], hi[k]));
                if estimate(a, (closest, a.1)) >= best {
                    continue;
                }
                e.work.charge(5 * block.len() as u64)?;
                for &b in block {
                    let d = estimate(a, b);
                    if d < best {
                        best = d;
                        aim = [b, a];
                    }
                }
            }
        }
    }
    let mut front = [BinaryHeap::new(), BinaryHeap::new()];
    let mut from = FxHashMap::<Node, (usize, Node)>::default();
    for (side, roots) in ends.into_iter().enumerate() {
        for node in roots {
            e.work
                .charge(10 + u64::from(front[side].len().max(1).ilog2()))?;
            if from.contains_key(&node) {
                continue;
            }
            from.insert(node, (side, node));
            front[side].push(Reverse((estimate(node, aim[side]), 0u64, node)));
        }
    }
    let vias = e.layer_policy.track_allowed(net, 0)
        && e.layer_policy.track_allowed(net, 1)
        && e.layer_policy.via_allowed(net, 0, 1)
        && !e.effective_rules.disallow_via_on(net, e.all_layers_slice());
    let mut side = 1;
    while *expanded < stop && from.len() < limit {
        side = 1 - side;
        let Some(Reverse((_, price, cur))) = front[side].pop() else {
            break;
        };
        *expanded += 1;
        e.work
            .charge(64 + u64::from(front[side].len().max(1).ilog2()))?;
        let (p, l) = cur;
        let short = [
            (1i64, 0i64),
            (-1, 0),
            (0, 1),
            (0, -1),
            (1, 1),
            (-1, -1),
            (1, -1),
            (-1, 1),
            (0, 0),
        ];
        let long = [
            (3, 0),
            (-3, 0),
            (0, 3),
            (0, -3),
            (3, 3),
            (-3, -3),
            (3, -3),
            (-3, 3),
        ];
        e.work.charge(64)?;
        for &(dx, dy) in long.iter().chain(&short) {
            let via = dx == 0 && dy == 0;
            let next = [p[0] + dx * pitch, p[1] + dy * pitch];
            if (0..2).any(|k| next[k] < bounds.min[k] || next[k] > bounds.max[k]) {
                continue;
            }
            let next_l = if via { 1 - l } else { l };
            let v = (next, next_l);
            let old = from.get(&v).copied();
            if old.is_some_and(|(s, _)| s == side) {
                continue;
            }
            let legal = if via {
                vias && e.legal_via(net, p, 0, 1, ViaKind::Through, &[])?.is_some()
            } else {
                e.legal_edge_on(net, l, p, next)?
            };
            if !legal {
                continue;
            }
            if old.is_some() {
                let collect = |mut j: Node| -> Vec<Node> {
                    let mut nodes = vec![j];
                    while from[&j].1 != j {
                        j = from[&j].1;
                        nodes.push(j);
                    }
                    nodes
                };
                let mut path = collect(cur);
                path.reverse();
                path.extend(collect(v));
                e.work.charge(12 * path.len() as u64)?;
                let mut edges = Vec::new();
                let mut i = 0;
                while i + 1 < path.len() {
                    let (a, l0) = path[i];
                    i += 1;
                    if l0 != path[i].1 {
                        if a != path[i].0 {
                            return Err(miss());
                        }
                        edges.push(PathEdge::Via(PlacedViaKey {
                            at: a,
                            start_layer: 0,
                            end_layer: 1,
                            kind: 0,
                        }));
                        continue;
                    }
                    let delta =
                        |u: Point, v: Point| [(v[0] - u[0]).signum(), (v[1] - u[1]).signum()];
                    let stride = delta(a, path[i].0);
                    while i + 1 < path.len()
                        && l0 == path[i + 1].1
                        && delta(path[i].0, path[i + 1].0) == stride
                    {
                        i += 1;
                    }
                    edges.push(PathEdge::Track {
                        start: a,
                        end: path[i].0,
                        layer: l0 as u8,
                    });
                }
                let out = e.operation(|tx| {
                    tx.engine.insert_edges(net, edges)?;
                    if tx.engine.components(net)?.len() != 1 {
                        return Err(miss());
                    }
                    Ok(())
                });
                match out {
                    Ok(()) => {
                        return Ok(());
                    }
                    Err(f) if f.status == Status::Unroutable => {
                        continue;
                    }
                    Err(f) => return Err(f),
                }
            }
            if from.len() >= limit {
                break;
            }
            let length = dx.unsigned_abs().max(dy.unsigned_abs());
            let cost = price
                + if via {
                    40
                } else if dx == 0 || dy == 0 {
                    10 * length
                } else {
                    14 * length
                };
            e.work
                .charge(8 + u64::from(front[side].len().max(1).ilog2()))?;
            front[side].push(Reverse((cost + estimate(v, aim[side]), cost, v)));
            from.insert(v, (side, cur));
        }
    }
    if *expanded >= stop {
        return Err(Failure::new(
            Status::BudgetExhausted,
            "local wave share exhausted",
        ));
    }
    Err(miss())
}
