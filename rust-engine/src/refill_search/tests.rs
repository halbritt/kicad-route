use super::*;

fn graph() -> Graph {
    Graph {
        strips: vec![
            Section {
                l: 0,
                row: 0,
                range: (5, 20),
                cell: 0,
            },
            Section {
                l: 0,
                row: 1,
                range: (0, 40),
                cell: 0,
            },
            Section {
                l: 1,
                row: 1,
                range: (10, 23),
                cell: 1,
            },
        ],
        next: vec![vec![], vec![]],
        first: -50,
        pitch: 100,
        points: vec![],
        starts: [vec![], vec![]],
        storage: 0,
    }
}

#[test]
fn corridor_checks_both_faces_before_an_edit() {
    let g = graph();
    let step = Door {
        from: 0,
        to: 1,
        span: (5, 19),
        via: false,
    };
    let via = Door {
        from: 1,
        to: 2,
        span: (10, 20),
        via: true,
    };
    let mut path = Corridor {
        first: 0,
        start: [5, -50],
        steps: vec![step, via],
        end: [23, 50],
    };
    path.check(&g).unwrap();
    for wrong in [
        Door { via: false, ..via },
        Door { from: 0, ..via },
        Door {
            span: (9, 20),
            ..via
        },
        Door {
            span: (15, 24),
            ..via
        },
        Door {
            span: (11, 10),
            ..via
        },
        Door { to: 30, ..via },
    ] {
        path.steps[1] = wrong;
        assert_eq!(path.check(&g).unwrap_err().status, Status::Unroutable);
    }
    path.steps[1] = via;
    path.end[1] -= 1;
    assert!(path.check(&g).is_err());
    path.end[1] += 1;
    path.start[0] -= 1;
    assert!(path.check(&g).is_err());
}

#[test]
fn interval_join_matches_exhaustive_intersections_including_touches() {
    fn runs(mask: u32) -> Vec<X> {
        let mut spans: Vec<X> = vec![];
        for i in 0..7 {
            if mask & (1 << i) != 0 {
                let x = i64::from(i) - 3;
                match spans.last_mut() {
                    Some((_, b)) if *b == x - 1 => *b = x,
                    _ => spans.push((x, x)),
                }
            }
        }
        spans
    }
    for m in 0..128 {
        for n in 0..128 {
            let (a, b) = (runs(m), runs(n));
            let mut got = vec![];
            between(&a, &b, |i, j, s| got.push((i, j, s)));
            let mut expected = vec![];
            for (i, &x) in a.iter().enumerate() {
                for (j, &y) in b.iter().enumerate() {
                    if let Some(s) = overlap(x, y) {
                        expected.push((i, j, s));
                    }
                }
            }
            assert_eq!(got, expected);
        }
    }
}

pub(super) fn fixture() -> Input {
    let bytes = include_bytes!("../../tests/fixtures/multiterminal-native-two-nets.json");
    let mut q: Input = serde_json::from_slice(bytes).unwrap();
    q.layers = vec!["F.Cu".into(), "B.Cu".into()];
    let ring = [[0, 0], [10, 0], [10, 10]];
    let z = serde_json::from_value(serde_json::json!({
        "id":"plane", "net":1, "outer":ring, "layers":["F.Cu", "B.Cu"],
        "layer_fills":[{"layer":"F.Cu","polygons":[{"outer":ring}]}]
    }))
    .unwrap();
    q.zones = vec![z];
    q
}

#[test]
fn original_copper_locks_and_net_filters_preclude_survey() {
    let mut q = fixture();
    assert!(!eligible(&q));
    q.tracks.clear();
    q.vias.clear();
    q.routing_options = None;
    assert!(eligible(&q));
    q.zones[0].locked = true;
    assert!(!eligible(&q));
    q.zones[0].locked = false;
    q.zones[0].refillable = false;
    assert!(!eligible(&q));
    q.zones[0].refillable = true;
    let mut opts = RoutingOptions::default();
    opts.net_filters.push("SIGNAL".into());
    q.routing_options = Some(opts);
    assert!(!eligible(&q));
}

