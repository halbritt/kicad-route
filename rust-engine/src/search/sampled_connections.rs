//! Connect copper islands from both ends on deterministic low-discrepancy samples.
//! Search nodes retain their layer, parent and full continuous copper edge.
#[cfg(test)]
mod channel_tests;
#[cfg(feature = "cuda")]
mod device;
mod displaced;
pub(crate) mod drill_grid;
mod elastic;
mod launch;
mod predicted_fill;
use super::{Copper, Engine, Failure, PathEdge, PlacedViaKey, Point, ViaKind};
use crate::model::Status;
use crate::negotiate::{RouteUnitId, UnitSpec};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug)]
struct Node {
    p: Point,
    layer: u8,
    parent: Option<usize>,
}
struct Tree {
    nodes: Vec<Node>,
    keys: BTreeSet<(Point, u8)>,
}
impl Tree {
    fn new(keys: BTreeSet<(Point, u8)>) -> Self {
        Self {
            nodes: keys
                .iter()
                .map(|&(p, layer)| Node {
                    p,
                    layer,
                    parent: None,
                })
                .collect(),
            keys,
        }
    }
    fn push(
        &mut self,
        engine: &Engine,
        p: Point,
        layer: u8,
        parent: usize,
    ) -> Result<Option<usize>, Failure> {
        engine
            .work
            .charge(1 + self.keys.len().max(1).ilog2() as u64)?;
        if !self.keys.insert((p, layer)) {
            return Ok(None);
        }
        let i = self.nodes.len();
        self.nodes.push(Node {
            p,
            layer,
            parent: Some(parent),
        });
        Ok(Some(i))
    }
    fn nearest(&self, engine: &Engine, p: Point, l: Option<u8>) -> Result<Option<usize>, Failure> {
        #[cfg(feature = "route-trace")]
        let _scan = engine.work.observe(crate::trace::Cost::SampledTree);
        engine.work.charge(self.nodes.len() as u64)?;
        Ok(self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| l.is_none_or(|l| l == n.layer))
            .min_by_key(|(_, n)| distance(n.p, p))
            .map(|(i, _)| i))
    }
    // A nearer vertex behind a pin row must not hide a visible vertex
    // approaching the same terminal from the other side.
    fn neighbors(&self, engine: &Engine, p: Point, layer: u8) -> Result<Vec<usize>, Failure> {
        #[cfg(feature = "route-trace")]
        let _scan = engine.work.observe(crate::trace::Cost::SampledTree);
        engine.work.charge(self.nodes.len() as u64)?;
        let mut sectors = [None; 8];
        for (i, node) in self.nodes.iter().enumerate() {
            if node.layer != layer {
                continue;
            }
            let dx = node.p[0] - p[0];
            let dy = node.p[1] - p[1];
            let sector = (usize::from(dx < 0) << 2)
                + (usize::from(dy < 0) << 1)
                + usize::from(dx.abs() < dy.abs());
            let key = (distance(node.p, p), i);
            if sectors[sector].is_none_or(|k| key < k) {
                sectors[sector] = Some(key)
            }
        }
        let mut choices: Vec<_> = sectors.into_iter().flatten().collect();
        engine
            .work
            .charge(choices.len() as u64 * (1 + choices.len().max(1).ilog2() as u64))?;
        choices.sort_unstable();
        Ok(choices.into_iter().map(|(_, i)| i).collect())
    }
    fn path(&self, engine: &Engine, mut i: usize, last: u8) -> Result<Vec<PathEdge>, Failure> {
        let mut edges = Vec::new();
        while let Some(j) = self.nodes[i].parent {
            engine.work.charge(1)?;
            let a = self.nodes[j];
            let b = self.nodes[i];
            edges.push(if a.layer == b.layer {
                track(a.p, b.p, a.layer)
            } else {
                PathEdge::Via(PlacedViaKey {
                    at: b.p,
                    start_layer: 0,
                    end_layer: last,
                    kind: 0,
                })
            });
            i = j;
        }
        engine.work.charge(edges.len() as u64)?;
        edges.reverse();
        Ok(edges)
    }
}
fn track(start: Point, end: Point, layer: u8) -> PathEdge {
    PathEdge::Track { start, end, layer }
}
fn distance(a: Point, b: Point) -> u64 {
    let dx = a[0].abs_diff(b[0]);
    let dy = a[1].abs_diff(b[1]);
    dx.max(dy) + dx.min(dy) / 2
}
/// One coordinate of a deterministic Halton sequence.
fn radical_inverse(mut k: u64, base: u64) -> f64 {
    let mut x = 0.;
    let mut scale = 1.;
    while k > 0 {
        scale /= base as f64;
        x += scale * (k % base) as f64;
        k /= base;
    }
    x
}
fn allowed_launch_space(engine: &Engine) -> usize {
    // Two pads on either side, nine directions per pad and one node per layer.
    4 * 9 * (1 + engine.layer_count())
}
fn terminal_groups(engine: &Engine, net: u32) -> Result<Vec<BTreeSet<(Point, u8)>>, Failure> {
    grouped(engine, net, false)
}
fn grouped(
    engine: &Engine,
    net: u32,
    anchored: bool,
) -> Result<Vec<BTreeSet<(Point, u8)>>, Failure> {
    let enabled = super::allowed_track_layers(engine, net)?;
    let mut all = Vec::new();
    let pitch = engine.input.rules.grid_nm;
    let mut retained = 0usize;
    let mut groups = engine.components(net)?;
    if anchored {
        for g in &groups {
            engine.work.charge(1 + g.len() as u64)?;
        }
        groups.retain(|g| {
            g.iter().any(|c| match c {
                Copper::Track(t) => engine.copper.is_input_id(&t.id),
                Copper::Via(v) => engine.copper.is_input_id(&v.id),
                _ => true,
            })
        });
    }
    // A lone pad needs access to the wired component even when their copper
    // occupies different layers. Keep the track roots on their actual layers.
    let lone_pad_group = if groups.len() == 2 {
        groups.iter().enumerate().find_map(|(group, items)| {
            (items.len() == 1
                && matches!(items.first(), Some(Copper::Pad(_)))
                && groups[1 - group]
                    .iter()
                    .any(|item| matches!(item, Copper::Track(_))))
            .then_some(group)
        })
    } else {
        None
    };
    let mut terminals = Vec::new();
    if !engine.has_multilayer_refill || lone_pad_group.is_some() {
        for (g, items) in groups.iter().enumerate() {
            if engine.has_multilayer_refill && lone_pad_group != Some(g) {
                continue;
            }
            for &item in items {
                engine.work.charge(1)?;
                let point = match item {
                    Copper::Pad(p) => p.copper_center(),
                    Copper::Via(v) => v.at,
                    _ => continue,
                };
                terminals.push((g, item.layer_mask(engine.all_layers_slice()), point));
            }
        }
        engine.work.search_storage(terminals.len())?;
    }
    for (group_id, group) in groups.into_iter().enumerate() {
        let mut e = BTreeSet::new();
        for c in group {
            let mask = c.layer_mask(engine.all_layers_slice());
            engine.work.charge(1)?;
            let mut pts = match c {
                Copper::Pad(p) => {
                    let center = p.copper_center();
                    if !crate::geometry::point_in_pad(center, p) {
                        continue;
                    }
                    vec![center]
                }
                Copper::Via(v) => vec![v.at],
                // Stable, long straight traces can accept a branch at interior
                // grid points even when their ends are obstructed.
                Copper::Track(t) if !engine.has_multilayer_refill || lone_pad_group.is_some() => {
                    let mut landings = if engine.has_multilayer_refill {
                        vec![
                            t.start,
                            t.end,
                            [(t.start[0] + t.end[0]) / 2, (t.start[1] + t.end[1]) / 2],
                        ]
                    } else {
                        c.anchors(engine.input.bounds.min, pitch)
                    };
                    let dx = t.end[0] - t.start[0];
                    let dy = t.end[1] - t.start[1];
                    let (mut n, mut rem) = (dx.abs(), dy.abs());
                    while rem != 0 {
                        let r = n % rem;
                        n = rem;
                        rem = r;
                    }
                    if !engine.has_multilayer_refill && dx != 0 && dy != 0 {
                        // Only exact integer-nanometre points on the segment are
                        // terminal roots; off-centre rounded points can miss copper.
                        let span = dx.abs().max(dy.abs());
                        let stride = (pitch / (span / n)).max(1);
                        let steps = n / stride;
                        if steps >= 4 {
                            for k in [steps / 4, steps / 2, steps - (steps / 4)] {
                                let h = k * stride;
                                landings.push([t.start[0] + dx / n * h, t.start[1] + dy / n * h]);
                            }
                        }
                    }
                    let project_lone_pad = lone_pad_group.is_some_and(|g| g != group_id);
                    if n > 1 && (project_lone_pad || dx.abs().max(dy.abs()) >= 4 * pitch) {
                        // An exact interior point can provide a short T junction.
                        // The tree still checks every proposed track and via.
                        let vx = dx / n;
                        let vy = dy / n;
                        let denom =
                            i128::from(vx) * i128::from(vx) + i128::from(vy) * i128::from(vy);
                        let mut nearest = std::collections::BTreeMap::new();
                        for &(g, layers, p) in &terminals {
                            engine.work.charge(1)?;
                            if g == group_id || (layers & mask == 0 && lone_pad_group != Some(g)) {
                                continue;
                            }
                            let dot = i128::from(p[0] - t.start[0]) * i128::from(vx)
                                + i128::from(p[1] - t.start[1]) * i128::from(vy);
                            let k = (dot + denom / 2).div_euclid(denom);
                            if k <= 0 || k >= i128::from(n) {
                                continue;
                            }
                            let q = [t.start[0] + vx * k as i64, t.start[1] + vy * k as i64];
                            let key = (distance(p, q), q);
                            engine
                                .work
                                .charge(1 + nearest.len().max(1).ilog2() as u64)?;
                            let best = nearest.entry(g).or_insert(key);
                            *best = (*best).min(key);
                        }
                        landings.extend(nearest.into_values().map(|(_, q)| q));
                    }
                    landings
                }
                Copper::Track(t) => vec![
                    t.start,
                    t.end,
                    [(t.start[0] + t.end[0]) / 2, (t.start[1] + t.end[1]) / 2],
                ],
                Copper::ZoneFill { poly, .. } => poly
                    .outer
                    .iter()
                    .step_by((poly.outer.len() / 12).max(1))
                    .copied()
                    .collect(),
                c => c.anchors(engine.input.bounds.min, pitch),
            };
            pts.dedup();
            for (l, &ok) in enabled.iter().enumerate() {
                if ok && mask & (1 << l) != 0 {
                    for &p in &pts {
                        engine.work.charge(1 + e.len().max(1).ilog2() as u64)?;
                        if retained >= engine.input.limits.max_search_entries / 10 {
                            return Ok(Vec::new());
                        }
                        if e.insert((p, l as u8)) {
                            retained += 1;
                        }
                    }
                }
            }
        }
        all.push(e);
    }
    Ok(all)
}
fn connect(
    engine: &Engine,
    net: u32,
    groups: &[BTreeSet<(Point, u8)>],
    expanded: &mut u64,
    limit: u64,
    sequence_offset: u64,
    round: u64,
) -> Result<Option<Vec<PathEdge>>, Failure> {
    #[cfg(feature = "route-trace")]
    engine.work.enter(
        "sampled_join",
        Some(RouteUnitId::SingleNet(net)),
        groups.len(),
        *expanded,
    );
    let path = connect_inner(engine, net, groups, expanded, limit, sequence_offset, round);
    #[cfg(feature = "route-trace")]
    {
        let status = match &path {
            Ok(Some(_)) => Status::Complete,
            Ok(None) => Status::Unroutable,
            Err(e) => e.status,
        };
        engine.work.leave(
            *expanded,
            status,
            if status == Status::Complete {
                "path"
            } else {
                "failed"
            },
            None,
        );
    }
    path
}
type Minimum = (u64, Point, Point, usize);

