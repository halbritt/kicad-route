use super::*;
use crate::model::*;
use crate::rules::BoardDesignSettings;

fn make_two_layer_bank_input(
    count: usize,
    src_x: i64,
    dst_x: i64,
    src_pitch: i64,
    dst_pitch: i64,
    y_shift: i64,
) -> Input {
    let mut nets = Vec::new();
    let mut pads = Vec::new();
    for i in 0..count {
        let net = (i + 1) as u32;
        nets.push(Net {
            id: net,
            name: format!("SIG_{net}"),
        });
        let sy = (i as i64) * src_pitch;
        let dy = y_shift + (i as i64) * dst_pitch;
        pads.push(Pad {
            id: format!("10000000-0000-4000-8000-{:012}", i * 2 + 1),
            net,
            at: [src_x, sy],
            layers: vec!["F.Cu".into()],
            local_clearance_nm: None,
            zone_connection: PadZoneConnection::Inherited,
            thermal_gap_nm: None,
            thermal_spoke_width_nm: None,
            thermal_spoke_angle_mdeg: None,
            orientation_mdeg: 0,
            shape: Shape::Rect {
                half_size_nm: [1_000_000, 450_000],
            },
            drill: None,
            footprint_ref: Some("IC1".into()),
            pad_number: Some(format!("{}", i + 1)),
            fromto_id: None,
        });
        pads.push(Pad {
            id: format!("10000000-0000-4000-8000-{:012}", i * 2 + 2),
            net,
            at: [dst_x, dy],
            layers: vec!["F.Cu".into(), "B.Cu".into()],
            local_clearance_nm: None,
            zone_connection: PadZoneConnection::Inherited,
            thermal_gap_nm: None,
            thermal_spoke_width_nm: None,
            thermal_spoke_angle_mdeg: None,
            orientation_mdeg: 0,
            shape: Shape::Circle { radius_nm: 889_000 },
            drill: Some(DrillShape::Circle {
                diameter_nm: 1_000_000,
            }),
            footprint_ref: Some("J1".into()),
            pad_number: Some(format!("{}", i + 1)),
            fromto_id: None,
        });
    }

    let min_x = src_x.min(dst_x) - 3_000_000;
    let max_x = src_x.max(dst_x) + 12_000_000;
    let min_y = y_shift.min(0) - 4_000_000;
    let max_y = ((count as i64) * dst_pitch + y_shift).max((count as i64) * src_pitch) + 4_000_000;

    Input {
        version: 1,
        source_id: "b".repeat(64),
        layer: "F.Cu".into(),
        layers: vec!["F.Cu".into(), "B.Cu".into()],
        bounds: Bounds {
            min: [min_x, min_y],
            max: [max_x, max_y],
        },
        rules: Rules {
            width_nm: 203_200,
            clearance_nm: 228_600,
            grid_nm: 203_200,
            edge_clearance_nm: 500_000,
            hole_clearance_nm: 250_000,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        nets,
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
        board_design_settings: Some(BoardDesignSettings {
            layer_aliases: BTreeMap::new(),
            min_track_width_nm: 203_200,
            min_clearance_nm: 228_600,
            min_edge_clearance_nm: 500_000,
            min_via_diameter_nm: 700_000,
            min_via_annular_width_nm: 100_000,
            min_through_hole_diameter_nm: 400_000,
            min_hole_clearance_nm: 250_000,
            min_hole_to_hole_nm: 250_000,
            min_microvia_diameter_nm: 0,
            min_microvia_drill_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
            default_clearance_nm: 228_600,
            default_track_width_nm: 203_200,
            default_via_diameter_nm: 700_000,
            default_via_drill_nm: 400_000,
            default_microvia_diameter_nm: 0,
            default_microvia_drill_nm: 0,
            min_resolved_spokes: None,
            max_error_nm: None,
            netclasses: Vec::new(),
            netclass_assignments: BTreeMap::new(),
            pad_to_die_length_nm: BTreeMap::new(),
            pad_mask_expansion_nm: BTreeMap::new(),
            use_height_for_length_calcs: None,
            board_thickness_nm: None,
            outer_solder_mask_thickness_nm: None,
            cap_vias: false,
            fill_vias: false,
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
fn detects_and_routes_tight_parallel_bank_with_zero_rejections() {
    let input =
        make_two_layer_bank_input(6, -8_500_000, -12_700_000, 1_270_000, 2_540_000, 2_000_000);
    let mut engine = Engine::new(input).expect("valid synthetic bank input");
    let config = BankEscapeConfig::default();
    let report = route_parallel_banks(&mut engine, None, &config).expect("bank escape succeeds");
    assert_eq!(report.banks_detected, 1);
    assert_eq!(report.pairs_detected, 6);
    assert_eq!(report.pairs_selected, 6);
    assert_eq!(report.pairs_accepted, 6);
    assert!(report.pairs_rejected.is_empty());
    assert!(report.stranded_nets.is_empty());
    assert!(report.work_used > 0);
}

#[test]
fn skips_non_two_layer_and_non_monotone_banks() {
    let mut four_layer =
        make_two_layer_bank_input(4, -8_500_000, -12_700_000, 1_270_000, 2_540_000, 0);
    four_layer.layers = vec![
        "F.Cu".into(),
        "In1.Cu".into(),
        "In2.Cu".into(),
        "B.Cu".into(),
    ];
    let engine = Engine::new(four_layer).expect("valid 4-layer input");
    let banks = detect_parallel_banks(&engine, None).expect("detect runs");
    assert!(banks.is_empty());

    let mut crossed =
        make_two_layer_bank_input(4, -8_500_000, -12_700_000, 1_270_000, 2_540_000, 0);
    // Swap destination Y of nets 2 and 3 so order is no longer preserved.
    let y1 = crossed.pads[3].at[1];
    let y2 = crossed.pads[5].at[1];
    crossed.pads[3].at[1] = y2;
    crossed.pads[5].at[1] = y1;
    let engine2 = Engine::new(crossed).expect("valid crossed input");
    let banks2 = detect_parallel_banks(&engine2, None).expect("detect runs");
    assert!(banks2.is_empty());
}

#[test]
fn conflict_revision_handles_corridor_obstacles_and_respects_work_bounds() {
    let mut input =
        make_two_layer_bank_input(8, -8_500_000, -12_700_000, 1_270_000, 2_540_000, 1_500_000);
    // Place blocking F.Cu keepout in the corridor between IC1 and J1 so routes must escape inward
    // on F.Cu, shift lanes on B.Cu, and return near J1.
    input.rule_areas.push(RuleArea {
        id: "20000000-0000-4000-8000-000000000001".into(),
        name: None,
        layers: vec!["F.Cu".into()],
        outer: vec![
            [-11_200_000, -500_000],
            [-9_800_000, -500_000],
            [-9_800_000, 16_000_000],
            [-11_200_000, 16_000_000],
        ],
        holes: Vec::new(),
        extra_polygons: Vec::new(),
        no_tracks: true,
        no_vias: true,
        no_pads: false,
        no_footprints: false,
        no_zone_fills: false,
    });
    let mut engine = Engine::new(input).expect("valid obstructed input");
    let config = BankEscapeConfig::default();
    let report = route_parallel_banks(&mut engine, None, &config).expect("obstructed bank routes");
    assert_eq!(report.pairs_detected, 8);
    assert_eq!(report.pairs_accepted, 8);
    assert!(report.pairs_rejected.is_empty());
    assert!(report.work_used > 0);
    assert!(report.work_used <= config.max_probing_work + 100_000);
}

#[test]
fn beam_survivor_ordering_breaks_ties_deterministically_by_bottleneck_and_cost() {
    // Construct a 3-net conflict graph where net 0 has four distinct candidates that all yield
    // identical optimistic cardinality (`sel + alive = 3`), identical `slack`, and identical
    // `sel.len() = 1`, forcing `beam_width = 1` truncation to break ties deterministically:
    // - cand A (high cost, leaves net 1 with 1 option and net 2 with 3 options -> slack=4, min_alive=1)
    // - cand B (high cost, leaves net 1 with 2 options and net 2 with 2 options -> slack=4, min_alive=2)
    // - cand C (low cost,  leaves net 1 with 2 options and net 2 with 2 options -> slack=4, min_alive=2)
    // Beam survivor ordering must pick cand C (higher min_alive, then lower cost) deterministically.
    let input = make_two_layer_bank_input(3, 0, -4_000_000, 2_000_000, 2_000_000, 0);
    let engine = Engine::new(input).expect("valid 3-net input");
    let mut graph = ConflictGraph::new(&engine, vec![1, 2, 3]).expect("conflict graph");

    let mk = |net_idx: usize, net: u32, y: i64, x0: i64, x1: i64, via_count: u8, len: u64| {
        CompiledCandidate::new(
            net_idx,
            CandidatePath {
                net,
                edges: vec![BankEdge::Track {
                    start: [x0, y],
                    end: [x1, y],
                    layer: 0,
                }],
                via_count,
                length_nm: len,
                family: CandidateFamily::Planar,
            },
        )
    };

    // Place net 1 options at y = 0, 1_000_000, 2_000_000 and net 2 options at y = 5_000_000,
    // 6_000_000, 7_000_000, so net 0 candidates control exactly which subset they block.
    let mut cands = Vec::new();
    // Net 1 (idx 1): 3 non-overlapping tracks at x=[0..2mm], y in {0, 2mm, 4mm}
    cands.push(mk(1, 2, 0, 0, 2_000_000, 0, 2_000_000));
    cands.push(mk(1, 2, 2_000_000, 0, 2_000_000, 0, 2_000_000));
    cands.push(mk(1, 2, 4_000_000, 0, 2_000_000, 0, 2_000_000));
    // Net 2 (idx 2): 3 non-overlapping tracks at x=[0..2mm], y in {8mm, 10mm, 12mm}
    cands.push(mk(2, 3, 8_000_000, 0, 2_000_000, 0, 2_000_000));
    cands.push(mk(2, 3, 10_000_000, 0, 2_000_000, 0, 2_000_000));
    cands.push(mk(2, 3, 12_000_000, 0, 2_000_000, 0, 2_000_000));

    // Net 0 (idx 0):
    // A: blocks 2 of net 1 (y=0, 2mm) and 0 of net 2 -> remaining counts (1, 3), slack=4, min_alive=1
    cands.push(CompiledCandidate::new(
        0,
        CandidatePath {
            net: 1,
            edges: vec![BankEdge::Track {
                start: [500_000, 0],
                end: [500_000, 2_000_000],
                layer: 0,
            }],
            via_count: 1,
            length_nm: 3_000_000,
            family: CandidateFamily::OneVia,
        },
    ));
    // B: blocks 1 of net 1 (y=4mm) and 1 of net 2 (y=8mm) -> remaining counts (2, 2), slack=4, min_alive=2, cost=(2, 5mm)
    cands.push(CompiledCandidate::new(
        0,
        CandidatePath {
            net: 1,
            edges: vec![BankEdge::Track {
                start: [500_000, 4_000_000],
                end: [500_000, 8_000_000],
                layer: 0,
            }],
            via_count: 2,
            length_nm: 5_000_000,
            family: CandidateFamily::TwoViaFixed,
        },
    ));
    // C: blocks 1 of net 1 (y=4mm) and 1 of net 2 (y=8mm) via distinct track (different x) -> remaining counts (2, 2), slack=4, min_alive=2, cost=(1, 4mm)
    // Add a slightly different conflict set so dedup keeps both B and C (blocks y=4mm and y=8mm via x=1.5mm vs blocking y=2mm and y=10mm).
    cands.push(CompiledCandidate::new(
        0,
        CandidatePath {
            net: 1,
            edges: vec![
                BankEdge::Track {
                    start: [1_500_000, 0],
                    end: [1_500_000, 100_000],
                    layer: 0,
                },
                BankEdge::Track {
                    start: [1_500_000, 12_000_000],
                    end: [1_500_000, 12_100_000],
                    layer: 0,
                },
            ],
            via_count: 1,
            length_nm: 4_000_000,
            family: CandidateFamily::OneVia,
        },
    ));

    graph
        .add_candidates(&engine, cands)
        .expect("build conflict graph");

    let params = SelectParams {
        beam_width: 1,
        lns_iterations: 0,
        backtrack_nodes: 0,
        work_deadline: engine.work.used() + 1_000_000,
    };
    let first = select_joint(&engine, &graph, None, params).expect("beam select 1");
    assert_eq!(first.len(), 3);
    // Candidate index 8 is C (min_alive=2, lower cost than B).
    assert_eq!(first[&0], 8);
    for _ in 0..8 {
        let repeat = select_joint(&engine, &graph, None, params).expect("beam select repeat");
        assert_eq!(repeat, first);
    }
}

#[test]
fn repeated_beam_truncated_bank_escapes_match_exactly() {
    let mut input =
        make_two_layer_bank_input(8, -8_500_000, -12_700_000, 1_270_000, 2_540_000, 1_500_000);
    input.rule_areas.push(RuleArea {
        id: "20000000-0000-4000-8000-000000000002".into(),
        name: None,
        layers: vec!["F.Cu".into()],
        outer: vec![
            [-11_200_000, -500_000],
            [-9_800_000, -500_000],
            [-9_800_000, 16_000_000],
            [-11_200_000, 16_000_000],
        ],
        holes: Vec::new(),
        extra_polygons: Vec::new(),
        no_tracks: true,
        no_vias: true,
        no_pads: false,
        no_footprints: false,
        no_zone_fills: false,
    });
    let mut config = BankEscapeConfig::default();
    // Force beam truncation & tie-breaking on every step.
    config.beam_width = 8;
    config.backtrack_nodes = 0;

    let mut baseline = None;
    for _ in 0..4 {
        let mut engine = Engine::new(input.clone()).expect("valid input");
        let report = route_parallel_banks(&mut engine, None, &config).expect("bank escape runs");
        assert_eq!(report.pairs_accepted, 8);
        assert!(report.pairs_rejected.is_empty());
        if let Some((ref sel, work, p1)) = baseline {
            assert_eq!(&report.selected, sel);
            assert_eq!(report.work_used, work);
            assert_eq!(report.pairs_selected_phase1, p1);
        } else {
            baseline = Some((
                report.selected,
                report.work_used,
                report.pairs_selected_phase1,
            ));
        }
    }
}
