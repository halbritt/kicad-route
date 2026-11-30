//! Deterministic, work-counted joint selection over exact bitset conflict graphs.

use super::conflict::ConflictGraph;
use crate::model::Failure;
use crate::Engine;
use std::cmp::Reverse;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug)]
pub(crate) struct SelectParams {
    pub beam_width: usize,
    pub lns_iterations: usize,
    pub backtrack_nodes: usize,
    pub work_deadline: u64,
}

#[inline]
fn set_bit(bits: &mut [u64], idx: usize) {
    bits[idx >> 6] |= 1u64 << (idx & 63);
}

#[inline]
fn clear_bit(bits: &mut [u64], idx: usize) {
    bits[idx >> 6] &= !(1u64 << (idx & 63));
}

#[inline]
fn popcount_and(a: &[u64], b: &[u64]) -> u32 {
    let mut s = 0u32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        s += (x & y).count_ones();
    }
    s
}

fn sel_cost(graph: &ConflictGraph, sel: &[usize]) -> (u64, u64) {
    let mut vias = 0u64;
    let mut len = 0u64;
    for &c in sel {
        let (v, l) = graph.candidates[c].cost_key();
        vias += u64::from(v);
        len = len.saturating_add(l);
    }
    (vias, len)
}

fn is_better_sel(graph: &ConflictGraph, cand: &[usize], best: &[usize]) -> bool {
    if cand.len() != best.len() {
        return cand.len() > best.len();
    }
    let cc = sel_cost(graph, cand);
    let bc = sel_cost(graph, best);
    if cc != bc {
        return cc < bc;
    }
    cand < best
}

fn total_cost(graph: &ConflictGraph, sel: &BTreeMap<usize, usize>) -> (u64, u64) {
    let mut vias = 0u64;
    let mut len = 0u64;
    for &c in sel.values() {
        let (v, l) = graph.candidates[c].cost_key();
        vias += u64::from(v);
        len = len.saturating_add(l);
    }
    (vias, len)
}

fn is_better(
    graph: &ConflictGraph,
    cand: &BTreeMap<usize, usize>,
    best: &BTreeMap<usize, usize>,
) -> bool {
    if cand.len() != best.len() {
        return cand.len() > best.len();
    }
    let cc = total_cost(graph, cand);
    let bc = total_cost(graph, best);
    if cc != bc {
        return cc < bc;
    }
    cand < best
}

fn build_net_masks(words: usize, domains: &[Vec<usize>]) -> Vec<Vec<u64>> {
    let mut masks = vec![vec![0u64; words]; domains.len()];
    for (ni, dom) in domains.iter().enumerate() {
        for &c in dom {
            set_bit(&mut masks[ni], c);
        }
    }
    masks
}

fn collect_bits_and(a: &[u64], b: &[u64], out: &mut Vec<usize>) {
    out.clear();
    for (wi, (&x, &y)) in a.iter().zip(b.iter()).enumerate() {
        let mut v = x & y;
        while v != 0 {
            let tz = v.trailing_zeros() as usize;
            out.push((wi << 6) + tz);
            v &= v - 1;
        }
    }
}

