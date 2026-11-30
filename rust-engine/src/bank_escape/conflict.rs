//! Exact integer-geometry pairwise conflict graph and incremental bitset indexing.

use crate::geometry;
use crate::model::{Failure, Point};
use crate::rules::DruItemKind;
use crate::search::{PathEdge, PlacedViaKey};
use crate::Engine;
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BankEdge {
    Track {
        start: Point,
        end: Point,
        layer: u8,
    },
    Via {
        at: Point,
        start_layer: u8,
        end_layer: u8,
    },
}

impl BankEdge {
    pub(crate) fn to_path_edge(self) -> PathEdge {
        match self {
            BankEdge::Track { start, end, layer } => PathEdge::Track { start, end, layer },
            BankEdge::Via {
                at,
                start_layer,
                end_layer,
            } => PathEdge::Via(PlacedViaKey {
                at,
                start_layer,
                end_layer,
                kind: 0,
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CandidateFamily {
    Planar,
    OneVia,
    TwoViaFixed,
    TwoViaRevised,
    OneViaRevised,
    PlanarRevised,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidatePath {
    pub net: u32,
    pub edges: Vec<BankEdge>,
    pub via_count: u8,
    pub length_nm: u64,
    pub family: CandidateFamily,
}

#[derive(Clone, Copy, Debug)]
struct Aabb2 {
    lo: Point,
    hi: Point,
}

impl Aabb2 {
    fn from_points(pts: impl IntoIterator<Item = Point>) -> Option<Self> {
        let mut lo = [i64::MAX, i64::MAX];
        let mut hi = [i64::MIN, i64::MIN];
        let mut any = false;
        for p in pts {
            any = true;
            lo[0] = lo[0].min(p[0]);
            lo[1] = lo[1].min(p[1]);
            hi[0] = hi[0].max(p[0]);
            hi[1] = hi[1].max(p[1]);
        }
        any.then_some(Self { lo, hi })
    }

    fn union_opt(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (None, x) | (x, None) => x,
            (Some(x), Some(y)) => Some(Self {
                lo: [x.lo[0].min(y.lo[0]), x.lo[1].min(y.lo[1])],
                hi: [x.hi[0].max(y.hi[0]), x.hi[1].max(y.hi[1])],
            }),
        }
    }

    #[inline]
    fn overlaps_with_margin(&self, other: &Self, margin: i64) -> bool {
        self.lo[0] <= other.hi[0] + margin
            && self.hi[0] + margin >= other.lo[0]
            && self.lo[1] <= other.hi[1] + margin
            && self.hi[1] + margin >= other.lo[1]
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledCandidate {
    pub net_idx: usize,
    pub path: CandidatePath,
    pub segs: [Vec<(Point, Point)>; 2],
    pub vias: Vec<Point>,
    layer_aabb: [Option<Aabb2>; 2],
    via_aabb: Option<Aabb2>,
    total_aabb: Option<Aabb2>,
}

impl CompiledCandidate {
    pub(crate) fn new(net_idx: usize, path: CandidatePath) -> Self {
        let mut segs: [Vec<(Point, Point)>; 2] = [Vec::new(), Vec::new()];
        let mut vias = Vec::new();
        for &e in &path.edges {
            match e {
                BankEdge::Track { start, end, layer } => {
                    if (layer as usize) < 2 && start != end {
                        segs[layer as usize].push((start, end));
                    }
                }
                BankEdge::Via { at, .. } => {
                    vias.push(at);
                }
            }
        }
        let layer_aabb = [
            Aabb2::from_points(segs[0].iter().flat_map(|&(a, b)| [a, b])),
            Aabb2::from_points(segs[1].iter().flat_map(|&(a, b)| [a, b])),
        ];
        let via_aabb = Aabb2::from_points(vias.iter().copied());
        let total_aabb = Aabb2::union_opt(Aabb2::union_opt(layer_aabb[0], layer_aabb[1]), via_aabb);
        Self {
            net_idx,
            path,
            segs,
            vias,
            layer_aabb,
            via_aabb,
            total_aabb,
        }
    }

    #[inline]
    pub(crate) fn cost_key(&self) -> (u8, u64) {
        (self.path.via_count, self.path.length_nm)
    }
}

#[derive(Clone, Copy, Debug)]
struct NetGeomDims {
    w: [i64; 2],
    via_d: i64,
    via_drill: i64,
}

#[derive(Clone, Copy, Debug)]
struct PairGap2 {
    tt: [i128; 2],
    tv_ab: [i128; 2],
    tv_ba: [i128; 2],
    vv: i128,
    max_margin: i64,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LayerConflict {
    pub layer0: bool,
    pub layer1: bool,
    pub via_via: bool,
}

impl LayerConflict {
    #[inline]
    pub(crate) fn any(self) -> bool {
        self.layer0 || self.layer1 || self.via_via
    }
}

pub(crate) struct ConflictGraph {
    pub nets: Vec<u32>,
    pair_gaps: Vec<PairGap2>,
    global_max_margin: i64,
    pub candidates: Vec<CompiledCandidate>,
    pub by_net: Vec<Vec<usize>>,
    words: usize,
    /// Flat row-major matrix: `adj[cand * words .. (cand + 1) * words]`.
    adj: Vec<u64>,
}

impl ConflictGraph {
    pub(crate) fn new(engine: &Engine, nets: Vec<u32>) -> Result<Self, Failure> {
        let n = nets.len();
        let all_layers = engine.all_layers_slice();
        let l0 = engine.layer_name(0);
        let l1 = engine.layer_name(1);
        let l0_s = &all_layers[0..=0];
        let l1_s = &all_layers[1..=1];

        let mut net_dims = Vec::with_capacity(n);
        for &net in &nets {
            engine.work.charge(1)?;
            let w0 = engine.effective_rules.track_width_for(net, l0)?;
            let w1 = engine.effective_rules.track_width_for(net, l1)?;
            let (via_d, via_drill) = engine
                .effective_rules
                .via_dims_for(net, false, all_layers)?;
            net_dims.push(NetGeomDims {
                w: [w0, w1],
                via_d,
                via_drill,
            });
        }

        let mut pair_gaps = vec![
            PairGap2 {
                tt: [0; 2],
                tv_ab: [0; 2],
                tv_ba: [0; 2],
                vv: 0,
                max_margin: 0,
            };
            n * n
        ];
        for i in 0..n {
            for j in (i + 1)..n {
                engine.work.charge(1)?;
                let ni = nets[i];
                let nj = nets[j];
                let di = net_dims[i];
                let dj = net_dims[j];
                let tt0 = i128::from(di.w[0])
                    + i128::from(dj.w[0])
                    + 2 * i128::from(engine.effective_rules.pair_clearance(
                        ni,
                        DruItemKind::Track,
                        nj,
                        DruItemKind::Track,
                        l0,
                        None,
                    ));
                let tt1 = i128::from(di.w[1])
                    + i128::from(dj.w[1])
                    + 2 * i128::from(engine.effective_rules.pair_clearance(
                        ni,
                        DruItemKind::Track,
                        nj,
                        DruItemKind::Track,
                        l1,
                        None,
                    ));
                let tv_gap =
                    |nt: u32, wt: i64, ls: &[String], ln: &str, nv: u32, dv: NetGeomDims| {
                        let c_cu = engine.effective_rules.pair_clearance_on_layer(
                            (nt, DruItemKind::Track, ls),
                            (nv, DruItemKind::Via, all_layers),
                            ln,
                            None,
                        );
                        let c_h = engine.effective_rules.pair_hole_clearance(
                            nt,
                            DruItemKind::Track,
                            ls,
                            nv,
                            DruItemKind::Via,
                            all_layers,
                        );
                        let g_cu = i128::from(wt) + i128::from(dv.via_d) + 2 * i128::from(c_cu);
                        let g_h = i128::from(wt) + i128::from(dv.via_drill) + 2 * i128::from(c_h);
                        g_cu.max(g_h)
                    };
                let tv_ab = [
                    tv_gap(ni, di.w[0], l0_s, l0, nj, dj),
                    tv_gap(ni, di.w[1], l1_s, l1, nj, dj),
                ];
                let tv_ba = [
                    tv_gap(nj, dj.w[0], l0_s, l0, ni, di),
                    tv_gap(nj, dj.w[1], l1_s, l1, ni, di),
                ];
                let vv_cu0 = i128::from(di.via_d)
                    + i128::from(dj.via_d)
                    + 2 * i128::from(engine.effective_rules.pair_clearance_on_layer(
                        (ni, DruItemKind::Via, all_layers),
                        (nj, DruItemKind::Via, all_layers),
                        l0,
                        None,
                    ));
                let vv_cu1 = i128::from(di.via_d)
                    + i128::from(dj.via_d)
                    + 2 * i128::from(engine.effective_rules.pair_clearance_on_layer(
                        (ni, DruItemKind::Via, all_layers),
                        (nj, DruItemKind::Via, all_layers),
                        l1,
                        None,
                    ));
                let h2h = engine.effective_rules.pair_hole_to_hole(
                    ni,
                    DruItemKind::Via,
                    all_layers,
                    nj,
                    DruItemKind::Via,
                    all_layers,
                );
                let vv_h2h =
                    i128::from(di.via_drill) + i128::from(dj.via_drill) + 2 * i128::from(h2h);
                let vh1 = engine.effective_rules.pair_hole_clearance(
                    ni,
                    DruItemKind::Via,
                    all_layers,
                    nj,
                    DruItemKind::Via,
                    all_layers,
                );
                let vh2 = engine.effective_rules.pair_hole_clearance(
                    nj,
                    DruItemKind::Via,
                    all_layers,
                    ni,
                    DruItemKind::Via,
                    all_layers,
                );
                let vv_vh = (i128::from(di.via_d) + i128::from(dj.via_drill) + 2 * i128::from(vh1))
                    .max(i128::from(dj.via_d) + i128::from(di.via_drill) + 2 * i128::from(vh2));
                let vv = vv_cu0.max(vv_cu1).max(vv_h2h).max(vv_vh);
                let max_gap2 = tt0
                    .max(tt1)
                    .max(tv_ab[0])
                    .max(tv_ab[1])
                    .max(tv_ba[0])
                    .max(tv_ba[1])
                    .max(vv);
                let max_margin = ((max_gap2 + 1) / 2) as i64;
                pair_gaps[i * n + j] = PairGap2 {
                    tt: [tt0, tt1],
                    tv_ab,
                    tv_ba,
                    vv,
                    max_margin,
                };
                pair_gaps[j * n + i] = PairGap2 {
                    tt: [tt0, tt1],
                    tv_ab: tv_ba,
                    tv_ba: tv_ab,
                    vv,
                    max_margin,
                };
            }
        }

        let global_max_margin = pair_gaps.iter().map(|g| g.max_margin).max().unwrap_or(0);

        Ok(Self {
            nets,
            pair_gaps,
            global_max_margin,
            candidates: Vec::new(),
            by_net: vec![Vec::new(); n],
            words: 0,
            adj: Vec::new(),
        })
    }

    #[inline]
    pub(crate) fn words(&self) -> usize {
        self.words
    }

    #[inline]
    pub(crate) fn row(&self, cand: usize) -> &[u64] {
        let start = cand * self.words;
        &self.adj[start..start + self.words]
    }

    #[inline]
    fn set_conflict(&mut self, a: usize, b: usize) {
        let w = self.words;
        self.adj[a * w + (b >> 6)] |= 1u64 << (b & 63);
        self.adj[b * w + (a >> 6)] |= 1u64 << (a & 63);
    }

    pub(crate) fn measure_conflict(
        &self,
        a: &CompiledCandidate,
        b: &CompiledCandidate,
    ) -> LayerConflict {
        if a.net_idx == b.net_idx {
            return LayerConflict::default();
        }
        let n = self.nets.len();
        let gap = &self.pair_gaps[a.net_idx * n + b.net_idx];
        let mut out = LayerConflict::default();

        if let (Some(va), Some(vb)) = (a.via_aabb, b.via_aabb) {
            if va.overlaps_with_margin(&vb, gap.max_margin) {
                'vv: for &pa in &a.vias {
                    for &pb in &b.vias {
                        if geometry::point_near_segment(pa, pb, pb, gap.vv, false) {
                            out.via_via = true;
                            break 'vv;
                        }
                    }
                }
            }
        }

        for layer in 0..2 {
            let mut hit = false;
            if let (Some(aa), Some(ab)) = (a.layer_aabb[layer], b.layer_aabb[layer]) {
                if aa.overlaps_with_margin(&ab, gap.max_margin) {
                    'tt: for &(s1, e1) in &a.segs[layer] {
                        for &(s2, e2) in &b.segs[layer] {
                            if geometry::segments_near(s1, e1, s2, e2, gap.tt[layer], false) {
                                hit = true;
                                break 'tt;
                            }
                        }
                    }
                }
            }
            if !hit {
                if let (Some(aa), Some(vb)) = (a.layer_aabb[layer], b.via_aabb) {
                    if aa.overlaps_with_margin(&vb, gap.max_margin) {
                        'tv1: for &(s1, e1) in &a.segs[layer] {
                            for &pv in &b.vias {
                                if geometry::point_near_segment(pv, s1, e1, gap.tv_ab[layer], false)
                                {
                                    hit = true;
                                    break 'tv1;
                                }
                            }
                        }
                    }
                }
            }
            if !hit {
                if let (Some(va), Some(ab)) = (a.via_aabb, b.layer_aabb[layer]) {
                    if va.overlaps_with_margin(&ab, gap.max_margin) {
                        'tv2: for &pv in &a.vias {
                            for &(s2, e2) in &b.segs[layer] {
                                if geometry::point_near_segment(pv, s2, e2, gap.tv_ba[layer], false)
                                {
                                    hit = true;
                                    break 'tv2;
                                }
                            }
                        }
                    }
                }
            }
            if layer == 0 {
                out.layer0 = hit;
            } else {
                out.layer1 = hit;
            }
        }

        out
    }

    #[inline]
    fn fast_conflicts(&self, a: &CompiledCandidate, b: &CompiledCandidate) -> bool {
        if a.net_idx == b.net_idx {
            return false;
        }
        let n = self.nets.len();
        let gap = &self.pair_gaps[a.net_idx * n + b.net_idx];

        if let (Some(va), Some(vb)) = (a.via_aabb, b.via_aabb) {
            if va.overlaps_with_margin(&vb, gap.max_margin) {
                for &pa in &a.vias {
                    for &pb in &b.vias {
                        if geometry::point_near_segment(pa, pb, pb, gap.vv, false) {
                            return true;
                        }
                    }
                }
            }
        }
        for layer in 0..2 {
            if let (Some(aa), Some(ab)) = (a.layer_aabb[layer], b.layer_aabb[layer]) {
                if aa.overlaps_with_margin(&ab, gap.max_margin) {
                    for &(s1, e1) in &a.segs[layer] {
                        for &(s2, e2) in &b.segs[layer] {
                            if geometry::segments_near(s1, e1, s2, e2, gap.tt[layer], false) {
                                return true;
                            }
                        }
                    }
                }
            }
            if let (Some(aa), Some(vb)) = (a.layer_aabb[layer], b.via_aabb) {
                if aa.overlaps_with_margin(&vb, gap.max_margin) {
                    for &(s1, e1) in &a.segs[layer] {
                        for &pv in &b.vias {
                            if geometry::point_near_segment(pv, s1, e1, gap.tv_ab[layer], false) {
                                return true;
                            }
                        }
                    }
                }
            }
            if let (Some(va), Some(ab)) = (a.via_aabb, b.layer_aabb[layer]) {
                if va.overlaps_with_margin(&ab, gap.max_margin) {
                    for &pv in &a.vias {
                        for &(s2, e2) in &b.segs[layer] {
                            if geometry::point_near_segment(pv, s2, e2, gap.tv_ba[layer], false) {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        false
    }

    /// Count exact conflicts of a candidate (not yet in the graph) against currently placed nets.
    pub(crate) fn conflict_count_against_chosen(
        &self,
        engine: &Engine,
        cand: &CompiledCandidate,
        chosen: &BTreeMap<usize, usize>,
        exclude_net_idx: usize,
    ) -> Result<usize, Failure> {
        let mut count = 0usize;
        for (&placed_net_idx, &placed_cand_idx) in chosen {
            if placed_net_idx == exclude_net_idx {
                continue;
            }
            engine.work.charge(1)?;
            if self.fast_conflicts(cand, &self.candidates[placed_cand_idx]) {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Incrementally append new candidates and compute exact pairwise conflicts via a
    /// sweep-line AABB filter against all existing and newly added candidates from other nets.
    pub(crate) fn add_candidates(
        &mut self,
        engine: &Engine,
        new_cands: Vec<CompiledCandidate>,
    ) -> Result<(), Failure> {
        if new_cands.is_empty() {
            return Ok(());
        }
        let old_len = self.candidates.len();
        let new_len = old_len + new_cands.len();
        let new_words = (new_len + 63) / 64;
        engine.work.search_storage(new_len * new_words)?;

        if new_words > self.words {
            let mut next_adj = vec![0u64; new_len * new_words];
            for i in 0..old_len {
                let src = &self.adj[i * self.words..(i + 1) * self.words];
                next_adj[i * new_words..i * new_words + self.words].copy_from_slice(src);
            }
            self.adj = next_adj;
            self.words = new_words;
        } else {
            self.adj.resize(new_len * self.words, 0);
        }

        for cand in new_cands {
            let idx = self.candidates.len();
            self.by_net[cand.net_idx].push(idx);
            self.candidates.push(cand);
        }

        // Sweep-line along axis 0 (`x`) with axis-1 (`y`) overlap rejection.
        let mut order: Vec<(i64, i64, i64, i64, usize)> = Vec::with_capacity(new_len);
        for (idx, c) in self.candidates.iter().enumerate() {
            if let Some(bb) = c.total_aabb {
                order.push((bb.lo[0], bb.hi[0], bb.lo[1], bb.hi[1], idx));
            }
        }
        let log_n = (order.len().max(1).next_power_of_two().ilog2() as u64).max(1);
        engine.work.charge((order.len() as u64) * log_n)?;
        order.sort_unstable_by_key(|&(x0, x1, _, _, idx)| (x0, x1, idx));

        let margin = self.global_max_margin;
        let mut edges_to_set = Vec::new();
        for a_pos in 0..order.len() {
            let (_, ax1, ay0, ay1, ai) = order[a_pos];
            let x_stop = ax1.saturating_add(margin);
            let a_is_new = ai >= old_len;
            let a_net = self.candidates[ai].net_idx;
            for &(bx0, _, by0, by1, bi) in &order[a_pos + 1..] {
                if bx0 > x_stop {
                    break;
                }
                if !a_is_new && bi < old_len {
                    continue;
                }
                if ay0 > by1.saturating_add(margin) || by0 > ay1.saturating_add(margin) {
                    continue;
                }
                if a_net == self.candidates[bi].net_idx {
                    continue;
                }
                engine.work.charge(1)?;
                if self.fast_conflicts(&self.candidates[ai], &self.candidates[bi]) {
                    edges_to_set.push((ai, bi));
                }
            }
        }
        for (i, j) in edges_to_set {
            self.set_conflict(i, j);
        }
        Ok(())
    }

    /// Collapse candidates with identical conflict rows per net, keeping the lowest-cost
    /// representative. Preserves exact solvability for the current candidate pool.
    pub(crate) fn dedup_active_domains(&self, engine: &Engine) -> Result<Vec<Vec<usize>>, Failure> {
        let mut out = Vec::with_capacity(self.by_net.len());
        for domain in &self.by_net {
            let mut best_by_sig: HashMap<&[u64], usize> = HashMap::with_capacity(domain.len());
            for &idx in domain {
                engine.work.charge(1)?;
                let sig = self.row(idx);
                let cost = self.candidates[idx].cost_key();
                match best_by_sig.get(sig) {
                    Some(&prev) if self.candidates[prev].cost_key() <= cost => {}
                    _ => {
                        best_by_sig.insert(sig, idx);
                    }
                }
            }
            let mut kept: Vec<usize> = best_by_sig.into_values().collect();
            kept.sort_unstable_by_key(|&idx| (self.candidates[idx].cost_key(), idx));
            out.push(kept);
        }
        Ok(out)
    }

    #[inline]
    pub(crate) fn conflicts_with_mask(&self, cand: usize, mask: &[u64]) -> u32 {
        let row = self.row(cand);
        let mut count = 0u32;
        for (a, b) in row.iter().zip(mask.iter()) {
            count += (a & b).count_ones();
        }
        count
    }

    pub(crate) fn conflicting_indices(&self, cand: usize, mask: &[u64], out: &mut Vec<usize>) {
        out.clear();
        let row = self.row(cand);
        for (wi, (&a, &b)) in row.iter().zip(mask.iter()).enumerate() {
            let mut bits = a & b;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                out.push((wi << 6) + tz);
                bits &= bits - 1;
            }
        }
    }

    pub(crate) fn is_conflict_free_selection(&self, chosen: &BTreeMap<usize, usize>) -> bool {
        let vals: Vec<usize> = chosen.values().copied().collect();
        for (idx, &a) in vals.iter().enumerate() {
            let row = self.row(a);
            for &b in &vals[idx + 1..] {
                if (row[b >> 6] & (1u64 << (b & 63))) != 0 {
                    return false;
                }
            }
        }
        true
    }
}
