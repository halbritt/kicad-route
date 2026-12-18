use super::*;
use crate::model::Input;
use serde_json::json;

fn input() -> Input {
    let project = json!({
        "meta":{"version":3},
        "board":{"design_settings":{"rules":{
            "min_via_diameter":0.3, "min_through_hole_diameter":0.15,
            "min_hole_to_hole":0.1, "allow_blind_buried_vias":false, "allow_microvias":false
        }}},
        "net_settings":{"classes":[{"name":"Default","track_width":0.1,
            "clearance":0.1,"via_diameter":0.3,"via_drill":0.15}]}
    });
    serde_json::from_value(json!({
        "version":1,"layer":"F.Cu","layers":["F.Cu","B.Cu"],"source_id":"a".repeat(64),
        "bounds":{"min":[0,0],"max":[4_000_000,3_000_000]},
        "rules":{"width_nm":100_000,"clearance_nm":100_000,"grid_nm":100_000,"edge_clearance_nm":100_000},
        "project_rules":project.to_string(),
        "nets":[{"id":1,"name":"signal"},{"id":2,"name":"neighbor"}],
        "pads":[
          {"id":"10000000-0000-4000-8000-000000000001","net":1,"at":[1_200_000,1_900_000],
           "layers":["F.Cu"],"shape":{"kind":"rect","half_size_nm":[120_000,200_000]}},
          {"id":"10000000-0000-4000-8000-000000000002","net":1,"at":[3_400_000,800_000],
           "layers":["F.Cu","B.Cu"],"shape":{"kind":"circle","radius_nm":240_000},
           "drill":{"kind":"circle","diameter_nm":200_000}},
          {"id":"10000000-0000-4000-8000-000000000003","net":2,"at":[2_100_000,1_050_000],
           "layers":["F.Cu"],"shape":{"kind":"circle","radius_nm":130_000}},
          {"id":"10000000-0000-4000-8000-000000000004","net":2,"at":[2_300_000,1_500_000],
           "layers":["B.Cu"],"shape":{"kind":"circle","radius_nm":130_000}}
        ],"tracks":[], "max_expansions":100_000
    })).unwrap()
}

fn unit(net: u32, rippable_by_single: bool) -> UnitSpec {
    UnitSpec {
        id: RouteUnitId::SingleNet(net),
        nets: vec![net],
        priority_tier: 1,
        rippable_by_single,
    }
}

const SITE: Point = [1_420_000, 1_050_000];
fn occupied() -> Engine {
    let mut e = Engine::new(input()).unwrap();
    e.transaction(|tx| {
        tx.engine.insert_edges(
            2,
            vec![
                track([2_100_000, 1_050_000], SITE, 0),
                PathEdge::Via(PlacedViaKey {
                    at: SITE,
                    start_layer: 0,
                    end_layer: 1,
                    kind: 0,
                }),
                track(SITE, [2_300_000, 1_500_000], 1),
            ],
        )
    })
    .unwrap();
    assert_eq!(e.components(2).unwrap().len(), 1);
    e
}
fn copper(e: &Engine) -> serde_json::Value {
    json!([
        e.copper.tracks().collect::<Vec<_>>(),
        e.copper.vias().collect::<Vec<_>>()
    ])
}

#[test]
fn moving_an_obstructing_via_restores_both_generated_leads() {
    let mut e = occupied();
    let mut exp = 0;
    e.transaction(|tx| displaced::shove(tx.engine, &[unit(1, true), unit(2, true)], &mut exp, 500))
        .unwrap();
    assert!((1..=500).contains(&exp));
    assert_eq!(e.components(1).unwrap().len(), 1);
    assert_eq!(e.components(2).unwrap().len(), 1);
    let moved = e.copper.net_generated_vias(2);
    assert_eq!(moved.len(), 1);
    assert_ne!(moved[0].at, SITE);
    assert!(e.copper.index_consistent());
}

#[test]
fn stopped_escape_or_protected_neighbor_preserves_the_entire_original_route() {
    for (limit, removable) in [(0, true), (1, true), (500, false)] {
        let mut e = occupied();
        let before = copper(&e);
        let mut exp = 0;
        e.transaction(|tx| {
            displaced::shove(
                tx.engine,
                &[unit(1, true), unit(2, removable)],
                &mut exp,
                limit,
            )
        })
        .unwrap();
        assert!(exp <= limit);
        assert_eq!(copper(&e), before);
        assert!(e.copper.index_consistent());
    }
}

fn fixed(net: u32, start: Point, end: Point) -> crate::model::Track {
    crate::model::Track {
        id: "10000000-0000-4000-8000-000000000005".into(),
        net,
        start,
        end,
        width_nm: 100_000,
        locked: true,
        layer: "F.Cu".into(),
    }
}

