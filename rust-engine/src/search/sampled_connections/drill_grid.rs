//! Route drilled terminals on a sparse rectilinear grid. Grid occupancy is
//! only a proposal filter. Every join must pass continuous clearance and
//! reduce the exact component count in a transaction. The native repair
//! request includes the first pass as fixed copper and the measured fill.
use super::{
    distance, track, Copper, Engine, Failure, PathEdge, PlacedViaKey, Point, RouteUnitId, Status,
    UnitSpec,
};
use crate::model::Bounds;
use std::collections::BTreeSet;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap},
};

const STOP: u32 = u32::MAX;

fn contains(b: Bounds, p: Point, margin: i64) -> bool {
    (0..2).all(|k| b.min[k] + margin <= p[k] && p[k] <= b.max[k] - margin)
}

// Disjoint outlines can contain spare panels or mechanical parts. Reserve
// the sampled grid for the regions with terminals in this pass. These
// boxes are a coarse filter only. The outline still governs every edge.
fn terminal_regions(e: &Engine, nets: &BTreeSet<u32>) -> Result<Vec<Bounds>, Failure> {
    let Some(shape) = &e.input.board_outline else {
        return Ok(Vec::new());
    };
    if e.layer_count() != 2 || shape.polygons.len() < 2 {
        return Ok(Vec::new());
    }
    let mut regions = Vec::new();
    for poly in &shape.polygons {
        e.work
            .charge(8 * poly.outer.len() as u64 + 4 * e.input.pads.len() as u64 + 32)?;
        let Some(&first) = poly.outer.first() else {
            continue;
        };
        let mut b = Bounds {
            min: first,
            max: first,
        };
        for p in &poly.outer {
            for k in 0..2 {
                b.min[k] = b.min[k].min(p[k]);
                b.max[k] = b.max[k].max(p[k]);
            }
        }
        if e.input
            .pads
            .iter()
            .any(|p| nets.contains(&p.net) && contains(b, p.copper_center(), 0))
        {
            regions.push(b);
        }
    }
    Ok(regions)
}

fn extent(regions: &[Bounds], fallback: Bounds) -> Bounds {
    regions
        .iter()
        .copied()
        .reduce(|a, b| Bounds {
            min: [0, 1].map(|k| a.min[k].min(b.min[k])),
            max: [0, 1].map(|k| a.max[k].max(b.max[k])),
        })
        .unwrap_or(fallback)
}

// The two axes keep at least one pitch between consecutive coordinates.
// Find the smallest pitch whose worst-case grid fits before allocating it.
fn fitting_pitch(span: [i64; 2], mut pitch: i64, cells: usize) -> Option<i64> {
    if cells == 0 || pitch <= 0 {
        return None;
    }
    let mut hi = span[0].max(span[1]) + 1;
    while pitch < hi {
        let mid = pitch + (hi - pitch) / 2;
        let [nx, ny] = span.map(|d| (d / mid + 1) as usize);
        if nx.saturating_mul(ny) > cells {
            pitch = mid + 1;
        } else {
            hi = mid;
        }
    }
    Some(pitch)
}

// A grid edge costs ten. Convert the engine's via price from ordinary
// routing steps to these coarser steps, rounding up to a positive cost.
fn grid_via_cost(base: u64, grid_nm: i64, pitch: i64) -> usize {
    let scaled = (10 * u128::from(base) * grid_nm as u128).div_ceil(pitch as u128);
    usize::try_from(scaled).unwrap_or(usize::MAX).max(1)
}

