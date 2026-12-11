use kicad_route_engine::{
    model::*, run, run_json, run_json_with_threads, run_json_with_threads_and_control_outcome,
    run_with_thermal_contacts_and_threads, run_with_threads, run_with_threads_and_control,
    RouteControl,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn id(n: u64) -> String {
    format!("10000000-0000-4000-8000-{n:012x}")
}

fn pad(n: u64, net: u32, at: Point, layers: &[&str]) -> Pad {
    Pad {
        id: id(n),
        net,
        at,
        shape: Shape::Circle { radius_nm: 150_000 },
        drill: None,
        layers: layers.iter().map(|s| (*s).to_owned()).collect(),
        local_clearance_nm: None,
        zone_connection: PadZoneConnection::Inherited,
        thermal_gap_nm: None,
        thermal_spoke_width_nm: None,
        thermal_spoke_angle_mdeg: None,
        orientation_mdeg: 0,
        footprint_ref: Some(format!("U{}", (n % 8) + 1)),
        pad_number: Some(format!("{}", (n % 6) + 1)),
        fromto_id: None,
    }
}

fn empty_input(max: Point, layers: Vec<String>) -> Input {
    Input {
        version: 1,
        source_id: "b".repeat(64),
        layer: "F.Cu".into(),
        layers,
        bounds: Bounds { min: [0, 0], max },
        rules: Rules {
            width_nm: 200_000,
            clearance_nm: 150_000,
            grid_nm: 250_000,
            edge_clearance_nm: 200_000,
            hole_clearance_nm: 200_000,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets: Vec::new(),
        pads: Vec::new(),
        tracks: Vec::new(),
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 80_000,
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
    }
}

fn congested_crossing_input() -> Input {
    let mut inp = empty_input([40_000_000, 30_000_000], vec!["F.Cu".into(), "B.Cu".into()]);
    inp.nets.push(Net {
        id: 0,
        name: String::new(),
    });
    // 8 nets crossing horizontally/vertically and diagonally to exercise
    // pad escape prioritization, negotiation passes, and portfolio arms.
    let pairs = [
        ([3_000_000, 6_000_000], [37_000_000, 24_000_000]),
        ([3_000_000, 24_000_000], [37_000_000, 6_000_000]),
        ([6_000_000, 3_000_000], [34_000_000, 27_000_000]),
        ([34_000_000, 3_000_000], [6_000_000, 27_000_000]),
        ([3_000_000, 12_000_000], [37_000_000, 18_000_000]),
        ([3_000_000, 18_000_000], [37_000_000, 12_000_000]),
        ([12_000_000, 3_000_000], [28_000_000, 27_000_000]),
        ([28_000_000, 3_000_000], [12_000_000, 27_000_000]),
    ];
    let mut next_id = 1u64;
    for (idx, (a, b)) in pairs.into_iter().enumerate() {
        let net_id = (idx + 1) as u32;
        inp.nets.push(Net {
            id: net_id,
            name: format!("SIG_{net_id}"),
        });
        inp.pads.push(pad(next_id, net_id, a, &["F.Cu"]));
        next_id += 1;
        inp.pads.push(pad(next_id, net_id, b, &["F.Cu"]));
        next_id += 1;
    }
    // Add an obstacle track in the middle on F.Cu so negotiation must detour or use B.Cu.
    inp.tracks.push(Track {
        id: id(next_id),
        net: 0,
        start: [20_000_000, 8_000_000],
        end: [20_000_000, 22_000_000],
        width_nm: 300_000,
        locked: true,
        layer: "F.Cu".into(),
    });
    inp
}

fn diff_pair_mixed_input() -> Input {
    let mut inp = empty_input([50_000_000, 30_000_000], vec!["F.Cu".into(), "B.Cu".into()]);
    inp.nets = vec![
        Net {
            id: 0,
            name: String::new(),
        },
        Net {
            id: 1,
            name: "USB_DP".into(),
        },
        Net {
            id: 2,
            name: "USB_DN".into(),
        },
        Net {
            id: 3,
            name: "GPIO_A".into(),
        },
        Net {
            id: 4,
            name: "GPIO_B".into(),
        },
    ];
    inp.pads = vec![
        pad(1, 1, [6_000_000, 14_000_000], &["F.Cu"]),
        pad(2, 2, [6_000_000, 15_000_000], &["F.Cu"]),
        pad(3, 1, [44_000_000, 14_000_000], &["F.Cu"]),
        pad(4, 2, [44_000_000, 15_000_000], &["F.Cu"]),
        pad(5, 3, [12_000_000, 6_000_000], &["F.Cu"]),
        pad(6, 3, [38_000_000, 24_000_000], &["F.Cu"]),
        pad(7, 4, [12_000_000, 24_000_000], &["F.Cu"]),
        pad(8, 4, [38_000_000, 6_000_000], &["F.Cu"]),
    ];
    let mut assignments = BTreeMap::new();
    assignments.insert("USB_DP".into(), vec!["DIFF".into()]);
    assignments.insert("USB_DN".into(), vec!["DIFF".into()]);
    inp.board_design_settings = Some(kicad_route_engine::rules::BoardDesignSettings {
        layer_aliases: Default::default(),
        min_track_width_nm: 100_000,
        min_clearance_nm: 100_000,
        min_edge_clearance_nm: 100_000,
        min_via_diameter_nm: 400_000,
        min_via_annular_width_nm: 50_000,
        min_through_hole_diameter_nm: 200_000,
        min_hole_clearance_nm: 150_000,
        min_hole_to_hole_nm: 150_000,
        min_microvia_diameter_nm: 200_000,
        min_microvia_drill_nm: 100_000,
        solder_mask_expansion_nm: 0,
        solder_mask_min_width_nm: 0,
        solder_mask_to_copper_clearance_nm: 0,
        default_clearance_nm: 200_000,
        default_track_width_nm: 200_000,
        default_via_diameter_nm: 600_000,
        default_via_drill_nm: 300_000,
        default_microvia_diameter_nm: 200_000,
        default_microvia_drill_nm: 100_000,
        min_resolved_spokes: None,
        max_error_nm: None,
        netclasses: vec![kicad_route_engine::rules::NetClassDef {
            name: "DIFF".into(),
            priority: 1,
            clearance_nm: 200_000,
            track_width_nm: 200_000,
            via_diameter_nm: 600_000,
            via_drill_nm: 300_000,
            microvia_diameter_nm: 200_000,
            microvia_drill_nm: 100_000,
            diff_pair_width_nm: 200_000,
            diff_pair_gap_nm: 300_000,
            diff_pair_via_gap_nm: 250_000,
            tuning_profile: None,
            ..Default::default()
        }],
        netclass_assignments: assignments,
        pad_to_die_length_nm: Default::default(),
        pad_mask_expansion_nm: Default::default(),
        use_height_for_length_calcs: Some(false),
        board_thickness_nm: None,
        outer_solder_mask_thickness_nm: None,
        cap_vias: false,
        fill_vias: false,
    });
    inp.routing_options = Some(RoutingOptions {
        diff_pairs_mode: Some(DiffPairsMode::Auto),
        ..Default::default()
    });
    inp
}

#[test]
fn single_thread_matches_baseline_run_bit_for_bit() {
    let fixture_bytes = include_bytes!("fixtures/multiterminal-native-two-nets.json");
    let fixture_input: Input = serde_json::from_slice(fixture_bytes).unwrap();
    let inputs = [
        fixture_input,
        congested_crossing_input(),
        diff_pair_mixed_input(),
    ];
    for input in inputs {
        let json_bytes = serde_json::to_vec(&input).unwrap();
        let base = run(input.clone());
        let t1 = run_with_threads(input, 1);
        assert_eq!(base.status, t1.status);
        assert_eq!(base.work_used, t1.work_used);
        assert_eq!(base.expanded_states, t1.expanded_states);
        assert_eq!(base.request_sha256, t1.request_sha256);
        assert_eq!(
            serde_json::to_vec(&base).unwrap(),
            serde_json::to_vec(&t1).unwrap()
        );

        let j_base = run_json(&json_bytes);
        let j_t1 = run_json_with_threads(&json_bytes, 1);
        assert_eq!(
            serde_json::to_vec(&j_base).unwrap(),
            serde_json::to_vec(&j_t1).unwrap()
        );
    }
}

#[test]
fn parallel_runs_are_deterministic_across_repeated_invocations() {
    let fixture_bytes = include_bytes!("fixtures/multiterminal-native-two-nets.json");
    let fixture_input: Input = serde_json::from_slice(fixture_bytes).unwrap();
    let cases = [
        ("fixture_two_nets", fixture_input),
        ("congested_crossing", congested_crossing_input()),
        ("diff_pair_mixed", diff_pair_mixed_input()),
    ];

    for (label, input) in cases {
        for threads in [1usize, 4, 8] {
            let first = run_with_threads(input.clone(), threads);
            assert_eq!(
                first.status,
                Status::Complete,
                "{label} failed at threads={threads}: {:?}",
                first.reason
            );
            let first_bytes = serde_json::to_vec(&first).unwrap();
            for iter in 1..10 {
                let next = run_with_threads(input.clone(), threads);
                let next_bytes = serde_json::to_vec(&next).unwrap();
                assert_eq!(
                    first_bytes, next_bytes,
                    "{label} nondeterminism at threads={threads} iter={iter}"
                );
            }
        }
    }
}

#[test]
fn thermal_contacts_with_threads_are_deterministic() {
    let mut input = congested_crossing_input();
    let pad_a = pad(501, 1, [3_000_000, 15_000_000], &["F.Cu"]);
    let pad_b = pad(502, 1, [4_000_000, 15_000_000], &["F.Cu"]);
    let mut pad_c = pad(503, 1, [6_000_000, 15_000_000], &["F.Cu"]);
    pad_c.zone_connection = PadZoneConnection::Thermal;
    let zone_id = id(600);
    let pad_c_id = pad_c.id.clone();
    input.pads.push(pad_a);
    input.pads.push(pad_b);
    input.pads.push(pad_c);
    input.zones.push(Zone {
        id: zone_id.clone(),
        name: Some("THERMAL_Z".into()),
        net: 1,
        layers: vec!["F.Cu".into()],
        outer: vec![
            [2_000_000, 14_000_000],
            [7_000_000, 14_000_000],
            [7_000_000, 16_000_000],
            [2_000_000, 16_000_000],
        ],
        holes: Vec::new(),
        extra_polygons: Vec::new(),
        priority: 0,
        local_clearance_nm: 0,
        min_thickness_nm: 100_000,
        connection: ZoneConnection::Thermal,
        thermal_gap_nm: 200_000,
        thermal_spoke_width_nm: 200_000,
        island_removal: ZoneIslandRemoval::Always,
        island_area_min_nm2: 0,
        fill_mode: ZoneFillMode::Polygon,
        filled: true,
        refillable: true,
        locked: false,
        layer_fills: vec![ZoneLayerFill {
            layer: "F.Cu".into(),
            polygons: vec![
                OutlinePolygon {
                    outer: vec![
                        [2_500_000, 14_500_000],
                        [4_500_000, 14_500_000],
                        [4_500_000, 15_500_000],
                        [2_500_000, 15_500_000],
                    ],
                    holes: Vec::new(),
                },
                OutlinePolygon {
                    outer: vec![
                        [5_500_000, 14_500_000],
                        [6_500_000, 14_500_000],
                        [6_500_000, 15_500_000],
                        [5_500_000, 15_500_000],
                    ],
                    holes: Vec::new(),
                },
            ],
        }],
    });
    let contacts = BTreeSet::from([(zone_id, pad_c_id)]);
    for threads in [1usize, 4, 8] {
        let first = run_with_thermal_contacts_and_threads(input.clone(), None, &contacts, threads);
        assert_eq!(first.status, Status::Complete, "{:?}", first.reason);
        let first_bytes = serde_json::to_vec(&first).unwrap();
        for _ in 0..5 {
            let next =
                run_with_thermal_contacts_and_threads(input.clone(), None, &contacts, threads);
            assert_eq!(first_bytes, serde_json::to_vec(&next).unwrap());
        }
    }
}

#[test]
fn route_control_cancellation_stops_parallel_workers_promptly() {
    static CANCELLED: AtomicBool = AtomicBool::new(false);

    // Build an unroutable/heavy problem with large work budget so workers
    // stay active until cancellation fires.
    let mut input = congested_crossing_input();
    input.max_expansions = 1_000_000;
    input.limits = Limits {
        max_work: 50_000_000,
        ..Limits::default()
    };
    // Make net 1 impossible to complete by surrounding pad 1 with a locked ring on both layers.
    let center = input.pads[0].at;
    let mut next_id = 9_000u64;
    for layer in ["F.Cu", "B.Cu"] {
        for (a, b) in [
            (
                [center[0] - 1_000_000, center[1] - 1_000_000],
                [center[0] + 1_000_000, center[1] - 1_000_000],
            ),
            (
                [center[0] + 1_000_000, center[1] - 1_000_000],
                [center[0] + 1_000_000, center[1] + 1_000_000],
            ),
            (
                [center[0] + 1_000_000, center[1] + 1_000_000],
                [center[0] - 1_000_000, center[1] + 1_000_000],
            ),
            (
                [center[0] - 1_000_000, center[1] + 1_000_000],
                [center[0] - 1_000_000, center[1] - 1_000_000],
            ),
        ] {
            next_id += 1;
            input.tracks.push(Track {
                id: id(next_id),
                net: 0,
                start: a,
                end: b,
                width_nm: 300_000,
                locked: true,
                layer: layer.into(),
            });
        }
    }

    // 1. Pre-cancelled control stops immediately at threads=4 and threads=8.
    CANCELLED.store(true, Ordering::SeqCst);
    let pre_cancel = RouteControl {
        deadline: Instant::now() + Duration::from_secs(30),
        cancelled: || CANCELLED.load(Ordering::Relaxed),
    };
    for threads in [4usize, 8] {
        let started = Instant::now();
        let out = run_with_threads_and_control(input.clone(), Some(pre_cancel), threads);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "pre-cancelled threads={threads} took too long: {:?}",
            started.elapsed()
        );
        assert_eq!(out.status, Status::Cancelled);
    }

    // 2. Expired deadline stops promptly at threads=4.
    CANCELLED.store(false, Ordering::SeqCst);
    let expired = RouteControl {
        deadline: Instant::now(),
        cancelled: || CANCELLED.load(Ordering::Relaxed),
    };
    let out = run_with_threads_and_control(input, Some(expired), 4);
    assert_eq!(out.status, Status::OperationTimeout);

    // 3. Mid-solve background cancellation stops active workers promptly at threads=8.
    let mut big = empty_input(
        [100_000_000, 100_000_000],
        vec!["F.Cu".into(), "B.Cu".into()],
    );
    big.rules.grid_nm = 100_000;
    big.max_expansions = 1_000_000;
    big.limits = Limits {
        max_work: 500_000_000,
        max_search_entries: 4_000_000,
        ..Limits::default()
    };
    big.nets = vec![
        Net {
            id: 0,
            name: String::new(),
        },
        Net {
            id: 1,
            name: "LONG".into(),
        },
    ];
    big.pads = vec![
        pad(1, 1, [2_000_000, 50_000_000], &["F.Cu"]),
        pad(2, 1, [98_000_000, 50_000_000], &["F.Cu"]),
    ];
    // Long maze barriers forcing substantial search before completion.
    for (idx, x) in [20_000_000i64, 40_000_000, 60_000_000, 80_000_000]
        .into_iter()
        .enumerate()
    {
        let (y0, y1) = if idx % 2 == 0 {
            (2_000_000, 95_000_000)
        } else {
            (5_000_000, 98_000_000)
        };
        for layer in ["F.Cu", "B.Cu"] {
            next_id += 1;
            big.tracks.push(Track {
                id: id(next_id),
                net: 0,
                start: [x, y0],
                end: [x, y1],
                width_nm: 300_000,
                locked: true,
                layer: layer.into(),
            });
        }
    }
    CANCELLED.store(false, Ordering::SeqCst);
    let mid_control = RouteControl {
        deadline: Instant::now() + Duration::from_secs(30),
        cancelled: || CANCELLED.load(Ordering::Relaxed),
    };
    let handle = std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(20));
        CANCELLED.store(true, Ordering::SeqCst);
    });
    let started = Instant::now();
    let out = run_with_threads_and_control(big, Some(mid_control), 8);
    let _ = handle.join();
    CANCELLED.store(false, Ordering::SeqCst);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "mid-solve cancel took too long: {:?}",
        started.elapsed()
    );
    assert_eq!(out.status, Status::Cancelled);
}

