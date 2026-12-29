//! Global multi-net PathFinder congestion negotiation and bounded rip-up/reroute.
use crate::{
    geometry,
    model::{Failure, Point, Status, Via, MAX_EXPANSIONS},
    rules::DruItemKind,
    spatial::{CopperAabb, SweptAabb, TrackGeom},
    Engine, NetOrderMode, Transaction, TransactionError,
};
use rayon::prelude::*;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::ControlFlow,
};

#[cfg(feature = "congestion-experiment")]
pub(crate) mod congestion_experiment;
mod covered_terminal;
mod history_index;
#[cfg(any(test, feature = "blocker-experiment"))]
mod local_query;
mod restored_branches;

const BASE_CONTEST_INC: u64 = 4;
const RIP_FOOTPRINT_INC: u64 = 4;
const FRONTIER_INC: u64 = 1;
const HISTORY_CAP: u64 = 24;
const MAX_HISTORY_CELLS: usize = 65_536;
const MAX_FRONTIER_PROBES: usize = 4096;
const MAX_STATIC_FRONTIER_PROBES: usize = 1024;
const MAX_STAMP_STEPS_PER_ITEM: i64 = 512;
const MAX_RIPS_PER_UNIT: u32 = 8;
const MAX_CO_VICTIMS: usize = 4;
const MAX_RIPS_PER_ROUND: usize = 32;
const MAX_GLOBAL_PASSES: usize = 6;
const TRIAL_EXPANSION_CAP: u64 = 40_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "route-trace", derive(serde::Serialize))]
pub enum RouteUnitId {
    DiffPair(usize),
    SingleNet(u32),
}

#[derive(Clone, Debug)]
pub struct UnitSpec {
    pub id: RouteUnitId,
    pub nets: Vec<u32>,
    pub priority_tier: u8,
    pub rippable_by_single: bool,
}

#[derive(Debug)]
pub enum UnitRouteError {
    Blocked(BlockedFrontier),
    Fatal(Failure),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NegotiationStats {
    pub initial_routed: usize,
    pub initial_failed: usize,
    pub rounds_attempted: u64,
    pub rounds_committed: u64,
    pub rounds_rolled_back: u64,
    pub global_passes: u64,
    pub units_ripped: u64,
    pub victim_recoveries: u64,
    pub history_cells_peak: usize,
    pub history_evictions: u64,
    pub frontier_probes: u64,
    pub expanded_states: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BlockedProbe {
    Edge {
        layer: u8,
        a: Point,
        b: Point,
    },
    ViaSite {
        start_layer: u8,
        end_layer: u8,
        at: Point,
    },
}

#[derive(Clone, Debug, Default)]
pub struct BlockedFrontier {
    probes: Vec<BlockedProbe>,
    seen: rustc_hash::FxHashSet<BlockedProbe>,
    static_probes: Vec<BlockedProbe>,
    static_seen: rustc_hash::FxHashSet<BlockedProbe>,
    total_seen: u64,
    truncated: bool,
}

impl BlockedFrontier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.probes.is_empty() && self.static_probes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.probes.len() + self.static_probes.len()
    }

    pub fn total_seen(&self) -> u64 {
        self.total_seen
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub fn probes(&self) -> &[BlockedProbe] {
        &self.probes
    }

    pub fn static_probes(&self) -> &[BlockedProbe] {
        &self.static_probes
    }

    fn push_probe(&mut self, probe: BlockedProbe, from_generated: bool) {
        self.total_seen = self.total_seen.saturating_add(1);
        // Only the vectors determine replay order. Once a distinct probe
        // overflowed either cap, another lookup in a full set cannot change
        // the result. The other class can still have room.
        let (probes, seen, cap) = if from_generated {
            (&mut self.probes, &mut self.seen, MAX_FRONTIER_PROBES)
        } else {
            (
                &mut self.static_probes,
                &mut self.static_seen,
                MAX_STATIC_FRONTIER_PROBES,
            )
        };
        if probes.len() >= cap {
            self.truncated = self.truncated || !seen.contains(&probe);
        } else if seen.insert(probe) {
            probes.push(probe);
        }
    }

    pub fn push_edge(&mut self, layer: u8, a: Point, b: Point) {
        self.push_probe(BlockedProbe::Edge { layer, a, b }, true);
    }

    pub fn push_via_site(&mut self, start_layer: u8, end_layer: u8, at: Point) {
        self.push_probe(
            BlockedProbe::ViaSite {
                start_layer,
                end_layer,
                at,
            },
            true,
        );
    }

    pub fn push_edge_classified(&mut self, layer: u8, a: Point, b: Point, from_generated: bool) {
        self.push_probe(BlockedProbe::Edge { layer, a, b }, from_generated);
    }

    pub fn push_via_site_classified(
        &mut self,
        start_layer: u8,
        end_layer: u8,
        at: Point,
        from_generated: bool,
    ) {
        self.push_probe(
            BlockedProbe::ViaSite {
                start_layer,
                end_layer,
                at,
            },
            from_generated,
        );
    }
}

fn cell_coord(pt: Point, bounds_min: Point, grid_nm: i64) -> (i64, i64) {
    let g = grid_nm.max(1);
    (
        (pt[0] - bounds_min[0]).div_euclid(g),
        (pt[1] - bounds_min[1]).div_euclid(g),
    )
}

#[derive(Clone, Debug)]
struct HistoryCheckpoint {
    undo: Vec<((u8, i64, i64), Option<u64>)>,
    seen: BTreeSet<(u8, i64, i64)>,
    peak_cells: usize,
    evictions: u64,
}

#[derive(Clone, Debug)]
pub struct CongestionHistory {
    #[cfg(feature = "congestion-experiment")]
    experiment: congestion_experiment::Experiment,
    // Queue expansion makes many point lookups, most of them misses.
    // Range probes still need the same ordered keys and charge sequence.
    cells: rustc_hash::FxHashMap<(u8, i64, i64), u64>,
    ordered: history_index::Rows,
    eviction_index: BTreeSet<(u64, u8, i64, i64)>,
    peak_cells: usize,
    evictions: u64,
    weight_mul: u64,
}

impl Default for CongestionHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl CongestionHistory {
    pub fn new() -> Self {
        Self::with_weight_mul(1)
    }

