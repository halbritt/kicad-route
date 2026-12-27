use super::*;
use crate::model::*;
use std::collections::{BTreeSet, VecDeque};
#[path = "../tests/support/contact.rs"]
mod contact;
use contact::Body;
fn id(n: u64) -> String {
    format!("10000000-0000-4000-8000-{n:012x}")
}
fn pad(n: u64, net: u32, at: Point, shape: Shape) -> Pad {
    Pad {
        id: id(n),
        net,
        at,
        layers: Vec::new(),
        local_clearance_nm: None,
        zone_connection: crate::model::PadZoneConnection::Inherited,
        thermal_gap_nm: None,
        thermal_spoke_width_nm: None,
        thermal_spoke_angle_mdeg: None,
        orientation_mdeg: 0,
        footprint_ref: None,
        pad_number: None,
        fromto_id: None,
        shape,
        drill: None,
    }
}
fn track(n: u64, net: u32, a: Point, b: Point, w: i64) -> Track {
    Track {
        id: id(n),
        net,
        layer: "F.Cu".into(),
        start: a,
        end: b,
        width_nm: w,
        locked: true,
    }
}

#[test]
fn shared_components_follow_generated_geometry_after_rollback_and_preserve_budget_stops() {
    use crate::budget::{RouteControl, WorkBudget};
    use std::time::{Duration, Instant};

    let mut request: Input = serde_json::from_value(serde_json::json!({
        "version": 1, "source_id": "1".repeat(64), "layer": "F.Cu",
        "bounds": {"min": [0, 0], "max": [8000, 100]},
        "rules": {"width_nm": 2, "grid_nm": 10, "clearance_nm": 2, "edge_clearance_nm": 1},
        "nets": [{"id": 1, "name": "row"}],
        "pads": [], "tracks": [], "max_expansions": 1000
    }))
    .unwrap();
    request.pads = (1..=768)
        .map(|i| pad(i, 1, [10 * i as i64, 20], Shape::Circle { radius_nm: 2 }))
        .collect();
    let mut engine = Engine::new(request).unwrap();
    let pads = |e: &Engine| e.components(1).map(|groups| groups.len());
    engine.work = WorkBudget::new(Limits::default());
    assert_eq!(pads(&engine).unwrap(), 768);
    let cost = engine.work.used();
    // A reader must stop on the same charge as a fresh walk, even
    // when enough work remains to build an index but not finish it.
    let mut fresh = Engine::new(engine.input().clone()).unwrap();
    for limit in [768 * 768 + 900, cost - 1, cost] {
        let check = |e: &mut Engine| {
            e.work = WorkBudget::new(Limits {
                max_work: limit,
                ..Limits::default()
            });
            (pads(e).map_err(|f| (f.status, f.work_used)), e.work.used())
        };
        assert_eq!(check(&mut engine), check(&mut fresh));
    }
    let cancelled = |e: &mut Engine| {
        thread_local! {static POLLS: std::cell::Cell<u32> = const {std::cell::Cell::new(0)};}
        POLLS.set(0);
        e.work = WorkBudget::with_control(
            Limits::default(),
            Some(RouteControl {
                deadline: Instant::now() + Duration::from_secs(60),
                cancelled: || {
                    POLLS.set(POLLS.get() + 1);
                    POLLS.get() == 4
                },
            }),
        );
        let error = pads(e).unwrap_err();
        assert_eq!(error.status, Status::Cancelled);
        error.work_used
    };
    assert_eq!(cancelled(&mut engine), cancelled(&mut fresh));

    engine.work = WorkBudget::new(Limits::default());
    for (end, count) in [(20, 767), (40, 765), (20, 767)] {
        engine.copper.begin(&engine.work).unwrap();
        engine
            .copper
            .insert(track(800, 1, [10, 20], [end, 20], 2), &engine.work)
            .unwrap();
        assert_eq!(pads(&engine).unwrap(), count);
        engine.copper.rollback();
        assert_eq!(pads(&engine).unwrap(), 768);
    }
}

#[test]
fn clipped_pad_entry_continues_the_arriving_stroke_when_the_elbow_is_clear() {
    for obstructed in [false, true] {
        let mut input: Input = serde_json::from_value(serde_json::json!({
            "version": 1, "source_id": "a".repeat(64), "layer": "F.Cu",
            "bounds": {"min": [0, 0], "max": [250, 250]},
            "rules": {"width_nm": 10, "grid_nm": 10, "clearance_nm": 2, "edge_clearance_nm": 1},
            "nets": [{"id": 1, "name": "terminal"}, {"id": 2, "name": "obstacle"}],
            "pads": [], "tracks": [], "max_expansions": 1000
        }))
        .unwrap();
        let target = [100, 100];
        input.pads.push(pad(
            1,
            1,
            target,
            Shape::Rect {
                half_size_nm: [20, 15],
            },
        ));
        if obstructed {
            input.tracks.push(track(2, 2, [127, 104], [127, 106], 4));
        }
        let mut engine = Engine::new(input).unwrap();
        let pad = &engine.input.pads[0];
        let (lo, hi) = pad.copper_bounds();
        let points = vec![[160, 120], [120, 120], [120, 119]];
        let edges = points
            .windows(2)
            .map(|p| PathEdge::Track {
                start: p[0],
                end: p[1],
                layer: 0,
            })
            .collect();
        let mut path = Path {
            points,
            edges,
            steps: 5,
        };
        extend_path_into_target_pad(&engine, 1, &[vec![(Copper::Pad(pad), lo, hi)]], &mut path)
            .unwrap();
        engine.insert_path(1, path).unwrap();
        let actual: Vec<_> = engine
            .copper
            .tracks()
            .filter(|t| t.net == 1)
            .map(|t| (t.start, t.end))
            .collect();
        let expected = if obstructed {
            // The alternative must keep its one-nanometre piece on this tiny board.
            vec![[160, 120], [120, 120], [120, 119], [100, 119], target]
        } else {
            vec![[160, 120], [120, 120], [120, 100], target]
        };
        assert_eq!(
            actual,
            expected
                .windows(2)
                .map(|p| (p[0], p[1]))
                .collect::<Vec<_>>()
        );
    }
}
fn legal(i: &Input, foreign: &[Body], a: Point, b: Point) -> bool {
    let r = i.rules.width_nm + 2 * i.rules.edge_clearance_nm;
    if [a, b].iter().any(|p| {
        (0..2).any(|k| 2 * p[k] < 2 * i.bounds.min[k] + r || 2 * p[k] > 2 * i.bounds.max[k] - r)
    }) {
        return false;
    }
    let route = Body::segment(a, b, i.rules.width_nm);
    !foreign
        .iter()
        .any(|f| route.violates(*f, i.rules.clearance_nm))
}
// Position-only BFS is an independent cost oracle: uniform positive step cost
// has no bend penalty. It explicitly tries EVERY integer terminal endpoint on
// EACH edge, not a projection, production attachment, or prefix bisection.
fn oracle(
    i: &Input,
    seeds: &[Point],
    source: &[Body],
    targets: &[Body],
    foreign: &[Body],
    accepts: fn(Body, Body) -> bool,
) -> Option<u64> {
    let mut seen = BTreeSet::new();
    let mut q = VecDeque::new();
    for p in seeds {
        if legal(i, foreign, *p, *p)
            && source
                .iter()
                .any(|s| accepts(*s, Body::segment(*p, *p, i.rules.width_nm)))
            && seen.insert(*p)
        {
            q.push_back((*p, 0));
        }
    }
    while let Some((a, d)) = q.pop_front() {
        for delta in [[1, 0], [0, 1], [-1, 0], [0, -1]] {
            for n in 1..=i.rules.grid_nm {
                let p = [a[0] + n * delta[0], a[1] + n * delta[1]];
                if legal(i, foreign, a, p)
                    && targets
                        .iter()
                        .any(|t| accepts(*t, Body::segment(p, p, i.rules.width_nm)))
                {
                    return Some(d + 1);
                }
            }
            let b = [
                a[0] + i.rules.grid_nm * delta[0],
                a[1] + i.rules.grid_nm * delta[1],
            ];
            if legal(i, foreign, a, b) && seen.insert(b) {
                q.push_back((b, d + 1));
            }
        }
    }
    None
}
#[test]
fn exhaustive_integer_terminal_oracle_matches_component_reachability_and_cost() {
    let mut reachable = 0;
    let mut unreachable = 0;
    for offgrid in [false, true] {
        for width in [2, 3, 4, 6] {
            for clearance in [1, 2] {
                for kind in 0..4 {
                    for mask in 0..64 {
                        let mut i = Input {
                            version: 1,
                            source_id: "a".repeat(64),
                            layer: "F.Cu".into(),
                            layers: Vec::new(),
                            bounds: Bounds {
                                min: [0, 0],
                                max: [20, 20],
                            },
                            rules: Rules {
                                width_nm: width,
                                clearance_nm: clearance,
                                grid_nm: 4,
                                edge_clearance_nm: 0,
                                hole_clearance_nm: 0,
                                same_net_hole_clearance_nm: 0,
                                solder_mask_expansion_nm: 0,
                                solder_mask_min_width_nm: 0,
                                solder_mask_to_copper_clearance_nm: 0,
                            },
                            nets: vec![
                                Net {
                                    id: 0,
                                    name: String::new(),
                                },
                                Net {
                                    id: 1,
                                    name: "N".into(),
                                },
                            ],
                            pads: vec![],
                            tracks: vec![],
                            vias: Vec::new(),
                            rule_areas: Vec::new(),
                            max_expansions: 10000,
                            limits: Limits::default(),
                            holes: Vec::new(),
                            board_outline: None,
                            graphics: Vec::new(),
                            mask_apertures: Vec::new(),
                            board_design_settings: None,
                            project_rules: None,
                            custom_rules: None,
                            effective_rules: None,
                            zones: Vec::new(),
                            components: Vec::new(),
                            stackup: Vec::new(),
                            routing_options: None,
                        };
                        if offgrid {
                            i.tracks.push(track(1, 1, [3, 3], [7, 3], 2));
                        } else {
                            i.pads
                                .push(pad(1, 1, [4, 4], Shape::Circle { radius_nm: 1 }));
                            i.tracks.push(track(2, 1, [4, 4], [4, 8], 2));
                        }
                        let target_pad = kind < 2;
                        if target_pad {
                            i.pads.push(pad(
                                3,
                                1,
                                [12, 12],
                                if kind == 0 {
                                    Shape::Circle { radius_nm: 1 }
                                } else {
                                    Shape::Rect {
                                        half_size_nm: [2, 3],
                                    }
                                },
                            ));
                        } else {
                            i.tracks.push(if kind == 2 {
                                track(3, 1, [11, 8], [11, 16], 2)
                            } else {
                                track(3, 1, [8, 12], [16, 12], 2)
                            });
                        }
                        if mask & 1 != 0 {
                            i.tracks.push(track(10, 0, [8, 0], [8, 10], 2));
                        }
                        if mask & 2 != 0 {
                            i.tracks.push(track(11, 0, [8, 8], [20, 8], 2));
                        }
                        if mask & 4 != 0 {
                            i.pads
                                .push(pad(12, 0, [8, 4], Shape::Circle { radius_nm: 1 }));
                        }
                        if mask & 8 != 0 {
                            i.pads.push(pad(
                                13,
                                0,
                                [12, 8],
                                Shape::Rect {
                                    half_size_nm: [1, 1],
                                },
                            ));
                        }
                        if mask & 16 != 0 {
                            i.tracks.push(track(14, 0, [4, 15], [16, 15], 2));
                        }
                        if mask & 32 != 0 {
                            i.tracks.push(track(15, 0, [16, 4], [16, 20], 2));
                        }
                        let mut source = vec![Copper::Track(&i.tracks[0])];
                        let mut seeds = vec![i.tracks[0].start, i.tracks[0].end];
                        let mut source_bodies = vec![Body::track(&i.tracks[0])];
                        if !offgrid {
                            source.push(Copper::Pad(&i.pads[0]));
                            seeds.push(i.pads[0].at);
                            source_bodies.push(Body::pad(&i.pads[0]));
                        }
                        let (target, target_body) = if target_pad {
                            let p = &i.pads[usize::from(!offgrid)];
                            (Copper::Pad(p), Body::pad(p))
                        } else {
                            (Copper::Track(&i.tracks[1]), Body::track(&i.tracks[1]))
                        };
                        let foreign: Vec<_> = i
                            .pads
                            .iter()
                            .filter(|p| p.net == 0)
                            .map(Body::pad)
                            .chain(i.tracks.iter().filter(|t| t.net == 0).map(Body::track))
                            .collect();
                        let expected = oracle(
                            &i,
                            &seeds,
                            &source_bodies,
                            &[target_body],
                            &foreign,
                            Body::accepts_landing,
                        );
                        let lower = oracle(
                            &i,
                            &seeds,
                            &source_bodies,
                            &[target_body],
                            &foreign,
                            Body::accepts_clipped,
                        );
                        let engine = Engine::new(i.clone()).unwrap();
                        let targets = [vec![target]];
                        // A legal pad extension can add copper beyond the last grid
                        // step at its clipped search cost. Independently check both
                        // physical joints, every edge and the resulting cost bounds.
                        let normal = join_components(&engine, 1, &source, &targets, 10_000, &mut 0);
                        match normal {
                            Ok(path) => {
                                assert!(lower.is_some_and(|cost| cost <= path.steps));
                                assert!(expected.is_none_or(|cost| path.steps <= cost));
                                assert!(path
                                    .points
                                    .windows(2)
                                    .all(|p| legal(&i, &foreign, p[0], p[1])));
                                let mut strokes = path
                                    .points
                                    .windows(2)
                                    .map(|p| Body::segment(p[0], p[1], width));
                                assert!(strokes.clone().any(|edge| source_bodies
                                    .iter()
                                    .any(|s| s.accepts_landing(edge))));
                                assert!(strokes.any(|edge| target_body.accepts_landing(edge)));
                            }
                            Err(e) => {
                                assert_eq!(e.status, Status::Unroutable);
                                assert_eq!(expected, None);
                            }
                        }
                        // Without the clipped approach, all successful terminal
                        // steps must attain exactly the BFS optimum.
                        let actual = search_component_path(
                            &engine,
                            1,
                            &source,
                            &targets,
                            u32::MAX,
                            None,
                            &mut crate::negotiate::TrialBudget::fixed(10_000),
                            &mut 0,
                            None,
                            None,
                            false,
                            PadContact::Landing,
                        );
                        match (expected, actual) {
                            (Some(cost), Ok(path)) => {
                                reachable += 1;
                                assert_eq!(path.steps, cost,
                                    "offgrid={offgrid} width={width} clearance={clearance} kind={kind} mask={mask}");
                                assert!(path.points.windows(2).all(|p| legal(&i, &foreign, p[0], p[1])));
                                let last = *path.points.last().unwrap();
                                assert!(target_body.accepts_landing(Body::segment(last, last, width)));
                            }
                            (None, Err(e)) => {
                                unreachable += 1;
                                assert_eq!(e.status, Status::Unroutable);
                            }
                            (expected, actual) => panic!(
                                "offgrid={offgrid} width={width} clearance={clearance} kind={kind} mask={mask}: oracle={expected:?} search={actual:?}"),
                        }
                    }
                }
            }
        }
    }
    assert!(reachable > 0 && unreachable > 0);
    eprintln!("4096 small worlds: {reachable} reachable, {unreachable} unreachable");
}
#[test]
fn diagonal_interval_between_integer_endpoints_is_not_a_contact() {
    let t = track(1, 1, [5, 1], [8, 8], 3); // effective radius 0 with a width1 route
    let stack = [String::from("F.Cu")];
    assert!(Copper::Track(&t)
        .attachment(
            [4, 4],
            [9, 4],
            1,
            1,
            "F.Cu",
            &stack,
            &crate::budget::WorkBudget::new(Limits::default()),
            PadContact::Landing
        )
        .unwrap()
        .is_none());
    let t = track(1, 1, [5, 1], [8, 7], 3); // intersection at (6,3) is integral
    assert_eq!(
        Copper::Track(&t)
            .attachment(
                [4, 3],
                [9, 3],
                1,
                1,
                "F.Cu",
                &stack,
                &crate::budget::WorkBudget::new(Limits::default()),
                PadContact::Landing
            )
            .unwrap(),
        Some([6, 3])
    );
}

