#[path = "sampling_cluster.rs"]
mod cluster;
#[path = "sampling_displace.rs"]
mod displace;
#[path = "elastic.rs"]
mod elastic;
#[path = "sampling_launch.rs"]
mod launch;
#[path = "power_scan.rs"]
pub(crate) mod power_scan;
#[path = "predicted_fill.rs"]
mod predicted_fill;
#[path = "signal_scan.rs"]
pub(crate) mod signal_scan;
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
    fn push(&mut self, p: Point, layer: u8, parent: usize) -> Option<usize> {
        if !self.keys.insert((p, layer)) {
            return None;
        }
        let i = self.nodes.len();
        self.nodes.push(Node {
            p,
            layer,
            parent: Some(parent),
        });
        Some(i)
    }
    fn nearest(&self, engine: &Engine, p: Point, l: Option<u8>) -> Result<Option<usize>, Failure> {
        engine.work.charge(self.nodes.len() as u64)?;
        Ok(self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| l.is_none_or(|l| l == n.layer))
            .min_by_key(|(_, n)| dist(n.p, p))
            .map(|(i, _)| i))
    }
    fn neighbors(&self, engine: &Engine, p: Point, layer: u8) -> Result<Vec<usize>, Failure> {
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
            let key = (dist(node.p, p), i);
            if sectors[sector].is_none_or(|k| key < k) {
                sectors[sector] = Some(key)
            }
        }
        let mut choices: Vec<_> = sectors.into_iter().flatten().collect();
        choices.sort_unstable();
        Ok(choices.into_iter().map(|(_, i)| i).collect())
    }
    fn path(&self, mut i: usize, last: u8) -> Vec<PathEdge> {
        let mut edges = Vec::new();
        while let Some(j) = self.nodes[i].parent {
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
        edges.reverse();
        edges
    }
}
fn track(start: Point, end: Point, layer: u8) -> PathEdge {
    PathEdge::Track { start, end, layer }
}
fn dist(a: Point, b: Point) -> u64 {
    let dx = a[0].abs_diff(b[0]);
    let dy = a[1].abs_diff(b[1]);
    dx.max(dy) + dx.min(dy) / 2
}
fn vdc(mut k: u64, base: u64) -> f64 {
    let mut x = 0.;
    let mut scale = 1.;
    while k > 0 {
        scale /= base as f64;
        x += scale * (k % base) as f64;
        k /= base;
    }
    x
}
fn roots(engine: &Engine, net: u32) -> Result<Vec<BTreeSet<(Point, u8)>>, Failure> {
    let enabled = super::allowed_track_layers(engine, net)?;
    let mut all = Vec::new();
    let pitch = engine.input.rules.grid_nm;
    for group in engine.components(net)? {
        let mut e = BTreeSet::new();
        for c in group {
            let mask = c.layer_mask(engine.all_layers_slice());
            let mut pts = match c {
                Copper::Pad(p) => {
                    let c = p.copper_center();
                    let (lo, hi) = p.copper_bounds();
                    let mut pts = vec![c];
                    let size = [hi[0] - lo[0], hi[1] - lo[1]];
                    let span = size[0].max(size[1]);
                    let dirs = [
                        [1, 0],
                        [1, 1],
                        [0, 1],
                        [-1, 1],
                        [-1, 0],
                        [-1, -1],
                        [0, -1],
                        [1, -1],
                    ];
                    for d in dirs {
                        let mut low = 0;
                        let mut high = span;
                        while high - low > pitch.min(span / 12).max(1) {
                            let k = (low + high) / 2;
                            let q = [c[0] + k * d[0], c[1] + k * d[1]];
                            engine.work.charge(p.shape.parts().len() as u64)?;
                            if crate::geometry::track_near_pad(q, q, 0, 0, p, true) {
                                low = k
                            } else {
                                high = k
                            }
                        }
                        if low * 3 >= span {
                            pts.push([c[0] + low * d[0], c[1] + low * d[1]])
                        }
                    }
                    pts
                }
                Copper::Via(v) => vec![v.at],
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
                        e.insert((p, l as u8));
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
    salt: u64,
    round: u64,
) -> Result<Option<Vec<PathEdge>>, Failure> {
    let last = (engine.layer_count() - 1) as u8;
    let mut minima = vec![None; groups.len()];
    for (i, x) in groups.iter().enumerate() {
        for (j, y) in groups.iter().enumerate().skip(i + 1) {
            for &(p, l) in x {
                engine.work.charge(y.len() as u64)?;
                for &(q, m) in y {
                    let cost = dist(p, q) + (l != m) as u64 * engine.input.rules.grid_nm as u64;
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
    let mut pairs: Vec<_> = minima.into_iter().flatten().collect();
    if pairs.is_empty() {
        return Ok(None);
    }
    pairs.sort_unstable();
    let (_, a, b, i) = pairs[round as usize % pairs.len()];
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
    let span = dist(a, b) as i64;
    let width = engine
        .effective_rules
        .track_width_for(net, engine.layer_name(start.nodes[0].layer as usize))?;
    let advance = (width + engine.effective_rules.net(net).clearance_nm).max(pitch);
    let mut k = 0;
    while *expanded < limit {
        *expanded += 1;
        k += 1;
        let n = salt + k;
        let (tree, opp) = if k % 2 == 0 {
            (&mut start, &goal)
        } else {
            (&mut goal, &start)
        };
        let margin = (span / 2).max(4 * advance) * if k % 5 == 0 { 3 } else { 1 };
        let sample: Point = std::array::from_fn(|t| {
            let lo = (a[t].min(b[t]) - margin).max(engine.input.bounds.min[t]);
            let hi = (a[t].max(b[t]) + margin).min(engine.input.bounds.max[t]);
            lo + ((hi - lo) as f64 * vdc(n, [2, 3][t])) as i64
        });
        let face = (vdc(n, 5) * allowed.len() as f64) as u8;
        let from = match tree.nearest(engine, sample, Some(face))? {
            Some(i) => i,
            None => tree.nearest(engine, sample, None)?.unwrap(),
        };
        let base = tree.nodes[from];
        let mut active = vec![from];
        let mut q = sample;
        if k % 3 == 0 {
            if let Some(j) = opp.nearest(engine, base.p, Some(base.layer))? {
                q = opp.nodes[j].p;
            }
        }
        if q != base.p {
            let target = if engine.legal_edge_on(net, base.layer as usize, base.p, q)? {
                Some(q)
            } else {
                let length = dist(base.p, q);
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
                if let Some(j) = tree.push(p, base.layer, from) {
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
                    if let Some(j) = tree.push(top.p, l, site) {
                        active.push(j);
                    }
                }
            }
        }
        for j in active {
            let src = tree.nodes[j];
            let mut visible = None;
            for t in opp.neighbors(engine, src.p, src.layer)? {
                let dst = opp.nodes[t];
                if src.p == dst.p || engine.legal_edge_on(net, src.layer as usize, src.p, dst.p)? {
                    visible = Some(t);
                    break;
                }
            }
            let Some(t) = visible else {
                continue;
            };
            let dst = opp.nodes[t];

            let mut path = tree.path(j, last);
            if src.p != dst.p {
                path.push(track(src.p, dst.p, src.layer));
            }
            path.extend(opp.path(t, last).into_iter().rev().map(|edge| match edge {
                PathEdge::Track { start, end, layer } => track(end, start, layer),
                v => v,
            }));

            if !path.is_empty() {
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
                            while j < path.len()
                                && matches!(path[j],PathEdge::Track {layer:l,..} if layer==l)
                            {
                                j += 1;
                            }
                            let mut far = end;
                            let mut next = pos + 1;
                            for k in (pos + 1..j).rev() {
                                let PathEdge::Track { end, .. } = path[k] else {
                                    unreachable!()
                                };
                                if end != start
                                    && engine.legal_edge_on(net, layer as usize, start, end)?
                                {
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
                elastic::shorten(engine, net, &mut simple)?;
                return Ok(Some(simple));
            }
        }
        engine
            .work
            .search_storage(start.nodes.len() * 2 + goal.nodes.len() * 2)?;
    }
    Ok(None)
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

    let cutoff = if engine.measure_initial {
        limit.saturating_mul(4) / 5
    } else {
        limit
    };
    for round in 0..12 {
        let mut joins = 0;
        if round == 6 {
            let nets = units
                .iter()
                .filter_map(|u| {
                    if let RouteUnitId::SingleNet(n) = u.id {
                        u.rippable_by_single.then_some(n)
                    } else {
                        None
                    }
                })
                .collect();
            predicted_fill::stitch(engine, expanded, limit, &nets)?;
        }
        if (round == 3 || round == 6 || round == 9) && cutoff.saturating_sub(*expanded) > 2 * share
        {
            let stop = cutoff.min(limit.min(*expanded + (limit - *expanded) / 3));
            cluster::pass(engine, units, expanded, stop, round)?;
        }
        if cutoff.saturating_sub(*expanded) > share && round >= 5 && true {
            let stop = cutoff.min(limit.min(*expanded + (limit - *expanded) / 3));
            displace::exchange(engine, units, expanded, stop, round - 5)?;
        }

        for u in units {
            if engine.measure_initial
                && (*expanded >= cutoff
                    || engine.work.used() >= engine.input.limits.max_work.saturating_mul(4) / 5)
            {
                engine.capture_refill_draft()?;
                let mut boundary = Failure::new(
                    Status::BudgetExhausted,
                    "initial allocation reached the zone refill boundary",
                );
                boundary.expanded_states = *expanded;
                boundary.work_used = engine.work.used();
                return Err(boundary);
            }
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
                let groups = roots(engine, net)?;
                if groups.len() < 2 {
                    break;
                }
                let n = groups.len();
                let salt = net as u64 * 31 + round * 293 + joins * 7;
                let Some(edges) = connect(engine, net, &groups, expanded, end, salt, round)? else {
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
                match result {
                    Ok(()) => joins += 1,
                    Err(e) if e.status == Status::Unroutable => break,
                    Err(e) => return Err(e),
                }
            }
        }

        if *expanded >= limit {
            break;
        }
    }
    Ok(())
}
