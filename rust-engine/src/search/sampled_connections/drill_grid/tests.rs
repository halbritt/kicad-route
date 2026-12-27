use super::*;
use crate::model::{Input, OutlinePolygon};
use serde_json::json;

fn layout() -> Input {
    let layers = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"];
    let project = json!({
        "meta":{"version":3},
        "board":{"design_settings":{"rules":{
            "min_via_diameter":0.3, "min_through_hole_diameter":0.15,
            "min_via_annular_width":0.05,"min_hole_to_hole":0.1
        }}},
        "net_settings":{"classes":[{"name":"Default","track_width":0.1,
            "clearance":0.1,"via_diameter":0.3,"via_drill":0.15}]}
    });
    let pads: Vec<_> = [
        (1, 900_000, 3_500_000),
        (1, 5_100_000, 3_500_000),
        (1, 3_100_000, 4_400_000),
        (2, 900_000, 1_000_000),
        (2, 5_100_000, 1_000_000),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (net, x, y))| {
        json!({
          "id":format!("00000000-0000-4000-8000-{:012}",i+1),"net":net,"at":[x,y],
          "layers":layers,"shape":{"kind":"circle","radius_nm":240_000},
          "drill":{"kind":"circle","diameter_nm":200_000}
        })
    })
    .collect();
    let left = json!({"outer":[[400_000,400_000],[2_600_000,400_000],[2_600_000,1_800_000],[400_000,1_800_000]]});
    let right = json!({"outer":[[3_400_000,400_000],[5_600_000,400_000],[5_600_000,1_800_000],[3_400_000,1_800_000]]});
    serde_json::from_value(json!({
        "version":1,"layer":"F.Cu","layers":layers,"source_id":"b".repeat(64),
        "bounds":{"min":[0,0],"max":[6_000_000,5_000_000]},
        "rules":{"width_nm":100_000,"clearance_nm":100_000,"grid_nm":100_000,"edge_clearance_nm":100_000},
        "project_rules":project.to_string(),"max_expansions":100_000,
        "nets":[{"id":1,"name":"data"},{"id":2,"name":"supply"}],
        "pads":pads,"tracks":[],
        "zones":[{"id":"00000000-0000-4000-8000-000000000010","net":2,
            "layers":["In1.Cu","In2.Cu"],"connection":"solid","refillable":true,"filled":true,
            "outer":[[400_000,400_000],[5_600_000,400_000],[5_600_000,1_800_000],[400_000,1_800_000]],
            "layer_fills":[{"layer":"In1.Cu","polygons":[left,right]},
                {"layer":"In2.Cu","polygons":[left,right]}]}]
    })).unwrap()
}

fn unit(net: u32) -> UnitSpec {
    UnitSpec {
        id: RouteUnitId::SingleNet(net),
        nets: vec![net],
        priority_tier: 1,
        rippable_by_single: true,
    }
}

#[test]
fn channel_center_is_reserved_before_filling_regular_rows() {
    let mut input = layout();
    input.pads[1].at[0] = 1_800_000;
    let e = Engine::new(input).unwrap();
    let x = axis(&e, e.input.bounds, 0, 200_001, 150_000).unwrap();
    assert!(x.contains(&1_350_000));
    assert!(x.windows(2).all(|p| p[1] - p[0] >= 200_001));
}

#[test]
fn drill_tree_connects_three_terminals_and_leaves_planes_for_refill() {
    let mut e = Engine::new(layout()).unwrap();
    let mut count = 0;
    e.transaction(|tx| seed(tx.engine, &[unit(1), unit(2)], &mut count, 10_000))
        .unwrap();
    assert!((1..=10_000).contains(&count));
    assert_eq!(e.components(1).unwrap().len(), 1);
    assert_eq!(e.components(2).unwrap().len(), 2);
    assert!(e.copper.generated().all(|t| t.net == 1));
}

#[test]
fn repair_uses_the_pours_layers_and_preserves_first_pass_copper() {
    let mut e = Engine::new(layout()).unwrap();
    e.transaction(|tx| {
        tx.engine.insert_edges(
            1,
            vec![track([900_000, 3_500_000], [5_100_000, 3_500_000], 0)],
        )
    })
    .unwrap();
    let old = e.copper.generated().next().unwrap().clone();
    let mut count = 50;
    e.transaction(|tx| seed(tx.engine, &[unit(1), unit(2)], &mut count, 10_000))
        .unwrap();
    assert!((51..=10_000).contains(&count));
    assert_eq!(e.components(2).unwrap().len(), 1);
    assert!(e
        .copper
        .generated()
        .any(|t| t.id == old.id && t.start == old.start && t.end == old.end));
    let added: Vec<_> = e.copper.generated().filter(|t| t.net == 2).collect();
    assert!(!added.is_empty());
    assert!(added
        .iter()
        .all(|t| matches!(t.layer.as_str(), "In1.Cu" | "In2.Cu")));
}

