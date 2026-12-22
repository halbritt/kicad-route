use crate::model::{Failure, Input, Point, Track, Via};
use crate::search::{PathEdge, PlacedViaKey};
use crate::Engine;
use serde_json::json;
use std::collections::BTreeSet;

const A: Point = [1_000_000, 1_000_000];
const B: Point = [8_000_000, 1_000_000];
const C: Point = [3_000_000, 5_000_000];
const LEFT: Point = [3_000_000, 1_000_000];
const RIGHT: Point = [6_000_000, 1_000_000];

fn input() -> Input {
    let project = json!({
        "meta": {"version":3},
        "board": {"design_settings": {"rules": {
            "min_via_diameter":0.3, "min_through_hole_diameter":0.15,
            "min_via_annular_width":0.05, "min_hole_to_hole":0.1
        }}},
        "net_settings": {"classes": [{
            "name":"Default", "track_width":0.1, "clearance":0.1,
            "via_diameter":0.3, "via_drill":0.15
        }]}
    });
    let pins = [(A, "F.Cu"), (B, "F.Cu"), (C, "B.Cu")]
        .iter()
        .enumerate()
        .map(|(i, (at, layer))| {
            json!({
                "id":format!("00000000-0000-4000-8000-{:012}", i+1),
                "net":1, "at":at, "layers":[layer],
                "shape":{"kind":"circle", "radius_nm":250_000}
            })
        })
        .collect::<Vec<_>>();
    serde_json::from_value(json!({
        "version":1, "layer":"F.Cu", "layers":["F.Cu","B.Cu"], "source_id":"b".repeat(64),
        "bounds":{"min":[0,0], "max":[9_000_000,6_000_000]},
        "rules":{"width_nm":100_000, "clearance_nm":100_000,
            "grid_nm":100_000, "edge_clearance_nm":100_000},
        "project_rules":project.to_string(), "max_expansions":100_000,
        "nets":[{"id":1, "name":"signal"}], "pads":pins, "tracks":[]
    }))
    .unwrap()
}

fn trace(start: Point, end: Point, layer: u8) -> PathEdge {
    PathEdge::Track { start, end, layer }
}
fn via(at: Point) -> PathEdge {
    PathEdge::Via(PlacedViaKey {
        at,
        start_layer: 0,
        end_layer: 1,
        kind: 0,
    })
}
fn add(e: &mut Engine) -> Result<(), Failure> {
    e.insert_edges(
        1,
        vec![trace(A, LEFT, 0), trace(LEFT, RIGHT, 0), trace(RIGHT, B, 0)],
    )?;
    e.insert_edges(1, vec![via(LEFT), trace(LEFT, C, 1)])?;
    e.insert_edges(1, vec![trace(LEFT, RIGHT, 1), via(RIGHT)])?;
    assert_eq!(e.components(1)?.len(), 1);
    Ok(())
}
fn snapshot(e: &Engine) -> (Vec<Track>, Vec<Via>) {
    (
        e.copper.generated().cloned().collect(),
        e.copper.generated_vias().cloned().collect(),
    )
}
#[test]
fn drops_the_return_path_but_keeps_the_layer_change_feeding_another_terminal() {
    let mut e = Engine::new(input()).unwrap();
    e.operation(|tx| add(tx.engine)).unwrap();
    let before = snapshot(&e);
    assert_eq!(before.1.len(), 2);
    e.operation(|tx| super::super::tighten(tx.engine, BTreeSet::new()))
        .unwrap();
    let (tracks, vias) = snapshot(&e);
    assert_eq!(
        vias.len(),
        1,
        "the terminal branch needs only its first layer transition"
    );
    assert_eq!(vias[0].at, LEFT);
    assert_eq!(tracks.len() + 1, before.0.len());
    assert_eq!(e.components(1).unwrap().len(), 1);
    assert!(e.copper.index_consistent());
}

fn prune(e: &mut Engine) -> Result<(), Failure> {
    super::shorten(
        e,
        &[(1, vec![0, 1, 2])].into(),
        &BTreeSet::new(),
        &[1].into(),
    )
}

#[test]
fn essential_via_and_branch_stay_when_the_loop_is_open() {
    let mut e = Engine::new(input()).unwrap();
    e.operation(|tx| {
        let e = &mut *tx.engine;
        e.insert_edges(1, vec![trace(A, LEFT, 0), trace(LEFT, B, 0)])?;
        e.insert_edges(1, vec![via(LEFT), trace(LEFT, C, 1)])?;
        let start = snapshot(e);
        prune(e)?;
        assert_eq!(snapshot(e), start);
        assert_eq!(e.components(1)?.len(), 1);
        Ok(())
    })
    .unwrap();
}