// Claim centers of narrow channels before filling the remaining intervals.
// Preserve a full track pitch even when location preferences compete.
fn axis(e: &Engine, bounds: Bounds, k: usize, pitch: i64, clear: i64) -> Result<Vec<i64>, Failure> {
    let edge = e.input.rules.edge_clearance_nm.max(clear) + pitch / 2;
    let lo = bounds.min[k] + edge;
    let hi = bounds.max[k] - edge;
    let mut rows = BTreeMap::new();
    let mut lands = BTreeMap::<i64, usize>::new();
    for p in &e.input.pads {
        let (a, b) = p.copper_bounds();
        let center = p.copper_center();
        *lands.entry(center[k]).or_default() += 1;
        rows.entry(center[1 - k])
            .or_insert_with(Vec::new)
            .push((a[k], b[k]));
    }
    let mut slots = BTreeMap::<i64, usize>::new();
    for row in rows.values_mut() {
        row.sort_unstable();
        for pair in row.windows(2) {
            let (a, b) = (pair[0].1, pair[1].0);
            if b - a >= 2 * clear && b - a < 2 * clear + pitch {
                *slots.entry((a + b) / 2).or_default() += 1;
            }
        }
    }
    let mut coord = BTreeSet::new();
    for candidates in [slots, lands] {
        let mut sorted: Vec<_> = candidates
            .into_iter()
            .map(|(x, n)| (Reverse(n), x))
            .collect();
        sorted.sort_unstable();
        for (_, x) in sorted {
            if x >= lo && x <= hi && coord.range(x - pitch + 1..x + pitch).next().is_none() {
                coord.insert(x);
            }
        }
    }
    let mut x = lo;
    let mut result = Vec::new();
    for y in coord {
        while x <= y - pitch {
            result.push(x);
            x += pitch;
        }
        result.push(y);
        x = y + pitch;
    }
    while x <= hi {
        result.push(x);
        x += pitch;
    }
    Ok(result)
}
fn closest(v: &[i64], p: i64) -> usize {
    let i = v.partition_point(|x| *x < p).min(v.len() - 1);
    if i > 0 && v[i].abs_diff(p) > v[i - 1].abs_diff(p) {
        i - 1
    } else {
        i
    }
}
struct DrillGrid {
    x: Vec<i64>,
    y: Vec<i64>,
    w: usize,
    n: usize,
    l: usize,
    owner: Vec<u32>,
    no_via: Vec<bool>,
    seen: Vec<u32>,
    parent: Vec<usize>,
    score: Vec<usize>,
    round: u32,
    via_cost: usize,
    via_track: i64,
    via_via: i64,
}
impl DrillGrid {
    fn xy(&self, i: usize) -> (usize, usize) {
        (i % self.w, (i % self.n) / self.w)
    }
    fn point(&self, i: usize) -> Point {
        let (x, y) = self.xy(i);
        [self.x[x], self.y[y]]
    }
    fn pad(&self, p: Point) -> usize {
        closest(&self.x, p[0]) + self.w * closest(&self.y, p[1])
    }
    fn area(
        &mut self,
        a: Point,
        b: Point,
        r: i64,
        net: u32,
        layers: std::ops::Range<usize>,
    ) -> usize {
        let x0 = self.x.partition_point(|x| *x < a[0] - r);
        let x1 = self.x.partition_point(|x| *x <= b[0] + r);
        let y0 = self.y.partition_point(|x| *x < a[1] - r);
        let y1 = self.y.partition_point(|x| *x <= b[1] + r);
        for y in y0..y1 {
            for x in x0..x1 {
                let p = y * self.w + x;
                if net == 0 {
                    self.no_via[p] = true;
                } else {
                    for z in layers.clone() {
                        let f = &mut self.owner[p + z * self.n];
                        *f = if *f == 0 || *f == net { net } else { STOP };
                    }
                }
            }
        }
        (x1 - x0) * (y1 - y0) * layers.len().max(1)
    }
    // Seed both ends from all the grid positions of their existing trees.
    // A join through a third pad can make a later request redundant.
    fn tree(
        &self,
        e: &Engine,
        net: u32,
        a: usize,
        b: usize,
        survey: bool,
    ) -> Result<Option<(Vec<usize>, Vec<usize>)>, Failure> {
        let mut sides = [Vec::new(), Vec::new()];
        for items in e.components(net)? {
            e.work.charge(1 + items.len() as u64 * 24)?;
            let mut flags = 0;
            for c in &items {
                if let Copper::Pad(p) = c {
                    let pt = self.pad(p.copper_center());
                    flags |= usize::from(pt == a) | (usize::from(pt == b) << 1);
                }
            }
            if flags == 3 {
                return Ok(None);
            }
            if flags == 0 {
                continue;
            }
            let dest = &mut sides[flags - 1];
            for c in items {
                match c {
                    Copper::Track(t) => {
                        let Some(z) = e.layer_index(&t.layer) else {
                            continue;
                        };
                        let x = self.pad(t.start) + z * self.n;
                        let y = self.pad(t.end) + z * self.n;
                        let inc = if t.start[0] == t.end[0] { self.w } else { 1 };
                        if t.start[0] != t.end[0] && t.start[1] != t.end[1] {
                            continue;
                        }
                        let points = (x.min(y)..=x.max(y)).step_by(inc);
                        e.work.charge(1 + (x.abs_diff(y) / inc) as u64)?;
                        dest.extend(points);
                    }
                    Copper::Pad(p) => {
                        let i = self.pad(p.copper_center());
                        if survey {
                            let mask = c.layer_mask(e.all_layers_slice());
                            dest.extend(
                                (0..self.l)
                                    .filter(|l| mask & (1 << l) != 0)
                                    .map(|l| l * self.n + i),
                            );
                        } else {
                            dest.extend((0..self.l).map(|l| l * self.n + i));
                        }
                    }
                    Copper::Via(v) => {
                        let i = self.pad(v.at);
                        dest.extend((0..self.l).map(|l| l * self.n + i));
                    }
                    _ => {}
                }
            }
            e.work
                .charge((2 + dest.len().max(1).ilog2() as u64) * dest.len() as u64)?;
            dest.sort_unstable();
            dest.dedup();
        }
        let [x, y] = sides;
        Ok(Some((x, y)))
    }
    fn lineage(&self, mut j: usize) -> Vec<usize> {
        let mut path = vec![j];
        while j != self.parent[j] {
            j = self.parent[j];
            path.push(j);
        }
        path
    }
    // Each front owns its labels until the two touch. Epochs reuse the
    // allocated arrays without clearing the board between requests.
    fn meet(
        &mut self,
        e: &Engine,
        net: u32,
        sources: &[usize],
        goals: &[usize],
        origin: usize,
        goal: usize,
        exp: &mut u64,
        end: u64,
        check_clearance: bool,
    ) -> Result<Option<Vec<usize>>, Failure> {
        let mut queues = [BinaryHeap::new(), BinaryHeap::new()];
        self.round += 2;
        let n = self.n;
        let w = self.w;
        let aim = [self.xy(goal), self.xy(origin)];
        let slope = 40;
        let point = |i: usize| [self.x[i % w], self.y[(i % n) / w]];

        for (side, roots) in [sources, goals].iter().enumerate() {
            let (gx, gy) = aim[side];
            e.work
                .charge(roots.len() as u64 * (2 + roots.len().max(1).ilog2() as u64))?;
            for &i in *roots {
                if self.owner[i] != 0 && self.owner[i] != net {
                    continue;
                }
                let (x, y) = self.xy(i);
                self.seen[i] = self.round - side as u32;
                self.parent[i] = i;
                self.score[i] = 0;
                queues[side].push(Reverse((
                    slope * (x.abs_diff(gx) + y.abs_diff(gy)),
                    0usize,
                    (i / n),
                    i,
                )));
            }
        }
        let mut side = 1;
        while *exp < end {
            side = 1 - side;
            if queues[0].len() + queues[1].len() > self.owner.len() {
                return Ok(None);
            }
            let q = &mut queues[side];
            let Some(Reverse((_, g, _, i))) = q.pop() else {
                break;
            };
            e.work
                .charge((7 + self.l as u64) * (1 + q.len().max(1).ilog2() as u64))?;
            if g != self.score[i] {
                side = 1 - side;
                continue;
            }
            *exp += 1;
            let (x, y) = self.xy(i);
            let (gx, gy) = aim[side];
            let prior = i.abs_diff(self.parent[i]);
            let turn = if prior == 0 || prior >= n { 0 } else { 7 };
            // Both faces are available to each plated through-hole terminal.
            let penalty = usize::from(self.l > 2);
            let mut meet = None;
            let mut advance = |j: usize, cost: usize| -> Result<(), Failure> {
                if meet.is_some() || (self.owner[j] != 0 && self.owner[j] != net) {
                    return Ok(());
                }
                let score = g.saturating_add(cost);
                if self.seen[j] == self.round - side as u32 && self.score[j] <= score {
                    return Ok(());
                }
                if check_clearance {
                    let legal = if i / n == j / n {
                        e.legal_edge_on(net, i / n, point(i), point(j))?
                    } else {
                        e.legal_via(
                            net,
                            point(i),
                            0,
                            self.l - 1,
                            crate::model::ViaKind::Through,
                            &[],
                        )?
                        .is_some()
                    };
                    if !legal {
                        return Ok(());
                    }
                }
                if self.seen[j] == self.round - (1 - side) as u32 {
                    meet = Some(j);
                    return Ok(());
                }
                let h = (j % w).abs_diff(gx) + ((j % n) / w).abs_diff(gy);
                self.seen[j] = self.round - side as u32;
                self.parent[j] = i;
                self.score[j] = score;
                q.push(Reverse((score.saturating_add(slope * h), score, j / n, j)));
                Ok(())
            };
            let hx =
                10 + if prior != 1 { turn } else { 0 } + if (i / n) % 2 != 0 { penalty } else { 0 };
            let hy =
                10 + if prior != w { turn } else { 0 } + if (i / n) % 2 == 0 { penalty } else { 0 };
            if x > 0 {
                advance(i - 1, hx)?
            }
            if x + 1 < w {
                advance(i + 1, hx)?
            }
            if y > 0 {
                advance(i - w, hy)?
            }
            if y + 1 < self.y.len() {
                advance(i + w, hy)?
            }
            if !self.no_via[i % n] {
                for l in 0..self.l {
                    if l != i / n {
                        advance(i % n + l * n, self.via_cost)?
                    }
                }
            }
            if let Some(j) = meet {
                let mut p = self.lineage(i);
                p.reverse();
                p.extend(self.lineage(j));
                e.work.charge(3 * p.len() as u64)?;
                return Ok(Some(p));
            }
        }
        Ok(None)
    }
    fn edges(&self, path: &[usize]) -> Vec<PathEdge> {
        let mut edges = Vec::new();
        let mut lo = 0;
        while lo + 1 < path.len() {
            let a = path[lo];
            let mut hi = lo + 1;
            if a / self.n != path[hi] / self.n {
                edges.push(PathEdge::Via(PlacedViaKey {
                    at: self.point(a),
                    start_layer: 0,
                    end_layer: self.l as u8 - 1,
                    kind: 0,
                }));
            } else {
                let diff = a.abs_diff(path[hi]);
                while hi + 1 < path.len() && path[hi].abs_diff(path[hi + 1]) == diff {
                    hi += 1;
                }
                edges.push(track(
                    self.point(a),
                    self.point(path[hi]),
                    (a / self.n) as u8,
                ));
            }
            lo = hi;
        }
        edges
    }
    fn update(&mut self, e: &Engine, path: &[usize], net: u32) -> Result<(), Failure> {
        for &i in path {
            self.owner[i] = net;
            let p = self.point(i);
            let cost = self.area(p, p, self.via_track, 0, 0..0);
            e.work.charge(cost as u64 + 20)?;
        }
        for pair in path.windows(2) {
            if pair[0] / self.n != pair[1] / self.n {
                let p = self.point(pair[0]);
                let cost = self.area(p, p, self.via_via, 0, 0..0)
                    + self.area(p, p, self.via_track, net, 0..self.l);
                e.work.charge(cost as u64 + 40)?;
            }
        }
        Ok(())
    }
}
pub(crate) fn seed(
    e: &mut Engine,
    units: &[UnitSpec],
    exp: &mut u64,
    limit: u64,
) -> Result<(), Failure> {
    seed_grid(e, units, exp, limit, false)
}