#[test]
fn portfolio_outcome_reports_arm_and_never_regresses_quality() {
    let bytes = serde_json::to_vec(&congested_crossing_input()).unwrap();
    let base = run_json_with_threads_and_control_outcome(&bytes, None, 1);
    let p8 = run_json_with_threads_and_control_outcome(&bytes, None, 8);
    assert_eq!(base.threads_used, 1);
    assert_eq!(base.winning_arm.as_deref(), Some("baseline"));
    assert_eq!(p8.threads_used, 8);
    assert!(p8.winning_arm.is_some());
    assert_eq!(base.output.status, Status::Complete);
    assert_eq!(p8.output.status, Status::Complete);
    assert!(p8.output.added_vias.len() <= base.output.added_vias.len());
}

#[test]
fn parallel_prioritize_pad_escapes_accounts_exact_work_and_enforces_max_work() {
    // 5 symmetric horizontal nets (10 pads >= 8 threshold) so Arm 0 and Arm 1
    // share the exact same ordering and prioritize_pad_escapes runs in parallel at threads=2.
    let mut input = empty_input([40_000_000, 30_000_000], vec!["F.Cu".into(), "B.Cu".into()]);
    input.nets.push(Net {
        id: 0,
        name: String::new(),
    });
    let mut next_id = 1u64;
    for idx in 0..5u32 {
        let net_id = idx + 1;
        let y = 5_000_000 + i64::from(idx) * 4_000_000;
        input.nets.push(Net {
            id: net_id,
            name: format!("PNET_{net_id}"),
        });
        input
            .pads
            .push(pad(next_id, net_id, [5_000_000, y], &["F.Cu"]));
        next_id += 1;
        input
            .pads
            .push(pad(next_id, net_id, [15_000_000, y], &["F.Cu"]));
        next_id += 1;
    }

    let out_t1 = run_with_threads(input.clone(), 1);
    let out_t2 = run_with_threads(input.clone(), 2);
    assert_eq!(out_t1.status, Status::Complete);
    assert_eq!(out_t2.status, Status::Complete);
    assert_eq!(out_t2.work_used, out_t1.work_used);
    assert_eq!(out_t2.expanded_states, out_t1.expanded_states);

    let mut tight = input;
    tight.limits.max_work = out_t1.work_used - 1;
    let tight_t1 = run_with_threads(tight.clone(), 1);
    let tight_t2 = run_with_threads(tight, 2);
    assert_eq!(tight_t1.status, Status::WorkExhausted);
    assert_eq!(tight_t2.status, Status::WorkExhausted);
    assert_eq!(tight_t2.work_used, tight_t1.work_used);
}