#[test]
fn excluded_units_and_spent_expansion_allowances_cannot_add_copper() {
    let mut e = Engine::new(layout()).unwrap();
    let mut count = 100;
    e.transaction(|tx| seed(tx.engine, &[unit(1)], &mut count, 100))
        .unwrap();
    let mut excluded = unit(1);
    excluded.rippable_by_single = false;
    e.transaction(|tx| seed(tx.engine, &[excluded, unit(2)], &mut count, 5000))
        .unwrap();
    assert_eq!(count, 100);
    assert_eq!(
        e.copper.generated().count() + e.copper.generated_vias().count(),
        0
    );
}

#[test]
fn work_failure_rolls_back_candidate_copper() {
    let mut e = Engine::new(layout()).unwrap();
    e.work.set_max_work(e.work.used() + 50);
    let mut count = 0;
    let error = e
        .transaction(|tx| seed(tx.engine, &[unit(1)], &mut count, 10000))
        .map_err(Failure::from)
        .unwrap_err();
    assert_eq!(error.status, Status::WorkExhausted);
    assert_eq!(
        e.copper.generated().count() + e.copper.generated_vias().count(),
        0
    );
}

#[test]
fn fill_scan_respects_holes_and_layer_offsets() {
    let e = Engine::new(layout()).unwrap();
    let grid = DrillGrid {
        x: vec![1, 3, 5, 7, 9],
        y: vec![1, 5, 9],
        w: 5,
        n: 15,
        l: 2,
        owner: vec![0; 30],
        no_via: vec![false; 15],
        seen: vec![0; 30],
        parent: vec![0; 30],
        score: vec![0; 30],
        round: 0,
        via_cost: 65,
        via_track: 2,
        via_via: 3,
    };
    let poly = OutlinePolygon {
        outer: vec![[0, 0], [10, 0], [10, 10], [0, 10]],
        holes: vec![vec![[2, 2], [8, 2], [8, 8], [2, 8]]],
    };
    let mut labels = vec![0; 30];
    grid.raster(&e, &poly, 1, &mut labels, 3).unwrap();
    assert_eq!(labels[..15], [0; 15]);
    assert_eq!(labels[15..], [3, 3, 3, 3, 3, 3, 0, 0, 0, 3, 3, 3, 3, 3, 3]);
}

fn two_layer() -> Input {
    let mut input = layout();
    input.layers = vec!["F.Cu".into(), "B.Cu".into()];
    for pad in &mut input.pads {
        pad.layers.clone_from(&input.layers);
    }
    input.zones.clear();
    input
}

#[test]
fn drilled_seed_respects_existing_tracks_and_vias_on_two_layers() {
    use crate::model::{Track, Via, ViaKind};
    let mut input = two_layer();
    let barrier = Track {
        id: "00000000-0000-4000-8000-000000000020".into(),
        net: 2,
        start: [2_200_000, 2_000_000],
        end: [2_200_000, 4_700_000],
        width_nm: 100_000,
        layer: "F.Cu".into(),
        locked: true,
    };
    let via = Via {
        id: "00000000-0000-4000-8000-000000000021".into(),
        net: 2,
        at: barrier.start,
        diameter_nm: 300_000,
        drill_nm: 150_000,
        start_layer: "F.Cu".into(),
        end_layer: "B.Cu".into(),
        kind: ViaKind::Through,
        locked: true,
    };
    input.tracks.push(barrier.clone());
    input.vias.push(via.clone());
    let mut e = Engine::new(input).unwrap();
    assert_eq!(e.components(1).unwrap().len(), 3);
    let mut count = 0;
    e.transaction(|tx| seed(tx.engine, &[unit(1)], &mut count, 10_000))
        .unwrap();
    assert!((1..=10_000).contains(&count));
    assert_eq!(e.components(1).unwrap().len(), 1);
    assert!(e.copper.tracks().any(|t| t == &barrier));
    assert!(e.copper.vias().any(|v| v == &via));
    assert!(e.copper.generated().all(|t| t.net == 1));
    assert!(e.copper.generated_vias().all(|v| v.net == 1));
}

#[test]
fn an_existing_pad_connection_is_not_routed_again() {
    let mut input = two_layer();
    input.pads.retain(|p| p.at != [3_100_000, 4_400_000]);
    input.tracks.push(crate::model::Track {
        id: "00000000-0000-4000-8000-000000000023".into(),
        net: 1,
        start: [900_000, 3_500_000],
        end: [5_100_000, 3_500_000],
        width_nm: 100_000,
        layer: "B.Cu".into(),
        locked: true,
    });
    let mut e = Engine::new(input).unwrap();
    assert_eq!(e.components(1).unwrap().len(), 1);
    let mut count = 0;
    e.transaction(|tx| seed(tx.engine, &[unit(1)], &mut count, 10_000))
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(e.copper.generated().count(), 0);
    assert_eq!(e.copper.generated_vias().count(), 0);
}