#[test]
fn fixed_net_and_outer_rollback_preserve_the_exact_generated_items() {
    let mut e = Engine::new(input()).unwrap();
    e.operation(|tx| add(tx.engine)).unwrap();
    let before = snapshot(&e);
    let result = e.operation(|tx| {
        let e = &mut *tx.engine;
        super::super::tighten(e, [1].into())?;
        assert_eq!(snapshot(e), before);
        let work = e.work_used();
        prune(e)?;
        let smaller = snapshot(e);
        assert_eq!(smaller.1.len(), 1);
        assert!(e.work_used() > work);
        prune(e)?;
        assert_eq!(snapshot(e), smaller);
        Err::<(), _>(Failure::new(crate::model::Status::Unroutable, "rollback"))
    });
    assert_eq!(result.unwrap_err().reason, "rollback");
    assert_eq!(snapshot(&e), before);
    assert!(e.copper.index_consistent());
}

#[test]
fn no_optional_edit_when_the_journal_depth_or_remaining_work_is_too_small() {
    for limit in 0..3 {
        let mut board = input();
        if limit == 0 {
            board.limits.max_depth = 1;
        }
        if limit == 1 {
            board.limits.max_journal_entries = 11;
        }
        let mut e = Engine::new(board).unwrap();
        e.operation(|tx| {
            let e = &mut *tx.engine;
            add(e)?;
            let before = snapshot(e);
            if limit == 2 {
                e.work.charge(e.work.remaining() - 3)?;
            }
            prune(e)?;
            assert_eq!(snapshot(e), before);
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn rollback_after_a_charged_removal_restores_both_indexes() {
    let mut e = Engine::new(input()).unwrap();
    e.operation(|tx| add(tx.engine)).unwrap();
    let before = snapshot(&e);
    let error = e
        .operation(|tx| {
            let e = &mut *tx.engine;
            let edit = super::propose(e, 1, &[0, 1, 2], e.limits().max_work)?.unwrap();
            // Measure the exact charge of the first removal on this spatial index.
            let start = e.work_used();
            let probe = e.operation(|tx| {
                let inner = &mut *tx.engine;
                assert!(inner.copper.remove_one_via(1, &edit.vias[0], &inner.work)?);
                Err::<(), _>(Failure::new(crate::model::Status::Unroutable, "probe"))
            });
            assert_eq!(probe.unwrap_err().reason, "probe");
            assert_eq!(snapshot(e), before);
            let spent = e.work_used() - start;
            e.work.charge(e.work.remaining() - spent)?;
            edit.apply(e, 1)
        })
        .unwrap_err();
    assert_eq!(error.status, crate::model::Status::WorkExhausted);
    assert_eq!(snapshot(&e), before);
    assert!(e.copper.index_consistent());
}

#[test]
fn incidental_side_contact_does_not_support_a_free_end() {
    use crate::components::Copper;
    let a = Track {
        id: "a".into(),
        net: 1,
        start: [0, 0],
        end: [200, 0],
        width_nm: 20,
        layer: "F.Cu".into(),
        locked: false,
    };
    let b = Track {
        start: [199, -100],
        end: [199, 100],
        ..a.clone()
    };
    let c = Track {
        start: [200, -100],
        end: [200, 100],
        ..a.clone()
    };
    assert!(crate::geometry::tracks_land_together(&a, &b));
    let graph = super::Contacts {
        items: vec![Copper::Track(&a), Copper::Track(&b), Copper::Track(&c)],
        neighbors: vec![6, 1, 1],
        tracks: 3,
        metal: 3,
    };
    assert!(!graph.anchored(a.end, super::bit(1)));
    assert!(graph.anchored(a.end, super::bit(2)));
}

#[test]
fn removing_a_contact_cannot_leave_a_via_on_only_one_layer() {
    use crate::components::Copper;
    let mut e = Engine::new(input()).unwrap();
    e.operation(|tx| add(tx.engine)).unwrap();
    let (tracks, vias) = snapshot(&e);
    let mut nodes = tracks.iter().map(Copper::Track).collect::<Vec<_>>();
    let v = nodes.len();
    nodes.push(Copper::Via(&vias[0]));
    let front = tracks
        .iter()
        .position(|t| t.layer == "F.Cu" && crate::geometry::via_anchored_on_track(&vias[0], t))
        .unwrap();
    let back = tracks
        .iter()
        .position(|t| t.layer == "B.Cu" && t.end == C)
        .unwrap();
    let mut neighbors = vec![0; v + 1];
    neighbors[v] = super::bit(front) | super::bit(back);
    let graph = super::Contacts {
        items: nodes,
        neighbors,
        tracks: v,
        metal: v + 1,
    };
    let touched = super::bit(v);
    assert!(graph.supported(touched, u128::MAX));
    assert!(!graph.supported(touched, !super::bit(back)));
}

#[test]
fn contact_masks_cover_the_high_bit_and_all_small_induced_subgraphs() {
    use super::{bit, connected};
    let mut chain = vec![0; 128];
    for i in 1..128 {
        chain[i - 1] |= bit(i);
        chain[i] |= bit(i - 1);
    }
    assert!(connected(&chain, u128::MAX));
    assert!(!connected(&chain, !bit(126)));
    assert!(connected(&chain, bit(127)));
    assert!(!connected(&chain, 0));
    // Cross-check every five-vertex graph and subset against independent labels.
    for graph in 0..(1 << 10) {
        let mut rows = [0; 5];
        let mut k = 0;
        for i in 0..5 {
            for j in 0..i {
                if graph & (1 << k) != 0 {
                    rows[i] |= bit(j);
                    rows[j] |= bit(i);
                }
                k += 1;
            }
        }
        for live in 1..32u128 {
            let mut labels = [0, 1, 2, 3, 4];
            for i in 0..5 {
                if live & bit(i) == 0 {
                    continue;
                }
                for j in 0..i {
                    if rows[i] & live & bit(j) == 0 {
                        continue;
                    }
                    let (a, b) = (labels[i], labels[j]);
                    for x in &mut labels {
                        if *x == a {
                            *x = b;
                        }
                    }
                }
            }
            let expected = (0..5)
                .filter(|&i| live & bit(i) != 0)
                .all(|i| labels[i] == labels[live.trailing_zeros() as usize]);
            assert_eq!(connected(&rows, live), expected);
        }
    }
}

#[test]
fn cancelled_scan_preserves_every_existing_item() {
    use crate::budget::RouteControl;
    use std::{
        cell::Cell,
        time::{Duration, Instant},
    };
    thread_local! {static STOP:Cell<bool>=const{Cell::new(false)};}
    let control = RouteControl {
        deadline: Instant::now() + Duration::from_secs(30),
        cancelled: || STOP.with(Cell::get),
    };
    let mut e = Engine::new_with_control(input(), Some(control)).unwrap();
    e.operation(|tx| add(tx.engine)).unwrap();
    let before = snapshot(&e);
    STOP.with(|f| f.set(true));
    let result = e.operation(|tx| prune(tx.engine));
    STOP.with(|f| f.set(false));
    assert_eq!(result.unwrap_err().status, crate::model::Status::Cancelled);
    assert_eq!(snapshot(&e), before);
    assert!(e.copper.index_consistent());
}

#[test]
fn nets_over_one_mask_are_left_alone() {
    let mut board = input();
    for offset in 0..121 {
        let mut pad = board.pads[0].clone();
        pad.id = format!("40000000-0000-4000-8000-{offset:012}");
        board.pads.push(pad);
    }
    let indices = (0..board.pads.len()).collect();
    let mut e = Engine::new(board).unwrap();
    e.operation(|tx| {
        let e = &mut *tx.engine;
        add(e)?;
        let before = snapshot(e);
        assert!(e.copper.generated_item_count() + e.input.pads.len() > 128);
        super::shorten(e, &[(1, indices)].into(), &BTreeSet::new(), &[1].into())?;
        assert_eq!(snapshot(e), before);
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_grazing_contact_can_disappear_only_if_the_retained_ends_are_supported() {
    // The return via just touches a long back-layer track on its side.
    // Move the third terminal to the far end to give that track two anchors.
    let bend = [6_170_000, C[1]];
    let end = [bend[0], 500_000];
    for anchored in [false, true] {
        let mut board = input();
        if anchored {
            board.pads[2].at = end;
        }
        let mut e = Engine::new(board).unwrap();
        e.operation(|tx| {
            let e = &mut *tx.engine;
            e.insert_edges(1, vec![trace(A, B, 0)])?;
            e.insert_edges(
                1,
                vec![
                    via(LEFT),
                    trace(LEFT, C, 1),
                    trace(C, bend, 1),
                    trace(bend, end, 1),
                ],
            )?;
            e.insert_edges(1, vec![trace(LEFT, RIGHT, 1), via(RIGHT)])?;
            let all = snapshot(e);
            let long = all.0.iter().find(|t| t.end == end).unwrap();
            let hole = all.1.iter().find(|v| v.at == RIGHT).unwrap();
            assert!(crate::geometry::track_connects_via(long, hole));
            assert!(!crate::geometry::via_anchored_on_track(hole, long));
            prune(e)?;
            let (tracks, vias) = snapshot(e);
            assert_eq!(vias.iter().all(|v| v.at != RIGHT), anchored);
            assert!(tracks.iter().any(|t| t == long));
            assert_eq!(e.components(1)?.len(), 1);
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn an_explicit_whole_signal_length_rule_keeps_the_generated_path() {
    let mut board = input();
    board.custom_rules = Some(r#"(version 1) (rule "max" (constraint length (max 100mm)))"#.into());
    let mut e = Engine::new(board).unwrap();
    assert!(e.effective_rules.whole_net_length_limit(1).is_some());
    e.operation(|tx| {
        let e = &mut *tx.engine;
        add(e)?;
        let before = snapshot(e);
        prune(e)?;
        assert_eq!(snapshot(e), before);
        Ok(())
    })
    .unwrap();
}
