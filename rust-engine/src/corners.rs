//! Shorten unbranched planar signal paths once neighboring copper is fixed.
use crate::{
    geometry,
    model::{Failure, Point, Status, Track},
    search::PathEdge,
    Engine,
};
use std::collections::{BTreeMap, BTreeSet};
mod boundary;
mod detours;
mod junctions;
mod parallel;
mod plated;

// Round the old route down and the replacement up at every segment.
// This only rejects borderline ties. Coordinate limits bound both
// squares and the sum over all admitted copper items.
fn length(a: Point, b: Point, upper: bool) -> u64 {
    let x = a[0].abs_diff(b[0]);
    let y = a[1].abs_diff(b[1]);
    let sq = x * x + y * y;
    let d = sq.isqrt();
    d + u64::from(upper && d * d < sq)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Routing,
    AfterRefill,
    KeepLayers,
}

pub(crate) fn tighten(engine: &mut Engine, fixed: BTreeSet<u32>) -> Result<(), Failure> {
    adjust(engine, fixed, Stage::Routing)
}

/// A plated terminal can replace a via by moving a signal to the other
/// face. That can consume an already measured plane even when total
/// length decreases. Trim the paths on their current layers instead.
pub(crate) fn trim_on_layers(engine: &mut Engine, fixed: BTreeSet<u32>) -> Result<(), Failure> {
    adjust(engine, fixed, Stage::KeepLayers)
}

/// Only the joins withheld for plane stitching are candidates on this pass.
/// Its caller must validate the entire replacement with a new native refill.
pub(crate) fn after_refill(engine: &mut Engine, fixed: BTreeSet<u32>) -> Result<(), Failure> {
    adjust(engine, fixed, Stage::AfterRefill)
}

struct Signals {
    pads: BTreeMap<u32, Vec<usize>>,
    fixed: BTreeSet<u32>,
    via_nets: BTreeSet<u32>,
}