/// Stage 1: bounded exact MRV backtracking when every net has >= 1 candidate.
fn exact_mrv_search(
    engine: &Engine,
    graph: &ConflictGraph,
    net_masks: &[Vec<u64>],
    rem: &mut [u64],
    assigned: &mut [Option<usize>],
    nodes_left: &mut usize,
    work_deadline: u64,
) -> Result<bool, Failure> {
    if *nodes_left == 0 || engine.work.used() >= work_deadline {
        return Ok(false);
    }
    *nodes_left -= 1;
    engine.work.charge(1)?;

    // Pick unassigned net with smallest remaining domain (MRV).
    let mut best_net = None;
    let mut best_cnt = u32::MAX;
    for (ni, slot) in assigned.iter().enumerate() {
        if slot.is_some() {
            continue;
        }
        let cnt = popcount_and(rem, &net_masks[ni]);
        if cnt == 0 {
            return Ok(false);
        }
        if cnt < best_cnt {
            best_cnt = cnt;
            best_net = Some(ni);
            if cnt == 1 {
                break;
            }
        }
    }
    let Some(ni) = best_net else {
        return Ok(true);
    };

    let mut opts = Vec::new();
    collect_bits_and(rem, &net_masks[ni], &mut opts);
    // Least-constraining value ordering: prefer candidates eliminating fewest remaining options.
    opts.sort_by_key(|&c| {
        let elim = popcount_and(rem, graph.row(c));
        (elim, graph.candidates[c].cost_key(), c)
    });

    let words = graph.words();
    let mut next_rem = vec![0u64; words];
    for &c in &opts {
        if *nodes_left == 0 || engine.work.used() >= work_deadline {
            return Ok(false);
        }
        let crow = graph.row(c);
        let nmask = &net_masks[ni];
        for w in 0..words {
            next_rem[w] = rem[w] & !crow[w] & !nmask[w];
        }
        assigned[ni] = Some(c);
        if exact_mrv_search(
            engine,
            graph,
            net_masks,
            &mut next_rem,
            assigned,
            nodes_left,
            work_deadline,
        )? {
            return Ok(true);
        }
        assigned[ni] = None;
    }
    Ok(false)
}

