//! Bridge a thermal island to shared same-net fill across another copper layer.
//! Only KiCad's measured, post-refill pad/zone faults trigger this search.
use super::{FillLandings, PathEdge, PlacedViaKey};
use crate::zones::{resolve_pad_zone_connection, ResolvedPadZoneConnection};
use crate::{
    geometry,
    model::{Failure, OutlinePolygon, Pad, Status, ViaKind},
    net_scope, ring_aabb, Engine,
};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn stitch(
    engine: &mut Engine,
    contacts: &BTreeSet<(String, String)>,
    tried: &mut u64,
) -> Result<(), Failure> {
    let active = net_scope::active_nets(&engine.input, &engine.work)?;
    for zi in 0..engine.input.zones.len() {
        let zone = &engine.input.zones[zi];
        engine.work.charge(contacts.len() as u64)?;
        if !contacts.iter().any(|(id, _)| *id == zone.id)
            || active
                .as_ref()
                .is_some_and(|nets| !nets.contains(&zone.net))
        {
            continue;
        }
        for li in 0..zone.layer_fills.len() {
            let zone = &engine.input.zones[zi];
            let net = zone.net;
            let fill = &zone.layer_fills[li];
            let layer = engine.layer_index(&fill.layer).unwrap();
            let mut shared = Vec::new();
            let mut missing = Vec::new();
            for (pi, poly) in fill.polygons.iter().enumerate() {
                let vertices = poly.outer.len() + poly.holes.iter().map(Vec::len).sum::<usize>();
                engine.work.charge(vertices as u64)?;
                let bbox = ring_aabb(&poly.outer);
                let mut first = None;
                for (idx, pad) in engine.input.pads.iter().enumerate() {
                    engine.work.charge(1)?;
                    if pad.net != net
                        || !(pad.layers.contains(&fill.layer)
                            || (pad.layers.is_empty() && engine.input.layer == fill.layer))
                        || !bbox
                            .overlaps(crate::spatial::CopperAabb::from_bounds(pad.copper_bounds()))
                    {
                        continue;
                    }
                    engine.work.charge(vertices as u64)?;
                    if geometry::zone_fill_connects_pad(&poly.outer, &poly.holes, pad) {
                        if first.is_some() {
                            shared.push(pi);
                            first = None;
                            break;
                        }
                        first = Some(idx);
                    }
                }
                if let Some(p) = first {
                    let pad = &engine.input.pads[p];
                    if resolve_pad_zone_connection(pad, zone) == ResolvedPadZoneConnection::Thermal
                        && contacts.contains(&(zone.id.clone(), pad.id.clone()))
                    {
                        missing.push((pi, p));
                    }
                }
            }
            for (pi, p) in missing {
                let zone = &engine.input.zones[zi];
                let polys = &zone.layer_fills[li].polygons;
                let targets: Vec<_> = shared.iter().map(|&s| &polys[s]).collect();
                if let Some(edges) = bridge(
                    engine,
                    layer,
                    &engine.input.pads[p],
                    &polys[pi],
                    &targets,
                    zone.thermal_gap_nm,
                    tried,
                )? {
                    engine.insert_edges(net, edges)?;
                    shared.push(pi);
                }
            }
        }
    }
    Ok(())
}

