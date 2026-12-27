//! A second search scale for a congested multilayer join. A mesh edge spans
//! several ordinary grid steps. Its full copper sweep must be legal. Missing
//! a path at this scale leaves the normal search frontier intact.
use super::{
    unpenalized_terminal, Engine, Failure, Path, PathEdge, PlacedViaKey, Point, TargetBounds,
    ViaKind,
};
use crate::diff_pair::{elbow_options, Elbow};
use crate::model::Status;
use crate::negotiate::{BlockedFrontier, CongestionHistory, TrialBudget};
use rustc_hash::FxHashMap;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};

mod corner_guides;
mod drill_access;
mod plane_approach;
mod portal_visibility;
pub(super) mod root_landing;

type Node = (Point, u8);

fn link(a: Point, b: Point, layer: u8) -> PathEdge {
    PathEdge::Track {
        start: a,
        end: b,
        layer,
    }
}

#[derive(Clone, Copy)]
enum MeshPricing<'a> {
    Unpenalized,
    Observe(&'a std::cell::Cell<bool>),
    Forward,
    Reverse,
}

impl MeshPricing<'_> {
    fn paid(self) -> bool {
        matches!(self, Self::Forward | Self::Reverse)
    }
}

struct Mesh<'a> {
    engine: &'a Engine,
    net: u32,
    grid: u64,
    pitch: i64,
    via_step: u64,
    history: Option<&'a CongestionHistory>,
    occupied_entries: usize,
    pricing: MeshPricing<'a>,
}