/// Stage 2: bounded conflict-domain beam search with global bitset propagation.
fn beam_search(
    engine: &Engine,
    graph: &ConflictGraph,
    domains: &[Vec<usize>],
    net_masks: &[Vec<u64>],
    beam_width: usize,
    work_deadline: u64,
) -> Result<BTreeMap<usize, usize>, Failure> {
    let n = domains.len();
    let words = graph.words();
    let mut init_rem = vec![0u64; words];
    for dom in domains {
        for &c in dom {
            set_bit(&mut init_rem, c);
        }
    }

    let mut beam: Vec<(Vec<u64>, Vec<usize>)> = vec![(init_rem, Vec::new())];
    let mut best_vec: Vec<usize> = Vec::new();
    let mut opts = Vec::new();

    for _step in 0..n {
        if beam.is_empty() || engine.work.used() >= work_deadline {
            break;
        }
        // Use deterministic BTreeMap (no RandomState HashMap) and canonical selection tie-breaking.
        let mut next_states: BTreeMap<Vec<u64>, Vec<usize>> = BTreeMap::new();
        for (rem, sel) in &beam {
            if engine.work.used() >= work_deadline {
                break;
            }
            // Pick active net with smallest non-zero remaining domain.
            let mut pick_net = None;
            let mut pick_cnt = u32::MAX;
            for (ni, nmask) in net_masks.iter().enumerate() {
                let cnt = popcount_and(rem, nmask);
                if cnt > 0 && cnt < pick_cnt {
                    pick_cnt = cnt;
                    pick_net = Some(ni);
                    if cnt == 1 {
                        break;
                    }
                }
            }
            let Some(ni) = pick_net else {
                continue;
            };
            collect_bits_and(rem, &net_masks[ni], &mut opts);
            // Keep branching bounded by prioritizing least-constraining candidates.
            if opts.len() > 28 {
                opts.sort_by_key(|&c| {
                    let elim = popcount_and(rem, graph.row(c));
                    (elim, graph.candidates[c].cost_key(), c)
                });
                opts.truncate(28);
            }
            let nmask = &net_masks[ni];

            // Branch on each legal candidate for `ni`, plus skipping `ni`.
            for &c in &opts {
                engine.work.charge(1)?;
                let crow = graph.row(c);
                let mut next_rem = vec![0u64; words];
                for w in 0..words {
                    next_rem[w] = rem[w] & !crow[w] & !nmask[w];
                }
                let mut next_sel = Vec::with_capacity(sel.len() + 1);
                next_sel.extend_from_slice(sel);
                next_sel.push(c);
                if is_better_sel(graph, &next_sel, &best_vec) {
                    best_vec = next_sel.clone();
                }
                let replace = match next_states.get(&next_rem) {
                    None => true,
                    Some(old) => is_better_sel(graph, &next_sel, old),
                };
                if replace {
                    next_states.insert(next_rem, next_sel);
                }
            }
            // Skip branch (allows partial assignments when full placement is infeasible).
            if pick_cnt > 0 {
                engine.work.charge(1)?;
                let mut skip_rem = vec![0u64; words];
                for w in 0..words {
                    skip_rem[w] = rem[w] & !nmask[w];
                }
                let replace = match next_states.get(&skip_rem) {
                    None => true,
                    Some(old) => is_better_sel(graph, sel, old),
                };
                if replace {
                    next_states.insert(skip_rem, sel.clone());
                }
            }
        }

        if next_states.is_empty() {
            break;
        }
        // Strict total survivor order:
        // 1. optimistic total placed (`sel.len() + alive`), higher is better
        // 2. bounded domain slack (`sum(cnt.min(12))`), higher is better
        // 3. concrete placed count (`sel.len()`), higher is better
        // 4. tightest remaining domain (`min_alive`), higher is better (fewer forced bottlenecks)
        // 5. total remaining options across unassigned nets (`total_remaining`), higher is better
        // 6. copper/via cost (`sel_cost`), lower is better
        // 7. canonical candidate list `sel`, then unique `rem` bitmask (strict total tie-break)
        let mut scored: Vec<(
            (
                Reverse<usize>,
                Reverse<u32>,
                Reverse<usize>,
                Reverse<u32>,
                Reverse<u32>,
                (u64, u64),
            ),
            Vec<usize>,
            Vec<u64>,
        )> = next_states
            .into_iter()
            .map(|(rem, sel)| {
                let mut alive = 0usize;
                let mut slack = 0u32;
                let mut min_alive = u32::MAX;
                let mut total_remaining = 0u32;
                for nmask in net_masks {
                    let cnt = popcount_and(&rem, nmask);
                    if cnt > 0 {
                        alive += 1;
                        slack += cnt.min(12);
                        min_alive = min_alive.min(cnt);
                        total_remaining = total_remaining.saturating_add(cnt);
                    }
                }
                if alive == 0 {
                    min_alive = 0;
                }
                let cost = sel_cost(graph, &sel);
                (
                    (
                        Reverse(sel.len() + alive),
                        Reverse(slack),
                        Reverse(sel.len()),
                        Reverse(min_alive),
                        Reverse(total_remaining),
                        cost,
                    ),
                    sel,
                    rem,
                )
            })
            .collect();
        scored.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        scored.truncate(beam_width);
        beam = scored.into_iter().map(|(_, sel, rem)| (rem, sel)).collect();
    }

    let mut out = BTreeMap::new();
    for c in best_vec {
        out.insert(graph.candidates[c].net_idx, c);
    }
    Ok(out)
}

#[derive(Clone, Copy)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }
}