fn nearest_components(
    groups: &[BTreeSet<(Point, u8)>],
    grid: u64,
    work: &crate::budget::WorkBudget,
    _comparisons: u64,
) -> Result<Vec<Option<Minimum>>, Failure> {
    #[cfg(feature = "cuda")]
    if let Some(minima) = device::accelerate(groups, grid, work, _comparisons) {
        if !work.try_replay(_comparisons) {
            // Reproduce the CPU's charge boundaries for polling and exhaustion.
            for (i, x) in groups.iter().enumerate() {
                for y in groups.iter().skip(i + 1) {
                    let units = y.len() as u64;
                    if !work.try_replay(units * x.len() as u64) {
                        for _ in x {
                            work.charge(units)?;
                        }
                    }
                }
            }
        }
        return Ok(minima);
    }
    scalar_minima(groups, grid, work)
}

fn scalar_minima(
    groups: &[BTreeSet<(Point, u8)>],
    grid: u64,
    work: &crate::budget::WorkBudget,
) -> Result<Vec<Option<Minimum>>, Failure> {
    let mut minima = vec![None; groups.len()];
    for (i, x) in groups.iter().enumerate() {
        for (j, y) in groups.iter().enumerate().skip(i + 1) {
            for &(p, l) in x {
                work.charge(y.len() as u64)?;
                for &(q, m) in y {
                    let cost = distance(p, q) + (l != m) as u64 * grid;
                    let k = (cost, p, q, i);
                    if minima[i].is_none_or(|v| k < v) {
                        minima[i] = Some(k)
                    }
                    let k = (cost, q, p, j);
                    if minima[j].is_none_or(|v| k < v) {
                        minima[j] = Some(k)
                    }
                }
            }
        }
    }
    Ok(minima)
}