#[test]
fn compound_pad_preserves_the_corner_via_lane_and_blocks_both_arms() {
    let mut q = fixture();
    q.zones.clear();
    q.tracks.clear();
    q.pads.truncate(2);
    q.rules.clearance_nm = 200_000;
    let pad = &mut q.pads[1];
    pad.at = [10_000_000, 10_000_000];
    pad.layers = vec!["F.Cu".into()];
    pad.shape = Shape::Union {
        shapes: vec![
            Shape::Rect {
                half_size_nm: [3_000_000, 500_000],
            },
            Shape::Rect {
                half_size_nm: [500_000, 3_000_000],
            },
        ],
    };
    let mut boxed = q.clone();
    boxed.pads[1].shape = Shape::Rect {
        half_size_nm: [3_000_000; 2],
    };
    for (input, clear) in [(q, true), (boxed, false)] {
        let e = Engine::new(input).unwrap();
        let mut cache = Atlas::default();
        let pitch = 100_000;
        for (net, face) in [(1, 0), (1, 2), (2, 0), (2, 2)] {
            let (lines, _) = lanes(&e, net, face, pitch, 0, &mut cache).unwrap();
            let open = |x: i64, y: usize| lines[y].iter().any(|&(lo, hi)| lo <= x && x <= hi);
            let own = net == 2 && face == 0;
            assert_eq!(open(12_000_000, 120), own || clear, "{net} {face}");
            assert_eq!(open(12_000_000, 100), own);
            assert_eq!(open(10_000_000, 120), own);
        }
        for (at, expected) in [
            ([12_000_000, 12_000_000], clear),
            ([12_000_000, 10_000_000], false),
            ([10_000_000, 12_000_000], false),
        ] {
            assert_eq!(
                e.legal_via(1, at, 0, 1, ViaKind::Through, &[])
                    .unwrap()
                    .is_some(),
                expected
            );
        }
    }
}

fn separated_pours() -> Input {
    let mut q = fixture();
    q.rules.clearance_nm = 200_000;
    q.tracks.clear();
    q.pads.retain(|p| p.net == 1 && p.at[1] == 10_000_000);
    let island = |x: i64| OutlinePolygon {
        outer: vec![
            [x - 1_000_000, 9_000_000],
            [x + 1_000_000, 9_000_000],
            [x + 1_000_000, 11_000_000],
            [x - 1_000_000, 11_000_000],
        ],
        holes: Vec::new(),
    };
    let z = &mut q.zones[0];
    z.id = "331fee56-a2d2-4905-b48a-582df403b9b9".into();
    z.layers.truncate(1);
    z.connection = ZoneConnection::Solid;
    z.outer = vec![
        [1_000_000, 1_000_000],
        [19_000_000, 1_000_000],
        [19_000_000, 19_000_000],
        [1_000_000, 19_000_000],
    ];
    z.filled = true;
    z.layer_fills[0].polygons = vec![island(3_000_000), island(17_000_000)];
    q
}