/// Stage 3: deterministic blocker-targeted LNS + tabu min-conflicts augmentation.
fn lns_augment(
    engine: &Engine,
    graph: &ConflictGraph,
    domains: &[Vec<usize>],
    initial: BTreeMap<usize, usize>,
    iterations: usize,
    work_deadline: u64,
) -> Result<BTreeMap<usize, usize>, Failure> {
    let n = domains.len();
    let words = graph.words();
    let non_empty_nets: usize = domains.iter().filter(|d| !d.is_empty()).count();
    let mut best = initial;
    let mut rng =
        SplitMix64(0x517cc1b727220a95 ^ ((n as u64) << 32) ^ (graph.candidates.len() as u64));
    let mut victims = Vec::new();

    // First greedily absorb any stranded net that has a 0-conflict candidate right now,
    // then run deterministic 1-blocker and 2-blocker Kempe swaps until fixed point.
    let mut best_mask = vec![0u64; words];
    for &c in best.values() {
        set_bit(&mut best_mask, c);
    }
    loop {
        let mut progressed = false;
        // 0-conflict absorption
        for (ni, dom) in domains.iter().enumerate() {
            if best.contains_key(&ni) {
                continue;
            }
            if let Some(&c) = dom
                .iter()
                .find(|&&c| graph.conflicts_with_mask(c, &best_mask) == 0)
            {
                best.insert(ni, c);
                set_bit(&mut best_mask, c);
                progressed = true;
            }
        }
        // 1-blocker Kempe swap: insert `ni` via `c`, relocate its single blocker `v`.
        if !progressed && best.len() < non_empty_nets && engine.work.used() < work_deadline {
            'kempe1: for (ni, dom) in domains.iter().enumerate() {
                if best.contains_key(&ni) {
                    continue;
                }
                for &c in dom {
                    engine.work.charge(1)?;
                    if graph.conflicts_with_mask(c, &best_mask) != 1 {
                        continue;
                    }
                    graph.conflicting_indices(c, &best_mask, &mut victims);
                    let vc = victims[0];
                    let vn = graph.candidates[vc].net_idx;
                    clear_bit(&mut best_mask, vc);
                    set_bit(&mut best_mask, c);
                    if let Some(&alt) = domains[vn]
                        .iter()
                        .find(|&&a| graph.conflicts_with_mask(a, &best_mask) == 0)
                    {
                        best.insert(ni, c);
                        best.insert(vn, alt);
                        set_bit(&mut best_mask, alt);
                        progressed = true;
                        break 'kempe1;
                    }
                    clear_bit(&mut best_mask, c);
                    set_bit(&mut best_mask, vc);
                }
            }
        }
        // 2-blocker Kempe swap: insert `ni` via `c`, relocate both blockers `{v1, v2}`.
        if !progressed && best.len() < non_empty_nets && engine.work.used() < work_deadline {
            'kempe2: for (ni, dom) in domains.iter().enumerate() {
                if best.contains_key(&ni) {
                    continue;
                }
                for &c in dom {
                    engine.work.charge(1)?;
                    if graph.conflicts_with_mask(c, &best_mask) != 2 {
                        continue;
                    }
                    graph.conflicting_indices(c, &best_mask, &mut victims);
                    let (vc1, vc2) = (victims[0], victims[1]);
                    let (vn1, vn2) = (graph.candidates[vc1].net_idx, graph.candidates[vc2].net_idx);
                    clear_bit(&mut best_mask, vc1);
                    clear_bit(&mut best_mask, vc2);
                    set_bit(&mut best_mask, c);
                    let mut placed_pair = None;
                    for &a1 in &domains[vn1] {
                        if graph.conflicts_with_mask(a1, &best_mask) != 0 {
                            continue;
                        }
                        set_bit(&mut best_mask, a1);
                        if let Some(&a2) = domains[vn2]
                            .iter()
                            .find(|&&a| graph.conflicts_with_mask(a, &best_mask) == 0)
                        {
                            placed_pair = Some((a1, a2));
                            clear_bit(&mut best_mask, a1);
                            break;
                        }
                        clear_bit(&mut best_mask, a1);
                    }
                    if let Some((a1, a2)) = placed_pair {
                        best.insert(ni, c);
                        best.insert(vn1, a1);
                        best.insert(vn2, a2);
                        set_bit(&mut best_mask, a1);
                        set_bit(&mut best_mask, a2);
                        progressed = true;
                        break 'kempe2;
                    }
                    clear_bit(&mut best_mask, c);
                    set_bit(&mut best_mask, vc1);
                    set_bit(&mut best_mask, vc2);
                }
            }
        }
        if !progressed {
            break;
        }
    }

    if best.len() >= non_empty_nets {
        return Ok(best);
    }

    let mut mask = vec![0u64; words];
    let mut cool = vec![0usize; n];
    let mut pen = vec![0u32; n];

    for iter in 0..iterations {
        if best.len() >= non_empty_nets || engine.work.used() >= work_deadline {
            break;
        }
        let mut state = best.clone();
        mask.fill(0);
        for &c in state.values() {
            set_bit(&mut mask, c);
        }

        // Destroy a small neighborhood biased toward minimal blockers of a stranded net.
        let stranded: Vec<usize> = (0..n)
            .filter(|ni| !domains[*ni].is_empty() && !state.contains_key(ni))
            .collect();
        if stranded.is_empty() {
            break;
        }
        let target = stranded[iter % stranded.len()];
        let mut to_remove = Vec::new();
        if iter % 2 == 0 {
            // Pick the least-conflicting candidate of `target` and evict its blockers.
            if let Some(&best_c) = domains[target]
                .iter()
                .min_by_key(|&&c| (graph.conflicts_with_mask(c, &mask), rng.next_u64() & 0xff))
            {
                graph.conflicting_indices(best_c, &mask, &mut victims);
                for &v in &victims {
                    let vn = graph.candidates[v].net_idx;
                    if !to_remove.contains(&vn) {
                        to_remove.push(vn);
                    }
                }
            }
        }
        // Also remove 1..5 placed nets to allow cooperative shifts.
        let placed_keys: Vec<usize> = state.keys().copied().collect();
        let extra_k = 1 + rng.gen_range(5.min(placed_keys.len().max(1)));
        for _ in 0..extra_k {
            if !placed_keys.is_empty() {
                let pick = placed_keys[rng.gen_range(placed_keys.len())];
                if !to_remove.contains(&pick) {
                    to_remove.push(pick);
                }
            }
        }
        for rn in to_remove {
            if let Some(c) = state.remove(&rn) {
                clear_bit(&mut mask, c);
            }
        }

        cool.fill(0);
        pen.fill(0);
        for step in 0..220 {
            if engine.work.used() >= work_deadline {
                break;
            }
            if is_better(graph, &state, &best) {
                best = state.clone();
                if best.len() >= non_empty_nets {
                    break;
                }
            }
            // Choose next missing net (prefer non-cooled, higher penalty, slight deterministic jitter).
            let mut pick_net = None;
            let mut pick_score = (false, 0u64);
            for ni in 0..n {
                if domains[ni].is_empty() || state.contains_key(&ni) {
                    continue;
                }
                let ready = step >= cool[ni];
                let jitter = rng.next_u64() % 4;
                let sc = (ready, u64::from(pen[ni]) + jitter);
                if pick_net.is_none() || sc > pick_score {
                    pick_net = Some(ni);
                    pick_score = sc;
                }
            }
            let Some(ni) = pick_net else {
                break;
            };

            engine.work.charge(domains[ni].len() as u64)?;
            let mut chosen_c = domains[ni][0];
            let mut chosen_key = (u32::MAX, u64::MAX);
            for &c in &domains[ni] {
                let confs = graph.conflicts_with_mask(c, &mask);
                let tie = rng.next_u64() & 0xffff;
                let key = (confs, tie);
                if key < chosen_key {
                    chosen_key = key;
                    chosen_c = c;
                    if confs == 0 && tie < 256 {
                        break;
                    }
                }
            }
            graph.conflicting_indices(chosen_c, &mask, &mut victims);
            for &v in &victims {
                clear_bit(&mut mask, v);
                let vn = graph.candidates[v].net_idx;
                state.remove(&vn);
                cool[vn] = step + 1 + rng.gen_range(4);
            }
            set_bit(&mut mask, chosen_c);
            state.insert(ni, chosen_c);
            pen[ni] = pen[ni].saturating_add(1);
        }
        if is_better(graph, &state, &best) {
            best = state;
        }
    }

    Ok(best)
}

