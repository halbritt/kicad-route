use super::{Copper, Engine, Failure, PathEdge, PlacedViaKey, ViaKind};
use crate::geometry;
use crate::negotiate::{BlockedFrontier, TrialBudget};
use std::cmp::Reverse;

pub(super) fn join(
    engine: &Engine,
    net: u32,
    groups: &[Vec<Copper<'_>>],
    budget: &mut TrialBudget<'_>,
    exp: &mut u64,
    frontier: Option<&BlockedFrontier>,
) -> Result<Option<Vec<PathEdge>>, Failure> {
    let last = engine.layer_count() - 1;
    if !engine.layer_policy.via_allowed(net, 0, last)
        || engine
            .effective_rules
            .disallow_via_on(net, engine.all_layers_slice())
    {
        return Ok(None);
    }
    let mut fills = Vec::new();
    for (group, items) in groups.iter().enumerate() {
        for c in items {
            if let Copper::ZoneFill {
                layer_idx, poly, ..
            } = c
            {
                engine.work.charge(poly.outer.len() as u64)?;
                let bounds = crate::ring_aabb(&poly.outer);
                fills.push((group, *layer_idx, *poly, bounds));
            }
        }
    }
    if fills.len() < 2 {
        return Ok(None);
    }
    let mut pairs = Vec::new();
    for (i, &(g, l, _, a)) in fills.iter().enumerate() {
        for (j, &(h, m, _, b)) in fills.iter().enumerate().skip(i + 1) {
            engine.work.charge(1)?;
            if g == h || l == m {
                continue;
            }
            let lo = [a.min[0].max(b.min[0]), a.min[1].max(b.min[1])];
            let hi = [a.max[0].min(b.max[0]), a.max[1].min(b.max[1])];
            if lo[0] < hi[0] && lo[1] < hi[1] {
                pairs.push((
                    Reverse(i128::from(hi[0] - lo[0]) * i128::from(hi[1] - lo[1])),
                    i,
                    j,
                    lo,
                    hi,
                ));
            }
        }
    }
    pairs.sort_unstable();
    if let Some(edges) = deep_overlap(engine, net, &fills, &pairs, budget, exp, frontier)? {
        return Ok(Some(edges));
    }
    let stop = exp.saturating_add((budget.current_limit.saturating_sub(*exp) / 8).min(256));
    'overlaps: for n in [4, 2, 6, 1, 3, 5, 7] {
        for &(_, i, j, lo, hi) in &pairs {
            if *exp >= stop {
                break 'overlaps;
            }
            let a = fills[i].2;
            let b = fills[j].2;
            let y = lo[1] + (hi[1] - lo[1]) * n / 8;
            let intervals = |poly: &crate::model::OutlinePolygon| {
                let k = poly.outer.len() + poly.holes.iter().map(Vec::len).sum::<usize>();
                engine.work.charge(k as u64)?;
                Ok::<_, Failure>(geometry::fill_landing_ranges(poly, 0, y))
            };
            budget.check_before_expand(engine, *exp, frontier)?;
            *exp += 1;
            let u = intervals(a)?;
            let v = intervals(b)?;
            let (mut s, mut t) = (0, 0);
            let mut hits = Vec::new();
            while s < u.len() && t < v.len() {
                engine.work.charge(1)?;
                let left = u[s].0.max(v[t].0);
                let right = u[s].1.min(v[t].1);
                if right > left {
                    hits.push((Reverse(right - left), left, right));
                }
                if u[s].1 < v[t].1 {
                    s += 1
                } else {
                    t += 1
                }
            }
            hits.sort_unstable();
            for (_, left, right) in hits {
                for k in [2, 1, 3] {
                    if *exp >= stop {
                        break 'overlaps;
                    }
                    budget.check_before_expand(engine, *exp, frontier)?;
                    *exp += 1;
                    let at = [left + (right - left) * k / 4, y];
                    if engine
                        .legal_via(net, at, 0, last, ViaKind::Through, &[])?
                        .is_some()
                    {
                        return Ok(Some(vec![PathEdge::Via(PlacedViaKey {
                            at,
                            start_layer: 0,
                            end_layer: last as u8,
                            kind: 0,
                        })]));
                    }
                }
            }
        }
    }
    bridge_intervals(engine, net, &fills, budget, exp, frontier)
}