#[test]
fn interval_draft_join_rolls_back_copper_and_charges_the_attempt() {
    let mut q = separated_pours();
    // A vertical trace splits the open row into separate cells.
    // The two contacts cannot join with a single expansion.
    let draft = fixture().tracks.remove(0);
    let cp = InputCopper::append_draft(&mut q, std::slice::from_ref(&draft), &[]);
    assert!(cp == InputCopper::RefilledDraft);
    let model = cp.prepare(q, None, false).unwrap();
    let mut e = Engine::from_model(model, None, SolveStrategy::for_arm(6), false);
    assert_eq!(e.components(1).unwrap().len(), 2);
    let mut tries = 0;
    let used = e.work_used();
    let fail = e
        .operation::<()>(|tx| {
            join_draft(tx.engine, &mut tries)?;
            assert_eq!(tx.engine.components(1)?.len(), 1);
            assert!(tx.engine.copper.generated().count() > 0);
            Err(miss("reject test draft"))
        })
        .unwrap_err();
    assert_eq!(fail.reason, "reject test draft");
    assert!(tries > 1 && tries <= e.remaining_max_expansions);
    assert!(fail.work_used > used);
    assert!(e.copper.generated().next().is_none());
    assert!(e.copper.generated_vias().next().is_none());
    assert_eq!(e.copper.input(), &[draft]);
    assert_eq!(e.components(1).unwrap().len(), 2);
    e.remaining_max_expansions = 1;
    let mut spent = 0;
    e.operation(|tx| join_draft(tx.engine, &mut spent)).unwrap();
    assert_eq!(spent, 1);
    assert_eq!(e.components(1).unwrap().len(), 2);
}

#[test]
fn draft_plane_join_skips_filtered_or_mixed_requests() {
    let mut filtered = separated_pours();
    filtered.routing_options = Some(RoutingOptions {
        net_filters: vec!["SECOND_SIGNAL".into()],
        ..Default::default()
    });
    let mut mixed = separated_pours();
    let mut other = mixed.zones[0].clone();
    other.id = "e3e81559-19b6-4091-b739-cc8a147af9b3".into();
    other.net = 2;
    other.layers = vec!["B.Cu".into()];
    other.layer_fills[0].layer = "B.Cu".into();
    mixed.zones.push(other);
    let mut fixed = separated_pours();
    fixed.zones[0].refillable = false;
    for mut q in [filtered, mixed, fixed] {
        let cp = InputCopper::append_draft(&mut q, &fixture().tracks, &[]);
        let model = cp.prepare(q, None, false).unwrap();
        let mut e = Engine::from_model(model, None, SolveStrategy::for_arm(6), false);
        let mut tried = 0;
        e.operation(|tx| join_draft(tx.engine, &mut tried)).unwrap();
        assert_eq!(tried, 0);
        assert!(e.copper.generated().next().is_none());
        assert!(e.copper.generated_vias().next().is_none());
    }
}

#[test]
fn joining_contacts_keeps_the_draft_and_locked_zone_unchanged() {
    let mut q = separated_pours();
    q.zones[0].locked = true;
    let cp = InputCopper::append_draft(&mut q, &fixture().tracks, &[]);
    let model = cp.prepare(q.clone(), None, false).unwrap();
    let mut e = Engine::from_model(model, None, SolveStrategy::for_arm(6), false);
    let mut tried = 0;
    e.operation(|tx| join_draft(tx.engine, &mut tried)).unwrap();
    assert!(tried > 0);
    assert_eq!(e.components(1).unwrap().len(), 1);
    assert_eq!(e.copper.input(), q.tracks.as_slice());
    assert_eq!(e.input.zones, q.zones);
    assert!(e.copper.generated().next().is_some());
}

#[test]
fn plane_search_and_ordinary_router_share_the_last_expansion() {
    let mut q = separated_pours();
    q.max_expansions = 1;
    let cp = InputCopper::append_draft(&mut q, &fixture().tracks, &[]);
    let model = cp.prepare(q, None, false).unwrap();
    let mut e = Engine::from_model(model, None, SolveStrategy::for_arm(6), false);
    let result = solve_engine_with_thermal_contacts(&mut e, "test", &Default::default());
    assert_eq!(
        result.status,
        Status::BudgetExhausted,
        "{:?}",
        result.reason
    );
    assert_eq!(result.expanded_states, 1);
    assert!(result.work_used > 0);
    assert!(result.added_vias.is_empty() && result.added_tracks.is_empty());
    assert_eq!(e.copper.input(), fixture().tracks.as_slice());
    assert!(e.copper.generated().next().is_none());
    assert!(e.copper.generated_vias().next().is_none());
}