/// Cost-polishing pass: swap each placed net to its cheapest conflict-free candidate
/// across the full (un-deduped) candidate pool without reducing cardinality.
fn polish_cost(
    engine: &Engine,
    graph: &ConflictGraph,
    mut best: BTreeMap<usize, usize>,
    work_deadline: u64,
) -> Result<BTreeMap<usize, usize>, Failure> {
    let words = graph.words();
    let mut mask = vec![0u64; words];
    for &c in best.values() {
        set_bit(&mut mask, c);
    }
    let keys: Vec<usize> = best.keys().copied().collect();
    for ni in keys {
        if engine.work.used() >= work_deadline {
            break;
        }
        let cur = best[&ni];
        clear_bit(&mut mask, cur);
        let mut best_c = cur;
        let mut best_cost = graph.candidates[cur].cost_key();
        for &c in &graph.by_net[ni] {
            engine.work.charge(1)?;
            let ck = graph.candidates[c].cost_key();
            if ck < best_cost && graph.conflicts_with_mask(c, &mask) == 0 {
                best_cost = ck;
                best_c = c;
            }
        }
        best.insert(ni, best_c);
        set_bit(&mut mask, best_c);
    }
    Ok(best)
}

/// Run multi-stage joint selection over `graph` and return `net_idx -> candidate_idx`.
pub(crate) fn select_joint(
    engine: &Engine,
    graph: &ConflictGraph,
    seed: Option<&BTreeMap<usize, usize>>,
    params: SelectParams,
) -> Result<BTreeMap<usize, usize>, Failure> {
    let domains = graph.dedup_active_domains(engine)?;
    let n = domains.len();
    let words = graph.words();
    if n == 0 || words == 0 {
        return Ok(BTreeMap::new());
    }
    let net_masks = build_net_masks(words, &domains);
    let non_empty = domains.iter().filter(|d| !d.is_empty()).count();

    let mut best: BTreeMap<usize, usize> = seed
        .filter(|s| graph.is_conflict_free_selection(s))
        .cloned()
        .unwrap_or_default();

    // Split remaining work across stages so LNS always runs even if beam hits its share.
    let cur_work = engine.work.used();
    let rem_work = params.work_deadline.saturating_sub(cur_work);
    let bt_deadline = cur_work.saturating_add(rem_work / 10);
    let beam_deadline = cur_work.saturating_add((rem_work * 45) / 100);

    // Stage 1: exact MRV backtracking when every net has >= 1 candidate.
    if best.len() < non_empty && non_empty == n && params.backtrack_nodes > 0 {
        let mut rem = vec![0u64; words];
        for dom in &domains {
            for &c in dom {
                set_bit(&mut rem, c);
            }
        }
        let mut assigned = vec![None; n];
        let mut nodes_left = params.backtrack_nodes;
        if exact_mrv_search(
            engine,
            graph,
            &net_masks,
            &mut rem,
            &mut assigned,
            &mut nodes_left,
            bt_deadline,
        )? {
            let mut full = BTreeMap::new();
            for (ni, c) in assigned.into_iter().enumerate() {
                if let Some(ci) = c {
                    full.insert(ni, ci);
                }
            }
            if is_better(graph, &full, &best) {
                best = full;
            }
        }
    }

    // Stage 2: bounded conflict-domain beam search.
    if best.len() < non_empty && params.beam_width > 0 {
        let beam_sol = beam_search(
            engine,
            graph,
            &domains,
            &net_masks,
            params.beam_width,
            beam_deadline,
        )?;
        if is_better(graph, &beam_sol, &best) {
            best = beam_sol;
        }
    }

    // Stage 3: deterministic blocker-targeted LNS + Kempe swaps + tabu min-conflicts augmentation.
    if best.len() < non_empty {
        let lns_sol = lns_augment(
            engine,
            graph,
            &domains,
            best.clone(),
            params.lns_iterations,
            params.work_deadline,
        )?;
        if is_better(graph, &lns_sol, &best) {
            best = lns_sol;
        }
    }

    best = polish_cost(engine, graph, best, params.work_deadline)?;
    debug_assert!(graph.is_conflict_free_selection(&best));
    Ok(best)
}
