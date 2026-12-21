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
    e.insert_edges(
        1,
        vec![
            PathEdge::Track {
                start: A,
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
