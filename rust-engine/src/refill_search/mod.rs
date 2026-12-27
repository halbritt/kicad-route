//! Route two-layer signals and pours on intervals with overlapping exits.
//! The graph only proposes paths. Exact route insertion and connectivity
//! determine which paths are retained for the next native measurement.
use super::*;
use crate::search::{PathEdge, PlacedViaKey};
use std::cmp::{max, min, Reverse};
use std::collections::BinaryHeap;
mod raster;
use raster::{lanes, Atlas};
mod signals;
pub(super) use signals::signals;
type R<T> = Result<T, Failure>;
type X = (i64, i64);
const NONE: usize = usize::MAX;
fn miss(reason: &str) -> Failure {
    Failure::new(Status::Unroutable, reason)
}
fn overlap((a, b): X, (c, d): X) -> Option<X> {
    let pair = (max(a, c), min(b, d));
    (pair.0 <= pair.1).then_some(pair)
}
fn mid((a, b): X) -> i64 {
    a + (b - a) / 2
}
#[derive(Clone, Copy)]
struct Section {
    l: usize,
    row: usize,
    range: X,
    cell: usize,
}
#[derive(Clone, Copy, Debug)]
struct Door {
    from: usize,
    to: usize,
    span: X,
    via: bool,
}
impl Door {
    fn reversed(self) -> Self {
        Self {
            from: self.to,
            to: self.from,
            ..self
        }
    }
}
struct Graph {
    strips: Vec<Section>,
    next: Vec<Vec<Door>>,
    first: i64,
    pitch: i64,
    points: Vec<Vec<(usize, Point)>>,
    starts: [Vec<(usize, Point)>; 2],
    storage: usize,
}

// Reconstruct both the direct and rectilinear routes from the same
// chain. Check the endpoints, layer changes and continuity once.
struct Corridor {
    start: Point,
    first: usize,
    steps: Vec<Door>,
    end: Point,
}

impl Corridor {
    fn check(&self, graph: &Graph) -> R<()> {
        let invalid = || miss("inconsistent corridor");
        let section = |id: usize| graph.strips.get(id).ok_or_else(invalid);
        let contains = |s: &Section, p: Point| {
            graph.y(s.row) == p[1] && (s.range.0..=s.range.1).contains(&p[0])
        };
        let mut current = self.first;
        if !contains(section(current)?, self.start) {
            return Err(invalid());
        }
        for step in &self.steps {
            let a = section(current)?;
            let b = section(step.to)?;
            if current != step.from
                || step.via != (a.l != b.l)
                || a.row.abs_diff(b.row) != usize::from(!step.via)
                || overlap(a.range, step.span) != Some(step.span)
                || overlap(b.range, step.span) != Some(step.span)
            {
                return Err(invalid());
            }
            current = step.to;
        }
        if !contains(section(current)?, self.end) {
            return Err(invalid());
        }
        Ok(())
    }
}
impl Graph {
    fn y(&self, row: usize) -> i64 {
        self.first + self.pitch * row as i64
    }
    fn link(&mut self, d: Door) {
        let u = self.strips[d.from].cell;
        let v = self.strips[d.to].cell;
        self.next[u].push(d);
        self.next[v].push(d.reversed());
        self.storage += 2;
    }
}
fn between(a: &[X], b: &[X], mut emit: impl FnMut(usize, usize, X)) {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if let Some(span) = overlap(a[i], b[j]) {
            emit(i, j, span)
        }
        let (u, v) = (a[i].1, b[j].1);
        if u <= v {
            i += 1
        }
        if v <= u {
            j += 1
        }
    }
}