#[test]
fn parallel_enumerate_end_fanouts_accounts_exact_work_and_enforces_max_work() {
    // Isolate the differential pair so Arm 0 and Arm 1 execute identical
    // diff-pair fanout enumeration without single-ended search differences.
    let mut input = diff_pair_mixed_input();
    input.nets.retain(|n| n.id <= 2);
    input.pads.retain(|p| p.net <= 2);
    let out_t1 = run_with_threads(input.clone(), 1);
    let out_t2 = run_with_threads(input.clone(), 2);
    assert_eq!(out_t1.status, Status::Complete);
    assert_eq!(out_t2.status, Status::Complete);
    assert_eq!(out_t2.work_used, out_t1.work_used);
    assert_eq!(out_t2.expanded_states, out_t1.expanded_states);

    let mut tight = input;
    tight.limits.max_work = out_t1.work_used - 1;
    let tight_t1 = run_with_threads(tight.clone(), 1);
    let tight_t2 = run_with_threads(tight, 2);
    assert_eq!(tight_t1.status, Status::WorkExhausted);
    assert_eq!(tight_t2.status, Status::WorkExhausted);
    assert_eq!(tight_t2.work_used, tight_t1.work_used);
}

#[test]
fn cli_threads_flag_handles_valid_and_invalid_values() {
    let bin = env!("CARGO_BIN_EXE_kicad-route-engine");
    let temp = std::env::temp_dir().join(format!("kicad-route-cli-threads-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).unwrap();
    let in_path = temp.join("in.json");
    let out_default = temp.join("out_default.json");
    let out_4 = temp.join("out_4.json");
    let out_auto = temp.join("out_auto.json");
    let out_bad = temp.join("out_bad.json");
    std::fs::write(
        &in_path,
        include_bytes!("fixtures/multiterminal-native-two-nets.json"),
    )
    .unwrap();

    let st_default = std::process::Command::new(bin)
        .arg(&in_path)
        .arg(&out_default)
        .status()
        .unwrap();
    assert_eq!(st_default.code(), Some(0));

    let st_4 = std::process::Command::new(bin)
        .args(["--threads", "4"])
        .arg(&in_path)
        .arg(&out_4)
        .status()
        .unwrap();
    assert_eq!(st_4.code(), Some(0));

    let st_auto = std::process::Command::new(bin)
        .arg(&in_path)
        .arg(&out_auto)
        .arg("--threads=auto")
        .status()
        .unwrap();
    assert_eq!(st_auto.code(), Some(0));

    for bad in ["0", "nope"] {
        let st_bad = std::process::Command::new(bin)
            .args(["--threads", bad])
            .arg(&in_path)
            .arg(&out_bad)
            .status()
            .unwrap();
        assert_eq!(st_bad.code(), Some(8), "--threads {bad} should exit 8");
    }

    let _ = std::fs::remove_dir_all(&temp);
}

#[test]
fn large_tree_smallest_island_and_portfolio_alternates_are_sorted_and_distinct() {
    let mut inp = congested_crossing_input();
    let tree_net = 20u32;
    inp.nets.push(Net {
        id: tree_net,
        name: "VCC_TREE".into(),
    });
    // 20 connected pads along y = 2_000_000 (> 16 items, exercising
    // smallest_island_first + TargetQuadrantSummary) plus two isolated islands.
    let mut prev_pt: Option<Point> = None;
    for i in 0..20u64 {
        let pt = [3_000_000 + (i as i64) * 1_750_000, 2_000_000];
        inp.pads.push(pad(800 + i, tree_net, pt, &["F.Cu", "B.Cu"]));
        if let Some(p) = prev_pt {
            inp.tracks.push(Track {
                id: id(900 + i),
                net: tree_net,
                start: p,
                end: pt,
                width_nm: 200_000,
                locked: true,
                layer: "B.Cu".into(),
            });
        }
        prev_pt = Some(pt);
    }
    inp.pads
        .push(pad(950, tree_net, [10_000_000, 28_000_000], &["F.Cu"]));
    inp.pads
        .push(pad(951, tree_net, [30_000_000, 28_000_000], &["F.Cu"]));

    let json_bytes = serde_json::to_vec(&inp).unwrap();
    let t1 = run_json_with_threads_and_control_outcome(&json_bytes, None, 1);
    assert_eq!(t1.output.status, Status::Complete, "{:?}", t1.output.reason);
    assert!(t1.alternates.is_empty());
    assert_eq!(
        serde_json::to_vec(&t1.output).unwrap(),
        serde_json::to_vec(&run_json(&json_bytes)).unwrap()
    );

    let t8 = run_json_with_threads_and_control_outcome(&json_bytes, None, 8);
    assert_eq!(t8.output.status, Status::Complete, "{:?}", t8.output.reason);
    assert!(
        !t8.alternates.is_empty(),
        "expected distinct portfolio alternates"
    );
    let win_key = (
        t8.output.added_vias.len(),
        kicad_route_engine::generated_track_length_nm(&t8.output),
    );
    let mut prev_key = win_key;
    let mut seen_copper =
        vec![serde_json::to_vec(&(&t8.output.added_vias, &t8.output.added_tracks)).unwrap()];
    for (arm_name, alt) in &t8.alternates {
        assert!(!arm_name.is_empty());
        assert_eq!(alt.status, Status::Complete);
        assert_eq!(alt.request_sha256, t8.output.request_sha256);
        let k = (
            alt.added_vias.len(),
            kicad_route_engine::generated_track_length_nm(alt),
        );
        assert!(k >= prev_key, "alternates not sorted: {k:?} < {prev_key:?}");
        prev_key = k;
        let copper_sig = serde_json::to_vec(&(&alt.added_vias, &alt.added_tracks)).unwrap();
        assert!(
            !seen_copper.contains(&copper_sig),
            "duplicate generated copper in alternates for arm {arm_name}"
        );
        seen_copper.push(copper_sig);
    }

    let t8_repeat = run_json_with_threads_and_control_outcome(&json_bytes, None, 8);
    assert_eq!(
        serde_json::to_vec(&t8.output).unwrap(),
        serde_json::to_vec(&t8_repeat.output).unwrap()
    );
    assert_eq!(t8.alternates.len(), t8_repeat.alternates.len());
    for ((n1, a1), (n2, a2)) in t8.alternates.iter().zip(&t8_repeat.alternates) {
        assert_eq!(n1, n2);
        assert_eq!(
            serde_json::to_vec(a1).unwrap(),
            serde_json::to_vec(a2).unwrap()
        );
    }
}