fn connect_inner(
    engine: &Engine,
    net: u32,
    groups: &[BTreeSet<(Point, u8)>],
    expanded: &mut u64,
    limit: u64,
    sequence_offset: u64,
    round: u64,
) -> Result<Option<Vec<PathEdge>>, Failure> {
    let last = (engine.layer_count() - 1) as u8;
    // A large, already wired power net can expose thousands of terminals.
    // Skip the all-pairs census if it cannot fit in the remaining work share.
    let mut earlier = 0u64;
    let mut comparisons = 0u64;
    for group in groups {
        let count = group.len() as u64;
        comparisons = comparisons.saturating_add(earlier.saturating_mul(count));
        earlier = earlier.saturating_add(count);
    }
    if comparisons > engine.work.remaining() / 2 {
        return Ok(None);
    }
    let minima = nearest_components(
        groups,
        engine.input.rules.grid_nm as u64,
        &engine.work,
        comparisons,
    )?;
    engine
        .work
        .charge(groups.len() as u64 * (1 + groups.len().max(1).ilog2() as u64))?;
    let mut pairs: Vec<_> = minima.into_iter().flatten().collect();
    if pairs.is_empty() {
        return Ok(None);
    }
    pairs.sort_unstable();
    let (_, a, b, i) = pairs[round as usize % pairs.len()];
    // Roots, visited keys, predecessors, the two pending path buffers and
    // candidate endpoints all count against the operation's storage limit.
    let root_count = groups.iter().map(BTreeSet::len).sum::<usize>();
    let max_nodes = engine
        .input
        .limits
        .max_search_entries
        .saturating_sub(groups.len())
        / 10;
    if root_count.saturating_add(allowed_launch_space(engine)) >= max_nodes {
        return Ok(None);
    }
    // Copy the start set, order the opposing component roots into a new
    // set, and materialize one tree node per distinct root.
    let opposing = root_count - groups[i].len();
    engine.work.charge(
        root_count as u64
            + groups[i].len() as u64
            + opposing as u64 * (1 + opposing.max(1).ilog2() as u64),
    )?;
    let mut start = Tree::new(groups[i].clone());
    let mut goal = Tree::new(
        groups
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .flat_map(|(_, g)| g.iter().copied())
            .collect(),
    );
    let launch_limit = expanded.saturating_add((limit - *expanded) / 3);
    launch::launches(engine, net, &mut start, b, expanded, launch_limit)?;
    launch::launches(engine, net, &mut goal, a, expanded, launch_limit)?;
    let allowed = super::allowed_track_layers(engine, net)?;
    let pitch = engine.input.rules.grid_nm;
    let span = distance(a, b) as i64;
    let width = engine
        .effective_rules
        .track_width_for(net, engine.layer_name(start.nodes[0].layer as usize))?;
    let advance = (width + engine.effective_rules.net(net).clearance_nm).max(pitch);
    // Alternate trees. Periodically aim at the opposite tree and sample a
    // wider box so both direct connections and long detours are represented.
    let mut k = 0;
    while *expanded < limit {
        engine.work.charge(1)?;
        *expanded += 1;
        k += 1;
        let n = sequence_offset + k;
        let (tree, opposite) = if k % 2 == 0 {
            (&mut start, &goal)
        } else {
            (&mut goal, &start)
        };
        let margin = (span / 2).max(4 * advance) * if k % 5 == 0 { 3 } else { 1 };
        let sample: Point = std::array::from_fn(|t| {
            let lo = (a[t].min(b[t]) - margin).max(engine.input.bounds.min[t]);
            let hi = (a[t].max(b[t]) + margin).min(engine.input.bounds.max[t]);
            lo + ((hi - lo) as f64 * radical_inverse(n, [2, 3][t])) as i64
        });
        let face = (radical_inverse(n, 5) * allowed.len() as f64) as u8;
        let from = match tree.nearest(engine, sample, Some(face))? {
            Some(i) => i,
            None => match tree.nearest(engine, sample, None)? {
                Some(root) => root,
                None => return Ok(None),
            },
        };
        let base = tree.nodes[from];
        let mut active = vec![from];
        let mut q = sample;
        if k % 3 == 0 {
            if let Some(j) = opposite.nearest(engine, base.p, Some(base.layer))? {
                q = opposite.nodes[j].p;
            }
        }
        if q != base.p {
            let target = if engine.legal_edge_on(net, base.layer as usize, base.p, q)? {
                Some(q)
            } else {
                let length = distance(base.p, q);
                let steps = (length / (advance as u64 / 2).max(1)).max(1);
                let at = |j: u64| {
                    std::array::from_fn(|t| {
                        base.p[t]
                            + ((i128::from(q[t] - base.p[t]) * i128::from(j)) / i128::from(steps))
                                as i64
                    })
                };
                let (mut lo, mut hi) = (0, steps);
                while hi > lo + 1 {
                    let mid = (hi + lo) / 2;
                    if engine.legal_edge_on(net, base.layer as usize, base.p, at(mid))? {
                        lo = mid
                    } else {
                        hi = mid
                    }
                }
                (lo > 0).then(|| at(if k % 4 == 1 { (lo + 1) / 2 } else { lo }))
            };
            if let Some(p) = target {
                if let Some(j) = tree.push(engine, p, base.layer, from)? {
                    active.insert(0, j);
                }
            }
        }
        let site = active[0];
        let top = tree.nodes[site];
        if last > 0
            && !engine
                .effective_rules
                .disallow_via_on(net, engine.all_layers_slice())
            && engine
                .legal_via(net, top.p, 0, last as usize, ViaKind::Through, &[])?
                .is_some()
        {
            for l in 0..=last {
                if allowed[l as usize] && l != top.layer {
                    if let Some(j) = tree.push(engine, top.p, l, site)? {
                        active.push(j);
                    }
                }
            }
        }
        for j in active {
            let src = tree.nodes[j];
            let mut visible = None;
            for t in opposite.neighbors(engine, src.p, src.layer)? {
                let dst = opposite.nodes[t];
                if src.p == dst.p || engine.legal_edge_on(net, src.layer as usize, src.p, dst.p)? {
                    visible = Some(t);
                    break;
                }
            }
            let Some(t) = visible else {
                continue;
            };
            let dst = opposite.nodes[t];

            let mut path = tree.path(engine, j, last)?;
            if src.p != dst.p {
                path.push(track(src.p, dst.p, src.layer));
            }
            path.extend(
                opposite
                    .path(engine, t, last)?
                    .into_iter()
                    .rev()
                    .map(|edge| match edge {
                        PathEdge::Track { start, end, layer } => track(end, start, layer),
                        v => v,
                    }),
            );

            if !path.is_empty() {
                return simplify(engine, net, &path).map(Some);
            }
        }
        if start.nodes.len() + goal.nodes.len() + engine.layer_count() + 1 >= max_nodes {
            return Ok(None);
        }
    }
    Ok(None)
}
/// Pull each planar part of the tree path taut between its fixed vias.
fn simplify(engine: &Engine, net: u32, path: &[PathEdge]) -> Result<Vec<PathEdge>, Failure> {
    engine.work.charge(path.len() as u64)?;
    let mut simple = Vec::new();
    let mut pos = 0;
    while pos < path.len() {
        match path[pos] {
            PathEdge::Via(_) => {
                simple.push(path[pos]);
                pos += 1;
            }
            PathEdge::Track { start, end, layer } => {
                let mut j = pos + 1;
                while j < path.len() && matches!(path[j],PathEdge::Track {layer:l,..} if layer==l) {
                    j += 1;
                }
                let mut far = end;
                let mut next = pos + 1;
                for k in (pos + 1..j).rev() {
                    let PathEdge::Track { end, .. } = path[k] else {
                        unreachable!()
                    };
                    if end != start && engine.legal_edge_on(net, layer as usize, start, end)? {
                        far = end;
                        next = k + 1;
                        break;
                    }
                }
                simple.push(track(start, far, layer));
                pos = next;
            }
        }
    }
    // Release channel space before committing a sampled route. Each bend
    // and any shared through-via must clear both adjacent track segments.
    elastic::shorten(engine, net, &mut simple)?;
    Ok(simple)
}