/// Survey a mixed surface-mount and drilled board before deciding net
/// order. Only the measured path may test a trace near a thermal spoke
/// without reserving the entire relief envelope on the coarse grid.
/// The trace still has to pass continuous clearance and native refill.
pub(crate) fn survey(
    e: &mut Engine,
    units: &[UnitSpec],
    exp: &mut u64,
    limit: u64,
) -> Result<(), Failure> {
    seed_grid(e, units, exp, limit, true)
}

fn seed_grid(
    e: &mut Engine,
    units: &[UnitSpec],
    exp: &mut u64,
    limit: u64,
    survey: bool,
) -> Result<(), Failure> {
    let layer_count = e.layer_count();
    let two_layer = layer_count == 2;
    let refilled = e.input_copper == crate::InputCopper::RefilledDraft;
    if e.measured_repair.is_some()
        || (!two_layer
            && !refilled
            && (!e.copper.input().is_empty() || !e.copper.input_vias().is_empty()))
    {
        return Ok(());
    }
    // Both in-memory and freshly loaded first passes can need plane joins.
    // The repair adds copper without ever lifting the first pass's tracks.
    let repair = !two_layer && (refilled || e.copper.generated().next().is_some());

    let mut points = BTreeMap::<u32, Vec<Point>>::new();
    let mut ids = BTreeSet::new();
    for u in units {
        if let RouteUnitId::SingleNet(net) = u.id {
            if u.rippable_by_single && (repair == e.input.zones.iter().any(|z| z.net == net)) {
                ids.insert(net);
            }
        }
    }
    let Some(&first) = ids.first() else {
        return Ok(());
    };
    let Ok(width) = e
        .effective_rules
        .track_width_for(first, &e.all_layers_slice()[0])
    else {
        return Ok(());
    };
    let gap = e.effective_rules.net(first).clearance_nm;
    let Ok((diam, _)) = e
        .effective_rules
        .via_dims_for(first, false, e.all_layers_slice())
    else {
        return Ok(());
    };
    let pitch = width + gap + 1;
    let clearance = (width + 1) / 2 + gap;
    let count = e.input.pads.len();
    let cap = e.limits().max_search_entries;
    let regions = terminal_regions(e, &ids)?;
    let bounds = extent(&regions, e.input.bounds);
    let grid_cap = cap.saturating_sub(regions.len());
    let pitch = if two_layer {
        let span = [0, 1].map(|k| bounds.max[k] - bounds.min[k]);
        let Some(pitch) = fitting_pitch(span, pitch, grid_cap / (7 * layer_count + 1)) else {
            return Ok(());
        };
        pitch
    } else {
        pitch
    };
    if *exp >= limit
        || count > cap / 16
        || pitch <= 0
        || [0, 1]
            .iter()
            .any(|&k| bounds.max[k].abs_diff(bounds.min[k]) / pitch as u64 >= cap as u64 / 16)
    {
        return Ok(());
    }
    e.work
        .charge(units.len() as u64 * (e.input.zones.len() as u64 + 8))?;
    e.work.charge(100 * count as u64)?;
    let x = axis(e, bounds, 0, pitch, clearance)?;
    let y = axis(e, bounds, 1, pitch, clearance)?;
    let w = x.len();
    let n = w * y.len();
    let size = n * layer_count;
    if n == 0 || 7 * size + n > grid_cap {
        return Ok(());
    }
    e.work.search_storage(7 * size + n + regions.len())?;
    e.work.charge((4 * size + n) as u64)?;
    let mut m = DrillGrid {
        x,
        y,
        w,
        n,
        l: layer_count,
        owner: vec![0; size],
        no_via: vec![false; n],
        seen: vec![0; size],
        parent: vec![0; size],
        score: vec![0; size],
        round: 0,
        via_cost: if two_layer {
            grid_via_cost(e.base_via_cost(), e.input.rules.grid_nm, pitch)
        } else {
            65
        },
        via_track: (diam + width + 1) / 2 + gap,
        via_via: diam + gap,
    };
    if !regions.is_empty() {
        e.work.charge(n as u64 * (2 + 2 * regions.len() as u64))?;
        let margin = e.input.rules.edge_clearance_nm + (width + 1) / 2;
        for i in 0..n {
            let p = m.point(i);
            if !regions.iter().any(|&r| contains(r, p, margin)) {
                m.no_via[i] = true;
                for l in 0..layer_count {
                    m.owner[i + n * l] = STOP;
                }
            }
        }
    }
    for pad in &e.input.pads {
        let (a, b) = pad.copper_bounds();
        let id = if ids.contains(&pad.net) {
            pad.net
        } else {
            STOP
        };
        if id == STOP {
            for zone in &e.input.zones {
                if zone.net != pad.net
                    || !matches!(
                        zone.connection,
                        crate::model::ZoneConnection::Thermal
                            | crate::model::ZoneConnection::ThtThermal
                    )
                {
                    continue;
                }
                if matches!(pad.zone_connection, crate::model::PadZoneConnection::Solid) {
                    continue;
                }
                let radius = zone.thermal_gap_nm + zone.local_clearance_nm + zone.min_thickness_nm;
                for (l, name) in e.all_layers_slice().iter().enumerate() {
                    if !survey && zone.layers.contains(name) {
                        let cost = m.area(a, b, radius + width / 2, STOP, l..l + 1);
                        e.work.charge(cost as u64 + 20)?;
                    }
                }
                let cost = m.area(a, b, radius + diam / 2, 0, 0..0);
                e.work.charge(cost as u64 + 20)?;
            }
        }
        if id != STOP {
            points.entry(id).or_default().push(pad.copper_center());
        }
        let keepout = if survey {
            let mask = Copper::Pad(pad).layer_mask(e.all_layers_slice());
            (0..layer_count)
                .filter(|l| mask & (1 << l) != 0)
                .map(|l| m.area(a, b, clearance, id, l..l + 1))
                .sum()
        } else {
            m.area(a, b, clearance, id, 0..layer_count)
        };
        let cost = keepout + m.area(a, b, diam / 2 + gap, 0, 0..0);
        e.work.charge(cost as u64 + 50)?;
    }
    for h in &e.input.holes {
        let (a, b) = h.shape.bounds(h.at);
        let r = gap.max(e.input.rules.hole_clearance_nm);
        let cost =
            m.area(a, b, r + width / 2, STOP, 0..layer_count) + m.area(a, b, r + diam / 2, 0, 0..0);
        e.work.charge(cost as u64 + 50)?;
    }
    if repair || two_layer {
        for t in e.copper.tracks() {
            let Some(l) = e.layer_index(&t.layer) else {
                continue;
            };
            let a = [0, 1].map(|k| t.start[k].min(t.end[k]));
            let b = [0, 1].map(|k| t.start[k].max(t.end[k]));
            let cost = m.area(
                a,
                b,
                (t.width_nm + width + 1) / 2 + gap,
                if t.net == 0 { STOP } else { t.net },
                l..l + 1,
            ) + m.area(a, b, (t.width_nm + diam + 1) / 2 + gap, 0, 0..0);
            e.work.charge(cost as u64 + 45)?;
        }
        for v in e.copper.vias() {
            let cost = m.area(
                v.at,
                v.at,
                (v.diameter_nm + width + 1) / 2 + gap,
                if v.net == 0 { STOP } else { v.net },
                0..layer_count,
            ) + m.area(v.at, v.at, (v.diameter_nm + diam + 1) / 2 + gap, 0, 0..0);
            e.work.charge(cost as u64 + 45)?;
        }
        if repair {
            return m.stitch(e, &ids, exp, limit);
        }
    }
    // Kruskal supplies a spanning set of pad pairs. Route shorter links
    // across all nets first, then share unused search among failed pairs.
    let mut jobs = Vec::new();
    for (&net, ps) in &points {
        let pair_count = ps.len().saturating_mul(ps.len().saturating_sub(1)) / 2;
        if pair_count > cap / 8 {
            return Ok(());
        }
        e.work.charge(pair_count as u64 * (ps.len() as u64 + 16))?;
        let mut root: Vec<_> = (0..ps.len()).collect();
        let mut pairs = Vec::new();
        for (i, &a) in ps.iter().enumerate() {
            for (j, &b) in ps[..i].iter().enumerate() {
                let d = distance(a, b);
                pairs.push((d, i, j));
            }
        }

        pairs.sort_unstable();
        for (d, i, j) in pairs {
            let (a, b) = (root[i], root[j]);
            if a == b {
                continue;
            }
            for k in &mut root {
                if *k == a {
                    *k = b;
                }
            }
            jobs.push((d, net, i, j));
        }
    }
    e.work.charge((jobs.len() * 15) as u64)?;
    jobs.sort_unstable();
    let start = *exp;
    let stop = start + (limit - start) / 10 * 9;
    type Job = (u64, u32, usize, usize);
    let pass = |e: &mut Engine,
                m: &mut DrillGrid,
                exp: &mut u64,
                jobs: &[Job],
                round: usize,
                allowance: u64,
                stop: u64,
                mut trapped: Option<&mut BTreeSet<u32>>|
     -> Result<Vec<Job>, Failure> {
        let mut failed = Vec::new();
        for &(length, net, i, j) in jobs {
            if *exp >= stop {
                break;
            }
            let ps = &points[&net];
            let (mut a, mut b) = (m.pad(ps[i]), m.pad(ps[j]));
            if round % 2 != 0 {
                std::mem::swap(&mut a, &mut b);
            }
            let end = (*exp + allowance).min(stop);
            let mut ok = false;
            let Some((sources, targets)) = m.tree(e, net, a, b, survey)? else {
                continue;
            };
            let mut goal = b;
            let mut origin = a;
            if !sources.is_empty() && !targets.is_empty() {
                e.work.charge(sources.len() as u64 * targets.len() as u64)?;
                let mut best = usize::MAX;
                for &u in &sources {
                    let (x, y) = m.xy(u);
                    for &v in &targets {
                        let (p, q) = m.xy(v);
                        let cost =
                            x.abs_diff(p) + y.abs_diff(q) + usize::from(u / m.n != v / m.n) * 6;
                        if cost < best {
                            best = cost;
                            goal = v;
                            origin = u;
                        }
                    }
                }
            }
            // A clear grid point does not imply that the span leading to it
            // is clear. Check transitions on retry to avoid proposing the
            // same rejected route. Validate the entire join on every pass.
            let route = m.meet(
                e,
                net,
                &sources,
                &targets,
                origin,
                goal,
                exp,
                end,
                two_layer && (survey || round > 0 || !regions.is_empty()),
            )?;
            if let Some(path) = route {
                let edges = m.edges(&path);
                let res = e
                    .transaction(|tx| -> Result<(), Failure> {
                        let prior = tx.engine.components(net)?.len();
                        tx.engine.insert_edges(net, edges)?;
                        if tx.engine.components(net)?.len() >= prior {
                            return Err(Failure::new(Status::Unroutable, "no join"));
                        }
                        Ok(())
                    })
                    .map_err(Failure::from);
                match res {
                    Ok(()) => {
                        m.update(e, &path, net)?;
                        ok = true;
                    }
                    Err(x) if x.status == Status::Unroutable => {}
                    Err(x) => return Err(x),
                }
            } else if *exp < end {
                // No path was found even though this pair had states
                // left. Retain this distinction from a capped search.
                if let Some(blocked) = trapped.as_deref_mut() {
                    blocked.insert(net);
                }
            }
            if !ok {
                failed.push((length, net, i, j));
            }
        }
        Ok(failed)
    };

    let allowance = (stop - start) / jobs.len().max(1) as u64;
    if survey && !jobs.is_empty() && allowance > 0 {
        // Roll back provisional copper and both occupancy maps together.
        // Epoch tags isolate old queue entries. Work and states stay spent.
        let retained = size + n + jobs.len() * 18;
        e.work
            .search_storage(7 * size + n + regions.len() + retained)?;
        e.work
            .charge(2 * (size + n) as u64 + 48 * jobs.len() as u64)?;
        let snapshot = (m.owner.clone(), m.no_via.clone());
        let mut trapped = BTreeSet::new();
        let midpoint = start + (stop - start) / 2;
        let trial = e.transaction(|tx| -> Result<(), Option<Failure>> {
            pass(
                tx.engine,
                &mut m,
                exp,
                &jobs,
                0,
                allowance,
                midpoint,
                Some(&mut trapped),
            )
            .map_err(Some)?;
            Err(None)
        });
        match trial {
            Err(crate::TransactionError::Operation(None)) => (),
            Err(crate::TransactionError::Operation(Some(f)))
            | Err(crate::TransactionError::Limit(f)) => return Err(f),
            Ok(()) => return Err(Failure::new(Status::InternalError, "grid survey committed")),
        }
        (m.owner, m.no_via) = snapshot;
        let depth = 1 + u64::from(jobs.len().ilog2());
        e.work.charge(12 * depth * depth * jobs.len() as u64)?;
        jobs.sort_unstable_by_key(|&job| (!trapped.contains(&job.1), job));
    }
    let rounds = if survey { 3 } else { 6 };
    let mut previous_stall = false;
    for round in 0..rounds {
        // Reserve capacity for signal and plane recovery after the survey.
        let stop = if survey && round + 1 == rounds {
            *exp + stop.saturating_sub(*exp) / 2
        } else {
            stop
        };
        let allowance = stop.saturating_sub(*exp) / jobs.len().max(1) as u64;
        if allowance == 0 {
            break;
        }
        let pending = jobs.len();
        jobs = pass(e, &mut m, exp, &jobs, round, allowance, stop, None)?;
        // The initial pass may skip edge checks. Later passes alternate
        // endpoints. If neither order removes a job, the list, copper and
        // occupancy are unchanged and a repeat gets no more allowance.
        let stalled = round > 0 && jobs.len() == pending;
        if jobs.is_empty() || *exp >= stop || (stalled && previous_stall) {
            break;
        }
        previous_stall = stalled;
    }
    Ok(())
}
impl DrillGrid {
    // Half-open scanlines use the even/odd rule for the outer ring and
    // every hole. Rounded intersections only supply candidate contacts.
    fn raster(
        &self,
        e: &Engine,
        poly: &crate::model::OutlinePolygon,
        l: usize,
        mask: &mut [usize],
        label: usize,
    ) -> Result<(), Failure> {
        let mut rows = vec![Vec::new(); self.y.len()];
        e.work.charge(self.y.len() as u64)?;
        for ring in std::iter::once(&poly.outer).chain(&poly.holes) {
            e.work.charge(20 * ring.len() as u64)?;
            for (&a, &b) in ring.iter().zip(ring.iter().cycle().skip(1)) {
                let (a, b) = if a[1] < b[1] { (a, b) } else { (b, a) };
                if a[1] == b[1] {
                    continue;
                }
                let first = self.y.partition_point(|&y| y < a[1]);
                let last = self.y.partition_point(|&y| y < b[1]);
                e.work.charge((last - first) as u64 * 3)?;
                for i in first..last {
                    let offset = i128::from(self.y[i] - a[1]) * i128::from(b[0] - a[0])
                        / i128::from(b[1] - a[1]);
                    rows[i].push(a[0] + offset as i64);
                }
            }
        }
        for (y, line) in rows.iter_mut().enumerate() {
            e.work
                .charge(line.len() as u64 * (12 + line.len().max(1).ilog2() as u64))?;
            line.sort_unstable();
            for pair in line.chunks_exact(2) {
                let x0 = self.x.partition_point(|&x| x <= pair[0]);
                let x1 = self.x.partition_point(|&x| x < pair[1]);
                if x1 <= x0 {
                    continue;
                }
                e.work.charge((x1 - x0) as u64)?;
                let offset = l * self.n + y * self.w;
                mask[offset + x0..offset + x1].fill(label);
            }
        }
        Ok(())
    }
    // Start from the smallest measured island. Prefer the solid pour's
    // own layers before risking a cut through another net's plane.
    fn stitch(
        &mut self,
        e: &mut Engine,
        ids: &BTreeSet<u32>,
        exp: &mut u64,
        stop: u64,
    ) -> Result<(), Failure> {
        let n = self.n;
        let w = self.w;
        for &net in ids {
            if !e.input.zones.iter().any(|z| z.net == net) {
                continue;
            }
            loop {
                if *exp >= stop {
                    break;
                }
                let groups = e.components(net)?;
                let before = groups.len();
                if before < 2 {
                    break;
                }
                let mut mask = vec![0usize; self.owner.len()];
                e.work.charge(mask.len() as u64)?;
                for (k, items) in groups.iter().enumerate() {
                    for obj in items {
                        match obj {
                            Copper::ZoneFill {
                                layer_idx, poly, ..
                            } => self.raster(e, poly, *layer_idx, &mut mask, k + 1)?,
                            Copper::Pad(p) => {
                                let i = self.pad(p.copper_center());
                                for l in 0..self.l {
                                    mask[i + n * l] = k + 1;
                                }
                            }
                            Copper::Via(v) => {
                                let i = self.pad(v.at);
                                for l in 0..self.l {
                                    mask[i + n * l] = k + 1;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                let mut counts = vec![0; before + 1];
                e.work.charge(mask.len() as u64 * 2)?;
                for &k in &mask {
                    counts[k] += 1;
                }
                let Some(k) = (1..=before)
                    .filter(|&k| counts[k] > 0)
                    .min_by_key(|&k| counts[k])
                else {
                    break;
                };
                let faces: Vec<bool> = e
                    .all_layers_slice()
                    .iter()
                    .map(|name| {
                        e.input
                            .zones
                            .iter()
                            .any(|z| z.net == net && z.layers.contains(name))
                    })
                    .collect();
                let solid = e
                    .input
                    .zones
                    .iter()
                    .filter(|z| z.net == net)
                    .all(|z| matches!(z.connection, crate::model::ZoneConnection::Solid));
                let mut connected = false;

                for restricted in [true, false] {
                    if restricted && !solid {
                        continue;
                    }
                    let end = if restricted {
                        *exp + stop.saturating_sub(*exp) / 4
                    } else {
                        stop
                    };
                    e.work.charge(mask.len() as u64)?;
                    let mut wave = std::collections::VecDeque::new();
                    self.round += 1;
                    for (i, &label) in mask.iter().enumerate() {
                        if (!restricted || faces[i / n])
                            && label == k
                            && (self.owner[i] == 0 || self.owner[i] == net)
                        {
                            wave.push_back(i);
                            self.parent[i] = i;
                            self.seen[i] = self.round;
                        }
                    }
                    while let Some(i) = wave.pop_front() {
                        if *exp >= end {
                            break;
                        }
                        *exp += 1;
                        let (x, y) = self.xy(i);
                        let mut around = Vec::new();
                        if x > 0 {
                            around.push(i - 1)
                        }
                        if x + 1 < w {
                            around.push(i + 1)
                        }
                        if y > 0 {
                            around.push(i - w)
                        }
                        if y + 1 < self.y.len() {
                            around.push(i + w)
                        }
                        if !self.no_via[i % n] {
                            for l in 0..self.l {
                                if i / n != l {
                                    around.push(i % n + l * n);
                                }
                            }
                        }
                        e.work.charge(2 + around.len() as u64 * 2)?;
                        for j in around {
                            if (restricted && !faces[j / n])
                                || self.seen[j] == self.round
                                || (self.owner[j] != 0 && self.owner[j] != net)
                            {
                                continue;
                            }
                            self.parent[j] = i;
                            self.seen[j] = self.round;
                            if mask[j] == 0 || mask[j] == k {
                                wave.push_back(j);
                                continue;
                            }
                            let path = self.lineage(j);
                            let edges = self.edges(&path);

                            e.work.charge(path.len() as u64 * 3)?;
                            let outcome = e
                                .transaction(|tx| -> Result<(), Failure> {
                                    tx.engine.insert_edges(net, edges)?;
                                    if tx.engine.components(net)?.len() >= before {
                                        return Err(Failure::new(
                                            Status::Unroutable,
                                            "no island join",
                                        ));
                                    }
                                    Ok(())
                                })
                                .map_err(Failure::from);
                            match outcome {
                                Ok(()) => {
                                    self.update(e, &path, net)?;
                                    connected = true;
                                    break;
                                }
                                Err(x) if x.status == Status::Unroutable => {}
                                Err(x) => return Err(x),
                            }
                        }
                        if connected {
                            break;
                        }
                    }
                    if connected {
                        break;
                    }
                }
                if !connected {
                    break;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

/// Propose a forest of vias in the overlap of opposite-face pours.
/// Prefer sites well inside both polygons. A raster match alone cannot
/// certify a connection, so check the new partition after exact insertion.
pub(crate) fn bridge_islands(
    e: &mut Engine,
    net: u32,
    expanded: &mut u64,
) -> Result<(usize, usize), Failure> {
    use crate::model::ViaKind;
    let groups = e.components(net)?;
    let before = groups.len();
    if before < 2 {
        return Ok((before, before));
    }
    let partial = || Failure::new(Status::Unroutable, "via forest incomplete");
    if e.layer_count() != 2
        || !e.layer_policy.via_allowed(net, 0, 1)
        || e.effective_rules.disallow_via_on(net, e.all_layers_slice())
    {
        return Err(partial());
    }
    let (diam, _) = e
        .effective_rules
        .via_dims_for(net, false, e.all_layers_slice())?;
    let b = e.input.bounds;
    let span = [0, 1].map(|k| b.max[k] - b.min[k]);
    let objects = groups.iter().map(Vec::len).sum::<usize>();
    let cap = e.input.limits.max_search_entries.saturating_sub(objects);
    let Some(pitch) = fitting_pitch(span, (diam / 2).max(1), cap.saturating_sub(8 * before) / 8)
    else {
        return Err(partial());
    };
    let [x, y] = [0, 1].map(|k| {
        let m = span[k] / pitch;
        (0..=m)
            .map(|i| b.min[k] + (span[k] - pitch * m) / 2 + i * pitch)
            .collect::<Vec<_>>()
    });
    let w = x.len();
    let n = w * y.len();
    e.work.search_storage(8 * n + 8 * before + objects)?;
    e.work.charge((x.len() + y.len() + 4 * n) as u64)?;
    let g = DrillGrid {
        x,
        y,
        w,
        n,
        l: 2,
        owner: vec![],
        no_via: vec![],
        seen: vec![],
        parent: vec![],
        score: vec![],
        round: 0,
        via_cost: 0,
        via_track: 0,
        via_via: 0,
    };
    let mut mask = vec![0usize; 2 * n];
    for (k, group) in groups.iter().enumerate() {
        e.work.charge(group.len() as u64)?;
        for obj in group {
            if let Copper::ZoneFill {
                layer_idx, poly, ..
            } = obj
            {
                g.raster(e, poly, *layer_idx, &mut mask, k + 1)?;
            }
        }
    }
    let mut sites = Vec::new();
    for i in 0..n {
        let a = mask[i];
        let b = mask[i + n];
        if a == 0 || b == 0 || a == b {
            continue;
        }
        let (x, y) = g.xy(i);
        let mut weight = 0;
        if x > 0 && x + 1 < w && y > 0 && y + 1 < g.y.len() {
            e.work.charge(16)?;
            for j in [
                i - w - 1,
                i - w,
                i - w + 1,
                i - 1,
                i + 1,
                i + w - 1,
                i + w,
                i + w + 1,
            ] {
                weight += usize::from(mask[j] == a) + usize::from(mask[j + n] == b);
            }
        }
        sites.push((Reverse(weight), i));
    }
    e.work
        .charge(sites.len() as u64 * (2 + sites.len().max(1).ilog2() as u64))?;
    sites.sort_unstable();
    let mut rep = (0..=before).collect::<Vec<_>>();
    let mut plan = Vec::new();
    for (_, i) in sites.iter().copied() {
        e.work.charge(3)?;
        let a = rep[mask[i]];
        let b = rep[mask[i + n]];
        if a == b {
            continue;
        }
        if *expanded >= e.remaining_max_expansions {
            break;
        }
        *expanded += 1;
        let at = g.point(i);
        if e.legal_via(net, at, 0, 1, ViaKind::Through, &plan)?
            .is_none()
        {
            continue;
        }
        e.work.charge(rep.len() as u64)?;
        for r in &mut rep {
            if *r == b {
                *r = a
            }
        }
        plan.push(PlacedViaKey {
            at,
            start_layer: 0,
            end_layer: 1,
            kind: 0,
        });
        if plan.len() + 1 == before {
            break;
        }
    }
    let count = plan.len();
    if count == 0 {
        return Ok((before, before));
    }
    drop((groups, sites, mask, rep, g));
    e.insert_edges(net, plan.into_iter().map(PathEdge::Via).collect())?;
    let after = e.components(net)?.len();
    if after == 0 || after + count > before {
        return Err(Failure::new(
            Status::Unroutable,
            "a proposed via missed a plane",
        ));
    }
    Ok((before, after))
}
