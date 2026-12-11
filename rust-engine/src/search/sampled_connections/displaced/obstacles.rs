use super::{BTreeSet, Copper, Engine, Failure, Point};
use crate::spatial::SweptAabb;
use std::collections::BTreeMap;
use std::ops::ControlFlow;
type TrackKey = (u32, u8, Point, Point);
pub(super) fn nearby(
    engine: &Engine,
    net: u32,
    units: &BTreeSet<u32>,
) -> Result<Vec<TrackKey>, Failure> {
    let mut candidates = BTreeMap::new();
    for group in engine.components(net)? {
        let Some(pad) = group.iter().find_map(|&c| match c {
            Copper::Pad(p) if p.drill.is_none() => Some(p),
            _ => None,
        }) else {
            continue;
        };
        let p = pad.copper_center();
        let mask = Copper::Pad(pad).layer_mask(engine.all_layers_slice());
        let (a, b) = pad.copper_bounds();
        let span = (b[0] - a[0]).max(b[1] - a[1]);
        let Ok((dia, _)) =
            engine
                .effective_rules
                .via_dims_for(net, false, engine.all_layers_slice())
        else {
            continue;
        };
        let clearance = engine.effective_rules.net(net).clearance_nm;
        let reach = span + dia + clearance * 2;
        let query = SweptAabb::swept(p, p, 0, reach);
        for l in 0..engine.layer_count() {
            let _ = engine.copper.visit_generated_layer_candidates(
                l,
                query,
                Some(net),
                &engine.work,
                |other, t| {
                    if !units.contains(&other) {
                        return Ok(ControlFlow::Continue(()));
                    }
                    let dx = (t.end[0] - t.start[0]) as f64;
                    let dy = (t.end[1] - t.start[1]) as f64;
                    let frac = (((p[0] - t.start[0]) as f64 * dx
                        + (p[1] - t.start[1]) as f64 * dy)
                        / (dx * dx + dy * dy).max(1.))
                    .clamp(0., 1.);
                    let sx = p[0] as f64 - (t.start[0] as f64 + frac * dx);
                    let sy = p[1] as f64 - (t.start[1] as f64 + frac * dy);
                    let d = (sx * sx + sy * sy).sqrt() as i64;
                    if d >= reach {
                        return Ok(ControlFlow::Continue(()));
                    }
                    let weight = (reach - d) as u64 * if mask & (1 << l) != 0 { 2 } else { 1 };
                    let entry = candidates
                        .entry((other, l as u8, t.start, t.end))
                        .or_insert(0u64);
                    *entry = entry.saturating_add(weight);
                    Ok(ControlFlow::Continue(()))
                },
            )?;
        }
    }
    engine.work.search_storage(candidates.len())?;
    engine
        .work
        .charge(candidates.len() as u64 * (1 + candidates.len().max(1).ilog2() as u64))?;
    let mut v: Vec<_> = candidates.into_iter().collect();
    v.sort_by_key(|(k, w)| (std::cmp::Reverse(*w), *k));
    Ok(v.into_iter().map(|(k, _)| k).collect())
}