use crate::model::{OutlinePolygon, Point};
use crate::spatial::CopperAabb;
type Fill<'a> = (usize, usize, &'a OutlinePolygon, CopperAabb);
fn bridge_intervals(
    engine: &Engine,
    net: u32,
    fills: &[Fill<'_>],
    budget: &mut TrialBudget<'_>,
    exp: &mut u64,
    frontier: Option<&BlockedFrontier>,
) -> Result<Option<Vec<PathEdge>>, Failure> {
    let last = engine.layer_count() - 1;
    let (diam, _) = engine
        .effective_rules
        .via_dims_for(net, false, engine.all_layers_slice())?;
    let stop = exp.saturating_add((budget.current_limit.saturating_sub(*exp) / 2).min(1600));
    let start_work = engine.work.used();
    let work_cap = engine.work.remaining() / 5;
    let mut sites = Vec::new();
    for &(g, layer, poly, bb) in fills {
        let mut region = std::collections::BTreeSet::new();
        let size = poly.outer.len() + poly.holes.iter().map(Vec::len).sum::<usize>();
        for n in [4, 2, 6, 1, 3, 5, 7] {
            for axis in 0..2 {
                if engine.work.used() - start_work >= work_cap || *exp >= stop {
                    break;
                }
                budget.check_before_expand(engine, *exp, frontier)?;
                *exp += 1;
                let cross = 1 - axis;
                let y = bb.min[cross] + (bb.max[cross] - bb.min[cross]) * n / 8;
                engine.work.charge(size as u64)?;
                let ranges = geometry::fill_landing_ranges(poly, axis, y);
                let mut wide = ranges;
                wide.sort_by_key(|&(a, b)| Reverse(b - a));
                for (lo, hi) in wide.into_iter().take(6) {
                    let offset = (diam / 2).min((hi - lo) / 2);
                    for x in [lo + offset, hi - offset, lo + (hi - lo) / 2] {
                        let p = if axis == 0 { [x, y] } else { [y, x] };
                        region.insert(p);
                    }
                }
            }
        }
        for p in region {
            sites.push((g, layer, p));
        }
    }
    // Share proposals across components. Keeping only the globally shortest
    // spans would spend the whole allowance at a single blocked shoreline.
    let mut candidates = std::collections::BTreeMap::new();
    for (i, &(g, l, p)) in sites.iter().enumerate() {
        if engine.work.used() - start_work > work_cap {
            break;
        }
        engine.work.charge((sites.len() - i) as u64)?;
        for &(h, m, q) in &sites[i + 1..] {
            if g == h || p == q {
                continue;
            }
            let dx = p[0].abs_diff(q[0]);
            let dy = p[1].abs_diff(q[1]);
            let sector =
                (u8::from(p[0] < q[0]) << 2) + (u8::from(p[1] < q[1]) << 1) + u8::from(dx > dy);
            let options = candidates
                .entry((g, h, l, m, sector))
                .or_insert_with(std::collections::BTreeSet::new);
            options.insert((dx.max(dy) + dx.min(dy) / 2, p, q));
            if options.len() > 4 {
                options.pop_last();
            }
        }
    }
    let mut trials = Vec::new();
    for ((_, _, l, m, _), cands) in candidates {
        for (d, p, q) in cands {
            trials.push((d, l, m, p, q));
        }
    }
    trials.sort_unstable();
    let via = |at| PlacedViaKey {
        at,
        start_layer: 0,
        end_layer: last as u8,
        kind: 0,
    };
    for (_, lo, hi, p, q) in trials {
        let mut layers: Vec<_> = (0..=last).collect();
        layers.sort_by_key(|&l| usize::from(l != lo) + usize::from(l != hi));
        for l in layers {
            if *exp >= stop {
                return Ok(None);
            }
            budget.check_before_expand(engine, *exp, frontier)?;
            *exp += 1;
            let mut vias = Vec::new();
            if l != lo {
                if engine
                    .legal_via(net, p, 0, last, ViaKind::Through, &[])?
                    .is_none()
                {
                    continue;
                }
                vias.push(via(p));
            }
            if l != hi
                && engine
                    .legal_via(net, q, 0, last, ViaKind::Through, &vias)?
                    .is_none()
            {
                continue;
            }
            for bend in std::iter::once(vec![p, q])
                .chain(crate::diff_pair::octilinear_elbow_paths(p, q))
                .chain([vec![p, [p[0], q[1]], q], vec![p, [q[0], p[1]], q]])
            {
                let mut edges = Vec::new();
                if l != lo {
                    edges.push(PathEdge::Via(via(p)));
                }
                let mut ok = true;
                for w in bend.windows(2) {
                    if w[0] != w[1] {
                        if !engine.legal_edge_on(net, l, w[0], w[1])? {
                            ok = false;
                            break;
                        }
                        edges.push(PathEdge::Track {
                            start: w[0],
                            end: w[1],
                            layer: l as u8,
                        });
                    }
                }
                if ok {
                    if l != hi {
                        edges.push(PathEdge::Via(via(q)));
                    }
                    return Ok(Some(edges));
                }
            }
        }
    }
    Ok(None)
}
fn deep_overlap(
    e: &Engine,
    net: u32,
    fills: &[Fill<'_>],
    pairs: &[(Reverse<i128>, usize, usize, Point, Point)],
    budget: &mut TrialBudget<'_>,
    exp: &mut u64,
    frontier: Option<&BlockedFrontier>,
) -> Result<Option<Vec<PathEdge>>, Failure> {
    let last = e.layer_count() - 1;
    let (diam, _) = e
        .effective_rules
        .via_dims_for(net, false, e.all_layers_slice())?;
    let step = (diam / 5).max(1);
    let stop = (*exp + (budget.current_limit - *exp).min(1400)).min(budget.current_limit);
    for &(_, ai, bi, lo, hi) in pairs {
        let a = fills[ai].2;
        let b = fills[bi].2;
        let nx = ((hi[0] - lo[0]) / step + 1) as usize;
        let ny = ((hi[1] - lo[1]) / step + 1) as usize;
        if nx < 2 || ny < 2 || nx * ny * 2 > e.input.limits.max_search_entries {
            continue;
        }
        let area = nx * ny;
        let mut depth = vec![0u32; area];
        e.work.search_storage(area * 2)?;
        e.work.charge(area as u64 * 4)?;
        let verts = a.outer.len()
            + b.outer.len()
            + a.holes.iter().chain(&b.holes).map(Vec::len).sum::<usize>();
        if ny as u64 * (verts as u64) > e.work.remaining() / 4 {
            continue;
        }
        for y in 0..ny {
            if *exp >= stop {
                return Ok(None);
            }
            budget.check_before_expand(e, *exp, frontier)?;
            *exp += 1;
            let cy = lo[1] + y as i64 * step;
            e.work
                .charge(verts as u64 * (1 + verts.max(1).ilog2() as u64))?;
            let (ax, bx) = (
                geometry::fill_landing_ranges(a, 0, cy),
                geometry::fill_landing_ranges(b, 0, cy),
            );
            let (mut left, mut right) = (0, 0);
            while left < ax.len() && right < bx.len() {
                let aa = ax[left];
                let bb = bx[right];
                let x0 = (aa.0.max(bb.0) - lo[0] + step - 1).div_euclid(step).max(0);
                let x1 = (aa.1.min(bb.1) - lo[0]).div_euclid(step).min(nx as i64 - 1);
                for x in x0..=x1 {
                    depth[y * nx + x as usize] = u32::MAX / 4;
                }
                if aa.1 < bb.1 {
                    left += 1
                } else {
                    right += 1
                }
            }
        }
        for y in 0..ny {
            for x in 0..nx {
                let i = y * nx + x;
                let top = if y == 0 { 0 } else { depth[i - nx] };
                let left = if x == 0 { 0 } else { depth[i - 1] };
                depth[i] = depth[i].min(top.min(left) + 1);
            }
        }
        for y in (0..ny).rev() {
            for x in (0..nx).rev() {
                let i = y * nx + x;
                let bot = if y + 1 == ny { 0 } else { depth[i + nx] };
                let right = if x + 1 == nx { 0 } else { depth[i + 1] };
                depth[i] = depth[i].min(bot.min(right) + 1);
            }
        }
        let mut options = depth
            .iter()
            .enumerate()
            .filter(|(_, d)| **d > 0)
            .map(|(i, &d)| (Reverse(d), i))
            .collect::<Vec<_>>();
        e.work
            .charge(options.len() as u64 * (1 + options.len().max(1).ilog2() as u64))?;
        options.sort_unstable();
        for (_, i) in options {
            if *exp >= stop {
                return Ok(None);
            }
            budget.check_before_expand(e, *exp, frontier)?;
            *exp += 1;
            let at = [
                lo[0] + (i % nx) as i64 * step,
                lo[1] + (i / nx) as i64 * step,
            ];
            if e.legal_via(net, at, 0, last, ViaKind::Through, &[])?
                .is_some()
            {
                return Ok(Some(vec![PathEdge::Via(PlacedViaKey {
                    at,
                    start_layer: 0,
                    end_layer: last as u8,
                    kind: 0,
                })]));
            }
        }
    }
    Ok(None)
}
