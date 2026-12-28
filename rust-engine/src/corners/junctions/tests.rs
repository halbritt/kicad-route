use super::*;
use crate::model::{Input, Via, ViaKind};
use serde_json::json;

const A: Point = [10, 10];
const B: Point = [50, 10];
const C: Point = [50, 50];
const D: Point = [80, 50];

fn input() -> Input {
    let mut input:Input=serde_json::from_value(json!({
        "version":1,"source_id":"1".repeat(64),"layer":"F.Cu","bounds":{"min":[0,0],"max":[100,100]},
        "rules":{"width_nm":2,"grid_nm":2,"clearance_nm":1,"edge_clearance_nm":0},
        "nets":[{"id":1,"name":"bus-free"},{"id":2,"name":"obstacle"}],
        "pads":[],"tracks":[],"max_expansions":10000
    })).unwrap();
    for (i, p) in [A, C, D].into_iter().enumerate() {
        input.pads.push(
            serde_json::from_value(json!({
                "id": format!("10000000-0000-4000-8000-{:012}",i+1),
                "net":1,"at":p,"shape":{"kind":"circle","radius_nm":2}
            }))
            .unwrap(),
        );
    }
    input
}

fn track(start: Point, end: Point) -> PathEdge {
    PathEdge::Track {
        start,
        end,
        layer: 0,
    }
}

fn route(engine: &mut Engine) -> Result<(), Failure> {
    engine.insert_edges(1, vec![track(B, A), track(B, C), track(D, C)])
}

fn tracks(e: &Engine) -> Vec<Track> {
    e.copper.generated().cloned().collect()
}

fn segment(start: Point, end: Point) -> Option<Track> {
    Some(Track {
        id: String::new(),
        net: 1,
        layer: "F.Cu".into(),
        start,
        end,
        width_nm: 2,
        locked: false,
    })
}

#[test]
fn straight_shortcuts_chain_in_either_order() {
    let engine = Engine::new(input()).unwrap();
    for end in [[70, 10], [70, 70], [10, 70]] {
        let step = |n| [0, 1].map(|i| A[i] + n * ((end[i] - A[i]) / 3));
        for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2]] {
            let mut pieces = order.map(|i| segment(step(i), step(i + 1)));
            join_straight(
                &engine,
                &[],
                &[],
                &mut pieces,
                &[(0, 0), (1, 0), (2, 0)],
                u64::MAX,
            )
            .unwrap();
            let mut kept = pieces.iter().flatten();
            assert_eq!(far(kept.next().unwrap(), A), Some(end));
            assert!(kept.next().is_none());
        }
    }
}

#[test]
fn straight_shortcuts_preserve_vias_branches_and_width_changes() {
    let engine = Engine::new(input()).unwrap();
    let p = [30, 10];
    let via = Via {
        id: String::new(),
        net: 1,
        locked: false,
        at: p,
        diameter_nm: 6,
        drill_nm: 2,
        start_layer: "F.Cu".into(),
        end_layer: "B.Cu".into(),
        kind: ViaKind::Through,
    };
    let mut wide = segment(p, B);
    wide.as_mut().unwrap().width_nm = 4;
    let edge = Via {
        at: [33, 10],
        ..via.clone()
    };
    for (right, branch, vias) in [
        (segment(p, B), None, vec![&via]),
        (segment(p, B), None, vec![&edge]),
        (segment(p, B), segment(p, [30, 50]), vec![]),
        (segment(p, B), segment([30, 4], [30, 50]), vec![]),
        (wide, None, vec![]),
        (segment(p, [20, 10]), None, vec![]),
        (segment(p, [50, 11]), None, vec![]),
    ] {
        let mut segments = [segment(A, p), right, branch];
        let original = segments.clone();
        join_straight(
            &engine,
            &[],
            &vias,
            &mut segments,
            &[(0, 0), (1, 0)],
            u64::MAX,
        )
        .unwrap();
        assert_eq!(segments, original);
    }

    // The cap touches the rim here, but the endpoint at p lies outside
    // the land. The via center stays anchored on the straight run.
    let inset = Via {
        at: [34, 10],
        ..via
    };
    let mut pieces = [segment(A, p), segment(p, B)];
    join_straight(
        &engine,
        &[],
        &[&inset],
        &mut pieces,
        &[(0, 0), (1, 0)],
        u64::MAX,
    )
    .unwrap();
    let mut kept = pieces.iter().flatten();
    let joined = kept.next().unwrap();
    assert_eq!(far(joined, A), Some(B));
    assert!(geometry::via_anchored_on_track(&inset, joined));
    assert!(kept.next().is_none());
}

#[test]
fn joining_respects_the_optional_stop_and_propagates_the_hard_work_limit() {
    let mut e = Engine::new(input()).unwrap();
    let p = [30, 10];
    let mut pieces = [segment(A, p), segment(p, B)];
    let original = pieces.clone();
    let start = e.work.used();
    let indexes = [(0, 0), (1, 0)];
    join_straight(&e, &[], &[], &mut pieces, &indexes, start).unwrap();
    assert_eq!(pieces, original);
    assert_eq!(e.work.used(), start);
    e.work.set_max_work(start + 1);
    let failure = join_straight(&e, &[], &[], &mut pieces, &indexes, u64::MAX).unwrap_err();
    assert_eq!(failure.status, Status::WorkExhausted);
    assert_eq!(pieces, original);
}

