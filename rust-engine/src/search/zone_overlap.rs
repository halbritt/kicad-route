//! Connect disconnected same-net fills on different layers with one through via.
//! Intersect interior scanline intervals so holes and voids cannot be landings.
use super::{Copper, Engine, Failure, PathEdge, PlacedViaKey, ViaKind};
use crate::geometry::fill_landing_ranges;
use crate::model::OutlinePolygon;
use crate::negotiate::{BlockedFrontier, TrialBudget};
use std::cmp::Reverse;

fn vertices(poly: &OutlinePolygon) -> usize {
    poly.outer.len() + poly.holes.iter().map(Vec::len).sum::<usize>()
}

fn shared_intervals(
    engine: &Engine,
    left: &OutlinePolygon,
    right: &OutlinePolygon,
    y: i64,
) -> Result<Vec<(Reverse<i64>, i64, i64)>, Failure> {
    let size = vertices(left).saturating_add(vertices(right));
    engine
        .work
        .charge(size as u64 * (1 + size.max(1).ilog2() as u64))?;
    let a = fill_landing_ranges(left, 0, y);
    let b = fill_landing_ranges(right, 0, y);
    let (mut i, mut j) = (0, 0);
    let mut hits = Vec::new();
    while i < a.len() && j < b.len() {
        engine.work.charge(1)?;
        let lo = a[i].0.max(b[j].0);
        let hi = a[i].1.min(b[j].1);
        if hi > lo {
            hits.push((Reverse(hi - lo), lo, hi));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    engine
        .work
        .charge(hits.len() as u64 * (1 + hits.len().max(1).ilog2() as u64))?;
    hits.sort_unstable();
    Ok(hits)
}

pub(super) fn join(
    engine: &Engine,
    net: u32,
    groups: &[Vec<Copper<'_>>],
    budget: &mut TrialBudget<'_>,
    expanded: &mut u64,
    frontier: Option<&BlockedFrontier>,
) -> Result<Option<PathEdge>, Failure> {
    let last = engine.layer_count() - 1;
    if !engine.layer_policy.via_allowed(net, 0, last)
        || engine
            .effective_rules
            .disallow_via_on(net, engine.all_layers_slice())
    {
        return Ok(None);
    }
    let capacity = engine.input.limits.max_search_entries / 16;
    let mut fills = Vec::new();
    for (group, items) in groups.iter().enumerate() {
        engine.work.charge(items.len() as u64)?;
        for item in items {
            if let Copper::ZoneFill {
                layer_idx, poly, ..
            } = item
            {
                if fills.len() >= capacity {
                    return Ok(None);
                }
                engine.work.charge(poly.outer.len() as u64)?;
                fills.push((group, *layer_idx, *poly, crate::ring_aabb(&poly.outer)));
            }
        }
    }
    if fills.len() < 2 || fills.len().saturating_mul(fills.len()) > capacity {
        return Ok(None);
    }
    let mut pairs = Vec::new();
    for (i, &(group, layer, _, a)) in fills.iter().enumerate() {
        for (j, &(other, next_layer, _, b)) in fills.iter().enumerate().skip(i + 1) {
            engine.work.charge(1)?;
            if group == other || layer == next_layer {
                continue;
            }
            let lo = [a.min[0].max(b.min[0]), a.min[1].max(b.min[1])];
            let hi = [a.max[0].min(b.max[0]), a.max[1].min(b.max[1])];
            if lo[0] < hi[0] && lo[1] < hi[1] {
                pairs.push((
                    Reverse(i128::from(hi[0] - lo[0]) * i128::from(hi[1] - lo[1])),
                    i,
                    j,
                    lo[1],
                    hi[1],
                ));
            }
        }
    }
    // Probe the largest common bounding boxes first. Each pair gets a central
    // row before any gets a second one. Wider interior spans get first use.
    engine
        .work
        .charge(pairs.len() as u64 * (1 + pairs.len().max(1).ilog2() as u64))?;
    pairs.sort_unstable();
    let stop = *expanded + (budget.current_limit.saturating_sub(*expanded) / 8).min(256);
    for numerator in [4, 2, 6, 1, 3, 5, 7] {
        for &(_, i, j, bottom, top) in &pairs {
            if *expanded >= stop {
                return Ok(None);
            }
            let a = fills[i].2;
            let b = fills[j].2;
            if vertices(a).saturating_add(vertices(b)) > capacity {
                continue;
            }
            let y = bottom + (top - bottom) * numerator / 8;
            budget.check_before_expand(engine, *expanded, frontier)?;
            *expanded += 1;
            for (_, lo, hi) in shared_intervals(engine, a, b, y)? {
                for quarter in [2, 1, 3] {
                    if *expanded >= stop {
                        return Ok(None);
                    }
                    budget.check_before_expand(engine, *expanded, frontier)?;
                    *expanded += 1;
                    let at = [lo + (hi - lo) * quarter / 4, y];
                    if engine
                        .legal_via(net, at, 0, last, ViaKind::Through, &[])?
                        .is_some()
                    {
                        return Ok(Some(PathEdge::Via(PlacedViaKey {
                            at,
                            start_layer: 0,
                            end_layer: last as u8,
                            kind: 0,
                        })));
                    }
                }
            }
        }
    }
    Ok(None)
}