    pub fn with_weight_mul(weight_mul: u64) -> Self {
        Self {
            #[cfg(feature = "congestion-experiment")]
            experiment: congestion_experiment::Experiment::configured(),
            cells: rustc_hash::FxHashMap::default(),
            ordered: Default::default(),
            eviction_index: BTreeSet::new(),
            peak_cells: 0,
            evictions: 0,
            weight_mul: weight_mul.max(1),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    pub fn len(&self) -> usize {
        self.cells.len()
    }

    pub fn peak_len(&self) -> usize {
        self.peak_cells
    }

    pub fn evictions(&self) -> u64 {
        self.evictions
    }

    #[cfg(test)]
    fn index_consistent(&self) -> bool {
        self.cells.len() == self.ordered.keys().len()
            && self
                .ordered
                .keys()
                .iter()
                .all(|k| self.cells.contains_key(k))
            && self.cells.len() == self.eviction_index.len()
            && self
                .cells
                .iter()
                .all(|(&(l, cx, cy), &w)| self.eviction_index.contains(&(w, l, cx, cy)))
    }

    fn checkpoint(&self) -> HistoryCheckpoint {
        HistoryCheckpoint {
            undo: Vec::new(),
            seen: BTreeSet::new(),
            peak_cells: self.peak_cells,
            evictions: self.evictions,
        }
    }

    fn rollback(&mut self, ckpt: HistoryCheckpoint) {
        for (key, prev_opt) in ckpt.undo.into_iter().rev() {
            if let Some(cur_w) = self.cells.remove(&key) {
                self.ordered.edit().remove(&key);
                let removed = self.eviction_index.remove(&(cur_w, key.0, key.1, key.2));
                debug_assert!(removed);
            }
            if let Some(prev_w) = prev_opt {
                self.ordered.edit().insert(key);
                self.cells.insert(key, prev_w);
                self.eviction_index.insert((prev_w, key.0, key.1, key.2));
            }
        }
        self.peak_cells = ckpt.peak_cells;
        self.evictions = ckpt.evictions;
    }

    #[inline]
    fn effective_weight(&self, key: (u8, i64, i64)) -> u64 {
        let weight = self.cells.get(&key).copied().unwrap_or(0);
        #[cfg(feature = "congestion-experiment")]
        let weight = self.experiment.effective(key, weight);
        weight
    }

    pub fn step_penalty(&self, layer: u8, pt: Point, bounds_min: Point, grid_nm: i64) -> u64 {
        if self.cells.is_empty() {
            return 0;
        }
        let (cx, cy) = cell_coord(pt, bounds_min, grid_nm);
        self.effective_weight((layer, cx, cy))
    }

    /// An axial or 45-degree track can only charge cells containing an
    /// integer point on its centerline. Keep the conservative bounding
    /// rectangle for other inclinations and clipped terminal approaches.
    pub(crate) fn unpenalized_track(
        &self,
        engine: &Engine,
        layer: u8,
        a: Point,
        b: Point,
    ) -> Result<bool, Failure> {
        let origin = engine.input.bounds.min;
        let grid = engine.input.rules.grid_nm;
        let (ax, ay) = cell_coord(a, origin, grid);
        let (bx, by) = cell_coord(b, origin, grid);
        let ys = ay.min(by)..=ay.max(by);
        let diagonal = a != b && a[0].abs_diff(b[0]) == a[1].abs_diff(b[1]);
        engine.charge_work(1)?;
        self.ordered
            .clear(engine.work(), layer, ax.min(bx)..=ax.max(bx), ys, |x, y| {
                if diagonal {
                    // In board coordinates the line has constant x-y or x+y.
                    // Its value over this cell ranges from one integer corner
                    // to the opposite corner. The high grid boundary belongs
                    // to the following cell, including at a diagonal corner.
                    let lo = [origin[0] + x * grid, origin[1] + y * grid];
                    let hi = lo.map(|v| v + grid - 1);
                    let (min, line, max) = if (b[0] > a[0]) == (b[1] > a[1]) {
                        (lo[0] - hi[1], a[0] - a[1], hi[0] - lo[1])
                    } else {
                        (lo[0] + lo[1], a[0] + a[1], hi[0] + hi[1])
                    };
                    if line < min || line > max {
                        return true;
                    }
                }
                self.effective_weight((layer, x, y)) == 0
            })
    }

    /// Price each directed fine-grid move, including the clipped last move.
    /// A 45-degree centerline with unequal native X/Y phases crosses one
    /// axis boundary first. Charge that intervening cell as well.
    pub(crate) fn octilinear_penalty(
        &self,
        engine: &Engine,
        layer: u8,
        from: Point,
        to: Point,
    ) -> Result<u64, Failure> {
        if self.cells.is_empty() || from == to {
            return Ok(0);
        }
        let origin = engine.input.bounds.min;
        let grid = engine.input.rules.grid_nm;
        let delta = [to[0] - from[0], to[1] - from[1]];
        let length = delta[0].abs().max(delta[1].abs());
        debug_assert!(delta[0] == 0 || delta[1] == 0 || delta[0].abs() == delta[1].abs());
        let cell = |point| {
            let (x, y) = cell_coord(point, origin, grid);
            [x, y]
        };
        let weight = |p: Point| self.effective_weight((layer, p[0], p[1]));
        let mut previous = from;
        let mut at = cell(from);
        let mut distance = 0;
        let mut cost = 0u64;
        while distance < length {
            engine.charge_work(1)?;
            distance = (distance + grid).min(length);
            let tip = std::array::from_fn(|k| from[k] + delta[k].signum() * distance);
            let next = cell(tip);
            if at[0] != next[0] && at[1] != next[1] {
                let first = std::array::from_fn::<_, 2, _>(|k| {
                    let boundary = origin[k] + at[k].max(next[k]) * grid;
                    boundary.abs_diff(previous[k])
                });
                if first[0] != first[1] {
                    engine.charge_work(1)?;
                    let middle = if first[0] < first[1] {
                        [next[0], at[1]]
                    } else {
                        [at[0], next[1]]
                    };
                    cost = cost.saturating_add(weight(middle));
                }
            }
            cost = cost.saturating_add(weight(next));
            previous = tip;
            at = next;
        }
        Ok(cost)
    }

    pub fn via_penalty(
        &self,
        at: Point,
        start_layer: u8,
        end_layer: u8,
        bounds_min: Point,
        grid_nm: i64,
    ) -> u64 {
        if self.cells.is_empty() {
            return 0;
        }
        let (cx, cy) = cell_coord(at, bounds_min, grid_nm);
        let lo = start_layer.min(end_layer);
        let hi = start_layer.max(end_layer);
        let mut total = 0u64;
        for layer in lo..=hi {
            total = total.saturating_add(self.effective_weight((layer, cx, cy)));
        }
        total
    }

    #[cfg(test)]
    pub(crate) fn add_weight(
        &mut self,
        key: (u8, i64, i64),
        delta: u64,
        engine: &Engine,
    ) -> Result<(), Failure> {
        self.add_weight_logged(key, delta, engine, None)
    }

    fn add_weight_logged(
        &mut self,
        key: (u8, i64, i64),
        delta: u64,
        engine: &Engine,
        mut ckpt: Option<&mut HistoryCheckpoint>,
    ) -> Result<(), Failure> {
        engine.charge_work(1)?;
        let cap = HISTORY_CAP.saturating_mul(self.weight_mul);
        let scaled_delta = delta.saturating_mul(self.weight_mul);
        if let Some(&old_w) = self.cells.get(&key) {
            let new_w = old_w.saturating_add(scaled_delta).min(cap);
            if new_w != old_w {
                if let Some(c) = ckpt.as_deref_mut() {
                    if c.seen.insert(key) {
                        c.undo.push((key, Some(old_w)));
                    }
                }
                #[cfg(feature = "congestion-experiment")]
                self.experiment.increment(key, new_w - old_w);
                self.cells.insert(key, new_w);
                let removed = self.eviction_index.remove(&(old_w, key.0, key.1, key.2));
                debug_assert!(removed);
                self.eviction_index.insert((new_w, key.0, key.1, key.2));
            }
            return Ok(());
        }
        if self.cells.len() >= MAX_HISTORY_CELLS {
            engine.charge_work(1)?;
            if let Some((evict_w, l, cx, cy)) = self.eviction_index.pop_first() {
                let evict_key = (l, cx, cy);
                if let Some(c) = ckpt.as_deref_mut() {
                    if c.seen.insert(evict_key) {
                        c.undo.push((evict_key, Some(evict_w)));
                    }
                }
                #[cfg(feature = "congestion-experiment")]
                self.experiment.evict(evict_key);
                self.ordered.edit().remove(&evict_key);
                let removed = self.cells.remove(&evict_key);
                debug_assert_eq!(removed, Some(evict_w));
                self.evictions = self.evictions.saturating_add(1);
            }
        }
        let init_w = scaled_delta.min(cap);
        if let Some(c) = ckpt.as_deref_mut() {
            if c.seen.insert(key) {
                c.undo.push((key, None));
            }
        }
        #[cfg(feature = "congestion-experiment")]
        self.experiment.increment(key, init_w);
        self.ordered.edit().insert(key);
        self.cells.insert(key, init_w);
        self.eviction_index.insert((init_w, key.0, key.1, key.2));
        self.peak_cells = self.peak_cells.max(self.cells.len());
        Ok(())
    }
}

impl CongestionHistory {
    fn stamp_probe_logged(
        &mut self,
        key: (u8, i64, i64),
        engine: &Engine,
        ckpt: Option<&mut HistoryCheckpoint>,
    ) -> Result<(), Failure> {
        // Still pay for every raw probe considered in the movable-only arm.
        // Exact contested cells and confirmed victim footprints are distinct.
        #[cfg(feature = "congestion-experiment")]
        if self.experiment.withhold_raw_probe() {
            return engine.charge_work(1);
        }
        self.add_weight_logged(key, FRONTIER_INC, engine, ckpt)
    }

    fn stamp_frontier_logged(
        &mut self,
        frontier: &BlockedFrontier,
        engine: &Engine,
        mut ckpt: Option<&mut HistoryCheckpoint>,
    ) -> Result<(), Failure> {
        let bounds_min = engine.input().bounds.min;
        let grid_nm = engine.input().rules.grid_nm;
        let mut stamped: BTreeSet<(u8, i64, i64)> = BTreeSet::new();
        for &probe in frontier
            .probes()
            .iter()
            .chain(frontier.static_probes().iter())
        {
            match probe {
                BlockedProbe::Edge { layer, a, b } => {
                    let c_a = cell_coord(a, bounds_min, grid_nm);
                    let c_b = cell_coord(b, bounds_min, grid_nm);
                    if stamped.insert((layer, c_b.0, c_b.1)) {
                        self.stamp_probe_logged(
                            (layer, c_b.0, c_b.1),
                            engine,
                            ckpt.as_deref_mut(),
                        )?;
                    }
                    if c_a != c_b && stamped.insert((layer, c_a.0, c_a.1)) {
                        self.stamp_probe_logged(
                            (layer, c_a.0, c_a.1),
                            engine,
                            ckpt.as_deref_mut(),
                        )?;
                    }
                }
                BlockedProbe::ViaSite {
                    start_layer,
                    end_layer,
                    at,
                } => {
                    let (cx, cy) = cell_coord(at, bounds_min, grid_nm);
                    for layer in start_layer.min(end_layer)..=start_layer.max(end_layer) {
                        if stamped.insert((layer, cx, cy)) {
                            self.stamp_probe_logged((layer, cx, cy), engine, ckpt.as_deref_mut())?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn stamp_cells_logged(
        &mut self,
        cells: &BTreeSet<(u8, i64, i64)>,
        delta: u64,
        engine: &Engine,
        mut ckpt: Option<&mut HistoryCheckpoint>,
    ) -> Result<(), Failure> {
        for &cell in cells {
            self.add_weight_logged(cell, delta, engine, ckpt.as_deref_mut())?;
        }
        Ok(())
    }

    fn stamp_unit_footprint_logged(
        &mut self,
        unit: &UnitSpec,
        engine: &Engine,
        ckpt: Option<&mut HistoryCheckpoint>,
    ) -> Result<(), Failure> {
        let bounds_min = engine.input().bounds.min;
        let grid_nm = engine.input().rules.grid_nm.max(1);
        let mut cells: BTreeSet<(u8, i64, i64)> = BTreeSet::new();
        for &net in &unit.nets {
            for t in engine.copper().net_generated_tracks(net) {
                engine.charge_work(1)?;
                let Some(l_idx) = engine.layer_index(&t.layer) else {
                    continue;
                };
                let layer = l_idx as u8;
                let dx = (t.end[0] - t.start[0]).abs();
                let dy = (t.end[1] - t.start[1]).abs();
                let steps = (dx.max(dy) / grid_nm).max(1);
                let step_stride = if steps > MAX_STAMP_STEPS_PER_ITEM {
                    steps / MAX_STAMP_STEPS_PER_ITEM
                } else {
                    1
                };
                let sample_count = (steps / step_stride).min(MAX_STAMP_STEPS_PER_ITEM);
                for s in 0..=sample_count {
                    let pt = [
                        t.start[0] + (t.end[0] - t.start[0]) * s / sample_count.max(1),
                        t.start[1] + (t.end[1] - t.start[1]) * s / sample_count.max(1),
                    ];
                    let (cx, cy) = cell_coord(pt, bounds_min, grid_nm);
                    cells.insert((layer, cx, cy));
                }
            }
            for v in engine.copper().net_generated_vias(net) {
                engine.charge_work(1)?;
                let s_idx = engine.layer_index(&v.start_layer).unwrap_or(0);
                let e_idx = engine.layer_index(&v.end_layer).unwrap_or(s_idx);
                let (cx, cy) = cell_coord(v.at, bounds_min, grid_nm);
                for l_idx in s_idx.min(e_idx)..=s_idx.max(e_idx) {
                    cells.insert((l_idx as u8, cx, cy));
                }
            }
        }
        #[cfg(feature = "congestion-experiment")]
        self.experiment.stamping(Some(unit.id));
        let result = self.stamp_cells_logged(&cells, RIP_FOOTPRINT_INC, engine, ckpt);
        #[cfg(feature = "congestion-experiment")]
        self.experiment.stamping(None);
        result
    }
}

/// Abstraction over single-ended nets and differential pairs for unified negotiation.
///
/// Note: `units` omits a separate `&WorkBudget` parameter because `WorkBudget` is
/// crate-private (`mod budget;`); implementations inside the crate charge `engine.work`
#[allow(clippy::type_complexity)]
pub(crate) struct TrialBudget<'a> {
    pub(crate) current_limit: u64,
    pub(crate) batch_limit: u64,
    pub(crate) aborted: bool,
    pub(crate) retain_completed_branches: bool,
    pub(crate) joined_branch: bool,
    on_trial_limit: Option<&'a mut dyn FnMut(&Engine, &BlockedFrontier) -> Result<bool, Failure>>,
    crossing: Option<CrossingCheck<'a>>,
}

/// First inspect after one share of the batch per active net. Later samples
/// require more generated-copper evidence and geometrically increasing effort.
struct CrossingCheck<'a> {
    origin: u64,
    next_size: usize,
    next_effort: u64,
    observe: &'a mut dyn FnMut(&Engine, &BlockedFrontier, u64, usize) -> Result<bool, Failure>,
}

impl CrossingCheck<'_> {
    fn ready(
        &mut self,
        engine: &Engine,
        frontier: &BlockedFrontier,
        expanded: u64,
        occupied: impl FnOnce() -> usize,
    ) -> Result<bool, Failure> {
        let count = frontier.probes.len();
        if count < self.next_size || expanded.saturating_sub(self.origin) < self.next_effort {
            return Ok(false);
        }
        self.next_size = count.saturating_add(1);
        self.next_effort = self.next_effort.saturating_mul(2);
        let inner = crate::components::span_mask(1, engine.layer_count() - 2);
        engine.charge_work(count as u64)?;
        let mut edge_layers = 0;
        let mut through_site = false;
        for probe in &frontier.probes {
            match *probe {
                BlockedProbe::Edge { layer, .. } => edge_layers |= 1u32 << layer,
                BlockedProbe::ViaSite {
                    start_layer,
                    end_layer,
                    ..
                } => {
                    through_site |= start_layer.min(end_layer) == 0
                        && usize::from(start_layer.max(end_layer)) + 1 == engine.layer_count();
                }
            }
        }
        if through_site && edge_layers & inner == inner {
            let available = engine
                .work
                .limits()
                .max_search_entries
                .saturating_sub(occupied());
            return (self.observe)(engine, frontier, expanded - self.origin, available);
        }
        Ok(false)
    }
}

impl<'a> TrialBudget<'a> {
    pub(crate) fn fixed(limit: u64) -> Self {
        Self {
            current_limit: limit,
            batch_limit: limit,
            aborted: false,
            retain_completed_branches: false,
            joined_branch: false,
            crossing: None,
            on_trial_limit: None,
        }
    }

    pub(crate) fn with_trial(
        trial_limit: u64,
        batch_limit: u64,
        on_trial_limit: &'a mut dyn FnMut(&Engine, &BlockedFrontier) -> Result<bool, Failure>,
    ) -> Self {
        Self {
            current_limit: trial_limit.min(batch_limit),
            batch_limit,
            aborted: false,
            retain_completed_branches: false,
            joined_branch: false,
            crossing: None,
            on_trial_limit: Some(on_trial_limit),
        }
    }

    // Only the main search can establish that it has no complete incumbent.
    // Supplemental probes use the ordinary expansion budget exclusively.
    pub(crate) fn check_interlayer_exchange(
        &mut self,
        engine: &Engine,
        expanded: u64,
        frontier: Option<&BlockedFrontier>,
        incumbent: Option<u64>,
        occupied: impl FnOnce() -> usize,
    ) -> Result<(), Failure> {
        if incumbent.is_none() && expanded < self.current_limit {
            // The ordinary blocker trial cannot fire before recovery in
            // this case. When fixed obstacles overflow the frontier and
            // generated copper dominates it, switch search while there is
            // still room to sample alternative connections. Once this net
            // has joined components, keep its growing tree on the ordinary
            // search until the shared work or expansion limit.
            if self.retain_completed_branches
                && !self.joined_branch
                && self.on_trial_limit.is_some()
                && engine.layer_count() == 2
                && engine
                    .recovery_budget
                    .is_some_and(|(limit, _)| expanded < limit && limit <= self.current_limit)
                && frontier.is_some_and(|f| {
                    f.is_truncated()
                        && f.static_probes.len() == MAX_STATIC_FRONTIER_PROBES
                        && f.probes.len() < MAX_FRONTIER_PROBES
                        && f.probes.len() > f.static_probes.len()
                })
            {
                // Use the initial pass's internal recovery signal. The
                // second pass inherits the same work and expansion counters.
                engine.recovery_due.set(true);
                return Err(Failure::new(
                    Status::WorkExhausted,
                    "initial search yielded to recovery on a saturated mixed frontier",
                ));
            }
            if let (Some(check), Some(f)) = (&mut self.crossing, frontier) {
                if check.ready(engine, f, expanded, occupied)? {
                    self.aborted = true;
                    return Err(Failure::new(
                        Status::BudgetExhausted,
                        "interlayer conflict selected for a bounded trial",
                    ));
                }
            }
        }
        Ok(())
    }

    #[inline(always)]
    pub(crate) fn check_before_expand(
        &mut self,
        engine: &Engine,
        expanded: u64,
        frontier: Option<&BlockedFrontier>,
    ) -> Result<(), Failure> {
        if let Some((state_limit, work_limit)) = engine.recovery_budget {
            if expanded >= state_limit || engine.work.used() >= work_limit {
                engine.recovery_due.set(true);
                return Err(Failure::new(
                    Status::WorkExhausted,
                    "initial net search share exhausted",
                ));
            }
        }
        if expanded < self.current_limit {
            return Ok(());
        }
        if let Some(cb) = self.on_trial_limit.take() {
            let empty = BlockedFrontier::new();
            let f = frontier.unwrap_or(&empty);
            if cb(engine, f)? {
                self.aborted = true;
                return Err(Failure::new(
                    Status::BudgetExhausted,
                    "trial expansion cap reached with rippable blockers",
                ));
            }
            self.current_limit = self.batch_limit;
            if expanded < self.current_limit {
                return Ok(());
            }
        }
        Err(Failure::new(
            Status::BudgetExhausted,
            "total expansion budget exhausted",
        ))
    }
}

/// directly.
pub trait RouteUnitAdapter {
    /// A bounded unit can retain its search limit while negotiation tries its blockers.
    #[doc(hidden)]
    fn search_limit_failure(&self, _unit: RouteUnitId) -> Option<Failure> {
        None
    }

    fn units(&self, engine: &Engine) -> Result<Vec<UnitSpec>, Failure>;
    fn unit_for_net(&self, net: u32) -> Option<RouteUnitId>;
    /// The built-in single-ended adapter can resume a net from validated branches.
    #[doc(hidden)]
    fn accepts_planar_branches(&self) -> bool {
        self.as_single_ended().is_some()
    }

    #[doc(hidden)]
    fn as_single_ended(&self) -> Option<&SingleEndedAdapter> {
        None
    }

    fn route_unit(
        &mut self,
        engine: &mut Engine,
        unit: RouteUnitId,
        history: &CongestionHistory,
        max_expansions: u64,
        expanded: &mut u64,
    ) -> Result<(), UnitRouteError>;
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    fn route_unit_with_trial(
        &mut self,
        engine: &mut Engine,
        unit: RouteUnitId,
        history: &CongestionHistory,
        trial_limit: u64,
        batch_limit: u64,
        expanded: &mut u64,
        on_trial_limit: &mut dyn FnMut(&Engine, &BlockedFrontier) -> Result<bool, Failure>,
    ) -> Result<(), UnitRouteError> {
        let cap_limit = trial_limit.min(batch_limit);
        if cap_limit >= batch_limit {
            return self.route_unit(engine, unit, history, batch_limit, expanded);
        }
        match self.route_unit(engine, unit, history, cap_limit, expanded) {
            Ok(()) => Ok(()),
            Err(UnitRouteError::Blocked(frontier)) => {
                if *expanded < cap_limit {
                    return Err(UnitRouteError::Blocked(frontier));
                }
                match on_trial_limit(engine, &frontier) {
                    Ok(true) => Err(UnitRouteError::Blocked(frontier)),
                    Ok(false) => {
                        if let Err(e) = self.rip_unit(engine, unit) {
                            return Err(UnitRouteError::Fatal(e));
                        }
                        self.route_unit(engine, unit, history, batch_limit, expanded)
                    }
                    Err(e) => Err(UnitRouteError::Fatal(e)),
                }
            }
            Err(UnitRouteError::Fatal(e)) => {
                if e.status == Status::BudgetExhausted && *expanded < batch_limit {
                    let empty = BlockedFrontier::new();
                    match on_trial_limit(engine, &empty) {
                        Ok(true) => Err(UnitRouteError::Blocked(empty)),
                        Ok(false) => {
                            if let Err(re) = self.rip_unit(engine, unit) {
                                return Err(UnitRouteError::Fatal(re));
                            }
                            self.route_unit(engine, unit, history, batch_limit, expanded)
                        }
                        Err(err) => Err(UnitRouteError::Fatal(err)),
                    }
                } else {
                    Err(UnitRouteError::Fatal(e))
                }
            }
        }
    }
    fn rip_unit(&mut self, engine: &mut Engine, unit: RouteUnitId) -> Result<(), Failure>;
    fn is_unit_complete(&self, engine: &Engine, unit: RouteUnitId) -> Result<bool, Failure>;
}

#[derive(Clone, Debug, Default)]
pub struct SingleEndedAdapter {
    pub pinned_nets: BTreeSet<u32>,
    pub active_nets: Option<BTreeSet<u32>>,
}

impl SingleEndedAdapter {
    pub fn new(pinned_nets: BTreeSet<u32>, active_nets: Option<BTreeSet<u32>>) -> Self {
        Self {
            pinned_nets,
            active_nets,
        }
    }

    pub fn all() -> Self {
        Self::default()
    }
}

/// An existing trace that leaves this pad, or a via connected to it, already
/// offers a start outside its planar pad-center exits. Copper elsewhere on
/// the same net cannot provide that escape.
fn existing_pad_escape(engine: &Engine, pad: &crate::model::Pad) -> Result<bool, Failure> {
    let store = engine.copper();
    if store.input().is_empty() && store.input_vias().is_empty() {
        return Ok(false);
    }
    let layer_name = pad.layers.first().unwrap_or(&engine.input().layer);
    let Some(layer) = engine.layer_index(layer_name) else {
        return Ok(false);
    };
    let shapes = pad.shape.parts();
    engine.work.charge(shapes.len() as u64)?;
    let geometry_work = shapes
        .iter()
        .map(|s| match s {
            crate::model::Shape::ConvexPolygon { vertices, .. } => 1 + vertices.len() as u64,
            _ => 1,
        })
        .sum::<u64>();
    engine.work.charge(geometry_work)?;
    let area = SweptAabb::from_copper(CopperAabb::from_bounds(pad.copper_bounds()));
    let track = store.visit_layer_candidates_with_net_filtered(
        layer,
        area,
        None,
        &engine.work,
        |net, t| {
            if net == pad.net {
                engine.work.charge(3 * geometry_work)?;
                let probe = crate::model::Track {
                    id: String::new(),
                    net,
                    start: t.start,
                    end: t.end,
                    width_nm: t.width_nm,
                    layer: layer_name.clone(),
                    locked: false,
                };
                if geometry::track_connects_pad(&probe, pad)
                    && (!geometry::point_in_pad(t.start, pad)
                        || !geometry::point_in_pad(t.end, pad))
                {
                    return Ok(ControlFlow::Break(()));
                }
            }
            Ok(ControlFlow::Continue(()))
        },
    )?;
    if track.is_break() {
        return Ok(true);
    }
    let via = store.visit_via_candidates_filtered(area, None, &engine.work, |v, mask| {
        if v.net == pad.net && mask & (1_u32 << layer) != 0 {
            engine.work.charge(geometry_work)?;
            if geometry::via_connects_pad(v, pad) {
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(via.is_break())
}

/// A single conservative envelope per net and layer includes all possible pour
/// and graphic copper there. Pads inside can keep their ordinary schedule even
/// when the native refill will change the precise extent of a zone.
fn terminal_artwork_bounds<'a>(
    engine: &'a Engine,
    eligible: &BTreeMap<u32, (usize, u8)>,
) -> Result<BTreeMap<(u32, &'a str), CopperAabb>, Failure> {
    let input = engine.input();
    let mut bounds = BTreeMap::<(u32, &'a str), CopperAabb>::new();
    let mut include = |net, name: &'a str, area: CopperAabb| -> Result<(), Failure> {
        engine.work.charge(1)?;
        let size = bounds.len();
        match bounds.entry((net, name)) {
            std::collections::btree_map::Entry::Occupied(mut v) => {
                *v.get_mut() = v.get().union(area);
            }
            std::collections::btree_map::Entry::Vacant(v) => {
                engine.work.search_storage(eligible.len() + size + 1)?;
                v.insert(area);
            }
        }
        Ok(())
    };
    engine
        .work
        .charge((input.zones.len() + input.graphics.len()) as u64)?;
    for zone in &input.zones {
        if eligible.contains_key(&zone.net) {
            engine.work.charge(zone.outer.len() as u64)?;
            let mut area = crate::ring_aabb(&zone.outer);
            for ring in &zone.extra_polygons {
                engine.work.charge(1 + ring.outer.len() as u64)?;
                area = area.union(crate::ring_aabb(&ring.outer));
            }
            for layer in &zone.layers {
                include(zone.net, layer, area)?;
            }
        }
    }
    for g in &input.graphics {
        if eligible.contains_key(&g.net) {
            if let crate::model::GraphicShape::Polygon { outer, holes, .. } = &g.shape {
                engine.work.charge((outer.len() + holes.len()) as u64)?;
                for hole in holes {
                    engine.work.charge(hole.len() as u64)?;
                }
            }
            include(g.net, &g.layer, CopperAabb::from_bounds(g.copper_bounds()))?;
        }
    }
    Ok(bounds)
}

/// A new surface net with very few usable pad exits can lose those exits
/// when a more flexible net routes first. Existing net order breaks ties.
pub(crate) fn prioritize_pad_escapes(engine: &Engine, nets: &mut [u32]) -> Result<(), Failure> {
    if nets.len() < 2 || engine.layer_count() < 2 {
        return Ok(());
    }
    let input = engine.input();
    let mut eligible = BTreeMap::<u32, (usize, u8)>::new();
    engine.work.search_storage(nets.len())?;
    engine.work.charge(nets.len() as u64)?;
    for net in nets.iter().copied() {
        eligible.insert(net, (0, 3));
    }
    engine.work.charge(input.pads.len() as u64)?;
    for p in &input.pads {
        if let Some((count, _)) = eligible.get_mut(&p.net) {
            *count += 1
        }
    }
    eligible.retain(|net, (count, _)| *count >= 2 && !engine.copper.has_generated_for_net(*net));
    if eligible.is_empty() {
        return Ok(());
    }
    let artwork = terminal_artwork_bounds(engine, &eligible)?;
    engine.work.charge(input.pads.len() as u64)?;
    if engine.parallel_subkernels() {
        let mut candidate_pads = Vec::new();
        for p in &input.pads {
            if eligible.contains_key(&p.net) {
                let mut art_work = 0u64;
                let mut overlaps = false;
                let layer = p.layers.first().unwrap_or(&input.layer).as_str();
                if let Some(area) = artwork.get(&(p.net, layer)) {
                    art_work += p.shape.parts().len() as u64;
                    for part in p.shape.parts() {
                        if let crate::model::Shape::ConvexPolygon { vertices, .. } = part {
                            art_work += vertices.len() as u64;
                        }
                    }
                    overlaps = area.overlaps(CopperAabb::from_bounds(p.copper_bounds()));
                }
                candidate_pads.push((p, art_work, overlaps));
            }
        }
        if candidate_pads.len() >= 8 {
            let max_work = engine.work.remaining();
            let seed = engine.read_seed(max_work);
            enum PadEval {
                Skipped,
                Evaluated {
                    rank_res: Result<(u8, u64), Failure>,
                    existing_res: Option<Result<(bool, u64), Failure>>,
                },
            }
            let evals: Vec<PadEval> = candidate_pads
                .par_iter()
                .map_init(
                    || seed.build_engine(),
                    |worker, &(p, _, overlaps)| {
                        if overlaps {
                            return PadEval::Skipped;
                        }
                        worker.reset_read_work(max_work);
                        let _scope = worker.work.scope();
                        match crate::search::pad_escape_rank(worker, p) {
                            Ok(rank) => {
                                let rank_work = worker.work_used();
                                let existing_res = if rank < 3 {
                                    Some(
                                        existing_pad_escape(worker, p)
                                            .map(|ex| (ex, worker.work_used())),
                                    )
                                } else {
                                    None
                                };
                                PadEval::Evaluated {
                                    rank_res: Ok((rank, rank_work)),
                                    existing_res,
                                }
                            }
                            Err(e) => PadEval::Evaluated {
                                rank_res: Err(e),
                                existing_res: None,
                            },
                        }
                    },
                )
                .collect();
            for ((p, art_work, overlaps), eval) in candidate_pads.into_iter().zip(evals) {
                let Some((_, rank)) = eligible.get_mut(&p.net) else {
                    continue;
                };
                if *rank <= 1 {
                    continue;
                }
                engine.work.charge(art_work)?;
                if overlaps {
                    continue;
                }
                let PadEval::Evaluated {
                    rank_res,
                    existing_res,
                } = eval
                else {
                    continue;
                };
                let (pad_rank, rank_work) = match rank_res {
                    Ok(v) => v,
                    Err(mut e) => {
                        e.work_used = engine
                            .work
                            .used()
                            .saturating_add(e.work_used)
                            .min(engine.work.limits().max_work);
                        return Err(e);
                    }
                };
                if pad_rank < *rank {
                    let (has_existing, full_work) = match existing_res {
                        Some(Ok(v)) => v,
                        Some(Err(mut e)) => {
                            e.work_used = engine
                                .work
                                .used()
                                .saturating_add(e.work_used)
                                .min(engine.work.limits().max_work);
                            return Err(e);
                        }
                        None => (false, rank_work),
                    };
                    engine.work.charge(full_work)?;
                    if !has_existing {
                        *rank = pad_rank;
                    }
                } else {
                    engine.work.charge(rank_work)?;
                }
            }
            nets.sort_by_key(|net| eligible.get(net).map_or(3, |(_, rank)| *rank));
            return Ok(());
        }
    }
    for p in &input.pads {
        if let Some((_, rank)) = eligible.get_mut(&p.net) {
            if *rank > 1 {
                let layer = p.layers.first().unwrap_or(&input.layer).as_str();
                if let Some(area) = artwork.get(&(p.net, layer)) {
                    engine.work.charge(p.shape.parts().len() as u64)?;
                    for part in p.shape.parts() {
                        if let crate::model::Shape::ConvexPolygon { vertices, .. } = part {
                            engine.work.charge(vertices.len() as u64)?;
                        }
                    }
                    if area.overlaps(CopperAabb::from_bounds(p.copper_bounds())) {
                        continue;
                    }
                }
                let pad_rank = crate::search::pad_escape_rank(engine, p)?;
                if pad_rank < *rank && !existing_pad_escape(engine, p)? {
                    *rank = pad_rank;
                }
            }
        }
    }
    nets.sort_by_key(|net| eligible.get(net).map_or(3, |(_, rank)| *rank));
    Ok(())
}

impl RouteUnitAdapter for SingleEndedAdapter {
    fn as_single_ended(&self) -> Option<&SingleEndedAdapter> {
        Some(self)
    }

    fn units(&self, engine: &Engine) -> Result<Vec<UnitSpec>, Failure> {
        engine.charge_work(engine.input().nets.len() as u64)?;
        let mut net_bounds: BTreeMap<u32, ([i64; 2], [i64; 2], usize)> = BTreeMap::new();
        let mut nets: Vec<u32> = engine
            .input()
            .nets
            .iter()
            .filter(|n| {
                n.id != 0
                    && !self.pinned_nets.contains(&n.id)
                    && self.active_nets.as_ref().is_none_or(|s| s.contains(&n.id))
            })
            .map(|n| {
                net_bounds.insert(n.id, ([i64::MAX, i64::MAX], [i64::MIN, i64::MIN], 0));
                n.id
            })
            .collect();
        engine.charge_work(engine.input().pads.len() as u64)?;
        for pad in &engine.input().pads {
            if let Some((lo, hi, count)) = net_bounds.get_mut(&pad.net) {
                lo[0] = lo[0].min(pad.at[0]);
                lo[1] = lo[1].min(pad.at[1]);
                hi[0] = hi[0].max(pad.at[0]);
                hi[1] = hi[1].max(pad.at[1]);
                *count += 1;
            }
        }
        engine.charge_work(nets.len() as u64)?;
        let order_mode = engine.strategy().net_order;
        match order_mode {
            NetOrderMode::Baseline | NetOrderMode::ReverseIntraTier => {
                nets.sort_unstable_by_key(|&net| {
                    let (lo, hi, pad_count) = net_bounds[&net];
                    let hpwl = if pad_count == 0 {
                        0i128
                    } else {
                        (i128::from(hi[0]) - i128::from(lo[0]))
                            + (i128::from(hi[1]) - i128::from(lo[1]))
                    };
                    (hpwl, pad_count, net)
                });
                prioritize_pad_escapes(engine, &mut nets)?;
                if order_mode == NetOrderMode::ReverseIntraTier {
                    nets.reverse();
                }
            }
            NetOrderMode::EscapeConstrained => {
                nets.sort_unstable_by_key(|&net| {
                    let (lo, hi, pad_count) = net_bounds[&net];
                    let hpwl = if pad_count == 0 {
                        0i128
                    } else {
                        (i128::from(hi[0]) - i128::from(lo[0]))
                            + (i128::from(hi[1]) - i128::from(lo[1]))
                    };
                    (pad_count, hpwl, net)
                });
                prioritize_pad_escapes(engine, &mut nets)?;
            }
            NetOrderMode::FewestPinsWidth => {
                let default_layer = &engine.layer_names[0];
                let default_w = engine.input.rules.width_nm;
                nets.sort_unstable_by_key(|&net| {
                    let (lo, hi, pad_count) = net_bounds[&net];
                    let hpwl = if pad_count == 0 {
                        0i128
                    } else {
                        (i128::from(hi[0]) - i128::from(lo[0]))
                            + (i128::from(hi[1]) - i128::from(lo[1]))
                    };
                    let width = engine
                        .effective_rules
                        .track_width_for(net, default_layer)
                        .unwrap_or(default_w);
                    (pad_count, Reverse(width), hpwl, net)
                });
            }
        }
        Ok(nets
            .into_iter()
            .map(|net| UnitSpec {
                id: RouteUnitId::SingleNet(net),
                nets: vec![net],
                priority_tier: 1,
                rippable_by_single: true,
            })
            .collect())
    }

    fn unit_for_net(&self, net: u32) -> Option<RouteUnitId> {
        if net == 0 || self.pinned_nets.contains(&net) {
            return None;
        }
        if let Some(active) = &self.active_nets {
            if !active.contains(&net) {
                return None;
            }
        }
        Some(RouteUnitId::SingleNet(net))
    }

    fn route_unit(
        &mut self,
        engine: &mut Engine,
        unit: RouteUnitId,
        history: &CongestionHistory,
        max_expansions: u64,
        expanded: &mut u64,
    ) -> Result<(), UnitRouteError> {
        match unit {
            RouteUnitId::SingleNet(net) => {
                engine.route_net_negotiated(net, max_expansions, expanded, history)
            }
            RouteUnitId::DiffPair(_) => Err(UnitRouteError::Fatal(Failure::new(
                Status::Invalid,
                "SingleEndedAdapter cannot route differential pair units",
            ))),
        }
    }

    fn route_unit_with_trial(
        &mut self,
        engine: &mut Engine,
        unit: RouteUnitId,
        history: &CongestionHistory,
        trial_limit: u64,
        batch_limit: u64,
        expanded: &mut u64,
        on_trial_limit: &mut dyn FnMut(&Engine, &BlockedFrontier) -> Result<bool, Failure>,
    ) -> Result<(), UnitRouteError> {
        match unit {
            RouteUnitId::SingleNet(net) => {
                let mut budget = TrialBudget::with_trial(trial_limit, batch_limit, on_trial_limit);
                engine.route_net_negotiated_with_budget(net, &mut budget, expanded, history)
            }
            RouteUnitId::DiffPair(_) => Err(UnitRouteError::Fatal(Failure::new(
                Status::Invalid,
                "SingleEndedAdapter cannot route differential pair units",
            ))),
        }
    }

    fn rip_unit(&mut self, engine: &mut Engine, unit: RouteUnitId) -> Result<(), Failure> {
        match unit {
            RouteUnitId::SingleNet(net) => engine.remove_generated_net(net),
            RouteUnitId::DiffPair(_) => Err(Failure::new(
                Status::Invalid,
                "SingleEndedAdapter cannot rip differential pair units",
            )),
        }
    }

    fn is_unit_complete(&self, engine: &Engine, unit: RouteUnitId) -> Result<bool, Failure> {
        match unit {
            RouteUnitId::SingleNet(net) => Ok(engine.components(net)?.len() <= 1),
            RouteUnitId::DiffPair(_) => Err(Failure::new(
                Status::Invalid,
                "SingleEndedAdapter cannot check differential pair units",
            )),
        }
    }
}

#[derive(Clone, Debug)]
struct BlockerScore {
    unit: RouteUnitId,
    blocked_probes: u64,
    edge_layers: u32,
    blocks_via: bool,
    gen_copper_count: usize,
    contested_cells: BTreeSet<(u8, i64, i64)>,
}

fn unit_is_rippable_by(victim: &UnitSpec, blocked: &UnitSpec) -> bool {
    if victim.id == blocked.id {
        return false;
    }
    if !victim.rippable_by_single
        && (blocked.priority_tier > victim.priority_tier
            || matches!(blocked.id, RouteUnitId::SingleNet(_)))
    {
        return false;
    }
    true
}

fn union_swept(slot: &mut Option<SweptAabb>, box_s: SweptAabb) {
    *slot = Some(match *slot {
        None => box_s,
        Some(prev) => SweptAabb {
            min: [prev.min[0].min(box_s.min[0]), prev.min[1].min(box_s.min[1])],
            max: [prev.max[0].max(box_s.max[0]), prev.max[1].max(box_s.max[1])],
        },
    });
}

fn analyze_blockers(
    engine: &Engine,
    blocked_unit: &UnitSpec,
    frontier: &BlockedFrontier,
    adapter: &dyn RouteUnitAdapter,
    spec_by_id: &BTreeMap<RouteUnitId, UnitSpec>,
    rip_counts: &BTreeMap<RouteUnitId, u32>,
) -> Result<Vec<BlockerScore>, Failure> {
    analyze_blockers_with_lookup(
        engine,
        blocked_unit,
        frontier,
        &|n| adapter.unit_for_net(n),
        spec_by_id,
        rip_counts,
    )
}

fn analyze_blockers_with_lookup(
    engine: &Engine,
    blocked_unit: &UnitSpec,
    frontier: &BlockedFrontier,
    unit_for_net: &dyn Fn(u32) -> Option<RouteUnitId>,
    spec_by_id: &BTreeMap<RouteUnitId, UnitSpec>,
    rip_counts: &BTreeMap<RouteUnitId, u32>,
) -> Result<Vec<BlockerScore>, Failure> {
    if frontier.probes().is_empty() {
        return Ok(Vec::new());
    }
    #[cfg(feature = "route-trace")]
    let _analysis = engine.work.observe(crate::trace::Cost::BlockerAnalysis);
    let primary_net = blocked_unit.nets.first().copied().unwrap_or(0);
    let net_filter = (blocked_unit.nets.len() == 1).then_some(primary_net);
    let bounds_min = engine.input().bounds.min;
    let grid_nm = engine.input().rules.grid_nm;
    let l_count = engine.layer_count();
    let stackup = engine.all_layers_slice();
    let rules = engine.effective_rules();
    let max_via_query_clr = rules
        .max_pair_clearance_nm
        .max(rules.max_hole_clearance_nm)
        .max(rules.max_hole_to_hole_nm);

    let mut layer_unions: Vec<Option<SweptAabb>> = vec![None; l_count];
    let mut via_union: Option<SweptAabb> = None;
    for &probe in frontier.probes() {
        match probe {
            BlockedProbe::Edge { layer, a, b } => {
                let l_idx = layer as usize;
                if l_idx >= l_count {
                    continue;
                }
                let width_nm = rules
                    .track_width_for(primary_net, &stackup[l_idx])
                    .unwrap_or(engine.input().rules.width_nm);
                union_swept(
                    &mut layer_unions[l_idx],
                    SweptAabb::swept(a, b, width_nm, rules.max_pair_clearance_nm),
                );
                union_swept(
                    &mut via_union,
                    SweptAabb::swept(a, b, width_nm, max_via_query_clr),
                );
            }
            BlockedProbe::ViaSite {
                start_layer,
                end_layer,
                at,
            } => {
                if l_count < 2 {
                    continue;
                }
                let s_lo = (start_layer.min(end_layer) as usize).min(l_count - 1);
                let s_hi = (start_layer.max(end_layer) as usize).min(l_count - 1);
                let (diam, _) = rules
                    .via_dims_for(primary_net, false, &stackup[s_lo..=s_hi])
                    .unwrap_or((
                        rules.max_via_diameter_nm.max(engine.input().rules.width_nm),
                        0,
                    ));
                let swept = SweptAabb::swept(at, at, diam, max_via_query_clr);
                for slot in &mut layer_unions[s_lo..=s_hi] {
                    union_swept(slot, swept);
                }
                union_swept(&mut via_union, swept);
            }
        }
    }

    let can_rip_net = |other_net: u32| -> bool {
        if blocked_unit.nets.contains(&other_net) {
            return false;
        }
        let Some(victim_id) = unit_for_net(other_net) else {
            return false;
        };
        let Some(victim_spec) = spec_by_id.get(&victim_id) else {
            return false;
        };
        unit_is_rippable_by(victim_spec, blocked_unit)
    };

    #[cfg(feature = "route-trace")]
    let enumeration = engine.work.observe(crate::trace::Cost::BlockerEnumeration);
    let mut layer_tracks: Vec<Vec<(CopperAabb, u32, TrackGeom)>> = vec![Vec::new(); l_count];
    for (l_idx, union_opt) in layer_unions.into_iter().enumerate() {
        let Some(u_swept) = union_opt else {
            continue;
        };
        let _ = engine.copper().visit_generated_layer_candidates(
            l_idx,
            u_swept,
            net_filter,
            engine.work(),
            |other_net, t| {
                if !can_rip_net(other_net) {
                    return Ok(ControlFlow::Continue(()));
                }
                if let Some(t_box) = SweptAabb::swept(t.start, t.end, t.width_nm, 0).clamp_i64() {
                    layer_tracks[l_idx].push((t_box, other_net, t));
                }
                Ok(ControlFlow::Continue(()))
            },
        )?;
    }
    let mut gen_vias: Vec<(CopperAabb, Via, u32)> = Vec::new();
    if let Some(u_via) = via_union {
        let _ = engine.copper().visit_generated_via_candidates(
            u_via,
            net_filter,
            engine.work(),
            |via, v_mask| {
                if !can_rip_net(via.net) {
                    return Ok(ControlFlow::Continue(()));
                }
                let r_diam = via.diameter_nm.max(via.drill_nm);
                if let Some(v_box) = SweptAabb::swept(via.at, via.at, r_diam, 0).clamp_i64() {
                    gen_vias.push((v_box, via.clone(), v_mask));
                }
                Ok(ControlFlow::Continue(()))
            },
        )?;
    }

    #[cfg(feature = "route-trace")]
    drop(enumeration);
    let mask_sharing_active = !engine.input().mask_apertures.is_empty()
        && engine.input().rules.solder_mask_to_copper_clearance_nm <= 0;

    if layer_tracks.iter().all(|v| v.is_empty()) && gen_vias.is_empty() && !mask_sharing_active {
        return Ok(Vec::new());
    }

    // Filtering is downstream of the metered oracle. Preserve all exact
    // checks (including via masks and mask groups) and candidate order.
    #[cfg(feature = "blocker-experiment")]
    let grid = local_query::Grid::build(grid_nm, &layer_tracks, &gen_vias);
    let mut scores: BTreeMap<RouteUnitId, BlockerScore> = BTreeMap::new();
    let mut mask_group_nets_cache: BTreeMap<(usize, usize), Vec<u32>> = BTreeMap::new();
    let mut hit_groups_buf: Vec<usize> = Vec::new();
    let mut group_nets_buf: Vec<u32> = Vec::new();
    for &probe in frontier.probes() {
        engine.charge_work(1)?;
        let mut probe_victims: BTreeSet<RouteUnitId> = BTreeSet::new();
        let mut record_hit = |other_net: u32, cell: (u8, i64, i64)| {
            let Some(victim_id) = unit_for_net(other_net) else {
                return;
            };
            let Some(victim_spec) = spec_by_id.get(&victim_id) else {
                return;
            };
            let entry = scores.entry(victim_id).or_insert_with(|| {
                let gen_count: usize = victim_spec
                    .nets
                    .iter()
                    .map(|&n| {
                        engine.copper().net_generated_tracks(n).len()
                            + engine.copper().net_generated_vias(n).len()
                    })
                    .sum();
                BlockerScore {
                    unit: victim_id,
                    blocked_probes: 0,
                    edge_layers: 0,
                    blocks_via: false,
                    gen_copper_count: gen_count,
                    contested_cells: BTreeSet::new(),
                }
            });
            if probe_victims.insert(victim_id) {
                entry.blocked_probes = entry.blocked_probes.saturating_add(1);
                match probe {
                    BlockedProbe::Edge { layer, .. } => entry.edge_layers |= 1u32 << layer,
                    BlockedProbe::ViaSite {
                        start_layer,
                        end_layer,
                        ..
                    } => {
                        entry.blocks_via |= start_layer.min(end_layer) == 0
                            && usize::from(start_layer.max(end_layer)) + 1 == l_count;
                    }
                }
            }
            entry.contested_cells.insert(cell);
        };
        let mut mask_hit_nets_buf: Vec<u32> = Vec::new();
        let mut collect_mask_hits = |l_idx: usize,
                                     a: Point,
                                     b: Point,
                                     width_nm: i64,
                                     out_nets: &mut Vec<u32>|
         -> Result<(), Failure> {
            out_nets.clear();
            if !mask_sharing_active {
                return Ok(());
            }
            engine.mask_apertures_hit(l_idx, a, b, width_nm, &mut hit_groups_buf)?;
            for &g_id in &hit_groups_buf {
                let key = (l_idx, g_id);
                if !mask_group_nets_cache.contains_key(&key) {
                    engine.generated_nets_touching_mask_group(
                        net_filter,
                        l_idx,
                        g_id,
                        &mut group_nets_buf,
                    )?;
                    let rippable: Vec<u32> = group_nets_buf
                        .iter()
                        .copied()
                        .filter(|&n| can_rip_net(n))
                        .collect();
                    mask_group_nets_cache.insert(key, rippable);
                }
                if let Some(other_nets) = mask_group_nets_cache.get(&key) {
                    out_nets.extend_from_slice(other_nets);
                }
            }
            Ok(())
        };
        match probe {
            BlockedProbe::Edge { layer, a, b } => {
                let l_idx = layer as usize;
                if l_idx >= l_count {
                    continue;
                }
                let layer_name = &stackup[l_idx];
                let width_nm = rules
                    .track_width_for(primary_net, layer_name)
                    .unwrap_or(engine.input().rules.width_nm);
                let (cx, cy) = cell_coord(b, bounds_min, grid_nm);
                if let Some(p_track_box) =
                    SweptAabb::swept(a, b, width_nm, rules.max_pair_clearance_nm).clamp_i64()
                {
                    let tracks = &layer_tracks[l_idx];
                    #[cfg(feature = "blocker-experiment")]
                    let tracks = local_query::candidates(grid.as_ref(), l_idx, p_track_box, tracks);
                    for &(t_box, other_net, t) in tracks {
                        if !t_box.overlaps(p_track_box) {
                            continue;
                        }
                        engine.charge_work(1)?;
                        let clr = rules.pair_clearance(
                            primary_net,
                            DruItemKind::Track,
                            other_net,
                            DruItemKind::Track,
                            layer_name,
                            None,
                        );
                        if geometry::segments_near(
                            a,
                            b,
                            t.start,
                            t.end,
                            i128::from(width_nm) + i128::from(t.width_nm) + 2 * i128::from(clr),
                            false,
                        ) {
                            record_hit(other_net, (layer, cx, cy));
                        }
                    }
                }
                if let Some(p_via_box) =
                    SweptAabb::swept(a, b, width_nm, max_via_query_clr).clamp_i64()
                {
                    let layer_bit = 1u32 << l_idx;
                    let layer_slice = std::slice::from_ref(layer_name);
                    let vias = &gen_vias;
                    #[cfg(feature = "blocker-experiment")]
                    let vias =
                        local_query::candidates(grid.as_ref(), local_query::VIAS, p_via_box, vias);
                    for (v_box, via, v_mask) in vias {
                        if (*v_mask & layer_bit) == 0 || !v_box.overlaps(p_via_box) {
                            continue;
                        }
                        engine.charge_work(1)?;
                        let s_idx = engine.layer_index(&via.start_layer).unwrap_or(0);
                        let e_idx = engine.layer_index(&via.end_layer).unwrap_or(s_idx);
                        let via_layers = &stackup[s_idx.min(e_idx)..=s_idx.max(e_idx)];
                        let copper_clr = rules.pair_clearance_on_layer(
                            (primary_net, DruItemKind::Track, layer_slice),
                            (via.net, DruItemKind::Via, via_layers),
                            layer_name,
                            None,
                        );
                        let hole_clr = rules.pair_hole_clearance(
                            primary_net,
                            DruItemKind::Track,
                            layer_slice,
                            via.net,
                            DruItemKind::Via,
                            via_layers,
                        );
                        let hit = geometry::point_near_segment(
                            via.at,
                            a,
                            b,
                            i128::from(width_nm)
                                + i128::from(via.diameter_nm)
                                + 2 * i128::from(copper_clr),
                            false,
                        ) || geometry::point_near_segment(
                            via.at,
                            a,
                            b,
                            i128::from(width_nm)
                                + i128::from(via.drill_nm)
                                + 2 * i128::from(hole_clr),
                            false,
                        );
                        if hit {
                            record_hit(via.net, (layer, cx, cy));
                        }
                    }
                }
                collect_mask_hits(l_idx, a, b, width_nm, &mut mask_hit_nets_buf)?;
                for &other_net in &mask_hit_nets_buf {
                    record_hit(other_net, (layer, cx, cy));
                }
            }
            BlockedProbe::ViaSite {
                start_layer,
                end_layer,
                at,
            } => {
                if l_count < 2 {
                    continue;
                }
                let s_lo = (start_layer.min(end_layer) as usize).min(l_count - 1);
                let s_hi = (start_layer.max(end_layer) as usize).min(l_count - 1);
                let span_layers = &stackup[s_lo..=s_hi];
                let (diam, drill) = rules
                    .via_dims_for(primary_net, false, span_layers)
                    .unwrap_or((
                        rules.max_via_diameter_nm.max(engine.input().rules.width_nm),
                        0,
                    ));
                let Some(p_via_box) = SweptAabb::swept(at, at, diam, max_via_query_clr).clamp_i64()
                else {
                    continue;
                };
                let (cx, cy) = cell_coord(at, bounds_min, grid_nm);
                for l_idx in s_lo..=s_hi {
                    let layer_name = &stackup[l_idx];
                    let layer_slice = std::slice::from_ref(layer_name);
                    let tracks = &layer_tracks[l_idx];
                    #[cfg(feature = "blocker-experiment")]
                    let tracks = local_query::candidates(grid.as_ref(), l_idx, p_via_box, tracks);
                    for &(t_box, other_net, t) in tracks {
                        if !t_box.overlaps(p_via_box) {
                            continue;
                        }
                        engine.charge_work(1)?;
                        let clr = rules.pair_clearance_on_layer(
                            (primary_net, DruItemKind::Via, span_layers),
                            (other_net, DruItemKind::Track, layer_slice),
                            layer_name,
                            None,
                        );
                        let h_clr = rules.pair_hole_clearance(
                            primary_net,
                            DruItemKind::Via,
                            span_layers,
                            other_net,
                            DruItemKind::Track,
                            layer_slice,
                        );
                        let hit = geometry::point_near_segment(
                            at,
                            t.start,
                            t.end,
                            i128::from(diam) + i128::from(t.width_nm) + 2 * i128::from(clr),
                            false,
                        ) || (h_clr > 0
                            && geometry::point_near_segment(
                                at,
                                t.start,
                                t.end,
                                i128::from(drill) + i128::from(t.width_nm) + 2 * i128::from(h_clr),
                                false,
                            ));
                        if hit {
                            record_hit(other_net, (l_idx as u8, cx, cy));
                        }
                    }
                }
                let span_mask_q = crate::components::span_mask(s_lo, s_hi);
                let vias = &gen_vias;
                #[cfg(feature = "blocker-experiment")]
                let vias =
                    local_query::candidates(grid.as_ref(), local_query::VIAS, p_via_box, vias);
                for (v_box, via, v_mask) in vias {
                    if (span_mask_q & *v_mask) == 0 || !v_box.overlaps(p_via_box) {
                        continue;
                    }
                    engine.charge_work(1)?;
                    let vs = engine.layer_index(&via.start_layer).unwrap_or(0);
                    let ve = engine.layer_index(&via.end_layer).unwrap_or(vs);
                    let ev_layers = &stackup[vs.min(ve)..=vs.max(ve)];
                    let h2h = rules.pair_hole_to_hole(
                        primary_net,
                        DruItemKind::Via,
                        span_layers,
                        via.net,
                        DruItemKind::Via,
                        ev_layers,
                    );
                    let hole_clr = rules.pair_hole_clearance(
                        primary_net,
                        DruItemKind::Via,
                        span_layers,
                        via.net,
                        DruItemKind::Via,
                        ev_layers,
                    );
                    let mut hit = geometry::point_near_segment(
                        at,
                        via.at,
                        via.at,
                        i128::from(drill) + i128::from(via.drill_nm) + 2 * i128::from(h2h),
                        false,
                    ) || geometry::point_near_segment(
                        at,
                        via.at,
                        via.at,
                        i128::from(diam) + i128::from(via.drill_nm) + 2 * i128::from(hole_clr),
                        false,
                    );
                    if !hit {
                        for l_idx in s_lo..=s_hi {
                            if (*v_mask & (1u32 << l_idx)) != 0 {
                                let clr = rules.pair_clearance_on_layer(
                                    (primary_net, DruItemKind::Via, span_layers),
                                    (via.net, DruItemKind::Via, ev_layers),
                                    &stackup[l_idx],
                                    None,
                                );
                                if geometry::point_near_segment(
                                    at,
                                    via.at,
                                    via.at,
                                    i128::from(diam)
                                        + i128::from(via.diameter_nm)
                                        + 2 * i128::from(clr),
                                    false,
                                ) {
                                    hit = true;
                                    break;
                                }
                            }
                        }
                    }
                    if hit {
                        record_hit(via.net, (s_lo as u8, cx, cy));
                    }
                }
                for l_idx in s_lo..=s_hi {
                    collect_mask_hits(l_idx, at, at, diam, &mut mask_hit_nets_buf)?;
                    for &other_net in &mask_hit_nets_buf {
                        record_hit(other_net, (l_idx as u8, cx, cy));
                    }
                }
            }
        }
    }

    let mut ranked: Vec<BlockerScore> = scores.into_values().collect();
    ranked.sort_by_key(|b| {
        (
            rip_counts.get(&b.unit).copied().unwrap_or(0),
            Reverse(b.blocked_probes),
            b.gen_copper_count,
            b.unit,
        )
    });
    Ok(ranked)
}

fn pending_units(
    engine: &Engine,
    adapter: &dyn RouteUnitAdapter,
    units: &[UnitSpec],
) -> Result<usize, Failure> {
    let mut pending = 0;
    for unit in units {
        engine.charge_work(1)?;
        pending += usize::from(!adapter.is_unit_complete(engine, unit.id)?);
    }
    Ok(pending)
}

fn trial_cap_for_engine(
    engine: &Engine,
    batch_limit: u64,
    unit_count: usize,
    max_ok_unit_exp: u64,
) -> Option<u64> {
    let strat = engine.strategy();
    if strat.tight_global_passes && unit_count >= 8 {
        let half = batch_limit / 2;
        let share = (batch_limit / unit_count as u64).max(1);
        let floor = (share / 2).clamp(450, 1_000);
        if half < floor {
            return None;
        }
        let ceil = share.clamp(1_100, 1_800).min(half);
        if max_ok_unit_exp == 0 {
            return Some(floor.max(800).min(ceil));
        }
        return Some(max_ok_unit_exp.saturating_mul(2).clamp(floor, ceil));
    }
    if strat.proportional_trial_cap && unit_count >= 8 {
        let half = batch_limit / 2;
        let floor = ((batch_limit / unit_count as u64).saturating_mul(2)).clamp(1_200, 6_000);
        if half < floor {
            return None;
        }
        let ceil = (batch_limit / 6).max(floor).min(half);
        if max_ok_unit_exp == 0 {
            return Some(floor.max(2_500).min(ceil));
        }
        return Some(max_ok_unit_exp.saturating_mul(4).clamp(floor, ceil));
    }
    trial_cap_for(batch_limit, max_ok_unit_exp)
}

fn trial_cap_for(batch_limit: u64, max_ok_unit_exp: u64) -> Option<u64> {
    let half = batch_limit / 2;
    if half < TRIAL_EXPANSION_CAP {
        return None;
    }
    if max_ok_unit_exp == 0 {
        return Some(TRIAL_EXPANSION_CAP);
    }
    Some(
        max_ok_unit_exp
            .saturating_mul(6)
            .clamp(TRIAL_EXPANSION_CAP, half),
    )
}

enum TryUnitErr {
    Blocked {
        frontier: BlockedFrontier,
        blockers: Option<Vec<BlockerScore>>,
        hit_trial_cap: bool,
    },
    Fatal(Failure),
}

enum InitialRepair<'a> {
    Interlayer(&'a mut Option<u64>),
    RetainBranches,
}

struct TrialRipFilter<'a> {
    ripped_in_round: &'a BTreeSet<RouteUnitId>,
    local_rip_deltas: &'a BTreeMap<RouteUnitId, u32>,
}

impl TrialRipFilter<'_> {
    fn is_eligible(&self, b: &BlockerScore, rip_counts: &BTreeMap<RouteUnitId, u32>) -> bool {
        !self.ripped_in_round.contains(&b.unit)
            && rip_counts.get(&b.unit).copied().unwrap_or(0)
                + self.local_rip_deltas.get(&b.unit).copied().unwrap_or(0)
                < MAX_RIPS_PER_UNIT
    }
}

#[allow(clippy::too_many_arguments)]
fn try_unit_with_cap(
    engine: &mut Engine,
    adapter: &mut dyn RouteUnitAdapter,
    net_to_unit: &BTreeMap<u32, RouteUnitId>,
    spec_by_id: &BTreeMap<RouteUnitId, UnitSpec>,
    unit: &UnitSpec,
    history: &CongestionHistory,
    batch_limit: u64,
    expanded: &mut u64,
    trial_cap: Option<u64>,
    rip_counts: &BTreeMap<RouteUnitId, u32>,
    rip_filter: Option<TrialRipFilter<'_>>,
    initial_repair: Option<InitialRepair<'_>>,
) -> Result<(), TryUnitErr> {
    #[cfg(feature = "route-trace")]
    engine.work.enter("attempt", Some(unit.id), 0, *expanded);
    let result = try_unit_with_cap_inner(
        engine,
        adapter,
        net_to_unit,
        spec_by_id,
        unit,
        history,
        batch_limit,
        expanded,
        trial_cap,
        rip_counts,
        rip_filter,
        initial_repair,
    );
    #[cfg(feature = "route-trace")]
    match &result {
        Ok(()) => engine
            .work
            .leave(*expanded, Status::Complete, "routed", None),
        Err(TryUnitErr::Fatal(e)) => engine.work.leave(*expanded, e.status, "failed", None),
        Err(TryUnitErr::Blocked { frontier, .. }) => {
            engine
                .work
                .leave(*expanded, Status::Unroutable, "blocked", Some(frontier))
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn try_unit_with_cap_inner(
    engine: &mut Engine,
    adapter: &mut dyn RouteUnitAdapter,
    net_to_unit: &BTreeMap<u32, RouteUnitId>,
    spec_by_id: &BTreeMap<RouteUnitId, UnitSpec>,
    unit: &UnitSpec,
    history: &CongestionHistory,
    batch_limit: u64,
    expanded: &mut u64,
    trial_cap: Option<u64>,
    rip_counts: &BTreeMap<RouteUnitId, u32>,
    rip_filter: Option<TrialRipFilter<'_>>,
    initial_repair: Option<InitialRepair<'_>>,
) -> Result<(), TryUnitErr> {
    let retain = matches!(initial_repair, Some(InitialRepair::RetainBranches));
    let remaining = batch_limit.saturating_sub(*expanded);
    // An already connected unit can finish after the last expansion. Search
    // checks the shared limit before it expands another state.
    if let Some(cap) = trial_cap.filter(|&c| remaining > c) {
        let trial_limit = (*expanded).saturating_add(cap);
        let is_blocker_eligible = |b: &BlockerScore| -> bool {
            if let Some(filter) = &rip_filter {
                filter.is_eligible(b, rip_counts)
            } else {
                b.unit != unit.id
                    && rip_counts.get(&b.unit).copied().unwrap_or(0) < MAX_RIPS_PER_UNIT
            }
        };
        let mut trial_triggered = false;
        let mut trial_blockers: Option<Vec<BlockerScore>> = None;
        let mut interlayer_blockers = None;
        let rank = |eng: &Engine, frontier: &BlockedFrontier| {
            analyze_blockers_with_lookup(
                eng,
                unit,
                frontier,
                &|n| net_to_unit.get(&n).copied(),
                spec_by_id,
                rip_counts,
            )
        };
        let result = {
            let mut on_trial_limit =
                |eng: &Engine, frontier: &BlockedFrontier| -> Result<bool, Failure> {
                    trial_triggered = true;
                    let blockers = rank(eng, frontier)?;
                    if blockers.iter().any(&is_blocker_eligible) {
                        trial_blockers = Some(blockers);
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                };
            if let (Some(InitialRepair::Interlayer(allowance)), RouteUnitId::SingleNet(net)) =
                (initial_repair, unit.id)
            {
                let inner = crate::components::span_mask(1, engine.layer_count() - 2);
                let start = *expanded;
                let mut observe =
                    |eng: &Engine, frontier: &BlockedFrontier, spent: u64, available| {
                        // Keep the live frontier when there is no room for both the
                        // changed-copper proof and an ordinary fallback trial.
                        if start.saturating_add(spent.saturating_mul(2))
                            > batch_limit.saturating_sub(cap)
                            || eng.copper.has_generated_for_net(net)
                        {
                            return Ok(false);
                        }
                        let items = eng.copper.generated_item_count();
                        let probes = frontier.probes.len();
                        // Bound temporary per-owner, per-layer conflict cells and
                        // pay even for copper comparisons rejected by their boxes.
                        let layers = eng.layer_count();
                        let slots = probes
                            .saturating_mul(net_to_unit.len().min(items))
                            .saturating_add(items)
                            .saturating_mul(layers);
                        let comparisons = probes.saturating_mul(items) as u64;
                        if slots > available || comparisons > eng.work.remaining() {
                            return Ok(false);
                        }
                        eng.charge_work(comparisons)?;
                        let blockers = rank(eng, frontier)?;
                        let Some(blocker) = blockers.into_iter().find(|b| {
                            is_blocker_eligible(b) && b.blocks_via && b.edge_layers & inner == inner
                        }) else {
                            return Ok(false);
                        };
                        *allowance = Some(spent);
                        interlayer_blockers = Some(vec![blocker]);
                        Ok(true)
                    };
                let mut budget =
                    TrialBudget::with_trial(trial_limit, batch_limit, &mut on_trial_limit);
                budget.crossing = Some(CrossingCheck {
                    origin: *expanded,
                    next_size: 1,
                    next_effort: (batch_limit / (net_to_unit.len().max(1) as u64)).max(1),
                    observe: &mut observe,
                });
                engine.route_net_negotiated_with_budget(net, &mut budget, expanded, history)
            } else if let (true, RouteUnitId::SingleNet(net)) = (retain, unit.id) {
                let mut budget =
                    TrialBudget::with_trial(trial_limit, batch_limit, &mut on_trial_limit);
                budget.retain_completed_branches = true;
                engine.route_net_negotiated_with_budget(net, &mut budget, expanded, history)
            } else {
                adapter.route_unit_with_trial(
                    engine,
                    unit.id,
                    history,
                    trial_limit,
                    batch_limit,
                    expanded,
                    &mut on_trial_limit,
                )
            }
        };
        return match result {
            Ok(()) => Ok(()),
            Err(UnitRouteError::Blocked(frontier)) => {
                if let Some(blockers) = interlayer_blockers.or(trial_blockers) {
                    Err(TryUnitErr::Blocked {
                        frontier,
                        blockers: Some(blockers),
                        hit_trial_cap: true,
                    })
                } else if !trial_triggered && *expanded >= trial_limit {
                    let blockers = analyze_blockers_with_lookup(
                        engine,
                        unit,
                        &frontier,
                        &|n| net_to_unit.get(&n).copied(),
                        spec_by_id,
                        rip_counts,
                    )
                    .map_err(TryUnitErr::Fatal)?;
                    if blockers.iter().any(&is_blocker_eligible) {
                        Err(TryUnitErr::Blocked {
                            frontier,
                            blockers: Some(blockers),
                            hit_trial_cap: true,
                        })
                    } else {
                        Err(TryUnitErr::Blocked {
                            frontier,
                            blockers: None,
                            hit_trial_cap: false,
                        })
                    }
                } else {
                    Err(TryUnitErr::Blocked {
                        frontier,
                        blockers: None,
                        hit_trial_cap: false,
                    })
                }
            }
            Err(UnitRouteError::Fatal(e)) => Err(TryUnitErr::Fatal(e)),
        };
    }
    let result = if let (true, RouteUnitId::SingleNet(net)) = (retain, unit.id) {
        let mut budget = TrialBudget::fixed(batch_limit);
        budget.retain_completed_branches = true;
        engine.route_net_negotiated_with_budget(net, &mut budget, expanded, history)
    } else {
        adapter.route_unit(engine, unit.id, history, batch_limit, expanded)
    };
    result.map_err(|e| match e {
        UnitRouteError::Blocked(f) => TryUnitErr::Blocked {
            frontier: f,
            blockers: None,
            hit_trial_cap: false,
        },
        UnitRouteError::Fatal(f) => TryUnitErr::Fatal(f),
    })
}

enum RoundOutcome {
    Unroutable,
    Fatal(Failure),
}

enum PassOutcome {
    Unroutable(RouteUnitId),
    Unrecoverable(RouteUnitId),
    Fatal(Failure),
}

fn first_net_of(unit: RouteUnitId, spec_by_id: &BTreeMap<RouteUnitId, UnitSpec>) -> u32 {
    match unit {
        RouteUnitId::SingleNet(net) => net,
        RouteUnitId::DiffPair(_) => spec_by_id
            .get(&unit)
            .and_then(|s| s.nets.first().copied())
            .unwrap_or(0),
    }
}

fn unwrap_round_tx_err(err: TransactionError<RoundOutcome>) -> Failure {
    match err {
        TransactionError::Limit(e) | TransactionError::Operation(RoundOutcome::Fatal(e)) => e,
        TransactionError::Operation(RoundOutcome::Unroutable) => Failure::new(
            Status::Unroutable,
            "rip-up round failed to resolve blocking conflict",
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn try_local_ripup_round(
    tx: &mut Transaction<'_>,
    adapter: &mut dyn RouteUnitAdapter,
    net_to_unit: &BTreeMap<u32, RouteUnitId>,
    spec_by_id: &BTreeMap<RouteUnitId, UnitSpec>,
    unit: &UnitSpec,
    initial_frontier: &BlockedFrontier,
    precomputed_blockers: Option<Vec<BlockerScore>>,
    history: &mut CongestionHistory,
    rip_counts: &mut BTreeMap<RouteUnitId, u32>,
    stats: &mut NegotiationStats,
    batch_limit: u64,
    expanded: &mut u64,
    trial_cap: Option<u64>,
    is_trial_attempt: bool,
    first_exchange_allowance: Option<u64>,
    initial_order: Option<&BTreeMap<RouteUnitId, usize>>,
    pad_counts: &BTreeMap<u32, usize>,
    no_trial_cap: &mut BTreeSet<RouteUnitId>,
    max_ok_unit_exp: &mut u64,
    backlog_pass: Option<usize>,
) -> Result<(bool, Option<BlockerScore>), Failure> {
    #[cfg(feature = "route-trace")]
    tx.engine.work.enter("ripup", Some(unit.id), 0, *expanded);
    #[cfg(feature = "congestion-experiment")]
    let before = {
        history.experiment.reset_round(true);
        history.len()
    };
    let result = try_local_ripup_round_inner(
        tx,
        adapter,
        net_to_unit,
        spec_by_id,
        unit,
        initial_frontier,
        precomputed_blockers,
        history,
        rip_counts,
        stats,
        batch_limit,
        expanded,
        trial_cap,
        is_trial_attempt,
        first_exchange_allowance,
        initial_order,
        pad_counts,
        no_trial_cap,
        max_ok_unit_exp,
        backlog_pass,
    );
    #[cfg(feature = "route-trace")]
    {
        #[cfg(feature = "congestion-experiment")]
        {
            tx.engine.work.history_snapshot(history.snapshot(before));
            history.experiment.reset_round(false);
        }
        let (status, outcome) = match &result {
            Ok((true, _)) => (Status::Complete, "commit"),
            Ok((false, None)) => (Status::Unroutable, "no_victim"),
            Ok((false, Some(_))) => (Status::Unroutable, "rollback"),
            Err(e) => (e.status, "failed"),
        };
        tx.engine
            .work
            .leave(*expanded, status, outcome, Some(initial_frontier));
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn try_local_ripup_round_inner(
    tx: &mut Transaction<'_>,
    adapter: &mut dyn RouteUnitAdapter,
    net_to_unit: &BTreeMap<u32, RouteUnitId>,
    spec_by_id: &BTreeMap<RouteUnitId, UnitSpec>,
    unit: &UnitSpec,
    initial_frontier: &BlockedFrontier,
    precomputed_blockers: Option<Vec<BlockerScore>>,
    history: &mut CongestionHistory,
    rip_counts: &mut BTreeMap<RouteUnitId, u32>,
    stats: &mut NegotiationStats,
    batch_limit: u64,
    expanded: &mut u64,
    trial_cap: Option<u64>,
    is_trial_attempt: bool,
    first_exchange_allowance: Option<u64>,
    initial_order: Option<&BTreeMap<RouteUnitId, usize>>,
    pad_counts: &BTreeMap<u32, usize>,
    no_trial_cap: &mut BTreeSet<RouteUnitId>,
    max_ok_unit_exp: &mut u64,
    backlog_pass: Option<usize>,
) -> Result<(bool, Option<BlockerScore>), Failure> {
    let blockers = match precomputed_blockers {
        Some(b) => b,
        None => analyze_blockers_with_lookup(
            tx.engine,
            unit,
            initial_frontier,
            &|n| net_to_unit.get(&n).copied(),
            spec_by_id,
            rip_counts,
        )?,
    };
    if blockers.is_empty() {
        return Ok((false, None));
    }
    let top_blocker = blockers[0].clone();
    stats.rounds_attempted = stats.rounds_attempted.saturating_add(1);
    let mut hist_ckpt = is_trial_attempt.then(|| history.checkpoint());
    history.stamp_frontier_logged(initial_frontier, tx.engine, hist_ckpt.as_mut())?;
    history.stamp_cells_logged(
        &blockers[0].contested_cells,
        BASE_CONTEST_INC,
        tx.engine,
        hist_ckpt.as_mut(),
    )?;

    let mut local_rip_deltas: BTreeMap<RouteUnitId, u32> = BTreeMap::new();
    let mut local_units_ripped = 0u64;
    let mut local_victim_recoveries = 0u64;

    let res = tx.transaction(
        |round_tx| -> Result<(Vec<RouteUnitId>, u64), RoundOutcome> {
            let mut reroute_queue = VecDeque::new();
            let mut ripped_in_round: BTreeSet<RouteUnitId> = BTreeSet::new();
            ripped_in_round.insert(unit.id);
            let mut rips_this_round = 0usize;
            let mut local_no_trial_cap: Vec<RouteUnitId> = Vec::new();
            let mut local_max_exp: u64 = 0;

            let pick_victim = |candidates: &[BlockerScore],
                               ripped_in_round: &BTreeSet<RouteUnitId>,
                               rip_counts: &BTreeMap<RouteUnitId, u32>,
                               local_rip_deltas: &BTreeMap<RouteUnitId, u32>,
                               offset: usize|
             -> Option<usize> {
                let mut iter = candidates.iter().enumerate().filter(|(_, b)| {
                    !ripped_in_round.contains(&b.unit)
                        && rip_counts.get(&b.unit).copied().unwrap_or(0)
                            + local_rip_deltas.get(&b.unit).copied().unwrap_or(0)
                            < MAX_RIPS_PER_UNIT
                });
                let first = iter.next()?.0;
                if offset == 0 {
                    return Some(first);
                }
                iter.nth(offset - 1).map(|(idx, _)| idx).or(Some(first))
            };

            let victim_offset = match backlog_pass {
                Some(bp) => (round_tx.engine.strategy().victim_offset + bp + 1) % 3,
                None => round_tx.engine.strategy().victim_offset,
            };
            let Some(first_idx) = pick_victim(
                &blockers,
                &ripped_in_round,
                rip_counts,
                &local_rip_deltas,
                victim_offset,
            ) else {
                return Err(RoundOutcome::Unroutable);
            };
            let first_victim = blockers[first_idx].unit;
            if let Some(v_spec) = spec_by_id.get(&first_victim) {
                history
                    .stamp_unit_footprint_logged(v_spec, round_tx.engine, hist_ckpt.as_mut())
                    .map_err(RoundOutcome::Fatal)?;
            }
            let archived =
                restored_branches::rip(round_tx.engine, adapter, first_victim, pad_counts)
                    .map_err(RoundOutcome::Fatal)?;
            *local_rip_deltas.entry(first_victim).or_insert(0) += 1;
            rips_this_round += 1;
            local_units_ripped += 1;
            ripped_in_round.insert(first_victim);
            reroute_queue.push_back((first_victim, archived));

            let strat = round_tx.engine.strategy();
            let prop_cap = strat.proportional_trial_cap;
            let max_co_victims = if backlog_pass.is_some() {
                5
            } else if prop_cap {
                2
            } else {
                MAX_CO_VICTIMS
            };
            let max_rips_round = if backlog_pass.is_some() {
                12
            } else if strat.tight_global_passes {
                3
            } else if prop_cap {
                6
            } else {
                MAX_RIPS_PER_ROUND
            };
            let inner_trial_cap = if backlog_pass.is_some() {
                trial_cap.map(|c| (c / 2).clamp(800, 5_000))
            } else if strat.tight_global_passes {
                trial_cap.map(|c| (c / 2).max(500))
            } else if prop_cap {
                trial_cap.map(|c| (c / 2).max(900))
            } else {
                trial_cap
            };
            let mut co_victims = 1usize;
            loop {
                let unit_exp_before = *expanded;
                let can_rip_more_u =
                    co_victims < max_co_victims && rips_this_round < max_rips_round;
                let u_cap = if strat.tight_global_passes {
                    if can_rip_more_u
                        && !no_trial_cap.contains(&unit.id)
                        && !local_no_trial_cap.contains(&unit.id)
                    {
                        inner_trial_cap
                    } else {
                        trial_cap.map(|c| (c.saturating_mul(3) / 2).max(2_400))
                    }
                } else {
                    (can_rip_more_u
                        && !no_trial_cap.contains(&unit.id)
                        && !local_no_trial_cap.contains(&unit.id))
                    .then_some(inner_trial_cap)
                    .flatten()
                };
                // The checkpoint proposes one owner. On the changed copper the
                // requester has to complete within the effort it already spent.
                let proof_limit = first_exchange_allowance
                    .map(|n| (*expanded).saturating_add(n).min(batch_limit));
                let request_limit = proof_limit.unwrap_or(batch_limit);
                match try_unit_with_cap(
                    round_tx.engine,
                    adapter,
                    net_to_unit,
                    spec_by_id,
                    unit,
                    history,
                    request_limit,
                    expanded,
                    u_cap.filter(|_| proof_limit.is_none()),
                    rip_counts,
                    Some(TrialRipFilter {
                        ripped_in_round: &ripped_in_round,
                        local_rip_deltas: &local_rip_deltas,
                    }),
                    None,
                ) {
                    Ok(()) => {
                        local_max_exp = local_max_exp.max(expanded.saturating_sub(unit_exp_before));
                        break;
                    }
                    Err(TryUnitErr::Fatal(e))
                        if request_limit < batch_limit
                            && *expanded >= request_limit
                            && e.status == Status::BudgetExhausted =>
                    {
                        return Err(RoundOutcome::Unroutable)
                    }
                    Err(TryUnitErr::Blocked { .. }) if proof_limit.is_some() => {
                        return Err(RoundOutcome::Unroutable)
                    }
                    Err(TryUnitErr::Fatal(e)) => return Err(RoundOutcome::Fatal(e)),
                    Err(TryUnitErr::Blocked {
                        frontier: next_frontier,
                        blockers: pre_b,
                        hit_trial_cap: u_hit_cap,
                    }) => {
                        stats.frontier_probes = stats
                            .frontier_probes
                            .saturating_add(next_frontier.len() as u64);
                        let can_rip_more =
                            co_victims < max_co_victims && rips_this_round < max_rips_round;
                        let next_blockers = if can_rip_more {
                            match pre_b {
                                Some(b) => b,
                                None => analyze_blockers_with_lookup(
                                    round_tx.engine,
                                    unit,
                                    &next_frontier,
                                    &|n| net_to_unit.get(&n).copied(),
                                    spec_by_id,
                                    rip_counts,
                                )
                                .map_err(RoundOutcome::Fatal)?,
                            }
                        } else {
                            Vec::new()
                        };
                        let picked = if can_rip_more {
                            pick_victim(
                                &next_blockers,
                                &ripped_in_round,
                                rip_counts,
                                &local_rip_deltas,
                                0,
                            )
                        } else {
                            None
                        };
                        if let Some(idx) = picked {
                            let co_v = next_blockers[idx].unit;
                            history
                                .stamp_frontier_logged(
                                    &next_frontier,
                                    round_tx.engine,
                                    hist_ckpt.as_mut(),
                                )
                                .map_err(RoundOutcome::Fatal)?;
                            history
                                .stamp_cells_logged(
                                    &next_blockers[idx].contested_cells,
                                    BASE_CONTEST_INC,
                                    round_tx.engine,
                                    hist_ckpt.as_mut(),
                                )
                                .map_err(RoundOutcome::Fatal)?;
                            if let Some(v_spec) = spec_by_id.get(&co_v) {
                                history
                                    .stamp_unit_footprint_logged(
                                        v_spec,
                                        round_tx.engine,
                                        hist_ckpt.as_mut(),
                                    )
                                    .map_err(RoundOutcome::Fatal)?;
                            }
                            let archived =
                                restored_branches::rip(round_tx.engine, adapter, co_v, pad_counts)
                                    .map_err(RoundOutcome::Fatal)?;
                            *local_rip_deltas.entry(co_v).or_insert(0) += 1;
                            rips_this_round += 1;
                            co_victims += 1;
                            local_units_ripped += 1;
                            ripped_in_round.insert(co_v);
                            reroute_queue.push_back((co_v, archived));
                        } else if u_hit_cap
                            && (!prop_cap
                                || backlog_pass.is_some()
                                || (next_blockers.is_empty() && next_frontier.probes().is_empty()))
                        {
                            let retry_cap = if prop_cap {
                                trial_cap.map(|c| c.clamp(1_800, 9_000))
                            } else {
                                None
                            };
                            adapter
                                .rip_unit(round_tx.engine, unit.id)
                                .map_err(RoundOutcome::Fatal)?;
                            let retry_before = *expanded;
                            match try_unit_with_cap(
                                round_tx.engine,
                                adapter,
                                net_to_unit,
                                spec_by_id,
                                unit,
                                history,
                                batch_limit,
                                expanded,
                                retry_cap,
                                rip_counts,
                                None,
                                None,
                            ) {
                                Ok(()) => {
                                    local_no_trial_cap.push(unit.id);
                                    local_max_exp =
                                        local_max_exp.max(expanded.saturating_sub(retry_before));
                                    break;
                                }
                                Err(TryUnitErr::Fatal(e)) => return Err(RoundOutcome::Fatal(e)),
                                Err(TryUnitErr::Blocked { .. }) => {
                                    return Err(RoundOutcome::Unroutable);
                                }
                            }
                        } else {
                            return Err(RoundOutcome::Unroutable);
                        }
                    }
                }
            }

            if !adapter
                .is_unit_complete(round_tx.engine, unit.id)
                .map_err(RoundOutcome::Fatal)?
            {
                return Err(RoundOutcome::Unroutable);
            }

            while let Some((victim_id, archived)) = reroute_queue.pop_front() {
                if let (RouteUnitId::SingleNet(net), Some(range)) = (victim_id, archived) {
                    restored_branches::restore(round_tx.engine, net, range)
                        .map_err(RoundOutcome::Fatal)?;
                }
                // Seeding can leave a later net with a few branches before its
                // first turn. Its normal turn will still verify the complete net.
                if matches!(victim_id, RouteUnitId::SingleNet(_))
                    && initial_order.is_some_and(|order| order[&victim_id] > order[&unit.id])
                {
                    continue;
                }
                round_tx
                    .engine
                    .charge_work(1)
                    .map_err(RoundOutcome::Fatal)?;
                let v_spec = spec_by_id
                    .get(&victim_id)
                    .expect("victim unit exists in unit spec map");
                let v_exp_before = *expanded;
                let can_rip_more_v = rips_this_round < max_rips_round;
                let v_cap = if strat.tight_global_passes {
                    if can_rip_more_v
                        && !no_trial_cap.contains(&victim_id)
                        && !local_no_trial_cap.contains(&victim_id)
                    {
                        inner_trial_cap
                    } else {
                        trial_cap.map(|c| (c.saturating_mul(3) / 2).max(2_400))
                    }
                } else {
                    (can_rip_more_v
                        && !no_trial_cap.contains(&victim_id)
                        && !local_no_trial_cap.contains(&victim_id))
                    .then_some(inner_trial_cap)
                    .flatten()
                };
                #[cfg(feature = "congestion-experiment")]
                history.experiment.focus(Some(victim_id));
                let victim_attempt = try_unit_with_cap(
                    round_tx.engine,
                    adapter,
                    net_to_unit,
                    spec_by_id,
                    v_spec,
                    history,
                    batch_limit,
                    expanded,
                    v_cap,
                    rip_counts,
                    Some(TrialRipFilter {
                        ripped_in_round: &ripped_in_round,
                        local_rip_deltas: &local_rip_deltas,
                    }),
                    None,
                );
                #[cfg(feature = "congestion-experiment")]
                history.experiment.focus(None);
                match victim_attempt {
                    Ok(()) => {
                        local_max_exp = local_max_exp.max(expanded.saturating_sub(v_exp_before));
                        if !adapter
                            .is_unit_complete(round_tx.engine, victim_id)
                            .map_err(RoundOutcome::Fatal)?
                        {
                            return Err(RoundOutcome::Unroutable);
                        }
                        local_victim_recoveries += 1;
                    }
                    Err(TryUnitErr::Fatal(e)) => return Err(RoundOutcome::Fatal(e)),
                    Err(TryUnitErr::Blocked {
                        frontier: v_frontier,
                        blockers: pre_vb,
                        hit_trial_cap: v_hit_cap,
                    }) => {
                        stats.frontier_probes = stats
                            .frontier_probes
                            .saturating_add(v_frontier.len() as u64);
                        let can_rip_more = rips_this_round < max_rips_round;
                        let v_blockers = if can_rip_more {
                            match pre_vb {
                                Some(b) => b,
                                None => analyze_blockers_with_lookup(
                                    round_tx.engine,
                                    v_spec,
                                    &v_frontier,
                                    &|n| net_to_unit.get(&n).copied(),
                                    spec_by_id,
                                    rip_counts,
                                )
                                .map_err(RoundOutcome::Fatal)?,
                            }
                        } else {
                            Vec::new()
                        };
                        let picked = if can_rip_more {
                            pick_victim(
                                &v_blockers,
                                &ripped_in_round,
                                rip_counts,
                                &local_rip_deltas,
                                0,
                            )
                        } else {
                            None
                        };
                        if let Some(w_idx) = picked {
                            let w_id = v_blockers[w_idx].unit;
                            history
                                .stamp_frontier_logged(
                                    &v_frontier,
                                    round_tx.engine,
                                    hist_ckpt.as_mut(),
                                )
                                .map_err(RoundOutcome::Fatal)?;
                            history
                                .stamp_cells_logged(
                                    &v_blockers[w_idx].contested_cells,
                                    BASE_CONTEST_INC,
                                    round_tx.engine,
                                    hist_ckpt.as_mut(),
                                )
                                .map_err(RoundOutcome::Fatal)?;
                            if let Some(w_spec) = spec_by_id.get(&w_id) {
                                history
                                    .stamp_unit_footprint_logged(
                                        w_spec,
                                        round_tx.engine,
                                        hist_ckpt.as_mut(),
                                    )
                                    .map_err(RoundOutcome::Fatal)?;
                            }
                            let archived =
                                restored_branches::rip(round_tx.engine, adapter, w_id, pad_counts)
                                    .map_err(RoundOutcome::Fatal)?;
                            *local_rip_deltas.entry(w_id).or_insert(0) += 1;
                            rips_this_round += 1;
                            local_units_ripped += 1;
                            ripped_in_round.insert(w_id);
                            reroute_queue.push_back((w_id, archived));
                            reroute_queue.push_front((victim_id, None));
                        } else if v_hit_cap
                            && (!prop_cap
                                || backlog_pass.is_some()
                                || (v_blockers.is_empty() && v_frontier.probes().is_empty()))
                        {
                            let retry_cap = if prop_cap {
                                trial_cap.map(|c| c.clamp(1_800, 9_000))
                            } else {
                                None
                            };
                            adapter
                                .rip_unit(round_tx.engine, victim_id)
                                .map_err(RoundOutcome::Fatal)?;
                            let retry_before = *expanded;
                            #[cfg(feature = "congestion-experiment")]
                            history.experiment.focus(Some(victim_id));
                            let victim_attempt = try_unit_with_cap(
                                round_tx.engine,
                                adapter,
                                net_to_unit,
                                spec_by_id,
                                v_spec,
                                history,
                                batch_limit,
                                expanded,
                                retry_cap,
                                rip_counts,
                                None,
                                None,
                            );
                            #[cfg(feature = "congestion-experiment")]
                            history.experiment.focus(None);
                            match victim_attempt {
                                Ok(()) => {
                                    local_no_trial_cap.push(victim_id);
                                    local_max_exp =
                                        local_max_exp.max(expanded.saturating_sub(retry_before));
                                    if !adapter
                                        .is_unit_complete(round_tx.engine, victim_id)
                                        .map_err(RoundOutcome::Fatal)?
                                    {
                                        return Err(RoundOutcome::Unroutable);
                                    }
                                    local_victim_recoveries += 1;
                                }
                                Err(TryUnitErr::Fatal(e)) => return Err(RoundOutcome::Fatal(e)),
                                Err(TryUnitErr::Blocked { .. }) => {
                                    return Err(RoundOutcome::Unroutable);
                                }
                            }
                        } else {
                            return Err(RoundOutcome::Unroutable);
                        }
                    }
                }
            }
            Ok((local_no_trial_cap, local_max_exp))
        },
    );

    stats.units_ripped = stats.units_ripped.saturating_add(local_units_ripped);
    match res {
        Ok((local_no_cap, local_max_exp)) => {
            for (k, v) in local_rip_deltas {
                *rip_counts.entry(k).or_insert(0) += v;
            }
            for id in local_no_cap {
                no_trial_cap.insert(id);
            }
            *max_ok_unit_exp = (*max_ok_unit_exp).max(local_max_exp);
            stats.rounds_committed = stats.rounds_committed.saturating_add(1);
            stats.victim_recoveries = stats
                .victim_recoveries
                .saturating_add(local_victim_recoveries);
            Ok((true, Some(top_blocker)))
        }
        Err(TransactionError::Operation(RoundOutcome::Unroutable)) => {
            if let Some(ckpt) = hist_ckpt {
                history.rollback(ckpt);
                #[cfg(feature = "congestion-experiment")]
                history.retain_conflicts(&top_blocker.contested_cells, tx.engine)?;
            }
            stats.rounds_rolled_back = stats.rounds_rolled_back.saturating_add(1);
            Ok((false, Some(top_blocker)))
        }
        Err(other) => Err(unwrap_round_tx_err(other)),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_incremental_backlog_passes(
    tx: &mut Transaction<'_>,
    adapter: &mut dyn RouteUnitAdapter,
    net_to_unit: &BTreeMap<u32, RouteUnitId>,
    spec_by_id: &BTreeMap<RouteUnitId, UnitSpec>,
    original_order: &BTreeMap<RouteUnitId, usize>,
    pad_counts: &BTreeMap<u32, usize>,
    failed_units: &mut Vec<RouteUnitId>,
    failed_history_count: &mut BTreeMap<RouteUnitId, u32>,
    history: &mut CongestionHistory,
    stats: &mut NegotiationStats,
    batch_limit: u64,
    expanded: &mut u64,
    no_trial_cap: &mut BTreeSet<RouteUnitId>,
    max_ok_unit_exp: &mut u64,
) -> Result<usize, Failure> {
    for &u_id in failed_units.iter() {
        adapter.rip_unit(tx.engine, u_id)?;
    }
    let mut passes_used = 0usize;
    for b_pass in 0..3 {
        if failed_units.is_empty() || *expanded >= batch_limit {
            break;
        }
        passes_used += 1;
        stats.global_passes = stats.global_passes.saturating_add(1);
        failed_units.sort_by_key(|id| {
            (
                spec_by_id[id].priority_tier,
                Reverse(failed_history_count.get(id).copied().unwrap_or(0)),
                original_order[id],
            )
        });
        let total_failed = failed_units.len();
        let mut next_failed = Vec::new();
        let mut pass_rip_counts: BTreeMap<RouteUnitId, u32> = BTreeMap::new();
        for (idx, &u_id) in failed_units.iter().enumerate() {
            tx.engine.charge_work(1)?;
            let u = &spec_by_id[&u_id];
            adapter.rip_unit(tx.engine, u.id)?;
            let shares = ((total_failed - idx) * (3 - b_pass)).max(2) as u64;
            let b_cap = Some((batch_limit.saturating_sub(*expanded) / shares).clamp(1_200, 12_000));
            let unit_exp_before = *expanded;
            match try_unit_with_cap(
                tx.engine,
                adapter,
                net_to_unit,
                spec_by_id,
                u,
                history,
                batch_limit,
                expanded,
                b_cap,
                &pass_rip_counts,
                None,
                None,
            ) {
                Ok(()) => {
                    *max_ok_unit_exp =
                        (*max_ok_unit_exp).max(expanded.saturating_sub(unit_exp_before));
                }
                Err(TryUnitErr::Fatal(e)) => {
                    return Err(if e.status == Status::Unroutable {
                        crate::scoped_routing_failure(e, first_net_of(u.id, spec_by_id))
                    } else {
                        e
                    });
                }
                Err(TryUnitErr::Blocked {
                    frontier,
                    blockers,
                    hit_trial_cap,
                }) => {
                    stats.frontier_probes =
                        stats.frontier_probes.saturating_add(frontier.len() as u64);
                    let (resolved, top_b) = try_local_ripup_round(
                        tx,
                        adapter,
                        net_to_unit,
                        spec_by_id,
                        u,
                        &frontier,
                        blockers,
                        history,
                        &mut pass_rip_counts,
                        stats,
                        batch_limit,
                        expanded,
                        b_cap,
                        hit_trial_cap,
                        None,
                        None,
                        pad_counts,
                        no_trial_cap,
                        max_ok_unit_exp,
                        Some(b_pass),
                    )?;
                    if !resolved {
                        adapter.rip_unit(tx.engine, u.id)?;
                        if let Some(top) = top_b {
                            if let Some(top_spec) = spec_by_id.get(&top.unit) {
                                history.stamp_unit_footprint_logged(top_spec, tx.engine, None)?;
                            }
                        } else {
                            history.stamp_frontier_logged(&frontier, tx.engine, None)?;
                        }
                        *failed_history_count.entry(u.id).or_insert(0) += 1;
                        next_failed.push(u.id);
                    }
                }
            }
        }
        *failed_units = next_failed;
    }
    Ok(passes_used)
}

fn supports_shared_search(e: &Engine) -> bool {
    e.layer_count() > 1
        && e.input.rules.same_net_hole_clearance_nm == 0
        && !e.effective_rules.allow_blind_buried_vias
        && !e.effective_rules.allow_microvias
        && e.input
            .routing_options
            .as_ref()
            .is_none_or(|o| o.bus.is_none())
}

fn initial_batch(e: &Engine) -> bool {
    !e.single_face_refill && !e.pass.measured() && !e.measure_initial && e.measured_repair.is_none()
}

fn two_layer_seed(e: &Engine) -> bool {
    e.strategy().seed_drilled_pairs && e.layer_count() == 2 && initial_batch(e)
}

/// Produce a starting draft for a native refill trial. The grid alone
/// does not establish connectivity or allow publication.
pub(crate) fn survey_draft(e: &mut Engine, expanded: &mut u64) -> Result<(), Failure> {
    if !supports_shared_search(e)
        || !two_layer_seed(e)
        || !e.copper.input().is_empty()
        || !e.copper.input_vias().is_empty()
    {
        return Err(Failure::new(
            Status::Unroutable,
            "grid survey requires an empty two-layer routing task",
        ));
    }
    let pairs = crate::diff_pair::plan_diff_pairs(e)?;
    if !pairs.plan.pairs.is_empty()
        || !pairs.protected_nets.is_empty()
        || !pairs.routed_pair_nets.is_empty()
    {
        return Err(Failure::new(
            Status::Unroutable,
            "grid survey requires independent nets",
        ));
    }
    e.delay_profile_layers = crate::diff_pair::delay_profile_layers(e, &pairs);
    let adapter = SingleEndedAdapter::new(pairs.routed_pair_nets, pairs.active_single_ended_nets);
    let units = adapter.units(e)?;
    covered_terminal::check(e, &units)?;
    if units.len() < 2 {
        return Err(Failure::new(
            Status::Unroutable,
            "grid survey requires multiple routing units",
        ));
    }
    let limit = e.batch_max_expansions();
    e.set_prefer_higher_g(true);
    crate::search::sampled_connections::drill_grid::survey(e, &units, expanded, limit)
}

pub fn solve_with_adapter(
    tx: &mut Transaction<'_>,
    adapter: &mut dyn RouteUnitAdapter,
    expanded: &mut u64,
) -> Result<NegotiationStats, Failure> {
    let batch_limit = tx.engine.batch_max_expansions();
    if batch_limit == 0 || batch_limit > MAX_EXPANSIONS {
        return Err(Failure::new(
            Status::Invalid,
            "max_expansions must be in 1..=1000000",
        ));
    }
    let mut units = adapter.units(tx.engine)?;
    covered_terminal::check(tx.engine, &units)?;
    if let Some(options) = tx.engine.input.routing_options.as_ref().and_then(|o| o.bus) {
        tx.engine.bus_plan = crate::bus::BusPlan::build(
            &mut units,
            &tx.engine.input.pads,
            options,
            &tx.engine.work,
        )?;
    }
    let prev_prefer_higher_g = tx.engine.set_prefer_higher_g(units.len() > 1);
    let previous_share = tx.engine.surface_search_share.take();
    // Preserve the normal route while it makes affordable progress. If a
    // difficult unit consumes half the batch, distribute the remaining search
    // across the open nets while retaining already committed branches.
    let distribute = initial_batch(tx.engine)
        && units.len() > 1
        && adapter.as_single_ended().is_some()
        && supports_shared_search(tx.engine)
        && batch_limit.saturating_sub(*expanded) / 2 >= TRIAL_EXPANSION_CAP
        && (two_layer_seed(tx.engine)
            || tx
                .engine
                .input
                .pads
                .iter()
                .any(|p| p.net != 0 && p.drill.is_none()));
    let res = if distribute && crate::search::sampled_connections::channel_search(tx.engine) {
        solve_with_adapter_units(tx, adapter, expanded, batch_limit, &units, true)
    } else if distribute {
        tx.engine.recovery_budget = Some((
            *expanded + (batch_limit - *expanded) / 2,
            tx.engine.work.used() + tx.engine.work.remaining() / 2,
        ));
        let first = solve_with_adapter_units(tx, adapter, expanded, batch_limit, &units, false);
        tx.engine.recovery_budget = None;
        if tx.engine.recovery_due.replace(false)
            && first
                .as_ref()
                .is_err_and(|e| e.status == Status::WorkExhausted)
        {
            solve_with_adapter_units(tx, adapter, expanded, batch_limit, &units, true)
        } else {
            first
        }
    } else {
        solve_with_adapter_units(tx, adapter, expanded, batch_limit, &units, false)
    };
    tx.engine.surface_search_share = previous_share;
    tx.engine.set_prefer_higher_g(prev_prefer_higher_g);
    tx.engine.bus_plan.finish();
    res.map_err(|mut error| {
        error.expanded_states = error.expanded_states.max(*expanded);
        error
    })
}

fn solve_with_adapter_units(
    tx: &mut Transaction<'_>,
    adapter: &mut dyn RouteUnitAdapter,
    expanded: &mut u64,
    batch_limit: u64,
    units: &[UnitSpec],
    recover: bool,
) -> Result<NegotiationStats, Failure> {
    #[cfg(feature = "route-trace")]
    tx.engine.work.enter(
        if recover { "recovery" } else { "initial" },
        None,
        0,
        *expanded,
    );
    let result = solve_with_adapter_units_inner(tx, adapter, expanded, batch_limit, units, recover);
    #[cfg(feature = "route-trace")]
    tx.engine.work.leave(
        *expanded,
        result.as_ref().err().map_or(Status::Complete, |e| e.status),
        if result.is_ok() { "routed" } else { "failed" },
        None,
    );
    result
}

fn solve_with_adapter_units_inner(
    tx: &mut Transaction<'_>,
    adapter: &mut dyn RouteUnitAdapter,
    expanded: &mut u64,
    batch_limit: u64,
    units: &[UnitSpec],
    recover: bool,
) -> Result<NegotiationStats, Failure> {
    let phase = tx.engine.measured_repair.unwrap_or("");
    if units.len() == 1 && matches!(phase, "power-region-search" | "stacked-scanlines") {
        if let RouteUnitId::SingleNet(net) = units[0].id {
            let solve = if phase == "power-region-search" {
                crate::search::sampling::power_scan::solve
            } else {
                crate::search::sampling::signal_scan::solve
            };
            solve(tx.engine, net, expanded, batch_limit)?;
            tx.engine.capture_refill_draft()?;
        }
    }
    let mut spec_by_id: BTreeMap<RouteUnitId, UnitSpec> = BTreeMap::new();
    let mut net_to_unit: BTreeMap<u32, RouteUnitId> = BTreeMap::new();
    let mut original_order: BTreeMap<RouteUnitId, usize> = BTreeMap::new();
    for (idx, u) in units.iter().enumerate() {
        for &net in &u.nets {
            net_to_unit.insert(net, u.id);
        }
        spec_by_id.insert(u.id, u.clone());
        original_order.insert(u.id, idx);
    }

    // On drilled layouts, use one portfolio arm for free-space routing
    // between rows. The normal negotiator must still certify every unit.
    let shared = units.len() > 1 && supports_shared_search(tx.engine);
    let multilayer_grid =
        tx.engine.strategy().bank_skew_first && tx.engine.supports_multilayer_grid();
    let drilled_grid = shared && two_layer_seed(tx.engine);
    let use_grid = units.len() > 1
        && adapter.as_single_ended().is_some()
        && (multilayer_grid || drilled_grid)
        && !tx
            .engine
            .input
            .pads
            .iter()
            .any(|p| p.net != 0 && p.drill.is_none());
    if use_grid && (multilayer_grid || !recover) {
        crate::search::sampled_connections::drill_grid::seed(
            tx.engine,
            units,
            expanded,
            batch_limit,
        )?;
    }
    let mut history = CongestionHistory::with_weight_mul(tx.engine.strategy().history_weight_num);
    let mut rip_counts: BTreeMap<RouteUnitId, u32> = BTreeMap::new();
    let mut failed_history_count: BTreeMap<RouteUnitId, u32> = BTreeMap::new();
    let mut failed_units: Vec<RouteUnitId> = Vec::new();
    let mut stats = NegotiationStats::default();
    let mut routed_rippable_count = 0usize;
    let mut routed_any_count = 0usize;
    let mut pad_counts = BTreeMap::new();
    if shared {
        // Each additional pad of an active net can require another join.
        // This estimate allocates search effort only. Connectivity is checked
        // against every copper component by the regular routing transaction.
        tx.engine.work.search_storage(net_to_unit.len())?;
        let mut distributed = 0;
        let mut joins = 0;
        tx.engine.charge_work(tx.engine.input.pads.len() as u64)?;
        for pad in &tx.engine.input.pads {
            if net_to_unit.contains_key(&pad.net) {
                let count = pad_counts.entry(pad.net).or_insert(0usize);
                joins += usize::from(*count > 0);
                *count += 1;
                distributed += usize::from(*count == 4);
            }
        }
        tx.engine.surface_search_share =
            Some(batch_limit.saturating_sub(*expanded) / joins.max(units.len()) as u64);
        if adapter.as_single_ended().is_some() {
            crate::search::seed_ordered_banks(tx.engine, &units, batch_limit, expanded).map_err(
                |mut error| {
                    error.expanded_states = *expanded;
                    error
                },
            )?;
        }
        if distributed > 1 && adapter.accepts_planar_branches() {
            crate::search::route_shared_footprint_branches(
                tx.engine,
                &units,
                &pad_counts,
                batch_limit,
                expanded,
            )
            .map_err(|mut error| {
                error.expanded_states = *expanded;
                error
            })?;
        }
    }

    if let Some(share) = tx
        .engine
        .surface_search_share
        .filter(|_| (recover || tx.engine.measure_initial) && adapter.as_single_ended().is_some())
    {
        let mut guard = if recover && crate::search::sampled_connections::channel_search(tx.engine)
        {
            crate::search::sampled_connections::reserve(tx.engine, units, expanded, batch_limit)?
        } else {
            BTreeSet::new()
        };
        for unit in units {
            let RouteUnitId::SingleNet(net) = unit.id else {
                continue;
            };
            if !guard.is_empty() {
                tx.engine.work.charge(1 + guard.len().ilog2() as u64)?;
                if guard.remove(&net) {
                    tx.engine.remove_generated_net(net)?;
                }
            }
            let limit = expanded.saturating_add(share).min(batch_limit);
            if limit <= *expanded {
                break;
            }
            let mut trial = TrialBudget::fixed(limit);
            trial.retain_completed_branches = true;
            #[cfg(feature = "route-trace")]
            tx.engine
                .work
                .enter("surface_attempt", Some(unit.id), 0, *expanded);
            let result = tx
                .engine
                .route_net_negotiated_with_budget(net, &mut trial, expanded, &history);
            #[cfg(feature = "route-trace")]
            {
                let status = match &result {
                    Ok(()) => Status::Complete,
                    Err(UnitRouteError::Blocked(_)) => Status::Unroutable,
                    Err(UnitRouteError::Fatal(e)) => e.status,
                };
                tx.engine.work.leave(
                    *expanded,
                    status,
                    if result.is_ok() { "routed" } else { "failed" },
                    None,
                );
            }
            match result {
                Ok(()) | Err(UnitRouteError::Blocked(_)) => {}
                Err(UnitRouteError::Fatal(e))
                    if e.status == Status::BudgetExhausted
                        && limit < batch_limit
                        && *expanded >= limit => {}
                Err(UnitRouteError::Fatal(e)) => return Err(e),
            }
        }
        // In case the last expansion was spent before reaching a reserved net.
        for net in guard {
            tx.engine.remove_generated_net(net)?;
        }
    }
    if recover {
        if tx.engine.input.zones.iter().any(|zone| zone.refillable) {
            crate::search::sampled_connections::solve(tx.engine, units, expanded, batch_limit)?;
        } else {
            // Leave one per-unit work share for ordinary negotiation and its
            // connectivity checks after attempting exchanges in fixed copper.
            let full_work = tx.engine.work.limits().max_work;
            let reserve = tx.engine.work.remaining() / (1 + units.len() as u64);
            tx.engine.work.set_max_work(full_work - reserve);
            let sampled =
                crate::search::sampled_connections::solve(tx.engine, units, expanded, batch_limit);
            tx.engine.work.set_max_work(full_work);
            if let Err(e) = sampled {
                if e.status != Status::WorkExhausted || reserve == 0 {
                    return Err(e);
                }
            }
        }
    } else if tx.engine.measure_initial && adapter.as_single_ended().is_some() {
        crate::search::sampling::solve(tx.engine, units, expanded, batch_limit)?;
    }
    let mut max_ok_unit_exp: u64 = 0;
    let mut no_trial_cap: BTreeSet<RouteUnitId> = BTreeSet::new();
    let mut saw_any_blockers = false;
    let mut saw_truncated_frontier = false;

    // The drilled grid and the recovery sweep can already have connected
    // most units. Share the initial trial allowance among those still open,
    // while visiting every unit. A later exchange can reopen other nets.
    let trial_units = if recover && use_grid && drilled_grid {
        pending_units(tx.engine, adapter, units)?
    } else {
        units.len()
    };
    let mut remaining_units = units.iter().peekable();
    let mut checked_exchange = false;
    while let Some(&u) = remaining_units.peek() {
        tx.engine.charge_work(1).map_err(|mut e| {
            e.expanded_states = *expanded;
            e
        })?;
        let unit_exp_before = *expanded;
        let can_rip_any =
            routed_rippable_count > 0 || (u.priority_tier == 0 && routed_any_count > 0);
        let t_cap = if can_rip_any && !no_trial_cap.contains(&u.id) {
            trial_cap_for_engine(tx.engine, batch_limit, trial_units, max_ok_unit_exp)
        } else {
            None
        };
        let mut proof_allowance = None;
        let can_check = !checked_exchange
            && t_cap.is_some()
            && tx.engine.layer_count() > 2
            && history.is_empty()
            && adapter.as_single_ended().is_some()
            && matches!(u.id, RouteUnitId::SingleNet(n) if pad_counts.get(&n) == Some(&2) && !tx.engine.copper.has_generated_for_net(n));
        // Removing another net cannot invalidate these already inserted branches.
        // Restrict retention to the first attempt on a previously empty requester,
        // so an unsuccessful exchange can restore its exact original copper.
        let retain_branches = can_rip_any
            && adapter.as_single_ended().is_some()
            && matches!(u.id, RouteUnitId::SingleNet(n) if pad_counts.get(&n).is_some_and(|&n| n > 2) && !tx.engine.copper.has_generated_for_net(n));
        let repair = if can_check {
            Some(InitialRepair::Interlayer(&mut proof_allowance))
        } else {
            retain_branches.then_some(InitialRepair::RetainBranches)
        };
        match try_unit_with_cap(
            tx.engine,
            adapter,
            &net_to_unit,
            &spec_by_id,
            u,
            &history,
            batch_limit,
            expanded,
            t_cap,
            &rip_counts,
            None,
            repair,
        ) {
            Ok(()) => {
                max_ok_unit_exp = max_ok_unit_exp.max(expanded.saturating_sub(unit_exp_before));
                stats.initial_routed += 1;
                routed_any_count += 1;
                if u.rippable_by_single {
                    routed_rippable_count += 1;
                }
            }
            Err(TryUnitErr::Fatal(mut e)) => {
                e.expanded_states = *expanded;
                stats.history_cells_peak = history.peak_len();
                stats.history_evictions = history.evictions();
                stats.expanded_states = *expanded;
                tx.engine.set_last_negotiation_stats(Some(stats));
                return Err(if e.status == Status::Unroutable {
                    crate::scoped_routing_failure(e, first_net_of(u.id, &spec_by_id))
                } else {
                    e
                });
            }
            Err(TryUnitErr::Blocked {
                frontier,
                blockers,
                hit_trial_cap,
            }) => {
                saw_truncated_frontier |= frontier.is_truncated();
                stats.initial_failed += 1;
                stats.frontier_probes = stats.frontier_probes.saturating_add(frontier.len() as u64);
                let round_cap =
                    trial_cap_for_engine(tx.engine, batch_limit, units.len(), max_ok_unit_exp);
                let (resolved, top_b) = try_local_ripup_round(
                    tx,
                    adapter,
                    &net_to_unit,
                    &spec_by_id,
                    u,
                    &frontier,
                    blockers,
                    &mut history,
                    &mut rip_counts,
                    &mut stats,
                    batch_limit,
                    expanded,
                    round_cap,
                    hit_trial_cap,
                    proof_allowance,
                    Some(&original_order),
                    &pad_counts,
                    &mut no_trial_cap,
                    &mut max_ok_unit_exp,
                    None,
                )
                .map_err(|mut e| {
                    e.expanded_states = *expanded;
                    stats.history_cells_peak = history.peak_len();
                    stats.history_evictions = history.evictions();
                    stats.expanded_states = *expanded;
                    tx.engine.set_last_negotiation_stats(Some(stats));
                    e
                })?;
                if !resolved
                    && retain_branches
                    && matches!(u.id, RouteUnitId::SingleNet(n) if tx.engine.copper.has_generated_for_net(n))
                {
                    adapter.rip_unit(tx.engine, u.id).map_err(|mut err| {
                        err.expanded_states = *expanded;
                        err
                    })?;
                }
                if resolved {
                    routed_any_count += 1;
                    if u.rippable_by_single {
                        routed_rippable_count += 1;
                    }
                } else if proof_allowance.is_some() {
                    // The trial transaction restored both copper and prices.
                    // Resume ordinary negotiation with its original trial policy.
                    stats.initial_failed -= 1;
                    checked_exchange = true;
                    continue;
                } else if hit_trial_cap
                    && !(tx.engine.strategy().proportional_trial_cap && top_b.is_some())
                {
                    adapter.rip_unit(tx.engine, u.id).map_err(|mut e| {
                        e.expanded_states = *expanded;
                        stats.history_cells_peak = history.peak_len();
                        stats.history_evictions = history.evictions();
                        stats.expanded_states = *expanded;
                        tx.engine.set_last_negotiation_stats(Some(stats));
                        e
                    })?;
                    let retry_before = *expanded;
                    let fallback_cap = if tx.engine.strategy().proportional_trial_cap {
                        round_cap.map(|c| c.saturating_mul(3).max(6_000))
                    } else {
                        None
                    };
                    match try_unit_with_cap(
                        tx.engine,
                        adapter,
                        &net_to_unit,
                        &spec_by_id,
                        u,
                        &history,
                        batch_limit,
                        expanded,
                        fallback_cap,
                        &rip_counts,
                        None,
                        None,
                    ) {
                        Ok(()) => {
                            no_trial_cap.insert(u.id);
                            max_ok_unit_exp =
                                max_ok_unit_exp.max(expanded.saturating_sub(retry_before));
                            routed_any_count += 1;
                            if u.rippable_by_single {
                                routed_rippable_count += 1;
                            }
                        }
                        Err(TryUnitErr::Fatal(mut e)) => {
                            e.expanded_states = *expanded;
                            stats.history_cells_peak = history.peak_len();
                            stats.history_evictions = history.evictions();
                            stats.expanded_states = *expanded;
                            tx.engine.set_last_negotiation_stats(Some(stats));
                            return Err(if e.status == Status::Unroutable {
                                crate::scoped_routing_failure(e, first_net_of(u.id, &spec_by_id))
                            } else {
                                e
                            });
                        }
                        Err(TryUnitErr::Blocked {
                            frontier: full_f,
                            blockers: full_b,
                            ..
                        }) => {
                            saw_truncated_frontier |= full_f.is_truncated();
                            let fb = match full_b {
                                Some(b) => b,
                                None => analyze_blockers(
                                    tx.engine,
                                    u,
                                    &full_f,
                                    adapter,
                                    &spec_by_id,
                                    &rip_counts,
                                )
                                .map_err(|mut e| {
                                    e.expanded_states = *expanded;
                                    stats.history_cells_peak = history.peak_len();
                                    stats.history_evictions = history.evictions();
                                    stats.expanded_states = *expanded;
                                    tx.engine.set_last_negotiation_stats(Some(stats));
                                    e
                                })?,
                            };
                            saw_any_blockers |= !fb.is_empty();
                            *failed_history_count.entry(u.id).or_insert(0) += 1;
                            failed_units.push(u.id);
                        }
                    }
                } else {
                    if hit_trial_cap {
                        adapter.rip_unit(tx.engine, u.id).map_err(|mut e| {
                            e.expanded_states = *expanded;
                            stats.history_cells_peak = history.peak_len();
                            stats.history_evictions = history.evictions();
                            stats.expanded_states = *expanded;
                            tx.engine.set_last_negotiation_stats(Some(stats));
                            e
                        })?;
                        if let Some(ref top) = top_b {
                            if let Some(top_spec) = spec_by_id.get(&top.unit) {
                                history
                                    .stamp_unit_footprint_logged(top_spec, tx.engine, None)
                                    .map_err(|mut e| {
                                        e.expanded_states = *expanded;
                                        stats.history_cells_peak = history.peak_len();
                                        stats.history_evictions = history.evictions();
                                        stats.expanded_states = *expanded;
                                        tx.engine.set_last_negotiation_stats(Some(stats));
                                        e
                                    })?;
                            }
                        }
                    }
                    saw_any_blockers |= top_b.is_some();
                    *failed_history_count.entry(u.id).or_insert(0) += 1;
                    failed_units.push(u.id);
                }
            }
        }
        remaining_units.next();
        checked_exchange = false;
    }

    if failed_units.is_empty() {
        stats.history_cells_peak = history.peak_len();
        stats.history_evictions = history.evictions();
        stats.expanded_states = *expanded;
        tx.engine.set_last_negotiation_stats(Some(stats));
        return Ok(stats);
    }

    let mut first_failed = failed_units[0];
    let mut min_failed_tier = failed_units
        .iter()
        .filter_map(|id| spec_by_id.get(id).map(|s| s.priority_tier))
        .min()
        .unwrap_or(1);
    let can_rip_routed =
        routed_rippable_count > 0 || (min_failed_tier == 0 && routed_any_count > 0);
    if !saw_any_blockers && (!can_rip_routed || !saw_truncated_frontier) {
        stats.history_cells_peak = history.peak_len();
        stats.history_evictions = history.evictions();
        stats.expanded_states = *expanded;
        tx.engine.set_last_negotiation_stats(Some(stats));
        let mut e = failed_units
            .iter()
            .find_map(|&id| adapter.search_limit_failure(id))
            .unwrap_or_else(|| {
                Failure::new(
                    Status::Unroutable,
                    "search frontier exhausted with no rippable generated blockers",
                )
            });
        e.expanded_states = *expanded;
        return Err(crate::scoped_routing_failure(
            e,
            first_net_of(first_failed, &spec_by_id),
        ));
    }

    let mut backlog_passes_used = 0usize;
    if (tx.engine.strategy().tight_global_passes || tx.engine.strategy().proportional_trial_cap)
        && !failed_units.is_empty()
        && failed_units.len().saturating_mul(2) <= units.len()
    {
        backlog_passes_used = run_incremental_backlog_passes(
            tx,
            adapter,
            &net_to_unit,
            &spec_by_id,
            &original_order,
            &pad_counts,
            &mut failed_units,
            &mut failed_history_count,
            &mut history,
            &mut stats,
            batch_limit,
            expanded,
            &mut no_trial_cap,
            &mut max_ok_unit_exp,
        )
        .map_err(|mut e| {
            e.expanded_states = *expanded;
            stats.history_cells_peak = history.peak_len();
            stats.history_evictions = history.evictions();
            stats.expanded_states = *expanded;
            tx.engine.set_last_negotiation_stats(Some(stats));
            e
        })?;
        if failed_units.is_empty() {
            for u in units {
                let complete = adapter.is_unit_complete(tx.engine, u.id).map_err(|mut e| {
                    e.expanded_states = *expanded;
                    stats.history_cells_peak = history.peak_len();
                    stats.history_evictions = history.evictions();
                    stats.expanded_states = *expanded;
                    tx.engine.set_last_negotiation_stats(Some(stats));
                    e
                })?;
                if !complete {
                    failed_units.push(u.id);
                }
            }
            if failed_units.is_empty() {
                stats.history_cells_peak = history.peak_len();
                stats.history_evictions = history.evictions();
                stats.expanded_states = *expanded;
                tx.engine.set_last_negotiation_stats(Some(stats));
                return Ok(stats);
            }
        }
        first_failed = failed_units[0];
        min_failed_tier = failed_units
            .iter()
            .filter_map(|id| spec_by_id.get(id).map(|s| s.priority_tier))
            .min()
            .unwrap_or(1);
    }

    let remaining_global =
        MAX_GLOBAL_PASSES.saturating_sub(backlog_passes_used.min(MAX_GLOBAL_PASSES - 1));
    for pass in 0..remaining_global {
        stats.global_passes = stats.global_passes.saturating_add(1);
        let mut reordered = units.to_vec();
        reordered.sort_by_key(|u| {
            (
                u.priority_tier,
                Reverse(failed_history_count.get(&u.id).copied().unwrap_or(0)),
                original_order[&u.id],
            )
        });
        let mut pass_rip_counts: BTreeMap<RouteUnitId, u32> = BTreeMap::new();
        let pass_res = tx.transaction(|pass_tx| -> Result<(), PassOutcome> {
            for u in units.iter().rev() {
                if u.rippable_by_single || u.priority_tier >= min_failed_tier {
                    adapter
                        .rip_unit(pass_tx.engine, u.id)
                        .map_err(PassOutcome::Fatal)?;
                }
            }
            let mut rippable_routed_in_pass = 0usize;
            let mut routed_any_in_pass = 0usize;
            for u in &reordered {
                pass_tx.engine.charge_work(1).map_err(PassOutcome::Fatal)?;
                let unit_exp_before = *expanded;
                let can_rip_any =
                    rippable_routed_in_pass > 0 || (u.priority_tier == 0 && routed_any_in_pass > 0);
                let t_cap = if can_rip_any && !no_trial_cap.contains(&u.id) {
                    trial_cap_for_engine(pass_tx.engine, batch_limit, units.len(), max_ok_unit_exp)
                } else {
                    None
                };
                match try_unit_with_cap(
                    pass_tx.engine,
                    adapter,
                    &net_to_unit,
                    &spec_by_id,
                    u,
                    &history,
                    batch_limit,
                    expanded,
                    t_cap,
                    &pass_rip_counts,
                    None,
                    None,
                ) {
                    Ok(()) => {
                        max_ok_unit_exp =
                            max_ok_unit_exp.max(expanded.saturating_sub(unit_exp_before));
                        routed_any_in_pass += 1;
                        if u.rippable_by_single {
                            rippable_routed_in_pass += 1;
                        }
                    }
                    Err(TryUnitErr::Fatal(e)) => return Err(PassOutcome::Fatal(e)),
                    Err(TryUnitErr::Blocked {
                        frontier,
                        blockers,
                        hit_trial_cap,
                    }) => {
                        stats.frontier_probes =
                            stats.frontier_probes.saturating_add(frontier.len() as u64);
                        let round_cap = trial_cap_for_engine(
                            pass_tx.engine,
                            batch_limit,
                            units.len(),
                            max_ok_unit_exp,
                        );
                        match try_local_ripup_round(
                            pass_tx,
                            adapter,
                            &net_to_unit,
                            &spec_by_id,
                            u,
                            &frontier,
                            blockers,
                            &mut history,
                            &mut pass_rip_counts,
                            &mut stats,
                            batch_limit,
                            expanded,
                            round_cap,
                            hit_trial_cap,
                            None,
                            None,
                            &pad_counts,
                            &mut no_trial_cap,
                            &mut max_ok_unit_exp,
                            None,
                        ) {
                            Ok((true, _)) => {
                                routed_any_in_pass += 1;
                                if u.rippable_by_single {
                                    rippable_routed_in_pass += 1;
                                }
                            }
                            Ok((false, mut top_b)) => {
                                let mut stamp_f = &frontier;
                                let full_f_holder: BlockedFrontier;
                                let defer_capped_blocker =
                                    pass_tx.engine.strategy().proportional_trial_cap
                                        && top_b.is_some()
                                        && pass + 1 < remaining_global;
                                if hit_trial_cap && !defer_capped_blocker {
                                    pass_tx.engine.charge_work(1).map_err(PassOutcome::Fatal)?;
                                    adapter
                                        .rip_unit(pass_tx.engine, u.id)
                                        .map_err(PassOutcome::Fatal)?;
                                    let retry_before = *expanded;
                                    match try_unit_with_cap(
                                        pass_tx.engine,
                                        adapter,
                                        &net_to_unit,
                                        &spec_by_id,
                                        u,
                                        &history,
                                        batch_limit,
                                        expanded,
                                        None,
                                        &pass_rip_counts,
                                        None,
                                        None,
                                    ) {
                                        Ok(()) => {
                                            no_trial_cap.insert(u.id);
                                            max_ok_unit_exp = max_ok_unit_exp
                                                .max(expanded.saturating_sub(retry_before));
                                            routed_any_in_pass += 1;
                                            if u.rippable_by_single {
                                                rippable_routed_in_pass += 1;
                                            }
                                            continue;
                                        }
                                        Err(TryUnitErr::Fatal(e)) => {
                                            return Err(PassOutcome::Fatal(e));
                                        }
                                        Err(TryUnitErr::Blocked {
                                            frontier: full_f,
                                            blockers: full_b,
                                            ..
                                        }) => {
                                            full_f_holder = full_f;
                                            let fb = match full_b {
                                                Some(b) => b,
                                                None => analyze_blockers(
                                                    pass_tx.engine,
                                                    u,
                                                    &full_f_holder,
                                                    adapter,
                                                    &spec_by_id,
                                                    &pass_rip_counts,
                                                )
                                                .map_err(PassOutcome::Fatal)?,
                                            };
                                            top_b = fb.into_iter().next();
                                            stamp_f = &full_f_holder;
                                        }
                                    }
                                }
                                *failed_history_count.entry(u.id).or_insert(0) += 1;
                                if rippable_routed_in_pass == 0
                                    && !(u.priority_tier == 0 && routed_any_in_pass > 0)
                                    && top_b.is_none()
                                {
                                    return Err(PassOutcome::Unrecoverable(u.id));
                                }
                                if let Some(top) = top_b {
                                    if let Some(top_spec) = spec_by_id.get(&top.unit) {
                                        history
                                            .stamp_unit_footprint_logged(
                                                top_spec,
                                                pass_tx.engine,
                                                None,
                                            )
                                            .map_err(PassOutcome::Fatal)?;
                                    }
                                } else {
                                    history
                                        .stamp_frontier_logged(stamp_f, pass_tx.engine, None)
                                        .map_err(PassOutcome::Fatal)?;
                                }
                                return Err(PassOutcome::Unroutable(u.id));
                            }
                            Err(e) => return Err(PassOutcome::Fatal(e)),
                        }
                    }
                }
            }
            Ok(())
        });
        match pass_res {
            Ok(()) => {
                stats.history_cells_peak = history.peak_len();
                stats.history_evictions = history.evictions();
                stats.expanded_states = *expanded;
                tx.engine.set_last_negotiation_stats(Some(stats));
                return Ok(stats);
            }
            Err(TransactionError::Limit(mut e))
            | Err(TransactionError::Operation(PassOutcome::Fatal(mut e))) => {
                e.expanded_states = *expanded;
                stats.history_cells_peak = history.peak_len();
                stats.history_evictions = history.evictions();
                stats.expanded_states = *expanded;
                tx.engine.set_last_negotiation_stats(Some(stats));
                return Err(e);
            }
            Err(TransactionError::Operation(PassOutcome::Unrecoverable(u_id))) => {
                first_failed = u_id;
                break;
            }
            Err(TransactionError::Operation(PassOutcome::Unroutable(u_id))) => {
                first_failed = u_id;
                if let Some(s) = spec_by_id.get(&u_id) {
                    min_failed_tier = min_failed_tier.min(s.priority_tier);
                }
            }
        }
    }

    stats.history_cells_peak = history.peak_len();
    stats.history_evictions = history.evictions();
    stats.expanded_states = *expanded;
    tx.engine.set_last_negotiation_stats(Some(stats));
    let mut e = adapter
        .search_limit_failure(first_failed)
        .unwrap_or_else(|| {
            Failure::new(
                Status::Unroutable,
                "global negotiation exhausted passes without routing all nets",
            )
        });
    e.expanded_states = *expanded;
    Err(crate::scoped_routing_failure(
        e,
        first_net_of(first_failed, &spec_by_id),
    ))
}

pub fn route_all_negotiated(
    engine: &mut Engine,
    pinned_nets: &BTreeSet<u32>,
    active_nets: Option<&BTreeSet<u32>>,
) -> Result<(), Failure> {
    let mut adapter = SingleEndedAdapter::new(pinned_nets.clone(), active_nets.cloned());
    engine.operation(|tx| {
        let mut expanded = 0u64;
        let _stats = solve_with_adapter(tx, &mut adapter, &mut expanded)?;
        crate::length_rules::check(tx.engine, expanded)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    pub(super) fn test_input() -> Input {
        Input {
            version: 1,
            source_id: "a".repeat(64),
            layer: "F.Cu".into(),
            layers: Vec::new(),
            bounds: Bounds {
                min: [0, 0],
                max: [100, 100],
            },
            rules: Rules {
                width_nm: 2,
                clearance_nm: 1,
                grid_nm: 10,
                edge_clearance_nm: 0,
                hole_clearance_nm: 0,
                same_net_hole_clearance_nm: 4,
                solder_mask_expansion_nm: 0,
                solder_mask_min_width_nm: 0,
                solder_mask_to_copper_clearance_nm: 0,
            },
            nets: vec![Net {
                id: 1,
                name: "N1".into(),
            }],
            pads: vec![
                Pad {
                    id: "10000000-0000-4000-8000-000000000001".into(),
                    net: 1,
                    at: [10, 50],
                    layers: Vec::new(),
                    local_clearance_nm: None,
                    zone_connection: PadZoneConnection::Inherited,
                    thermal_gap_nm: None,
                    thermal_spoke_width_nm: None,
                    thermal_spoke_angle_mdeg: None,
                    orientation_mdeg: 0,
                    shape: Shape::Circle { radius_nm: 2 },
                    drill: None,
                    footprint_ref: None,
                    pad_number: None,
                    fromto_id: None,
                },
                Pad {
                    id: "10000000-0000-4000-8000-000000000002".into(),
                    net: 1,
                    at: [90, 50],
                    layers: Vec::new(),
                    local_clearance_nm: None,
                    zone_connection: PadZoneConnection::Inherited,
                    thermal_gap_nm: None,
                    thermal_spoke_width_nm: None,
                    thermal_spoke_angle_mdeg: None,
                    orientation_mdeg: 0,
                    shape: Shape::Circle { radius_nm: 2 },
                    drill: None,
                    footprint_ref: None,
                    pad_number: None,
                    fromto_id: None,
                },
            ],
            tracks: Vec::new(),
            vias: Vec::new(),
            rule_areas: Vec::new(),
            max_expansions: 10_000,
            limits: Limits::default(),
            holes: Vec::new(),
            board_outline: None,
            graphics: Vec::new(),
            mask_apertures: Vec::new(),
            board_design_settings: None,
            project_rules: None,
            custom_rules: None,
            effective_rules: None,
            zones: Vec::new(),
            components: Vec::new(),
            stackup: Vec::new(),
            routing_options: None,
        }
    }

    #[test]
    fn drill_grid_recovery_counts_only_open_units_for_initial_trials() {
        let mut input = test_input();
        let pair = std::mem::take(&mut input.pads);
        input.nets.clear();
        for net in 1..=9 {
            let y = i64::from(net) * 10;
            input.nets.push(Net {
                id: net,
                name: format!("N{net}"),
            });
            for (index, pad) in pair.iter().enumerate() {
                let mut p = pad.clone();
                p.net = net;
                p.at[1] = y;
                p.id = format!("10000000-0000-4000-8000-{net:011}{index}");
                input.pads.push(p);
            }
            input.tracks.push(Track {
                id: format!("20000000-0000-4000-8000-{net:012}"),
                net,
                layer: "F.Cu".into(),
                width_nm: 2,
                locked: true,
                start: [10, y],
                end: [if net == 9 { 50 } else { 90 }, y],
            });
        }
        let mut engine = Engine::new(input).unwrap();
        let adapter = SingleEndedAdapter::all();
        let units = adapter.units(&engine).unwrap();
        assert_eq!(units.len(), 9);
        assert_eq!(pending_units(&engine, &adapter, &units).unwrap(), 1);
        engine
            .insert_path(
                9,
                crate::search::Path {
                    points: vec![[50, 90], [90, 90]],
                    edges: vec![crate::search::PathEdge::Track {
                        start: [50, 90],
                        end: [90, 90],
                        layer: 0,
                    }],
                    steps: 1,
                },
            )
            .unwrap();
        assert_eq!(pending_units(&engine, &adapter, &units).unwrap(), 0);
    }

    #[test]
    fn path_publication_removes_only_covered_collinear_copper() {
        // A route doubles back over a protected track, then leaves it. The
        // visible ends survive in traversal order at every track inclination.
        for step in [[1, 0], [0, 1], [1, 1], [2, 1], [1, -1], [-2, 1]] {
            let point = |i: i64| [50 + i * step[0], 50 + i * step[1]];
            let mut input = test_input();
            let existing = Track {
                id: "20000000-0000-4000-8000-000000000001".into(),
                net: 1,
                layer: "F.Cu".into(),
                width_nm: 2,
                locked: true,
                start: point(4),
                end: point(-4),
            };
            input.tracks.push(existing.clone());
            let mut engine = Engine::new(input).unwrap();
            let (start, end) = (point(12), point(-12));
            // A parallel segment, a thinner segment and copper on another
            // layer do not cover the proposed track, even at the same bounds.
            let proposal = Track {
                start,
                end,
                ..existing.clone()
            };
            let narrower = Track {
                width_nm: 1,
                ..proposal.clone()
            };
            let backside = Track {
                layer: "B.Cu".into(),
                ..proposal.clone()
            };
            let shift = |p: Point| [p[0] - step[1], p[1] + step[0]];
            let parallel = Track {
                start: shift(start),
                end: shift(end),
                ..proposal.clone()
            };
            let mut batch = crate::centerlines::Batch::new(&engine.copper, &engine.work, 3);
            for t in [narrower, backside, parallel] {
                batch.push(t);
            }
            assert_eq!(
                batch.covered(&proposal).unwrap(),
                vec![(
                    existing.start.min(existing.end),
                    existing.start.max(existing.end)
                )]
            );
            let path = crate::search::Path {
                points: vec![start, end],
                edges: vec![crate::search::PathEdge::Track {
                    start,
                    end,
                    layer: 0,
                }],
                steps: 1,
            };
            engine.insert_path(1, path).unwrap();
            let mut segments: Vec<_> = engine
                .copper
                .generated()
                .map(|t| (t.start, t.end))
                .collect();
            segments.sort_unstable();
            let mut expected = [(start, point(4)), (point(-4), end)];
            expected.sort_unstable();
            assert_eq!(segments, expected, "step {step:?}");
            assert!(engine.copper.tracks().any(|t| t == &existing));
        }
    }

    #[test]
    fn publishing_a_straight_run_preserves_its_copper_at_every_inclination() {
        for dx in [-3, 3] {
            for dy in [-2, 2] {
                let first = [40, 40];
                let joint = [40 + dx, 40 + dy];
                let end = [40 + 3 * dx, 40 + 3 * dy];
                for (last, expected) in [
                    (end, vec![(first, end)]),
                    (
                        [end[0], end[1] + 1],
                        vec![(first, joint), (joint, [end[0], end[1] + 1])],
                    ),
                ] {
                    let mut engine = Engine::new(test_input()).unwrap();
                    let points = vec![first, joint, last];
                    let edges = points
                        .windows(2)
                        .map(|w| crate::search::PathEdge::Track {
                            start: w[0],
                            end: w[1],
                            layer: 0,
                        })
                        .collect();
                    engine
                        .insert_path(
                            1,
                            crate::search::Path {
                                points,
                                edges,
                                steps: 2,
                            },
                        )
                        .unwrap();
                    let saved: Vec<_> = engine
                        .copper
                        .generated()
                        .map(|t| (t.start, t.end))
                        .collect();
                    assert_eq!(saved, expected);
                }
            }
        }
    }

    #[test]
    fn c_m3_03_collinear_uturn_does_not_coalesce_to_zero_length() {
        let mut engine = Engine::new(test_input()).unwrap();
        let uturn = crate::search::Path {
            points: vec![[10, 50], [30, 50], [10, 50]],
            edges: vec![
                crate::search::PathEdge::Track {
                    start: [10, 50],
                    end: [30, 50],
                    layer: 0,
                },
                crate::search::PathEdge::Track {
                    start: [30, 50],
                    end: [10, 50],
                    layer: 0,
                },
            ],
            steps: 2,
        };
        engine
            .transaction(|tx| {
                tx.engine.insert_path(1, uturn).unwrap();
                let tracks: Vec<_> = tx.copper().generated().collect();
                assert_eq!(tracks.len(), 1);
                assert_eq!(tracks[0].start, [10, 50]);
                assert_eq!(tracks[0].end, [30, 50]);
                Ok::<_, Failure>(())
            })
            .unwrap();

        let overshoot_uturn = crate::search::Path {
            points: vec![[20, 50], [40, 50], [10, 50]],
            edges: vec![
                crate::search::PathEdge::Track {
                    start: [20, 50],
                    end: [40, 50],
                    layer: 0,
                },
                crate::search::PathEdge::Track {
                    start: [40, 50],
                    end: [10, 50],
                    layer: 0,
                },
            ],
            steps: 2,
        };
        let mut engine2 = Engine::new(test_input()).unwrap();
        engine2
            .transaction(|tx| {
                tx.engine.insert_path(1, overshoot_uturn).unwrap();
                let tracks: Vec<_> = tx.copper().generated().collect();
                assert_eq!(tracks.len(), 2);
                assert!(tracks.iter().all(|t| t.start != t.end));
                assert!(tracks
                    .iter()
                    .any(|t| t.start == [20, 50] && t.end == [40, 50]));
                assert!(tracks
                    .iter()
                    .any(|t| t.start == [20, 50] && t.end == [10, 50]));
                Ok::<_, Failure>(())
            })
            .unwrap();
    }

    #[test]
    fn congestion_history_bounds_cells_and_evicts_deterministically() {
        let engine = Engine::new(test_input()).unwrap();
        let mut h = CongestionHistory::new();
        assert!(h.is_empty());
        assert_eq!(h.step_penalty(0, [10, 50], [0, 0], 10), 0);
        for i in 0..=(MAX_HISTORY_CELLS as i64) {
            h.add_weight((0, i, 0), if i == 42 { 1 } else { 5 }, &engine)
                .unwrap();
        }
        assert_eq!(h.len(), MAX_HISTORY_CELLS);
        assert_eq!(h.evictions(), 1);
        assert_eq!(h.peak_len(), MAX_HISTORY_CELLS);
        assert!(h.index_consistent());
        // Lowest-weight entry (0, 42, 0) with weight 1 was evicted first.
        assert_eq!(h.step_penalty(0, [420, 0], [0, 0], 10), 0);
        assert_eq!(h.step_penalty(0, [0, 0], [0, 0], 10), 5);
    }

    #[test]
    fn congestion_history_eviction_scales_logarithmically_under_heavy_churn() {
        let mut inp = test_input();
        inp.limits.max_work = 500_000;
        let engine = Engine::new(inp).unwrap();
        let mut h = CongestionHistory::new();
        let t0 = std::time::Instant::now();
        for i in 0..(MAX_HISTORY_CELLS as i64) {
            h.add_weight((0, i, 0), ((i % 7) + 1) as u64, &engine)
                .unwrap();
        }
        assert_eq!(h.len(), MAX_HISTORY_CELLS);
        assert!(h.index_consistent());

        let extra = 25_000i64;
        for i in 0..extra {
            h.add_weight((0, MAX_HISTORY_CELLS as i64 + i, 1), 10, &engine)
                .unwrap();
        }
        let elapsed = t0.elapsed();
        assert_eq!(h.len(), MAX_HISTORY_CELLS);
        assert_eq!(h.evictions(), extra as u64);
        assert!(h.index_consistent());
        assert!(engine.work_used() <= 200_000);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "eviction churn took {elapsed:?}"
        );

        // Verify HistoryCheckpoint rollback restores cells, eviction_index, peak_cells, and evictions.
        let before_evictions = h.evictions();
        let before_peak = h.peak_len();
        let before_sample =
            h.step_penalty(0, [(MAX_HISTORY_CELLS as i64 + 1) * 10, 10], [0, 0], 10);
        let mut ckpt = h.checkpoint();
        for j in 0..100i64 {
            h.add_weight_logged((0, 1_000_000 + j, 2), 12, &engine, Some(&mut ckpt))
                .unwrap();
        }
        assert_eq!(h.evictions(), before_evictions + 100);
        assert!(h.index_consistent());
        h.rollback(ckpt);
        assert!(h.index_consistent());
        assert_eq!(h.len(), MAX_HISTORY_CELLS);
        assert_eq!(h.evictions(), before_evictions);
        assert_eq!(h.peak_len(), before_peak);
        assert_eq!(
            h.step_penalty(0, [(MAX_HISTORY_CELLS as i64 + 1) * 10, 10], [0, 0], 10),
            before_sample
        );
        assert_eq!(h.step_penalty(0, [10_000_000, 20], [0, 0], 10), 0);
    }

    #[test]
    fn c_m3_03_vertical_uturn_and_diagonal_do_not_coalesce_to_zero_length() {
        // Vertical exact U-turn: [50,10] -> [50,30] -> [50,10] coalesces to 1 nonzero track.
        let mut engine1 = Engine::new(test_input()).unwrap();
        let v_uturn = crate::search::Path {
            points: vec![[50, 10], [50, 30], [50, 10]],
            edges: vec![
                crate::search::PathEdge::Track {
                    start: [50, 10],
                    end: [50, 30],
                    layer: 0,
                },
                crate::search::PathEdge::Track {
                    start: [50, 30],
                    end: [50, 10],
                    layer: 0,
                },
            ],
            steps: 2,
        };
        engine1
            .transaction(|tx| {
                tx.engine.insert_path(1, v_uturn).unwrap();
                let tracks: Vec<_> = tx.copper().generated().collect();
                assert_eq!(tracks.len(), 1);
                assert!(tracks.iter().all(|t| t.start != t.end));
                assert_eq!(tracks[0].start, [50, 10]);
                assert_eq!(tracks[0].end, [50, 30]);
                Ok::<_, Failure>(())
            })
            .unwrap();

        // Vertical overshoot U-turn: [50,20] -> [50,40] -> [50,10] -> 2 nonzero tracks.
        let mut engine2 = Engine::new(test_input()).unwrap();
        let v_overshoot = crate::search::Path {
            points: vec![[50, 20], [50, 40], [50, 10]],
            edges: vec![
                crate::search::PathEdge::Track {
                    start: [50, 20],
                    end: [50, 40],
                    layer: 0,
                },
                crate::search::PathEdge::Track {
                    start: [50, 40],
                    end: [50, 10],
                    layer: 0,
                },
            ],
            steps: 2,
        };
        engine2
            .transaction(|tx| {
                tx.engine.insert_path(1, v_overshoot).unwrap();
                let tracks: Vec<_> = tx.copper().generated().collect();
                assert_eq!(tracks.len(), 2);
                assert!(tracks.iter().all(|t| t.start != t.end));
                assert!(tracks
                    .iter()
                    .any(|t| t.start == [50, 20] && t.end == [50, 40]));
                assert!(tracks
                    .iter()
                    .any(|t| t.start == [50, 20] && t.end == [50, 10]));
                Ok::<_, Failure>(())
            })
            .unwrap();

        // Vertical same-direction: [50,10] -> [50,20] -> [50,40] -> 1 coalesced track [50,10] -> [50,40].
        let mut engine3 = Engine::new(test_input()).unwrap();
        let v_same_dir = crate::search::Path {
            points: vec![[50, 10], [50, 20], [50, 40]],
            edges: vec![
                crate::search::PathEdge::Track {
                    start: [50, 10],
                    end: [50, 20],
                    layer: 0,
                },
                crate::search::PathEdge::Track {
                    start: [50, 20],
                    end: [50, 40],
                    layer: 0,
                },
            ],
            steps: 2,
        };
        engine3
            .transaction(|tx| {
                tx.engine.insert_path(1, v_same_dir).unwrap();
                let tracks: Vec<_> = tx.copper().generated().collect();
                assert_eq!(tracks.len(), 1);
                assert_eq!(tracks[0].start, [50, 10]);
                assert_eq!(tracks[0].end, [50, 40]);
                Ok::<_, Failure>(())
            })
            .unwrap();

        // Diagonal U-turn: [10,10] -> [20,20] -> [10,10] -> 0 zero-length tracks.
        let mut engine4 = Engine::new(test_input()).unwrap();
        let diag = crate::search::Path {
            points: vec![[10, 10], [20, 20], [10, 10]],
            edges: vec![
                crate::search::PathEdge::Track {
                    start: [10, 10],
                    end: [20, 20],
                    layer: 0,
                },
                crate::search::PathEdge::Track {
                    start: [20, 20],
                    end: [10, 10],
                    layer: 0,
                },
            ],
            steps: 2,
        };
        engine4
            .transaction(|tx| {
                tx.engine.insert_path(1, diag).unwrap();
                let tracks: Vec<_> = tx.copper().generated().collect();
                assert!(tracks.iter().all(|t| t.start != t.end));
                Ok::<_, Failure>(())
            })
            .unwrap();
    }

    #[test]
    fn blocked_frontier_deduplicates_and_caps_at_limit() {
        let mut f = BlockedFrontier::new();
        assert!(f.is_empty());
        assert!(!f.is_truncated());
        f.push_edge(0, [0, 0], [10, 0]);
        f.push_edge(0, [0, 0], [10, 0]);
        assert_eq!(f.len(), 1);
        assert_eq!(f.total_seen(), 2);
        assert!(!f.is_truncated());
        for i in 1..(MAX_FRONTIER_PROBES as i64 + 50) {
            f.push_edge(0, [i * 10, 0], [i * 10 + 10, 0]);
        }
        assert_eq!(f.len(), MAX_FRONTIER_PROBES);
        assert_eq!(f.total_seen(), (MAX_FRONTIER_PROBES + 51) as u64);
        assert!(f.is_truncated());
    }

    #[test]
    fn full_frontier_preserves_first_occurrences_and_only_truncates_on_a_miss() {
        for generated in [false, true] {
            let cap = if generated {
                MAX_FRONTIER_PROBES
            } else {
                MAX_STATIC_FRONTIER_PROBES
            };
            let probe = |i: usize| BlockedProbe::ViaSite {
                start_layer: 0,
                end_layer: 1,
                at: [-(i as i64), 10],
            };
            let mut f = BlockedFrontier::new();
            let expected: Vec<_> = (0..cap).map(probe).collect();
            for &p in expected.iter().chain(expected.iter().rev()) {
                f.push_probe(p, generated);
            }
            assert_eq!(f.total_seen(), 2 * cap as u64);
            assert!(!f.is_truncated());
            f.push_probe(probe(cap), generated);
            assert!(f.is_truncated());
            f.push_probe(probe(cap + 1), generated);
            f.push_probe(probe(0), !generated);
            f.push_probe(probe(0), !generated);
            let (full, other) = if generated {
                (f.probes(), f.static_probes())
            } else {
                (f.static_probes(), f.probes())
            };
            assert_eq!(full, expected);
            assert_eq!(other, [probe(0)]);
            assert_eq!(f.total_seen(), 2 * cap as u64 + 4);
            assert!(f.is_truncated());
        }
    }

    #[test]
    fn blocked_frontier_retains_generated_probes_after_static_saturation() {
        let mut f = BlockedFrontier::new();
        for i in 0..5000i64 {
            f.push_edge_classified(0, [i * 10, 0], [i * 10 + 10, 0], false);
        }
        assert!(f.is_truncated());
        assert_eq!(f.static_probes().len(), MAX_STATIC_FRONTIER_PROBES);
        assert!(f.probes().is_empty());
        for j in 0..12i64 {
            f.push_edge_classified(0, [j * 10, 100], [j * 10 + 10, 100], true);
        }
        f.push_via_site_classified(0, 1, [50, 100], true);
        assert_eq!(f.probes().len(), 13);
        assert_eq!(f.total_seen(), 5013);
    }

    #[test]
    fn a_remote_congestion_cell_preserves_a_direct_multilayer_join() {
        let mut input = test_input();
        let grid = 250_000;
        input.bounds.max = [24_000_000, 17_000_000];
        input.rules.grid_nm = grid;
        input.rules.width_nm = 250_000;
        input.rules.clearance_nm = 200_000;
        input.layers = vec!["F.Cu".into(), "B.Cu".into()];
        for (pad, x) in input.pads.iter_mut().zip([4_000_000, 20_000_000]) {
            pad.at = [x, 8_000_000];
            pad.shape = Shape::Rect {
                half_size_nm: [400_000, 400_000],
            };
            pad.layers = vec!["F.Cu".into()];
        }
        input.rules.same_net_hole_clearance_nm = 0;
        let mut engine = Engine::new(input).unwrap();
        engine.set_prefer_higher_g(true);
        let join = |engine: &Engine, hist: &CongestionHistory| {
            let groups = engine.components(1).unwrap();
            let mut expanded = 0;
            let path = crate::search::join_components_negotiated(
                engine,
                1,
                &groups[0],
                &groups[1..],
                10_000,
                &mut expanded,
                hist,
                &mut BlockedFrontier::new(),
            )
            .unwrap();
            (path.steps, expanded, path.points)
        };
        let mut history = CongestionHistory::new();
        let baseline = join(&engine, &history);
        history.add_weight((0, 48, 52), 20, &engine).unwrap();
        assert!(baseline.1 <= 4, "{baseline:?}");
        assert_eq!(join(&engine, &history), baseline);
        history.add_weight((0, 48, 32), 20, &engine).unwrap();
        let (cost, _, path) = join(&engine, &history);
        engine.set_prefer_higher_g(false);
        let (unit_edge_cost, _, _) = join(&engine, &history);
        assert_eq!(cost, unit_edge_cost);
        assert!(path.iter().any(|p| p[1] != 8_000_000));
    }

    #[test]
    fn history_column_index_tracks_insertions_and_rollback() {
        let engine = Engine::new(test_input()).unwrap();
        let mut h = CongestionHistory::new();
        for x in 0..32 {
            h.add_weight((0, x, -8), 2, &engine).unwrap();
        }
        let clear =
            |h: &CongestionHistory| h.unpenalized_track(&engine, 0, [10, 20], [45, 20]).unwrap();
        for _ in 0..8 {
            assert!(clear(&h));
        }
        let mut checkpoint = h.checkpoint();
        let key = (0, 3, 2);
        h.add_weight_logged(key, 4, &engine, Some(&mut checkpoint))
            .unwrap();
        for _ in 0..8 {
            assert!(!clear(&h));
        }
        h.rollback(checkpoint);
        assert_eq!(h.effective_weight(key), 0);
        for _ in 0..8 {
            assert!(clear(&h));
        }
        assert!(h.index_consistent());
    }

    #[test]
    fn diagonal_history_only_blocks_cells_the_centerline_can_enter() {
        let engine = Engine::new(test_input()).unwrap();
        let origin = engine.input.bounds.min;
        let pitch = engine.input.rules.grid_nm;
        for (a, b) in [
            ([8, 13], [43, 48]),
            ([8, 47], [43, 12]),
            ([10, 10], [40, 40]),
            ([10, 40], [40, 10]),
            ([8, 30], [43, 30]),
            ([30, 8], [30, 43]),
            ([20, 20], [20, 20]),
        ] {
            for (start, end) in [(a, b), (b, a)] {
                let dx: i64 = end[0] - start[0];
                let dy: i64 = end[1] - start[1];
                let visited: BTreeSet<_> = (0..=dx.abs().max(dy.abs()))
                    .map(|i| {
                        cell_coord(
                            [start[0] + i * dx.signum(), start[1] + i * dy.signum()],
                            origin,
                            pitch,
                        )
                    })
                    .collect();
                for x in 0..=5 {
                    for y in 0..=5 {
                        let mut history = CongestionHistory::new();
                        history.add_weight((0, x, y), 3, &engine).unwrap();
                        assert_eq!(
                            history.unpenalized_track(&engine, 0, start, end).unwrap(),
                            !visited.contains(&(x, y)),
                            "{start:?} to {end:?} in {x},{y}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn congestion_cells_inside_a_terminal_via_span_prevent_its_shortcut() {
        let engine = Engine::new(test_input()).unwrap();
        let mut history = CongestionHistory::new();
        history.add_weight((1, 4, 4), 3, &engine).unwrap();
        let via = crate::search::PlacedViaKey {
            at: [44, 47],
            start_layer: 0,
            end_layer: 3,
            kind: 0,
        };
        assert!(!crate::search::unpenalized_terminal(
            &engine,
            Some(&history),
            &[crate::search::PathEdge::Via(via)]
        )
        .unwrap());
        // The same place on a surface track still has no congestion charge.
        assert!(history
            .unpenalized_track(&engine, 0, [49, 49], [41, 42])
            .unwrap());
        assert!(!history
            .unpenalized_track(&engine, 1, [57, 53], [39, 39])
            .unwrap());
    }

    #[test]
    fn congestion_history_steers_join_components_negotiated_admissibly() {
        let engine = Engine::new(test_input()).unwrap();
        let groups = engine.components(1).unwrap();
        assert_eq!(groups.len(), 2);

        let mut hist = CongestionHistory::new();
        // Heavily penalize the straight y=50 corridor at x=50..=60.
        for x in [40, 50, 60] {
            hist.add_weight((0, x / 10, 5), 20, &engine).unwrap();
        }
        let mut expanded = 0u64;
        let mut frontier = BlockedFrontier::new();
        let path = crate::search::join_components_negotiated(
            &engine,
            1,
            &groups[0],
            &groups[1..],
            10_000,
            &mut expanded,
            &hist,
            &mut frontier,
        )
        .unwrap();
        // Straight path pays 8 steps + 3*20 = 68; detouring via y=40 or y=60 pays 10 steps!
        assert!(
            path.steps <= 12,
            "expected congestion-weighted detour <= 12, got {}",
            path.steps
        );
        assert!(path.points.iter().any(|p| p[1] != 50));
    }
}

#[cfg(test)]
#[path = "negotiate_crossing_tests.rs"]
mod crossing_tests;