#[test]
fn trim_only_the_generated_overhang_past_a_branch() {
    let mut board = input();
    board.pads.truncate(2);
    let junction = [1_800_000, 1_900_000];
    let tap = [2_700_000, 1_900_000];
    let original = fixed(1, board.pads[0].at, junction);
    board.tracks.push(original.clone());
    let mut e = Engine::new(board).unwrap();
    e.transaction(|tx| {
        tx.engine.insert_edges(
            1,
            vec![
                track(junction, [3_400_000, 1_900_000], 0),
                track(tap, [3_400_000, 800_000], 0),
                track([3_400_000, 1_900_000], [3_400_000, 2_500_000], 0),
            ],
        )
    })
    .unwrap();
    let before = copper(&e);
    let mut exp = 0;
    for (limit, removable) in [(1, true), (100, false)] {
        e.transaction(|tx| displaced::pare(tx.engine, &[unit(1, removable)], &mut exp, limit))
            .unwrap();
        assert_eq!(copper(&e), before);
    }
    e.transaction(|tx| displaced::pare(tx.engine, &[unit(1, true)], &mut exp, 100))
        .unwrap();
    assert!((1..=100).contains(&exp));
    assert_eq!(e.components(1).unwrap().len(), 1);
    let tracks = e.copper.net_generated_tracks(1);
    assert_eq!(tracks.len(), 2);
    assert!(tracks.iter().any(|t| t.start == junction && t.end == tap));
    assert_eq!(
        json!(e.copper.tracks().find(|t| t.id == original.id)),
        json!(original)
    );
    assert!(e.copper.index_consistent());
}

#[test]
fn span_search_obeys_its_stop_and_checks_the_detour_against_fixed_copper() {
    use crate::search::sampling::signal_scan::{planar, Planar};
    let mut board = input();
    board.pads.truncate(2);
    let (a, b) = (board.pads[0].at, board.pads[1].at);
    board
        .tracks
        .push(fixed(2, [2_200_000, 160_000], [2_200_000, 2_100_000]));
    let mut e = Engine::new(board).unwrap();
    let mut exp = 19;
    e.transaction(|tx| -> Result<(), Failure> {
        let e = &mut *tx.engine;
        assert!(!e.legal_edge_on(1, 0, a, b)?);
        assert!(planar(e, 1, 0, a, b, &mut exp, 20, Planar::Surface)?.is_none());
        assert_eq!(exp, 20);
        let edges = planar(e, 1, 0, a, b, &mut exp, 500, Planar::Surface)?.unwrap();
        assert!(edges.len() > 1 && exp <= 500);
        e.insert_edges(1, edges)?;
        assert_eq!(e.components(1)?.len(), 1);
        Ok(())
    })
    .unwrap();
    assert!(e.copper.index_consistent());
}

#[test]
fn pad_exit_reservations_skip_prior_copper_and_respect_scope() {
    let mut board = input();
    for p in &mut board.pads {
        p.footprint_ref = Some(format!("U{}", p.net));
    }
    let mut e = Engine::new(board).unwrap();
    let mut exp = 0;
    e.transaction(|tx| -> Result<(), Failure> {
        let e = &mut *tx.engine;
        let units = [unit(1, true), unit(2, false)];
        assert!(reserve(e, &units, &mut exp, 0)?.is_empty());
        let held = reserve(e, &units, &mut exp, 1)?;
        assert_eq!(held, BTreeSet::from([1]));
        assert_eq!(exp, 1);
        let saved = copper(e);
        assert!(reserve(e, &units, &mut exp, 100)?.is_empty());
        assert_eq!(saved, copper(e));
        for net in held {
            e.remove_generated_net(net)?;
        }
        assert_eq!(copper(e), json!([[], []]));
        Ok(())
    })
    .unwrap();
    assert!(e.copper.index_consistent());
}

#[test]
fn detour_around_an_imported_via_keeps_the_source_via_intact() {
    use crate::search::sampling::signal_scan::{planar, Planar};
    let mut board = input();
    board.pads.truncate(2);
    board.pads[1].at[1] = board.pads[0].at[1];
    let (a, b) = (board.pads[0].at, board.pads[1].at);
    let original = crate::model::Via {
        id: "10000000-0000-4000-8000-000000000006".into(),
        net: 2,
        at: [2_200_000, a[1]],
        diameter_nm: 300_000,
        drill_nm: 150_000,
        start_layer: "F.Cu".into(),
        end_layer: "B.Cu".into(),
        kind: ViaKind::Through,
        locked: true,
    };
    board.vias.push(original.clone());
    let mut e = Engine::new(board).unwrap();
    e.transaction(|tx| -> Result<(), Failure> {
        let e = &mut *tx.engine;
        assert!(!e.legal_edge_on(1, 0, a, b)?);
        let mut exp = 0;
        let edges = planar(e, 1, 0, a, b, &mut exp, 500, Planar::Surface)?.unwrap();
        assert!(edges.len() > 1 && exp <= 500);
        e.insert_edges(1, edges)?;
        assert_eq!(e.components(1)?.len(), 1);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        json!(e.copper.vias().collect::<Vec<_>>()),
        json!([original])
    );
    assert!(e.copper.index_consistent());
}