impl Graph {
    fn build(
        e: &Engine,
        net: u32,
        pitch: i64,
        groups: &[Vec<Copper<'_>>],
        widths: [i64; 2],
        cache: &mut Atlas,
        extra: usize,
    ) -> R<Self> {
        let bounds = e.input.bounds;
        let h = ((bounds.max[1] - bounds.min[1]) / pitch + 1) as usize;
        let first = bounds.min[1] + (bounds.max[1] - bounds.min[1]) % pitch / 2;
        let held = extra + groups.iter().map(|s| s.len()).sum::<usize>() + 32;
        let (front, n) = lanes(e, net, 0, pitch, held, cache)?;
        let (back, k) = lanes(e, net, 1, pitch, held + 3 * h + n * 2, cache)?;
        let (drill, v) = lanes(e, net, 2, pitch, held + 6 * h + (n + k) * 2, cache)?;
        let track = [front, back];
        e.work.search_storage(
            held + cache.storage() + 11 * h + 2 * (n + k + v) + (n + k) * 3 + 4 * groups.len(),
        )?;
        let mut g = Self {
            first,
            pitch,
            strips: Vec::with_capacity(n + k),
            next: Vec::new(),
            points: vec![vec![]; groups.len()],
            starts: [vec![], vec![]],
            storage: (n + k) * 3 + 4 * groups.len() + cache.storage(),
        };

        let hold = held + 11 * h + 2 * (n + k + v);
        e.work.search_storage(hold + g.storage)?;
        let mut offsets = [vec![0; h], vec![0; h]];
        for (l, lanes) in track.iter().enumerate() {
            for (row, spans) in lanes.iter().enumerate() {
                let index = g.strips.len();
                offsets[l][row] = index;
                let mut ancestors = vec![NONE; spans.len()];
                let mut crossing = vec![];
                if row > 0 {
                    let prev = &lanes[row - 1];
                    e.work.charge(3 + 5 * (prev.len() + spans.len()) as u64)?;
                    e.work
                        .search_storage(hold + g.storage + 5 * (prev.len() + spans.len()))?;
                    let mut up = vec![0; prev.len()];
                    let mut down = vec![0; spans.len()];
                    between(prev, spans, |i, j, span| {
                        up[i] += 1;
                        down[j] += 1;
                        crossing.push(Door {
                            from: offsets[l][row - 1] + i,
                            to: index + j,
                            span,
                            via: false,
                        });
                    });
                    crossing.retain(|d| {
                        if up[d.from - offsets[l][row - 1]] == 1 && down[d.to - index] == 1 {
                            let s = g.strips[d.from];
                            ancestors[d.to - index] = s.cell;
                            false
                        } else {
                            true
                        }
                    });
                }
                for (&range, &parent) in spans.iter().zip(&ancestors) {
                    let cell = if parent == NONE {
                        let id = g.next.len();
                        g.next.push(Vec::new());
                        g.storage += 8;
                        id
                    } else {
                        parent
                    };
                    g.strips.push(Section {
                        l,
                        row,
                        range,
                        cell,
                    });
                }
                for door in crossing {
                    g.link(door)
                }
            }
        }
        // Additional links join the two sides only at a clear via center.
        // Store every contiguous interval of choices in the row, not every point.
        for row in 0..h {
            let through = &drill[row];
            let f = &track[0][row];
            let b = &track[1][row];
            let len = f.len() + b.len() + through.len();
            e.work.charge(3 + 4 * len as u64)?;
            e.work.search_storage(hold + g.storage + 3 * len)?;
            let mut k = 0;
            between(f, b, |i, j, both| {
                while k < through.len() && through[k].1 < both.0 {
                    k += 1
                }
                for &site in &through[k..] {
                    if site.0 > both.1 {
                        break;
                    }
                    if let Some(span) = overlap(site, both) {
                        g.link(Door {
                            from: offsets[0][row] + i,
                            to: offsets[1][row] + j,
                            span,
                            via: true,
                        });
                    }
                }
            });
        }
        for (side, component) in groups.iter().enumerate() {
            for &part in component {
                if let Copper::ZoneFill {
                    layer_idx, poly, ..
                } = part
                {
                    g.pour(
                        e,
                        side,
                        layer_idx,
                        poly,
                        &track[layer_idx],
                        &offsets[layer_idx],
                        hold,
                    )?;
                    continue;
                }
                let (lo, hi) = part.copper_bounds();
                let mask = part.layer_mask(e.all_layers_slice());
                for l in 0..2 {
                    if mask & (1 << l) == 0 {
                        continue;
                    }
                    let width = widths[l];
                    let radius = width / 2;
                    let mut tip = Track {
                        id: String::new(),
                        net,
                        locked: false,
                        layer: e.all_layers_slice()[l].clone(),
                        width_nm: width,
                        start: [0, 0],
                        end: [0, 0],
                    };
                    let row =
                        |y: i64| ((y - first).div_euclid(pitch)).clamp(0, (h - 1) as i64) as usize;
                    for j in row(lo[1] - radius)..=row(hi[1] + radius) {
                        let y = g.y(j);
                        let spans = &track[l][j];
                        e.work.charge(4 + spans.len() as u64)?;
                        for (ix, &range) in spans.iter().enumerate() {
                            let Some(b) = overlap(range, (lo[0] - radius, hi[0] + radius)) else {
                                continue;
                            };
                            let id = offsets[l][j] + ix;
                            for x in [mid((lo[0], hi[0])).clamp(b.0, b.1), mid(b), b.0, b.1] {
                                let p = [x, y];
                                tip.start = p;
                                tip.end = p;
                                e.work.charge(4)?;
                                if part.touches_route(&tip, e.all_layers_slice(), &e.work)? {
                                    g.points[side].push((id, p));
                                    g.storage += 2;
                                    e.work.search_storage(hold + g.storage)?;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
        g.storage += extra;
        e.work.search_storage(g.storage)?;
        Ok(g)
    }
}

#[derive(Clone, Copy)]
struct Route {
    cost: u64,
    next: Option<Door>,
    entry: usize,
    point: Point,
}
fn estimate(a: Point, b: Point) -> u64 {
    let x = a[0].abs_diff(b[0]);
    let y = a[1].abs_diff(b[1]);
    x.max(y) + x.min(y) * 2 / 5
}
impl Graph {
    fn walk(&self, e: &Engine, expanded: &mut u64, stop: u64, signal: bool) -> R<Corridor> {
        let m = self.next.len();
        if self.starts.iter().any(|x| x.is_empty()) {
            return Err(miss("no accessible contacts"));
        }
        let change = e
            .base_via_cost()
            .saturating_mul(e.input.rules.grid_nm as u64);
        // Heuristic search to a representative contact for a single
        // signal. For plane joins, any reachable component is a goal.
        let target = self.starts[1][self.starts[1].len() / 2].1;
        let heuristic = |p| if signal { estimate(p, target) } else { 0 };
        let change = if signal {
            (self.pitch as u64).saturating_mul(18)
        } else {
            change
        };
        let mut q = BinaryHeap::new();
        e.work
            .search_storage(self.storage + 4 * m + 4 * self.starts[1].len())?;
        e.work.charge(4 * m as u64)?;
        e.work
            .charge((self.starts[0].len() + self.starts[1].len()) as u64)?;
        let mut destinations = vec![vec![]; m];
        let mut done = vec![false; m];
        let mut best = vec![
            Route {
                cost: u64::MAX,
                next: None,
                entry: NONE,
                point: [0, 0]
            };
            m
        ];
        for &(strip, pt) in &self.starts[1] {
            destinations[self.strips[strip].cell].push((strip, pt))
        }
        for &(strip, pt) in &self.starts[0] {
            let cell = self.strips[strip].cell;
            if best[cell].cost == 0 && heuristic(best[cell].point) <= heuristic(pt) {
                continue;
            }
            e.work.charge(5 + u64::from(q.len().max(1).ilog2()))?;
            e.work.search_storage(
                self.storage + 4 * m + 4 * self.starts[1].len() + 2 * q.len() + 4,
            )?;
            q.push(Reverse((heuristic(pt), 0, cell)));
            best[cell] = Route {
                cost: 0,
                next: None,
                entry: strip,
                point: pt,
            };
        }
        let mut goal = None;
        while let Some(Reverse((_, cost, u))) = q.pop() {
            e.work.charge(4 + u64::from(q.len().max(1).ilog2()))?;
            if done[u] || best[u].cost != cost {
                continue;
            }
            if *expanded >= stop {
                return Err(Failure::new(
                    Status::BudgetExhausted,
                    "corridor share exhausted",
                ));
            }
            *expanded += 1;
            done[u] = true;
            let here = best[u].point;
            if !destinations[u].is_empty() {
                e.work.charge(2 * destinations[u].len() as u64)?;
                goal = destinations[u]
                    .iter()
                    .min_by_key(|(_, p)| estimate(here, *p))
                    .copied();
                break;
            }
            e.work.charge(6 + 5 * self.next[u].len() as u64)?;
            for &d in &self.next[u] {
                let next = self.strips[d.to];
                let v = next.cell;
                if done[v] {
                    continue;
                }
                let x = here[0].clamp(d.span.0, d.span.1);
                let mut site = [x, self.y(next.row)];
                let extra = estimate(here, site).max(self.pitch as u64);
                let penalty = if d.via { change } else { 0 };
                let mut price = cost.saturating_add(extra).saturating_add(penalty);
                if price >= best[v].cost {
                    continue;
                }
                let mut d = d;
                if d.via {
                    let margin = min(self.pitch / 2, (d.span.1 - d.span.0) / 2);
                    let k = x.clamp(d.span.0 + margin, d.span.1 - margin);
                    d.span = (k, k);
                    site[0] = k;
                    price = cost
                        .saturating_add(penalty)
                        .saturating_add(estimate(here, site).max(self.pitch as u64));
                    if price >= best[v].cost {
                        continue;
                    }
                }
                e.work.charge(4 + u64::from(q.len().max(1).ilog2()))?;
                best[v] = Route {
                    cost: price,
                    next: Some(d),
                    entry: d.to,
                    point: site,
                };
                e.work.search_storage(
                    self.storage + 4 * m + 4 * self.starts[1].len() + 2 * q.len() + 4,
                )?;
                q.push(Reverse((price.saturating_add(heuristic(site)), price, v)));
            }
        }
        let Some((mut strip, end)) = goal else {
            return Err(miss("corridors disconnected"));
        };
        e.work.search_storage(
            self.storage + 4 * m + 4 * self.starts[1].len() + 3 * self.strips.len() + 2 * q.len(),
        )?;
        e.work.charge(self.strips.len() as u64 + m as u64)?;
        let mut indices = vec![vec![]; m];
        for (id, s) in self.strips.iter().enumerate() {
            indices[s.cell].push(id)
        }
        let mut path = vec![];
        loop {
            let cell = self.strips[strip].cell;
            let parent = best[cell];
            let entry = parent.entry;
            let columns = &indices[cell];
            let first = self.strips[columns[0]].row;
            while strip != entry {
                let row = self.strips[strip].row;
                let earlier = if self.strips[entry].row < row {
                    row - 1
                } else {
                    row + 1
                };
                let from = columns[earlier - first];
                let span = overlap(self.strips[from].range, self.strips[strip].range)
                    .ok_or_else(|| miss("disconnected corridor"))?;
                path.push(Door {
                    from,
                    to: strip,
                    span,
                    via: false,
                });
                strip = from;
            }
            if let Some(d) = parent.next {
                strip = d.from;
                path.push(d);
            } else {
                path.reverse();
                e.work.charge(4 + 16 * path.len() as u64)?;
                let corridor = Corridor {
                    start: parent.point,
                    first: entry,
                    steps: path,
                    end,
                };
                corridor.check(self)?;
                return Ok(corridor);
            }
        }
    }
}
fn fold(
    e: &Engine,
    mut p: Point,
    mut gates: &[(i64, X)],
    layer: usize,
    edges: &mut Vec<PathEdge>,
) -> R<()> {
    // Visibility through horizontal portals on one monotone run.
    // Each side of the cone retains the door that made it tight.
    let less = |a: (i64, i64), b: (i64, i64)| {
        i128::from(a.0) * i128::from(b.1) < i128::from(b.0) * i128::from(a.1)
    };
    while let Some(&(_, last)) = gates.last() {
        let mut left = (i64::MIN, 1);
        let mut right = (i64::MAX, 1);
        let (mut lo, mut hi) = (NONE, NONE);
        let mut reached = (gates.len() - 1, mid(last));
        for (j, &(y, (u, v))) in gates.iter().enumerate() {
            e.work.charge(5)?;
            let d = (y - p[1]).abs();
            if d == 0 {
                if gates.len() != 1 {
                    return Err(miss("coincident corridor gates"));
                }
                break;
            }
            let l = (u - p[0], d);
            let r = (v - p[0], d);
            if less(right, l) {
                reached = (hi, gates[hi].1 .1);
                break;
            }
            if less(r, left) {
                reached = (lo, gates[lo].1 .0);
                break;
            }
            if less(left, l) {
                lo = j;
                left = l
            }
            if less(r, right) {
                hi = j;
                right = r
            }
        }
        let (j, x) = reached;
        let q = [x, gates[j].0];
        if p != q {
            edges.push(PathEdge::Track {
                start: p,
                end: q,
                layer: layer as u8,
            });
        }
        gates = &gates[j + 1..];
        p = q
    }
    Ok(())
}
impl Graph {
    fn extract(&self, e: &Engine, path: &Corridor) -> R<Vec<PathEdge>> {
        let mut current = path.first;
        let steps = &path.steps;
        let mut gates = Vec::new();
        let mut p = path.start;
        let mut edges = vec![];
        let mut dir = 0;
        e.work.search_storage(self.storage + 6 * steps.len() + 10)?;
        for &d in steps {
            let a = self.strips[current];
            let b = self.strips[d.to];
            let y = self.y(a.row);
            let next_dir = (self.y(b.row) - y).signum();
            if d.via || dir * next_dir < 0 {
                let x = if d.via {
                    mid(d.span)
                } else {
                    p[0].clamp(a.range.0, a.range.1)
                };
                let stop = [x, y];
                gates.push((y, (x, x)));
                fold(e, p, &gates, a.l, &mut edges)?;
                gates.clear();
                p = stop;
            }
            if d.via {
                edges.push(PathEdge::Via(PlacedViaKey {
                    at: p,
                    start_layer: 0,
                    end_layer: 1,
                    kind: 0,
                }));
            } else {
                gates.push((y + next_dir * self.pitch / 2, d.span));
            }
            dir = next_dir;
            current = d.to;
        }
        let [x, y] = path.end;
        gates.push((y, (x, x)));
        fold(e, p, &gates, self.strips[current].l, &mut edges)?;
        Ok(edges)
    }
}

impl Graph {
    // Take interior points on row centers only. The half-open crossing
    // convention lets holes participate in the same parity rule.
    fn pour(
        &mut self,
        e: &Engine,
        id: usize,
        l: usize,
        poly: &crate::model::OutlinePolygon,
        track: &[Vec<X>],
        offset: &[usize],
        held: usize,
    ) -> R<()> {
        let h = track.len();
        let mut memory = held + 3 * h;
        e.work.search_storage(memory + self.storage)?;
        e.work.charge(h as u64)?;
        let mut rows = vec![Vec::new(); h];
        let pos = |y: i64| (-((self.first - y).div_euclid(self.pitch))).clamp(0, h as i64) as usize;
        for ring in std::iter::once(&poly.outer).chain(&poly.holes) {
            e.work.charge(20 * ring.len() as u64)?;
            for (&a, &b) in ring.iter().zip(ring.iter().cycle().skip(1)) {
                if a[1] == b[1] {
                    continue;
                }
                let (a, b) = if a[1] < b[1] { (a, b) } else { (b, a) };
                let range = pos(a[1])..pos(b[1]);
                memory += range.len();
                e.work.search_storage(memory + self.storage)?;
                e.work.charge(3 * range.len() as u64)?;
                for y in range {
                    let n = i128::from(self.y(y) - a[1]) * i128::from(b[0] - a[0]);
                    rows[y].push(a[0] + n.div_euclid(i128::from(b[1] - a[1])) as i64)
                }
            }
        }
        for (y, mut cut) in rows.into_iter().enumerate() {
            if cut.is_empty() {
                continue;
            }
            if cut.len() % 2 != 0 {
                return Err(miss("odd fill crossings"));
            }
            let n = cut.len();
            let k = track[y].len();
            e.work
                .charge((k + n) as u64 * 5 + n as u64 * u64::from(n.ilog2()))?;
            e.work.search_storage(memory + self.storage + 3 * (n + k))?;
            cut.sort_unstable();
            let spans = cut
                .chunks_exact(2)
                .filter_map(|p| (p[0] + 1 < p[1]).then_some((p[0] + 1, p[1] - 1)))
                .collect::<Vec<_>>();
            let row = self.y(y);
            between(&track[y], &spans, |i, _, span| {
                let j = offset[y] + i;
                debug_assert_eq!(self.strips[j].l, l);
                self.points[id].push((j, [mid(span), row]));
                self.storage += 2;
            });
        }
        Ok(())
    }
}

impl Graph {
    // Keep horizontal motion on a sampled centerline. A monotone
    // stack of consecutive doors with common x needs one vertical leg.
    fn orthogonal(&self, e: &Engine, corridor: &Corridor, already: usize) -> R<Vec<PathEdge>> {
        let mut p = corridor.start;
        let mut current = corridor.first;
        let end = corridor.end;
        let path = &corridor.steps;
        fn line(edges: &mut Vec<PathEdge>, p: &mut Point, q: Point, l: usize) {
            if *p == q {
                return;
            }
            debug_assert!(p[0] == q[0] || p[1] == q[1]);
            edges.push(PathEdge::Track {
                start: *p,
                end: q,
                layer: l as u8,
            });
            *p = q;
        }
        e.work
            .search_storage(self.storage + already + 10 * path.len() + 16)?;
        let mut edges = Vec::with_capacity(2 * path.len() + 1);
        let mut i = 0;
        while i < path.len() {
            e.work.charge(12)?;
            let d = path[i];
            let band = self.strips[current];
            let y = self.y(band.row);
            if d.via {
                let at = [mid(d.span), y];
                line(&mut edges, &mut p, at, band.l);
                edges.push(PathEdge::Via(PlacedViaKey {
                    at: p,
                    start_layer: 0,
                    end_layer: 1,
                    kind: 0,
                }));
                current = d.to;
                i += 1;
                continue;
            }
            let dir = self.strips[d.to].row.cmp(&band.row);
            let mut span = d.span;
            current = d.to;
            i += 1;
            while let Some(n) = path.get(i) {
                e.work.charge(6)?;
                if n.via || self.strips[n.to].row.cmp(&self.strips[current].row) != dir {
                    break;
                }
                let Some(s) = overlap(span, n.span) else {
                    break;
                };
                span = s;
                current = n.to;
                i += 1;
            }
            let x = if (span.0..=span.1).contains(&p[0]) {
                p[0]
            } else if i == path.len() && (span.0..=span.1).contains(&end[0]) {
                end[0]
            } else {
                mid(span)
            };
            line(&mut edges, &mut p, [x, y], band.l);
            line(
                &mut edges,
                &mut p,
                [x, self.y(self.strips[current].row)],
                band.l,
            );
        }
        line(&mut edges, &mut p, end, self.strips[current].l);
        Ok(edges)
    }
}

// Both interval entry points assume a full-board, single-ended
// request. A refilled draft may already have immutable signal tracks.
fn plain_two_layer(q: &Input) -> bool {
    q.layers.len() == 2
        && q.routing_options.as_ref().is_none_or(|v| {
            v == &RoutingOptions::default()
                || v == &RoutingOptions {
                    protect_mode: Some(ProtectMode::Existing),
                    ..Default::default()
                }
        })
}

mod planes;
pub(super) use planes::{join_draft, plane};

mod access;
pub(super) use access::{adjacent, plane_access};
mod flow;
pub(crate) use flow::{eligible, Planner};

#[cfg(test)]
mod tests;