#[test]
fn independent_bends_do_not_split_a_straight_run_or_erase_a_pad_landing() {
    let mid = [30, 30];
    for (landing, forward) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut board = input();
        if landing {
            let mut pad = board.pads[0].clone();
            pad.at = mid;
            pad.id = "10000000-0000-4000-8000-000000000004".into();
            board.pads.push(pad);
        }
        let mut e = Engine::new(board).unwrap();
        e.operation(|tx| {
            let e = &mut *tx.engine;
            // Exercise both insertion directions for the second shortcut.
            let (near, far_end) = if forward { (mid, C) } else { (C, mid) };
            e.insert_edges(
                1,
                vec![
                    track(near, [50, 30]),
                    track([50, 30], far_end),
                    track(A, [30, 10]),
                    track([30, 10], mid),
                    track(C, D),
                ],
            )?;
            super::super::tighten(e, BTreeSet::new())?;
            let after = tracks(e);
            assert_eq!(e.components(1)?.len(), 1);
            assert_eq!(after.len(), if landing { 3 } else { 2 });
            assert_eq!(
                after.iter().filter(|t| far(t, mid).is_some()).count(),
                if landing { 2 } else { 0 }
            );
            assert!(after.iter().any(|t| far(t, C) == Some(D)));
            if !landing {
                assert!(after.iter().any(|t| far(t, A) == Some(C)));
            }
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn reversed_segments_shorten_and_leave_the_third_pad_connected() {
    let mut e = Engine::new(input()).unwrap();
    e.operation(|tx| {
        let e = &mut *tx.engine;
        route(e)?;
        let before = tracks(e);
        super::super::tighten(e, [1].into())?;
        assert_eq!(before, tracks(e));
        super::super::tighten(e, BTreeSet::new())?;
        let after = tracks(e);
        assert_eq!(after.len(), 2);
        assert!(after.iter().any(|t| t.start == A && t.end == C));
        assert!(after.contains(&before[2]));
        assert_eq!(e.components(1)?.len(), 1);
        Ok(())
    })
    .unwrap();
}

#[test]
fn free_angle_elbows_must_shorten_the_path_without_tiny_legs() {
    // The shortest 45-degree path is 92.43 units, longer than the
    // original 90.88 even though the original corner is acute.
    let b = [88, 45];
    let c = [90, 40];
    assert!(dot(A, b, c) > 0);
    assert_eq!(shorter_elbows(A, b, c, 2), None);
    // A one-unit axial tail fails at width two in both directions.
    let bend = [60, 18];
    let end = [51, 50];
    for (p, q) in [(A, end), (end, A)] {
        assert_eq!(shorter_elbows(p, bend, q, 2), None);
        assert!(shorter_elbows(p, bend, q, 1).is_some());
    }
    assert_eq!(shorter_elbows(A, bend, C, 2), Some([C, C]));
}

#[test]
fn trim_intersects_the_original_approach_on_the_integer_grid() {
    let (a, b, c) = ([0, 0], [30, 100], [36, 87]);
    for s in [-1, 1] {
        for swap in [false, true] {
            let map = |p: Point| {
                let [x, y] = if swap { [p[1], p[0]] } else { p };
                [s * x - 50, y - 40]
            };
            assert_eq!(
                trim_approach(map(a), map(b), map(c), 10),
                Some(map([22, 73]))
            );
            assert_eq!(trim_approach(map(a), map(b), map(c), 21), None);
        }
    }
    assert_eq!(trim_approach(a, [0, 100], c, 2), None);
    assert_eq!(trim_approach(a, b, [60, 200], 2), None);
}

#[test]
fn free_angle_elbow_avoids_tracing_the_same_net_on_the_back() {
    let (a, b, c) = ([0, 0], [30, 100], [36, 87]);
    let u = segment(a, b).unwrap();
    let v = segment(b, c).unwrap();
    let ok = |turn: Point, start, end| {
        let left = segment(a, turn).unwrap();
        let right = segment(turn, c).unwrap();
        let mut back = segment(start, end).unwrap();
        back.layer = "B.Cu".into();
        preserves_branches(
            &[Some(u.clone()), Some(v.clone()), Some(back)],
            [0, 1],
            [&u, &v],
            [Some(&left), Some(&right)],
            [a, b, c, turn],
            false,
        )
    };
    let stacked = [0, 51];
    assert!(!ok(stacked, [0, 80], a));
    assert!(!ok(stacked, [0, 1], [0, 3]));
    assert!(ok(stacked, [0, -40], a));
    assert!(ok(stacked, [-20, 10], [20, 10]));
    assert!(ok([22, 73], [0, 80], a));
}

#[test]
fn acute_free_angle_shortcut_keeps_attachments_and_respects_clearance() {
    let corner = [60, 18];
    for obstacle in [
        None,
        Some((1, [35, 14])),
        Some((2, [30, 30])),
        Some((1, corner)),
    ] {
        let mut board = input();
        if let Some((net, at)) = obstacle {
            let mut pad = board.pads[0].clone();
            pad.id = "10000000-0000-4000-8000-000000000004".into();
            pad.net = net;
            pad.at = at;
            board.pads.push(pad);
        }
        let mut engine = Engine::new(board).unwrap();
        engine
            .operation(|tx| {
                let e = &mut *tx.engine;
                e.insert_edges(1, vec![track(corner, A), track(corner, C), track(C, D)])?;
                let original = tracks(e);
                super::super::tighten(e, BTreeSet::new())?;
                let result = tracks(e);
                if obstacle.is_none() {
                    assert_eq!(result.len(), 2);
                    assert!(result.iter().any(|t| far(t, A) == Some(C)));
                    assert!(result.contains(&original[2]));
                } else if obstacle == Some((1, corner)) {
                    assert_eq!(result, original);
                } else {
                    // A direct cut would miss the tap or cross foreign
                    // copper. Trimming the approach avoids both.
                    assert_eq!(result.len(), 3);
                    assert!(result.contains(&original[2]));
                    for p in [A, C] {
                        assert!(result.iter().any(|t| far(t, p) == Some([50, 16])));
                    }
                }
                assert_eq!(e.components(1)?.len(), 1);
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn a_neighbor_or_an_attachment_blocks_the_diagonal() {
    for (net, at) in [(2, [30, 30]), (1, B), (1, [30, 10])] {
        let mut board = input();
        let mut p = board.pads[0].clone();
        p.net = net;
        p.id = "10000000-0000-4000-8000-000000000004".into();
        p.at = at;
        board.pads.push(p);
        let mut e = Engine::new(board).unwrap();
        e.operation(|tx| {
            let e = &mut *tx.engine;
            route(e)?;
            let original = tracks(e);
            super::super::tighten(e, BTreeSet::new())?;
            assert_eq!(original, tracks(e));
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn an_interior_tap_or_new_sharp_angle_keeps_the_original_tracks() {
    for (start, end) in [([30, 10], [30, 4]), (C, [30, 50]), (B, [80, 10])] {
        let mut e = Engine::new(input()).unwrap();
        e.operation(|tx| {
            let e = &mut *tx.engine;
            route(e)?;
            e.insert_edges(1, vec![track(start, end)])?;
            let original = tracks(e);
            super::super::tighten(e, BTreeSet::new())?;
            assert_eq!(original, tracks(e));
            Ok(())
        })
        .unwrap();
    }
}

fn interlayer_input() -> Input {
    let mut board = input();
    board.layers = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]
        .map(str::to_owned)
        .to_vec();
    let boundary = [[5, 5], [95, 5], [95, 95], [5, 95]];
    board.zones.push(
        serde_json::from_value(json!({
            "id":"30000000-0000-4000-8000-000000000001","net":2,
            "layers":["In1.Cu","In2.Cu"],"connection":"solid","refillable":true,"filled":true,
            "outer":boundary,
            "layer_fills":[{"layer":"In1.Cu","polygons":[{"outer":boundary}]},
                           {"layer":"In2.Cu","polygons":[{"outer":boundary}]}]
        }))
        .unwrap(),
    );
    board
}

#[test]
fn interlayer_pours_keep_the_first_pass_channels_for_stitching() {
    let board = interlayer_input();
    let mut e = Engine::new(board).unwrap();
    assert!(e.has_multilayer_refill);
    e.operation(|tx| {
        let e = &mut *tx.engine;
        route(e)?;
        let original = tracks(e);
        super::super::tighten(e, BTreeSet::new())?;
        assert_eq!(original, tracks(e));
        super::super::after_refill(e, [1].into())?;
        assert_eq!(original, tracks(e));
        super::super::after_refill(e, BTreeSet::new())?;
        assert_eq!(tracks(e).len(), 2);
        assert_eq!(e.components(1)?.len(), 1);
        Ok(())
    })
    .unwrap();
}

fn adjacent_joins(depth: usize, journal: usize) -> Engine {
    let mut board = interlayer_input();
    board.limits.max_depth = depth;
    board.limits.max_journal_entries = journal;
    board.pads[0].at = [15, 10];
    let mut e = Engine::new(board).unwrap();
    e.operation(|tx| {
        tx.engine.insert_edges(
            1,
            vec![
                track([15, 10], [20, 10]),
                track([20, 10], [20, 50]),
                track([20, 50], C),
                track(D, C),
            ],
        )
    })
    .unwrap();
    e
}

#[test]
fn shared_leg_allows_a_second_shortcut_after_refill() {
    let mut e = adjacent_joins(8, 50);
    e.operation(|tx| {
        let e = &mut *tx.engine;
        let before = tracks(e);
        super::super::tighten(e, BTreeSet::new())?;
        assert_eq!(tracks(e), before);
        super::super::after_refill(e, BTreeSet::new())?;
        let after = tracks(e);
        assert_eq!(after.len(), 4);
        assert!(after.iter().any(|t| far(t, [15, 10]) == Some([20, 15])));
        assert!(
            after.iter().any(|t| far(t, [20, 20]) == Some(C)),
            "{after:?}"
        );
        assert!(after.iter().any(|t| far(t, C) == Some(D)));
        assert_eq!(e.components(1)?.len(), 1);
        Ok(())
    })
    .unwrap();
}

#[test]
fn second_sweep_exhaustion_restores_the_limit_and_first_edits() {
    let mut e = adjacent_joins(8, 50);
    e.operation(|tx| {
        let e = &mut *tx.engine;
        let pads = BTreeMap::from([(1, vec![0, 1, 2])]);
        let empty = BTreeSet::new();
        let edges = Boundaries::build(e)?;
        let original = tracks(e);
        assert!(sweep(e, &pads, &empty, &empty, Some(&edges))?.changed);
        let first = tracks(e);
        assert_ne!(first, original);
        let start = e.work_used();
        let limit = start + 256;
        let full = e.limits().max_work;
        e.work.set_max_work(limit);
        revisit(e, &pads, &empty, &empty, &edges)?;
        assert_eq!(e.limits().max_work, limit);
        assert!(e.work_used() > start && e.work_used() <= start + 32);
        assert_eq!(tracks(e), first);
        e.work.set_max_work(full);
        revisit(e, &pads, &empty, &empty, &edges)?;
        assert_eq!(e.limits().max_work, full);
        assert_ne!(tracks(e), first);
        assert_eq!(e.components(1)?.len(), 1);
        Ok(())
    })
    .unwrap();
}

#[test]
fn secondary_edits_keep_the_first_sweep_under_transaction_limits() {
    for (depth, journal) in [(2, 50), (8, 6)] {
        let mut e = adjacent_joins(depth, journal);
        e.operation(|tx| {
            let e = &mut *tx.engine;
            super::super::after_refill(e, BTreeSet::new())?;
            let kept = tracks(e);
            assert_eq!(kept.len(), 4);
            assert!(kept.iter().any(|t| far(t, [15, 10]) == Some([20, 15])));
            assert!(kept.iter().any(|t| far(t, [20, 50]) == Some(C)));
            assert_eq!(e.components(1)?.len(), 1);
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn moving_a_via_connection_is_forbidden() {
    let mut board = input();
    board.layers = vec!["F.Cu".into(), "B.Cu".into()];
    let mut e = Engine::new(board).unwrap();
    e.operation(|tx| {
        let e = &mut *tx.engine;
        route(e)?;
        e.copper.insert_via(
            Via {
                id: String::new(),
                net: 1,
                at: B,
                diameter_nm: 6,
                drill_nm: 2,
                start_layer: "F.Cu".into(),
                end_layer: "B.Cu".into(),
                kind: ViaKind::Through,
                locked: false,
            },
            &e.work,
        )?;
        let original = tracks(e);
        let via = e.copper.vias().next().unwrap().clone();
        super::super::tighten(e, BTreeSet::new())?;
        assert_eq!(original, tracks(e));
        assert_eq!(e.copper.vias().collect::<Vec<_>>(), vec![&via]);
        Ok(())
    })
    .unwrap();
}

#[test]
fn rejected_shortcut_restores_the_net_and_its_index() {
    let mut e = Engine::new(input()).unwrap();
    e.operation(|tx| {
        let e = &mut *tx.engine;
        route(e)?;
        let original = tracks(e);
        let edit = Edit {
            old: original.clone(),
            new: vec![track(A, C)],
        };
        let result = e.transaction(|tx| apply(tx.engine, 1, edit));
        assert_eq!(
            Failure::from(result.unwrap_err()).status,
            Status::Unroutable
        );
        assert_eq!(original, tracks(e));
        assert!(e.copper.index_consistent());
        let full = e.limits().max_work;
        e.work.set_max_work(e.work.used() + 8);
        let limited = shorten(
            e,
            &[(1, vec![0, 1, 2])].into(),
            &BTreeSet::new(),
            &BTreeSet::new(),
            Stage::Routing,
        )
        .unwrap_err();
        assert_eq!(limited.status, Status::WorkExhausted);
        assert_eq!(original, tracks(e));
        e.work.set_max_work(full);
        Ok(())
    })
    .unwrap();
}

#[test]
fn both_shortest_routes_are_available_for_unequal_legs() {
    assert_eq!(alternatives(A, B, [50, 40]), Some([[40, 40], [20, 10]]));
    assert_eq!(alternatives(A, B, [40, 20]), Some([[20, 20], [30, 10]]));
    assert_eq!(alternatives(A, B, [60, 20]), None);
    assert_eq!(alternatives(A, B, [40, 22]), None);
}

const RETURN_PAD: Point = [80, 85];

fn blocked_front() -> Input {
    let mut board = input();
    board.layers = vec!["F.Cu".into(), "B.Cu".into()];
    board.pads[2].at = RETURN_PAD;
    board.pads[2].layers = vec!["B.Cu".into()];
    let mut p = board.pads[0].clone();
    p.net = 2;
    p.id = "10000000-0000-4000-8000-000000000004".into();
    p.at = [30, 30];
    board.pads.push(p);
    board
}

fn connect_return_pad(e: &mut Engine) -> Result<(), Failure> {
    e.copper.insert_via(
        Via {
            id: String::new(),
            locked: false,
            net: 1,
            at: D,
            diameter_nm: 6,
            drill_nm: 2,
            start_layer: "F.Cu".into(),
            end_layer: "B.Cu".into(),
            kind: ViaKind::Through,
        },
        &e.work,
    )?;
    e.insert_edges(
        1,
        vec![PathEdge::Track {
            start: D,
            end: RETURN_PAD,
            layer: 1,
        }],
    )?;
    assert_eq!(e.components(1)?.len(), 1);
    Ok(())
}

#[test]
fn partial_cut_keeps_both_approaches_when_the_long_diagonal_is_blocked() {
    let mut engine = Engine::new(blocked_front()).unwrap();
    engine
        .operation(|tx| {
            let e = &mut *tx.engine;
            route(e)?;
            connect_return_pad(e)?;
            let before = tracks(e);
            let via = e.copper.vias().next().unwrap().clone();
            assert!(!e.legal_edge_on(1, 0, A, C)?);
            super::super::tighten(e, [1].into())?;
            assert_eq!(before, tracks(e));
            super::super::tighten(e, BTreeSet::new())?;
            let after = tracks(e);
            let length = |ts: &[Track]| {
                ts.iter()
                    .map(|t| ((t.end[0] - t.start[0]) as f64).hypot((t.end[1] - t.start[1]) as f64))
                    .sum::<f64>()
            };
            assert!(length(&after) < length(&before));
            assert_eq!(after.len(), before.len() + 1);
            assert!(!after.iter().any(|t| far(t, B).is_some()));
            let x = after.iter().find_map(|t| far(t, A)).unwrap();
            let y = after
                .iter()
                .find_map(|t| far(t, C).filter(|&p| p != D))
                .unwrap();
            assert_eq!(x[1], A[1]);
            assert_eq!(y[0], C[0]);
            assert!(x[0] >= A[0] + 2 && y[1] <= C[1] - 2);
            assert_eq!(y[1] - x[1], y[0] - x[0]);
            assert!(after.iter().any(|t| far(t, x) == Some(y)));
            assert!(e.legal_edge_on(1, 0, x, y)?);
            assert_eq!(e.components(1)?.len(), 1);
            assert_eq!(e.copper.vias().collect::<Vec<_>>(), vec![&via]);
            for t in &before {
                if far(t, D).is_some() {
                    assert!(after.contains(t));
                }
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn partial_cut_never_takes_an_interior_contact_or_exceeds_item_capacity() {
    enum Block {
        FullBoard,
        Pad,
        Tap,
    }
    for block in [Block::FullBoard, Block::Pad, Block::Tap] {
        let mut board = blocked_front();
        match block {
            Block::FullBoard => board.limits.max_items = board.item_count() + 5,
            Block::Pad => {
                let mut p = board.pads[0].clone();
                p.id = "10000000-0000-4000-8000-000000000005".into();
                p.at = B;
                board.pads.push(p);
            }
            Block::Tap => {}
        }
        let mut engine = Engine::new(board).unwrap();
        engine
            .operation(|tx| {
                let e = &mut *tx.engine;
                route(e)?;
                connect_return_pad(e)?;
                if matches!(block, Block::Tap) {
                    e.insert_edges(1, vec![track([49, 10], [49, 4])])?;
                }
                let before = tracks(e);
                super::super::tighten(e, BTreeSet::new())?;
                assert_eq!(before, tracks(e));
                assert_eq!(e.components(1)?.len(), 1);
                assert!(e.copper.index_consistent());
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn perpendicular_diagonals_keep_their_landings_and_obey_the_probe_limit() {
    let (a, b) = ([10, 50], [30, 30]);
    let mut board = blocked_front();
    board.pads[0].at = a;
    board.pads[3].at = [30, 50];
    let mut engine = Engine::new(board).unwrap();
    engine
        .operation(|tx| {
            let e = &mut *tx.engine;
            e.insert_edges(1, vec![track(b, a), track(C, b), track(C, D)])?;
            connect_return_pad(e)?;
            assert!(!e.legal_edge_on(1, 0, a, C)?);
            let pins = [0, 1, 2];
            assert!(plan(e, 1, &pins, e.work.used(), None)?.is_none());
            let edit = plan(e, 1, &pins, e.limits().max_work, None)?.unwrap();
            assert_eq!((edit.old.len(), edit.new.len()), (2, 3));
            apply(e, 1, edit)?;
            let after = tracks(e);
            let x = after.iter().find_map(|t| far(t, a)).unwrap();
            let y = after
                .iter()
                .find_map(|t| far(t, C).filter(|&p| p != D))
                .unwrap();
            assert!(x[0] > a[0] && y[0] < C[0] && x[0] < y[0]);
            assert_eq!(x[1], y[1]);
            assert_eq!(x[0] - a[0], a[1] - x[1]);
            assert_eq!(C[0] - y[0], C[1] - y[1]);
            assert!(after.iter().any(|t| far(t, x) == Some(y)));
            assert!(e.copper.index_consistent());
            assert_eq!(e.components(1)?.len(), 1);
            Ok(())
        })
        .unwrap();
}

#[test]
fn rolling_back_a_partial_cut_restores_original_geometry_and_index() {
    let mut engine = Engine::new(blocked_front()).unwrap();
    engine
        .operation(|tx| {
            let e = &mut *tx.engine;
            route(e)?;
            connect_return_pad(e)?;
            let before = tracks(e);
            let via = e.copper.vias().next().unwrap().clone();
            let edit = plan(e, 1, &[0, 1, 2], e.limits().max_work, None)?.unwrap();
            let r = e.transaction(|tx| {
                apply(tx.engine, 1, edit)?;
                assert_eq!(tracks(tx.engine).len(), before.len() + 1);
                Err::<(), _>(Failure::new(Status::Unroutable, "reject this trial"))
            });
            assert_eq!(Failure::from(r.unwrap_err()).status, Status::Unroutable);
            assert_eq!(tracks(e), before);
            assert_eq!(e.copper.vias().collect::<Vec<_>>(), vec![&via]);
            assert!(e.copper.index_consistent());
            Ok(())
        })
        .unwrap();
}

#[test]
fn deferred_joins_preserve_opposite_spans_and_avoid_straight_splits() {
    let u = segment(A, B).unwrap();
    let v = segment(B, C).unwrap();
    let shortcut = segment(A, C).unwrap();
    let check = |stage, other: Track| {
        preserves_branches(
            &[Some(u.clone()), Some(v.clone()), Some(other)],
            [0, 1],
            [&u, &v],
            [Some(&shortcut), None],
            [A, B, C, C],
            stage,
        )
    };
    let mut back = shortcut.clone();
    back.layer = "In1.Cu".into();
    assert!(check(false, back.clone()));
    assert!(!check(true, back));
    let next = segment(C, [60, 60]).unwrap();
    assert!(check(false, next.clone()));
    assert!(!check(true, next));
    assert!(check(true, segment(C, D).unwrap()));
}

#[test]
fn deferred_cut_never_creates_a_leg_shorter_than_its_width() {
    let mut board = input();
    // The endpoints differ by 40 and 39. Either full shortcut needs a
    // one-unit leg, although each original leg is wider than that gap.
    board.pads[1].at = [50, 49];
    board.layers = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]
        .map(str::to_owned)
        .to_vec();
    let mut e = Engine::new(board).unwrap();
    e.operation(|tx| {
        let e = &mut *tx.engine;
        let c = [50, 49];
        e.insert_edges(1, vec![track(A, B), track(B, c), track(c, D)])?;
        let stop = e.limits().max_work;
        let edges = Boundaries::build(e)?;
        assert!(plan(e, 1, &[0, 1, 2], stop, Some(&edges))?.is_none());
        Ok(())
    })
    .unwrap();
}

#[test]
fn diagonal_jog_checks_taps_terminals_and_clearance() {
    for guard in [
        "clean",
        "contact",
        "pad",
        "via",
        "clearance",
        "fixed",
        "interior",
        "unchanged",
    ] {
        let mut q = input();
        q.layers = vec!["F.Cu".into(), "B.Cu".into()];
        if guard != "pad" {
            q.pads[1].at = [20, 10];
        }
        if guard == "clearance" {
            let mut p = q.pads[1].clone();
            p.at = [40, 20];
            p.id = "20000000-0000-4000-8000-000000000005".into();
            p.net = 2;
            q.pads.push(p);
        }
        let boundary = matches!(guard, "interior" | "unchanged");
        if boundary {
            q.layers = vec![
                "F.Cu".into(),
                "In1.Cu".into(),
                "In2.Cu".into(),
                "B.Cu".into(),
            ];
            let outline = [[5, 5], [95, 5], [95, 95], [5, 95]];
            let fill = if guard == "interior" {
                [[38, 17], [42, 17], [42, 24], [38, 24]]
            } else {
                outline
            };
            q.zones.push(
                serde_json::from_value(json!({
            "id":"30000000-0000-4000-8000-000000000001","net":2,
            "layers":["In1.Cu","In2.Cu"],"connection":"solid","refillable":true,"filled":true,
            "outer":outline,"layer_fills":[{"layer":"In1.Cu","polygons":[{"outer":fill}]},
            {"layer":"In2.Cu","polygons":[{"outer":outline}]}]}))
                .unwrap(),
            );
        }
        let mut e = Engine::new(q).unwrap();
        e.operation(|tx| {
            let e = &mut *tx.engine;
            route(e)?;
            if guard == "contact" {
                e.insert_edges(1, vec![track([50, 22], [73, 22])])?;
            }
            if guard == "via" {
                e.copper.insert_via(
                    Via {
                        id: String::new(),
                        net: 1,
                        at: B,
                        diameter_nm: 6,
                        drill_nm: 2,
                        start_layer: "F.Cu".into(),
                        end_layer: "B.Cu".into(),
                        kind: ViaKind::Through,
                        locked: false,
                    },
                    &e.work,
                )?;
            }
            let before = tracks(e);
            let cost = e.work_used();
            let fixed = if guard == "fixed" {
                BTreeSet::from([1])
            } else {
                BTreeSet::new()
            };
            let edges = Boundaries::build(e)?;
            steps::shorten(
                e,
                &BTreeMap::from([(1, vec![0, 1, 2])]),
                &fixed,
                &BTreeSet::new(),
                steps::Placement::Centered(&edges),
            )?;
            assert!(e.work_used() > cost);
            let after = tracks(e);
            if matches!(guard, "clean" | "unchanged") {
                assert_eq!(after.len(), 3);
                assert!(
                    after.iter().any(|t| far(t, [30, 10]) == Some([70, 50])),
                    "{guard}"
                );
                assert_eq!(e.components(1)?.len(), 1);
            } else {
                assert_eq!(before, after, "{guard}");
            }
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn diagonal_jog_can_shift_away_from_an_obstacle_with_both_approaches_intact() {
    // The middle crossing at (50, 30) goes through a pad on a different
    // net. Sliding the diagonal toward C leaves both original tangents.
    for guard in ["clear", "tap", "reference"] {
        let mut q = input();
        q.layers = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]
            .map(String::from)
            .to_vec();
        q.pads[1].at = [14, 10];
        let mut obstacle = q.pads[1].clone();
        obstacle.at = [40, 20];
        obstacle.id = "20000000-0000-4000-8000-000000000005".into();
        obstacle.net = 2;
        q.pads.push(obstacle);
        if guard == "reference" {
            // The shifted diagonal crosses this island twice. Neither
            // approach nor the original middle leg crossed its boundary.
            let island = [[25, 15], [31, 15], [31, 19], [25, 19]];
            q.zones.push(
                serde_json::from_value(json!({
                    "id":"30000000-0000-4000-8000-000000000001","net":2,
                    "layers":["In1.Cu"],"connection":"solid","refillable":true,"filled":true,
                    "outer":island,"layer_fills":[{"layer":"In1.Cu","polygons":[{"outer":island}]}]
                }))
                .unwrap(),
            );
        }
        let mut e = Engine::new(q).unwrap();
        e.operation(|tx| {
            let e = &mut *tx.engine;
            route(e)?;
            if guard == "tap" {
                e.insert_edges(1, vec![track([50, 24], [68, 24])])?;
            }
            assert!(!e.legal_edge_on(1, 0, [30, 10], [70, 50])?);
            assert!(e.legal_edge_on(1, 0, [21, 10], [61, 50])?);
            let before = tracks(e);
            let edges = Boundaries::build(e)?;
            let pads = BTreeMap::from([(1, vec![0, 1, 2])]);
            let fixed = BTreeSet::new();
            let vias = BTreeSet::new();
            let run =
                |e: &mut Engine, placement| steps::shorten(e, &pads, &fixed, &vias, placement);
            let first = run(e, steps::Placement::Centered(&edges))?;
            assert!(!first.changed && first.blocked_jog);
            assert_eq!(before, tracks(e));
            if guard == "clear" {
                let start = e.work_used();
                let limit = e.limits().max_work;
                let exhausted = optional(e, |e| {
                    let step = run(e, steps::Placement::Shifted(&edges))?;
                    assert!(step.changed);
                    e.work.charge(e.work.remaining() + 1)?;
                    Ok(step)
                })?;
                assert!(!exhausted.changed);
                assert_eq!(tracks(e), before);
                assert_eq!(e.limits().max_work, limit);
                assert!(e.work_used() > start && e.work_used() <= start + (limit - start) / 8);
                let cancel = optional(e, |e| {
                    assert!(run(e, steps::Placement::Shifted(&edges))?.changed);
                    Err(Failure::new(
                        Status::Cancelled,
                        "cancel after moving the diagonal",
                    ))
                });
                assert!(matches!(cancel,Err(f) if f.status==Status::Cancelled));
                assert_eq!(tracks(e), before);
                assert_eq!(e.limits().max_work, limit);
            }
            let changed = optional(e, |e| run(e, steps::Placement::Shifted(&edges)))?.changed;
            let after = tracks(e);
            if guard != "clear" {
                assert!(!changed);
                assert_eq!(before, after);
            } else {
                assert!(
                    changed,
                    "a clear offset exists beside the blocked middle diagonal"
                );
                assert_eq!(after.len(), 3);
                assert!(after.iter().any(|t| far(t, A) == Some([21, 10])));
                assert!(after.iter().any(|t| far(t, [21, 10]) == Some([61, 50])));
                assert!(after.iter().any(|t| far(t, D) == Some([61, 50])));
                assert_eq!(e.components(1)?.len(), 1);
            }
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn return_leg_keeps_approaches_taps_and_reference_copper() {
    // Both arms go left from B and C. The full inward shift would
    // cut through the end pad. A smaller one clears all three pads.
    for guard in [
        "free",
        "tap",
        "landing",
        "reference",
        "clearance",
        "fixed",
        "storage",
        "budget",
    ] {
        let mut board = input();
        board.layers = ["F.Cu", "B.Cu"].map(String::from).to_vec();
        let end = [26, 50];
        board.pads[1].at = [14, 10];
        board.pads[2].at = end;
        if guard == "reference" {
            let island = [[31, 20], [41, 20], [41, 40], [31, 40]];
            board.zones.push(
                serde_json::from_value(json!({
                    "id":"30000000-0000-4000-8000-000000000001","net":2,
                    "layers":["B.Cu"],"connection":"solid","refillable":true,"filled":true,
                    "outer":island,"layer_fills":[{"layer":"B.Cu","polygons":[{"outer":island}]}]
                }))
                .unwrap(),
            );
        }
        if guard == "clearance" {
            let mut obstacle = board.pads[0].clone();
            obstacle.at = [36, 30];
            obstacle.net = 2;
            obstacle.id = "20000000-0000-4000-8000-000000000005".into();
            board.pads.push(obstacle);
        }
        let mut engine = Engine::new(board).unwrap();
        engine
            .operation(|tx| {
                let e = &mut *tx.engine;
                e.insert_edges(1, vec![track(B, A), track(B, C), track(end, C)])?;
                if guard == "tap" {
                    e.insert_edges(1, vec![track([50, 22], [73, 22])])?;
                }
                let before = tracks(e);
                let pads = BTreeMap::from([(1, vec![0, 1, 2])]);
                let fixed = if guard == "fixed" {
                    BTreeSet::from([1])
                } else {
                    BTreeSet::new()
                };
                let attempted = std::cell::Cell::new(false);
                let near = |e: &Engine, t: &Track| {
                    attempted.set(true);
                    match guard {
                        "storage" => e.work.search_storage(usize::MAX)?,
                        "budget" => e.work.charge(e.work.remaining() + 1)?,
                        _ => (),
                    }
                    Ok(guard == "landing" && far(t, A).is_some())
                };
                let sweep = steps::shorten(
                    e,
                    &pads,
                    &fixed,
                    &BTreeSet::new(),
                    steps::Placement::Landings(&near),
                )?;
                let after = tracks(e);
                if matches!(guard, "storage" | "budget") {
                    assert!(attempted.get());
                }
                if guard == "free" {
                    assert!(sweep.changed, "the middle segment can move toward the pads");
                    assert_eq!(after.len(), 3);
                    assert!(after.iter().any(|t| far(t, A) == Some([39, 10])));
                    assert!(after.iter().any(|t| far(t, [39, 10]) == Some([39, 50])));
                    assert!(after.iter().any(|t| far(t, end) == Some([39, 50])));
                } else {
                    assert!(!sweep.changed, "{guard}");
                    assert_eq!(after, before, "{guard}");
                }
                assert!(e.copper.index_consistent());
                assert_eq!(e.components(1)?.len(), 1);
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn return_leg_never_displaces_a_diagonal_on_a_shared_arm() {
    let mut q = input();
    q.layers = ["F.Cu", "B.Cu"].map(String::from).to_vec();
    q.pads[1].at = [14, 10];
    let d = [26, 50];
    let end = [26, 90];
    q.pads[2].at = end;
    // A-B-C-D can move left, but B-C-D-end can lose both right angles.
    // Reversing the insertion order must not change the choice.
    for reverse in [false, true] {
        let mut engine = Engine::new(q.clone()).unwrap();
        engine
            .operation(|tx| {
                let e = &mut *tx.engine;
                let mut path = vec![track(A, B), track(B, C), track(C, d), track(d, end)];
                if reverse {
                    path.reverse();
                }
                e.insert_edge_batch(1, path, false)?;
                let pass = steps::shorten(
                    e,
                    &BTreeMap::from([(1, vec![0, 1, 2])]),
                    &BTreeSet::new(),
                    &BTreeSet::new(),
                    steps::Placement::Landings(&|_, _| Ok(false)),
                )?;
                assert!(pass.changed);
                let after = tracks(e);
                assert_eq!(after.len(), 4);
                let (x, y) = ([50, 38], [26, 62]);
                for (a, b) in [(A, B), (B, x), (x, y), (y, end)] {
                    assert!(after.iter().any(|t| far(t, a) == Some(b)));
                }
                assert_eq!(e.components(1)?.len(), 1);
                Ok(())
            })
            .unwrap();
    }
}

fn blocked_stack(spare: bool, crossing: bool) -> Engine {
    let mut board = blocked_front();
    let stack = interlayer_input();
    board.layers = stack.layers;
    board.zones = stack.zones;
    if crossing {
        // Both old legs run outside this reference island. Any bevel
        // intersects it or touches its upper right corner.
        board.zones[0].layer_fills[0].polygons[0].outer =
            vec![[5, 11], [49, 11], [49, 95], [5, 95]];
    }
    let end = [45, 85];
    board.pads[2].at = end;
    let mut e = Engine::new(board).unwrap();
    e.operation(|tx| {
        let e = &mut *tx.engine;
        route(e)?;
        e.copper.insert_via(
            Via {
                id: String::new(),
                locked: false,
                net: 1,
                at: D,
                diameter_nm: 6,
                drill_nm: 2,
                start_layer: "F.Cu".into(),
                end_layer: "B.Cu".into(),
                kind: ViaKind::Through,
            },
            &e.work,
        )?;
        let back = |start, end| PathEdge::Track {
            start,
            end,
            layer: 3,
        };
        let legs = if spare {
            vec![back(D, RETURN_PAD), back(RETURN_PAD, end)]
        } else {
            vec![back(D, end)]
        };
        e.insert_edges(1, legs)?;
        assert_eq!(e.components(1)?.len(), 1);
        Ok(())
    })
    .unwrap();
    e
}

#[test]
fn late_bevel_uses_a_segment_freed_on_the_same_net() {
    for (spare, crossing) in [(false, false), (true, true), (true, false)] {
        let mut e = blocked_stack(spare, crossing);
        e.operation(|tx| {
            let e = &mut *tx.engine;
            let before = tracks(e);
            let via = e.copper.generated_vias().next().unwrap().clone();
            super::super::after_refill(e, BTreeSet::new())?;
            let after = tracks(e);
            let bevel = spare && !crossing;
            let line = |a, b| after.iter().any(|t| far(t, a) == Some(b));
            assert_eq!(after.len(), 4 + usize::from(bevel));
            assert!(after.len() <= before.len());
            assert!(line(D, [45, 85]) && line(C, D));
            assert_eq!(line(A, B), !bevel);
            assert_eq!(line(B, C), !bevel);
            if bevel {
                // The full diagonal is blocked by the pad at (30,30).
                assert!(line(A, [31, 10]) && line([31, 10], [50, 29]) && line([50, 29], C));
            }
            assert_eq!(e.copper.generated_vias().collect::<Vec<_>>(), vec![&via]);
            assert!(e.copper.index_consistent());
            assert_eq!(e.components(1)?.len(), 1);
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn late_bevel_respects_taps_and_keeps_an_unchanged_net_out_of_the_budget() {
    for tap in [false, true] {
        let mut e = blocked_stack(true, false);
        e.operation(|tx| {
            let e = &mut *tx.engine;
            let branch = [[49, 10], [49, 4]];
            if tap {
                e.insert_edges(1, vec![track(branch[0], branch[1])])?;
            }
            let before = tracks(e);
            super::super::after_refill(e, [1].into())?;
            assert_eq!(before, tracks(e));
            super::super::after_refill(e, BTreeSet::new())?;
            let after = tracks(e);
            let line = |a, b| after.iter().any(|t| far(t, a) == Some(b));
            assert!(line(D, [45, 85]));
            assert_eq!(line(A, B), tap);
            assert_eq!(line(B, C), tap);
            if tap {
                assert!(line(branch[0], branch[1]));
                assert_eq!(before.len(), after.len() + 1);
            }
            assert_eq!(e.components(1)?.len(), 1);
            assert!(e.copper.index_consistent());
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn late_bevel_uses_only_the_net_that_freed_space_and_rolls_back_on_exhaustion() {
    let mut e = blocked_stack(false, false);
    e.operation(|tx| {
        let e = &mut *tx.engine;
        let pads = BTreeMap::from([(1, vec![0, 1, 2])]);
        let edges = Boundaries::build(e)?;
        let count = e.copper.generated_item_count();
        let n = e.copper.generated_counts(1).0;
        let first = tracks(e);
        // A release on some other net gives this board room, but this
        // net has exactly as many tracks as it started with.
        late::finish(e, &pads, &edges, vec![(1, n)], count + 1)?;
        assert_eq!(tracks(e), first);
        let prior = vec![(1, n + 1)];
        let start = e.work_used();
        let full = e.limits().max_work;
        let limit = start + 256;
        e.work.set_max_work(limit);
        late::finish(e, &pads, &edges, prior.clone(), count + 1)?;
        assert!(e.work_used() > start && e.work_used() <= start + 32);
        assert_eq!(e.limits().max_work, limit);
        assert_eq!(tracks(e), first);
        assert!(e.copper.index_consistent());
        e.work.set_max_work(full);
        late::finish(e, &pads, &edges, prior, count + 1)?;
        assert_eq!(tracks(e).len(), n + 1);
        assert_eq!(e.components(1)?.len(), 1);
        assert!(e.copper.index_consistent());
        Ok(())
    })
    .unwrap();
}