#[test]
fn nearer_contact_wins_regardless_of_target_order() {
    let source = track(1, 1, [4, 4], [4, 5], 2);
    let near = track(2, 1, [8, 3], [8, 6], 2);
    let far = track(3, 1, [10, 3], [10, 6], 2);
    let i = Input {
        version: 1,
        source_id: "a".repeat(64),
        layer: "F.Cu".into(),
        layers: Vec::new(),
        bounds: Bounds {
            min: [0, 0],
            max: [20, 20],
        },
        rules: Rules {
            width_nm: 2,
            clearance_nm: 1,
            grid_nm: 8,
            edge_clearance_nm: 0,
            hole_clearance_nm: 0,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![Net {
            id: 1,
            name: "N".into(),
        }],
        pads: vec![],
        tracks: vec![source.clone(), near.clone(), far.clone()],
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 1000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: None,
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    let engine = Engine::new(i).unwrap();
    for targets in [
        vec![vec![Copper::Track(&far)], vec![Copper::Track(&near)]],
        vec![vec![Copper::Track(&near)], vec![Copper::Track(&far)]],
    ] {
        let mut expanded = 0;
        let path = join_components(
            &engine,
            1,
            &[Copper::Track(&source)],
            &targets,
            1000,
            &mut expanded,
        )
        .unwrap();
        assert_eq!(path.steps, 1);
        assert_eq!(path.points.last().unwrap()[0], 7);
    }
}

#[test]
fn contact_bound_contains_caps_and_is_consistent_on_shortened_edges() {
    let circle = pad(1, 1, [11, 12], Shape::Circle { radius_nm: 3 });
    let rect = pad(
        2,
        1,
        [11, 12],
        Shape::Rect {
            half_size_nm: [2, 4],
        },
    );
    let rounded = pad(
        5,
        1,
        [11, 12],
        Shape::RoundRect {
            half_size_nm: [4, 3],
            radius_nm: 2,
        },
    );
    let capsule = pad(
        6,
        1,
        [11, 12],
        Shape::RoundRect {
            half_size_nm: [3, 5],
            radius_nm: 3,
        },
    );
    let angled_oval = pad(
        7,
        1,
        [2, 3],
        Shape::Capsule {
            start_nm: [-10, -7],
            end_nm: [14, 13],
            width_nm: 5,
        },
    );
    let slope = track(11, 1, [0, 0], [30, 30], 2);
    assert_eq!(contact_steps([0, 30], Copper::Track(&slope), 2, 5), 6);
    let vertical = track(3, 1, [13, 6], [13, 16], 3);
    let horizontal = track(4, 1, [6, 13], [16, 13], 5);
    let diagonals = [
        track(5, 1, [-15, -11], [14, 7], 3),
        track(6, 1, [-12, 13], [11, -14], 5),
        track(7, 1, [-6, -15], [4, 17], 7),
        track(8, 1, [-16, 3], [15, -4], 1),
        track(9, 1, [14, 7], [-15, -11], 3),
        track(10, 1, [11, -14], [-12, 13], 5),
        track(11, 1, [4, 17], [-6, -15], 7),
        track(12, 1, [15, -4], [-16, 3], 1),
    ];
    let mut targets = vec![
        Copper::Pad(&circle),
        Copper::Pad(&rect),
        Copper::Pad(&rounded),
        Copper::Pad(&capsule),
        Copper::Pad(&angled_oval),
        Copper::Track(&vertical),
        Copper::Track(&horizontal),
    ];
    targets.extend(diagonals.iter().map(Copper::Track));
    let mut contacts = vec![0; targets.len()];
    let work = WorkBudget::new(Limits::default());
    for width in [1, 2, 3, 5, 6, 7] {
        for grid in [1, 4, 7] {
            for x in -20..=24 {
                for y in -20..=24 {
                    let p = [x, y];
                    let cap = track(100, 1, p, p, width);
                    for (n, target) in targets.iter().enumerate() {
                        let h = contact_steps(p, *target, width, grid);
                        // This is the actual search goal predicate, including
                        // arbitrary-angle incumbent copper and odd half-widths.
                        // The separate axis-aligned cost oracles stay independent.
                        if target
                            .touches_route(&cap, &[String::from("F.Cu")], &work)
                            .unwrap()
                        {
                            contacts[n] += 1;
                            assert_eq!(h, 0, "production goal cap must have zero heuristic: target={n} point={p:?} width={width}");
                        }
                        for delta in [[1, 0], [0, 1], [-1, 0], [0, -1]] {
                            for length in 1..=grid {
                                let q = [x + length * delta[0], y + length * delta[1]];
                                assert!(h <= 1 + contact_steps(q, *target, width, grid),
                                    "inconsistent target={n} edge={p:?}->{q:?} width={width} grid={grid}");
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(contacts.iter().all(|n| *n > 0));
    eprintln!("production contact counts per target: {contacts:?}");
}

#[test]
fn circular_contact_limits_follow_each_requested_width() {
    let circle = pad(1, 1, [11, 12], Shape::Circle { radius_nm: 13 });
    let copper = Copper::Pad(&circle);
    let work = WorkBudget::new(Limits::default());
    for widths in [[40, 80, 18, 80, 40, 41], [18, 40, 80, 41, 18, 80]] {
        let bounds = TargetBounds::new(copper, &["F.Cu".into()], &work).unwrap();
        for width in widths {
            for point in [[111, 112], [-54, -61], [33, 34], [11, 12]] {
                // A fresh target has no cached radius from the previous layer.
                assert_eq!(
                    bounds.contact_steps(point, width, 3),
                    contact_steps(point, copper, width, 3)
                );
            }
        }
    }
}

#[test]
fn polygon_goal_bounds_charge_outer_and_inner_vertices_before_search() {
    let graphic = CopperGraphic {
        id: id(100),
        net: 1,
        layer: "F.Cu".into(),
        shape: GraphicShape::Polygon {
            outer: vec![[10, 10], [40, 10], [40, 40], [10, 40]],
            holes: vec![vec![[15, 15], [15, 25], [25, 25], [25, 15]]],
            width_nm: 0,
            filled: true,
        },
    };
    let layers = vec!["F.Cu".into()];
    let copper = Copper::Graphic(&graphic);
    let work = WorkBudget::new(Limits {
        max_work: 7,
        ..Limits::default()
    });
    assert!(
        matches!(TargetBounds::new(copper, &layers, &work), Err(e) if e.status == Status::WorkExhausted)
    );
    assert_eq!(work.used(), 4);
    let work = WorkBudget::new(Limits {
        max_work: 8,
        ..Limits::default()
    });
    let bounds = TargetBounds::new(copper, &layers, &work).unwrap();
    assert_eq!((bounds.lo, bounds.hi, bounds.mask), ([10, 10], [40, 40], 1));
    assert_eq!(bounds.contact_steps([60, 10], 2, 10), 2);
    assert_eq!(work.used(), 8);
}

#[test]
fn component_estimate_charges_every_target_in_the_outer_work_scope() {
    let rules = Rules {
        width_nm: 3,
        clearance_nm: 1,
        grid_nm: 4,
        edge_clearance_nm: 0,
        hole_clearance_nm: 0,
        same_net_hole_clearance_nm: 0,
        solder_mask_expansion_nm: 0,
        solder_mask_min_width_nm: 0,
        solder_mask_to_copper_clearance_nm: 0,
    };
    let near = pad(1, 1, [4, 4], Shape::Circle { radius_nm: 2 });
    let far = track(2, 1, [12, 5], [17, 19], 3);
    let work = WorkBudget::new(Limits::default());
    let _outer = work.scope();
    work.charge(7).unwrap(); // unrelated work already spent by the caller
    let mut expected = 7;
    for count in [1, 2, 5] {
        // First target has estimate zero. Even then each later item in this
        // component and the other component must charge its own evaluation.
        let targets = vec![
            vec![Copper::Pad(&near)],
            vec![Copper::Track(&far); count - 1],
        ];
        {
            let _child = work.scope();
            assert_eq!(
                component_estimate([4, 4], &targets, &rules, &work).unwrap(),
                0
            );
            expected += count as u64;
            assert_eq!(
                work.used(),
                expected,
                "one charged evaluation per target item"
            );
        }
        assert_eq!(
            work.used(),
            expected,
            "leaving a child scope must not refund estimates"
        );
    }
}

#[test]
fn component_estimate_refuses_at_each_exact_work_cutoff() {
    let rules = Rules {
        width_nm: 3,
        clearance_nm: 1,
        grid_nm: 4,
        edge_clearance_nm: 0,
        hole_clearance_nm: 0,
        same_net_hole_clearance_nm: 0,
        solder_mask_expansion_nm: 0,
        solder_mask_min_width_nm: 0,
        solder_mask_to_copper_clearance_nm: 0,
    };
    let near = pad(1, 1, [4, 4], Shape::Circle { radius_nm: 2 });
    let far = track(2, 1, [12, 5], [17, 19], 3);
    let targets = vec![
        vec![Copper::Pad(&near), Copper::Track(&far)],
        vec![Copper::Track(&far); 3],
    ];
    for available in 0..=5 {
        let work = WorkBudget::new(Limits {
            max_work: 7 + available,
            ..Limits::default()
        });
        let _outer = work.scope();
        work.charge(7).unwrap();
        {
            let _child = work.scope();
            let result = component_estimate([4, 4], &targets, &rules, &work);
            if available == 5 {
                assert_eq!(result.unwrap(), 0);
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.status, Status::WorkExhausted);
                assert_eq!(error.work_used, 7 + available);
            }
        }
        assert_eq!(work.used(), 7 + available);
        // A handled child error (or success exactly at the limit) cannot make
        // any unit available for a second estimate in this same outer scope.
        let error = component_estimate([4, 4], &targets, &rules, &work).unwrap_err();
        assert_eq!(error.status, Status::WorkExhausted);
        assert_eq!(error.work_used, 7 + available);
    }
}

#[test]
fn multi_target_astar_matches_independent_cost_oracle_in_256_worlds() {
    let mut reachable = 0;
    let mut unreachable = 0;
    for width in [2, 3, 4, 6] {
        for grid in [4, 5] {
            for shift in [0, 1] {
                for mask in 0..16 {
                    let source = track(1, 1, [3 + shift, 3], [7 + shift, 3], 2);
                    let target_pad =
                        pad(2, 1, [3 * grid, 3 * grid], Shape::Circle { radius_nm: 2 });
                    let target_track = track(3, 1, [16, 5], [16, 9], 3);
                    let mut i = Input {
                        version: 1,
                        source_id: "a".repeat(64),
                        layer: "F.Cu".into(),
                        layers: Vec::new(),
                        bounds: Bounds {
                            min: [0, 0],
                            max: [20, 20],
                        },
                        rules: Rules {
                            width_nm: width,
                            clearance_nm: 1,
                            grid_nm: grid,
                            edge_clearance_nm: 0,
                            hole_clearance_nm: 0,
                            same_net_hole_clearance_nm: 0,
                            solder_mask_expansion_nm: 0,
                            solder_mask_min_width_nm: 0,
                            solder_mask_to_copper_clearance_nm: 0,
                        },
                        nets: vec![
                            Net {
                                id: 0,
                                name: String::new(),
                            },
                            Net {
                                id: 1,
                                name: "N".into(),
                            },
                        ],
                        pads: vec![target_pad.clone()],
                        tracks: vec![source.clone(), target_track.clone()],
                        vias: Vec::new(),
                        rule_areas: Vec::new(),
                        max_expansions: 10000,
                        limits: Limits::default(),
                        holes: Vec::new(),
                        board_outline: None,
                        graphics: Vec::new(),
                        mask_apertures: Vec::new(),
                        board_design_settings: None,
                        project_rules: None,
                        custom_rules: None,
                        effective_rules: None,
                        zones: Vec::new(),
                        components: Vec::new(),
                        stackup: Vec::new(),
                        routing_options: None,
                    };
                    for (bit, a, b) in [
                        (1, [10, 0], [10, 10]),
                        (2, [10, 10], [10, 20]),
                        (4, [0, 10], [10, 10]),
                        (8, [10, 10], [20, 10]),
                    ] {
                        if mask & bit != 0 {
                            i.tracks.push(track(10 + bit, 0, a, b, 2));
                        }
                    }
                    let foreign: Vec<_> = i
                        .tracks
                        .iter()
                        .filter(|t| t.net == 0)
                        .map(Body::track)
                        .collect();
                    let expected = oracle(
                        &i,
                        &[source.start, source.end],
                        &[Body::track(&source)],
                        &[Body::pad(&target_pad), Body::track(&target_track)],
                        &foreign,
                        Body::accepts_landing,
                    );
                    let engine = Engine::new(i.clone()).unwrap();
                    let targets = [
                        vec![Copper::Pad(&target_pad)],
                        vec![Copper::Track(&target_track)],
                    ];
                    let actual = join_components(
                        &engine,
                        1,
                        &[Copper::Track(&source)],
                        &targets,
                        10000,
                        &mut 0,
                    );
                    match (expected, actual) {
                        (Some(cost), Ok(path)) => {
                            reachable += 1;
                            assert_eq!(path.steps, cost, "width={width} grid={grid} shift={shift} mask={mask}");
                            assert!(path.points.windows(2).all(|p| legal(&i, &foreign, p[0], p[1])));
                            let cap = Body::segment(*path.points.last().unwrap(), *path.points.last().unwrap(), width);
                            assert!(Body::pad(&target_pad).accepts_landing(cap) || Body::track(&target_track).accepts_landing(cap));
                        }
                        (None, Err(e)) => { unreachable += 1; assert_eq!(e.status, Status::Unroutable); }
                        (expected, actual) => panic!("width={width} grid={grid} shift={shift} mask={mask}: oracle={expected:?} search={actual:?}"),
                    }
                }
            }
        }
    }
    assert!(reachable > 0 && unreachable > 0);
    eprintln!("256 multi-target worlds: {reachable} reachable, {unreachable} unreachable");
}

#[test]
fn walk_preserves_distinct_incoming_headings_in_dominance_key() {
    let i = Input {
        version: 1,
        source_id: "a".repeat(64),
        layer: "F.Cu".into(),
        layers: Vec::new(),
        bounds: Bounds {
            min: [0, 0],
            max: [10, 10],
        },
        rules: Rules {
            width_nm: 2,
            clearance_nm: 0,
            grid_nm: 1,
            edge_clearance_nm: 0,
            hole_clearance_nm: 0,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![Net {
            id: 1,
            name: "N".into(),
        }],
        pads: vec![],
        tracks: vec![],
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 100,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: None,
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    let engine = Engine::new(i).unwrap();
    let mut expanded = 0;
    // Both [0,0]->[1,0]->[1,1] and [0,0]->[0,1]->[1,1] settle [1,1] at g=2.
    // Reaching [1,1] from [2,1] at g=4 requires State to retain incoming direction.
    let path = walk(
        &engine,
        &[[0, 0]],
        100,
        &mut expanded,
        |_| Ok(0),
        |_, _, b| Ok(((0..=2).contains(&b[0]) && (0..=1).contains(&b[1])).then_some(b)),
        |at, previous| Ok(at == [1, 1] && previous == Some([2, 1])),
    )
    .unwrap();
    assert_eq!(path.steps, 4);
    assert_eq!(path.points.last().copied(), Some([1, 1]));
    assert_eq!(
        path.points.get(path.points.len() - 2).copied(),
        Some([2, 1])
    );
}

#[test]
fn walk_matches_heading_aware_bfs_oracle_for_all_four_headings() {
    let i = Input {
        version: 1,
        source_id: "a".repeat(64),
        layer: "F.Cu".into(),
        layers: Vec::new(),
        bounds: Bounds {
            min: [0, 0],
            max: [10, 10],
        },
        rules: Rules {
            width_nm: 2,
            clearance_nm: 0,
            grid_nm: 1,
            edge_clearance_nm: 0,
            hole_clearance_nm: 0,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![Net {
            id: 1,
            name: "N".into(),
        }],
        pads: vec![],
        tracks: vec![],
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 1000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: None,
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    let engine = Engine::new(i).unwrap();
    let blocks = [[1, 1], [3, 1], [1, 3], [3, 3], [1, 2], [2, 1]];
    let required_prevs = [
        [1, 2], // direction 0: +x
        [2, 1], // direction 1: +y
        [3, 2], // direction 2: -x
        [2, 3], // direction 3: -y
    ];
    let mut reachable = 0;
    let mut unreachable = 0;
    for prev_req in required_prevs {
        for mask in 0..(1u32 << blocks.len()) {
            let blocked: BTreeSet<Point> = blocks
                .iter()
                .enumerate()
                .filter_map(|(idx, &pt)| ((mask & (1 << idx)) != 0).then_some(pt))
                .collect();
            let in_bounds = |p: Point| {
                (0..=4).contains(&p[0]) && (0..=4).contains(&p[1]) && !blocked.contains(&p)
            };
            // Independent heading-aware (Point, Option<u8>) BFS oracle.
            let oracle = {
                let mut seen: BTreeSet<(Point, Option<u8>)> = BTreeSet::from([([0, 0], None)]);
                let mut q: VecDeque<(Point, Option<Point>, u64)> =
                    VecDeque::from([([0, 0], None, 0)]);
                let mut found = None;
                while let Some((at, prev, d)) = q.pop_front() {
                    if at == [2, 2] && prev == Some(prev_req) {
                        found = Some(d);
                        break;
                    }
                    for (dir, delta) in [[1, 0], [0, 1], [-1, 0], [0, -1]].iter().enumerate() {
                        let next = [at[0] + delta[0], at[1] + delta[1]];
                        if in_bounds(next) && seen.insert((next, Some(dir as u8))) {
                            q.push_back((next, Some(at), d + 1));
                        }
                    }
                }
                found
            };
            let mut expanded = 0;
            let actual = walk(
                &engine,
                &[[0, 0]],
                1000,
                &mut expanded,
                |_| Ok(0),
                |_, _, b| Ok(in_bounds(b).then_some(b)),
                |at, prev| Ok(at == [2, 2] && prev == Some(prev_req)),
            );
            match (oracle, actual) {
                (Some(cost), Ok(path)) => {
                    reachable += 1;
                    assert_eq!(path.steps, cost, "prev_req={prev_req:?} mask={mask}");
                    assert_eq!(path.points.last().copied(), Some([2, 2]));
                    assert_eq!(
                        path.points.get(path.points.len().wrapping_sub(2)).copied(),
                        Some(prev_req)
                    );
                }
                (None, Err(err)) => {
                    unreachable += 1;
                    assert_eq!(err.status, Status::Unroutable);
                }
                (expected, actual) => {
                    panic!("prev_req={prev_req:?} mask={mask}: oracle={expected:?} walk={actual:?}")
                }
            }
        }
    }
    assert!(reachable > 0 && unreachable > 0);
}
#[test]
fn component_estimate_and_join_components_refuse_empty_targets_without_panicking() {
    let rules = Rules {
        width_nm: 2,
        clearance_nm: 1,
        grid_nm: 10,
        edge_clearance_nm: 0,
        hole_clearance_nm: 0,
        same_net_hole_clearance_nm: 0,
        solder_mask_expansion_nm: 0,
        solder_mask_min_width_nm: 0,
        solder_mask_to_copper_clearance_nm: 0,
    };
    let work = WorkBudget::new(Limits::default());
    let empty: Vec<Vec<Copper<'_>>> = Vec::new();
    let one_empty: Vec<Vec<Copper<'_>>> = vec![vec![]];
    for targets in [&empty, &one_empty] {
        let _scope = work.scope();
        let err = component_estimate([10, 10], targets, &rules, &work).unwrap_err();
        assert_eq!(err.status, Status::Unroutable);
    }
    let p = pad(1, 1, [10, 10], Shape::Circle { radius_nm: 1 });
    let i = Input {
        version: 1,
        source_id: "a".repeat(64),
        layer: "F.Cu".into(),
        layers: Vec::new(),
        bounds: Bounds {
            min: [0, 0],
            max: [40, 40],
        },
        rules,
        nets: vec![Net {
            id: 1,
            name: "N".into(),
        }],
        pads: vec![p.clone()],
        tracks: vec![],
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 100,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: None,
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    let engine = Engine::new(i).unwrap();
    for targets in [&empty, &one_empty] {
        let mut expanded = 0;
        let err = join_components(&engine, 1, &[Copper::Pad(&p)], targets, 100, &mut expanded)
            .unwrap_err();
        assert_eq!(err.status, Status::Unroutable);
        assert_eq!(expanded, 0);
    }
}

#[test]
fn join_components_empty_starts_records_work_used_and_expanded_states() {
    let rules = Rules {
        width_nm: 2,
        clearance_nm: 10,
        grid_nm: 10,
        edge_clearance_nm: 0,
        hole_clearance_nm: 0,
        same_net_hole_clearance_nm: 0,
        solder_mask_expansion_nm: 0,
        solder_mask_min_width_nm: 0,
        solder_mask_to_copper_clearance_nm: 0,
    };
    let p1 = pad(1, 1, [10, 10], Shape::Circle { radius_nm: 1 });
    let p2 = pad(2, 1, [40, 40], Shape::Circle { radius_nm: 1 });
    let blocker = pad(3, 2, [20, 10], Shape::Circle { radius_nm: 1 });
    let i = Input {
        version: 1,
        source_id: "a".repeat(64),
        layer: "F.Cu".into(),
        layers: Vec::new(),
        bounds: Bounds {
            min: [0, 0],
            max: [50, 50],
        },
        rules,
        nets: vec![
            Net {
                id: 1,
                name: "N1".into(),
            },
            Net {
                id: 2,
                name: "N2".into(),
            },
        ],
        pads: vec![p1.clone(), p2.clone(), blocker],
        tracks: vec![],
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 100,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: None,
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    let engine = Engine::new(i).unwrap();
    let mut expanded = 0;
    let err = join_components(
        &engine,
        1,
        &[Copper::Pad(&p1)],
        &[vec![Copper::Pad(&p2)]],
        100,
        &mut expanded,
    )
    .unwrap_err();
    assert_eq!(err.status, Status::Unroutable);
    assert_eq!(expanded, 0);
    assert_eq!(err.expanded_states, 0);
    assert!(err.work_used > 0);
}

#[test]
fn multilayer_astar_matches_independent_augmented_dijkstra_oracle() {
    use std::cmp::Reverse;
    use std::collections::{BinaryHeap, HashMap};

    let stack = vec!["F.Cu".to_owned(), "In1.Cu".to_owned(), "B.Cu".to_owned()];
    // Pads include the 1 nm via bore and its 1 nm annulus, so a grid
    // arrival by either a via or a track satisfies this oracle.
    let mut reachable = 0usize;
    let mut unreachable = 0usize;
    for allow_blind in [false, true] {
        for mask in 0..32u32 {
            let mut input = Input {
                version: 1,
                source_id: "b".repeat(64),
                layer: "F.Cu".into(),
                layers: stack.clone(),
                bounds: Bounds {
                    min: [0, 0],
                    max: [40, 20],
                },
                rules: Rules {
                    width_nm: 2,
                    clearance_nm: 1,
                    grid_nm: 10,
                    edge_clearance_nm: 1,
                    hole_clearance_nm: 2,
                    same_net_hole_clearance_nm: 0,
                    solder_mask_expansion_nm: 0,
                    solder_mask_min_width_nm: 0,
                    solder_mask_to_copper_clearance_nm: 0,
                },
                nets: vec![
                    Net {
                        id: 0,
                        name: String::new(),
                    },
                    Net {
                        id: 1,
                        name: "SIG".into(),
                    },
                ],
                pads: vec![
                    Pad {
                        id: id(1),
                        net: 1,
                        at: [10, 10],
                        layers: vec!["F.Cu".into()],
                        local_clearance_nm: None,
                        shape: Shape::Circle { radius_nm: 2 },
                        drill: None,
                        zone_connection: crate::model::PadZoneConnection::Inherited,
                        thermal_gap_nm: None,
                        thermal_spoke_width_nm: None,
                        thermal_spoke_angle_mdeg: None,
                        orientation_mdeg: 0,
                        footprint_ref: None,
                        pad_number: None,
                        fromto_id: None,
                    },
                    Pad {
                        id: id(2),
                        net: 1,
                        at: [30, 10],
                        layers: vec!["B.Cu".into()],
                        local_clearance_nm: None,
                        shape: Shape::Circle { radius_nm: 2 },
                        drill: None,
                        zone_connection: crate::model::PadZoneConnection::Inherited,
                        thermal_gap_nm: None,
                        thermal_spoke_width_nm: None,
                        thermal_spoke_angle_mdeg: None,
                        orientation_mdeg: 0,
                        footprint_ref: None,
                        pad_number: None,
                        fromto_id: None,
                    },
                ],
                tracks: Vec::new(),
                vias: Vec::new(),
                rule_areas: Vec::new(),
                max_expansions: 10_000,
                limits: Limits::default(),
                holes: Vec::new(),
                board_outline: None,
                graphics: Vec::new(),
                mask_apertures: Vec::new(),
                board_design_settings: None,
                project_rules: None,
                custom_rules: None,
                effective_rules: None,
                zones: Vec::new(),
                components: Vec::new(),
                stackup: Vec::new(),
                routing_options: None,
            };
            input.project_rules = Some(
                serde_json::json!({
                    "meta": {"version": 3},
                    "board": {
                        "design_settings": {
                            "rules": {
                                "min_via_diameter": 0.000004,
                                "min_through_hole_diameter": 0.000002,
                                "min_hole_to_hole": 0.000002,
                                "allow_blind_buried_vias": allow_blind,
                                "allow_microvias": false
                            }
                        }
                    },
                    "net_settings": {
                        "classes": [{
                            "name": "Default",
                            "track_width": 0.000002,
                            "clearance": 0.000001,
                            "via_diameter": 0.000004,
                            "via_drill": 0.000002
                        }]
                    }
                })
                .to_string(),
            );
            let blockers = [
                ("F.Cu", [20, 10]),
                ("In1.Cu", [20, 10]),
                ("B.Cu", [20, 10]),
                ("F.Cu", [30, 10]),
                ("B.Cu", [10, 10]),
            ];
            for (bit, (lname, pt)) in blockers.iter().enumerate() {
                if (mask & (1 << bit)) != 0 {
                    input.pads.push(Pad {
                        id: id(10 + bit as u64),
                        net: 0,
                        at: *pt,
                        layers: vec![(*lname).to_owned()],
                        local_clearance_nm: None,
                        shape: Shape::Circle { radius_nm: 2 },
                        drill: None,
                        zone_connection: crate::model::PadZoneConnection::Inherited,
                        thermal_gap_nm: None,
                        thermal_spoke_width_nm: None,
                        thermal_spoke_angle_mdeg: None,
                        orientation_mdeg: 0,
                        footprint_ref: None,
                        pad_number: None,
                        fromto_id: None,
                    });
                }
            }
            let engine = Engine::new(input).unwrap();
            let src_pad = &engine.input.pads[0];
            let dst_pad = &engine.input.pads[1];
            let actual = join_components(
                &engine,
                1,
                &[Copper::Pad(src_pad)],
                &[vec![Copper::Pad(dst_pad)]],
                10_000,
                &mut 0,
            );

            // Independent state-augmented Dijkstra oracle over (at, layer, sorted placed vias).
            let via_cost = engine.effective_rules.via_cost.max(1);
            let oracle_cost = {
                let mut dist: HashMap<(Point, usize, Vec<PlacedViaKey>), u64> = HashMap::new();
                let mut pq: BinaryHeap<Reverse<(u64, Point, usize, Vec<PlacedViaKey>)>> =
                    BinaryHeap::new();
                if engine.legal_edge_on(1, 0, [10, 10], [10, 10]).unwrap() {
                    dist.insert(([10, 10], 0, Vec::new()), 0);
                    pq.push(Reverse((0, [10, 10], 0, Vec::new())));
                }
                let mut found = None;
                while let Some(Reverse((g, p, l, vias))) = pq.pop() {
                    if dist.get(&(p, l, vias.clone())).is_some_and(|&d| d < g) {
                        continue;
                    }
                    if p == [30, 10] && l == 2 {
                        found = Some(g);
                        break;
                    }
                    for d in [[10, 0], [-10, 0], [0, 10], [0, -10]] {
                        let q = [p[0] + d[0], p[1] + d[1]];
                        if engine.legal_edge_on(1, l, p, q).unwrap() {
                            let ng = g + 1;
                            let k = (q, l, vias.clone());
                            if dist.get(&k).is_none_or(|&old| ng < old) {
                                dist.insert(k, ng);
                                pq.push(Reverse((ng, q, l, vias.clone())));
                            }
                        }
                    }
                    for tl in 0..3usize {
                        if tl == l {
                            continue;
                        }
                        let mut cands = vec![(0, 2, ViaKind::Through, 0u8)];
                        if allow_blind && (l.min(tl) > 0 || l.max(tl) < 2) {
                            cands.push((l.min(tl), l.max(tl), ViaKind::BlindBuried, 1u8));
                        }
                        for (s, e, kind, kcode) in cands {
                            let pv = PlacedViaKey {
                                at: p,
                                start_layer: s as u8,
                                end_layer: e as u8,
                                kind: kcode,
                            };
                            if vias.contains(&pv) {
                                continue;
                            }
                            if engine.legal_via(1, p, s, e, kind, &vias).unwrap().is_some() {
                                let mut nv = vias.clone();
                                nv.push(pv);
                                nv.sort_unstable();
                                let ng = g + via_cost;
                                let k = (p, tl, nv.clone());
                                if dist.get(&k).is_none_or(|&old| ng < old) {
                                    dist.insert(k, ng);
                                    pq.push(Reverse((ng, p, tl, nv)));
                                }
                            }
                        }
                    }
                }
                found
            };
            match (oracle_cost, actual) {
                (Some(c), Ok(path)) => {
                    reachable += 1;
                    assert_eq!(path.steps, c, "allow_blind={allow_blind} mask={mask}");
                    for e in &path.edges {
                        if let PathEdge::Track { start, end, layer } = *e {
                            assert!(engine.legal_edge_on(1, layer as usize, start, end).unwrap());
                        }
                    }
                }
                (None, Err(err)) => {
                    unreachable += 1;
                    assert_eq!(err.status, Status::Unroutable);
                }
                (exp, got) => panic!(
                    "mismatch allow_blind={allow_blind} mask={mask}: oracle={exp:?} got={got:?}"
                ),
            }
        }
    }
    assert!(reachable > 0 && unreachable > 0);
}

#[test]
fn two_via_position_only_witness_and_max_expansions_budget() {
    // 2-via position-only witness: short F.Cu->In1.Cu->B.Cu path places V1 at [20, 10] which
    // blocks the only exit via V2 at [20, 20] (dist 10 < hole_to_hole 12); longer path places
    // V1' at [0, 10] and succeeds. Also checks max_expansions=15 returns BudgetExhausted, never Unroutable.
    let stack = vec!["F.Cu".to_owned(), "In1.Cu".to_owned(), "B.Cu".to_owned()];
    let mut input = Input {
        version: 1,
        source_id: "c".repeat(64),
        layer: "F.Cu".into(),
        layers: stack,
        bounds: Bounds {
            min: [-10, 0],
            max: [50, 40],
        },
        rules: Rules {
            width_nm: 2,
            clearance_nm: 1,
            grid_nm: 10,
            edge_clearance_nm: 1,
            hole_clearance_nm: 2,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![
            Net {
                id: 0,
                name: String::new(),
            },
            Net {
                id: 1,
                name: "SIG".into(),
            },
        ],
        pads: vec![
            Pad {
                id: id(1),
                net: 1,
                at: [10, 10],
                layers: vec!["F.Cu".into()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 1 },
                drill: None,
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
                footprint_ref: None,
                pad_number: None,
                fromto_id: None,
            },
            Pad {
                id: id(2),
                net: 1,
                at: [20, 30],
                layers: vec!["B.Cu".into()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 1 },
                drill: None,
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
                footprint_ref: None,
                pad_number: None,
                fromto_id: None,
            },
        ],
        tracks: vec![
            Track {
                id: id(10),
                net: 0,
                layer: "In1.Cu".into(),
                start: [20, 30],
                end: [30, 30],
                width_nm: 4,
                locked: true,
            },
            Track {
                id: id(11),
                net: 0,
                layer: "In1.Cu".into(),
                start: [10, 20],
                end: [10, 30],
                width_nm: 4,
                locked: true,
            },
            Track {
                id: id(12),
                net: 0,
                layer: "F.Cu".into(),
                start: [10, 20],
                end: [20, 20],
                width_nm: 4,
                locked: true,
            },
            Track {
                id: id(15),
                net: 0,
                layer: "F.Cu".into(),
                start: [0, 30],
                end: [30, 30],
                width_nm: 4,
                locked: true,
            },
            Track {
                id: id(13),
                net: 0,
                layer: "B.Cu".into(),
                start: [0, 10],
                end: [30, 10],
                width_nm: 4,
                locked: true,
            },
            Track {
                id: id(14),
                net: 0,
                layer: "B.Cu".into(),
                start: [30, 10],
                end: [30, 30],
                width_nm: 4,
                locked: true,
            },
            Track {
                id: id(16),
                net: 0,
                layer: "B.Cu".into(),
                start: [0, 20],
                end: [10, 30],
                width_nm: 4,
                locked: true,
            },
            Track {
                id: id(17),
                net: 0,
                layer: "B.Cu".into(),
                start: [30, 30],
                end: [40, 30],
                width_nm: 4,
                locked: true,
            },
        ],
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 5000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: None,
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    input.project_rules = Some(
        serde_json::json!({
            "meta": {"version": 3},
            "board": {"design_settings": {"rules": {
                "min_via_diameter": 0.000004,
                "min_through_hole_diameter": 0.000002,
                "min_hole_to_hole": 0.000010,
                "allow_blind_buried_vias": true,
                "allow_microvias": false
            }}},
            "net_settings": {
                "classes": [{
                    "name": "Default",
                    "track_width": 0.000002,
                    "clearance": 0.000001,
                    "via_diameter": 0.000004,
                    "via_drill": 0.000002
                }]
            }
        })
        .to_string(),
    );
    let engine = Engine::new(input.clone()).unwrap();
    let res = join_components(
        &engine,
        1,
        &[Copper::Pad(&engine.input.pads[0])],
        &[vec![Copper::Pad(&engine.input.pads[1])]],
        5000,
        &mut 0,
    )
    .expect("2-via position-only witness must find legal route");
    let via_count = res
        .edges
        .iter()
        .filter(|e| matches!(e, PathEdge::Via(_)))
        .count();
    assert!(via_count >= 2);
    for e in &res.edges {
        if let PathEdge::Track { start, end, layer } = *e {
            assert!(engine.legal_edge_on(1, layer as usize, start, end).unwrap());
        }
    }

    // max_expansions=15 on a distant target returns BudgetExhausted, never Unroutable.
    let mut far_input = input;
    far_input.bounds = Bounds {
        min: [-10, 0],
        max: [700, 40],
    };
    far_input.tracks.clear();
    far_input.pads[1].at = [650, 10];
    let far_engine = Engine::new(far_input).unwrap();
    let err = join_components(
        &far_engine,
        1,
        &[Copper::Pad(&far_engine.input.pads[0])],
        &[vec![Copper::Pad(&far_engine.input.pads[1])]],
        15,
        &mut 0,
    )
    .unwrap_err();
    assert_eq!(err.status, Status::BudgetExhausted);
}

#[test]
fn three_via_last_via_only_counterexample_witness_re02() {
    use std::cmp::Reverse;
    use std::collections::{BinaryHeap, HashMap};

    // 4-layer world with blind/buried vias and hole_to_hole=10 (min center dist 12 on grid 10):
    // Path A: [10,10](F.Cu)->[20,10]->V1(F..In2)->[30,10]->[40,10]->[40,20]->V2(In1..In2)->[30,20]->[20,20](In1.Cu)
    // Path B: [10,10](F.Cu)->[0,10]->V1'(F..In2)->[0,20]->[0,30]->[40,30]->[40,20]->V2(In1..In2)->[30,20]->[20,20](In1.Cu)
    // Both reach ([20,20], In1.Cu, dir=-x) with last_via=V2@[40,20]. Path A is shorter, so a last-via-only
    // probe settles ([20,20], In1.Cu, -x, V2) with {V1@[20,10], V2@[40,20]} and drops Path B. The only exit
    // to target [20,30](B.Cu) is V3@[20,20](In1..B), which conflicts with V1@[20,10] (dist 10 < 12) so
    // last_via_only returns Unroutable, while production full via-history search finds the legal 3-via path!
    let stack = vec![
        "F.Cu".to_owned(),
        "In1.Cu".to_owned(),
        "In2.Cu".to_owned(),
        "B.Cu".to_owned(),
    ];
    let mut pads = vec![
        Pad {
            id: id(1),
            net: 1,
            at: [10, 10],
            layers: vec!["F.Cu".into()],
            local_clearance_nm: None,
            shape: Shape::Circle { radius_nm: 1 },
            drill: None,
            zone_connection: crate::model::PadZoneConnection::Inherited,
            thermal_gap_nm: None,
            thermal_spoke_width_nm: None,
            thermal_spoke_angle_mdeg: None,
            orientation_mdeg: 0,
            footprint_ref: None,
            pad_number: None,
            fromto_id: None,
        },
        Pad {
            id: id(2),
            net: 1,
            at: [20, 30],
            layers: vec!["B.Cu".into()],
            local_clearance_nm: None,
            shape: Shape::Circle { radius_nm: 1 },
            drill: None,
            zone_connection: crate::model::PadZoneConnection::Inherited,
            thermal_gap_nm: None,
            thermal_spoke_width_nm: None,
            thermal_spoke_angle_mdeg: None,
            orientation_mdeg: 0,
            footprint_ref: None,
            pad_number: None,
            fromto_id: None,
        },
    ];
    let mut tracks = Vec::new();
    let mut add_block = |nid: u64, layer: &str, a: Point, b: Point| {
        if a == b {
            pads.push(Pad {
                id: id(nid),
                net: 0,
                at: a,
                layers: vec![layer.to_owned()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 2 },
                drill: None,
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
                footprint_ref: None,
                pad_number: None,
                fromto_id: None,
            });
        } else {
            tracks.push(Track {
                id: id(nid),
                net: 0,
                layer: layer.to_owned(),
                start: a,
                end: b,
                width_nm: 4,
                locked: true,
            });
        }
    };
    // Force start->V1/V1' on F.Cu; block [20,20] & [20,30] on F.Cu and [10,20],[10,30] on F.Cu.
    add_block(10, "F.Cu", [-10, 20], [50, 20]);
    add_block(11, "F.Cu", [-10, 30], [50, 30]);
    add_block(12, "F.Cu", [-10, 0], [50, 0]);
    add_block(13, "F.Cu", [-10, 40], [50, 40]);
    add_block(14, "F.Cu", [30, 10], [30, 10]);
    // Block B.Cu everywhere except [20,20]->[20,30]
    add_block(20, "B.Cu", [-10, 10], [50, 10]);
    add_block(21, "B.Cu", [-10, 20], [10, 20]);
    add_block(22, "B.Cu", [30, 20], [50, 20]);
    add_block(23, "B.Cu", [-10, 30], [10, 30]);
    add_block(24, "B.Cu", [30, 30], [50, 30]);
    add_block(25, "B.Cu", [-10, 40], [50, 40]);
    add_block(26, "B.Cu", [-10, 0], [50, 0]);
    // Block In1.Cu exits from [20,20] except arriving from [30,20] (use [20,15] between V1 and V3)
    add_block(30, "In1.Cu", [10, 20], [10, 20]);
    add_block(31, "In1.Cu", [20, 15], [20, 15]);
    add_block(32, "In1.Cu", [20, 30], [20, 30]);
    add_block(33, "In1.Cu", [0, 20], [0, 30]);
    add_block(34, "In1.Cu", [30, 10], [30, 10]);
    add_block(35, "In1.Cu", [30, 30], [30, 30]);
    add_block(36, "In1.Cu", [10, 10], [10, 10]);
    add_block(37, "In1.Cu", [10, 30], [10, 30]);
    add_block(38, "In1.Cu", [-10, 40], [50, 40]);
    add_block(39, "In1.Cu", [-10, 0], [50, 0]);
    add_block(50, "In1.Cu", [40, 10], [40, 10]);
    add_block(51, "In1.Cu", [40, 30], [40, 30]);
    // Block In2.Cu direct drop to [20,20]/[20,30] without blocking V3 through-path at [20,20]
    add_block(40, "In2.Cu", [10, 20], [10, 20]);
    add_block(41, "In2.Cu", [20, 30], [20, 30]);
    add_block(42, "In2.Cu", [10, 30], [10, 30]);
    add_block(43, "In2.Cu", [10, 10], [10, 10]);
    add_block(44, "In2.Cu", [30, 20], [30, 20]);
    add_block(45, "In2.Cu", [-10, 0], [50, 0]);
    add_block(46, "In2.Cu", [20, 15], [20, 15]);

    let mut input = Input {
        version: 1,
        source_id: "d".repeat(64),
        layer: "F.Cu".into(),
        layers: stack,
        bounds: Bounds {
            min: [-10, 0],
            max: [50, 50],
        },
        rules: Rules {
            width_nm: 2,
            clearance_nm: 1,
            grid_nm: 10,
            edge_clearance_nm: 1,
            hole_clearance_nm: 2,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![
            Net {
                id: 0,
                name: String::new(),
            },
            Net {
                id: 1,
                name: "SIG".into(),
            },
        ],
        pads,
        tracks,
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 50_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: None,
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    input.project_rules = Some(
        serde_json::json!({
            "meta": {"version": 3},
            "board": {"design_settings": {"rules": {
                "min_via_diameter": 0.000004,
                "min_through_hole_diameter": 0.000002,
                "min_hole_to_hole": 0.000010,
                "allow_blind_buried_vias": true,
                "allow_microvias": false
            }}},
            "net_settings": {
                "classes": [{
                    "name": "Default",
                    "track_width": 0.000002,
                    "clearance": 0.000001,
                    "via_diameter": 0.000004,
                    "via_drill": 0.000002
                }]
            }
        })
        .to_string(),
    );
    let engine = Engine::new(input).unwrap();
    let res = join_components(
        &engine,
        1,
        &[Copper::Pad(&engine.input.pads[0])],
        &[vec![Copper::Pad(&engine.input.pads[1])]],
        50_000,
        &mut 0,
    )
    .expect("full via-history search must find 3-via route");
    let via_count = res
        .edges
        .iter()
        .filter(|e| matches!(e, PathEdge::Via(_)))
        .count();
    assert!(via_count >= 3, "expected >= 3 vias, got {:?}", res.edges);

    // Reference last-via-only Dijkstra probe on the exact same transition rules:
    // dominance key is (at, layer, dir, last_via_only).
    let via_cost = engine.effective_rules.via_cost.max(1);
    let mut best_last: HashMap<(Point, usize, u8, Option<PlacedViaKey>), u64> = HashMap::new();
    let mut pq: BinaryHeap<
        Reverse<(
            u64,
            Point,
            usize,
            u8,
            Option<PlacedViaKey>,
            Vec<PlacedViaKey>,
        )>,
    > = BinaryHeap::new();
    best_last.insert(([10, 10], 0, 4, None), 0);
    pq.push(Reverse((0, [10, 10], 0, 4, None, Vec::new())));
    let mut last_via_only_found = None;
    while let Some(Reverse((g, p, l, d, lv, hist))) = pq.pop() {
        if best_last.get(&(p, l, d, lv)).is_some_and(|&old| old < g) {
            continue;
        }
        if p == [20, 30] && l == 3 {
            last_via_only_found = Some((g, hist.clone()));
            break;
        }
        for (dc, delta) in [[10, 0], [0, 10], [-10, 0], [0, -10]].iter().enumerate() {
            let q = [p[0] + delta[0], p[1] + delta[1]];
            if engine.legal_edge_on(1, l, p, q).unwrap() {
                let k = (q, l, dc as u8, lv);
                let ng = g + 1;
                if best_last.get(&k).is_none_or(|&old| ng < old) {
                    best_last.insert(k, ng);
                    pq.push(Reverse((ng, q, l, dc as u8, lv, hist.clone())));
                }
            }
        }
        for tl in 0..4usize {
            if tl == l {
                continue;
            }
            let (s, e, kind, kcode) = if l.min(tl) == 0 && l.max(tl) == 3 {
                (0, 3, ViaKind::Through, 0u8)
            } else {
                (l.min(tl), l.max(tl), ViaKind::BlindBuried, 1u8)
            };
            let pv = PlacedViaKey {
                at: p,
                start_layer: s as u8,
                end_layer: e as u8,
                kind: kcode,
            };
            if hist.iter().any(|h| h.at == p) {
                continue;
            }
            if engine.legal_via(1, p, s, e, kind, &hist).unwrap().is_some() {
                let mut nh = hist.clone();
                nh.push(pv);
                let k = (p, tl, 4, Some(pv));
                let ng = g + via_cost;
                if best_last.get(&k).is_none_or(|&old| ng < old) {
                    best_last.insert(k, ng);
                    pq.push(Reverse((ng, p, tl, 4, Some(pv), nh)));
                }
            }
        }
    }
    assert!(
        last_via_only_found.is_none(),
        "last-via-only probe must fail (Unroutable) on RE-02 3-via witness, got {last_via_only_found:?}, prod={:?}",
        res.edges
    );
}

#[test]
fn cegar_mr_and_backward_h_enforce_dru_via_count_across_rounds() {
    // 4-layer board with hole_to_hole=30 (drill=2 -> min center dist >= 32 on grid=10)
    // and full-height F.Cu/B.Cu walls at x=50 forcing >= 2 vias.
    // Pad 1 at [40,20] (F.Cu), Pad 2 at [60,20] (B.Cu).
    // Round 1 (R = empty) places conflicting V1@[40,20] & V2@[60,20] (dist 20 < 32),
    // expanding R and triggering Round 2+ with backward Dijkstra h'.
    // Verify DruConstraint::ViaCount { max } is enforced in both Round 1 (max=1 -> Unroutable)
    // and Round 2+ (max=2 -> finds conflict-free 2-via detour V1@[20,20], V2@[60,20] with
    // exactly 2 vias, while a 3-via witness board with max=2 fails Unroutable in Round 2+).
    let stack = vec![
        "F.Cu".to_owned(),
        "In1.Cu".to_owned(),
        "In2.Cu".to_owned(),
        "B.Cu".to_owned(),
    ];
    let pads = vec![
        Pad {
            id: id(1),
            net: 1,
            at: [40, 20],
            layers: vec!["F.Cu".into()],
            local_clearance_nm: None,
            shape: Shape::Circle { radius_nm: 1 },
            drill: None,
            zone_connection: crate::model::PadZoneConnection::Inherited,
            thermal_gap_nm: None,
            thermal_spoke_width_nm: None,
            thermal_spoke_angle_mdeg: None,
            orientation_mdeg: 0,
            footprint_ref: None,
            pad_number: None,
            fromto_id: None,
        },
        Pad {
            id: id(2),
            net: 1,
            at: [60, 20],
            layers: vec!["B.Cu".into()],
            local_clearance_nm: None,
            shape: Shape::Circle { radius_nm: 1 },
            drill: None,
            zone_connection: crate::model::PadZoneConnection::Inherited,
            thermal_gap_nm: None,
            thermal_spoke_width_nm: None,
            thermal_spoke_angle_mdeg: None,
            orientation_mdeg: 0,
            footprint_ref: None,
            pad_number: None,
            fromto_id: None,
        },
    ];
    let tracks = vec![
        Track {
            id: id(10),
            net: 0,
            layer: "F.Cu".into(),
            start: [50, 0],
            end: [50, 40],
            width_nm: 4,
            locked: true,
        },
        Track {
            id: id(11),
            net: 0,
            layer: "B.Cu".into(),
            start: [50, 0],
            end: [50, 40],
            width_nm: 4,
            locked: true,
        },
    ];
    let make_input = |max_vc: u32| Input {
        version: 1,
        source_id: "e".repeat(64),
        layer: "F.Cu".into(),
        layers: stack.clone(),
        bounds: Bounds {
            min: [0, 0],
            max: [100, 40],
        },
        rules: Rules {
            width_nm: 2,
            clearance_nm: 1,
            grid_nm: 10,
            edge_clearance_nm: 1,
            hole_clearance_nm: 2,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![
            Net {
                id: 0,
                name: String::new(),
            },
            Net {
                id: 1,
                name: "SIG".into(),
            },
        ],
        pads: pads.clone(),
        tracks: tracks.clone(),
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 50_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: Some(
            serde_json::json!({
                "meta": {"version": 3},
                "board": {"design_settings": {"rules": {
                    "min_via_diameter": 0.000004,
                    "min_through_hole_diameter": 0.000002,
                    "min_hole_to_hole": 0.000030,
                    "allow_blind_buried_vias": false,
                    "allow_microvias": false
                }}},
                "net_settings": {
                    "classes": [{
                        "name": "Default",
                        "track_width": 0.000002,
                        "clearance": 0.000001,
                        "via_diameter": 0.000004,
                        "via_drill": 0.000002
                    }]
                }
            })
            .to_string(),
        ),
        custom_rules: Some(format!(
            "(version 1)\n(rule \"vc\" (constraint via_count (max {max_vc})))"
        )),
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };

    // max_via_count = 1 must refuse Unroutable (cannot cross F.Cu/B.Cu walls with <= 1 via).
    let eng1 = Engine::new(make_input(1)).unwrap();
    let err1 = join_components(
        &eng1,
        1,
        &[Copper::Pad(&eng1.input.pads[0])],
        &[vec![Copper::Pad(&eng1.input.pads[1])]],
        50_000,
        &mut 0,
    )
    .unwrap_err();
    assert_eq!(err1.status, Status::Unroutable);

    // max_via_count = 2: Round 1 hits V1/V2 hole-to-hole conflict, Round 2+ (M_R + h')
    // finds the legal conflict-free 2-via route V1@[20,20] -> V2@[60,20] (dist 40 >= 32).
    let eng2 = Engine::new(make_input(2)).unwrap();
    let path2 = join_components(
        &eng2,
        1,
        &[Copper::Pad(&eng2.input.pads[0])],
        &[vec![Copper::Pad(&eng2.input.pads[1])]],
        50_000,
        &mut 0,
    )
    .expect("Round 2+ M_R + h' must find legal 2-via route under via_count max 2");
    let vias2: Vec<PlacedViaKey> = path2
        .edges
        .iter()
        .filter_map(|e| match *e {
            PathEdge::Via(pv) => Some(pv),
            _ => None,
        })
        .collect();
    assert_eq!(vias2.len(), 2, "expected 2 vias, got {vias2:?}");
    let dx = i128::from(vias2[0].at[0] - vias2[1].at[0]);
    let dy = i128::from(vias2[0].at[1] - vias2[1].at[1]);
    assert!(dx * dx + dy * dy >= 32 * 32);

    // Also verify Round 2+ enforces max_via_count=2 when F.Cu/B.Cu corridors only allow
    // [40,20] on F.Cu and [60,20] on B.Cu (conflict triggers Round 2 M_R + h', which must
    // return Unroutable rather than exceeding max_via_count=2).
    let mut eng3_in = make_input(2);
    eng3_in.tracks.push(Track {
        id: id(12),
        net: 0,
        layer: "F.Cu".into(),
        start: [30, 0],
        end: [30, 40],
        width_nm: 4,
        locked: true,
    });
    eng3_in.tracks.push(Track {
        id: id(13),
        net: 0,
        layer: "B.Cu".into(),
        start: [70, 0],
        end: [70, 40],
        width_nm: 4,
        locked: true,
    });
    let eng3 = Engine::new(eng3_in).unwrap();
    let err3 = join_components(
        &eng3,
        1,
        &[Copper::Pad(&eng3.input.pads[0])],
        &[vec![Copper::Pad(&eng3.input.pads[1])]],
        50_000,
        &mut 0,
    )
    .unwrap_err();
    assert_eq!(err3.status, Status::Unroutable);
}

#[test]
fn track_vs_via_goal_dominance_and_full_span_finished_re02() {
    // 1. Reviewer 1 probe_a: 2L PTH [0,0] on ["F.Cu", "B.Cu"] -> [450_000, 150_000] on ["F.Cu"].
    // Tracks only permitted in y in [-50_000, 50_000], x <= 250_000; a through via at [200_000, 0]
    // lands on P2 (centre distance 291_548 nm, inside the 300_000 nm radius).
    // Also test max_via_count = 1 boundary where Track at [100_000, 0] with vc=1 would dominate Via if conflated.
    let make_probe_a = |max_vc: Option<u32>| {
        let inp = Input {
            version: 1,
            source_id: "f".repeat(64),
            layer: "F.Cu".into(),
            layers: vec!["F.Cu".into(), "B.Cu".into()],
            bounds: Bounds {
                min: [-2_000_000, -2_000_000],
                max: [2_000_000, 2_000_000],
            },
            rules: Rules {
                width_nm: 100_000,
                clearance_nm: 50_000,
                grid_nm: 100_000,
                edge_clearance_nm: 100_000,
                hole_clearance_nm: 0,
                same_net_hole_clearance_nm: 0,
                solder_mask_expansion_nm: 0,
                solder_mask_min_width_nm: 0,
                solder_mask_to_copper_clearance_nm: 0,
            },
            nets: vec![
                Net {
                    id: 0,
                    name: String::new(),
                },
                Net {
                    id: 1,
                    name: "SIG".into(),
                },
            ],
            pads: vec![
                Pad {
                    id: id(1),
                    net: 1,
                    at: [0, 0],
                    layers: vec!["F.Cu".into(), "B.Cu".into()],
                    local_clearance_nm: None,
                    shape: Shape::Circle { radius_nm: 50_000 },
                    drill: Some(DrillShape::Circle {
                        diameter_nm: 50_000,
                    }),
                    zone_connection: crate::model::PadZoneConnection::Inherited,
                    thermal_gap_nm: None,
                    thermal_spoke_width_nm: None,
                    thermal_spoke_angle_mdeg: None,
                    orientation_mdeg: 0,
                    footprint_ref: None,
                    pad_number: None,
                    fromto_id: None,
                },
                Pad {
                    id: id(2),
                    net: 1,
                    at: [450_000, 150_000],
                    layers: vec!["F.Cu".into()],
                    local_clearance_nm: None,
                    shape: Shape::Circle { radius_nm: 100_000 },
                    drill: None,
                    zone_connection: crate::model::PadZoneConnection::Inherited,
                    thermal_gap_nm: None,
                    thermal_spoke_width_nm: None,
                    thermal_spoke_angle_mdeg: None,
                    orientation_mdeg: 0,
                    footprint_ref: None,
                    pad_number: None,
                    fromto_id: None,
                },
            ],
            tracks: Vec::new(),
            vias: Vec::new(),
            rule_areas: vec![
                RuleArea {
                    id: id(10),
                    layers: vec!["F.Cu".into(), "B.Cu".into()],
                    no_tracks: true,
                    no_vias: false,
                    outer: vec![
                        [-1_900_000, 50_000],
                        [1_900_000, 50_000],
                        [1_900_000, 1_900_000],
                        [-1_900_000, 1_900_000],
                    ],
                    holes: Vec::new(),
                    name: None,
                    extra_polygons: Vec::new(),
                    no_pads: false,
                    no_footprints: false,
                    no_zone_fills: false,
                },
                RuleArea {
                    id: id(11),
                    layers: vec!["F.Cu".into(), "B.Cu".into()],
                    no_tracks: true,
                    no_vias: false,
                    outer: vec![
                        [-1_900_000, -1_900_000],
                        [1_900_000, -1_900_000],
                        [1_900_000, -50_000],
                        [-1_900_000, -50_000],
                    ],
                    holes: Vec::new(),
                    name: None,
                    extra_polygons: Vec::new(),
                    no_pads: false,
                    no_footprints: false,
                    no_zone_fills: false,
                },
                RuleArea {
                    id: id(12),
                    layers: vec!["F.Cu".into(), "B.Cu".into()],
                    no_tracks: true,
                    no_vias: false,
                    outer: vec![
                        [250_000, -100_000],
                        [1_900_000, -100_000],
                        [1_900_000, 100_000],
                        [250_000, 100_000],
                    ],
                    holes: Vec::new(),
                    name: None,
                    extra_polygons: Vec::new(),
                    no_pads: false,
                    no_footprints: false,
                    no_zone_fills: false,
                },
            ],
            max_expansions: 50_000,
            limits: Limits::default(),
            holes: Vec::new(),
            board_outline: None,
            graphics: Vec::new(),
            mask_apertures: Vec::new(),
            board_design_settings: None,
            project_rules: Some(
                serde_json::json!({
                    "meta": {"version": 3},
                    "board": {"design_settings": {"rules": {
                        "min_via_diameter": 0.6,
                        "min_through_hole_diameter": 0.3,
                        "allow_blind_buried_vias": false,
                        "allow_microvias": false
                    }}},
                    "net_settings": {"classes": [{
                        "name": "Default",
                        "track_width": 0.1,
                        "clearance": 0.05,
                        "via_diameter": 0.6,
                        "via_drill": 0.3
                    }]}
                })
                .to_string(),
            ),
            custom_rules: max_vc
                .map(|m| format!("(version 1)\n(rule \"vc\" (constraint via_count (max {m})))")),
            effective_rules: None,
            zones: Vec::new(),
            components: Vec::new(),
            stackup: Vec::new(),
            routing_options: None,
        };
        inp
    };
    for max_vc in [None, Some(1)] {
        let eng = Engine::new(make_probe_a(max_vc)).unwrap();
        let path = join_components(
            &eng,
            1,
            &[Copper::Pad(&eng.input.pads[0])],
            &[vec![Copper::Pad(&eng.input.pads[1])]],
            50_000,
            &mut 0,
        )
        .unwrap_or_else(|e| panic!("probe_a (max_vc={max_vc:?}) failed: {e:?}"));
        assert!(
            path.edges.iter().any(|e| matches!(e, PathEdge::Via(_))),
            "probe_a (max_vc={max_vc:?}) must use a Via: {:?}",
            path.edges
        );
    }

    let mut shallow = make_probe_a(None);
    shallow.pads[1].at = [460_000, 160_000];
    let engine = Engine::new(shallow).unwrap();
    assert_eq!(
        join_components(
            &engine,
            1,
            &[Copper::Pad(&engine.input.pads[0])],
            &[vec![Copper::Pad(&engine.input.pads[1])]],
            50_000,
            &mut 0
        )
        .unwrap_err()
        .status,
        Status::Unroutable
    );

    // 2. Reviewer 2 off-grid Via-only contact witness: [10,10]/[20,10] -> [23,14] on B.Cu.
    let mut offgrid_in = Input {
        version: 1,
        source_id: "0".repeat(64),
        layer: "F.Cu".into(),
        layers: vec!["F.Cu".into(), "B.Cu".into()],
        bounds: Bounds {
            min: [0, 0],
            max: [50, 50],
        },
        rules: Rules {
            width_nm: 2,
            clearance_nm: 1,
            grid_nm: 10,
            edge_clearance_nm: 1,
            hole_clearance_nm: 0,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![
            Net {
                id: 0,
                name: String::new(),
            },
            Net {
                id: 1,
                name: "SIG".into(),
            },
        ],
        pads: vec![
            Pad {
                id: id(1),
                net: 1,
                at: [10, 10],
                layers: vec!["F.Cu".into(), "B.Cu".into()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 3 },
                drill: Some(DrillShape::Circle { diameter_nm: 1 }),
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
                footprint_ref: None,
                pad_number: None,
                fromto_id: None,
            },
            Pad {
                id: id(2),
                net: 1,
                at: [23, 14],
                layers: vec!["B.Cu".into()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 1 },
                drill: None,
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
                footprint_ref: None,
                pad_number: None,
                fromto_id: None,
            },
        ],
        tracks: Vec::new(),
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 10_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: Some(
            serde_json::json!({
                "meta": {"version": 3},
                "board": {"design_settings": {"rules": {
                    "min_via_diameter": 0.000010,
                    "min_through_hole_diameter": 0.000002,
                    "allow_blind_buried_vias": false,
                    "allow_microvias": false
                }}},
                "net_settings": {"classes": [{
                    "name": "Default",
                    "track_width": 0.000002,
                    "clearance": 0.000001,
                    "via_diameter": 0.000010,
                    "via_drill": 0.000002
                }]}
            })
            .to_string(),
        ),
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    let eng_off = Engine::new(offgrid_in.clone()).unwrap();
    let path_off = join_components(
        &eng_off,
        1,
        &[Copper::Pad(&eng_off.input.pads[0])],
        &[vec![Copper::Pad(&eng_off.input.pads[1])]],
        10_000,
        &mut 0,
    )
    .expect("off-grid Via-only contact witness from [10,10] must succeed");
    assert!(path_off.edges.iter().any(|e| matches!(e, PathEdge::Via(_))));

    offgrid_in.pads[0].at = [20, 10];
    offgrid_in.pads[0].drill = None;
    let eng_off2 = Engine::new(offgrid_in).unwrap();
    let path_off2 = join_components(
        &eng_off2,
        1,
        &[Copper::Pad(&eng_off2.input.pads[0])],
        &[vec![Copper::Pad(&eng_off2.input.pads[1])]],
        10_000,
        &mut 0,
    )
    .expect("off-grid Via-only contact witness from [20,10] must succeed");
    assert_eq!(path_off2.steps, 40);
}

#[test]
fn layer_scoped_annular_width_and_via_drill_admissible_heuristic_re02() {
    // 1. Reviewer 1 probe_b5: layer-scoped (layer "F.Cu") (constraint annular_width (min 1.0mm))
    // gives effective via diameter 2_200_000 (radius 1_100_000), making Via@[500_000,0] (cost 40)
    // beat the 41-step F.Cu detour around y=9_100_000.
    let mut b5 = Input {
        version: 1,
        source_id: "1".repeat(64),
        layer: "F.Cu".into(),
        layers: vec!["F.Cu".into(), "B.Cu".into()],
        bounds: Bounds {
            min: [-2_000_000, -2_000_000],
            max: [5_000_000, 12_000_000],
        },
        rules: Rules {
            width_nm: 100_000,
            clearance_nm: 100_000,
            grid_nm: 500_000,
            edge_clearance_nm: 100_000,
            hole_clearance_nm: 0,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![
            Net {
                id: 0,
                name: String::new(),
            },
            Net {
                id: 1,
                name: "SIG".into(),
            },
        ],
        pads: vec![
            Pad {
                id: id(1),
                net: 1,
                at: [0, 0],
                layers: vec!["F.Cu".into(), "B.Cu".into()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 100_000 },
                drill: Some(DrillShape::Circle {
                    diameter_nm: 100_000,
                }),
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
                footprint_ref: None,
                pad_number: None,
                fromto_id: None,
            },
            Pad {
                id: id(2),
                net: 1,
                at: [500_000, 0],
                layers: vec!["B.Cu".into()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 100_000 },
                drill: None,
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
                footprint_ref: None,
                pad_number: None,
                fromto_id: None,
            },
            Pad {
                id: id(3),
                net: 1,
                at: [1_500_000, 0],
                layers: vec!["F.Cu".into()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 100_000 },
                drill: None,
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
                footprint_ref: None,
                pad_number: None,
                fromto_id: None,
            },
        ],
        tracks: vec![Track {
            id: id(10),
            net: 1,
            layer: "B.Cu".into(),
            start: [0, 0],
            end: [500_000, 0],
            width_nm: 100_000,
            locked: true,
        }],
        vias: Vec::new(),
        rule_areas: vec![RuleArea {
            id: id(11),
            layers: vec!["F.Cu".into()],
            no_tracks: true,
            no_vias: false,
            outer: vec![
                [900_000, -1_500_000],
                [1_100_000, -1_500_000],
                [1_100_000, 9_100_000],
                [900_000, 9_100_000],
            ],
            holes: Vec::new(),
            name: None,
            extra_polygons: Vec::new(),
            no_pads: false,
            no_footprints: false,
            no_zone_fills: false,
        }],
        max_expansions: 50_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: Some(
            serde_json::json!({
                "meta": {"version": 3},
                "board": {"design_settings": {"rules": {
                    "min_via_diameter": 0.2,
                    "min_through_hole_diameter": 0.2,
                    "allow_blind_buried_vias": false,
                    "allow_microvias": false
                }}},
                "net_settings": {"classes": [{
                    "name": "Default",
                    "track_width": 0.1,
                    "clearance": 0.1,
                    "via_diameter": 0.2,
                    "via_drill": 0.2
                }]}
            })
            .to_string(),
        ),
        custom_rules: Some(
            "(version 1)\n(rule \"ann\" (layer \"F.Cu\") (constraint annular_width (min 1.0mm)))"
                .into(),
        ),
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    // The original centered 0.2 mm bore removes the complete B.Cu terminal.
    // One grid step along B.Cu allows the via at x=1 mm. Moving only the
    // terminal to x=0.4 mm leaves its copper on the original via's annulus.
    for (terminal_x, cost) in [(500_000, 41), (400_000, 40)] {
        b5.pads[1].at[0] = terminal_x;
        let eng_b5 = Engine::new(b5.clone()).unwrap();
        let b5_t0 = eng_b5.copper().tracks().next().unwrap();
        let path_b5 = join_components(
            &eng_b5,
            1,
            &[
                Copper::Pad(&eng_b5.input.pads[0]),
                Copper::Pad(&eng_b5.input.pads[1]),
                Copper::Track(b5_t0),
            ],
            &[vec![Copper::Pad(&eng_b5.input.pads[2])]],
            50_000,
            &mut 0,
        )
        .unwrap();
        assert_eq!(
            path_b5.steps, cost,
            "probe_b5 must choose the least-cost supported via: {:?}",
            path_b5.edges
        );
        assert!(path_b5.edges.iter().any(|e| matches!(e, PathEdge::Via(_))));

        assert_eq!(crate::run(b5.clone()).status, Status::Complete);
    }

    // 2. Challenger 1 Probe 4: 3L board with min_via_annular_width = 1nm and
    // (layer "B.Cu") (constraint hole_size (min 0.000044mm)) gives drill = 44nm,
    // effective via diameter = 46 nm. The original first 10 nm step leaves
    // the source inside the bore. With a 30 nm grid the first step clears
    // the bore and the same 22 nm gap to the next pad reaches the annulus.
    // The F.Cu alternative stays 42 steps away in both geometries.
    for (grid, cost) in [(10, 42), (30, 41)] {
        let near = grid + 22;
        let far = 2 - 42 * grid;
        let p4 = Input {
        version: 1,
        source_id: "2".repeat(64),
        layer: "F.Cu".into(),
        layers: vec!["F.Cu".into(), "In1.Cu".into(), "B.Cu".into()],
        bounds: Bounds {
            min: [-50 * grid, -100],
            max: [200, 100],
        },
        rules: Rules {
            width_nm: 2,
            clearance_nm: 1,
            grid_nm: grid,
            edge_clearance_nm: 1,
            hole_clearance_nm: 0,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![
            Net {
                id: 0,
                name: String::new(),
            },
            Net {
                id: 1,
                name: "SIG".into(),
            },
        ],
        pads: vec![
            Pad {
                id: id(1),
                net: 1,
                at: [0, 10],
                layers: vec!["F.Cu".into()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 1 },
                drill: None,
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
            footprint_ref: None,
            pad_number: None,
            fromto_id: None,
},
            Pad {
                id: id(2),
                net: 1,
                at: [near, 10],
                layers: vec!["B.Cu".into()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 1 },
                drill: None,
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
            footprint_ref: None,
            pad_number: None,
            fromto_id: None,
},
            Pad {
                id: id(3),
                net: 1,
                at: [far, 10],
                layers: vec!["F.Cu".into()],
                local_clearance_nm: None,
                // The original target has an imported 2 nm via in a 2 nm pad.
                // Give the new control copper outside that existing bore.
                shape: Shape::Circle { radius_nm: if grid == 10 { 1 } else { 2 } },
                drill: None,
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
            footprint_ref: None,
            pad_number: None,
            fromto_id: None,
},
        ],
        tracks: vec![
            Track {
                id: id(10),
                net: 1,
                layer: "B.Cu".into(),
                start: [far, 10],
                end: [far, 60],
                width_nm: 2,
                locked: true,
            },
            Track {
                id: id(12),
                net: 1,
                layer: "B.Cu".into(),
                start: [far, 60],
                end: [near, 60],
                width_nm: 2,
                locked: true,
            },
            Track {
                id: id(13),
                net: 1,
                layer: "B.Cu".into(),
                start: [near, 60],
                end: [near, 10],
                width_nm: 2,
                locked: true,
            },
        ],
        vias: vec![Via {
            id: id(11),
            net: 1,
            at: [far, 10],
            diameter_nm: 4,
            drill_nm: 2,
            start_layer: "F.Cu".into(),
            end_layer: "B.Cu".into(),
            kind: ViaKind::Through,
            locked: true,
        }],
        rule_areas: Vec::new(),
        max_expansions: 50_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: Some(
            serde_json::json!({
                "meta": {"version": 3},
                "board": {"design_settings": {"rules": {
                    "min_via_diameter": 0.000004,
                    "min_via_annular_width": 0.000001,
                    "min_through_hole_diameter": 0.000002,
                    "allow_blind_buried_vias": false,
                    "allow_microvias": false
                }}},
                "net_settings": {"classes": [{
                    "name": "Default",
                    "track_width": 0.000002,
                    "clearance": 0.000001,
                    "via_diameter": 0.000004,
                    "via_drill": 0.000002,
                    "microvia_diameter": 0.000004,
                    "microvia_drill": 0.000002
                }]}
            })
            .to_string(),
        ),
        custom_rules: Some(
            "(version 1)\n(rule \"big_bcu_drill\" (layer \"B.Cu\") (constraint hole_size (min 0.000044mm)))"
                .into(),
        ),
        effective_rules: None,
        zones: Vec::new(),
            components: Vec::new(),
            stackup: Vec::new(),
            routing_options: None,
};
        assert_eq!(crate::run(p4.clone()).status, Status::Complete);
        let eng_p4 = Engine::new(p4).unwrap();
        let p4_tracks: Vec<_> = eng_p4.copper().tracks().map(Copper::Track).collect();
        let p4_v0 = eng_p4.copper().vias().next().unwrap();
        let mut p4_targets = vec![
            Copper::Pad(&eng_p4.input.pads[1]),
            Copper::Pad(&eng_p4.input.pads[2]),
            Copper::Via(p4_v0),
        ];
        p4_targets.extend(p4_tracks);
        let path_p4 = join_components(
            &eng_p4,
            1,
            &[Copper::Pad(&eng_p4.input.pads[0])],
            &[p4_targets],
            50_000,
            &mut 0,
        )
        .unwrap();
        assert_eq!(
            path_p4.steps, cost,
            "Probe 4 must choose the least-cost supported route: {:?}",
            path_p4.edges
        );
        assert_eq!(
            path_p4.edges.iter().any(|e| matches!(e, PathEdge::Via(_))),
            grid == 30
        );
    }
}

#[test]
fn probe5_same_net_hole_clearance_same_path_vias_satisfy_legal_edge_on_reload() {
    let mut i = Input {
        version: 1,
        source_id: "3".repeat(64),
        layer: "F.Cu".into(),
        layers: vec!["F.Cu".into(), "B.Cu".into()],
        bounds: Bounds {
            min: [-20, 0],
            max: [60, 60],
        },
        rules: Rules {
            width_nm: 2,
            clearance_nm: 1,
            grid_nm: 10,
            edge_clearance_nm: 1,
            hole_clearance_nm: 0,
            same_net_hole_clearance_nm: 10,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![
            Net {
                id: 0,
                name: String::new(),
            },
            Net {
                id: 1,
                name: "SIG".into(),
            },
        ],
        pads: vec![
            Pad {
                id: id(1),
                net: 1,
                at: [10, 10],
                layers: vec!["F.Cu".into()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 1 },
                drill: None,
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
                footprint_ref: None,
                pad_number: None,
                fromto_id: None,
            },
            Pad {
                id: id(2),
                net: 1,
                at: [30, 20],
                layers: vec!["B.Cu".into()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 1 },
                drill: None,
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
                footprint_ref: None,
                pad_number: None,
                fromto_id: None,
            },
        ],
        tracks: Vec::new(),
        vias: Vec::new(),
        rule_areas: vec![RuleArea {
            id: id(20),
            layers: vec!["F.Cu".into()],
            no_tracks: false,
            no_vias: true,
            outer: vec![[5, 0], [55, 0], [55, 55], [5, 55]],
            holes: Vec::new(),
            name: None,
            extra_polygons: Vec::new(),
            no_pads: false,
            no_footprints: false,
            no_zone_fills: false,
        }],
        max_expansions: 50_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: Some(
            serde_json::json!({
                "meta": {"version": 3},
                "board": {"design_settings": {"rules": {
                    "min_via_diameter": 0.000004,
                    "min_through_hole_diameter": 0.000002,
                    "allow_blind_buried_vias": false,
                    "allow_microvias": false
                }}},
                "net_settings": {"classes": [{
                    "name": "Default",
                    "track_width": 0.000002,
                    "clearance": 0.000001,
                    "via_diameter": 0.000004,
                    "via_drill": 0.000002
                }]}
            })
            .to_string(),
        ),
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    let mut eng = Engine::new(i.clone()).unwrap();
    eng.route(1, 50_000).unwrap();
    let vias: Vec<Via> = eng.copper().vias().cloned().collect();
    let tracks: Vec<Track> = eng.copper().tracks().cloned().collect();
    assert!(!vias.is_empty());

    for (idx, mut v) in vias.into_iter().enumerate() {
        v.id = id(100 + idx as u64);
        v.locked = true;
        i.vias.push(v);
    }
    let reload = Engine::new(i).unwrap();
    for t in &tracks {
        let l_idx = reload.layer_index(&t.layer).unwrap();
        assert!(
            reload.legal_edge_on(t.net, l_idx, t.start, t.end).unwrap(),
            "emitted track {t:?} violates Engine::legal_edge_on against emitted vias"
        );
    }
}

#[test]
fn probe_d_350_open_vs_ctrl_re02() {
    // Reviewer 1 probe_d_350_open vs probe_d_350_ctrl:
    // Short branch [0,0]->[100k,0]->[100k,100k]->[400k,100k] violates Via@[400k,100k]'s moat
    // (same_net_hole_clearance_nm = 350_000), while longer detour via [-100k,0]->[-100k,100k] is legal.
    let make_probe_d = |block_short_east: bool| {
        let mut rule_areas = vec![
            // Allow vias ONLY around [400_000, 100_000]
            RuleArea {
                id: id(10),
                layers: vec!["F.Cu".into(), "B.Cu".into()],
                no_tracks: false,
                no_vias: true,
                outer: vec![
                    [-1_000_000, -1_000_000],
                    [340_000, -1_000_000],
                    [340_000, 1_000_000],
                    [-1_000_000, 1_000_000],
                ],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
            RuleArea {
                id: id(11),
                layers: vec!["F.Cu".into(), "B.Cu".into()],
                no_tracks: false,
                no_vias: true,
                outer: vec![
                    [460_000, -1_000_000],
                    [1_000_000, -1_000_000],
                    [1_000_000, 1_000_000],
                    [460_000, 1_000_000],
                ],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
            RuleArea {
                id: id(12),
                layers: vec!["F.Cu".into(), "B.Cu".into()],
                no_tracks: false,
                no_vias: true,
                outer: vec![
                    [340_000, -1_000_000],
                    [460_000, -1_000_000],
                    [460_000, 40_000],
                    [340_000, 40_000],
                ],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
            RuleArea {
                id: id(13),
                layers: vec!["F.Cu".into(), "B.Cu".into()],
                no_tracks: false,
                no_vias: true,
                outer: vec![
                    [340_000, 160_000],
                    [460_000, 160_000],
                    [460_000, 1_000_000],
                    [340_000, 1_000_000],
                ],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
            // Force F.Cu tracks: block y <= -40k, y >= 140k, x >= 440k, [0,0]->[0,100k], and direct y=100k east of [100k,100k] except y=100k corridor
            RuleArea {
                id: id(14),
                layers: vec!["F.Cu".into()],
                no_tracks: true,
                no_vias: false,
                outer: vec![
                    [-1_000_000, -1_000_000],
                    [1_000_000, -1_000_000],
                    [1_000_000, -40_000],
                    [-1_000_000, -40_000],
                ],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
            RuleArea {
                id: id(15),
                layers: vec!["F.Cu".into()],
                no_tracks: true,
                no_vias: false,
                outer: vec![
                    [-1_000_000, 140_000],
                    [1_000_000, 140_000],
                    [1_000_000, 1_000_000],
                    [-1_000_000, 1_000_000],
                ],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
            RuleArea {
                id: id(16),
                layers: vec!["F.Cu".into()],
                no_tracks: true,
                no_vias: false,
                outer: vec![
                    [440_000, -40_000],
                    [1_000_000, -40_000],
                    [1_000_000, 140_000],
                    [440_000, 140_000],
                ],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
            RuleArea {
                id: id(17),
                layers: vec!["F.Cu".into()],
                no_tracks: true,
                no_vias: false,
                outer: vec![
                    [-20_000, 40_000],
                    [20_000, 40_000],
                    [20_000, 60_000],
                    [-20_000, 60_000],
                ],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
            RuleArea {
                id: id(18),
                layers: vec!["F.Cu".into()],
                no_tracks: true,
                no_vias: false,
                outer: vec![
                    [140_000, -40_000],
                    [440_000, -40_000],
                    [440_000, 60_000],
                    [140_000, 60_000],
                ],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
        ];
        if block_short_east {
            rule_areas.push(RuleArea {
                id: id(19),
                layers: vec!["F.Cu".into()],
                no_tracks: true,
                no_vias: false,
                outer: vec![
                    [40_000, -20_000],
                    [60_000, -20_000],
                    [60_000, 20_000],
                    [40_000, 20_000],
                ],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            });
        }
        Input {
            version: 1,
            source_id: "5".repeat(64),
            layer: "F.Cu".into(),
            layers: vec!["F.Cu".into(), "B.Cu".into()],
            bounds: Bounds {
                min: [-1_000_000, -1_000_000],
                max: [1_000_000, 1_000_000],
            },
            rules: Rules {
                width_nm: 20_000,
                clearance_nm: 10_000,
                grid_nm: 100_000,
                edge_clearance_nm: 10_000,
                hole_clearance_nm: 0,
                same_net_hole_clearance_nm: 350_000,
                solder_mask_expansion_nm: 0,
                solder_mask_min_width_nm: 0,
                solder_mask_to_copper_clearance_nm: 0,
            },
            nets: vec![
                Net {
                    id: 0,
                    name: String::new(),
                },
                Net {
                    id: 1,
                    name: "SIG".into(),
                },
            ],
            pads: vec![
                Pad {
                    id: id(1),
                    net: 1,
                    at: [0, 0],
                    layers: vec!["F.Cu".into()],
                    local_clearance_nm: None,
                    shape: Shape::Circle { radius_nm: 10_000 },
                    drill: None,
                    zone_connection: crate::model::PadZoneConnection::Inherited,
                    thermal_gap_nm: None,
                    thermal_spoke_width_nm: None,
                    thermal_spoke_angle_mdeg: None,
                    orientation_mdeg: 0,
                    footprint_ref: None,
                    pad_number: None,
                    fromto_id: None,
                },
                Pad {
                    id: id(2),
                    net: 1,
                    at: [400_000, 100_000],
                    layers: vec!["B.Cu".into()],
                    local_clearance_nm: None,
                    shape: Shape::Circle { radius_nm: 40_000 },
                    drill: None,
                    zone_connection: crate::model::PadZoneConnection::Inherited,
                    thermal_gap_nm: None,
                    thermal_spoke_width_nm: None,
                    thermal_spoke_angle_mdeg: None,
                    orientation_mdeg: 0,
                    footprint_ref: None,
                    pad_number: None,
                    fromto_id: None,
                },
            ],
            tracks: Vec::new(),
            vias: Vec::new(),
            rule_areas,
            max_expansions: 50_000,
            limits: Limits::default(),
            holes: Vec::new(),
            board_outline: None,
            graphics: Vec::new(),
            mask_apertures: Vec::new(),
            board_design_settings: None,
            project_rules: Some(
                serde_json::json!({
                    "meta": {"version": 3},
                    "board": {"design_settings": {"rules": {
                        "min_via_diameter": 0.1,
                        "min_through_hole_diameter": 0.06,
                        "allow_blind_buried_vias": false,
                        "allow_microvias": false
                    }}},
                    "net_settings": {"classes": [{
                        "name": "Default",
                        "track_width": 0.02,
                        "clearance": 0.01,
                        "via_diameter": 0.1,
                        "via_drill": 0.06
                    }]}
                })
                .to_string(),
            ),
            custom_rules: None,
            effective_rules: None,
            zones: Vec::new(),
            components: Vec::new(),
            stackup: Vec::new(),
            routing_options: None,
        }
    };

    // The original 10 µm pad lies wholly inside the only legal 30 µm bore.
    let mut swallowed = make_probe_d(false);
    swallowed.pads[1].shape = Shape::Circle { radius_nm: 10_000 };
    assert_eq!(crate::run(swallowed).status, Status::Unroutable);

    let open_out = crate::run(make_probe_d(false));
    let ctrl_out = crate::run(make_probe_d(true));
    assert_eq!(open_out.status, Status::Complete, "{:?}", open_out.reason);
    assert_eq!(ctrl_out.status, Status::Complete, "{:?}", ctrl_out.reason);
    assert_eq!(open_out.added_vias.len(), 1);
    assert_eq!(open_out.added_vias[0].at, [400_000, 100_000]);
    // Check the search witness before optional corner cleanup. Both inputs
    // must take the three-leg western detour, even with the east exit open.
    let geometry = |tracks: &[Track]| {
        let mut links = tracks
            .iter()
            .map(|t| {
                assert_eq!(t.net, 1);
                assert_eq!(t.layer, "F.Cu");
                assert_eq!(t.width_nm, 20_000);
                (t.start, t.end)
            })
            .collect::<Vec<_>>();
        links.sort_unstable();
        links
    };
    let west = [-100_000, 0];
    let bend = [-100_000, 100_000];
    let site = [400_000, 100_000];
    for blocked in [false, true] {
        let mut engine = crate::Engine::new(make_probe_d(blocked)).unwrap();
        crate::negotiate::route_all_negotiated(&mut engine, &BTreeSet::new(), None).unwrap();
        let tracks = engine.copper.generated().cloned().collect::<Vec<_>>();
        assert_eq!(tracks.len(), 3);
        assert_eq!(
            geometry(&tracks),
            [(west, bend), (bend, site), ([0, 0], west)]
        );
        assert_eq!(
            engine.copper.generated_vias().cloned().collect::<Vec<_>>(),
            open_out.added_vias
        );
    }

    // The bevel trims the far corner only. The entire approach to the bore
    // stays fixed and every other segment remains west of the east exit.
    let entry = [-60_000, 0];
    let exit = [-100_000, 40_000];
    assert_eq!(
        geometry(&open_out.added_tracks),
        [(exit, bend), (bend, site), (entry, exit), ([0, 0], entry)]
    );
    assert_eq!(open_out.added_vias, ctrl_out.added_vias);
    assert_eq!(open_out.added_tracks, ctrl_out.added_tracks);
}

#[test]
fn moat_detour_0_20_to_20_0_and_scenario_a1_re02() {
    // 1. Reviewer 2 [0,20] -> [20,0] witness (same_net_hole_clearance_nm = 25, Via@[20,0] only):
    let mut witness_in = Input {
        version: 1,
        source_id: "6".repeat(64),
        layer: "F.Cu".into(),
        layers: vec!["F.Cu".into(), "B.Cu".into()],
        bounds: Bounds {
            min: [-100, -100],
            max: [100, 100],
        },
        rules: Rules {
            width_nm: 2,
            clearance_nm: 1,
            grid_nm: 10,
            edge_clearance_nm: 1,
            hole_clearance_nm: 0,
            same_net_hole_clearance_nm: 25,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![
            Net {
                id: 0,
                name: String::new(),
            },
            Net {
                id: 1,
                name: "SIG".into(),
            },
        ],
        pads: vec![
            Pad {
                id: id(1),
                net: 1,
                at: [0, 20],
                layers: vec!["F.Cu".into()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 1 },
                drill: None,
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
                footprint_ref: None,
                pad_number: None,
                fromto_id: None,
            },
            Pad {
                id: id(2),
                net: 1,
                at: [20, 0],
                layers: vec!["B.Cu".into()],
                local_clearance_nm: None,
                shape: Shape::Circle { radius_nm: 1 },
                drill: None,
                zone_connection: crate::model::PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: 0,
                footprint_ref: None,
                pad_number: None,
                fromto_id: None,
            },
        ],
        tracks: Vec::new(),
        vias: Vec::new(),
        rule_areas: vec![
            RuleArea {
                id: id(10),
                layers: vec!["F.Cu".into()],
                no_tracks: true,
                no_vias: false,
                outer: vec![[5, 5], [25, 5], [25, 25], [5, 25]],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
            RuleArea {
                id: id(11),
                layers: vec!["F.Cu".into()],
                no_tracks: false,
                no_vias: true,
                outer: vec![[-100, -100], [15, -100], [15, 100], [-100, 100]],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
            RuleArea {
                id: id(12),
                layers: vec!["F.Cu".into()],
                no_tracks: false,
                no_vias: true,
                outer: vec![[25, -100], [100, -100], [100, 100], [25, 100]],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
            RuleArea {
                id: id(13),
                layers: vec!["F.Cu".into()],
                no_tracks: false,
                no_vias: true,
                outer: vec![[15, -100], [25, -100], [25, -5], [15, -5]],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
            RuleArea {
                id: id(14),
                layers: vec!["F.Cu".into()],
                no_tracks: false,
                no_vias: true,
                outer: vec![[15, 5], [25, 5], [25, 100], [15, 100]],
                holes: Vec::new(),
                name: None,
                extra_polygons: Vec::new(),
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            },
        ],
        max_expansions: 50_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: Some(
            serde_json::json!({
                "meta": {"version": 3},
                "board": {"design_settings": {"rules": {
                    "min_via_diameter": 0.000004,
                    "min_through_hole_diameter": 0.000002,
                    "allow_blind_buried_vias": false,
                    "allow_microvias": false
                }}},
                "net_settings": {"classes": [{
                    "name": "Default",
                    "track_width": 0.000002,
                    "clearance": 0.000001,
                    "via_diameter": 0.000004,
                    "via_drill": 0.000002
                }]}
            })
            .to_string(),
        ),
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    // The only via site drills out the original 2 nm terminal. A 4 nm
    // terminal retains a 1 nm annulus and must take the original detour.
    let assert_drilled_out = |input| {
        let out = crate::run(input);
        assert_eq!(out.status, Status::Unroutable, "{:?}", out.reason);
        assert!(out.added_tracks.is_empty() && out.added_vias.is_empty());
    };
    assert_drilled_out(witness_in.clone());
    witness_in.pads[1].shape = Shape::Circle { radius_nm: 2 };
    let eng_w = Engine::new(witness_in.clone()).unwrap();
    let path_w = join_components(
        &eng_w,
        1,
        &[Copper::Pad(&eng_w.input.pads[0])],
        &[vec![Copper::Pad(&eng_w.input.pads[1])]],
        50_000,
        &mut 0,
    )
    .expect("[0,20]->[20,0] moat-detour witness must find legal detour");
    assert!(path_w
        .edges
        .iter()
        .any(|e| matches!(e, PathEdge::Via(pv) if pv.at == [20, 0])));
    let out_w = crate::run(witness_in);
    assert_eq!(out_w.status, Status::Complete, "{:?}", out_w.reason);

    // 2. Challenger 1 Scenario A1 (open vs blocked Path 1 control):
    let make_a1 = |block_path1: bool| {
        let mut tracks = vec![
            // B.Cu box around [20, 10]
            track(10, 0, [10, 0], [30, 0], 4),
            track(11, 0, [10, 20], [30, 20], 4),
            track(12, 0, [10, 0], [10, 20], 4),
            track(13, 0, [30, 0], [30, 20], 4),
            // F.Cu outer wall & [0,10]..[10,10] blocker
            track(20, 0, [-20, -30], [30, -30], 4),
            track(21, 0, [-20, 20], [30, 20], 4),
            track(22, 0, [-20, -30], [-20, 20], 4),
            track(23, 0, [30, -30], [30, 20], 4),
            track(24, 0, [0, 10], [10, 10], 4),
        ];
        for t in &mut tracks[..4] {
            t.layer = "B.Cu".into();
        }
        if block_path1 {
            tracks.push(track(25, 0, [0, 0], [10, 0], 4));
            tracks.push(track(26, 0, [0, -10], [10, -10], 4));
        }
        Input {
            version: 1,
            source_id: "7".repeat(64),
            layer: "F.Cu".into(),
            layers: vec!["F.Cu".into(), "B.Cu".into()],
            bounds: Bounds {
                min: [-30, -40],
                max: [40, 30],
            },
            rules: Rules {
                width_nm: 2,
                clearance_nm: 1,
                grid_nm: 10,
                edge_clearance_nm: 1,
                hole_clearance_nm: 0,
                same_net_hole_clearance_nm: 20,
                solder_mask_expansion_nm: 0,
                solder_mask_min_width_nm: 0,
                solder_mask_to_copper_clearance_nm: 0,
            },
            nets: vec![
                Net {
                    id: 0,
                    name: String::new(),
                },
                Net {
                    id: 1,
                    name: "SIG".into(),
                },
            ],
            pads: vec![
                Pad {
                    id: id(1),
                    net: 1,
                    at: [-10, 10],
                    layers: vec!["F.Cu".into()],
                    local_clearance_nm: None,
                    shape: Shape::Circle { radius_nm: 1 },
                    drill: None,
                    zone_connection: crate::model::PadZoneConnection::Inherited,
                    thermal_gap_nm: None,
                    thermal_spoke_width_nm: None,
                    thermal_spoke_angle_mdeg: None,
                    orientation_mdeg: 0,
                    footprint_ref: None,
                    pad_number: None,
                    fromto_id: None,
                },
                Pad {
                    id: id(2),
                    net: 1,
                    at: [20, 10],
                    layers: vec!["B.Cu".into()],
                    local_clearance_nm: None,
                    shape: Shape::Circle { radius_nm: 1 },
                    drill: None,
                    zone_connection: crate::model::PadZoneConnection::Inherited,
                    thermal_gap_nm: None,
                    thermal_spoke_width_nm: None,
                    thermal_spoke_angle_mdeg: None,
                    orientation_mdeg: 0,
                    footprint_ref: None,
                    pad_number: None,
                    fromto_id: None,
                },
            ],
            tracks,
            vias: Vec::new(),
            rule_areas: Vec::new(),
            max_expansions: 50_000,
            limits: Limits::default(),
            holes: Vec::new(),
            board_outline: None,
            graphics: Vec::new(),
            mask_apertures: Vec::new(),
            board_design_settings: None,
            project_rules: Some(
                serde_json::json!({
                    "meta": {"version": 3},
                    "board": {"design_settings": {"rules": {
                        "min_via_diameter": 0.000004,
                        "min_through_hole_diameter": 0.000002,
                        "allow_blind_buried_vias": false,
                        "allow_microvias": false
                    }}},
                    "net_settings": {"classes": [{
                        "name": "Default",
                        "track_width": 0.000002,
                        "clearance": 0.000001,
                        "via_diameter": 0.000004,
                        "via_drill": 0.000002
                    }]}
                })
                .to_string(),
            ),
            custom_rules: None,
            effective_rules: None,
            zones: Vec::new(),
            components: Vec::new(),
            stackup: Vec::new(),
            routing_options: None,
        }
    };

    let [a1_open, a1_ctrl] = [false, true].map(|blocked| {
        let mut input = make_a1(blocked);
        assert_drilled_out(input.clone());
        input.pads[1].shape = Shape::Circle { radius_nm: 2 };
        crate::run(input)
    });
    assert_eq!(a1_open.status, Status::Complete, "{:?}", a1_open.reason);
    assert_eq!(a1_ctrl.status, Status::Complete, "{:?}", a1_ctrl.reason);
    assert_eq!(a1_open.added_vias.len(), 1);
    assert_eq!(a1_open.added_vias[0].at, [20, 10]);
    assert_eq!(a1_open.added_tracks, a1_ctrl.added_tracks);
}

#[test]
fn drilled_pad_clearance_depends_on_straight_run_origin() {
    // The source trace launches at x=0 and x=30. Board margins keep both
    // on y=0. The guard blocks arrivals from the drilled pad's other rows.
    fn row_oracle(clearance: i64) -> u64 {
        let legal = |a: i64, b: i64| {
            let (lo, hi) = (a.min(b), a.max(b));
            // The capsule slopes away from the row. Its centerline comes
            // within the 2 nm contact radius at the smaller x coordinate.
            let contact = (lo * 8).pow(2) <= 4 * (60 * 60 + 8 * 8);
            let dx = 60 - 60_i64.clamp(lo, hi);
            contact || dx * dx + 8 * 8 >= (clearance + 2).pow(2)
        };
        let mut queue = VecDeque::from([(0_i64, 0_i64, 0), (30, 30, 0)]);
        let mut seen = BTreeSet::new();
        while let Some((at, origin, steps)) = queue.pop_front() {
            if at == 80 {
                return steps;
            }
            if !seen.insert((at, origin)) {
                continue;
            }
            for end in [at - 10, at + 10] {
                if !(0..=80).contains(&end) {
                    continue;
                }
                let start = if (at - origin).signum() == (end - at).signum() {
                    origin
                } else {
                    at
                };
                if legal(at, end) || legal(start, end) {
                    queue.push_back((end, start, steps + 1));
                }
            }
        }
        panic!("the long launch has a legal straight path");
    }

    for clearance in [0, 14] {
        let expected = row_oracle(clearance);
        assert_eq!(expected, if clearance == 0 { 5 } else { 8 });
        for transpose in [false, true] {
            let xy = |x, y| if transpose { [y, x] } else { [x, y] };
            let mut input: Input = serde_json::from_value(serde_json::json!({
                "version": 1, "source_id": "a".repeat(64), "layer": "F.Cu",
                "bounds": {"min": xy(-2, -2), "max": xy(83, 10)},
                "rules": {"width_nm": 2, "clearance_nm": 1, "edge_clearance_nm": 0,
                          "grid_nm": 10, "same_net_hole_clearance_nm": clearance},
                "nets": [{"id":1, "name":"signal"}, {"id":2, "name":"guard"}],
                "pads":[], "tracks":[], "max_expansions": 1000
            }))
            .unwrap();
            let mut drilled = pad(
                1,
                1,
                xy(60, 8),
                Shape::Capsule {
                    start_nm: xy(0, 0),
                    end_nm: xy(60, 8),
                    width_nm: 4,
                },
            );
            drilled.drill = Some(DrillShape::Circle { diameter_nm: 2 });
            input.pads = vec![
                drilled,
                pad(2, 1, xy(80, 0), Shape::Circle { radius_nm: 1 }),
            ];
            input.tracks = vec![
                track(3, 1, xy(0, 0), xy(30, 0), 2),
                track(4, 2, xy(65, 4), xy(81, 4), 2),
            ];
            let mut engine = Engine::new(input).unwrap();
            // Both eastbound runs reach x=40. Continuing to x=50 requires
            // the pad contact only the run from x=0 has made.
            for origin in [0, 30] {
                assert!(engine
                    .legal_edge_on(1, 0, xy(origin, 0), xy(40, 0))
                    .unwrap());
                assert_eq!(
                    engine
                        .legal_edge_on(1, 0, xy(origin, 0), xy(50, 0))
                        .unwrap(),
                    clearance == 0 || origin == 0
                );
            }
            let path = join_components(
                &engine,
                1,
                &[
                    Copper::Pad(&engine.input.pads[0]),
                    Copper::Track(&engine.copper.input()[0]),
                ],
                &[vec![Copper::Pad(&engine.input.pads[1])]],
                1000,
                &mut 0,
            )
            .unwrap();
            assert_eq!(
                path.steps, expected,
                "clearance={clearance}, transpose={transpose}"
            );
            engine.insert_path(1, path).unwrap();
            assert_eq!(engine.components(1).unwrap().len(), 1);
        }
    }
}

#[test]
fn same_net_hole_clearance_matches_augmented_dijkstra_oracle_re02() {
    use std::cmp::Reverse;
    use std::collections::{BinaryHeap, HashMap};

    let grid_pts: Vec<Point> = (0..4)
        .flat_map(|ix| (0..3).map(move |iy| [ix * 10, iy * 10]))
        .collect();
    let pt_idx = |p: Point| -> usize { grid_pts.iter().position(|&q| q == p).unwrap() };

    // Pads include the 1 nm via bore and its 1 nm annulus, so a grid
    // arrival by either a via or a track satisfies this oracle.
    let mut reachable = 0usize;
    let mut unreachable = 0usize;
    for snh in [10i64, 20] {
        for mask in 0..32u32 {
            let mut input = Input {
                version: 1,
                source_id: "8".repeat(64),
                layer: "F.Cu".into(),
                layers: vec!["F.Cu".into(), "B.Cu".into()],
                bounds: Bounds {
                    min: [-10, -10],
                    max: [40, 30],
                },
                rules: Rules {
                    width_nm: 2,
                    clearance_nm: 1,
                    grid_nm: 10,
                    edge_clearance_nm: 1,
                    hole_clearance_nm: 0,
                    same_net_hole_clearance_nm: snh,
                    solder_mask_expansion_nm: 0,
                    solder_mask_min_width_nm: 0,
                    solder_mask_to_copper_clearance_nm: 0,
                },
                nets: vec![
                    Net {
                        id: 0,
                        name: String::new(),
                    },
                    Net {
                        id: 1,
                        name: "SIG".into(),
                    },
                ],
                pads: vec![
                    Pad {
                        id: id(1),
                        net: 1,
                        at: [0, 10],
                        layers: vec!["F.Cu".into()],
                        local_clearance_nm: None,
                        shape: Shape::Circle { radius_nm: 2 },
                        drill: None,
                        zone_connection: crate::model::PadZoneConnection::Inherited,
                        thermal_gap_nm: None,
                        thermal_spoke_width_nm: None,
                        thermal_spoke_angle_mdeg: None,
                        orientation_mdeg: 0,
                        footprint_ref: None,
                        pad_number: None,
                        fromto_id: None,
                    },
                    Pad {
                        id: id(2),
                        net: 1,
                        at: [30, 10],
                        layers: vec!["B.Cu".into()],
                        local_clearance_nm: None,
                        shape: Shape::Circle { radius_nm: 2 },
                        drill: None,
                        zone_connection: crate::model::PadZoneConnection::Inherited,
                        thermal_gap_nm: None,
                        thermal_spoke_width_nm: None,
                        thermal_spoke_angle_mdeg: None,
                        orientation_mdeg: 0,
                        footprint_ref: None,
                        pad_number: None,
                        fromto_id: None,
                    },
                ],
                tracks: Vec::new(),
                vias: Vec::new(),
                rule_areas: Vec::new(),
                max_expansions: 50_000,
                limits: Limits::default(),
                holes: Vec::new(),
                board_outline: None,
                graphics: Vec::new(),
                mask_apertures: Vec::new(),
                board_design_settings: None,
                project_rules: Some(
                    serde_json::json!({
                        "meta": {"version": 3},
                        "board": {"design_settings": {"rules": {
                            "min_via_diameter": 0.000004,
                            "min_through_hole_diameter": 0.000002,
                            "allow_blind_buried_vias": false,
                            "allow_microvias": false
                        }}},
                        "net_settings": {"classes": [{
                            "name": "Default",
                            "track_width": 0.000002,
                            "clearance": 0.000001,
                            "via_diameter": 0.000004,
                            "via_drill": 0.000002
                        }]}
                    })
                    .to_string(),
                ),
                custom_rules: None,
                effective_rules: None,
                zones: Vec::new(),
                components: Vec::new(),
                stackup: Vec::new(),
                routing_options: None,
            };

            // Obstacles exercising track-before-via, via-before-track, and unreachable worlds.
            if (mask & 1) != 0 {
                input.tracks.push(track(10, 0, [10, 10], [20, 10], 4));
            }
            if (mask & 2) != 0 {
                let mut t = track(11, 0, [10, 10], [20, 10], 4);
                t.layer = "B.Cu".into();
                input.tracks.push(t);
            }
            if (mask & 4) != 0 {
                // Force via away from [0,10] and [10,10] on F.Cu (track-before-via interactions)
                input.rule_areas.push(RuleArea {
                    id: id(12),
                    layers: vec!["F.Cu".into()],
                    no_tracks: false,
                    no_vias: true,
                    outer: vec![[-5, -5], [15, -5], [15, 25], [-5, 25]],
                    holes: Vec::new(),
                    name: None,
                    extra_polygons: Vec::new(),
                    no_pads: false,
                    no_footprints: false,
                    no_zone_fills: false,
                });
            }
            if (mask & 8) != 0 {
                // Block [0,0]->[10,0] on F.Cu or [20,0]->[30,0] on B.Cu
                input.tracks.push(track(13, 0, [10, 0], [10, 5], 4));
            }
            if (mask & 16) != 0 {
                // Force via away from [30,10] (via-before-track interactions on B.Cu)
                input.rule_areas.push(RuleArea {
                    id: id(14),
                    layers: vec!["B.Cu".into()],
                    no_tracks: false,
                    no_vias: true,
                    outer: vec![[25, -5], [35, -5], [35, 25], [25, 25]],
                    holes: Vec::new(),
                    name: None,
                    extra_polygons: Vec::new(),
                    no_pads: false,
                    no_footprints: false,
                    no_zone_fills: false,
                });
            }

            let engine = Engine::new(input.clone()).unwrap();
            let actual = join_components(
                &engine,
                1,
                &[Copper::Pad(&engine.input.pads[0])],
                &[vec![Copper::Pad(&engine.input.pads[1])]],
                50_000,
                &mut 0,
            );

            // Independent augmented small-world Dijkstra oracle for same_net_hole_clearance_nm > 0.
            let via_cost = engine.effective_rules.via_cost.max(1);
            type OracleKey = (Point, usize, Option<(u8, Point)>, u16, Vec<PlacedViaKey>);
            let oracle_cost = {
                let mut dist: HashMap<OracleKey, u64> = HashMap::new();
                let mut pq: BinaryHeap<Reverse<(u64, OracleKey)>> = BinaryHeap::new();
                if engine.legal_edge_on(1, 0, [0, 10], [0, 10]).unwrap() {
                    let k0: OracleKey = ([0, 10], 0, None, 0, Vec::new());
                    dist.insert(k0.clone(), 0);
                    pq.push(Reverse((0, k0)));
                }
                let finalize_run_mask = |l: usize, rs: Point, end: Point, mut bmask: u16| -> u16 {
                    for (idx, &gp) in grid_pts.iter().enumerate() {
                        if (bmask & (1u16 << idx)) != 0 {
                            continue;
                        }
                        let pv = PlacedViaKey {
                            at: gp,
                            start_layer: 0,
                            end_layer: 1,
                            kind: 0,
                        };
                        if !engine
                            .edge_clears_same_net_vias(1, l, rs, end, &[pv])
                            .unwrap()
                        {
                            bmask |= 1u16 << idx;
                        }
                    }
                    bmask
                };
                let mut found = None;
                while let Some(Reverse((g, state))) = pq.pop() {
                    if dist.get(&state).is_some_and(|&d| d < g) {
                        continue;
                    }
                    let (p, l, dir_rs, bmask, vias) = state;
                    if p == [30, 10] && l == 1 {
                        found = Some(g);
                        break;
                    }
                    for (d, delta) in [[10, 0], [0, 10], [-10, 0], [0, -10]].iter().enumerate() {
                        let q = [p[0] + delta[0], p[1] + delta[1]];
                        if !grid_pts.contains(&q) {
                            continue;
                        }
                        let (seg_start, new_bmask) = match dir_rs {
                            Some((prev_d, rs)) if prev_d == d as u8 => (rs, bmask),
                            Some((_, rs)) => (p, finalize_run_mask(l, rs, p, bmask)),
                            None => (p, bmask),
                        };
                        if !(engine.legal_edge_on(1, l, p, q).unwrap()
                            && engine.edge_clears_same_net_vias(1, l, p, q, &vias).unwrap()
                            || (seg_start != p
                                && engine.legal_edge_on(1, l, seg_start, q).unwrap()
                                && engine
                                    .edge_clears_same_net_vias(1, l, seg_start, q, &vias)
                                    .unwrap()))
                        {
                            continue;
                        }
                        let nk: OracleKey =
                            (q, l, Some((d as u8, seg_start)), new_bmask, vias.clone());
                        let ng = g + 1;
                        if dist.get(&nk).is_none_or(|&old| ng < old) {
                            dist.insert(nk.clone(), ng);
                            pq.push(Reverse((ng, nk)));
                        }
                    }
                    let pv = PlacedViaKey {
                        at: p,
                        start_layer: 0,
                        end_layer: 1,
                        kind: 0,
                    };
                    let idx = pt_idx(p);
                    if !vias.contains(&pv)
                        && (bmask & (1u16 << idx)) == 0
                        && dir_rs.is_none_or(|(_, rs)| {
                            engine
                                .edge_clears_same_net_vias(1, l, rs, p, &[pv])
                                .unwrap()
                        })
                        && engine
                            .legal_via(1, p, 0, 1, ViaKind::Through, &vias)
                            .unwrap()
                            .is_some()
                    {
                        let new_bmask = match dir_rs {
                            Some((_, rs)) => finalize_run_mask(l, rs, p, bmask),
                            None => bmask,
                        };
                        let mut nv = vias.clone();
                        nv.push(pv);
                        nv.sort_unstable();
                        let nk: OracleKey = (p, 1 - l, None, new_bmask, nv);
                        let ng = g + via_cost;
                        if dist.get(&nk).is_none_or(|&old| ng < old) {
                            dist.insert(nk.clone(), ng);
                            pq.push(Reverse((ng, nk)));
                        }
                    }
                }
                found
            };

            match (oracle_cost, actual) {
                (Some(c), Ok(path)) => {
                    reachable += 1;
                    assert_eq!(path.steps, c, "snh={snh} mask={mask}");
                    assert!(
                        first_same_net_via_track_conflict(&engine, 1, &path)
                            .unwrap()
                            .is_none(),
                        "production path has via-track conflict for snh={snh} mask={mask}: {:?}",
                        path.edges
                    );
                }
                (None, Err(err)) => {
                    unreachable += 1;
                    assert_eq!(err.status, Status::Unroutable, "snh={snh} mask={mask}");
                }
                (exp, got) => {
                    panic!("oracle mismatch snh={snh} mask={mask}: oracle={exp:?} got={got:?}")
                }
            }
        }
    }
    assert!(reachable > 0 && unreachable > 0);
}

#[test]
fn join_components_moat_crossing_locked_via_start_and_target_symmetry() {
    let run_and_reload = |input: Input| -> crate::model::Output {
        let res = crate::run(input.clone());
        assert_eq!(res.status, Status::Complete, "expected Complete: {res:?}");
        let mut reloaded = input;
        reloaded.tracks.extend(res.added_tracks.iter().cloned());
        reloaded.vias.extend(res.added_vias.iter().cloned());
        let res2 = crate::run(reloaded);
        assert_eq!(res2.status, Status::Complete);
        assert!(res2.added_tracks.is_empty());
        assert!(res2.added_vias.is_empty());
        res
    };

    let base_rules = |snh: i64| Rules {
        width_nm: 2,
        clearance_nm: 1,
        grid_nm: 10,
        edge_clearance_nm: 1,
        hole_clearance_nm: 0,
        same_net_hole_clearance_nm: snh,
        solder_mask_expansion_nm: 0,
        solder_mask_min_width_nm: 0,
        solder_mask_to_copper_clearance_nm: 0,
    };
    let make_via = |n: u64, at: Point, s: &str, e: &str, kind: ViaKind| Via {
        id: id(n),
        net: 1,
        at,
        diameter_nm: 4,
        drill_nm: 2,
        start_layer: s.into(),
        end_layer: e.into(),
        kind,
        locked: true,
    };

    // 1. Challenger 1 Reproduction A: 2L Pad@[0,0] -> locked Through Via@[30,0] with snh=15 and snh=25
    for snh in [15, 25] {
        let mut p = pad(1, 1, [0, 0], Shape::Circle { radius_nm: 2 });
        p.layers = vec!["F.Cu".into()];
        let inp = Input {
            version: INPUT_VERSION,
            source_id: "e".repeat(64),
            layer: "F.Cu".into(),
            layers: vec!["F.Cu".into(), "B.Cu".into()],
            bounds: Bounds {
                min: [-50, -50],
                max: [100, 50],
            },
            rules: base_rules(snh),
            nets: vec![Net {
                id: 1,
                name: "SIG".into(),
            }],
            pads: vec![p],
            tracks: vec![],
            vias: vec![make_via(2, [30, 0], "F.Cu", "B.Cu", ViaKind::Through)],
            rule_areas: vec![],
            max_expansions: 50_000,
            limits: Limits::default(),
            holes: vec![],
            board_outline: None,
            graphics: vec![],
            mask_apertures: vec![],
            board_design_settings: None,
            project_rules: None,
            custom_rules: None,
            effective_rules: None,
            zones: Vec::new(),
            components: Vec::new(),
            stackup: Vec::new(),
            routing_options: None,
        };
        let res = run_and_reload(inp);
        assert_eq!(res.added_tracks.len(), 1);
        assert_eq!(res.added_tracks[0].start, [0, 0]);
        assert_eq!(res.added_tracks[0].end, [28, 0]);
    }

    // 2. Symmetry: locked Through Via@[0,0] -> Pad@[30,0], and locked Through Via@[0,0] -> locked Through Via@[30,0]
    {
        let mut p = pad(2, 1, [30, 0], Shape::Circle { radius_nm: 2 });
        p.layers = vec!["F.Cu".into()];
        let via_to_pad = Input {
            version: INPUT_VERSION,
            source_id: "e".repeat(64),
            layer: "F.Cu".into(),
            layers: vec!["F.Cu".into(), "B.Cu".into()],
            bounds: Bounds {
                min: [-50, -50],
                max: [100, 50],
            },
            rules: base_rules(15),
            nets: vec![Net {
                id: 1,
                name: "SIG".into(),
            }],
            pads: vec![p],
            tracks: vec![],
            vias: vec![make_via(1, [0, 0], "F.Cu", "B.Cu", ViaKind::Through)],
            rule_areas: vec![],
            max_expansions: 50_000,
            limits: Limits::default(),
            holes: vec![],
            board_outline: None,
            graphics: vec![],
            mask_apertures: vec![],
            board_design_settings: None,
            project_rules: None,
            custom_rules: None,
            effective_rules: None,
            zones: Vec::new(),
            components: Vec::new(),
            stackup: Vec::new(),
            routing_options: None,
        };
        let res = run_and_reload(via_to_pad);
        assert_eq!(res.added_tracks.len(), 1);

        let via_to_via = Input {
            version: INPUT_VERSION,
            source_id: "e".repeat(64),
            layer: "F.Cu".into(),
            layers: vec!["F.Cu".into(), "B.Cu".into()],
            bounds: Bounds {
                min: [-50, -50],
                max: [100, 50],
            },
            rules: base_rules(15),
            nets: vec![Net {
                id: 1,
                name: "SIG".into(),
            }],
            pads: vec![],
            tracks: vec![],
            vias: vec![
                make_via(1, [0, 0], "F.Cu", "B.Cu", ViaKind::Through),
                make_via(2, [30, 0], "F.Cu", "B.Cu", ViaKind::Through),
            ],
            rule_areas: vec![],
            max_expansions: 50_000,
            limits: Limits::default(),
            holes: vec![],
            board_outline: None,
            graphics: vec![],
            mask_apertures: vec![],
            board_design_settings: None,
            project_rules: None,
            custom_rules: None,
            effective_rules: None,
            zones: Vec::new(),
            components: Vec::new(),
            stackup: Vec::new(),
            routing_options: None,
        };
        let res2 = run_and_reload(via_to_via);
        assert_eq!(res2.added_tracks.len(), 1);
        assert_eq!(res2.added_tracks[0].start, [0, 0]);
        assert_eq!(res2.added_tracks[0].end, [28, 0]);
    }

    // 3. Challenger 1 Reproduction B (4L Pad/Via -> locked Buried Via In1..In2) + 4L Buried Via start/target symmetry
    let layers_4l = vec![
        "F.Cu".into(),
        "In1.Cu".into(),
        "In2.Cu".into(),
        "B.Cu".into(),
    ];
    let allow_blind_pro = serde_json::json!({
        "meta": {"version": 3},
        "board": {"design_settings": {"rules": {
            "min_track_width": 0.000002,
            "min_clearance": 0.000001,
            "min_via_diameter": 0.000004,
            "min_through_hole_diameter": 0.000002,
            "allow_blind_buried_vias": true,
            "allow_microvias": false
        }}},
        "net_settings": {"classes": [{
            "name": "Default",
            "track_width": 0.000002,
            "clearance": 0.000001,
            "via_diameter": 0.000004,
            "via_drill": 0.000002
        }]}
    })
    .to_string();

    let mut p1 = pad(1, 1, [0, 0], Shape::Circle { radius_nm: 2 });
    p1.layers = vec!["F.Cu".into()];
    let mut p2 = pad(2, 1, [30, 0], Shape::Circle { radius_nm: 2 });
    p2.layers = vec!["B.Cu".into()];
    let mut t_b = track(3, 1, [0, 0], [29, 0], 2);
    t_b.layer = "B.Cu".into();
    let repro_b = Input {
        version: INPUT_VERSION,
        source_id: "e".repeat(64),
        layer: "F.Cu".into(),
        layers: layers_4l.clone(),
        bounds: Bounds {
            min: [-50, -50],
            max: [100, 50],
        },
        rules: base_rules(15),
        nets: vec![Net {
            id: 1,
            name: "SIG".into(),
        }],
        pads: vec![p1, p2],
        tracks: vec![t_b],
        vias: vec![
            make_via(4, [0, 0], "F.Cu", "B.Cu", ViaKind::Through),
            make_via(5, [10, 30], "In1.Cu", "In2.Cu", ViaKind::BlindBuried),
        ],
        rule_areas: vec![],
        max_expansions: 50_000,
        limits: Limits::default(),
        holes: vec![],
        board_outline: None,
        graphics: vec![],
        mask_apertures: vec![],
        board_design_settings: None,
        project_rules: Some(allow_blind_pro.clone()),
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    run_and_reload(repro_b);

    // 4L locked Buried Via (In1..In2) -> locked Buried Via (In1..In2) and -> F.Cu Pad
    let buried_to_buried = Input {
        version: INPUT_VERSION,
        source_id: "e".repeat(64),
        layer: "F.Cu".into(),
        layers: layers_4l.clone(),
        bounds: Bounds {
            min: [-50, -50],
            max: [100, 50],
        },
        rules: base_rules(15),
        nets: vec![Net {
            id: 1,
            name: "SIG".into(),
        }],
        pads: vec![],
        tracks: vec![],
        vias: vec![
            make_via(1, [0, 0], "In1.Cu", "In2.Cu", ViaKind::BlindBuried),
            make_via(2, [30, 0], "In1.Cu", "In2.Cu", ViaKind::BlindBuried),
        ],
        rule_areas: vec![],
        max_expansions: 50_000,
        limits: Limits::default(),
        holes: vec![],
        board_outline: None,
        graphics: vec![],
        mask_apertures: vec![],
        board_design_settings: None,
        project_rules: Some(allow_blind_pro.clone()),
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    run_and_reload(buried_to_buried);

    let mut p_f = pad(2, 1, [30, 0], Shape::Circle { radius_nm: 2 });
    p_f.layers = vec!["F.Cu".into()];
    let buried_to_fcu_pad = Input {
        version: INPUT_VERSION,
        source_id: "e".repeat(64),
        layer: "F.Cu".into(),
        layers: layers_4l,
        bounds: Bounds {
            min: [-50, -50],
            max: [100, 50],
        },
        rules: base_rules(15),
        nets: vec![Net {
            id: 1,
            name: "SIG".into(),
        }],
        pads: vec![p_f],
        tracks: vec![],
        vias: vec![make_via(
            1,
            [0, 0],
            "In1.Cu",
            "In2.Cu",
            ViaKind::BlindBuried,
        )],
        rule_areas: vec![],
        max_expansions: 50_000,
        limits: Limits::default(),
        holes: vec![],
        board_outline: None,
        graphics: vec![],
        mask_apertures: vec![],
        board_design_settings: None,
        project_rules: Some(allow_blind_pro),
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    run_and_reload(buried_to_fcu_pad);
}

#[test]
fn target_escape_reachable_probes_via_when_neighbor_attaches_in_pocket() {
    let mut start_pad = pad(
        1,
        1,
        [5_000_000, 15_000_000],
        Shape::Circle { radius_nm: 300_000 },
    );
    start_pad.layers = vec!["F.Cu".into(), "B.Cu".into()];
    let mut target_pad = pad(
        2,
        1,
        [40_000_000, 15_000_000],
        Shape::Rect {
            half_size_nm: [300_000, 200_000],
        },
    );
    target_pad.layers = vec!["F.Cu".into()];

    let mut pads = vec![start_pad, target_pad];
    // Box q = [39_500_000, 15_000_000] into a <64-cell F.Cu pocket using foreign pads/tracks
    // plus a mid-board F.Cu+B.Cu wall at x = 20_000_000 forcing > 2048 A* expansions.
    let foreign_track = |tid: u64, layer: &str, a: Point, b: Point| Track {
        id: id(tid),
        net: 0,
        layer: layer.into(),
        start: a,
        end: b,
        width_nm: 200_000,
        locked: true,
    };
    let tracks = vec![
        foreign_track(
            10,
            "F.Cu",
            [38_500_000, 13_500_000],
            [41_000_000, 13_500_000],
        ),
        foreign_track(
            11,
            "F.Cu",
            [38_500_000, 16_500_000],
            [41_000_000, 16_500_000],
        ),
        foreign_track(
            12,
            "F.Cu",
            [38_500_000, 13_500_000],
            [38_500_000, 16_500_000],
        ),
        foreign_track(
            13,
            "F.Cu",
            [41_000_000, 13_500_000],
            [41_000_000, 16_500_000],
        ),
        foreign_track(
            14,
            "F.Cu",
            [20_000_000, 2_000_000],
            [20_000_000, 28_000_000],
        ),
        foreign_track(
            15,
            "B.Cu",
            [20_000_000, 2_000_000],
            [20_000_000, 28_000_000],
        ),
    ];
    let mut fp = pad(
        20,
        0,
        [39_000_000, 14_000_000],
        Shape::Circle { radius_nm: 250_000 },
    );
    fp.layers = vec!["F.Cu".into()];
    pads.push(fp);

    let rule_areas = vec![
        RuleArea {
            id: id(100),
            name: None,
            layers: vec!["F.Cu".into()],
            outer: vec![
                [39_850_000, 14_500_000],
                [41_250_000, 14_500_000],
                [41_250_000, 15_500_000],
                [39_850_000, 15_500_000],
            ],
            holes: Vec::new(),
            extra_polygons: Vec::new(),
            no_tracks: true,
            no_vias: false,
            no_pads: false,
            no_footprints: false,
            no_zone_fills: false,
        },
        RuleArea {
            id: id(101),
            name: None,
            layers: vec!["F.Cu".into()],
            outer: vec![
                [38_700_000, 14_500_000],
                [39_700_000, 14_500_000],
                [39_700_000, 15_500_000],
                [38_700_000, 15_500_000],
            ],
            holes: Vec::new(),
            extra_polygons: Vec::new(),
            no_tracks: false,
            no_vias: true,
            no_pads: false,
            no_footprints: false,
            no_zone_fills: false,
        },
    ];

    let inp = Input {
        version: INPUT_VERSION,
        source_id: "f".repeat(64),
        layer: "F.Cu".into(),
        layers: vec!["F.Cu".into(), "B.Cu".into()],
        bounds: Bounds {
            min: [0, 0],
            max: [50_000_000, 30_000_000],
        },
        rules: Rules {
            width_nm: 200_000,
            clearance_nm: 150_000,
            grid_nm: 500_000,
            edge_clearance_nm: 200_000,
            hole_clearance_nm: 150_000,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![
            Net {
                id: 0,
                name: String::new(),
            },
            Net {
                id: 1,
                name: "SIG".into(),
            },
        ],
        pads,
        tracks,
        vias: Vec::new(),
        rule_areas,
        max_expansions: 100_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: None,
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };

    let mut eng = Engine::new(inp.clone()).unwrap();
    assert!(
        eng.route_all().is_ok(),
        "route_all must succeed via target-center via when attached neighbor pocket has no vias"
    );
    let out = crate::run(inp);
    assert_eq!(out.status, Status::Complete);
    assert!(
        out.added_vias
            .iter()
            .any(|v| v.at == [40_000_000, 15_000_000]),
        "expected via at target pad center [40_000_000, 15_000_000], got {:?}",
        out.added_vias
    );
}

fn build_probe1b_4l_blind_buried_input(with_victim: bool) -> Input {
    let sig_net = if with_victim { 2 } else { 1 };
    let mut start_pad = pad(
        1,
        sig_net,
        [5_000_000, 15_000_000],
        Shape::Circle { radius_nm: 300_000 },
    );
    start_pad.layers = vec!["F.Cu".into(), "In2.Cu".into()];
    let mut target_pad = pad(
        2,
        sig_net,
        [40_000_000, 15_000_000],
        Shape::Rect {
            half_size_nm: [300_000, 200_000],
        },
    );
    target_pad.layers = vec!["In1.Cu".into()];

    let mut pads = vec![start_pad, target_pad];
    let mut nets = vec![Net {
        id: 0,
        name: String::new(),
    }];
    if with_victim {
        nets.push(Net {
            id: 1,
            name: "VIC".into(),
        });
        let mut vp1 = pad(
            3,
            1,
            [30_000_000, 15_000_000],
            Shape::Circle { radius_nm: 300_000 },
        );
        vp1.layers = vec!["In2.Cu".into()];
        let mut vp2 = pad(
            4,
            1,
            [45_000_000, 15_000_000],
            Shape::Circle { radius_nm: 300_000 },
        );
        vp2.layers = vec!["In2.Cu".into()];
        pads.push(vp1);
        pads.push(vp2);
    }
    nets.push(Net {
        id: sig_net,
        name: "SIG".into(),
    });

    let wall_track = |tid: u64, layer: &str| Track {
        id: id(tid),
        net: 0,
        layer: layer.into(),
        start: [20_000_000, 2_000_000],
        end: [20_000_000, 28_000_000],
        width_nm: 200_000,
        locked: true,
    };
    let tracks = vec![
        wall_track(10, "F.Cu"),
        wall_track(11, "In1.Cu"),
        wall_track(12, "In2.Cu"),
        wall_track(13, "B.Cu"),
    ];

    let mk_ra =
        |rid: u64, layer: &str, min: Point, max: Point, no_tracks: bool, no_vias: bool| RuleArea {
            id: id(rid),
            name: None,
            layers: vec![layer.into()],
            outer: vec![min, [max[0], min[1]], max, [min[0], max[1]]],
            holes: Vec::new(),
            extra_polygons: Vec::new(),
            no_tracks,
            no_vias,
            no_pads: false,
            no_footprints: false,
            no_zone_fills: false,
        };
    // Box [40M, 15M] into a 1-cell In1.Cu pocket leaving legal_edge_on(sig_net, 1, p, p) == true,
    // while disallowing B.Cu vias at [40M, 15M].
    let rule_areas = vec![
        mk_ra(
            100,
            "In1.Cu",
            [40_350_000, 14_000_000],
            [41_000_000, 16_000_000],
            true,
            true,
        ),
        mk_ra(
            101,
            "In1.Cu",
            [39_000_000, 14_000_000],
            [39_650_000, 16_000_000],
            true,
            true,
        ),
        mk_ra(
            102,
            "In1.Cu",
            [39_000_000, 15_350_000],
            [41_000_000, 16_000_000],
            true,
            true,
        ),
        mk_ra(
            103,
            "In1.Cu",
            [39_000_000, 14_000_000],
            [41_000_000, 14_650_000],
            true,
            true,
        ),
        mk_ra(
            104,
            "B.Cu",
            [39_500_000, 14_500_000],
            [40_500_000, 15_500_000],
            false,
            true,
        ),
    ];

    let allow_blind_pro = serde_json::json!({
        "meta": {"version": 3},
        "board": {"design_settings": {"rules": {
            "min_track_width": 0.2,
            "min_clearance": 0.15,
            "min_via_diameter": 0.4,
            "min_through_hole_diameter": 0.2,
            "allow_blind_buried_vias": true,
            "allow_microvias": false
        }}},
        "net_settings": {"classes": [{
            "name": "Default",
            "track_width": 0.2,
            "clearance": 0.15,
            "via_diameter": 0.6,
            "via_drill": 0.3
        }]}
    })
    .to_string();
    let custom_rules = "\
(version 1)
(rule \"no_0_1\" (condition \"!A.existsOnLayer('In2.Cu')\") (constraint disallow via))
(rule \"no_1_2\" (condition \"!A.existsOnLayer('F.Cu')\") (constraint disallow via))
";

    Input {
        version: INPUT_VERSION,
        source_id: "f".repeat(64),
        layer: "F.Cu".into(),
        layers: vec![
            "F.Cu".into(),
            "In1.Cu".into(),
            "In2.Cu".into(),
            "B.Cu".into(),
        ],
        bounds: Bounds {
            min: [0, 0],
            max: [50_000_000, 30_000_000],
        },
        rules: Rules {
            width_nm: 200_000,
            clearance_nm: 150_000,
            grid_nm: 500_000,
            edge_clearance_nm: 200_000,
            hole_clearance_nm: 150_000,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets,
        pads,
        tracks,
        vias: Vec::new(),
        rule_areas,
        max_expansions: 100_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: Some(allow_blind_pro),
        custom_rules: Some(custom_rules.into()),
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    }
}

#[test]
fn target_escape_reachable_probes_interior_blind_buried_via_when_legal_edge_on_in_pocket() {
    let inp = build_probe1b_4l_blind_buried_input(false);
    let mut eng = Engine::new(inp.clone()).unwrap();
    assert!(
        eng.legal_edge_on(1, 1, [40_000_000, 15_000_000], [40_000_000, 15_000_000])
            .unwrap(),
        "precondition: [40M, 15M] itself must have legal_edge_on == true inside 1-cell pocket"
    );
    assert!(
        eng.route_all().is_ok(),
        "route_all must succeed via interior BlindBuried(0..=2) even when legal_edge_on == true"
    );
    let out = crate::run(inp);
    assert_eq!(out.status, Status::Complete);
    assert!(
        out.added_vias.iter().any(|v| {
            v.at == [40_000_000, 15_000_000]
                && v.kind == ViaKind::BlindBuried
                && v.start_layer == "F.Cu"
                && v.end_layer == "In2.Cu"
        }),
        "expected BlindBuried(F.Cu..In2.Cu) via at [40M, 15M], got {:?}",
        out.added_vias
    );
}

#[test]
fn target_escape_reachable_rips_victim_blocking_interior_blind_buried_via_in_pocket() {
    let inp = build_probe1b_4l_blind_buried_input(true);
    let mut eng = Engine::new(inp.clone()).unwrap();
    assert!(
        eng.route_all().is_ok(),
        "route_all must rip In2.Cu victim and complete both nets via BlindBuried(0..=2)"
    );
    assert!(eng.copper().index_consistent());
    let stats = eng
        .last_negotiation_stats()
        .expect("negotiation stats recorded");
    assert!(
        stats.units_ripped >= 1 && stats.rounds_committed >= 1,
        "expected victim rip-up round to commit: {stats:?}"
    );
    let out = crate::run(inp);
    assert_eq!(out.status, Status::Complete);
    assert!(
        out.added_vias.iter().any(|v| {
            v.net == 2
                && v.at == [40_000_000, 15_000_000]
                && v.kind == ViaKind::BlindBuried
                && v.start_layer == "F.Cu"
                && v.end_layer == "In2.Cu"
        }),
        "expected SIG BlindBuried(F.Cu..In2.Cu) via at [40M, 15M], got {:?}",
        out.added_vias
    );
}

#[test]
fn unprotected_smd_via_in_pad_rejected_and_protected_allowed() {
    let make_input = |cap_vias: bool, fill_vias: bool, box_tracks: bool| {
        let mut p1 = pad(
            1,
            1,
            [10_000_000, 10_000_000],
            Shape::Rect {
                half_size_nm: [500_000, 500_000],
            },
        );
        p1.layers = vec!["F.Cu".into()];
        let mut p2 = pad(
            2,
            1,
            [30_000_000, 10_000_000],
            Shape::Rect {
                half_size_nm: [500_000, 500_000],
            },
        );
        p2.layers = vec!["B.Cu".into()];
        let mut rule_areas = Vec::new();
        if box_tracks {
            rule_areas.push(RuleArea {
                id: id(90),
                name: None,
                layers: vec!["F.Cu".into()],
                outer: vec![
                    [8_000_000, 8_000_000],
                    [12_000_000, 8_000_000],
                    [12_000_000, 12_000_000],
                    [8_000_000, 12_000_000],
                ],
                holes: Vec::new(),
                extra_polygons: Vec::new(),
                no_tracks: true,
                no_vias: false,
                no_pads: false,
                no_footprints: false,
                no_zone_fills: false,
            });
        }
        Input {
            version: INPUT_VERSION,
            source_id: "e".repeat(64),
            layer: "F.Cu".into(),
            layers: vec!["F.Cu".into(), "B.Cu".into()],
            bounds: Bounds {
                min: [0, 0],
                max: [40_000_000, 20_000_000],
            },
            rules: Rules {
                width_nm: 200_000,
                clearance_nm: 200_000,
                grid_nm: 1_000_000,
                edge_clearance_nm: 500_000,
                hole_clearance_nm: 200_000,
                same_net_hole_clearance_nm: 0,
                solder_mask_expansion_nm: 0,
                solder_mask_min_width_nm: 0,
                solder_mask_to_copper_clearance_nm: 0,
            },
            nets: vec![
                Net {
                    id: 0,
                    name: String::new(),
                },
                Net {
                    id: 1,
                    name: "SIG".into(),
                },
            ],
            pads: vec![p1, p2],
            tracks: Vec::new(),
            vias: Vec::new(),
            rule_areas,
            max_expansions: 50_000,
            limits: Limits::default(),
            holes: Vec::new(),
            board_outline: None,
            graphics: Vec::new(),
            mask_apertures: Vec::new(),
            board_design_settings: Some(crate::rules::BoardDesignSettings {
                min_track_width_nm: 200_000,
                min_clearance_nm: 200_000,
                min_edge_clearance_nm: 500_000,
                min_via_diameter_nm: 500_000,
                min_via_annular_width_nm: 100_000,
                min_through_hole_diameter_nm: 300_000,
                min_hole_clearance_nm: 200_000,
                min_hole_to_hole_nm: 200_000,
                default_clearance_nm: 200_000,
                default_track_width_nm: 200_000,
                default_via_diameter_nm: 600_000,
                default_via_drill_nm: 300_000,
                cap_vias,
                fill_vias,
                ..Default::default()
            }),
            project_rules: None,
            custom_rules: None,
            effective_rules: None,
            zones: Vec::new(),
            components: Vec::new(),
            stackup: Vec::new(),
            routing_options: None,
        }
    };

    for (cap, fill) in [(false, false), (true, false), (false, true)] {
        let eng = Engine::new(make_input(cap, fill, false)).unwrap();
        assert!(
            eng.legal_via(1, [10_000_000, 10_000_000], 0, 1, ViaKind::Through, &[])
                .unwrap()
                .is_none(),
            "unprotected SMD via-in-pad (cap={cap}, fill={fill}) must be refused"
        );
        let out = crate::run(make_input(cap, fill, false));
        assert_eq!(out.status, Status::Complete);
        assert!(
            out.added_vias
                .iter()
                .all(|v| (v.at[0] - 10_000_000).abs() > 800_000 || (v.at[1] - 10_000_000).abs() > 800_000),
            "routed board without Type VII cap+fill must step off SMD pad before dropping via: {:?}",
            out.added_vias
        );
        let boxed = crate::run(make_input(cap, fill, true));
        assert_eq!(boxed.status, Status::Unroutable);
    }

    let eng_prot = Engine::new(make_input(true, true, true)).unwrap();
    assert!(
        eng_prot
            .legal_via(1, [10_000_000, 10_000_000], 0, 1, ViaKind::Through, &[])
            .unwrap()
            .is_some(),
        "protected SMD via-in-pad (cap=true, fill=true) must be permitted"
    );
    let out_prot = crate::run(make_input(true, true, true));
    assert_eq!(out_prot.status, Status::Complete);
    assert!(
        out_prot
            .added_vias
            .iter()
            .any(|v| v.at == [10_000_000, 10_000_000]),
        "expected Type VII via-in-pad at [10M, 10M], got {:?}",
        out_prot.added_vias
    );
}

#[test]
fn pad_interior_track_attachment_enters_offgrid_smd_pad_when_legal() {
    let mut p1 = pad(
        1,
        1,
        [0, 2_000_000],
        Shape::Rect {
            half_size_nm: [200_000, 200_000],
        },
    );
    p1.layers = vec!["F.Cu".into()];
    let mut p2 = pad(
        2,
        1,
        [10_000_000, 2_000_000],
        Shape::Rect {
            half_size_nm: [200_000, 200_000],
        },
    );
    p2.layers = vec!["F.Cu".into()];
    let inp = Input {
        version: INPUT_VERSION,
        source_id: "f".repeat(64),
        layer: "F.Cu".into(),
        layers: vec!["F.Cu".into()],
        bounds: Bounds {
            min: [-2_000_000, -2_000_000],
            max: [12_000_000, 6_000_000],
        },
        rules: Rules {
            width_nm: 293_000,
            clearance_nm: 200_000,
            grid_nm: 293_000,
            edge_clearance_nm: 200_000,
            hole_clearance_nm: 0,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![
            Net {
                id: 0,
                name: String::new(),
            },
            Net {
                id: 1,
                name: "RF".into(),
            },
        ],
        pads: vec![p1.clone(), p2.clone()],
        tracks: Vec::new(),
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 50_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: None,
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    let out = crate::run(inp);
    assert_eq!(out.status, Status::Complete, "{:?}", out.reason);
    assert_eq!(out.added_tracks.len(), 1);
    let trk = &out.added_tracks[0];
    assert!(
        crate::geometry::point_in_pad(trk.start, &p1),
        "expected track start inside source pad, got {:?}",
        trk.start
    );
    assert!(
        crate::geometry::point_in_pad(trk.end, &p2),
        "expected track endpoint inside target pad, got {:?}",
        trk.end
    );
}

fn surface_pad_wall(left: i64, right: i64) -> Input {
    let mut pads = vec![
        pad(
            1,
            1,
            [left, 10_000_000],
            Shape::Rect {
                half_size_nm: [350_000, 350_000],
            },
        ),
        pad(
            2,
            1,
            [right, 10_000_000],
            Shape::Rect {
                half_size_nm: [350_000, 350_000],
            },
        ),
    ];
    pads[0].layers = vec!["F.Cu".into()];
    pads[1].layers = vec!["F.Cu".into()];
    let mut next_id = 10u64;
    for row in 0..20 {
        let y = 600_000 + row * 990_000;
        let mut obs = pad(
            next_id,
            0,
            [left.midpoint(right), y],
            Shape::Circle { radius_nm: 300_000 },
        );
        obs.layers = vec!["F.Cu".into()];
        pads.push(obs);
        next_id += 1;
    }
    Input {
        version: INPUT_VERSION,
        source_id: "b".repeat(64),
        layer: "F.Cu".into(),
        layers: vec!["F.Cu".into(), "B.Cu".into()],
        bounds: Bounds {
            min: [left - 2_000_000, 0],
            max: [right + 2_000_000, 20_000_000],
        },
        rules: Rules {
            width_nm: 200_000,
            clearance_nm: 200_000,
            grid_nm: 200_000,
            edge_clearance_nm: 500_000,
            hole_clearance_nm: 200_000,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![
            Net {
                id: 0,
                name: String::new(),
            },
            Net {
                id: 1,
                name: "SIG".into(),
            },
        ],
        pads,
        tracks: Vec::new(),
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 100_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: Some(crate::rules::BoardDesignSettings {
            min_track_width_nm: 200_000,
            min_clearance_nm: 200_000,
            min_edge_clearance_nm: 500_000,
            min_via_diameter_nm: 500_000,
            min_via_annular_width_nm: 100_000,
            min_through_hole_diameter_nm: 300_000,
            min_hole_clearance_nm: 200_000,
            min_hole_to_hole_nm: 200_000,
            default_clearance_nm: 200_000,
            default_track_width_nm: 200_000,
            default_via_diameter_nm: 500_000,
            default_via_drill_nm: 300_000,
            cap_vias: false,
            fill_vias: false,
            ..Default::default()
        }),
        project_rules: None,
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    }
}

#[test]
fn bidirectional_search_finds_exact_optimal_cost_with_smd_via_in_pad_disallowed() {
    for (left, right, requires_reverse) in [
        (2_000_000, 42_000_000, false),
        (-60_000_000, 60_000_000, true),
    ] {
        let inp = surface_pad_wall(left, right);
        let out = crate::run(inp.clone());
        assert_eq!(out.status, Status::Complete, "{:?}", out.reason);

        let engine = Engine::new(inp.clone()).unwrap();
        let groups = engine.components(1).unwrap();
        let mut expanded = 0;
        let path = join_components(
            &engine,
            1,
            &groups[0],
            &groups[1..],
            inp.max_expansions,
            &mut expanded,
        )
        .unwrap();
        // The only source seed is the pad center. Its track cap can first
        // touch the opposite land within 0.35 + 0.10 mm of the target
        // center. The row closes F.Cu edge-to-edge, so a through-via to
        // B.Cu and a second one back to F.Cu are unavoidable.
        let separation = right.abs_diff(left);
        let planar = (separation - 450_000).div_ceil(inp.rules.grid_nm as u64);
        assert_eq!(path.steps, planar + 2 * engine.effective_rules.via_cost);

        if requires_reverse {
            // Moving past the wall from either pad takes at least 300 grid
            // moves. The ordinary bidirectional search seeds its reverse
            // frontier at 256, before a same-face landing is possible.
            let wall_x = inp.pads[2].at[0];
            assert!(
                left.abs_diff(wall_x).min(right.abs_diff(wall_x)) >= 300 * inp.rules.grid_nm as u64
            );
            assert!(
                out.expanded_states > 256,
                "reverse search was never reached"
            );
        }
        assert_eq!(out.added_vias.len(), 2);
        let obstacles: Vec<_> = inp.pads[2..].iter().map(Body::pad).collect();
        for via in &out.added_vias {
            assert_eq!(
                (via.kind, via.start_layer.as_str(), via.end_layer.as_str()),
                (ViaKind::Through, "F.Cu", "B.Cu")
            );
            assert_eq!((via.diameter_nm, via.drill_nm), (500_000, 300_000));
            let disk = Body::segment(via.at, via.at, via.diameter_nm);
            assert!(inp.pads[..2].iter().all(|p| !disk.contacts(Body::pad(p))));
            assert!(obstacles
                .iter()
                .all(|p| !disk.violates(*p, inp.rules.clearance_nm)));
            for layer in ["F.Cu", "B.Cu"] {
                assert!(out
                    .added_tracks
                    .iter()
                    .any(|t| t.layer == layer && Body::track(t).contacts(disk)));
            }
        }
        // Publication extends the last grid contact into the target. The
        // finished pad-center to pad-center conductor is straight on both faces.
        let mut length = 0;
        for track in &out.added_tracks {
            assert_eq!((track.start[1], track.end[1]), (10_000_000, 10_000_000));
            assert_eq!(track.width_nm, inp.rules.width_nm);
            if track.layer == "F.Cu" {
                let copper = Body::track(track);
                assert!(obstacles
                    .iter()
                    .all(|p| !copper.violates(*p, inp.rules.clearance_nm)));
            }
            length += track.start[0].abs_diff(track.end[0]);
        }
        assert_eq!(length, separation);
        let out2 = crate::run(inp);
        assert_eq!(out.added_tracks, out2.added_tracks);
        assert_eq!(out.added_vias, out2.added_vias);
        assert_eq!(out.work_used, out2.work_used);
        assert_eq!(out.expanded_states, out2.expanded_states);
    }
}

#[test]
fn bidirectional_first_via_conflict_retries_and_completes_legally() {
    let mut pads = vec![
        pad(
            1,
            1,
            [2_000_000, 10_000_000],
            Shape::Circle { radius_nm: 250_000 },
        ),
        pad(
            2,
            1,
            [42_000_000, 10_000_000],
            Shape::Circle { radius_nm: 250_000 },
        ),
    ];
    pads[0].layers = vec!["F.Cu".into()];
    pads[1].layers = vec!["F.Cu".into()];
    // F.Cu wall at x=22mm forcing >256 expansions (bidirectional A*) and transition to inner layer;
    // In1.Cu wall at x=25mm forcing a second blind/buried via transition, where two blind vias
    // without prior_vias checking trigger `first_via_conflict` -> `ConflictZone` retry.
    let mut tracks = Vec::new();
    let mut next_id = 10u64;
    for row in 0..20 {
        let y = 600_000 + row * 990_000;
        let mut obs = pad(
            next_id,
            0,
            [22_000_000, y],
            Shape::Circle { radius_nm: 300_000 },
        );
        obs.layers = vec!["F.Cu".into()];
        pads.push(obs);
        next_id += 1;
    }
    tracks.push(Track {
        id: id(900),
        net: 0,
        layer: "In1.Cu".into(),
        start: [25_000_000, 1_000_000],
        end: [25_000_000, 19_000_000],
        width_nm: 300_000,
        locked: true,
    });
    let inp = Input {
        version: INPUT_VERSION,
        source_id: "c".repeat(64),
        layer: "F.Cu".into(),
        layers: vec![
            "F.Cu".into(),
            "In1.Cu".into(),
            "In2.Cu".into(),
            "B.Cu".into(),
        ],
        bounds: Bounds {
            min: [0, 0],
            max: [44_000_000, 20_000_000],
        },
        rules: Rules {
            width_nm: 200_000,
            clearance_nm: 200_000,
            grid_nm: 500_000,
            edge_clearance_nm: 500_000,
            hole_clearance_nm: 200_000,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![
            Net {
                id: 0,
                name: String::new(),
            },
            Net {
                id: 1,
                name: "SIG".into(),
            },
        ],
        pads,
        tracks,
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 200_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: Some(crate::rules::BoardDesignSettings {
            min_track_width_nm: 200_000,
            min_clearance_nm: 200_000,
            min_edge_clearance_nm: 500_000,
            min_via_diameter_nm: 500_000,
            min_via_annular_width_nm: 100_000,
            min_through_hole_diameter_nm: 300_000,
            min_hole_clearance_nm: 200_000,
            min_hole_to_hole_nm: 200_000,
            default_clearance_nm: 200_000,
            default_track_width_nm: 200_000,
            default_via_diameter_nm: 500_000,
            default_via_drill_nm: 300_000,
            ..Default::default()
        }),
        project_rules: Some(
            r#"{"meta":{"version":3},"board":{"design_settings":{"rules":{"allow_blind_buried_vias":true}}}}"#
                .into(),
        ),
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    let out = crate::run(inp.clone());
    assert_eq!(out.status, Status::Complete, "{:?}", out.reason);
    assert!(out.expanded_states > 256);
    assert!(out.added_vias.len() >= 2);
    let mut check_inp = inp;
    check_inp.tracks.extend(out.added_tracks);
    check_inp.vias.extend(out.added_vias);
    let eng = Engine::new(check_inp).unwrap();
    assert!(eng.components(1).unwrap().len() <= 1);
}

#[test]
fn bidirectional_starts_over_16_with_via_only_matches_forward_oracle() {
    // 18 F.Cu-only start seeds (via_only transitions on SMD pads when SMD via-in-pad is
    // disallowed or pad is on B.Cu), exercising the `starts > 16` + `via_only` bidirectional path.
    let mut pads = Vec::new();
    let mut tracks = Vec::new();
    for k in 0..18i64 {
        let mut p = pad(
            (k + 1) as u64,
            1,
            [2_000_000, 1_500_000 + k * 900_000],
            Shape::Rect {
                half_size_nm: [250_000, 250_000],
            },
        );
        p.layers = vec!["F.Cu".into()];
        pads.push(p);
        if k > 0 {
            tracks.push(Track {
                id: id(100 + k as u64),
                net: 1,
                layer: "F.Cu".into(),
                start: [2_000_000, 1_500_000 + (k - 1) * 900_000],
                end: [2_000_000, 1_500_000 + k * 900_000],
                width_nm: 200_000,
                locked: true,
            });
        }
    }
    let mut tgt = pad(
        99,
        1,
        [38_000_000, 10_000_000],
        Shape::Rect {
            half_size_nm: [350_000, 350_000],
        },
    );
    tgt.layers = vec!["B.Cu".into()];
    pads.push(tgt);
    // F.Cu vertical wall at x=20mm forcing >256 expansions and via transition
    for row in 0..20 {
        let mut obs = pad(
            200 + row as u64,
            0,
            [20_000_000, 600_000 + row * 990_000],
            Shape::Circle { radius_nm: 300_000 },
        );
        obs.layers = vec!["F.Cu".into()];
        pads.push(obs);
    }
    let inp = Input {
        version: INPUT_VERSION,
        source_id: "d".repeat(64),
        layer: "F.Cu".into(),
        layers: vec!["F.Cu".into(), "B.Cu".into()],
        bounds: Bounds {
            min: [0, 0],
            max: [40_000_000, 20_000_000],
        },
        rules: Rules {
            width_nm: 200_000,
            clearance_nm: 200_000,
            grid_nm: 500_000,
            edge_clearance_nm: 500_000,
            hole_clearance_nm: 200_000,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: vec![
            Net {
                id: 0,
                name: String::new(),
            },
            Net {
                id: 1,
                name: "SIG".into(),
            },
        ],
        pads,
        tracks,
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 100_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: Some(crate::rules::BoardDesignSettings {
            min_track_width_nm: 200_000,
            min_clearance_nm: 200_000,
            min_edge_clearance_nm: 500_000,
            min_via_diameter_nm: 500_000,
            min_via_annular_width_nm: 100_000,
            min_through_hole_diameter_nm: 300_000,
            min_hole_clearance_nm: 200_000,
            min_hole_to_hole_nm: 200_000,
            default_clearance_nm: 200_000,
            default_track_width_nm: 200_000,
            default_via_diameter_nm: 500_000,
            default_via_drill_nm: 300_000,
            cap_vias: false,
            fill_vias: false,
            ..Default::default()
        }),
        project_rules: None,
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    let out = crate::run(inp.clone());
    assert_eq!(out.status, Status::Complete, "{:?}", out.reason);
    assert!(!out.added_vias.is_empty());
    let bi_len: f64 = out
        .added_tracks
        .iter()
        .map(|t| ((t.end[0] - t.start[0]) as f64).hypot((t.end[1] - t.start[1]) as f64))
        .sum();
    // Same problem with same_net_hole_clearance_nm=1 forces forward walk_multilayer oracle
    let mut fwd_inp = inp;
    fwd_inp.rules.same_net_hole_clearance_nm = 1;
    let fwd_out = crate::run(fwd_inp);
    assert_eq!(fwd_out.status, Status::Complete, "{:?}", fwd_out.reason);
    let fwd_len: f64 = fwd_out
        .added_tracks
        .iter()
        .map(|t| ((t.end[0] - t.start[0]) as f64).hypot((t.end[1] - t.start[1]) as f64))
        .sum();
    assert!(
        (bi_len - fwd_len).abs() <= 1_000.0,
        "bidirectional len {bi_len} != forward oracle len {fwd_len}"
    );
}

#[test]
fn refill_landings_resolve_narrow_regions_holes_boundaries_and_budgets() {
    let poly = OutlinePolygon {
        outer: vec![[-6, -4], [8, -4], [8, 4], [-6, 4]],
        holes: vec![vec![[-1, -2], [1, -2], [1, 2], [-1, 2]]],
    };
    let work = WorkBudget::new(Limits::default());
    let mut landings = FillLandings::default();
    // Neither end of the grid step lies on copper. Land inside the first
    // strip traversed, before the hole, in either direction.
    assert_eq!(
        landings
            .on_segment(&poly, [-10, 0], [10, 0], &work)
            .unwrap(),
        Some([-4, 0])
    );
    let first_scan = work.used();
    assert_eq!(
        landings
            .on_segment(&poly, [10, 0], [-10, 0], &work)
            .unwrap(),
        Some([4, 0])
    );
    assert_eq!(work.used(), first_scan);
    assert_eq!(
        landings
            .on_segment(&poly, [0, -10], [0, 10], &work)
            .unwrap(),
        Some([0, -3])
    );
    assert_eq!(
        landings.on_segment(&poly, [0, 0], [0, 0], &work).unwrap(),
        None
    );
    assert_eq!(
        landings.on_segment(&poly, [-1, 2], [1, 2], &work).unwrap(),
        None
    );
    assert_eq!(
        landings.on_segment(&poly, [-6, 4], [8, 4], &work).unwrap(),
        None
    );
    assert_eq!(
        landings
            .on_segment(&poly, [-10, 0], [-3, 0], &work)
            .unwrap(),
        Some([-3, 0])
    );
    let mut limited = FillLandings::default();
    let budget = WorkBudget::new(Limits {
        max_work: 7,
        ..Limits::default()
    });
    assert_eq!(
        limited
            .on_segment(&poly, [0, 0], [0, 0], &budget)
            .unwrap_err()
            .status,
        Status::WorkExhausted
    );
    let budget = WorkBudget::new(Limits {
        max_search_entries: 2,
        ..Limits::default()
    });
    assert_eq!(
        limited
            .on_segment(&poly, [0, 0], [0, 0], &budget)
            .unwrap_err()
            .status,
        Status::AdmissionExceeded
    );
}

#[test]
fn reverse_bound_uses_only_reachable_lattice_phases_and_charges_evaluations() {
    let starts = [
        ([-99, 1], 0, false),
        ([101, 1], 0, false),
        ([0, 0], 1, false),
    ];
    let work = crate::budget::WorkBudget::new(Limits::default());
    let sources = super::ReverseSources::new(&starts, 10, &work, &[]).unwrap();
    assert_eq!(sources.estimate([1, 1], 0, 1, 8, &work).unwrap(), 10);
    assert_eq!(sources.estimate([0, 0], 0, 1, 8, &work).unwrap(), 8);

    // The larger per-layer envelope remains confined to its own lattice.
    let mut many: Vec<_> = (0..24).map(|i| ([100 + i * 10, 0], 1, false)).collect();
    many.push(([1, 1], 0, false));
    let sources = super::ReverseSources::new(&many, 10, &work, &[]).unwrap();
    assert_eq!(sources.estimate([0, 0], 0, 1, 8, &work).unwrap(), 18);
    assert_eq!(sources.estimate([1, 1], 1, 1, 8, &work).unwrap(), 8);
    // Inside the X/Y box of a diagonal branch, the distance to that branch
    // can still be many grid steps. Compare all probes with exact anchors.
    let diagonal: Vec<_> = (0..24).map(|i| ([i * 10, i * 10], 0, false)).collect();
    let hull = super::ReverseSources::new(&diagonal, 10, &work, &[]).unwrap();
    for x in -1..=24 {
        for y in -1..=24 {
            let p = [10 * x, 10 * y];
            let exact = diagonal
                .iter()
                .map(|&(q, _, _)| (q[0].abs_diff(p[0]) + q[1].abs_diff(p[1])) / 10)
                .min()
                .unwrap();
            assert_eq!(hull.estimate(p, 0, 1, 8, &work).unwrap(), exact);
        }
    }
    let limited = crate::budget::WorkBudget::new(Limits {
        max_work: 1,
        ..Limits::default()
    });
    assert_eq!(sources.estimate([1, 1], 0, 1, 8, &limited).unwrap(), 0);
    assert_eq!(
        sources
            .estimate([1, 1], 0, 1, 8, &limited)
            .unwrap_err()
            .status,
        Status::WorkExhausted
    );
}

#[test]
fn staggered_barriers_certify_the_cheaper_path_for_off_grid_pads() {
    let layers = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"];
    let grid = 250_000;
    let point = |x: i64, y: i64| [x * grid, y * grid];
    let wall = |n, x, bottom, top| {
        serde_json::json!({
            "id": id(n), "name": "barrier", "layers": layers,
            "outer": [point(x, bottom), point(x+2, bottom), point(x+2, top), point(x, top)],
            "no_tracks": true, "no_vias": true
        })
    };
    let round_pad = |n, x, y| {
        serde_json::json!({
            "id": id(n), "net": 1, "at": [x, y], "layers": ["F.Cu"],
            "shape": {"kind": "circle", "radius_nm": 100_000}
        })
    };
    let input: Input = serde_json::from_value(serde_json::json!({
        "version": 1, "source_id": "a".repeat(64), "layer": "F.Cu", "layers": layers,
        "bounds": {"min": [0, 0], "max": point(96, 87)},
        "rules": {"width_nm": 100_000, "clearance_nm": 100_000, "grid_nm": grid,
                  "edge_clearance_nm": 100_000},
        "nets": [{"id": 1, "name": "signal"}], "tracks": [],
        "pads": [round_pad(3, 2_032_500, 9_017_500), round_pad(4, 22_092_500, 9_065_000)],
        "rule_areas": [wall(50, 32, 0, 60), wall(51, 64, 27, 87)], "max_expansions": 75_000
    }))
    .unwrap();
    // The old cheaper two-via route penetrated the source and target by
    // only 81.6 and 51.4 µm. These 100 µm radius pads have a fully anchored
    // 150-step planar route through the same staggered barriers.
    let weak = Engine::new(input.clone()).unwrap();
    let planar = join_components(
        &weak,
        1,
        &[Copper::Pad(&weak.input.pads[0])],
        &[vec![Copper::Pad(&weak.input.pads[1])]],
        75_000,
        &mut 0,
    )
    .unwrap();
    assert_eq!(planar.steps, 150);
    assert!(planar
        .edges
        .iter()
        .all(|e| matches!(e, PathEdge::Track { .. })));

    // Both via landings now exceed 100 µm. The cheaper complete path and
    // the earlier planar path must still compete under their original budgets.
    let mut supported = input;
    supported.pads[0].at = [2_047_500, 9_045_000];
    supported.pads[1].at = [22_042_500, 9_040_000];
    let engine = Engine::new(supported).unwrap();
    let mut expanded = 0;
    let path = join_components(
        &engine,
        1,
        &[Copper::Pad(&engine.input.pads[0])],
        &[vec![Copper::Pad(&engine.input.pads[1])]],
        75_000,
        &mut expanded,
    )
    .unwrap();
    // The first legal meeting on these staggered walls costs 150.
    assert_eq!(path.steps, 149);
    assert!(
        engine.work.used() < 1_250_000,
        "work {}",
        engine.work.used()
    );
    // A bounded trial must use its available complete route before requesting
    // a rip-up. A trial before either meeting must report its exhaustion.
    for (cap, feasible, fixed) in [
        (1_000, false, false),
        (5_600, true, false),
        (1_000, false, true),
        (5_600, true, true),
    ] {
        let mut asked_to_rip = false;
        let mut on_cap = |_: &Engine, _: &crate::negotiate::BlockedFrontier| {
            asked_to_rip = true;
            Ok(true)
        };
        let mut trial = if fixed {
            crate::negotiate::TrialBudget::fixed(cap)
        } else {
            crate::negotiate::TrialBudget::with_trial(cap, 75_000, &mut on_cap)
        };
        let mut used = 0;
        let result = join_components_inner(
            &engine,
            1,
            &[Copper::Pad(&engine.input.pads[0])],
            &[vec![Copper::Pad(&engine.input.pads[1])]],
            &mut trial,
            &mut used,
            None,
            None,
            false,
        );
        assert_eq!(used, cap);
        assert_eq!(asked_to_rip, !fixed && !feasible);
        if feasible {
            let path = result.unwrap();
            assert_eq!(path.steps, 149);
            assert!(!path.edges.is_empty());
            for edge in path.edges {
                if let PathEdge::Track { start, end, layer } = edge {
                    assert!(engine
                        .legal_edge_on(1, usize::from(layer), start, end)
                        .unwrap());
                }
            }
        } else {
            assert_eq!(result.unwrap_err().status, Status::BudgetExhausted);
        }
    }
}

#[test]
fn a_wide_rectangle_of_unrelated_pads_does_not_propose_a_via_escape_phase() {
    let mut input: Input = serde_json::from_value(serde_json::json!({
        "version": 1, "source_id": "a".repeat(64), "layer": "F.Cu",
        "layers": ["F.Cu", "B.Cu"],
        "bounds": {"min": [0, 0], "max": [16_000_000, 16_000_000]},
        "rules": {"grid_nm": 250_000, "width_nm": 200_000, "clearance_nm": 200_000,
                  "edge_clearance_nm": 500_000},
        "nets": [{"id": 1, "name": "signal"}, {"id": 2, "name": "shield"}],
        "pads": [], "tracks": [], "max_expansions": 100_000
    }))
    .unwrap();
    let lo = 2_000_000;
    let hi = 9_100_000;
    for (index, (net, at)) in [(1, [lo, lo]), (2, [hi, lo]), (2, [lo, hi]), (1, [hi, hi])]
        .into_iter()
        .enumerate()
    {
        let mut p = pad(
            index as u64 + 1,
            net,
            at,
            Shape::Rect {
                half_size_nm: [275_000; 2],
            },
        );
        p.layers = vec!["F.Cu".into()];
        input.pads.push(p);
    }
    let engine = Engine::new(input).unwrap();
    let _scope = engine.work.scope();
    let pads = &engine.input.pads;
    let starts = pad_field::starts(
        &engine,
        1,
        &[Copper::Pad(&pads[0])],
        &[vec![Copper::Pad(&pads[3])]],
    )
    .unwrap();
    assert!(starts.is_empty());
}

#[test]
fn straight_certificate_uses_the_first_contact_cell_and_checks_the_entire_track() {
    let mut input: Input = serde_json::from_value(serde_json::json!({
        "version": 1, "source_id": "a".repeat(64), "layer": "F.Cu",
        "layers": ["F.Cu","In1.Cu","In2.Cu","B.Cu"],
        "bounds": {"min":[0,0], "max":[40_000_000,12_000_000]},
        "rules": {"grid_nm":500_000, "width_nm":200_000, "clearance_nm":200_000,
                  "edge_clearance_nm":500_000},
        "nets": [{"id":1,"name":"signal"},{"id":2,"name":"shield"}],
        "pads": [], "tracks": [], "max_expansions":100_000
    }))
    .unwrap();
    input.board_design_settings = Some(crate::rules::BoardDesignSettings {
        min_track_width_nm: 200_000,
        default_track_width_nm: 200_000,
        min_edge_clearance_nm: 500_000,
        default_clearance_nm: 200_000,
        min_via_diameter_nm: 500_000,
        default_via_diameter_nm: 600_000,
        min_via_annular_width_nm: 100_000,
        min_through_hole_diameter_nm: 300_000,
        default_via_drill_nm: 300_000,
        ..Default::default()
    });
    for (n, at) in [(1, [2_550_000, 4_585_000]), (2, [27_560_000, 4_615_000])] {
        let mut p = pad(n, 1, at, Shape::Circle { radius_nm: 250_000 });
        p.layers = vec!["F.Cu".into()];
        input.pads.push(p);
    }
    let join = |input: Input, fast, bound| {
        let engine = Engine::new(input).unwrap();
        let mut expanded = 0;
        let path = join_components_inner(
            &engine,
            1,
            &[Copper::Pad(&engine.input.pads[0])],
            &[vec![Copper::Pad(&engine.input.pads[1])]],
            &mut crate::negotiate::TrialBudget::fixed(bound),
            &mut expanded,
            None,
            None,
            fast,
        );
        (path, expanded)
    };
    let (reference, _) = join(input.clone(), false, 100_000);
    let (fast, expanded) = join(input.clone(), true, 8);
    // A whole-ray interior landing is inside cell 51. The ordinary landing
    // and the independent 50-step forward search both finish in cell 50.
    let (reference, fast) = (reference.unwrap(), fast.unwrap());
    assert_eq!((reference.steps, fast.steps), (50, 50));
    assert_eq!(reference.points.last(), fast.points.last());
    assert!(expanded <= 8);

    // The terminal cell remains clear, but the long conductor hits the shield.
    let shield = track(
        3,
        2,
        [8_000_000, 1_000_000],
        [8_000_000, 11_000_000],
        800_000,
    );
    input.tracks.push(shield);
    let (blocked, _) = join(input, true, 8);
    assert_eq!(blocked.unwrap_err().status, Status::BudgetExhausted);
}

#[test]
fn full_grid_terminal_landing_matches_exhaustive_phases_and_incoming_edges() {
    let mut outcomes = [0, 0];
    let grid = 6;
    for face in ["F.Cu", "B.Cu"] {
        let l = usize::from(face == "B.Cu");
        for shape in [
            Shape::Circle { radius_nm: 2 },
            Shape::Rect {
                half_size_nm: [3, 1],
            },
        ] {
            let mut terminal = pad(1, 1, [-1, 2], shape);
            terminal.layers = vec![face.to_string()];
            for mask in 0..16 {
                let walls: Vec<_> = [
                    ([-5, -10], [-5, 12]),
                    ([4, -10], [4, 12]),
                    ([-11, -1], [9, -1]),
                    ([-11, 6], [9, 6]),
                ]
                .into_iter()
                .enumerate()
                .filter_map(|(i, (a, b))| {
                    (mask & (1 << i) != 0).then(|| {
                        let mut t = track(i as u64 + 10, 2, a, b, 2);
                        t.layer = face.into();
                        t
                    })
                })
                .collect();
                let input: Input = serde_json::from_value(serde_json::json!({
                    "version":1,"source_id":"b".repeat(64),"layer":"F.Cu","layers":["F.Cu","B.Cu"],
                    "bounds":{"min":[-14,-14],"max":[14,14]},
                    "rules":{"width_nm":2,"grid_nm":grid,"clearance_nm":1,"edge_clearance_nm":0},
                    "nets":[{"id":1,"name":"data"},{"id":2,"name":"guard"}],"pads":[terminal],
                    "tracks":walls,"max_expansions":100000
                }))
                .unwrap();
                let engine = Engine::new(input).unwrap();
                let target = Copper::Pad(&terminal);
                let stack = engine.all_layers_slice();
                let bound = TargetBounds::new(target, stack, &engine.work).unwrap();
                let foreign: Vec<_> = walls.iter().map(Body::track).collect();
                let body = Body::pad(&terminal);
                // Enumerate the entire board, independently of the target envelope,
                // phase iteration and contact/clearance procedures in the router.
                let mut live = BTreeSet::new();
                for x in -14_i64..=14 {
                    for y in -14_i64..=14 {
                        let end = [x, y];
                        if !body.contacts(Body::segment(end, end, 2)) {
                            continue;
                        }
                        if [[x - grid, y], [x + grid, y], [x, y - grid], [x, y + grid]]
                            .into_iter()
                            .any(|start| legal(&engine.input, &foreign, start, end))
                        {
                            live.insert(end.map(|v| v.rem_euclid(grid)));
                        }
                    }
                }
                let cap_touches = |p: Point, layer: usize, edge: Option<PathEdge>| {
                    assert_eq!(layer, l);
                    assert!(
                        matches!(edge,Some(PathEdge::Track {start,end,..}) if start==p && end==p)
                    );
                    let mut cap = track(100, 1, p, p, 2);
                    cap.layer = face.into();
                    target.touches_route(&cap, stack, &engine.work)
                };
                for x in 0..grid {
                    for y in 0..grid {
                        let phase = [x, y];
                        let sources =
                            ReverseSources::new(&[(phase, 0, false)], grid, &engine.work, &[])
                                .unwrap();
                        let found = has_full_track_landing(
                            &engine,
                            1,
                            &sources,
                            std::slice::from_ref(&bound),
                            &cap_touches,
                        )
                        .unwrap();
                        assert_eq!(
                            found,
                            live.contains(&phase),
                            "{face}, walls={mask}, phase={phase:?}"
                        );
                        outcomes[usize::from(found)] += 1;
                    }
                }
            }
        }
    }
    assert_eq!(outcomes.iter().sum::<usize>(), 2304);
    assert!(outcomes.into_iter().all(|n| n > 0));
}

#[test]
fn octilinear_launch_matches_the_minimum_planar_cost_and_respects_blocked_elbows() {
    let layers = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"];
    let mut input: Input = serde_json::from_value(serde_json::json!({
        "version":1, "source_id":"a".repeat(64), "layer":"F.Cu", "layers":layers,
        "bounds":{"min":[0,0],"max":[18_000_000,15_000_000]},
        "rules":{"width_nm":200_000,"grid_nm":200_000,"clearance_nm":200_000,"edge_clearance_nm":500_000},
        "nets":[{"id":1,"name":"sense"},{"id":2,"name":"other"}],"tracks":[],"pads":[],"max_expansions":100_000
    })).unwrap();
    input.board_design_settings = Some(crate::rules::BoardDesignSettings {
        min_track_width_nm: 200_000,
        default_track_width_nm: 200_000,
        min_edge_clearance_nm: 500_000,
        default_clearance_nm: 200_000,
        min_via_diameter_nm: 500_000,
        default_via_diameter_nm: 600_000,
        min_via_annular_width_nm: 100_000,
        min_through_hole_diameter_nm: 300_000,
        default_via_drill_nm: 300_000,
        ..Default::default()
    });
    let a = [3_000_000, 4_000_000];
    let b = [13_000_000, 10_000_000];
    for (i, p) in [a, b].into_iter().enumerate() {
        let mut land = pad(
            i as u64 + 1,
            1,
            p,
            Shape::Rect {
                half_size_nm: [450_000, 475_000],
            },
        );
        land.layers = vec!["B.Cu".into()];
        input.pads.push(land);
    }
    let join = |board: Input, fast, bound| {
        let engine = Engine::new(board).unwrap();
        let groups = engine.components(1).unwrap();
        let mut expansions = 0;
        let route = join_components_inner(
            &engine,
            1,
            &groups[0],
            &groups[1..],
            &mut crate::negotiate::TrialBudget::fixed(bound),
            &mut expansions,
            None,
            None,
            fast,
        );
        (route, expansions)
    };
    let (normal, _) = join(input.clone(), false, 100_000);
    let (certified, expanded) = join(input.clone(), true, 1);
    let route = certified.unwrap();
    // Nearest Manhattan contact takes ceil(9.45/.2)+ceil(5.425/.2)
    // = 48+28 steps. A diagonal still consumes one step per axis.
    assert_eq!((normal.unwrap().steps, route.steps, expanded), (76, 76, 1));
    assert_eq!(route.edges.len(), 2);
    assert!(route
        .edges
        .iter()
        .all(|e| matches!(e, PathEdge::Track { layer: 3, .. })));
    assert!(route.edges.iter().any(|e| match e {
        PathEdge::Track { start, end, .. } =>
            start[0].abs_diff(end[0]) > 0 && start[0].abs_diff(end[0]) == start[1].abs_diff(end[1]),
        _ => false,
    }));
    assert!(geometry::point_in_pad(
        *route.points.last().unwrap(),
        &input.pads[1]
    ));
    // Moving the same land to the opposite face requires exactly one through-via
    // in addition to the two planar displacements. The full-grid reference uses
    // the same cost even though it visits each intermediate point.
    let mut across = input.clone();
    across.pads[1].layers = vec!["F.Cu".into()];
    let reference = join(across.clone(), false, 100_000).0.unwrap();
    let via_cost = Engine::new(across.clone())
        .unwrap()
        .effective_rules
        .via_cost;
    let (option, expanded) = join(across, true, 1);
    let route = option.unwrap();
    assert_eq!(
        (route.steps, reference.steps, expanded),
        (76 + via_cost, 76 + via_cost, 1)
    );
    assert!(matches!(route.edges.as_slice(),
        [PathEdge::Track { layer: 3, end, .. }, PathEdge::Via(via),
         PathEdge::Track { layer: 0, start, .. }] if end == start && *end == via.at
         && via.start_layer == 0 && via.end_layer == 3 && via.kind == 0));
    // The two counter-facing track ends leave a legal trunk well to the
    // left of the terminal midpoint. Check the transposed board as well.
    for transpose in [false, true] {
        let mut staggered = input.clone();
        for (id, x, lo, hi) in [
            (700, 7_000_000, 500_000, 8_900_000),
            (701, 5_200_000, 5_300_000, 14_000_000),
        ] {
            let mut trace = track(id, 2, [x, lo], [x, hi], 300_000);
            trace.layer = "B.Cu".into();
            staggered.tracks.push(trace);
        }
        if transpose {
            for pad in &mut staggered.pads {
                pad.at.swap(0, 1);
                if let Shape::Rect { half_size_nm } = &mut pad.shape {
                    half_size_nm.swap(0, 1);
                }
            }
            for track in &mut staggered.tracks {
                track.start.swap(0, 1);
                track.end.swap(0, 1);
            }
        }
        let reference = join(staggered.clone(), false, 100_000).0.unwrap();
        let (fast, expansions) = join(staggered.clone(), true, 1);
        let path = fast.unwrap();
        assert_eq!((path.steps, reference.steps, expansions), (76, 76, 1));
        let engine = Engine::new(staggered).unwrap();
        let mut diagonal = false;
        let mut spans = 0;
        for edge in &path.edges {
            let PathEdge::Track {
                start,
                end,
                layer: 3,
            } = edge
            else {
                panic!("expected planar route on B.Cu");
            };
            assert!(engine.legal_edge_on(1, 3, *start, *end).unwrap());
            let dx = (end[0] - start[0]).unsigned_abs();
            let dy = (end[1] - start[1]).unsigned_abs();
            assert!(dx == 0 || dy == 0 || dx == dy);
            diagonal |= dx > 0 && dx == dy;
            spans += dx.div_ceil(200_000) + dy.div_ceil(200_000);
        }
        assert_eq!(spans, path.steps);
        assert!(diagonal);
    }
    // Both final cells and pads stay clear, while this fixed trace cuts
    // both complete same-layer elbow proposals.
    let mut wall = track(
        19,
        2,
        [8_000_000, 1_000_000],
        [8_000_000, 14_000_000],
        300_000,
    );
    wall.layer = "B.Cu".into();
    input.tracks.push(wall);
    let (blocked, expanded) = join(input, true, 1);
    assert_eq!(blocked.unwrap_err().status, Status::BudgetExhausted);
    assert_eq!(expanded, 1);
}

#[test]
fn reverse_seeds_include_clipped_landings_and_in_place_layer_changes_on_the_last_step() {
    let start = [15, 21];
    let grid: i64 = 10;
    for dx in -12i64..=12 {
        for dy in -12i64..=12 {
            let point = [start[0] + dx, start[1] + dy];
            let planar = [[grid, 0], [-grid, 0], [0, grid], [0, -grid]]
                .iter()
                .any(|[x, y]| {
                    (0..=grid).any(|step| [dx, dy] == [x.signum() * step, y.signum() * step])
                });
            for target_layer in 0..4 {
                assert_eq!(
                    super::final_step_can_reach(start, 1, point, target_layer, grid),
                    (target_layer == 1 && planar) || point == start
                );
            }
        }
    }
}

#[test]
fn necessary_vias_considers_every_start_and_every_target_layer() {
    let mut input: Input = serde_json::from_str(include_str!(
        "../tests/fixtures/multiterminal-native-two-nets.json"
    ))
    .unwrap();
    input.layers = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]
        .map(str::to_owned)
        .to_vec();
    input.pads[0].layers = vec!["B.Cu".into()];
    input.pads[1].layers = vec!["In2.Cu".into()];
    input.tracks.clear();
    let engine = Engine::new(input).unwrap();
    let targets: Vec<_> = engine.input.pads[..2]
        .iter()
        .map(|pad| {
            TargetBounds::new(Copper::Pad(pad), engine.all_layers_slice(), &engine.work).unwrap()
        })
        .collect();
    let p = [10_000_000, 10_000_000];
    let first = [(p, 0, false), (p, 2, false)];
    for starts in [first, [first[1], first[0]]] {
        assert_eq!(
            minimum_through_vias(&starts, &targets[..1], None, &engine.work).unwrap(),
            1
        );
        assert_eq!(
            minimum_through_vias(&starts, &targets, None, &engine.work).unwrap(),
            0
        );
    }
    assert_eq!(
        minimum_through_vias(&[(p, 3, true)], &targets, None, &engine.work).unwrap(),
        1
    );
}

#[test]
fn cross_layer_branches_use_only_terminated_tracks_and_exact_intersections() {
    let stack = ["F.Cu".into(), "In1.Cu".into(), "B.Cu".into()];
    let mut target = pad(1, 1, [4_001, 18_000], Shape::Circle { radius_nm: 250 });
    target.layers = vec!["B.Cu".into()];
    let groups = vec![vec![Copper::Pad(&target)]];
    for (end, interior) in [
        ([10_000, 2_000], Some([4_001, 2_000])),
        ([12_001, 5_000], Some([4_001, 3_000])),
        ([10_000, 5_000], None),
    ] {
        let mut trunk = track(3, 1, [1, 2_000], end, 200);
        trunk.layer = "In1.Cu".into();
        let terminal = |id, at| {
            let mut land = pad(id, 1, at, Shape::Circle { radius_nm: 250 });
            land.layers = vec![trunk.layer.clone()];
            land
        };
        let first = terminal(4, trunk.start);
        let second = terminal(5, trunk.end);
        let mut source = vec![Copper::Track(&trunk), Copper::Pad(&first)];
        for joined in [false, true] {
            if joined {
                source.push(Copper::Pad(&second));
            }
            let mut taps = Vec::new();
            let work = WorkBudget::new(Limits::default());
            trace_taps(
                &trunk,
                &mut source_contacts::SourceContacts::new(&source, &stack, &work),
                &groups,
                &stack,
                2,
                &work,
                &mut None,
                &mut taps,
            )
            .unwrap();
            assert_eq!(
                taps,
                interior.filter(|_| joined).into_iter().collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn a_cheaper_complete_repair_restores_its_improvement_window() {
    let mut best = None;
    assert!(!repair_window_elapsed(&mut best, 149, 5_000, 32));
    assert!(!repair_window_elapsed(&mut best, 149, 5_031, 32));
    assert!(!repair_window_elapsed(&mut best, 140, 5_032, 32));
    assert!(!repair_window_elapsed(&mut best, 140, 5_063, 32));
    assert!(repair_window_elapsed(&mut best, 140, 5_064, 32));
    assert!(repair_window_elapsed(&mut None, 140, 5_064, 0));
}

#[test]
fn row_of_fine_pitch_pads_requires_a_full_land_on_the_middle_terminal() {
    // The foreign pads leave room for a 20 nm track and its two clearances.
    // A 26 nm track can only graze the end cap of the middle pad.
    for width in [20, 26] {
        let mut input: Input = serde_json::from_value(serde_json::json!({
            "version": 1, "source_id": "a".repeat(64), "layer": "F.Cu",
            "bounds": {"min": [0, 0], "max": [1200, 600]},
            "rules": {"width_nm": width, "grid_nm": 25, "clearance_nm": 15, "edge_clearance_nm": 0},
            "nets": [{"id": 1, "name": "signal"}, {"id": 2, "name": "above"}, {"id": 3, "name": "below"}],
            "pads": [], "tracks": [], "max_expansions": 20000
        })).unwrap();
        input
            .pads
            .push(pad(1, 1, [200, 300], Shape::Circle { radius_nm: 20 }));
        for (id, net, anchor_y, center_y) in [(2, 2, 275, 265), (3, 1, 300, 300), (4, 3, 325, 335)]
        {
            input.pads.push(pad(
                id,
                net,
                [825, anchor_y],
                Shape::BoxExact {
                    center_2x: [1660, 2 * center_y],
                    half_size_2x: [60, 20],
                    radius_2x: 0,
                },
            ));
        }
        let out = crate::run(input);
        if width == 20 {
            assert_eq!(out.status, Status::Complete, "{:?}", out.reason);
            assert!(out
                .added_tracks
                .iter()
                .flat_map(|t| [t.start, t.end])
                .any(|[x, y]| (800..=860).contains(&x) && (290..=310).contains(&y)));
        } else {
            assert_eq!(out.status, Status::Unroutable, "{:?}", out.reason);
            assert!(out.added_tracks.is_empty() && out.added_vias.is_empty());
        }
    }
}

#[test]
fn routed_surface_contacts_cross_the_real_outline_and_respect_cutouts() {
    let outer = vec![[100, 0], [300, 0], [300, 200], [100, 200]];
    let holes = vec![vec![[150, 50], [250, 50], [250, 150], [150, 150]]];
    let poly = OutlinePolygon {
        outer: outer.clone(),
        holes: holes.clone(),
    };
    let zone: Zone = serde_json::from_value(serde_json::json!({
        "id": id(31), "net": 1, "outer": outer, "layers": ["F.Cu"],
        "filled": true, "refillable": false, "connection": "solid",
        "layer_fills": [{"layer": "F.Cu", "polygons": [poly]}]
    }))
    .unwrap();
    let graphic = CopperGraphic {
        id: id(32),
        net: 1,
        layer: "F.Cu".into(),
        shape: GraphicShape::Polygon {
            outer,
            holes,
            width_nm: 0,
            filled: true,
        },
    };
    let stack = vec!["F.Cu".into(), "B.Cu".into()];
    let work = WorkBudget::new(Limits::default());
    for target in [
        Copper::Graphic(&graphic),
        Copper::ZoneFill {
            layer_idx: 0,
            zone: &zone,
            poly: &poly,
        },
    ] {
        for (a, b, landing) in [
            ([0, 100], [130, 100], [100, 100]),
            ([200, 100], [270, 100], [250, 100]),
        ] {
            let fringe = track(33, 1, a, [landing[0] - 9, 100], 20);
            assert!(target.touches(Copper::Track(&fringe), &stack, |_, _| true));
            assert!(!target.touches(Copper::Track(&fringe), &stack, |_, _| false));
            assert!(!target.touches_route(&fringe, &stack, &work).unwrap());
            assert_eq!(
                target
                    .attachment(a, b, 1, 20, "F.Cu", &stack, &work, PadContact::Landing)
                    .unwrap(),
                Some(landing)
            );
        }
    }
}

#[test]
fn slender_circular_strokes_accept_a_landing_from_either_side() {
    let stack = ["F.Cu".to_owned()];
    let work = WorkBudget::new(Limits::default());
    let graphic = CopperGraphic {
        id: id(35),
        net: 1,
        layer: "F.Cu".into(),
        shape: GraphicShape::Circle {
            center: [200, 200],
            radius_nm: 100,
            width_nm: 10,
            filled: false,
        },
    };
    let ring = Copper::Graphic(&graphic);
    for (start, end, expected) in [
        (0, 86, false),
        (0, 90, true),
        (200, 286, false),
        (200, 290, true),
    ] {
        let approach = track(36, 1, [start, 200], [end, 200], 20);
        assert!(ring.touches(Copper::Track(&approach), &stack, |_, _| true));
        assert_eq!(
            ring.touches_route(&approach, &stack, &work).unwrap(),
            expected
        );
    }
    let empty = CopperGraphic {
        shape: GraphicShape::Circle {
            center: [200, 200],
            radius_nm: 100,
            width_nm: 0,
            filled: false,
        },
        ..graphic
    };
    let crossing = track(37, 1, [0, 200], [400, 200], 20);
    assert!(!Copper::Graphic(&empty)
        .touches_route(&crossing, &stack, &work)
        .unwrap());
}

#[test]
fn a_wide_track_lands_by_the_narrower_pad_feature_radius() {
    // All six pad primitives start at x=100 and are 8 nm wide across y.
    for (index, shape) in [
        Shape::Circle { radius_nm: 4 },
        Shape::Rect {
            half_size_nm: [20, 4],
        },
        Shape::RoundRect {
            half_size_nm: [20, 4],
            radius_nm: 2,
        },
        Shape::BoxExact {
            center_2x: [240, 0],
            half_size_2x: [40, 8],
            radius_2x: 0,
        },
        Shape::Capsule {
            start_nm: [104, 0],
            end_nm: [136, 0],
            width_nm: 8,
        },
        Shape::ConvexPolygon {
            vertices: vec![[100, -4], [140, -4], [140, 4], [100, 4]],
            radius_nm: 0,
        },
    ]
    .into_iter()
    .enumerate()
    {
        let center = if index == 0 { [104, 0] } else { [120, 0] };
        let terminal = pad(70, 1, center, shape);
        for (tip, expected) in [(91, false), (93, false), (94, true)] {
            let approach = track(71, 1, [0, 0], [tip, 0], 20);
            assert!(geometry::track_connects_pad(&approach, &terminal));
            assert_eq!(
                geometry::track_lands_on_pad(&approach, &terminal),
                expected,
                "{terminal:?} x={tip}"
            );
        }
    }
}

#[test]
fn generated_via_needs_a_supported_layer_and_surface_copper_outside_its_bore() {
    let stack = ["F.Cu".into(), "In1.Cu".into(), "B.Cu".into()];
    let work = WorkBudget::new(Limits::default());
    let via = Via {
        id: id(71),
        net: 1,
        at: [0, 0],
        diameter_nm: 40,
        drill_nm: 20,
        start_layer: "F.Cu".into(),
        end_layer: "In1.Cu".into(),
        kind: ViaKind::BlindBuried,
        locked: false,
    };
    for (left, right, layer, native, routed) in [
        (19, 59, "In1.Cu", true, false), // Outer land overlaps by one nanometre.
        (0, 60, "In1.Cu", true, true),
        (-3, 3, "In1.Cu", true, false), // The bore removes the entire small pad.
        (0, 60, "B.Cu", false, false),
    ] {
        let mut terminal = pad(
            72,
            1,
            [0, 0],
            Shape::BoxExact {
                center_2x: [left + right, 0],
                half_size_2x: [right - left, 10],
                radius_2x: 0,
            },
        );
        terminal.layers = vec![layer.into()];
        let target = Copper::Pad(&terminal);
        assert_eq!(
            target.touches(Copper::Via(&via), &stack, |_, _| true),
            native
        );
        assert_eq!(
            target.touches(Copper::Via(&via), &stack, |_, _| false),
            routed
        );
        assert_eq!(target.touches_via(&via, &stack, &work).unwrap(), routed);
        let bounds = TargetBounds::new(target, &stack, &work).unwrap();
        let before = work.used();
        assert_eq!(
            bounds
                .touches_via_span(&via, span_mask(0, 1), &work)
                .unwrap(),
            routed
        );
        assert_eq!(work.used() - before, 1);
    }
    // A small pad can lie wholly within the wall away from its midpoint.
    // Move it into the bore until less than its radius remains on copper.
    for (x, expected) in [(19, true), (12, true), (10, true), (9, false)] {
        let terminal = pad(72, 1, [x, 0], Shape::Circle { radius_nm: 2 });
        assert_eq!(geometry::via_lands_on_pad(&via, &terminal), expected);
    }
    // The circle covers the via center. The offset arm reaches the annulus.
    let compound = pad(
        73,
        1,
        [0, 0],
        Shape::Union {
            shapes: vec![
                Shape::Circle { radius_nm: 8 },
                Shape::Capsule {
                    start_nm: [5, 0],
                    end_nm: [30, 0],
                    width_nm: 4,
                },
            ],
        },
    );
    assert!(Copper::Pad(&compound)
        .touches_via(&via, &stack, &work)
        .unwrap());
    let bounds = TargetBounds::new(Copper::Pad(&compound), &stack, &work).unwrap();
    for d in [39, 40, 41] {
        let mut probe = via.clone();
        probe.diameter_nm = d;
        for x in -50..=90 {
            probe.at = [x, x / 6];
            let expected = Copper::Pad(&compound)
                .touches_via(&probe, &stack, &work)
                .unwrap();
            let before = work.used();
            assert_eq!(
                bounds
                    .touches_via_span(&probe, span_mask(0, 1), &work)
                    .unwrap(),
                expected
            );
            assert_eq!(work.used() - before, 2);
        }
    }
    let bore_stub = track(74, 1, [-2, 0], [2, 0], 4);
    assert!(!Copper::Track(&bore_stub)
        .touches_via(&via, &stack, &work)
        .unwrap());
    assert!(Copper::Track(&bore_stub).touches(Copper::Via(&via), &stack, |_, _| true));
    let small_via = Via {
        id: id(75),
        diameter_nm: 8,
        drill_nm: 4,
        ..via.clone()
    };
    assert!(!Copper::Via(&small_via)
        .touches_via(&via, &stack, &work)
        .unwrap());
    let beside_bore = Via {
        at: [14, 0],
        ..small_via
    };
    assert!(Copper::Via(&beside_bore)
        .touches_via(&via, &stack, &work)
        .unwrap());
}

#[test]
fn a_via_bore_cannot_remove_a_terminal_on_its_layer_span() {
    let mut input: Input = serde_json::from_value(serde_json::json!({
        "version": 1, "source_id": "c".repeat(64), "layer": "F.Cu",
        "layers": ["F.Cu", "B.Cu"],
        "bounds": {"min": [0, 0], "max": [1_600_000, 1_600_000]},
        "rules": {"width_nm": 60_000, "grid_nm": 200_000, "clearance_nm": 30_000, "edge_clearance_nm": 0},
        "nets": [{"id": 1, "name": "signal"}], "pads": [], "tracks": [], "max_expansions": 1000
    }))
    .unwrap();
    let at = [1_000_000, 200_000];
    for (id, pos, layer) in [(1, at, "F.Cu"), (2, [400_000, 1_200_000], "B.Cu")] {
        let mut terminal = pad(id, 1, pos, Shape::Circle { radius_nm: 40_000 });
        terminal.layers.push(layer.into());
        input.pads.push(terminal);
    }
    let mut rules = crate::rules::EffectiveRules::from_uniform_rules(input.rules, &input.nets);
    for net in rules.net_rules.values_mut() {
        net.via_diameter_nm = 300_000;
        net.via_drill_nm = 150_000;
    }
    rules.max_via_diameter_nm = 300_000;
    rules.via_cost = 5;
    input.effective_rules = Some(rules);

    // A centered drill would erase either terminal. Start and finish on a trace.
    let out = crate::run(input.clone());
    assert_eq!(out.status, Status::Complete, "{:?}", out.reason);
    assert_eq!(out.added_vias.len(), 1);
    let via = &out.added_vias[0];
    for terminal in &input.pads {
        assert!(!geometry::drill_removes_pad(via.at, via.drill_nm, terminal));
        assert!(out.added_tracks.iter().any(
            |t| terminal.layers.contains(&t.layer) && geometry::track_lands_on_pad(t, terminal)
        ));
    }

    let mut supported = input.clone();
    for terminal in &mut supported.pads {
        terminal.at = at;
        terminal.shape = Shape::Circle { radius_nm: 125_000 };
    }
    let direct = crate::run(supported.clone());
    assert_eq!(direct.status, Status::Complete, "{:?}", direct.reason);
    assert!(direct.added_tracks.is_empty());
    assert_eq!(direct.added_vias.len(), 1);
    assert_eq!(direct.added_vias[0].at, at);
    for terminal in &supported.pads {
        assert!(geometry::via_lands_on_pad(&direct.added_vias[0], terminal));
    }

    input.layers = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]
        .map(String::from)
        .into();
    let rules = input.effective_rules.as_mut().unwrap();
    rules.allow_blind_buried_vias = true;
    rules.minimums.allow_blind_buried_vias = true;
    let engine = Engine::new(input).unwrap();
    for (a, b, allowed) in [(0, 1, false), (1, 2, true)] {
        assert_eq!(
            engine
                .legal_via(1, at, a, b, ViaKind::BlindBuried, &[])
                .unwrap()
                .is_some(),
            allowed
        );
    }
}

#[test]
fn a_clipped_via_lead_reaches_both_the_annulus_and_the_target_when_clear() {
    let via = PlacedViaKey {
        at: [1_800_000, 1_000_000],
        start_layer: 0,
        end_layer: 1,
        kind: 0,
    };
    let terminal = track(3, 1, [2_000_000, 500_000], [2_000_000, 1_500_000], 200_000);
    let tip = [1_900_000, 1_000_000];
    for (wall_x, priced, expected) in [
        (3_000_000, false, 2_000_000),
        (2_050_000, false, 1_925_000),
        (2_001_000, false, tip[0]),
        (3_000_000, true, 2_000_000),
    ] {
        let input: Input = serde_json::from_value(serde_json::json!({
            "version": 1, "source_id": "a".repeat(64), "layer": "F.Cu", "layers": ["F.Cu", "B.Cu"],
            "bounds": {"min": [0, 0], "max": [4_000_000, 2_000_000]},
            "rules": {"width_nm": 200_000, "grid_nm": 200_000, "clearance_nm": 30_000, "edge_clearance_nm": 0},
            "nets": [{"id": 1, "name": "signal"}], "pads": [], "tracks": [terminal], "max_expansions": 1000,
            "routing_options": {"layer_policy": {"signal_layers": ["F.Cu", "B.Cu"], "layer_costs": [1.5, 1.0]}},
            "rule_areas": [{"id": id(4), "layers": ["F.Cu"], "no_tracks": true, "no_vias": false,
                "outer": [[wall_x, 500_000], [wall_x + 10_000, 500_000], [wall_x + 10_000, 1_500_000], [wall_x, 1_500_000]]}]
        })).unwrap();
        let engine = Engine::new(input).unwrap();
        let mut history = crate::negotiate::CongestionHistory::new();
        if priced {
            history.add_weight((0, 10, 5), 7, &engine).unwrap();
        }
        for first in [false, true] {
            let expected_x = if priced && !first {
                1_925_000
            } else {
                expected
            };
            let (start, end) = if first { (tip, via.at) } else { (via.at, tip) };
            let lead = PathEdge::Track {
                start,
                end,
                layer: 0,
            };
            let (edges, points) = if first {
                (vec![lead, PathEdge::Via(via)], vec![tip, via.at, via.at])
            } else {
                (vec![PathEdge::Via(via), lead], vec![via.at, via.at, tip])
            };
            let mut path = Path {
                edges,
                points,
                steps: 2_500_000,
            };
            extend_clipped_via_lead(
                &engine,
                1,
                &mut path,
                first,
                [Copper::Track(&terminal)].into_iter(),
                Some(&history),
            )
            .unwrap();
            let endpoint = if first {
                path.points.first()
            } else {
                path.points.last()
            };
            assert_eq!(endpoint, Some(&[expected_x, tip[1]]));
            let lead = track(5, 1, via.at, *endpoint.unwrap(), 200_000);
            assert_eq!(
                geometry::via_anchored_on_track(&via.as_via(&engine, 1).unwrap(), &lead),
                expected_x != tip[0]
            );
            assert!(geometry::tracks_land_together(&lead, &terminal));
            let destination = if first { via.at } else { *endpoint.unwrap() };
            let cost = engine
                .layer_policy
                .step(0, history.step_penalty(0, destination, [0, 0], 200_000))
                + engine.layer_policy.via_step(1, 0).unwrap();
            assert_eq!(path.steps, cost);
            assert_eq!(path.steps, 2_500_000);
        }
    }
}

#[test]
fn drill_containment_uses_the_complete_pad_and_half_nanometre_extents() {
    let at = [0, 0];
    let oblong = Shape::Capsule {
        start_nm: [-5, 0],
        end_nm: [5, 0],
        width_nm: 5,
    };
    let compound = Shape::Union {
        shapes: vec![Shape::Circle { radius_nm: 2 }, oblong.clone()],
    };
    // Both the odd-width oblong and the connected compound reach x = ±7.5 nm.
    for shape in [oblong, compound] {
        let terminal = pad(1, 1, at, shape);
        assert!(geometry::drill_removes_pad(at, 15, &terminal));
        assert!(!geometry::drill_removes_pad(at, 14, &terminal));
        assert!(!geometry::drill_removes_pad([1, 0], 15, &terminal));
    }
    let offset = pad(
        2,
        1,
        at,
        Shape::BoxExact {
            center_2x: [1, 0],
            half_size_2x: [5, 5],
            radius_2x: 5,
        },
    );
    assert!(geometry::drill_removes_pad(at, 6, &offset));
    assert!(!geometry::drill_removes_pad(at, 5, &offset));
}

#[test]
fn new_track_lands_on_a_circular_arc_body_or_an_original_endpoint() {
    let arc = CopperGraphic {
        id: id(101),
        net: 1,
        layer: "F.Cu".into(),
        shape: GraphicShape::Arc {
            start: [1000, 0],
            mid: [0, 1000],
            end: [-1000, 0],
            width_nm: 20,
        },
    };
    let target = Copper::Graphic(&arc);
    let work = WorkBudget::new(Limits::default());
    let stack = ["F.Cu".to_owned()];
    for (start, end, expected) in [
        ([620, 900], [600, 850], false), // A cap overlaps the middle of the arc.
        ([620, 900], [600, 800], true),  // Pythagorean interior point on the circle.
        ([1100, 0], [1055, 0], true),    // Arc endpoint in the 60 nm track cap.
    ] {
        let t = track(102, 1, start, end, 120);
        assert!(target.touches(Copper::Track(&t), &stack, |_, _| true));
        assert_eq!(
            target.touches(Copper::Track(&t), &stack, |_, _| false),
            expected
        );
        assert_eq!(target.touches_route(&t, &stack, &work).unwrap(), expected);
    }
    let hit = target
        .attachment(
            [600, 950],
            [600, 750],
            1,
            120,
            "F.Cu",
            &stack,
            &work,
            PadContact::Landing,
        )
        .unwrap()
        .unwrap();
    assert!(hit[1] >= 800 && hit[1] <= 813, "{hit:?}");
    // This 10 nm stroke is narrower than the chord error, but the radii
    // at 45 degrees still certify an interior attachment away from all three inputs.
    let thin = CopperGraphic {
        shape: GraphicShape::Arc {
            start: [10_000_000, 0],
            mid: [0, 10_000_000],
            end: [-10_000_000, 0],
            width_nm: 10,
        },
        ..arc
    };
    let on_arc = track(103, 1, [7_071_068, 7_071_068], [7_071_070, 7_071_068], 120);
    assert!(Copper::Graphic(&thin)
        .touches_route(&on_arc, &stack, &work)
        .unwrap());
}

#[test]
fn track_via_landing_uses_the_copper_body_in_both_directions() {
    let via = Via {
        id: id(100),
        net: 1,
        at: [50, 50],
        diameter_nm: 20,
        drill_nm: 6,
        start_layer: "F.Cu".into(),
        end_layer: "B.Cu".into(),
        kind: ViaKind::Through,
        locked: true,
    };
    let stack = ["F.Cu".into(), "B.Cu".into()];
    let work = WorkBudget::new(Limits::default());
    for (width, endpoint, expected) in [
        (10, [36, 50], false), // One nm of outer-edge contact.
        (10, [40, 50], true),
        (10, [44, 58], true), // 6-8-10 oblique contact.
        (10, [43, 58], false),
        (40, [30, 50], true), // A broad trace can contain a smaller via.
        (40, [25, 50], false),
    ] {
        let t = track(101, 1, [10, endpoint[1]], endpoint, width);
        assert!(geometry::track_connects_via(&t, &via));
        assert_eq!(
            Copper::Via(&via).touches_route(&t, &stack, &work).unwrap(),
            expected
        );
        assert_eq!(
            Copper::Track(&t).touches_via(&via, &stack, &work).unwrap(),
            expected
        );
    }
    let hit = Copper::Via(&via)
        .attachment(
            [10, 58],
            [70, 58],
            1,
            10,
            "F.Cu",
            &stack,
            &work,
            PadContact::Landing,
        )
        .unwrap();
    assert_eq!(hit, Some([44, 58]));
}

#[test]
fn only_an_imported_track_and_via_retain_their_native_fringe_connection() {
    let via = Via {
        id: id(100),
        net: 1,
        at: [25_000_000, 10_000_000],
        diameter_nm: 500_000,
        drill_nm: 300_000,
        start_layer: "F.Cu".into(),
        end_layer: "B.Cu".into(),
        kind: ViaKind::Through,
        locked: true,
    };
    for end_x in [24_712_774, 25_000_000] {
        let t = track(
            101,
            1,
            [7_000_000, 10_200_000],
            [end_x, 10_200_000],
            200_000,
        );
        for (input_track, input_via) in [(true, true), (true, false), (false, true), (false, false)]
        {
            let mut input = surface_pad_wall(7_000_000, 40_000_000);
            input.pads.clear();
            input.tracks = input_track.then(|| t.clone()).into_iter().collect();
            input.vias = input_via.then(|| via.clone()).into_iter().collect();
            let mut engine = Engine::new(input).unwrap();
            engine.copper.begin(&engine.work).unwrap();
            if !input_track {
                engine.copper.insert(t.clone(), &engine.work).unwrap();
            }
            if !input_via {
                engine.copper.insert_via(via.clone(), &engine.work).unwrap();
            }
            engine.copper.commit();
            let joined = engine.components(1).unwrap().len() == 1;
            assert_eq!(joined, (input_via && input_track) || end_x == via.at[0]);
        }
    }
}

#[test]
fn routed_track_contacts_reach_the_trace_body_from_either_side() {
    let stack = vec!["F.Cu".into()];
    let work = WorkBudget::new(Limits::default());
    let original = track(100, 1, [50, 50], [70, 50], 20);
    let stub = Copper::Track(&original);
    // A 6-8-10 triangle places the new endpoint on the other track's 10 nm radius.
    assert_eq!(
        stub.attachment(
            [10, 58],
            [80, 58],
            1,
            20,
            "F.Cu",
            &stack,
            &work,
            PadContact::Landing
        )
        .unwrap(),
        Some([44, 58])
    );
    for (y, new_width, joined) in [
        (60, 20, true),
        (61, 20, false),
        (69, 20, false),
        (61, 32, true),
        (67, 32, false),
    ] {
        let nearby = track(101, 1, [10, y], [60, y], new_width);
        let other = Copper::Track(&nearby);
        assert!(geometry::tracks_connect(&original, &nearby));
        assert_eq!(stub.touches_route(&nearby, &stack, &work).unwrap(), joined);
        assert_eq!(
            other.touches_route(&original, &stack, &work).unwrap(),
            joined
        );
        assert!(stub.touches(other, &stack, |_, _| true));
        assert_eq!(stub.touches(other, &stack, |_, _| false), joined);
    }
}

#[test]
fn a_via_beside_a_passing_trace_needs_a_junction() {
    let stack = vec!["F.Cu".into(), "B.Cu".into()];
    let work = WorkBudget::new(Limits::default());
    let via = Via {
        id: id(100),
        net: 1,
        at: [50, 50],
        diameter_nm: 20,
        drill_nm: 6,
        start_layer: "F.Cu".into(),
        end_layer: "B.Cu".into(),
        kind: ViaKind::Through,
        locked: true,
    };
    let passing = track(101, 1, [10, 58], [90, 58], 10);
    let junction = track(102, 1, [10, 58], [50, 58], 10);
    let on_axis = track(103, 1, [10, 55], [90, 55], 10);
    for (t, anchored) in [(&passing, false), (&junction, true), (&on_axis, true)] {
        assert!(geometry::track_connects_via(t, &via));
        assert!(geometry::track_lands_on_via(t, &via));
        assert_eq!(
            Copper::Track(t).touches_via(&via, &stack, &work).unwrap(),
            anchored
        );
        assert_eq!(
            Copper::Track(t).touches(Copper::Via(&via), &stack, |_, _| false),
            anchored
        );
    }
    assert_eq!(
        Copper::Via(&via)
            .attachment(
                passing.start,
                passing.end,
                1,
                10,
                "F.Cu",
                &stack,
                &work,
                PadContact::Landing
            )
            .unwrap(),
        Some([44, 58])
    );
}

#[test]
fn rotated_surface_land_with_only_diagonal_exits_is_constrained() {
    let mut input: Input = serde_json::from_value(serde_json::json!({
        "version": 1, "source_id": "a".repeat(64), "layer": "F.Cu",
        "layers": ["F.Cu","B.Cu"], "bounds": {"min":[0,0],"max":[4000,4000]},
        "rules": {"grid_nm":100,"width_nm":40,"clearance_nm":20,"edge_clearance_nm":10},
        "nets": [{"id":1,"name":"signal"},{"id":2,"name":"guard"}],
        "rule_areas": [{"id": id(9), "layers":["F.Cu","B.Cu"],
            "outer":[[1500,1500],[2500,1500],[2500,2500],[1500,2500]],
            "no_tracks":false,"no_vias":true}],
        "pads": [], "tracks": [], "max_expansions":1000
    }))
    .unwrap();
    input.pads.push(pad(
        1,
        1,
        [2000, 2000],
        Shape::ConvexPolygon {
            vertices: vec![[1650, 1700], [1700, 1650], [2350, 2300], [2300, 2350]],
            radius_nm: 20,
        },
    ));
    // Two flanking rows leave a 45 degree corridor through the pad.
    input.tracks = vec![
        track(2, 2, [1000, 1300], [2700, 3000], 80),
        track(3, 2, [1300, 1000], [3000, 2700], 80),
    ];
    let engine = Engine::new(input).unwrap();
    let _scope = engine.work.scope();
    assert_eq!(pad_escape_rank(&engine, &engine.input.pads[0]).unwrap(), 2);
}

// Independent per-target, per-layer reference for the prepared and summary bounds.
#[allow(clippy::too_many_arguments)]
fn reference_component_estimate(
    p: Point,
    layer_idx: usize,
    stackup: &[String],
    targets: &[TargetBounds<'_>],
    rules: &EffectiveRules,
    net: u32,
    max_eff_width: i64,
    minimum_step: u64,
    via_cost: u64,
    grid: i64,
    disallow_smd_via_in_pad: bool,
    work: &WorkBudget,
) -> Result<u64, Failure> {
    let l_name = &stackup[layer_idx];
    let track_width = match rules.track_width_for(net, l_name) {
        Ok(w) => Some(w),
        Err(e) if e.status == Status::Unroutable => None,
        Err(e) => return Err(e),
    };
    let eff_width = track_width.map_or(max_eff_width, |w| w.max(max_eff_width));
    let my_bit = 1u32 << layer_idx;
    let mut lower_bound: Option<u64> = None;
    for target in targets {
        work.charge(1)?;
        let t_mask = target.mask;
        let smd_no_via = disallow_smd_via_in_pad
            && net != 0
            && matches!(target.copper, Copper::Pad(pad) if pad.drill.is_none());
        let d_via_bound = if smd_no_via {
            let mut d_pad_track: Option<u64> = None;
            for (t_idx, t_layer) in stackup.iter().enumerate() {
                if (t_mask & (1u32 << t_idx)) == 0 {
                    continue;
                }
                match rules.track_width_for(net, t_layer) {
                    Ok(w_l) => {
                        let d = target.contact_steps(p, w_l, grid);
                        d_pad_track = Some(d_pad_track.map_or(d, |best| best.min(d)));
                    }
                    Err(e) if e.status == Status::Unroutable => {}
                    Err(e) => return Err(e),
                }
            }
            d_pad_track.unwrap_or_else(|| target.contact_steps(p, eff_width, grid))
        } else {
            target.contact_steps(p, eff_width, grid)
        };
        let d_via_bound = d_via_bound.saturating_mul(minimum_step);
        let steps = if let Some(width) = track_width {
            if (t_mask & my_bit) != 0 {
                let d_track = target
                    .contact_steps(p, width, grid)
                    .saturating_mul(minimum_step);
                d_track.min(d_via_bound.saturating_add(via_cost))
            } else {
                d_via_bound.saturating_add(via_cost)
            }
        } else {
            d_via_bound.saturating_add(via_cost)
        };
        lower_bound = Some(lower_bound.map_or(steps, |best| best.min(steps)));
    }
    lower_bound.ok_or_else(|| {
        Failure::new(
            Status::Unroutable,
            "component join requires at least one target item",
        )
    })
}

#[test]
fn prepared_component_estimate_preserves_widths_and_work_at_the_limit() {
    use crate::rules::{DruConstraint, DruRule, DruSeverity};
    let stack = ["F.Cu".to_string(), "In1.Cu".into(), "B.Cu".into()];
    let base: Rules = serde_json::from_value(serde_json::json!({
        "width_nm": 40, "grid_nm": 10, "clearance_nm": 2, "edge_clearance_nm": 1
    }))
    .unwrap();
    let mut rules = EffectiveRules::from_uniform_rules(
        base,
        &[Net {
            id: 1,
            name: "tree".into(),
        }],
    );
    for (layer, min_nm, max_nm) in [("In1.Cu", 2, Some(30)), ("B.Cu", 81, None)] {
        rules.dru_rules.push(DruRule {
            name: layer.into(),
            layer: Some(layer.into()),
            condition: None,
            constraint: DruConstraint::TrackWidth { min_nm, max_nm },
            severity: DruSeverity::Error,
        });
    }
    let mut widths = [None; 32];
    for (i, layer) in stack.iter().enumerate() {
        widths[i] = rules.track_width_for(1, layer).ok();
    }
    assert_eq!(&widths[..3], &[Some(40), None, Some(81)]);
    let mut a = pad(1, 1, [70, 80], Shape::Circle { radius_nm: 13 });
    a.layers = stack.to_vec();
    let mut b = pad(
        2,
        1,
        [10, 300],
        Shape::Rect {
            half_size_nm: [15, 25],
        },
    );
    b.layers = vec![stack[1].clone()];
    let c = track(3, 1, [175, 250], [400, 17], 19);
    let setup = WorkBudget::new(Limits::default());
    let bounds = [Copper::Pad(&a), Copper::Pad(&b), Copper::Track(&c)]
        .map(|target| TargetBounds::new(target, &stack, &setup).unwrap());
    let more = (-5..=5)
        .map(|i| {
            let mut p = pad(
                (6 + i) as u64,
                1,
                [i * 66, 2 * i * i + 30],
                Shape::Circle {
                    radius_nm: 4 + i * i,
                },
            );
            p.layers = vec![stack[i.unsigned_abs() as usize % 3].clone()];
            p
        })
        .collect::<Vec<_>>();
    let many = more
        .iter()
        .map(Copper::Pad)
        .chain([Copper::Track(&c), Copper::Pad(&a), Copper::Pad(&b)])
        .map(|target| TargetBounds::new(target, &stack, &setup).unwrap())
        .collect::<Vec<_>>();
    for layer in 0..stack.len() {
        for forbid in [false, true] {
            for x in (-100..500).step_by(7) {
                let p = [x, 90 + x / 3];
                for targets in [
                    &many[..],
                    &bounds[..],
                    &bounds[..1],
                    &bounds[1..2],
                    &bounds[2..],
                    &bounds[..0],
                ] {
                    for max_work in 0..=targets.len() as u64 {
                        let budget = || {
                            WorkBudget::new(Limits {
                                max_work,
                                ..Limits::default()
                            })
                        };
                        let reference = budget();
                        let actual = budget();
                        let old = reference_component_estimate(
                            p, layer, &stack, targets, &rules, 1, 137, 3, 7, 10, forbid, &reference,
                        )
                        .map_err(|e| e.status);
                        let new = component_estimate_multilayer(
                            p, layer, &widths, targets, 1, 137, 3, 7, 10, forbid, &actual,
                        )
                        .map_err(|e| e.status);
                        assert_eq!((new, actual.used()), (old, reference.used()));
                    }
                }
            }
        }
    }
}

#[test]
fn target_quadrant_summary_is_admissible_across_grid_and_layers() {
    let mut input: Input = serde_json::from_value(serde_json::json!({
        "version": 1, "source_id": "a".repeat(64), "layer": "F.Cu",
        "layers": ["F.Cu", "In1.Cu", "B.Cu"],
        "bounds": {"min": [0, 0], "max": [2000, 2000]},
        "rules": {"grid_nm": 100, "width_nm": 40, "clearance_nm": 20, "edge_clearance_nm": 10},
        "nets": [{"id": 1, "name": "tree"}],
        "pads": [], "tracks": [], "max_expansions": 1000
    }))
    .unwrap();
    for i in 0..20u64 {
        let x = 200 + ((i * 370) % 1600) as i64;
        let y = 200 + ((i * 530) % 1600) as i64;
        let mut p = pad(i + 1, 1, [x, y], Shape::Circle { radius_nm: 60 });
        p.layers = match i % 3 {
            0 => vec!["F.Cu".into()],
            1 => vec!["B.Cu".into()],
            _ => vec!["F.Cu".into(), "In1.Cu".into(), "B.Cu".into()],
        };
        input.pads.push(p);
    }
    let engine = Engine::new(input).unwrap();
    let _scope = engine.work.scope();
    let stackup = engine.all_layers_slice();
    let goal_bounds: Vec<TargetBounds<'_>> = engine
        .input
        .pads
        .iter()
        .map(|p| TargetBounds::new(Copper::Pad(p), stackup, &engine.work).unwrap())
        .collect();
    let max_eff_width = 120i64;
    let summary = TargetQuadrantSummary::build(
        stackup,
        &goal_bounds,
        &engine.effective_rules,
        1,
        max_eff_width,
        &engine.work,
    )
    .unwrap();
    let grid = engine.input.rules.grid_nm;
    let min_step = engine.layer_policy.minimum_step(1);
    let via_cost = engine.effective_rules.via_cost.max(1);
    for l in 0..3usize {
        for gx in (0..=2000).step_by(200) {
            for gy in (0..=2000).step_by(200) {
                let exact = reference_component_estimate(
                    [gx, gy],
                    l,
                    stackup,
                    &goal_bounds,
                    &engine.effective_rules,
                    1,
                    max_eff_width,
                    min_step,
                    via_cost,
                    grid,
                    false,
                    &engine.work,
                )
                .unwrap();
                let fast = summary
                    .estimate([gx, gy], l, min_step, via_cost, grid, &engine.work)
                    .unwrap();
                assert!(
                    fast <= exact,
                    "quadrant summary overestimated at ([{gx},{gy}], l={l}): fast={fast} > exact={exact}"
                );
            }
        }
    }
}

#[test]
fn position_codes_preserve_every_priority_tie_and_meeting_class() {
    use super::records::Key;
    let mut entries = Vec::new();
    for x in [-MAX_NM, -1, 0, 1, MAX_NM] {
        for y in [-MAX_NM, -1, 0, 1, MAX_NM] {
            for layer in 0..32 {
                for flags in 0..8 {
                    let key = ForwardKey {
                        at: [x, y],
                        layer,
                        arrived_by_via: flags & 4 != 0,
                        is_via_goal: flags & 2 != 0,
                        via_only: flags & 1 != 0,
                    };
                    let meet = BiKey {
                        at: [x, y],
                        layer,
                        arrived_by_via: key.arrived_by_via,
                    };
                    assert_eq!(Position::known(key).forward(), key);
                    assert_eq!(Position::known(meet).backward(), meet);
                    assert_eq!(meet.forward().index(), meet.index());
                    assert_eq!(meet.index() == key.index(), flags & 3 == 0);
                    entries.push((key, key.index().unwrap()));
                }
            }
        }
    }
    assert!(entries
        .windows(2)
        .all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1));
    for x in [i64::MIN, -2 * MAX_NM, 2 * MAX_NM, i64::MAX] {
        // A reverse walker can query a neighbour before testing legality.
        let outside = BiKey {
            at: [x, 0],
            layer: 1,
            arrived_by_via: true,
        };
        assert_eq!(outside.index(), None);
        assert_eq!(outside.forward().index(), None);
        assert_eq!(BackwardRecords::new().extra(&outside, 4, false), Some(3));
    }
}

#[test]
fn component_neighbors_preserve_dfs_order_and_partial_pair_charges() {
    use crate::components::{partition, Copper};
    use std::collections::BTreeMap;
    // Independent walk with individual inspection and primitive charges.
    fn reference(
        items: &[Copper<'_>],
        stack: &[String],
        links: &BTreeMap<String, usize>,
        work: &WorkBudget,
    ) -> Result<Vec<Vec<usize>>, Failure> {
        let jumper = |item| {
            if let Copper::Pad(p) = item {
                links.get(&p.id).copied()
            } else {
                None
            }
        };
        work.charge(items.len() as u64)?;
        if !links.is_empty() {
            work.charge(items.len() as u64)?;
        }
        let mut groups = vec![];
        let mut seen = vec![false; items.len()];
        for root in 0..items.len() {
            work.charge(1)?;
            if seen[root] {
                continue;
            }
            seen[root] = true;
            let mut pending = vec![root];
            let mut group = vec![];
            while let Some(i) = pending.pop() {
                work.charge(1)?;
                group.push(i);
                for (j, &other) in items.iter().enumerate() {
                    work.charge(1)?;
                    if seen[j] {
                        continue;
                    }
                    work.charge(items[i].primitive_count() * other.primitive_count())?;
                    let connected = jumper(items[i]).is_some_and(|k| jumper(other) == Some(k));
                    if connected || items[i].touches(other, stack, |_, _| true) {
                        seen[j] = true;
                        pending.push(j);
                    }
                }
            }
            groups.push(group);
        }
        Ok(groups)
    }

    let layers = vec!["F.Cu".to_owned(), "B.Cu".to_owned()];
    let mut pads = Vec::new();
    let mut tracks = Vec::new();
    for i in 0..67 {
        let at = [(i * 37 % 67) * 20 - 720, 0];
        let mut p = pad(i as u64, 1, at, Shape::Circle { radius_nm: 10 });
        p.layers = vec![layers[(i % 3 == 0) as usize].clone()];
        pads.push(p);
        tracks.push(track(100 + i as u64, 1, at, [at[0] + 21, 0], 3));
    }
    let via = Via {
        id: id(500),
        net: 1,
        at: [-720, 0],
        diameter_nm: 14,
        drill_nm: 4,
        start_layer: layers[0].clone(),
        end_layer: layers[1].clone(),
        kind: ViaKind::Through,
        locked: true,
    };
    for composite in [false, true] {
        if composite {
            pads[0].shape = Shape::Union {
                shapes: vec![
                    Shape::Circle { radius_nm: 10 },
                    Shape::Rect {
                        half_size_nm: [11, 7],
                    },
                ],
            };
        }
        let items: Vec<_> = pads
            .iter()
            .map(Copper::Pad)
            .chain([Copper::Via(&via)])
            .chain(tracks.iter().map(Copper::Track))
            .collect();
        let key = |item: Copper<'_>| match item {
            Copper::Pad(p) => p.id.clone(),
            Copper::Track(t) => t.id.clone(),
            Copper::Via(v) => v.id.clone(),
            _ => unreachable!(),
        };
        let ordinals: BTreeMap<_, _> = items.iter().copied().map(key).zip(0..).collect();
        let ordinal = |item| ordinals[&key(item)];
        for links in [BTreeMap::new(), BTreeMap::from([(id(0), 1), (id(65), 1)])] {
            let full = WorkBudget::new(Limits::default());
            let group = reference(&items, &layers, &links, &full).unwrap();
            assert!(group.iter().any(|g| g.len() > 20));
            for limit in (0..470).chain([
                1048,
                2381,
                8192,
                full.used() - 1,
                full.used(),
                full.used() + 1,
            ]) {
                let limits = Limits {
                    max_work: limit,
                    ..Limits::default()
                };
                let a = WorkBudget::new(limits);
                let b = WorkBudget::new(limits);
                let expected =
                    reference(&items, &layers, &links, &a).map_err(|e| (e.status, e.work_used));
                let actual = partition(items.clone(), &layers, &b, &links, |_, _| true)
                    .map(|gs| {
                        gs.into_iter()
                            .map(|g| g.into_iter().map(ordinal).collect::<Vec<_>>())
                            .collect::<Vec<_>>()
                    })
                    .map_err(|e| (e.status, e.work_used));
                assert_eq!(
                    actual, expected,
                    "limit={limit} compound={composite} links={links:?}"
                );
                assert_eq!(a.used(), b.used());
            }
        }
    }
}

#[test]
fn repeated_zone_contacts_keep_discovery_order_and_charge_boundaries() {
    use crate::components::{partition, Copper};
    let layers = vec!["F.Cu".to_owned()];
    let zone: Zone = serde_json::from_value(serde_json::json!({
        "id": id(1), "net": 1, "layers": layers, "connection": "solid",
        "outer": [[-500,-100],[500,-100],[500,100],[-500,100]]
    }))
    .unwrap();
    let mut outer: Vec<_> = (-48..=48).map(|x| [x * 10, 9 + x % 3]).collect();
    outer.extend([[480, -80], [-480, -80]]);
    let poly = OutlinePolygon {
        outer,
        holes: vec![vec![[-40, -40], [345, -40], [345, 0], [-40, 0]]],
    };
    let pads: Vec<_> = (-45..=45)
        .map(|i| {
            let at = [i * 10, -20];
            let mut p = pad(
                (100 + i) as u64,
                1,
                at,
                Shape::BoxExact {
                    center_2x: [2 * at[0] + 1, -41],
                    half_size_2x: [5, 7],
                    radius_2x: 0,
                },
            );
            if i % 7 == 0 {
                p.zone_connection = PadZoneConnection::None;
            }
            if i % 5 == 0 {
                p.shape = Shape::Union {
                    shapes: vec![p.shape, Shape::Circle { radius_nm: 3 }],
                };
            }
            p
        })
        .collect();
    let tracks: Vec<_> = (-45..=45)
        .map(|i| {
            let y = if i % 2 == 0 { 5 } else { -5 };
            track((300 + i) as u64, 1, [i * 10, y], [i * 10, y + 1], 3)
        })
        .collect();
    let fill = Copper::ZoneFill {
        layer_idx: 0,
        zone: &zone,
        poly: &poly,
    };
    let items: Vec<_> = std::iter::once(fill)
        .chain(pads.iter().map(Copper::Pad))
        .chain(tracks.iter().map(Copper::Track))
        .collect();
    let run = |entries, max_work| {
        let work = WorkBudget::new(Limits {
            max_search_entries: entries,
            max_work,
            ..Default::default()
        });
        let groups = partition(
            items.clone(),
            &layers,
            &work,
            &Default::default(),
            |_, _| true,
        )
        .map(|groups| {
            groups
                .into_iter()
                .map(|group| {
                    group
                        .into_iter()
                        .map(|c| match c {
                            Copper::Pad(p) => p.id.as_str(),
                            Copper::Track(t) => t.id.as_str(),
                            Copper::ZoneFill { zone, .. } => zone.id.as_str(),
                            _ => unreachable!(),
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        })
        .map_err(|e| (e.status, e.work_used));
        (groups, work.used())
    };
    let (groups, units) = run(0, 100_000_000);
    let groups = groups.unwrap();
    assert!(groups[0].len() > 50 && groups.len() > 10);
    for max in [0, 200, 255, 512, 8191, 8192, units - 1, units] {
        assert_eq!(run(0, max), run(100_000, max), "work limit {max}");
    }
}

#[test]
fn single_layer_pad_contact_matches_stackup_masks() {
    let layers = ["F.Cu".to_owned(), "In1.Cu".to_owned(), "B.Cu".to_owned()];
    let mut p = pad(1, 1, [8, 8], Shape::Circle { radius_nm: 7 });
    let mut t = track(2, 1, p.at, p.at, 5);
    let work = WorkBudget::new(Limits::default());
    for mask in 0..8 {
        p.layers = (0..3)
            .rev()
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| layers[i].clone())
            .collect();
        let c = Copper::Pad(&p);
        for layer in ["F.Cu", "In1.Cu", "B.Cu", "absent"] {
            t.layer = layer.into();
            let want = c.layer_mask(&layers) & crate::components::layer_bit(&layers, layer) != 0;
            let start = work.used();
            assert_eq!(c.touches_route(&t, &layers, &work).unwrap(), want);
            assert_eq!(work.used(), start + 1);
        }
    }
    p.layers = vec![t.layer.clone()];
    assert!(!Copper::Pad(&p).touches_route(&t, &layers, &work).unwrap());
}

#[test]
fn cached_origin_probes_match_full_copper_scans_at_every_work_boundary() {
    use source_contacts::SourceContacts;
    let layers = ["F.Cu".to_owned(), "In1.Cu".to_owned(), "B.Cu".to_owned()];
    let mut plated = pad(1, 1, [10, 11], Shape::Circle { radius_nm: 7 });
    plated.layers = vec![layers[0].clone(), layers[2].clone(), layers[1].clone()];
    let mut compound = pad(
        2,
        1,
        [67, 9],
        Shape::Union {
            shapes: vec![
                Shape::Circle { radius_nm: 6 },
                Shape::Rect {
                    half_size_nm: [8, 3],
                },
            ],
        },
    );
    compound.layers = vec![layers[2].clone()];
    let oval = pad(
        3,
        1,
        [32, 9],
        Shape::Capsule {
            start_nm: [28, 6],
            end_nm: [36, 12],
            width_nm: 5,
        },
    );
    let offset = pad(
        4,
        1,
        [45, 9],
        Shape::BoxExact {
            center_2x: [97, 19],
            half_size_2x: [5, 11],
            radius_2x: 3,
        },
    );
    let via = Via {
        id: id(5),
        net: 1,
        at: [-3, 9],
        diameter_nm: 7,
        drill_nm: 3,
        start_layer: layers[1].clone(),
        end_layer: layers[2].clone(),
        kind: ViaKind::BlindBuried,
        locked: true,
    };
    let slant = track(6, 1, [78, 2], [85, 17], 7);
    let wire = track(7, 1, [34, 26], [60, 26], 11);
    let narrow = pad(
        8,
        1,
        [-14, 11],
        Shape::Rect {
            half_size_nm: [3, 4],
        },
    );
    let source = [
        Copper::Pad(&plated),
        Copper::Pad(&compound),
        Copper::Pad(&oval),
        Copper::Via(&via),
        Copper::Pad(&offset),
        Copper::Track(&slant),
        Copper::Track(&wire),
        Copper::Pad(&narrow),
    ];
    let mut t = track(9, 1, [0, 0], [0, 0], 9);
    let mut v = via.clone();
    for max_search_entries in [0, source.len()] {
        for layer in 0..layers.len() {
            t.layer = layers[layer].clone();
            for mode in [PadContact::ClippedApproach, PadContact::Landing] {
                for max_work in (0..=20).chain([30, 1000]) {
                    let limits = Limits {
                        max_work,
                        max_search_entries,
                        ..Limits::default()
                    };
                    let work = WorkBudget::new(limits);
                    let reference = WorkBudget::new(limits);
                    let mut contacts = SourceContacts::new(&source, &layers, &work);
                    for x in (-21..=95).rev() {
                        t.start = [x, 10];
                        t.end = t.start;
                        v.at = t.start;
                        let want = (|| {
                            for c in source {
                                if c.route_contact(&t, &layers, &reference, mode)? {
                                    return Ok(true);
                                }
                            }
                            Ok(false)
                        })()
                        .map_err(|e: Failure| e.status);
                        let got = contacts.track(&t, layer, mode).map_err(|e| e.status);
                        assert_eq!((got, work.used()), (want, reference.used()));
                        let want = (|| {
                            for c in source {
                                if c.layer_mask(&layers) & (1 << layer) != 0
                                    && c.touches_via(&v, &layers, &reference)?
                                {
                                    return Ok(true);
                                }
                            }
                            Ok(false)
                        })()
                        .map_err(|e: Failure| e.status);
                        let got = contacts.via(&v, layer).map_err(|e| e.status);
                        assert_eq!((got, work.used()), (want, reference.used()));
                    }
                }
            }
        }
    }
}

#[test]
fn indexed_endpoints_preserve_identity_and_partial_work_across_probes() {
    use source_contacts::SourceContacts;
    const TILE: i64 = 1 << 22;
    let layers = ["F.Cu".to_owned(), "B.Cu".to_owned()];
    let mut pads: Vec<_> = (0..65)
        .map(|i| {
            pad(
                i,
                1,
                [i as i64 * TILE, 3 * TILE],
                Shape::Circle { radius_nm: 200_000 },
            )
        })
        .collect();
    let start = [-TILE, 0];
    let end = [TILE * 9, 0];
    pads[2].at = end;
    pads[2].layers = vec![layers[1].clone()];
    pads[52].at = start;
    pads[60].at = end;
    pads[60].shape = Shape::Union {
        shapes: vec![
            Shape::Circle { radius_nm: 100 },
            Shape::Circle { radius_nm: 200_000 },
        ],
    };
    for (width, layer, attach, overlap) in [
        (120_000, "F.Cu", true, false),
        (120_000, "F.Cu", false, false),
        (120_000, "F.Cu", false, true),
        (TILE / 4 + 1, "F.Cu", true, false),
        (120_000, "Missing", true, false),
    ] {
        let mut original = track(80, 1, start, end, width);
        original.layer = layer.to_owned();
        let copy = original.clone();
        let mut source: Vec<_> = pads.iter().map(Copper::Pad).collect();
        if !attach {
            source.remove(60);
        }
        source.insert(7, Copper::Track(&original));
        source.insert(37, Copper::Track(&original));
        if overlap {
            source.insert(51, Copper::Track(&copy));
        }
        for max_search_entries in [source.len() - 1, source.len(), 9 * source.len()] {
            for max_work in 0..=600 {
                let limits = Limits {
                    max_work,
                    max_search_entries,
                    ..Limits::default()
                };
                let work = WorkBudget::new(limits);
                let reference = WorkBudget::new(limits);
                let mut contacts = SourceContacts::new(&source, &layers, &work);
                for _ in 0..2 {
                    let want = trace_ends_connected(&original, &source, &layers, &reference)
                        .map_err(|e| e.status);
                    let got = contacts.ends_connected(&original).map_err(|e| e.status);
                    assert_eq!((got, work.used()), (want, reference.used()));
                    // A normal origin probe must still see the excluded trace.
                    let probe = track(81, 1, [0, 0], [0, 0], 10);
                    let want = (|| -> Result<bool, Failure> {
                        for &c in &source {
                            if c.touches_route(&probe, &layers, &reference)? {
                                return Ok(true);
                            }
                        }
                        Ok(false)
                    })()
                    .map_err(|e| e.status);
                    let got = contacts
                        .track(&probe, 0, PadContact::Landing)
                        .map_err(|e| e.status);
                    assert_eq!((got, work.used()), (want, reference.used()));
                }
            }
        }
    }
}

#[test]
fn tiled_origin_probes_preserve_first_contact_and_partial_charges() {
    use source_contacts::SourceContacts;
    const TILE: i64 = 1 << 22;
    let layers = ["F.Cu".to_owned(), "B.Cu".to_owned()];
    let mut pads = (0..65)
        .map(|i| {
            let x = (i as i64 % 21 - 10) * TILE;
            let y = (i as i64 / 21 - 1) * TILE;
            let mut p = pad(i, 1, [x, y], Shape::Circle { radius_nm: 500_000 });
            p.layers = vec![layers[i as usize % 2].clone()];
            p
        })
        .collect::<Vec<_>>();
    pads[59].shape = Shape::Union {
        shapes: vec![
            Shape::Circle { radius_nm: 100 },
            Shape::Circle { radius_nm: 500_000 },
        ],
    };
    let bar = track(72, 1, [-9 * TILE, 0], [9 * TILE, 0], 120_000);
    let mut source: Vec<_> = pads.iter().map(Copper::Pad).collect();
    source.insert(30, Copper::Track(&bar));
    for layer in 0..2 {
        for max_work in (64..540).chain([20_000]) {
            let limits = Limits {
                max_work,
                max_search_entries: source.len() * 9,
                ..Limits::default()
            };
            let work = WorkBudget::new(limits);
            let reference = WorkBudget::new(limits);
            let mut contacts = SourceContacts::new(&source, &layers, &work);
            // Populate the whole prefix with a miss. Subsequent probes cover
            // both sides of negative tile boundaries, a long trace before or
            // after the closest pad, the compound suffix and a wide probe.
            for (at, width) in [
                ([0, 5 * TILE], 10),
                ([0, 5 * TILE], 10),
                ([-4 * TILE - 1, 0], 120_000),
                ([4 * TILE + 1, 0], 120_000),
                (pads[59].at, TILE / 4),
                (pads[62].at, TILE / 4 + 1),
                ([-1, -TILE - 1], TILE / 4),
            ] {
                let mut probe = track(73, 1, at, at, width);
                probe.layer = layers[layer].clone();
                for mode in [PadContact::Landing, PadContact::ClippedApproach] {
                    let want = (|| -> Result<bool, Failure> {
                        for &c in &source {
                            if c.route_contact(&probe, &layers, &reference, mode)? {
                                return Ok(true);
                            }
                        }
                        Ok(false)
                    })()
                    .map_err(|e| e.status);
                    let got = contacts.track(&probe, layer, mode).map_err(|e| e.status);
                    assert_eq!((got, work.used()), (want, reference.used()));
                }
            }
        }
    }
}

#[test]
fn bidirectional_links_preserve_drill_spans_and_terminal_contacts() {
    let key = |x, layer, arrived_by_via| BiKey {
        at: [x, 0],
        layer,
        arrived_by_via,
    };
    let start = key(-9, 0, false);
    let via_entry = key(-1, 0, false);
    let forward = key(-1, 2, true);
    let reverse = key(-1, 2, false);
    let second_via = key(5, 2, true);
    let landing = key(5, 3, false);
    let clipped = key(7, 3, false);
    let through = PlacedViaKey {
        at: via_entry.at,
        start_layer: 0,
        end_layer: 3,
        kind: 0,
    };
    let micro = PlacedViaKey {
        at: second_via.at,
        start_layer: 2,
        end_layer: 3,
        kind: 2,
    };
    let mut fwd = BiForwardRecords::new();
    fwd.add_root(start.forward());
    fwd.update(via_entry.forward(), 1, BiStep::track(start.forward()));
    fwd.update(
        forward.forward(),
        2,
        BiStep::via(via_entry.forward(), through),
    );
    let mut bwd = BackwardRecords::new();
    bwd.update(reverse, 3, BiStep::track(second_via));
    bwd.update(second_via, 2, BiStep::via(landing, micro));
    bwd.update(landing, 1, BiStep::track(clipped).terminal());
    let meet = MeetRecord::Joined {
        fwd_key: forward,
        bwd_key: reverse,
    };
    let work = WorkBudget::new(Limits::default());
    let path = reconstruct_bi_path(&fwd, &bwd, &work, &meet, 5).unwrap();
    assert_eq!(work.used(), 17);
    assert_eq!(path.steps, 5);
    assert_eq!(
        path.points,
        [
            start.at,
            via_entry.at,
            forward.at,
            second_via.at,
            landing.at,
            clipped.at
        ]
    );
    assert_eq!(
        path.edges,
        [
            PathEdge::Track {
                start: start.at,
                end: via_entry.at,
                layer: 0
            },
            PathEdge::Via(through),
            PathEdge::Track {
                start: reverse.at,
                end: second_via.at,
                layer: 2
            },
            PathEdge::Via(micro),
            PathEdge::Track {
                start: landing.at,
                end: clipped.at,
                layer: 3
            },
        ]
    );
    // A via seed has no next record, even though its endpoints coincide.
    bwd.update(second_via, 1, BiStep::via(second_via, micro).terminal());
    let shorter = reconstruct_bi_path(&fwd, &bwd, &work, &meet, 4).unwrap();
    assert_eq!(shorter.edges, &path.edges[..4]);
    assert_eq!(shorter.points, &path.points[..5]);
}

#[test]
fn grouped_contact_estimates_preserve_distances_and_partial_charges() {
    use crate::budget::RouteControl;
    let stack = ["F.Cu".to_string(), "In1.Cu".to_string(), "B.Cu".to_string()];
    let mut widths = [None; 32];
    widths[0] = Some(21);
    widths[2] = Some(21);
    let mut a = pad(1, 1, [-31, 3], Shape::Circle { radius_nm: 23 });
    a.layers = vec![stack[2].clone()];
    let mut b = pad(
        2,
        1,
        [51, -8],
        Shape::Rect {
            half_size_nm: [8, 6],
        },
    );
    b.layers = vec![stack[1].clone()];
    let c = track(3, 1, [0, 240], [77, 240], 5);
    let setup = WorkBudget::new(Limits::default());
    let bounds = [Copper::Pad(&a), Copper::Pad(&b), Copper::Track(&c)]
        .map(|item| TargetBounds::new(item, &stack, &setup).unwrap());
    for restrict in [false, true] {
        for targets in [&bounds[..1], &bounds[..2], &bounds[..]] {
            let plan = prepared::Prepared::new(100, targets, None, &widths, 63, 8, 1, 8, restrict)
                .unwrap();
            for layer in 0..3 {
                for x in -90..90 {
                    let p = [x, x + 34];
                    for max_work in 0..=targets.len() as u64 {
                        let budget = || {
                            WorkBudget::new(Limits {
                                max_work,
                                ..Limits::default()
                            })
                        };
                        let old = budget();
                        let new = budget();
                        let want = component_estimate_multilayer(
                            p, layer, &widths, targets, 1, 63, 1, 8, 8, restrict, &old,
                        )
                        .map_err(|e| e.status);
                        let got = plan.estimate(p, layer, &new).unwrap().map_err(|e| e.status);
                        assert_eq!((got, new.used()), (want, old.used()));
                    }
                }
            }
            let control = RouteControl {
                deadline: std::time::Instant::now(),
                cancelled: || true,
            };
            let stopped = WorkBudget::with_control(Limits::default(), Some(control));
            let err = plan.estimate([1, 2], 0, &stopped).unwrap().unwrap_err();
            assert_eq!((err.status, stopped.used()), (Status::Cancelled, 0));
        }
    }
    let slant = track(4, 1, [0, 0], [28, 20], 3);
    let diagonal = [TargetBounds::new(Copper::Track(&slant), &stack, &setup).unwrap()];
    let build = |items: &[TargetBounds<'_>], widths: &[Option<i64>; 32], step, via, grid| {
        prepared::Prepared::new(100, items, None, widths, 63, grid, step, via, true)
    };
    assert!(build(&diagonal, &widths, 1, 8, 8).is_none());
    assert!(build(&bounds, &widths, 1, 7, 8).is_none());
    assert!(build(&bounds, &widths, 2, 8, 8).is_none());
    assert!(build(&bounds, &widths, 1, 100, 1).is_none());
    widths[0] = Some(22);
    assert!(build(&bounds, &widths, 1, 8, 8).is_none());
}
