//! Shorten unbranched planar signal paths once neighboring copper is fixed.
use crate::{
    geometry,
    model::{Failure, Point},
    search::PathEdge,
    Engine,
};
use std::collections::{BTreeMap, BTreeSet};
mod junctions;
mod plated;

pub(crate) fn tighten(engine: &mut Engine, mut fixed: BTreeSet<u32>) -> Result<(), Failure> {
    // Keep the declared geometry of grouped, impedance-controlled and matched nets.
    if !engine.copper.has_generated_tracks()
        || engine.input.routing_options.as_ref().is_some_and(|o| {
            o.bus.is_some() || !o.length_match_groups.is_empty() || !o.ac_couple_chains.is_empty()
        })
    {
        return Ok(());
    }
    engine
        .work
        .search_storage(engine.input.pads.len().saturating_add(fixed.len()))?;
    let mut pads = BTreeMap::<u32, Vec<usize>>::new();
    for (idx, pad) in engine.input.pads.iter().enumerate() {
        engine.work.charge(1)?;
        pads.entry(pad.net).or_default().push(idx);
    }
    for net in engine
        .copper
        .input()
        .iter()
        .map(|t| t.net)
        .chain(engine.copper.input_vias().iter().map(|v| v.net))
        .chain(engine.input.zones.iter().map(|z| z.net))
        .chain(engine.input.graphics.iter().map(|g| g.net))
    {
        engine.work.charge(1)?;
        engine
            .work
            .search_storage(fixed.len().saturating_add(pads.len()).saturating_add(1))?;
        fixed.insert(net);
    }
    let mut via_nets = BTreeSet::new();
    for v in engine.copper.generated_vias() {
        engine.work.charge(1)?;
        engine.work.search_storage(
            fixed
                .len()
                .saturating_add(pads.len())
                .saturating_add(via_nets.len() + 1),
        )?;
        via_nets.insert(v.net);
    }
    for (&net, pins) in &pads {
        let [first, second] = pins.as_slice() else {
            continue;
        };
        if net == 0 || fixed.contains(&net) || via_nets.contains(&net) {
            continue;
        }
        let tracks = engine.copper.net_generated_tracks(net);
        engine.work.charge(tracks.len() as u64)?;
        if tracks.len() < 2 {
            continue;
        }
        let layer_name = &tracks[0].layer;
        let layer = engine
            .layer_index(layer_name)
            .expect("generated track on a board layer");
        if !tracks
            .iter()
            .all(|t| &t.layer == layer_name && t.width_nm == tracks[0].width_nm)
            || !tracks.windows(2).all(|p| p[0].end == p[1].start)
        {
            continue;
        }
        let start = tracks[0].start;
        let end = tracks.last().unwrap().end;
        let (a, b) = (&engine.input.pads[*first], &engine.input.pads[*second]);
        // A chain landing on interior copper instead of both pad lands may be
        // a branch of a larger connection. Preserve it in that case.
        for pad in [a, b] {
            let mut cost = 1;
            for part in pad.shape.parts() {
                cost += 1;
                if let crate::model::Shape::ConvexPolygon { vertices, .. } = part {
                    cost += vertices.len() as u64;
                }
            }
            engine.work.charge(2 * cost)?;
        }
        if !((geometry::point_in_pad(start, a) && geometry::point_in_pad(end, b))
            || (geometry::point_in_pad(start, b) && geometry::point_in_pad(end, a)))
        {
            continue;
        }
        engine
            .work
            .search_storage(tracks.len().saturating_mul(5).saturating_add(2))?;
        let mut vertices = Vec::with_capacity(tracks.len() + 1);
        vertices.push(start);
        vertices.extend(tracks.iter().map(|t| t.end));
        let Some(edges) = clipped_path(engine, net, layer, &vertices)? else {
            continue;
        };
        engine.copper.remove_net(net, &engine.work)?;
        engine.insert_edges(net, edges)?;
    }
    junctions::shorten(engine, &pads, &fixed, &via_nets)?;
    plated::shorten(engine, &pads, &fixed, &via_nets)
}

fn clipped_path(
    engine: &Engine,
    net: u32,
    layer: usize,
    vertices: &[Point],
) -> Result<Option<Vec<PathEdge>>, Failure> {
    let mut result = vec![vertices[0]];
    let mut changed = false;
    for pair in vertices[1..].windows(2) {
        engine.work.charge(1)?;
        let a = *result.last().unwrap();
        let [b, c] = [pair[0], pair[1]];
        if let Some((entry, exit)) = clear_bevel(engine, net, layer, a, b, c)? {
            if a != entry {
                result.push(entry);
            }
            result.push(exit);
            changed = true;
            continue;
        }
        if a != b {
            result.push(b);
        }
    }
    if !changed {
        return Ok(None);
    }
    let end = *vertices.last().unwrap();
    if *result.last().unwrap() != end {
        result.push(end);
    }
    Ok(Some(
        result
            .windows(2)
            .map(|p| PathEdge::Track {
                start: p[0],
                end: p[1],
                layer: layer as u8,
            })
            .collect(),
    ))
}