#[test]
fn fitting_pitch_uses_the_finest_grid_that_fits_the_cell_budget() {
    assert_eq!(fitting_pitch([600, 400], 100, 35), Some(100));
    assert_eq!(fitting_pitch([600, 400], 100, 34), Some(101));
    assert_eq!(fitting_pitch([600, 400], 100, 1), Some(601));
    assert_eq!(fitting_pitch([400, 600], 700, 1), Some(700));
    assert_eq!(fitting_pitch([400, 600], 100, 0), None);
    assert_eq!(fitting_pitch([400, 600], 0, 20), None);
}

#[test]
fn grid_vias_follow_the_requested_cost_in_units_of_the_coarse_pitch() {
    assert_eq!(grid_via_cost(40, 100_000, 200_000), 200);
    assert_eq!(grid_via_cost(40, 100_000, 300_000), 134);
    assert_eq!(grid_via_cost(1, 1, 200_000), 1);
    assert_eq!(grid_via_cost(u64::MAX, 100_000, 1), usize::MAX);
}

#[test]
fn retry_avoids_a_crossing_between_clear_grid_points() {
    let mut input = two_layer();
    input.tracks.push(crate::model::Track {
        id: "00000000-0000-4000-8000-000000000022".into(),
        net: 2,
        start: [2_200_000, 2_000_000],
        end: [2_200_000, 4_700_000],
        width_nm: 100_000,
        layer: "F.Cu".into(),
        locked: true,
    });
    let mut e = Engine::new(input).unwrap();
    let mut grid = DrillGrid {
        x: vec![900_000, 5_100_000],
        y: vec![3_500_000],
        w: 2,
        n: 2,
        l: 2,
        owner: vec![1; 4],
        no_via: vec![true; 2],
        seen: vec![0; 4],
        parent: vec![0; 4],
        score: vec![0; 4],
        round: 0,
        via_cost: 100,
        via_track: 300_000,
        via_via: 400_000,
    };
    let mut count = 0;
    let mut try_join = |check_clearance| {
        let path = grid
            .meet(
                &e,
                1,
                &[0, 2],
                &[1, 3],
                0,
                1,
                &mut count,
                50,
                check_clearance,
            )
            .unwrap()
            .unwrap();
        let edges = grid.edges(&path);
        e.transaction(|tx| tx.engine.insert_edges(1, edges))
            .map_err(Failure::from)
    };
    assert_eq!(try_join(false).unwrap_err().status, Status::Unroutable);
    try_join(true).unwrap();
    assert_eq!(e.components(1).unwrap().len(), 2);
    let tracks: Vec<_> = e.copper.generated().collect();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].layer, "B.Cu");
    assert_eq!(e.copper.generated_vias().count(), 0);
}

fn separated_panels() -> Input {
    let mut input = two_layer();
    let strip = |lo, hi| OutlinePolygon {
        outer: vec![[0, lo], [6_000_000, lo], [6_000_000, hi], [0, hi]],
        holes: vec![],
    };
    input.board_outline = Some(crate::model::BoardOutline {
        curves: vec![],
        polygons: vec![strip(0, 1_850_000), strip(2_500_000, 5_000_000)],
    });
    input
}

#[test]
fn sampling_extent_uses_only_panels_with_active_terminals() {
    let e = Engine::new(separated_panels()).unwrap();
    let regions = terminal_regions(&e, &BTreeSet::from([1])).unwrap();
    assert_eq!(regions.len(), 1);
    let b = extent(&regions, e.input.bounds);
    assert_eq!(b.min, [0, 2_500_000]);
    assert_eq!(b.max, [6_000_000, 5_000_000]);
    let all = terminal_regions(&e, &BTreeSet::from([1, 2])).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(extent(&all, e.input.bounds).min, [0, 0]);
    assert!(!all.iter().any(|&b| contains(b, [3_000_000, 2_200_000], 0)));
    assert!(contains(b, [500_000, 2_700_000], 200_000));
    assert!(!contains(b, [500_000, 2_699_999], 200_000));
}

#[test]
fn sampled_joins_stop_at_gaps_between_panels() {
    let mut input = separated_panels();
    input.pads[3].net = 1;
    let mut e = Engine::new(input).unwrap();
    let mut expansions = 0;
    e.transaction(|tx| seed(tx.engine, &[unit(1)], &mut expansions, 10_000))
        .unwrap();
    assert!((1..=10_000).contains(&expansions));
    assert_eq!(e.components(1).unwrap().len(), 2);
    assert!(e
        .copper
        .generated()
        .all(|t| t.start[1] >= 2_500_000 && t.end[1] >= 2_500_000));
}

