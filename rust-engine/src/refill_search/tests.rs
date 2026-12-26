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