/// Try the full bevel first, then search shorter grid-spaced cuts around nearby copper.
fn clear_bevel(
    engine: &Engine,
    net: u32,
    layer: usize,
    a: Point,
    b: Point,
    c: Point,
) -> Result<Option<(Point, Point)>, Failure> {
    let u = [b[0] - a[0], b[1] - a[1]];
    let v = [c[0] - b[0], c[1] - b[1]];
    if !((u[0] == 0 && u[1] != 0 && v[0] != 0 && v[1] == 0)
        || (u[1] == 0 && u[0] != 0 && v[1] != 0 && v[0] == 0))
    {
        return Ok(None);
    }
    let trim = (u[0].abs() + u[1].abs()).min(v[0].abs() + v[1].abs());
    let cut = |d| {
        (
            [b[0] - d * u[0].signum(), b[1] - d * u[1].signum()],
            [b[0] + d * v[0].signum(), b[1] + d * v[1].signum()],
        )
    };
    let legal = |d| {
        let (entry, exit) = cut(d);
        engine.legal_edge_on(net, layer, entry, exit)
    };
    if legal(trim)? {
        return Ok(Some(cut(trim)));
    }
    let grid = engine.input.rules.grid_nm;
    let steps = crate::search::clear_span((trim - 1) / grid, |n| legal(n * grid))?;
    Ok((steps > 0).then(|| cut(steps * grid)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Input;
    use serde_json::json;

    #[test]
    fn a_finished_signal_bevel_keeps_its_landings_and_avoids_other_copper() {
        let start = [10, 10];
        let corner = [50, 10];
        let end = [50, 40];
        for (obstacle, grid) in [(false, 2), (true, 2), (true, 30)] {
            let mut board: Input=serde_json::from_value(json!({
                "version":1,"source_id":"0".repeat(64),"layer":"F.Cu","bounds":{"min":[0,0],"max":[60,60]},
                "rules":{"width_nm":2,"grid_nm":grid,"clearance_nm":1,"edge_clearance_nm":0},
                "nets":[{"id":1,"name":"signal"},{"id":2,"name":"neighbor"}],
                "pads":[{"id":"10000000-0000-4000-8000-000000000001","net":1,"at":start,"shape":{"kind":"circle","radius_nm":2}},
                        {"id":"10000000-0000-4000-8000-000000000002","net":1,"at":end,"shape":{"kind":"circle","radius_nm":2}}],
                "tracks":[],"max_expansions":10000
            })).unwrap();
            if obstacle {
                let mut pad = board.pads[0].clone();
                pad.net = 2;
                pad.id = "10000000-0000-4000-8000-000000000003".into();
                pad.at = [35, 25];
                board.pads.push(pad);
            }
            let mut engine = Engine::new(board).unwrap();
            engine
                .operation(|tx| {
                    let e = &mut *tx.engine;
                    e.insert_edges(
                        1,
                        vec![
                            PathEdge::Track {
                                start,
                                end: corner,
                                layer: 0,
                            },
                            PathEdge::Track {
                                start: corner,
                                end,
                                layer: 0,
                            },
                        ],
                    )?;
                    let original: Vec<_> = e.copper.generated().cloned().collect();
                    tighten(e, [1].into())?;
                    assert_eq!(e.copper.generated().cloned().collect::<Vec<_>>(), original);
                    tighten(e, BTreeSet::new())?;
                    let edges: Vec<_> = e.copper.generated().map(|t| (t.start, t.end)).collect();
                    if obstacle && grid == 30 {
                        assert_eq!(edges, vec![(start, corner), (corner, end)]);
                    } else if obstacle {
                        assert_eq!(edges.len(), 3);
                        let (entry, exit) = edges[1];
                        assert_eq!(edges[0], (start, entry));
                        assert_eq!(edges[2], (exit, end));
                        assert!(entry[0] > 20 && entry[0] < corner[0]);
                        assert_eq!(corner[0] - entry[0], exit[1] - corner[1]);
                        assert!(e.legal_edge_on(1, 0, entry, exit)?);
                    } else {
                        assert_eq!(edges, vec![(start, [20, 10]), ([20, 10], end)]);
                    }
                    assert_eq!(e.components(1)?.len(), 1);
                    Ok(())
                })
                .unwrap();
        }
    }
}