// Diversify the bank-escape strategy on boards with multilayer pours.
// This strategy reserves exit space before spending the first surface share.
pub(crate) fn channel_search(engine: &Engine) -> bool {
    engine.strategy().bank_skew_first && engine.has_multilayer_refill
}
pub(crate) fn solve(
    engine: &mut Engine,
    units: &[UnitSpec],
    expanded: &mut u64,
    limit: u64,
) -> Result<(), Failure> {
    let share = engine.surface_search_share.unwrap_or(0);
    if share == 0 {
        return Ok(());
    }

    // The first three passes grow the allowance from one third to one full
    // per-join share. Later passes vary the source island and sample phase.
    // A refill can split a single plane into several islands after a track
    // moves. The exchange's component count certifies a gain only when all
    // of the geometry used for that count stays fixed during the exchange.
    let fixed_fills = !engine.input.zones.iter().any(|zone| zone.refillable);
    let channels = channel_search(engine);
    for round in 0..12 {
        let mut joins = 0;
        if !fixed_fills && round == 6 && *expanded < limit {
            let nets = units
                .iter()
                .filter_map(|unit| match unit.id {
                    RouteUnitId::SingleNet(net) if unit.rippable_by_single => Some(net),
                    _ => None,
                })
                .collect();
            predicted_fill::stitch(engine, expanded, limit, &nets)?;
        }
        let round_start = *expanded;
        // Include displaced traces in a joint repair after the inexpensive
        // direct joins have had a turn. Keep the remaining search allowance
        // available for nets outside the repair.
        if (fixed_fills || channels) && matches!(round, 3 | 6 | 9) && *expanded < limit {
            let stop = *expanded + (limit - *expanded) / 3;
            displaced::repair(engine, units, expanded, stop, round)?;
            // Probe only the neighborhood of a still-separated terminal.
            // This consumes a fraction of the remaining batch, not a fresh allowance.
            if channels && round == 9 && *expanded < limit {
                let end = *expanded + (limit - *expanded) / 2;
                displaced::local(engine, units, expanded, end, round)?;
            }
        }

        for u in units {
            let RouteUnitId::SingleNet(net) = u.id else {
                continue;
            };
            if !u.rippable_by_single {
                continue;
            }
            let end = (*expanded + share * (1 + round.min(3)) / 3).min(limit);
            loop {
                if *expanded >= end {
                    break;
                }
                let groups = terminal_groups(engine, net)?;
                if groups.len() < 2 {
                    break;
                }
                let n = groups.len();
                let sequence_offset = net as u64 * 31 + round * 293 + joins * 7;
                #[cfg(feature = "route-trace")]
                engine
                    .work
                    .enter("sampled_attempt", Some(u.id), n, *expanded);
                let path = connect(engine, net, &groups, expanded, end, sequence_offset, round);
                #[cfg(feature = "route-trace")]
                if !matches!(&path, Ok(Some(_))) {
                    engine.work.leave(
                        *expanded,
                        path.as_ref().err().map_or(Status::Unroutable, |e| e.status),
                        "failed",
                        None,
                    );
                }
                let Some(edges) = path? else {
                    break;
                };
                let result = engine
                    .transaction(|tx| -> Result<(), Failure> {
                        tx.engine.insert_edges(net, edges)?;
                        if tx.engine.components(net)?.len() >= n {
                            return Err(Failure::new(
                                Status::Unroutable,
                                "sample did not join two copper islands",
                            ));
                        }
                        Ok(())
                    })
                    .map_err(Failure::from);
                #[cfg(feature = "route-trace")]
                engine.work.leave(
                    *expanded,
                    result.as_ref().err().map_or(Status::Complete, |e| e.status),
                    if result.is_ok() { "commit" } else { "rollback" },
                    None,
                );
                match result {
                    Ok(()) => joins += 1,
                    Err(e) if e.status == Status::Unroutable => break,
                    Err(e) => return Err(e),
                }
            }
        }
        if channels && round == 9 && *expanded < limit.saturating_sub(share) {
            displaced::planar_pass(engine, units, expanded, limit - share)?;
            displaced::shove(engine, units, expanded, limit - share)?;
            displaced::pare(engine, units, expanded, limit - share)?;
            break;
        }
        if *expanded >= limit || round_start == *expanded {
            break;
        }
    }
    Ok(())
}