#[test]
fn stalled_grid_releases_the_remaining_search_allowance() {
    let mut input = two_layer();
    input.pads.truncate(2);
    // Each island contains only the grid cell at the through hole on
    // either face. Neither frontier can leave the island.
    let mut polygons = Vec::new();
    for pad in &mut input.pads {
        pad.shape = crate::model::Shape::Circle { radius_nm: 200_000 };
        let [x, y] = pad.at;
        let r = 330_000;
        polygons.push(OutlinePolygon {
            outer: vec![
                [x - r, y - r],
                [x + r, y - r],
                [x + r, y + r],
                [x - r, y + r],
            ],
            holes: vec![],
        });
    }
    input.board_outline = Some(crate::model::BoardOutline {
        curves: vec![],
        polygons,
    });
    let mut e = Engine::new(input).unwrap();
    let mut expansions = 0;
    e.transaction(|tx| seed(tx.engine, &[unit(1)], &mut expansions, 10_000))
        .unwrap();
    // Four roots per pass, with both orientations checked after seeding.
    assert_eq!(expansions, 3 * 4);
    assert_eq!(e.components(1).unwrap().len(), 2);
    assert!(e.copper.generated().next().is_none());
    assert!(e.copper.generated_vias().next().is_none());
}

fn first_pass_track() -> crate::model::Track {
    crate::model::Track {
        id: "00000000-0000-4000-8000-000000000009".into(),
        net: 1,
        start: [900_000, 3_500_000],
        end: [5_100_000, 3_500_000],
        width_nm: 100_000,
        locked: true,
        layer: "F.Cu".into(),
    }
}

#[test]
fn native_refill_reloads_the_first_pass_before_joining_split_planes() {
    let mut track = first_pass_track();
    track.locked = false;
    for parallel in [false, true] {
        let mut board = layout();
        let origin =
            crate::InputCopper::append_draft(&mut board, std::slice::from_ref(&track), &[]);
        let model = origin.prepare(board, None, parallel).unwrap();
        let mut e = Engine::from_model(model, None, crate::SolveStrategy::for_arm(5), parallel);
        let mut count = 50;
        assert_eq!(e.components(2).unwrap().len(), 2);
        e.transaction(|tx| seed(tx.engine, &[unit(1), unit(2)], &mut count, 10_000))
            .unwrap();
        assert!((51..=10_000).contains(&count));
        assert_eq!(e.components(2).unwrap().len(), 1);
        assert_eq!(e.copper.input(), std::slice::from_ref(&track));
        assert!(e.copper.generated().any(|t| t.net == 2));
        assert!(e
            .copper
            .generated()
            .all(|t| t.net == 2 && matches!(t.layer.as_str(), "In1.Cu" | "In2.Cu")));
    }
}

#[test]
fn imported_grid_copper_cannot_trigger_a_multilayer_repair_pass() {
    let mut board = layout();
    board.tracks.push(first_pass_track());
    let mut e = Engine::new(board).unwrap();
    let mut count = 50;
    e.transaction(|tx| seed(tx.engine, &[unit(1), unit(2)], &mut count, 10_000))
        .unwrap();
    assert_eq!(count, 50);
    assert_eq!(e.components(2).unwrap().len(), 2);
    assert_eq!(e.copper.input().len(), 1);
    assert_eq!(e.copper.generated().count(), 0);
}

#[test]
fn imported_grid_via_precludes_the_multilayer_seed() {
    let mut board = layout();
    board.vias.push(crate::model::Via {
        id: "00000000-0000-4000-8000-000000000009".into(),
        net: 1,
        at: [3_100_000, 2_600_000],
        diameter_nm: 300_000,
        drill_nm: 150_000,
        start_layer: "F.Cu".into(),
        end_layer: "B.Cu".into(),
        kind: crate::model::ViaKind::Through,
        locked: true,
    });
    let mut e = Engine::new(board.clone()).unwrap();
    let mut count = 0;
    e.transaction(|tx| seed(tx.engine, &[unit(1), unit(2)], &mut count, 10_000))
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(e.copper.input_vias().len(), 1);
    assert_eq!(e.copper.generated().count(), 0);

    // A native refill cannot erase the provenance of original vias.
    let mut track = first_pass_track();
    track.id = "00000000-0000-4000-8000-000000000011".into();
    let origin = crate::InputCopper::append_draft(&mut board, &[track], &[]);
    assert!(origin == crate::InputCopper::Board);
}