fn bridge(
    engine: &Engine,
    plane: usize,
    pad: &Pad,
    island: &OutlinePolygon,
    targets: &[&OutlinePolygon],
    gap: i64,
    tried: &mut u64,
) -> Result<Option<Vec<PathEdge>>, Failure> {
    if targets.is_empty() || engine.layer_count() < 2 {
        return Ok(None);
    }
    let net = pad.net;
    let last = engine.layer_count() - 1;
    let (diam, _) = match engine
        .effective_rules
        .via_dims_for(net, false, engine.all_layers_slice())
    {
        Ok(d) => d,
        Err(e) if e.status == Status::Unroutable => return Ok(None),
        Err(e) => return Err(e),
    };
    // A small island can fit a via between two routing grid lines. Search
    // within one pad span plus space for the two landings and thermal gaps.
    let step = (engine.input.rules.grid_nm.min(diam) / 2).max(1);
    let (pmin, pmax) = pad.copper_bounds();
    let reach = (pmax[0] - pmin[0]).max(pmax[1] - pmin[1]) + 2 * (diam + gap);
    let center = pad.copper_center();
    let ib = ring_aabb(&island.outer);
    let lo = [
        ib.min[0].max(center[0] - reach),
        ib.min[1].max(center[1] - reach),
    ];
    let hi = [
        ib.max[0].min(center[0] + reach),
        ib.max[1].min(center[1] + reach),
    ];
    if lo[0] > hi[0] || lo[1] > hi[1] {
        return Ok(None);
    }
    let mut rows = FillLandings::default();
    let mut sites = Vec::new();
    for y in lo[1].div_euclid(step)..=hi[1].div_euclid(step) {
        for x in lo[0].div_euclid(step)..=hi[0].div_euclid(step) {
            let pt = [x * step, y * step];
            engine.work.charge(1)?;
            if rows.on_segment(island, pt, pt, &engine.work)?.is_some()
                && !geometry::track_near_pad(pt, pt, diam, 0, pad, true)
                && engine
                    .legal_via(net, pt, 0, last, ViaKind::Through, &[])?
                    .is_some()
            {
                engine.work.search_storage(sites.len() + rows.entries + 1)?;
                sites.push(pt);
            }
        }
    }
    if sites.is_empty() {
        return Ok(None);
    }
    let via = |at| PlacedViaKey {
        at,
        start_layer: 0,
        end_layer: last as u8,
        kind: 0,
    };
    engine
        .work
        .charge(targets.iter().map(|p| p.outer.len() as u64).sum())?;
    let target_boxes: Vec<_> = targets.iter().map(|p| ring_aabb(&p.outer)).collect();
    let mut landing = BTreeMap::new();
    // Shortest grid span first, in the same eight directions used for tracks.
    for n in 1..=reach / step {
        for &start in &sites {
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
                let end = [start[0] + dx * n * step, start[1] + dy * n * step];
                engine.work.charge(1)?;
                let ok = match landing.get(&end) {
                    Some(&ok) => ok,
                    None => {
                        let mut inside = false;
                        for (poly, b) in targets.iter().zip(&target_boxes) {
                            engine.work.charge(1)?;
                            if end[0] >= b.min[0]
                                && end[0] <= b.max[0]
                                && end[1] >= b.min[1]
                                && end[1] <= b.max[1]
                                && rows.on_segment(poly, end, end, &engine.work)?.is_some()
                            {
                                inside = true;
                                break;
                            }
                        }
                        let valid = inside
                            && engine
                                .legal_via(net, end, 0, last, ViaKind::Through, &[])?
                                .is_some();
                        engine
                            .work
                            .search_storage(landing.len() + sites.len() + rows.entries + 1)?;
                        landing.insert(end, valid);
                        valid
                    }
                };
                if !ok {
                    continue;
                }
                if *tried + 1 >= engine.input.max_expansions {
                    return Err(engine.work.failure(
                        Status::BudgetExhausted,
                        "thermal stitching exhausted the remaining search expansions",
                    ));
                }
                *tried += 1;
                if engine
                    .legal_via(net, end, 0, last, ViaKind::Through, &[via(start)])?
                    .is_none()
                {
                    continue;
                }
                for layer in 0..engine.layer_count() {
                    if layer != plane && engine.legal_edge_on(net, layer, start, end)? {
                        return Ok(Some(vec![
                            PathEdge::Via(via(start)),
                            PathEdge::Track {
                                start,
                                end,
                                layer: layer as u8,
                            },
                            PathEdge::Via(via(end)),
                        ]));
                    }
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