// Temporary clearance protection for the long-axis fanout of a surface pad.
// The protected channel is removed BEFORE the net is routed, even if no
// allowance remains. A hard error rolls back the enclosing transaction.
pub(crate) fn reserve(
    engine: &mut Engine,
    units: &[UnitSpec],
    expanded: &mut u64,
    limit: u64,
) -> Result<BTreeSet<u32>, Failure> {
    let mut held = BTreeSet::new();
    let n = engine.input.pads.len();
    if n > engine.limits().max_search_entries / 8 {
        return Ok(held);
    }
    let log = 1 + n.max(1).ilog2() as u64;
    engine.work.charge(n as u64 * (2 + log))?;
    let mut bounds = std::collections::BTreeMap::new();
    for p in &engine.input.pads {
        let Some(id) = p.footprint_ref.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let (lo, hi) = bounds.entry(id).or_insert((p.at, p.at));
        for a in 0..2 {
            lo[a] = lo[a].min(p.at[a]);
            hi[a] = hi[a].max(p.at[a]);
        }
    }
    let mut proposals = Vec::new();
    for unit in units {
        engine.work.charge(1)?;
        let RouteUnitId::SingleNet(net) = unit.id else {
            continue;
        };
        if !unit.rippable_by_single || engine.copper.has_generated_for_net(net) {
            continue;
        }
        let groups = engine.components(net)?;
        if groups.len() < 2 {
            continue;
        }
        let Ok((diameter, _)) =
            engine
                .effective_rules
                .via_dims_for(net, false, engine.all_layers_slice())
        else {
            continue;
        };
        let gap = engine.effective_rules.net(net).clearance_nm;
        let allowed = super::allowed_track_layers(engine, net)?;
        for g in &groups {
            engine.work.charge(1 + log)?;
            let [Copper::Pad(p)] = g.as_slice() else {
                continue;
            };
            if p.drill.is_some() {
                continue;
            }
            let mask = Copper::Pad(p).layer_mask(engine.all_layers_slice());
            if !mask.is_power_of_two() || !allowed[mask.trailing_zeros() as usize] {
                continue;
            }
            let Some((lo, hi)) = p.footprint_ref.as_deref().and_then(|k| bounds.get(k)) else {
                continue;
            };
            let (left, right) = p.copper_bounds();
            let size = [right[0] - left[0], right[1] - left[1]];
            if size[0] == size[1] {
                continue;
            }
            let axis = usize::from(size[1] > size[0]);
            let center = p.copper_center();
            let side = 2 * center[axis] - lo[axis] - hi[axis];
            if side == 0 || !crate::geometry::point_in_pad(center, p) {
                continue;
            }
            let mut end = center;
            let reach = (diameter + 1) / 2 + gap;
            end[axis] = if side > 0 {
                right[axis] + reach
            } else {
                left[axis] - reach
            };
            proposals.push((net, mask.trailing_zeros() as u8, center, end));
        }
    }
    for (net, face, center, end) in proposals {
        if *expanded >= limit {
            break;
        }
        *expanded += 1;
        engine.work.charge(1 + log)?;
        if engine.legal_edge_on(net, face as usize, center, end)? {
            engine.insert_edges(net, vec![track(center, end, face)])?;
            held.insert(net);
        }
    }
    Ok(held)
}
