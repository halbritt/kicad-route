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

#[test]
fn interlayer_pours_keep_the_first_pass_channels_for_stitching() {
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
    let mut e = Engine::new(board).unwrap();
    assert!(e.has_multilayer_refill);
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
