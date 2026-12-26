use super::*;
use crate::model::{Input, Track, Via};
use crate::search::PlacedViaKey;
use serde_json::json;

const A: Point = [1_000_000, 1_000_000];
const B: Point = [5_000_000, 1_000_000];
const V: Point = [1_000_000, 3_000_000];
const K: Point = [5_000_000, 3_000_000];
fn input() -> Input {
    let project = json!({
        "meta":{"version":3},
        "board":{"design_settings":{"rules":{
            "min_via_diameter":0.3, "min_through_hole_diameter":0.15,
            "min_via_annular_width":0.05, "min_hole_to_hole":0.1
        }}},
        "net_settings":{"classes":[{"name":"Default","track_width":0.1,
            "clearance":0.1,"via_diameter":0.3,"via_drill":0.15}]}
    });
    serde_json::from_value(json!({
        "version":1,"layer":"F.Cu","layers":["F.Cu","B.Cu"],"source_id":"c".repeat(64),
        "bounds":{"min":[0,0],"max":[6_000_000,5_000_000]},
        "rules":{"width_nm":100_000,"clearance_nm":100_000,"grid_nm":100_000,"edge_clearance_nm":100_000},
        "project_rules":project.to_string(),"max_expansions":100_000,
        "nets":[{"id":1,"name":"data"},{"id":2,"name":"obstacle"}],
        "pads":[{"id":"00000000-0000-4000-8000-000000000001","net":1,"at":A,
                "layers":["F.Cu","B.Cu"],"shape":{"kind":"circle","radius_nm":240_000},
                "drill":{"kind":"circle","diameter_nm":200_000}},
               {"id":"00000000-0000-4000-8000-000000000002","net":1,"at":B,
                "layers":["F.Cu"],"shape":{"kind":"circle","radius_nm":240_000}}],
        "tracks":[]
    })).unwrap()
}
fn add(e: &mut Engine) -> Result<(), Failure> {
    let back = (e.layer_count() - 1) as u8;
    e.insert_edges(
        1,
        vec![
            PathEdge::Track {
                start: e.input.pads[0].at,
                end: V,
                layer: back,
            },
            PathEdge::Via(PlacedViaKey {
                at: V,
                start_layer: 0,
                end_layer: back,
                kind: 0,
            }),
            PathEdge::Track {
                start: V,
                end: K,
                layer: 0,
            },
            PathEdge::Track {
                start: K,
                end: B,
                layer: 0,
            },
        ],
    )?;
    assert_eq!(e.components(1)?.len(), 1);
    Ok(())
}
fn snapshot(e: &Engine) -> (Vec<Track>, Vec<Via>) {
    (
        e.copper.generated().cloned().collect(),
        e.copper.generated_vias().cloned().collect(),
    )
}
fn clean(e: &mut Engine, fixed: BTreeSet<u32>) -> Result<(), Failure> {
    shorten(e, &[(1, vec![0, 1])].into(), &fixed, &[1].into())
}
#[test]
fn trimming_on_measured_faces_keeps_the_interlayer_transition() {
    let mut e = Engine::new(input()).unwrap();
    e.operation(|tx| add(tx.engine)).unwrap();
    let before = snapshot(&e);
    e.operation(|tx| {
        let e = &mut *tx.engine;
        crate::corners::trim_on_layers(e, BTreeSet::new())?;
        let (tracks, vias) = snapshot(e);
        assert_eq!(vias, before.1);
        let face = |route: &[Track]| {
            route
                .iter()
                .filter(|t| t.layer == "B.Cu")
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(face(&tracks), face(&before.0));
        assert_eq!(e.components(1)?.len(), 1);
        Ok(())
    })
    .unwrap();
}
#[test]
fn plated_pin_supplies_the_other_face_and_outer_rollback_restores_the_via() {
    let mut e = Engine::new(input()).unwrap();
    e.operation(|tx| add(tx.engine)).unwrap();
    let before = snapshot(&e);
    assert_eq!(before.1.len(), 1);
    let result = e.transaction(|tx| {
        let e = &mut *tx.engine;
        clean(e, [1].into())?;
        assert_eq!(snapshot(e), before);
        clean(e, BTreeSet::new())?;
        let (tracks, vias) = snapshot(e);
        assert!(vias.is_empty());
        assert_eq!(tracks.len(), 1);
        let t = &tracks[0];
        assert_eq!(
            (t.start, t.end, t.width_nm, t.layer.as_str()),
            (A, B, 100_000, "F.Cu")
        );
        assert_eq!(e.components(1)?.len(), 1);
        Err::<(), _>(Failure::new(Status::Unroutable, "rollback"))
    });
    assert!(matches!(result,Err(TransactionError::Operation(f)) if f.reason=="rollback"));
    assert_eq!(snapshot(&e), before);
    e.operation(|tx| {
        assert_eq!(tx.engine.components(1)?.len(), 1);
        clean(tx.engine, BTreeSet::new())?;
        assert_eq!(tx.engine.copper.generated_vias().count(), 0);
        Ok(())
    })
    .unwrap();
}
#[test]
fn blocked_or_disjoint_faces_keep_the_original_connection() {
    for blocked in [false, true] {
        let mut board = input();
        if blocked {
            board.pads.push(
                serde_json::from_value(json!({
                  "id":"00000000-0000-4000-8000-000000000003","net":2,"at":[3_000_000,1_000_000],
                  "layers":["F.Cu"],"shape":{"kind":"circle","radius_nm":240_000}
                }))
                .unwrap(),
            );
        } else {
            board.pads[0].layers = vec!["B.Cu".into()];
            board.pads[0].drill = None;
        }
        let mut e = Engine::new(board).unwrap();
        e.operation(|tx| {
            let e = &mut *tx.engine;
            add(e)?;
            let before = snapshot(e);
            clean(e, BTreeSet::new())?;
            assert_eq!(snapshot(e), before);
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn scarce_workspace_or_work_skips_the_optional_edit() {
    for limit in 0..3 {
        let mut board = input();
        if limit == 0 {
            board.limits.max_depth = 1;
        }
        if limit == 1 {
            board.limits.max_journal_entries = 10;
        }
        let mut e = Engine::new(board).unwrap();
        e.operation(|tx| {
            let e = &mut *tx.engine;
            add(e)?;
            let original = snapshot(e);
            if limit == 2 {
                e.work.charge(e.work.remaining() - 2)?;
            }
            let prior = e.work.used();
            clean(e, BTreeSet::new())?;
            assert_eq!(snapshot(e), original);
            if limit == 2 {
                assert_eq!(e.work.used(), prior);
            }
            Ok(())
        })
        .unwrap()
    }
}

#[test]
fn split_diagonal_keeps_the_length_bound_and_avoids_both_obstacles() {
    let mut board = input();
    board.pads[1].at = K;
    for (id, at) in [(3, [2_700_000, 1_000_000]), (4, [2_500_000, 2_500_000])] {
        board.pads.push(
            serde_json::from_value(json!({
               "id":format!("00000000-0000-4000-8000-{id:012}"),"net":2,"at":at,
               "layers":["F.Cu"],"shape":{"kind":"circle","radius_nm":240_000}
            }))
            .unwrap(),
        );
    }
    let mut e = Engine::new(board).unwrap();
    e.operation(|tx| {
        let e = &mut *tx.engine;
        let mut attempt = Layer {
            e,
            net: 1,
            layer: 0,
            width: 100_000,
            tracks: 4,
            max_length: 4_828_427,
            stop: e.work.limits().max_work,
        };
        assert!(attempt.shortest(A, K)?.is_none());
        attempt.max_length = 4_828_428;
        let edges = attempt.shortest(A, K)?.unwrap();
        assert_eq!(edges.len(), 3);
        e.insert_edges(1, edges)?;
        assert_eq!(e.components(1)?.len(), 1);
        Ok(())
    })
    .unwrap();
}

#[test]
fn reuse_existing_landing_in_a_plated_hole_to_avoid_a_short_jog() {
    let mut board = input();
    let off = [A[0], A[1] + 20_000];
    let target = [B[0], off[1]];
    board.pads[1].at = target;
    let mut e = Engine::new(board).unwrap();
    e.operation(|tx| {
        let e = &mut *tx.engine;
        e.insert_edges(
            1,
            vec![
                PathEdge::Track {
                    start: off,
                    end: V,
                    layer: 1,
                },
                PathEdge::Via(PlacedViaKey {
                    at: V,
                    start_layer: 0,
                    end_layer: 1,
                    kind: 0,
                }),
                PathEdge::Track {
                    start: V,
                    end: K,
                    layer: 0,
                },
                PathEdge::Track {
                    start: K,
                    end: target,
                    layer: 0,
                },
            ],
        )?;
        let old = e.copper.net_generated_tracks(1);
        let pin = &e.input.pads[0];
        assert_eq!(old_landing(pin, &old, 100_000), off);
        assert_eq!(old_landing(pin, &old, 160_001), A);
        assert_eq!(old_landing(&e.input.pads[1], &old, 100_000), target);
        clean(e, BTreeSet::new())?;
        let (tracks, vias) = snapshot(e);
        assert!(vias.is_empty());
        assert_eq!(tracks.len(), 1);
        assert_eq!((tracks[0].start, tracks[0].end), (off, target));
        assert_eq!(e.components(1)?.len(), 1);
        Ok(())
    })
    .unwrap();
}

// A and B are the existing fixture. Continue the net from B to a third pin.
// The segment beyond B must survive with its original id and geometry.
const C: Point = [5_650_000, 1_000_000];

fn three_pins() -> Input {
    let mut board = input();
    let mut third = board.pads[1].clone();
    third.id = "00000000-0000-4000-8000-000000000003".into();
    third.at = C;
    board.pads.push(third);
    board
}

fn branch(e: &mut Engine) -> Result<(), Failure> {
    e.insert_edges(
        1,
        vec![PathEdge::Track {
            start: B,
            end: C,
            layer: 0,
        }],
    )?;
    add(e)
}

fn shorten_branch(e: &mut Engine) -> Result<(), Failure> {
    shorten(
        e,
        &[(1, vec![0, 1, 2])].into(),
        &BTreeSet::new(),
        &[1].into(),
    )
}

#[test]
fn plated_branch_keeps_the_other_arm_and_can_be_rolled_back() {
    let mut e = Engine::new(three_pins()).unwrap();
    e.operation(|tx| branch(tx.engine)).unwrap();
    let before = snapshot(&e);
    let untouched = before.0.iter().find(|t| t.end == C).unwrap();
    let result = e.transaction(|tx| {
        let e = &mut *tx.engine;
        shorten(e, &[(1, vec![0, 1, 2])].into(), &[1].into(), &[1].into())?;
        assert_eq!(snapshot(e), before);
        shorten_branch(e)?;
        let (tracks, vias) = snapshot(e);
        assert!(vias.is_empty());
        assert!(tracks.contains(untouched));
        assert!(tracks.len() <= before.0.len());
        assert!(tracks
            .iter()
            .all(|t| t.layer == "F.Cu" && t.width_nm == 100_000));
        assert_eq!(e.components(1)?.len(), 1);
        Err::<(), _>(Failure::new(Status::Unroutable, "outer abort"))
    });
    assert!(matches!(result,Err(TransactionError::Operation(f)) if f.reason=="outer abort"));
    assert_eq!(snapshot(&e), before);
    e.operation(|tx| {
        let e = &mut *tx.engine;
        shorten_branch(e)?;
        assert_eq!(e.copper.generated_vias().count(), 0);
        assert!(snapshot(e).0.contains(untouched));
        assert_eq!(e.components(1)?.len(), 1);
        Ok(())
    })
    .unwrap();
}

#[test]
fn branch_leaves_shared_vias_and_interior_contacts_alone() {
    for (pin, layer, join) in [
        ([1_650_000, 3_000_000], "F.Cu", None),
        ([1_000_000, 2_000_000], "B.Cu", None),
        ([2_000_000, 4_000_000], "F.Cu", Some(V)),
        ([2_000_000, 2_000_000], "B.Cu", Some([1_000_000, 2_000_000])),
    ] {
        let mut board = three_pins();
        board.pads[2].at = pin;
        board.pads[2].layers = vec![layer.into()];
        let mut e = Engine::new(board).unwrap();
        e.operation(|tx| {
            let e = &mut *tx.engine;
            if let Some(start) = join {
                e.insert_edges(
                    1,
                    vec![PathEdge::Track {
                        start,
                        end: pin,
                        layer: u8::from(layer == "B.Cu"),
                    }],
                )?;
            }
            add(e)?;
            let original = snapshot(e);
            shorten_branch(e)?;
            assert_eq!(snapshot(e), original, "interior contact at {pin:?}");
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn branch_respects_blocked_paths_and_resource_limits() {
    for mode in 0..5 {
        let mut board = three_pins();
        match mode {
            0 => {
                for (i, p) in [
                    [2_000_000, 2_000_000],
                    [3_000_000, 1_000_000],
                    [4_000_000, 2_000_000],
                ]
                .into_iter()
                .enumerate()
                {
                    let mut pad = board.pads[1].clone();
                    pad.id = format!("00000000-0000-4000-8000-{:012}", i + 4);
                    pad.at = p;
                    pad.net = 2;
                    board.pads.push(pad);
                }
            }
            1 => {
                board.pads[0].drill = None;
                board.pads[0].layers = vec!["B.Cu".into()];
            }
            2 => board.limits.max_journal_entries = 12,
            3 => board.limits.max_depth = 1,
            _ => (),
        }
        let mut e = Engine::new(board).unwrap();
        e.operation(|tx| {
            let e = &mut *tx.engine;
            branch(e)?;
            let original = snapshot(e);
            if mode == 4 {
                e.work.charge(e.work.remaining() - 2)?;
            }
            shorten_branch(e)?;
            assert_eq!(snapshot(e), original, "mode {mode}");
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn independent_branches_replan_after_each_layer_change() {
    let mut board = three_pins();
    let at = [5_000_000, 4_500_000];
    let pin = [5_650_000, 4_500_000];
    board.pads[2].at = pin;
    board.pads[2].drill = board.pads[0].drill;
    board.pads[2].layers = board.pads[0].layers.clone();
    let mut e = Engine::new(board).unwrap();
    e.operation(|tx| {
        let e = &mut *tx.engine;
        e.insert_edges(
            1,
            vec![
                PathEdge::Track {
                    start: K,
                    end: at,
                    layer: 0,
                },
                PathEdge::Via(PlacedViaKey {
                    at,
                    start_layer: 0,
                    end_layer: 1,
                    kind: 0,
                }),
                PathEdge::Track {
                    start: at,
                    end: pin,
                    layer: 1,
                },
            ],
        )?;
        add(e)?;
        assert_eq!(e.copper.generated_vias().count(), 2);
        shorten_branch(e)?;
        assert_eq!(e.copper.generated_vias().count(), 0);
        assert_eq!(e.components(1)?.len(), 1);
        assert_eq!(
            e.copper
                .generated()
                .filter(|t| super::super::junctions::far(t, K).is_some())
                .count(),
            3
        );
        Ok(())
    })
    .unwrap();
}

fn with_plane(mut board: Input) -> Input {
    board.layers = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]
        .map(str::to_owned)
        .to_vec();
    board.pads[0].layers = board.layers.clone();
    let outline = [
        [300_000, 300_000],
        [5_700_000, 300_000],
        [5_700_000, 4_700_000],
        [300_000, 4_700_000],
    ];
    board.zones.push(
        serde_json::from_value(json!({
                "id":"30000000-0000-4000-8000-000000000001","net":2,
                "layers":["In1.Cu","In2.Cu"],"connection":"solid","refillable":true,"filled":true,
                "outer":outline,
                "layer_fills":[{"layer":"In1.Cu","polygons":[{"outer":outline}]},
                               {"layer":"In2.Cu","polygons":[{"outer":outline}]}]
        }))
        .unwrap(),
    );
    board
}

#[test]
fn plated_two_pin_route_leaves_interlayer_refill_channels_in_place() {
    let board = with_plane(input());
    let mut e = Engine::new(board).unwrap();
    assert!(e.has_multilayer_refill);
    e.operation(|tx| {
        let e = &mut *tx.engine;
        add(e)?;
        let before = snapshot(e);
        clean(e, BTreeSet::new())?;
        assert_eq!(snapshot(e), before);
        Ok(())
    })
    .unwrap()
}

#[test]
fn interlayer_pour_limits_extra_trace_area_on_the_receiving_face() {
    // Moving the first arm onto the face of K adds sqrt(2)-1 times the
    // height to that face. The removed via permits 0.6 mm extra length.
    // The junction at K precludes extending the replacement beyond it.
    for (height, expected_vias) in [(1_300_000, 0), (2_000_000, 1)] {
        let mut board = with_plane(three_pins());
        board.pads[0].at[1] = V[1] - height;
        let c = [K[0], 4_400_000];
        board.pads[2].at = c;
        let mut e = Engine::new(board).unwrap();
        e.operation(|tx| {
            let e = &mut *tx.engine;
            e.insert_edges(
                1,
                vec![PathEdge::Track {
                    start: K,
                    end: c,
                    layer: 0,
                }],
            )?;
            add(e)?;
            shorten_branch(e)?;
            assert_eq!(e.copper.generated_vias().count(), expected_vias);
            assert_eq!(e.components(1)?.len(), 1);
            Ok(())
        })
        .unwrap();
    }
}