impl Mesh<'_> {
    fn storage(&self, entries: usize) -> Result<(), Failure> {
        self.engine
            .work
            .search_storage(self.occupied_entries.saturating_add(entries))
    }

    fn steps(&self, a: Point, b: Point, layer: u8) -> u64 {
        (a[0].abs_diff(b[0]).div_ceil(self.grid) + a[1].abs_diff(b[1]).div_ceil(self.grid))
            .saturating_mul(self.engine.layer_policy.weight(layer as usize))
    }

    fn accepts(&self, edges: &[PathEdge]) -> Result<bool, Failure> {
        if self.pricing.paid() {
            return Ok(true);
        }
        let clear = unpenalized_terminal(self.engine, self.history, edges)?;
        if !clear {
            if let MeshPricing::Observe(blocked) = self.pricing {
                blocked.set(true);
            }
        }
        Ok(clear)
    }

    fn clear(&self, a: Point, b: Point, layer: u8) -> Result<bool, Failure> {
        Ok(self.engine.legal_edge_on(self.net, layer as usize, a, b)?
            && self.accepts(&[link(a, b, layer)])?)
    }

    fn price(&self, a: Point, b: Point, layer: u8) -> Result<u64, Failure> {
        let base = self.steps(a, b, layer);
        let Some(history) = self
            .history
            .filter(|h| self.pricing.paid() && !h.is_empty())
        else {
            return Ok(base);
        };
        let (from, to) = if matches!(self.pricing, MeshPricing::Reverse) {
            (b, a)
        } else {
            (a, b)
        };
        let penalty = history.octilinear_penalty(self.engine, layer, from, to)?;
        Ok(base.saturating_add(self.engine.layer_policy.scale(penalty)))
    }

    fn drill_price(&self, v: PlacedViaKey) -> Result<u64, Failure> {
        let Some(history) = self
            .history
            .filter(|h| self.pricing.paid() && !h.is_empty())
        else {
            return Ok(self.via_step);
        };
        self.engine
            .work
            .charge(1 + u64::from(v.end_layer - v.start_layer))?;
        Ok(self
            .via_step
            .saturating_add(self.engine.layer_policy.scale(history.via_penalty(
                v.at,
                v.start_layer,
                v.end_layer,
                self.engine.input.bounds.min,
                self.grid as i64,
            ))))
    }

    // Attach off-grid native copper to neighboring mesh intersections with
    // continuous segments. The board origin defines one common mesh.
    fn portals(&self, p: Point, layer: u8) -> Result<Vec<(Node, u64, Vec<PathEdge>)>, Failure> {
        Ok(self
            .portal_paths(p, layer)?
            .into_iter()
            .map(|(node, cost, path)| {
                let edges = path
                    .points()
                    .windows(2)
                    .map(|w| link(w[0], w[1], layer))
                    .collect();
                (node, cost, edges)
            })
            .collect())
    }

    fn portal_paths(&self, p: Point, layer: u8) -> Result<Vec<(Node, u64, Elbow)>, Failure> {
        let origin = self.engine.input.bounds.min;
        let nearest: Point = std::array::from_fn(|k| {
            origin[k] + (p[k] - origin[k] + self.pitch / 2).div_euclid(self.pitch) * self.pitch
        });
        let mut result = Vec::with_capacity(9);
        for dx in [-self.pitch, 0, self.pitch] {
            for dy in [-self.pitch, 0, self.pitch] {
                self.engine.work.charge(1)?;
                let q = [nearest[0] + dx, nearest[1] + dy];
                let mut found: Option<(u64, Elbow)> = None;
                'choice: for route in elbow_options(p, q) {
                    let mut cost = 0u64;
                    let mut base = 0u64;
                    for w in route.points().windows(2) {
                        if !self.clear(w[0], w[1], layer)? {
                            continue 'choice;
                        }
                        base = base.saturating_add(self.steps(w[0], w[1], layer));
                        cost = cost.saturating_add(self.price(w[0], w[1], layer)?);
                    }
                    if found.as_ref().is_none_or(|(n, _)| cost < *n) {
                        found = Some((cost, route));
                        // The two elbow orders have equal unpenalized length.
                        // A charged first elbow may still lose to the other.
                        if cost == base {
                            break;
                        }
                    }
                }
                if let Some((cost, path)) = found {
                    result.push(((q, layer), cost, path));
                }
            }
        }
        Ok(result)
    }

    fn to_path<S: std::hash::BuildHasher>(
        &self,
        start: Node,
        parents: &HashMap<Node, (Node, PathEdge), S>,
        roots: &BTreeMap<Node, Vec<PathEdge>>,
        tail: &[PathEdge],
    ) -> Result<Option<Path>, Failure> {
        let mut node = start;
        let mut backwards = Vec::new();
        while let Some(&(parent, edge)) = parents.get(&node) {
            self.engine.work.charge(1)?;
            self.storage(backwards.len() + 1)?;
            backwards.push(edge);
            node = parent;
        }
        let Some(prefix) = roots.get(&node) else {
            return Err(Failure::new(
                Status::InternalError,
                "mesh predecessor lost its source attachment",
            ));
        };
        self.engine
            .work
            .charge((backwards.len() + prefix.len() + tail.len()) as u64)?;
        let mut edges = prefix.clone();
        edges.extend(backwards.into_iter().rev());
        for edge in tail.iter().rev() {
            edges.push(match *edge {
                PathEdge::Track { start, end, layer } => link(end, start, layer),
                PathEdge::Via(via) => PathEdge::Via(via),
            });
        }
        self.validated_edges(edges)
    }

    fn validated_edges(&self, edges: Vec<PathEdge>) -> Result<Option<Path>, Failure> {
        let mut points = Vec::new();
        let mut vias = Vec::new();
        let mut steps = 0u64;
        for &edge in &edges {
            self.engine.work.charge(1)?;
            match edge {
                PathEdge::Track { start, end, layer } => {
                    if points.is_empty() {
                        points.push(start);
                    }
                    points.push(end);
                    steps = steps.saturating_add(self.price(start, end, layer)?);
                }
                PathEdge::Via(v) => {
                    if self
                        .engine
                        .legal_via(
                            self.net,
                            v.at,
                            0,
                            self.engine.layer_count() - 1,
                            ViaKind::Through,
                            &vias,
                        )?
                        .is_none()
                    {
                        return Ok(None);
                    }
                    vias.push(v);
                    if points.is_empty() {
                        points.push(v.at);
                    }
                    points.push(v.at);
                    steps = steps.saturating_add(self.drill_price(v)?);
                }
            }
        }
        Ok((!edges.is_empty()).then_some(Path {
            points,
            edges,
            steps,
        }))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchOrder {
    Ordinary,
    Directed,
}

impl SearchOrder {
    fn priority(self, cost: u64, distance: u64) -> Result<u64, Failure> {
        // Keep the retry's extra distance term local to this heap. Its
        // priority cannot certify a bound for the bidirectional queues.
        let ordinary = super::add_search_cost(cost, distance)?;
        match self {
            Self::Ordinary => Ok(ordinary),
            Self::Directed => super::add_search_cost(ordinary, distance),
        }
    }
}

/// A plated connection can reach the coarse graph on more than one
/// face without drilling a local escape. Surface terminals only get the
/// original graph attempt, leaving their later budget for fine escapes.
pub(super) fn plated_pair(
    engine: &Engine,
    source: &[crate::components::Copper<'_>],
    targets: &[TargetBounds<'_>],
    track_ok: &[bool],
) -> Result<bool, Failure> {
    use crate::components::Copper;
    let work = &engine.work;
    work.charge(track_ok.len() as u64)?;
    let mut allowed = 0u32;
    for (layer, &ok) in track_ok.iter().enumerate() {
        if ok {
            allowed |= 1u32 << layer;
        }
    }
    if allowed.count_ones() < 2 {
        return Ok(false);
    }
    let mut plated = false;
    for goal in targets {
        work.charge(1)?;
        if matches!(goal.copper, Copper::Pad(_)) {
            if goal.mask & allowed == 0 {
                continue;
            }
            if (goal.mask & allowed).count_ones() < 2 || goal.plated_contact(work)?.is_none() {
                return Ok(false);
            }
            plated = true;
        }
    }
    if !plated {
        return Ok(false);
    }
    plated = false;
    for &item in source {
        work.charge(1)?;
        if matches!(item, Copper::Pad(_)) {
            let bounds = TargetBounds::new(item, engine.all_layers_slice(), work)?;
            if bounds.mask & allowed == 0 {
                continue;
            }
            if (bounds.mask & allowed).count_ones() < 2 || bounds.plated_contact(work)?.is_none() {
                return Ok(false);
            }
            plated = true;
        }
    }
    Ok(plated)
}

fn pitch(engine: &Engine, net: u32) -> Result<Option<i64>, Failure> {
    let grid = engine.input.rules.grid_nm;
    let diameter = match engine
        .effective_rules
        .via_dims_for(net, false, engine.all_layers_slice())
    {
        Ok((d, _)) => d,
        Err(e) if e.status == Status::Unroutable => return Ok(None),
        Err(e) => return Err(e),
    };
    let pitch = ((diameter + engine.input.rules.clearance_nm + grid - 1) / grid) * grid;
    if pitch <= grid {
        return Ok(None);
    }
    Ok(Some(pitch))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn retry(
    engine: &Engine,
    net: u32,
    starts: &[(Point, u8, bool)],
    targets: &[TargetBounds<'_>],
    track_ok: &[bool],
    occupied_entries: usize,
    via_cost: u64,
    budget: &mut TrialBudget<'_>,
    expanded: &mut u64,
    frontier: Option<&BlockedFrontier>,
    stop: u64,
) -> Result<Option<Path>, Failure> {
    let Some(pitch) = pitch(engine, net)? else {
        return Ok(None);
    };
    let grid = engine.input.rules.grid_nm;
    let mesh = Mesh {
        engine,
        net,
        grid: grid as u64,
        pitch,
        via_step: engine.layer_policy.scale(via_cost),
        history: None,
        occupied_entries,
        pricing: MeshPricing::Unpenalized,
    };
    mesh.search_entries(
        starts,
        targets,
        track_ok,
        budget,
        expanded,
        frontier,
        stop,
        SearchOrder::Directed,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn connect(
    engine: &Engine,
    net: u32,
    starts: &[(Point, u8, bool)],
    targets: &[TargetBounds<'_>],
    track_ok: &[bool],
    occupied_entries: usize,
    via_cost: u64,
    history: Option<&CongestionHistory>,
    budget: &mut TrialBudget<'_>,
    expanded: &mut u64,
    frontier: Option<&BlockedFrontier>,
    stop: Option<u64>,
) -> Result<Option<Path>, Failure> {
    let Some(pitch) = pitch(engine, net)? else {
        return Ok(None);
    };
    let grid = engine.input.rules.grid_nm;
    let mut mesh = Mesh {
        engine,
        net,
        grid: grid as u64,
        pitch,
        via_step: engine.layer_policy.scale(via_cost),
        history,
        occupied_entries,
        pricing: MeshPricing::Unpenalized,
    };
    // A narrow channel can lie entirely between adjacent rows of the mesh.
    // Refine only when the coarser search has finished without a connection.
    // All pitches together get the same allowance as the original mesh search.
    let stop = stop.unwrap_or_else(|| {
        let share =
            budget.current_limit.saturating_sub(*expanded) / engine.input.nets.len().max(1) as u64;
        expanded.saturating_add(share)
    });
    let guide_stop = expanded
        .saturating_add(engine.surface_search_share.unwrap_or(0))
        .min(stop);
    if let Some(path) = mesh.around_corners(starts, targets, track_ok, &mut || {
        if *expanded >= guide_stop {
            return Ok(false);
        }
        budget.check_before_expand(engine, *expanded, frontier)?;
        *expanded += 1;
        Ok(true)
    })? {
        return Ok(Some(path));
    }
    loop {
        let path = mesh.search(starts, targets, track_ok, budget, expanded, frontier, stop)?;
        if path.is_some() || *expanded >= stop || mesh.pitch == grid {
            return Ok(path);
        }
        mesh.pitch = ((mesh.pitch / grid + 1) / 2) * grid;
    }
}

impl Mesh<'_> {
    #[allow(clippy::too_many_arguments)]
    fn search(
        &self,
        starts: &[(Point, u8, bool)],
        targets: &[TargetBounds<'_>],
        track_ok: &[bool],
        budget: &mut TrialBudget<'_>,
        expanded: &mut u64,
        frontier: Option<&BlockedFrontier>,
        stop: u64,
    ) -> Result<Option<Path>, Failure> {
        // A legal portal can disappear when the zero-penalty search crosses
        // negotiation history. Only retry when a whole endpoint lost its
        // entries. Both attempts share exactly the same stop and trial.
        let lost = std::cell::Cell::new(false);
        let can_price = targets.len() == 1 && self.history.is_some_and(|h| !h.is_empty());
        let checked = Mesh {
            pricing: if can_price {
                MeshPricing::Observe(&lost)
            } else {
                self.pricing
            },
            ..*self
        };
        let first = checked.search_entries(
            starts,
            targets,
            track_ok,
            budget,
            expanded,
            frontier,
            stop,
            SearchOrder::Ordinary,
        )?;
        if first.is_none() && lost.get() && *expanded < stop {
            let paid = Mesh {
                pricing: MeshPricing::Forward,
                ..*self
            };
            return paid.search_entries(
                starts,
                targets,
                track_ok,
                budget,
                expanded,
                frontier,
                stop,
                SearchOrder::Ordinary,
            );
        }
        Ok(first)
    }

    #[allow(clippy::too_many_arguments)]
    fn search_entries(
        &self,
        starts: &[(Point, u8, bool)],
        targets: &[TargetBounds<'_>],
        track_ok: &[bool],
        budget: &mut TrialBudget<'_>,
        expanded: &mut u64,
        frontier: Option<&BlockedFrontier>,
        stop: u64,
        order: SearchOrder,
    ) -> Result<Option<Path>, Failure> {
        let engine = self.engine;
        let net = self.net;
        // Existing planar entries already reach the lattice. Divide
        // supplemental drill exploration among the competing attachments,
        // leaving a share to search between the registered entries.
        let optional_expansions =
            stop.saturating_sub(*expanded) / (starts.len() + targets.len() + 1) as u64;
        let mut expand = |expanded: &mut u64| {
            if *expanded >= stop {
                return Ok(false);
            }
            budget.check_before_expand(engine, *expanded, frontier)?;
            *expanded += 1;
            Ok(true)
        };
        // Varying prefix and tail lengths incur different atomic work charges.
        // Traverse terminal nodes in coordinate/layer order, including on exhaustion.
        let mut goals = BTreeMap::<Node, (u64, Vec<PathEdge>)>::new();
        let mut ends = Vec::new();
        let target_mesh = Self {
            pricing: if self.pricing.paid() {
                MeshPricing::Reverse
            } else {
                self.pricing
            },
            ..*self
        };
        let mut plated_layers = 0;
        for target in targets {
            // A terminal's local drill search can use the last expansion.
            // Connecting two entries still needs at least one mesh step.
            if *expanded >= stop {
                return Ok(None);
            }
            let mut attach = |center, layer, plated| -> Result<(), Failure> {
                let layer = layer as u8;
                ends.push((center, layer));
                let portals = if plated {
                    // The barrel already reaches this layer. Connect with a trace
                    // and keep its existing hole out of the list of new drills.
                    target_mesh.portals(center, layer)?
                } else {
                    target_mesh.contact_portals(
                        center,
                        layer,
                        track_ok,
                        goals.len(),
                        optional_expansions,
                        &mut || expand(expanded),
                    )?
                };
                for (node, cost, edges) in portals {
                    if goals.get(&node).is_none_or(|(n, _)| cost < *n) {
                        self.storage(goals.len() + ends.len() + 1)?;
                        goals.insert(node, (cost, edges));
                    }
                }
                Ok(())
            };
            if let Some((center, mask)) = target.plated_contact(&engine.work)? {
                if targets.len() == 1 {
                    plated_layers = mask;
                }
                for (layer, &allowed) in track_ok.iter().enumerate() {
                    engine.work.charge(1)?;
                    if allowed
                        && mask & (1 << layer) != 0
                        && self.clear(center, center, layer as u8)?
                    {
                        attach(center, layer, true)?;
                    }
                }
            } else if let Some((center, layer)) = target.surface_contact(track_ok, &engine.work)? {
                attach(center, layer, false)?;
            }
        }
        if goals.is_empty() || *expanded >= stop {
            return Ok(None);
        }
        if let MeshPricing::Observe(rejected) = self.pricing {
            rejected.set(false);
        }
        let priced = self.pricing.paid();
        if priced && targets[0].plated_contact(&engine.work)?.is_none() {
            self.drilled_goals(&mut goals, track_ok, ends.len())?;
        }
        let min_step = engine.layer_policy.minimum_step(net);
        let estimate = |(p, layer): Node| -> Result<u64, Failure> {
            engine.work.charge(ends.len() as u64)?;
            let distance = ends
                .iter()
                .map(|&(q, face)| {
                    ((p[0].abs_diff(q[0]) + p[1].abs_diff(q[1])).div_ceil(self.grid))
                        .saturating_mul(min_step)
                        .saturating_add(if layer == face { 0 } else { self.via_step })
                })
                .min()
                .unwrap_or(0);
            Ok(distance)
        };
        let mut open = BinaryHeap::new();
        let mut costs = HashMap::new();
        let mut roots = BTreeMap::new();
        let mut parents = FxHashMap::default();
        let mut source_layers = 0u32;
        for &(p, layer, via_only) in starts {
            if *expanded >= stop {
                return Ok(None);
            }
            engine.work.charge(1)?;
            if via_only || !track_ok[layer as usize] {
                continue;
            }
            source_layers |= 1u32 << layer;
            for (node, cost, edges) in self.contact_portals(
                p,
                layer,
                track_ok,
                costs.len() + open.len() + roots.len() + goals.len(),
                optional_expansions,
                &mut || expand(expanded),
            )? {
                if costs.get(&node).is_none_or(|&c| cost < c) {
                    self.storage(costs.len() + open.len() + roots.len() + goals.len() + 3)?;
                    open.push(Reverse((
                        order.priority(cost, estimate(node)?)?,
                        Reverse(cost),
                        node,
                    )));
                    costs.insert(node, cost);
                    roots.insert(node, edges);
                }
            }
        }

        if roots.is_empty() || *expanded >= stop {
            return Ok(None);
        }
        if let MeshPricing::Observe(rejected) = self.pricing {
            rejected.set(false);
        }
        // Share the remaining mesh allowance between complete visible
        // connections and exploration through the ordinary graph.
        let visibility_stop = *expanded + stop.saturating_sub(*expanded) / 2;
        let outer_faces = 1 | (1 << (engine.layer_count() - 1));
        let proposal = if order == SearchOrder::Ordinary && *expanded < visibility_stop {
            self.visible_entries(
                &roots,
                &costs,
                &goals,
                if source_layers & !outer_faces != 0 {
                    plated_layers & source_layers
                } else {
                    0
                },
                costs.len() + open.len() + roots.len() + goals.len() + parents.len(),
                &mut || {
                    if *expanded >= visibility_stop {
                        return Ok(false);
                    }
                    budget.check_before_expand(engine, *expanded, frontier)?;
                    *expanded += 1;
                    Ok(true)
                },
            )?
        } else {
            None
        };
        let mut preferred = if priced && !ends.is_empty() && !starts.is_empty() {
            self.common_approach(starts[0].0, ends[0].0, &roots, &goals)?
        } else {
            None
        };

        // Search the common plane first. Park the other entries and preserve
        // every relaxation. A connection or a closed plane restores the full
        // queue before comparing the incumbent with its lower bound.
        let mut deferred = BinaryHeap::new();
        if let Some(plane) = preferred {
            self.storage(costs.len() + parents.len() + roots.len() + goals.len() + 2 * open.len())?;
            engine.work.charge(open.len() as u64)?;
            for entry in std::mem::take(&mut open).into_vec() {
                if (entry.0).2 .1 == plane {
                    open.push(entry);
                } else {
                    deferred.push(entry);
                }
            }
        }
        let mut best_path: Option<Path> = proposal;
        loop {
            if preferred.is_some() && (open.is_empty() || best_path.is_some()) {
                engine.work.charge(deferred.len() as u64)?;
                open.append(&mut deferred);
                preferred = None;
            }
            let Some(Reverse((priority, Reverse(cost), node))) = open.pop() else {
                break;
            };
            engine.work.charge(1)?;
            if best_path.as_ref().is_some_and(|p| p.steps <= priority) {
                break;
            }
            if costs.get(&node) != Some(&cost) {
                continue;
            }
            if *expanded >= stop {
                break;
            }
            budget.check_before_expand(engine, *expanded, frontier)?;
            *expanded += 1;
            if let Some((tail_cost, tail)) = goals.get(&node) {
                // Two neighboring mesh attachments can have different terminal
                // lengths. Retain the complete cost before comparing open nodes.
                if best_path
                    .as_ref()
                    .is_none_or(|p| cost.saturating_add(*tail_cost) < p.steps)
                {
                    if let Some(path) = self.to_path(node, &parents, &roots, tail)? {
                        best_path = Some(path);
                    }
                }
            }
            let (at, layer) = node;
            let mut push = |dest, edge, delta| -> Result<(), Failure> {
                let g = super::add_search_cost(cost, delta)?;
                if costs.get(&dest).is_none_or(|&old| g < old) {
                    self.storage(
                        costs.len()
                            + open.len()
                            + deferred.len()
                            + roots.len()
                            + goals.len()
                            + parents.len()
                            + 3,
                    )?;
                    costs.insert(dest, g);
                    parents.insert(dest, (node, edge));
                    let queue = if preferred.is_some_and(|l| dest.1 != l) {
                        &mut deferred
                    } else {
                        &mut open
                    };
                    queue.push(Reverse((
                        order.priority(g, estimate(dest)?)?,
                        Reverse(g),
                        dest,
                    )));
                }
                Ok(())
            };
            for (dx, dy) in [
                (1, 0),
                (0, 1),
                (-1, 0),
                (0, -1),
                (1, 1),
                (-1, 1),
                (1, -1),
                (-1, -1),
            ] {
                let q = [at[0] + dx * self.pitch, at[1] + dy * self.pitch];
                if self.clear(at, q, layer)? {
                    push((q, layer), link(at, q, layer), self.price(at, q, layer)?)?;
                }
            }
            let last = engine.layer_count() - 1;
            let via = PlacedViaKey {
                at,
                start_layer: 0,
                end_layer: last as u8,
                kind: 0,
            };
            if engine
                .legal_via(net, at, 0, last, ViaKind::Through, &[])?
                .is_some()
                && self.accepts(&[PathEdge::Via(via)])?
            {
                for (other, &allowed) in track_ok.iter().enumerate() {
                    if allowed && usize::from(layer) != other {
                        push(
                            (at, other as u8),
                            PathEdge::Via(via),
                            self.drill_price(via)?,
                        )?;
                    }
                }
            }
        }
        if let MeshPricing::Observe(rejected) = self.pricing {
            rejected.set(false);
        }
        Ok(best_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Input;

    #[test]
    fn exhausted_attachments_leave_the_remaining_mesh_terminals_unvisited() {
        use crate::components::Copper;

        let mut input: Input = serde_json::from_str(include_str!(
            "../../tests/fixtures/multiterminal-native-two-nets.json"
        ))
        .unwrap();
        input.layers = vec!["F.Cu".into(), "B.Cu".into()];
        input.tracks.clear();
        input.pads.truncate(1);
        input.pads[0].layers = vec!["F.Cu".into()];
        // A small opening between mesh points forces a local drill search
        // before the source can reach the lattice.
        input.rule_areas.push(serde_json::from_value(serde_json::json!({
            "id": "915a6bbe-d612-4849-9842-6bf86aa35801", "layers": ["F.Cu"],
            "outer": [[7000000,7000000],[14000000,7000000],[14000000,14000000],[7000000,14000000]],
            "holes": [[[10250000,10250000],[10250000,10750000],[10750000,10750000],[10750000,10250000]]],
            "no_tracks": true, "no_vias": true
        })).unwrap());
        let engine = Engine::new(input).unwrap();
        let _work = engine.work.scope();
        let target = TargetBounds::new(
            Copper::Pad(&engine.input.pads[0]),
            engine.all_layers_slice(),
            &engine.work,
        )
        .unwrap();
        let mesh = Mesh {
            engine: &engine,
            net: 1,
            grid: 250_000,
            pitch: 1_000_000,
            via_step: 5,
            history: None,
            occupied_entries: 0,
            pricing: MeshPricing::Unpenalized,
        };
        let isolated = ([10_500_000, 10_500_000], 0, false);
        let reachable = ([5_000_000, 10_000_000], 0, false);
        assert!(mesh.portals(isolated.0, 0).unwrap().is_empty());
        let attempt = |starts: &[(Point, u8, bool)], stop| {
            let mut expanded = 0;
            let before = engine.work.used();
            let path = mesh
                .search(
                    starts,
                    std::slice::from_ref(&target),
                    &[true; 2],
                    &mut TrialBudget::fixed(100),
                    &mut expanded,
                    None,
                    stop,
                )
                .unwrap();
            (expanded, engine.work.used() - before, path.is_some())
        };
        assert!(attempt(&[reachable], 100).2);
        let first = attempt(&[isolated], 1);
        assert_eq!((first.0, first.2), (1, false));
        assert_eq!(attempt(&[isolated, reachable], 1), first);
        assert_eq!(attempt(&[reachable], 0), (0, 0, false));
    }

    #[test]
    fn portal_elbows_include_the_first_clear_order_at_the_same_grid_price() {
        let mut input: Input = serde_json::from_str(include_str!(
            "../../tests/fixtures/multiterminal-native-two-nets.json"
        ))
        .unwrap();
        input.tracks.clear();
        input.pads.retain(|p| p.net == 1);
        let a = [8_800_000, 7_200_000];
        let b = [12_000_000, 12_000_000];
        for blocked in [false, true] {
            let mut board = input.clone();
            if blocked {
                board.pads[0].net = 3;
                board.pads[0].at = [11_650_000, 10_050_000];
                board.pads[0].shape = crate::model::Shape::Circle { radius_nm: 100_000 };
                board.rules.clearance_nm = 100_000;
            }
            let engine = Engine::new(board).unwrap();
            let mesh = Mesh {
                engine: &engine,
                net: 1,
                grid: 250_000,
                pitch: 4_000_000,
                via_step: 5,
                history: None,
                occupied_entries: 0,
                pricing: MeshPricing::Unpenalized,
            };
            let options = crate::diff_pair::octilinear_elbow_paths(a, b);
            let prices: Vec<_> = options
                .iter()
                .map(|r| r.windows(2).map(|s| mesh.steps(s[0], s[1], 0)).sum::<u64>())
                .collect();
            assert_eq!(prices, [33, 33]);
            let (node, price, edges) = mesh
                .portals(a, 0)
                .unwrap()
                .into_iter()
                .find(|r| r.0 == (b, 0))
                .unwrap();
            assert_eq!(node, (b, 0));
            assert_eq!(price, prices[0]);
            let expected: Vec<_> = options[usize::from(blocked)]
                .windows(2)
                .map(|s| link(s[0], s[1], 0))
                .collect();
            assert_eq!(edges, expected);
        }
    }

    #[test]
    fn plated_terminal_connects_on_its_listed_inner_layer_without_a_new_hole() {
        use crate::components::Copper;
        use crate::model::DrillShape;

        let mut input: Input = serde_json::from_str(include_str!(
            "../../tests/fixtures/multiterminal-native-two-nets.json"
        ))
        .unwrap();
        input.layers = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]
            .map(str::to_owned)
            .to_vec();
        input.pads.truncate(1);
        input.pads[0].layers = vec!["F.Cu".into(), "In2.Cu".into(), "B.Cu".into()];
        input.pads[0].drill = Some(DrillShape::Circle {
            diameter_nm: 400_000,
        });
        input.tracks.clear();
        let engine = Engine::new(input).unwrap();
        let goal = TargetBounds::new(
            Copper::Pad(&engine.input.pads[0]),
            engine.all_layers_slice(),
            &engine.work,
        )
        .unwrap();
        let mesh = Mesh {
            engine: &engine,
            net: 1,
            grid: 250_000,
            pitch: 1_000_000,
            via_step: 5,
            history: None,
            occupied_entries: 0,
            pricing: MeshPricing::Unpenalized,
        };
        for (layer, expected) in [(1, false), (2, true)] {
            let mut allowed = [false; 4];
            allowed[layer] = true;
            let mut expanded = 0;
            let path = mesh
                .search(
                    &[([12_000_000, 10_000_000], layer as u8, false)],
                    std::slice::from_ref(&goal),
                    &allowed,
                    &mut TrialBudget::fixed(5_000),
                    &mut expanded,
                    None,
                    5_000,
                )
                .unwrap();
            assert_eq!(path.is_some(), expected);
            if let Some(path) = path {
                assert_eq!(
                    path.points.last(),
                    Some(&engine.input.pads[0].copper_center())
                );
                assert!(!path.edges.is_empty());
                assert!(path
                    .edges
                    .iter()
                    .all(|e| matches!(*e, PathEdge::Track { layer: 2, .. })));
            }
        }
    }

    #[test]
    fn mesh_checks_hole_spacing_between_new_drills_before_returning_a_route() {
        let mut input: Input = serde_json::from_str(include_str!(
            "../../tests/fixtures/multiterminal-native-two-nets.json"
        ))
        .unwrap();
        input.layers = vec![
            "F.Cu".into(),
            "In1.Cu".into(),
            "In2.Cu".into(),
            "B.Cu".into(),
        ];
        input.pads.clear();
        input.tracks.clear();
        let engine = Engine::new(input).unwrap();
        let mesh = Mesh {
            engine: &engine,
            net: 1,
            grid: 250_000,
            pitch: 1_000_000,
            via_step: 5,
            history: None,
            occupied_entries: 0,
            pricing: MeshPricing::Unpenalized,
        };
        for (separation, accepted) in [(1, false), (2_000_000, true)] {
            let a = [10_000_000, 8_000_000];
            let b = [a[0] + separation, a[1]];
            let via = |at| PlacedViaKey {
                at,
                start_layer: 0,
                end_layer: 3,
                kind: 0,
            };
            assert!(engine
                .legal_via(1, a, 0, 3, ViaKind::Through, &[])
                .unwrap()
                .is_some());
            assert!(engine
                .legal_via(1, b, 0, 3, ViaKind::Through, &[])
                .unwrap()
                .is_some());
            let start = (a, 0);
            let end = (b, 0);
            let parents = HashMap::from([
                ((a, 1), (start, PathEdge::Via(via(a)))),
                ((b, 1), ((a, 1), link(a, b, 1))),
                (end, ((b, 1), PathEdge::Via(via(b)))),
            ]);
            let roots = BTreeMap::from([(start, Vec::new())]);
            let route = mesh.to_path(end, &parents, &roots, &[]).unwrap();
            assert_eq!(route.is_some(), accepted);
            if let Some(path) = route {
                assert_eq!(path.points, [a, a, b, b]);
            }
            // A drill in the target attachment must survive reversal and be
            // checked against the drill in the source attachment.
            let roots = BTreeMap::from([((b, 1), vec![PathEdge::Via(via(a)), link(a, b, 1)])]);
            let contact = [b[0], b[1] + 200_000];
            let tail = [link(contact, b, 0), PathEdge::Via(via(b))];
            let route = mesh
                .to_path((b, 1), &HashMap::new(), &roots, &tail)
                .unwrap();
            assert_eq!(route.is_some(), accepted);
            if let Some(path) = route {
                assert_eq!(path.points, [a, a, b, b, contact]);
                assert_eq!(
                    path.steps,
                    mesh.steps(a, b, 1) + mesh.steps(b, contact, 0) + 10
                );
            }
        }
    }
}

#[cfg(test)]
mod retry_tests;