fn signals(engine: &Engine, mut fixed: BTreeSet<u32>) -> Result<Option<Signals>, Failure> {
    // Keep the declared geometry of grouped, impedance-controlled and matched nets.
    if !engine.copper.has_generated_tracks()
        || engine.input.routing_options.as_ref().is_some_and(|o| {
            o.bus.is_some() || !o.length_match_groups.is_empty() || !o.ac_couple_chains.is_empty()
        })
    {
        return Ok(None);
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
    Ok(Some(Signals {
        pads,
        fixed,
        via_nets,
    }))
}

fn adjust(engine: &mut Engine, fixed: BTreeSet<u32>, stage: Stage) -> Result<(), Failure> {
    let Some(Signals {
        pads,
        fixed,
        via_nets,
    }) = signals(engine, fixed)?
    else {
        return Ok(());
    };
    if stage == Stage::AfterRefill {
        return junctions::shorten(engine, &pads, &fixed, &via_nets, stage);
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
        let Some(edges) = clipped_path(engine, net, layer, tracks[0].width_nm, &vertices)? else {
            continue;
        };
        engine.copper.remove_net(net, &engine.work)?;
        engine.insert_edges(net, edges)?;
    }
    junctions::shorten(engine, &pads, &fixed, &via_nets, stage)?;
    if stage == Stage::Routing {
        plated::shorten(engine, &pads, &fixed, &via_nets)?;
    }
    detours::shorten(engine, &pads, &fixed, &via_nets)
}

pub(crate) fn jogs_on_layers(
    e: &mut Engine,
    fixed: BTreeSet<u32>,
    near: &dyn Fn(&Engine, &Track) -> Result<bool, Failure>,
) -> Result<bool, Failure> {
    let Some(Signals {
        pads,
        fixed,
        via_nets,
    }) = signals(e, fixed)?
    else {
        return Ok(false);
    };
    junctions::jogs_on_layers(e, &pads, &fixed, &via_nets, near)
}

// An optional sweep may run out of its share of work or journal space.
// Keep its charges and preserve every edit made before the sweep.
pub(crate) fn limited<T: Default>(
    engine: &mut Engine,
    allowance: u64,
    run: impl FnOnce(&mut Engine) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let limit = engine.limits().max_work;
    let allowance = allowance.min(engine.work.remaining());
    if allowance == 0 {
        return Ok(T::default());
    }
    engine.work.set_max_work(engine.work.used() + allowance);
    let result = engine.transaction(|tx| run(tx.engine));
    engine.work.set_max_work(limit);
    match result.map_err(Failure::from) {
        Ok(pass) => Ok(pass),
        // Only this transaction has rolled back. It needs an extra
        // frame and journal space. Always propagate cancellation.
        Err(err)
            if matches!(
                err.status,
                Status::WorkExhausted | Status::JournalExhausted | Status::NestingExhausted
            ) =>
        {
            Ok(T::default())
        }
        Err(err) => Err(err),
    }
}

fn clipped_path(
    engine: &Engine,
    net: u32,
    layer: usize,
    width: i64,
    vertices: &[Point],
) -> Result<Option<Vec<PathEdge>>, Failure> {
    let mut result = vec![vertices[0]];
    let mut axial_links = Vec::new();
    let mut changed = false;
    for pair in vertices[1..].windows(2) {
        engine.work.charge(1)?;
        let a = *result.last().unwrap();
        let [b, c] = [pair[0], pair[1]];
        if let Some((entry, exit)) = clear_bevel(engine, net, layer, width, a, b, c)? {
            if a != entry {
                result.push(entry);
            }
            if entry[0] == exit[0] || entry[1] == exit[1] {
                axial_links.push(result.len() - 1);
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
    // The edge clearance query intentionally ignores copper on this
    // net. Check new axial links against the finished path so a return
    // leg cannot form a shortcut, including after neighboring cuts.
    for i in axial_links {
        engine.work.charge_each((result.len() - 1) as u64)?;
        if result.windows(2).enumerate().any(|(j, pair)| {
            i.abs_diff(j) > 1
                && geometry::segments_near(
                    result[i],
                    result[i + 1],
                    pair[0],
                    pair[1],
                    2 * i128::from(width),
                    true,
                )
        }) {
            return Ok(None);
        }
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

/// Try the largest bevel first, then search shorter grid-spaced cuts around nearby copper.
fn clear_bevel(
    engine: &Engine,
    net: u32,
    layer: usize,
    width: i64,
    a: Point,
    b: Point,
    c: Point,
) -> Result<Option<(Point, Point)>, Failure> {
    let u = [b[0] - a[0], b[1] - a[1]];
    let v = [c[0] - b[0], c[1] - b[1]];
    let axial = (u[0] == 0 && u[1] != 0 && v[0] != 0 && v[1] == 0)
        || (u[1] == 0 && u[0] != 0 && v[1] != 0 && v[0] == 0);
    let (trim, minimum) = if axial {
        ((u[0].abs() + u[1].abs()).min(v[0].abs() + v[1].abs()), 1)
    } else {
        // Perpendicular diagonals turn one coordinate around while the
        // other continues. Cutting equal projections gives an axial link.
        let diagonal = |w: Point| w[0] != 0 && w[0].abs() == w[1].abs();
        if !diagonal(u)
            || !diagonal(v)
            || u[0].signum() * v[0].signum() == u[1].signum() * v[1].signum()
        {
            return Ok(None);
        }
        // Leave the original approach at both ends, including at a
        // neighboring bevel. Avoid creating sub-width fragments.
        let available = u[0].abs().min(v[0].abs()) - width;
        if available < width {
            return Ok(None);
        }
        (available, width)
    };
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
    Ok((steps * grid >= minimum).then(|| cut(steps * grid)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Input;
    use serde_json::json;

    fn diagonal_board(start: Point, end: Point, obstacle: Option<Point>, grid: i64) -> Engine {
        diagonal_board_with_width(start, end, obstacle, grid, 2)
    }

    fn diagonal_board_with_width(
        start: Point,
        end: Point,
        obstacle: Option<Point>,
        grid: i64,
        width: i64,
    ) -> Engine {
        let mut board: Input=serde_json::from_value(json!({
            "version":1,"source_id":"0".repeat(64),"layer":"F.Cu","bounds":{"min":[0,0],"max":[80,80]},
            "rules":{"width_nm":width,"grid_nm":grid,"clearance_nm":1,"edge_clearance_nm":0},
            "nets":[{"id":1,"name":"signal"},{"id":2,"name":"neighbor"}],
            "pads":[{"id":"10000000-0000-4000-8000-000000000001","net":1,"at":start,"shape":{"kind":"circle","radius_nm":2}},
                    {"id":"10000000-0000-4000-8000-000000000002","net":1,"at":end,"shape":{"kind":"circle","radius_nm":2}}],
            "tracks":[],"max_expansions":10000
        })).unwrap();
        if let Some(at) = obstacle {
            let mut pad = board.pads[0].clone();
            pad.id = "10000000-0000-4000-8000-000000000003".into();
            pad.net = 2;
            pad.at = at;
            board.pads.push(pad);
        }
        Engine::new(board).unwrap()
    }

    #[test]
    fn diagonal_bevel_preserves_pad_approaches_and_checks_clearance() {
        for turn in 0..4 {
            let transform = |mut p: Point| {
                for _ in 0..turn {
                    p = [80 - p[1], p[0]];
                }
                p
            };
            for (obstacle, grid) in [(false, 2), (true, 2), (true, 30)] {
                let [start, b, end] = [[10, 10], [30, 30], [50, 10]].map(transform);
                let mut engine =
                    diagonal_board(start, end, obstacle.then(|| transform([30, 12])), grid);
                engine
                    .operation(|tx| {
                        let e = &mut *tx.engine;
                        e.insert_edges(
                            1,
                            vec![
                                PathEdge::Track {
                                    start,
                                    end: b,
                                    layer: 0,
                                },
                                PathEdge::Track {
                                    start: b,
                                    end,
                                    layer: 0,
                                },
                            ],
                        )?;
                        let original: Vec<_> = e.copper.generated().cloned().collect();
                        tighten(e, [1].into())?;
                        assert_eq!(e.copper.generated().cloned().collect::<Vec<_>>(), original);
                        tighten(e, BTreeSet::new())?;
                        let edges: Vec<_> =
                            e.copper.generated().map(|t| (t.start, t.end)).collect();
                        if obstacle && grid == 30 {
                            assert_eq!(edges, vec![(start, b), (b, end)]);
                        } else {
                            assert_eq!(edges.len(), 3);
                            let (entry, exit) = edges[1];
                            assert_eq!(edges[0], (start, entry));
                            assert_eq!(edges[2], (exit, end));
                            let cut = entry[0].abs_diff(b[0]) as i64;
                            if obstacle {
                                assert!((2..18).contains(&cut));
                            } else {
                                assert_eq!(cut, 18);
                            }
                            assert_eq!(entry, transform([30 - cut, 30 - cut]));
                            assert_eq!(exit, transform([30 + cut, 30 - cut]));
                            assert!(e.legal_edge_on(1, 0, entry, exit)?);
                        }
                        assert_eq!(e.components(1)?.len(), 1);
                        Ok(())
                    })
                    .unwrap();
            }
        }
    }

    #[test]
    fn diagonal_bevel_respects_short_spans_and_preceding_cuts() {
        let e = diagonal_board([10, 10], [70, 30], None, 2);
        let bevel = |a, b, c| clear_bevel(&e, 1, 0, 2, a, b, c).unwrap();
        let b = [30, 30];
        let a = [10, 10];
        assert_eq!(bevel(a, b, [42, 18]), Some(([20, 20], [40, 20])));
        assert_eq!(bevel([42, 18], b, a), Some(([40, 20], [20, 20])));
        for c in [[33, 27], [50, 50], [10, 10], [30, 30], [44, 12], [30, 50]] {
            assert_eq!(bevel(a, b, c), None);
        }
        let path = clipped_path(&e, 1, 0, 2, &[a, b, [50, 10], [70, 30]])
            .unwrap()
            .unwrap();
        let points: Vec<_> = path
            .iter()
            .map(|edge| match edge {
                PathEdge::Track { start, end, .. } => (*start, *end),
                _ => panic!("expected planar track"),
            })
            .collect();
        assert_eq!(
            points,
            vec![
                (a, [12, 12]),
                ([12, 12], [48, 12]),
                ([48, 12], [50, 10]),
                ([50, 10], [70, 30])
            ]
        );
    }

    #[test]
    fn diagonal_bevel_does_not_shortcut_a_returning_path() {
        // The largest bevel from (12, 32) to (48, 32) would cross
        // the final vertical approach. It is on this same net.
        let mut points = [
            [10, 30],
            [30, 50],
            [50, 30],
            [50, 20],
            [40, 10],
            [34, 10],
            [30, 14],
            [30, 40],
        ];
        for _ in 0..2 {
            let e = diagonal_board(points[0], points[7], None, 2);
            assert!(clipped_path(&e, 1, 0, 2, &points).unwrap().is_none());
            points.reverse();
        }
    }

    #[test]
    fn diagonal_link_keeps_a_gap_beyond_the_trace_width() {
        for width in [1, 2, 3, 4, 5] {
            // The axial link runs along y = 30 + width. End the
            // returning leg just clear, tangent, or overlapping.
            for end_y in [29, 30, 31] {
                let mut points = [
                    [10, 30],
                    [30, 50],
                    [50, 30],
                    [50, 20],
                    [40, 10],
                    [34, 10],
                    [30, 14],
                    [30, end_y],
                ];
                for _ in 0..2 {
                    let e = diagonal_board_with_width(points[0], points[7], None, 2, width);
                    let path = clipped_path(&e, 1, 0, width, &points).unwrap();
                    assert_eq!(path.is_some(), end_y == 29, "width {width}, end {end_y}");
                    points.reverse();
                }
            }
        }
    }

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
