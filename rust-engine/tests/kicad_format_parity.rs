use kicad_route_engine::{
    kicad_format::{
        apply::{
            apply_edits_to_pcb_bytes, diff_violations, extract_unconnected_pairs,
            generate_dru_probe, native_finding_key, parse_drc_report, verify_dru_probe_report,
            NIL_UUID,
        },
        export::{
            detect_board_has_copper_zones, detect_unselected_refill_teardrops, export_snapshot,
            export_snapshot_from_bytes, extract_refilled_copper, extract_route_refill,
            parse_board_copper_snapshot, resolve_dp_coupled_nets, validate_native_pad_scalars,
            verify_added_copper_sizes, verify_saved_connectivity, verify_saved_route,
            ExportOptions,
        },
        format_nm_as_mm, parse_mm_to_nm, parse_mm_to_nm_i128,
        sexpr::{parse_single_root, read_bounded_regular},
        sidecars::{
            check_dru_framing, check_pro_framing, clear_drc_exclusions, equivalent_tables,
            parse_json_object_no_dup_keys, relocated_footprint_table, resolve_sidecars,
            same_library,
        },
        FallbackReason, FormatError, MAX_DOCUMENT_BYTES,
    },
    model::{
        Input, Net, OutlineCurve, Output, Point, RoutingOptions, Shape, Status, Track, Via,
        ViaKind, RESULT_VERSION,
    },
    rules::resolve_effective_rules,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("{prefix}-{pid}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn minimal_board_header() -> &'static str {
    r#"(kicad_pcb
	(version 20260206)
	(generator "pcbnew")
	(general (thickness 1.6))
	(layers
		(0 "F.Cu" signal)
		(2 "B.Cu" signal)
		(1 "F.Mask" user)
		(3 "B.Mask" user)
		(25 "Edge.Cuts" user)
	)
	(setup
		(pad_to_mask_clearance 0.05)
		(allow_soldermask_bridges_in_footprints no)
		(tenting (front yes) (back yes))
	)
	(gr_line (start 0 0) (end 40 0) (stroke (width 0.1) (type solid)) (layer "Edge.Cuts") (uuid "10000000-0000-4000-8000-000000000001"))
	(gr_line (start 40 0) (end 40 30) (stroke (width 0.1) (type solid)) (layer "Edge.Cuts") (uuid "10000000-0000-4000-8000-000000000002"))
	(gr_line (start 40 30) (end 0 30) (stroke (width 0.1) (type solid)) (layer "Edge.Cuts") (uuid "10000000-0000-4000-8000-000000000003"))
	(gr_line (start 0 30) (end 0 0) (stroke (width 0.1) (type solid)) (layer "Edge.Cuts") (uuid "10000000-0000-4000-8000-000000000004"))
"#
}

#[test]
fn decimal_nm_exact_i128_and_sexpr_roundtrip() {
    assert_eq!(parse_mm_to_nm_i128("0.2032", true).unwrap(), 203_200);
    assert_eq!(parse_mm_to_nm_i128("-129.54", true).unwrap(), -129_540_000);
    assert_eq!(parse_mm_to_nm_i128("1.5e-3", true).unwrap(), 1_500);
    assert_eq!(parse_mm_to_nm("0.000001", true).unwrap(), 1);
    assert!(parse_mm_to_nm("0.0000005", true).is_err());
    assert_eq!(parse_mm_to_nm("0.0000005", false).unwrap(), 1);
    assert_eq!(format_nm_as_mm(203_200), "0.2032");
    assert_eq!(format_nm_as_mm(-40_000_000), "-40");
    assert_eq!(format_nm_as_mm(0), "0");

    let sample = "(kicad_pcb (net \"#PWR01\") (property \"note\" \"a\\\"b\\nc\"))";
    let root = parse_single_root(sample, false).unwrap();
    assert_eq!(&sample[root.span.start..root.span.end], sample);
    assert_eq!(
        root.find_child("net").unwrap().children()[0].as_str(),
        Some("#PWR01")
    );
    assert_eq!(
        root.find_child("property").unwrap().children()[1].as_str(),
        Some("a\"b\nc")
    );
    assert!(parse_single_root("(kicad_pcb (unclosed", false).is_err());
    assert!(parse_single_root("(kicad_pcb \"unterminated)", false).is_err());

    let tmp = TempDir::new("sexpr-bounded");
    let big = tmp.path().join("big.kicad_pcb");
    fs::write(&big, vec![b' '; MAX_DOCUMENT_BYTES + 1]).unwrap();
    assert!(matches!(
        read_bounded_regular(&big, MAX_DOCUMENT_BYTES, "big"),
        Err(FormatError::AdmissionExceeded(_))
    ));
    assert!(matches!(
        read_bounded_regular(tmp.path(), MAX_DOCUMENT_BYTES, "dir"),
        Err(FormatError::Invalid(_))
    ));
}

#[test]
fn sidecars_framing_dup_json_drc_exclusions_and_fp_lib_table() {
    let tmp = TempDir::new("sidecars");
    let board = tmp.path().join("board.kicad_pcb");
    fs::write(&board, format!("{})\n", minimal_board_header())).unwrap();
    let pro = tmp.path().join("board.kicad_pro");
    fs::write(
        &pro,
        r#"{"meta":{"version":3},"board":{"design_settings":{"drc_exclusions":["e1","e2"],"rules":{"min_track_width":0.2}}}}"#,
    )
    .unwrap();
    let dru = tmp.path().join("board.kicad_dru");
    fs::write(
        &dru,
        "(version 1)\n# normal comment\n(rule \"r\" (constraint clearance (min 0.2mm)))\n",
    )
    .unwrap();

    let (pro_b, dru_b) = resolve_sidecars(&board, Some(&pro)).unwrap();
    let cleared = clear_drc_exclusions(pro_b.as_deref().unwrap()).unwrap();
    let cleared_val: serde_json::Value = serde_json::from_slice(&cleared).unwrap();
    assert_eq!(
        cleared_val["board"]["design_settings"]["drc_exclusions"],
        serde_json::json!([])
    );
    assert_eq!(
        cleared_val["board"]["design_settings"]["rules"]["min_track_width"],
        serde_json::json!(0.2)
    );
    assert!(dru_b.is_some());

    // Reject ${...} anywhere in .kicad_dru (even inside comments)
    assert!(matches!(
        check_dru_framing(b"(version 1)\n# ${PROJ_VAR}\n"),
        Err(FormatError::Unsupported(_))
    ));
    assert!(matches!(
        check_dru_framing(b"(version 2)\n"),
        Err(FormatError::Unsupported(_))
    ));
    assert!(matches!(
        check_dru_framing(b"(version 1\n"),
        Err(FormatError::Invalid(_))
    ));
    assert!(matches!(
        check_pro_framing(br#"{"meta":{"version":9}}"#),
        Err(FormatError::Unsupported(_))
    ));

    // Reject duplicate JSON keys at any depth
    assert!(parse_json_object_no_dup_keys(br#"{"a":1,"b":{"x":1,"x":2}}"#).is_err());
    assert!(parse_json_object_no_dup_keys(br#"{"a":1,"b":{"x":1,"y":2}}"#).is_ok());

    // Symlink-hop sidecar shadowing check
    #[cfg(unix)]
    {
        let alias_dir = tmp.path().join("alias_dir");
        fs::create_dir_all(&alias_dir).unwrap();
        let alias_board = alias_dir.join("board.kicad_pcb");
        std::os::unix::fs::symlink(&board, &alias_board).unwrap();
        fs::write(alias_dir.join("board.kicad_pro"), b"{}").unwrap();
        assert!(matches!(
            resolve_sidecars(&alias_board, None),
            Err(FormatError::Unsupported(_))
        ));
    }

    // fp-lib-table relocation & .pretty equivalence
    let src_proj = tmp.path().join("src_proj");
    let dst_proj = tmp.path().join("dst_proj");
    fs::create_dir_all(src_proj.join("libs.pretty")).unwrap();
    fs::create_dir_all(dst_proj.join("libs.pretty")).unwrap();
    fs::write(
        src_proj.join("libs.pretty/R.kicad_mod"),
        b"(footprint \"R\")",
    )
    .unwrap();
    fs::write(
        dst_proj.join("libs.pretty/R.kicad_mod"),
        b"(footprint \"R\")",
    )
    .unwrap();
    assert!(same_library(&src_proj.join("libs.pretty"), &dst_proj.join("libs.pretty")).unwrap());
    let table_raw = b"(fp_lib_table\n  (version 7)\n  (lib (name \"Local\") (type \"KiCad\") (uri \"${KIPRJMOD}/libs.pretty\") (options \"\") (descr \"(uri fake)\"))\n)\n";
    let relocated = relocated_footprint_table(table_raw, &src_proj, None).unwrap();
    assert!(String::from_utf8_lossy(&relocated)
        .contains(&src_proj.join("libs.pretty").display().to_string()));
    assert!(equivalent_tables(table_raw, &src_proj, &relocated, &dst_proj).unwrap());
}

#[test]
fn export_convex_outline_starts_after_the_last_top_vertex() {
    let header = minimal_board_header().split("(gr_line").next().unwrap();
    for (t, expected) in [
        (1, [[40, 1], [40, 30], [0, 30], [0, 0]]),
        (-1, [[40, 30], [0, 30], [0, 0], [40, -1]]),
    ] {
        // The edges are deliberately out of order, with mixed directions.
        let board = format!(
            r#"{header}
            (gr_line (start 0 30) (end 40 30) (layer "Edge.Cuts"))
            (gr_line (start 0 0) (end 40 {t}) (layer "Edge.Cuts"))
            (gr_line (start 0 0) (end 0 30) (layer "Edge.Cuts"))
            (gr_line (start 40 30) (end 40 {t}) (layer "Edge.Cuts")))"#
        );
        let exported =
            export_snapshot_from_bytes(board.as_bytes(), None, None, ExportOptions::default())
                .unwrap();
        let outline = exported.input.board_outline.unwrap();
        assert_eq!(
            outline.polygons[0].outer,
            expected.map(|point| point.map(|v| v * 1_000_000))
        );
    }
}

#[test]
fn legacy_net_codes_use_kicad_declaration_order_and_keep_numeric_names() {
    let header = minimal_board_header().replace("20260206", "20241229");
    // "4" is the name of the first net. Bare 4 refers to the second.
    let pcb = format!(
        r#"{header}
    (net 0 "") (net 19 "4") (net 4 "GND")
    (footprint "T" (layer "F.Cu") (at 10 15) (uuid "a0000000-0100-4000-8000-000000000001")
        (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask")
            (net 19 "4") (uuid "a1000000-0100-4000-8000-000000000001")))
    (segment (start 10 15) (end 14 15) (width 0.3) (layer "F.Cu") (net 19)
        (uuid "b0000000-0100-4000-8000-000000000001"))
    (segment (start 16 21) (end 20 21) (width 0.3) (layer "F.Cu") (net 4)
        (uuid "b0000000-0100-4000-8000-000000000002")))"#
    );
    let run = |s: &str| {
        export_snapshot_from_bytes(s.as_bytes(), None, None, ExportOptions::default())
            .unwrap()
            .input
    };
    for s in [&pcb, &pcb.replace("(net 19)", r#"(net "4")"#)] {
        let req = run(s);
        assert_eq!(
            req.nets
                .iter()
                .map(|n| (n.id, n.name.as_str()))
                .collect::<Vec<_>>(),
            [(0, ""), (1, "4"), (2, "GND")]
        );
        assert_eq!(req.pads[0].net, 1);
        assert_eq!(
            req.tracks
                .iter()
                .map(|t| (t.start, t.net))
                .collect::<Vec<_>>(),
            [([10_000_000, 15_000_000], 1), ([16_000_000, 21_000_000], 2)]
        );
        let copper = parse_board_copper_snapshot(s.as_bytes()).unwrap();
        assert_eq!(copper.pads[0].net, 1);
        assert_eq!(copper.tracks[0].net, 1);
        assert_eq!(copper.tracks[1].net, 2);
    }
}

#[test]
fn legacy_net_codes_reject_ambiguous_references() {
    let header = minimal_board_header().replace("20260206", "20241229");
    let body = r#"(segment (start 10 15) (end 14 15) (width 0.3) (layer "F.Cu")
        (net 1) (uuid "b0000000-0100-4000-8000-000000000001"))"#;
    for defs in [
        r#"(net 1 "A") (net 1 "B")"#,
        r#"(net 1 "A") (net 2 "A")"#,
        r#"(net 19 "A")"#, // file code 1 is absent even though 1 is the internal code
    ] {
        let s = format!("{header}{defs}{body})");
        assert!(
            export_snapshot_from_bytes(s.as_bytes(), None, None, ExportOptions::default()).is_err()
        );
        assert!(parse_board_copper_snapshot(s.as_bytes()).is_err());
    }
}

#[test]
fn legacy_net_codes_round_trip_new_copper() {
    let header = minimal_board_header().replace("20260206", "20241229");
    let pcb = format!(
        r#"{header}
        (net 0 "") (net 19 "4") (net 4 "GND")
        (footprint "J1" (layer "F.Cu") (at 10 15) (uuid "a0000000-0100-4000-8000-000000000001")
            (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask")
                (net 19 "4") (uuid "a1000000-0100-4000-8000-000000000001")))
        (footprint "J2" (layer "F.Cu") (at 25 15) (uuid "a0000000-0100-4000-8000-000000000002")
            (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask")
                (net 19 "4") (uuid "a1000000-0100-4000-8000-000000000002"))))"#
    );
    let req = export_snapshot_from_bytes(pcb.as_bytes(), None, None, ExportOptions::default())
        .unwrap()
        .input;
    let bytes = serde_json::to_vec(&req).unwrap();
    let result = kicad_route_engine::run_with_threads(req, 1);
    assert_eq!(result.status, Status::Complete);
    assert!(!result.added_tracks.is_empty());
    assert!(result.added_tracks.iter().all(|t| t.net == 1));
    let applied = apply_edits_to_pcb_bytes(pcb.as_bytes(), &result, &bytes).unwrap();
    let saved = String::from_utf8(applied.bytes).unwrap();
    let inserted = saved.strip_prefix(pcb.strip_suffix(')').unwrap()).unwrap();
    assert_eq!(
        inserted.matches("(net 19)").count(),
        result.added_tracks.len()
    );
    let copper = parse_board_copper_snapshot(saved.as_bytes()).unwrap();
    assert!(copper.tracks.iter().all(|t| t.net == 1));

    let wrong = pcb.replace(r#"(net 19 "4") (uuid"#, r#"(net 4 "4") (uuid"#);
    assert_ne!(wrong, pcb);
    assert!(parse_board_copper_snapshot(wrong.as_bytes()).is_err());
}

#[test]
fn legacy_class_net_lists_do_not_label_unmatched_nets() {
    let board = format!(r#"{} (net 1 "VDD") (net 2 "SIG"))"#, minimal_board_header());
    let pro = br#"{"meta":{"version":3},"net_settings":{
        "meta":{"version":2},
        "classes":[{"name":"Default","clearance":0.2,"track_width":0.25,
                    "via_diameter":0.6,"via_drill":0.3},
                   {"name":"Supply","track_width":0.5,"nets":["VDD"]}]
    }}"#;
    let mut input =
        export_snapshot_from_bytes(board.as_bytes(), Some(pro), None, ExportOptions::default())
            .unwrap()
            .input;
    let classes = &input
        .board_design_settings
        .as_ref()
        .unwrap()
        .netclass_assignments;
    assert!(!classes.contains_key("SIG"));
    assert!(classes["VDD"].iter().any(|name| name == "Supply"));
    let rules = resolve_effective_rules(&mut input).unwrap();
    assert_eq!(rules.track_width_for(1, "F.Cu").unwrap(), 500_000);
    assert_eq!(rules.track_width_for(2, "F.Cu").unwrap(), 250_000);
}

#[test]
fn offset_only_drill_moves_copper_without_moving_the_anchor() {
    let source = format!(
        r#"{}
        (footprint "TP" (layer "F.Cu") (at 8 7) (uuid "a0000000-0000-4000-8000-000000000001")
            (property "Reference" "TP1" (at 0 0 0) (layer "F.SilkS"))
            (pad "1" smd rect (at 1 2 -90) (size 1 1.5) (drill (offset 0.25 0.125))
                (layers "F.Cu" "F.Mask") (net "SIG") (uuid "a0000000-0000-4000-8000-000000000002"))))"#,
        minimal_board_header()
    );
    let input = export_snapshot_from_bytes(source.as_bytes(), None, None, ExportOptions::default())
        .unwrap()
        .input;
    let pad = &input.pads[0];
    assert!(pad.drill.is_none());
    assert_eq!(pad.at, [9_000_000, 9_000_000]);
    assert_eq!(
        pad.shape,
        Shape::BoxExact {
            center_2x: [17_750_000, 18_500_000],
            half_size_2x: [1_500_000, 1_000_000],
            radius_2x: 0
        }
    );
    let invalid = source.replace("(drill (offset", "(drill 0.3 (offset");
    assert!(matches!(
        export_snapshot_from_bytes(invalid.as_bytes(), None, None, ExportOptions::default()),
        Err(FormatError::Unsupported(_))
    ));
}

#[test]
fn export_compound_netclass_keeps_inherited_default_in_lexical_order() {
    let board = format!(r#"{} (net 1 "VDD") (net 2 "SIG"))"#, minimal_board_header());
    let pro = br#"{"meta":{"version":3},"net_settings":{
        "meta":{"version":5},
        "classes":[{"name":"Default","clearance":0.2,"track_width":0.2,
                    "via_diameter":0.6,"via_drill":0.3,"priority":2147483647},
                   {"name":"Supply","track_width":0.6,"priority":0}],
        "netclass_patterns":[{"netclass":"Supply","pattern":"V*"}]
    }}"#;
    let exported =
        export_snapshot_from_bytes(board.as_bytes(), Some(pro), None, ExportOptions::default())
            .unwrap();
    let bds = exported.input.board_design_settings.unwrap();
    assert_eq!(bds.netclass_assignments["VDD"], ["Default", "Supply"]);
    assert_eq!(bds.netclass_assignments["SIG"], ["Default"]);
}

#[test]
fn explicit_unfilled_rectangle_keeps_kicad_outline_and_falls_back_for_mixed_cuts() {
    let header = minimal_board_header().split("(gr_line").next().unwrap();
    let rect = r#"(gr_rect (start 1 2) (end 21 32) (stroke (width 0.05) (type default))
        (fill no) (layer "Edge.Cuts") (uuid "20000000-0000-4000-8000-000000000002"))"#;
    let export = |body: &str| {
        export_snapshot_from_bytes(
            format!("{header}{body})").as_bytes(),
            None,
            None,
            ExportOptions::default(),
        )
    };
    let result = export(rect).unwrap();
    assert_eq!(result.input.bounds.min, [1_000_000, 2_000_000]);
    assert_eq!(result.input.bounds.max, [21_000_000, 32_000_000]);
    let outline = result.input.board_outline.unwrap();
    assert_eq!(outline.polygons.len(), 1);
    assert_eq!(
        outline.polygons[0].outer,
        [
            [21_000_000, 32_000_000],
            [1_000_000, 32_000_000],
            [1_000_000, 2_000_000],
            [21_000_000, 2_000_000],
        ]
    );
    for other in [
        format!("{rect} (gr_line (start 0 0) (end 3 7) (layer \"Edge.Cuts\"))"),
        format!("{rect} {rect}"),
        rect.replace("(fill no)", "(fill solid)"),
        rect.replace("(fill no)", "(fill no) (radius 1)"),
        rect.replace("(end 21 32)", "(end 21 2)"),
    ] {
        assert!(matches!(
            export(&other),
            Err(FormatError::Fallback(
                FallbackReason::EdgeCutsGraphicPrimitive,
                _
            ))
        ));
    }
}

#[test]
fn separate_unfilled_rectangles_are_islands_in_kicad_scan_order() {
    let header = minimal_board_header().split("(gr_line").next().unwrap();
    let export = |x| {
        let source = format!(
            r#"{header}
            (gr_rect (start {x} 3) (end 33 9) (fill no) (layer "Edge.Cuts"))
            (gr_rect (start -5 1) (end 10 9) (fill no) (layer "Edge.Cuts"))
            (gr_rect (start 0 15) (end 4 21) (fill no) (layer "Edge.Cuts")))"#
        );
        export_snapshot_from_bytes(source.as_bytes(), None, None, ExportOptions::default())
    };
    let input = export("10.000017").unwrap().input;
    assert_eq!(input.bounds.min, [-5_000_000, 1_000_000]);
    assert_eq!(input.bounds.max, [33_000_000, 21_000_000]);
    let outline = input.board_outline.unwrap();
    assert!(outline.curves.is_empty());
    assert!(outline.polygons.iter().all(|p| p.holes.is_empty()));
    let starts: Vec<_> = outline.polygons.iter().map(|p| p.outer[0]).collect();
    assert_eq!(
        starts,
        [
            [4_000_000, 21_000_000],
            [10_000_000, 9_000_000],
            [33_000_000, 9_000_000]
        ]
    );
    for x in ["9", "10", "10.000016", "10.0000165", "32.999990"] {
        assert!(matches!(export(x), Err(FormatError::Fallback(..))), "{x}");
    }
}

#[test]
fn edge_polygons_keep_the_kicad_scan_order() {
    let header = minimal_board_header().split("(gr_line").next().unwrap();
    let poly = |pts: &str| {
        format!(
            r#"(gr_poly (pts {pts}) (stroke (width 0.05) (type solid))
        (fill no) (layer "Edge.Cuts") (uuid "20000000-0000-4000-8000-000000000005"))"#
        )
    };
    let export = |body: &str| {
        export_snapshot_from_bytes(
            format!("{header}{body})").as_bytes(),
            None,
            None,
            ExportOptions::default(),
        )
    };
    // KiCad keeps a polygon even for an axis-aligned rectangle. The
    // winding and first vertex in the board file may differ.
    for pts in [
        "(xy 0 0) (xy 40 0) (xy 40 30) (xy 0 30)",
        "(xy 40 30) (xy 40 0) (xy 0 0) (xy 0 30)",
    ] {
        let input = export(&poly(pts)).unwrap().input;
        assert_eq!(input.bounds.min, [0, 0]);
        assert_eq!(input.bounds.max, [40_000_000, 30_000_000]);
        let outline = input.board_outline.unwrap();
        assert_eq!(outline.polygons.len(), 1);
        assert!(outline.polygons[0].holes.is_empty());
        assert_eq!(
            outline.polygons[0].outer,
            [
                [40_000_000, 30_000_000],
                [0, 30_000_000],
                [0, 0],
                [40_000_000, 0]
            ]
        );
    }
    let triangle = poly("(xy 1 30) (xy 0 0) (xy 7 40)");
    let input = export(&triangle).unwrap().input;
    assert_eq!(
        input.board_outline.unwrap().polygons[0].outer,
        [[7_000_000, 40_000_000], [1_000_000, 30_000_000], [0, 0]]
    );
    let sloped = poly("(xy 0 0) (xy 3 0) (xy 1 1) (xy 0 3)");
    let input = export(&sloped).unwrap().input;
    assert_eq!(
        input.board_outline.unwrap().polygons[0].outer,
        [
            [1_000_000, 1_000_000],
            [0, 3_000_000],
            [0, 0],
            [3_000_000, 0]
        ]
    );
    // Consecutive points on a parabola give strictly increasing slopes.
    let arc = (0..512)
        .map(|i| format!("(xy 0.{i:03} 0.{:06})", i * i))
        .collect::<String>();
    let ring = export(&poly(&arc)).unwrap().input.board_outline.unwrap();
    assert_eq!(ring.polygons[0].outer.len(), 512);
    for other in [
        poly(&format!("{arc}(xy 0.512 0.262144)")),
        triangle.replace("(pts", "(pts) (pts"),
        triangle.replace("(xy 1 30)", "(xy 0 0)"),
        triangle.replace("(fill no)", "(fill solid)"),
        triangle.replace("(fill no)", "(fill no) (radius 1)"),
        triangle.replace("(xy 1 30)", "(xy 1 30 20)"),
        triangle.replace("(xy 1 30)", "(arc (start 0 0)(mid 1 3)(end 7 40))"),
        triangle.replace("(xy 1 30)", "(xy 0.000001 0)"),
        triangle.replace("(xy 1 30)", "(xy 0.0000001 0)"),
        triangle.replace("(xy 1 30)", "(xy 2000000 30)"),
        format!(r#"{triangle} (gr_line (start 0 0) (end 3 7) (layer "Edge.Cuts"))"#),
        format!("{triangle} {triangle}"),
        poly("(xy 1 1) (xy 2 1) (xy 1 2) (xy 2 2)"),
        poly("(xy 1 1) (xy 2 1) (xy 3 1) (xy 3 2)"),
        // Both rings are simple. KiCad can split them when simplifying
        // the outline, even though the first one is strictly convex.
        poly("(xy 0 0) (xy 1 1) (xy 1 1.000005) (xy 0 0.000005)"),
        poly("(xy 0 0) (xy 0.000097 0.000084) (xy 0.000097 0.000097) (xy 0.000051 0.000054) (xy 0 0.000097)"),
        // Collinear corners and notches that touch or cross the opposite side.
        poly("(xy 0 0) (xy 2 0) (xy 4 0) (xy 4 4) (xy 0 4)"),
        poly("(xy 0 0) (xy 8 0) (xy 8 8) (xy 5 8) (xy 5 0) (xy 3 0) (xy 3 8) (xy 0 8)"),
        poly("(xy 0 0) (xy 8 0) (xy 8 8) (xy 5 8) (xy 5 -1) (xy 3 -1) (xy 3 8) (xy 0 8)"),
        // A star can turn the same way at every vertex.
        poly("(xy 2 0) (xy 4 5) (xy 0 2) (xy 5 2) (xy 0 5)"),
    ] {
        assert!(
            matches!(
                export(&other),
                Err(FormatError::Fallback(
                    FallbackReason::ComplexEdgeCutsOutline,
                    _
                ))
            ),
            "{other}"
        );
    }
}

#[test]
fn notched_polygon_and_lines_start_after_the_leftmost_top_span() {
    let header = minimal_board_header().split("(gr_line").next().unwrap();
    // A notch divides the top scan line into two spans. KiCad starts
    // at the vertex following the left span, even when the right span
    // appears first in the file.
    let notch = [
        [3_i64, 2],
        [7, 2],
        [7, 0],
        [10, 0],
        [10, 10],
        [-1, 10],
        [-1, 0],
        [3, 0],
    ];
    let expected = notch.map(|[x, y]| [x * 1_000_000, y * 1_000_000]);
    let mut order = notch;
    for _ in 0..2 {
        for _ in 0..order.len() {
            let pts = order
                .iter()
                .map(|[x, y]| format!("(xy {x} {y})"))
                .collect::<String>();
            let polygon = format!(
                r#"(gr_poly (pts {pts}) (stroke (width 0.05) (type solid))
                   (fill no) (layer "Edge.Cuts") (uuid "20000000-0000-4000-8000-000000000005"))"#
            );
            let lines = order
                .iter()
                .zip(order.iter().cycle().skip(1))
                .map(|([x, y], [u, v])| {
                    format!(r#"(gr_line (start {x} {y}) (end {u} {v}) (layer "Edge.Cuts"))"#)
                })
                .collect::<String>();
            for drawing in [polygon, lines] {
                let input = export_snapshot_from_bytes(
                    format!("{header}{drawing})").as_bytes(),
                    None,
                    None,
                    ExportOptions::default(),
                )
                .unwrap()
                .input;
                assert_eq!(input.bounds.min, [-1_000_000, 0]);
                assert_eq!(input.bounds.max, [10_000_000, 10_000_000]);
                assert_eq!(input.board_outline.unwrap().polygons[0].outer, expected);
            }
            order.rotate_left(1);
        }
        order.reverse();
    }
}

#[test]
fn copper_and_mask_text_outside_the_verified_format_still_need_pcbnew() {
    let header = minimal_board_header().replace("20260206", "20251028");
    for item in [
        r#"(gr_text "A" (at 1 2 90) (layer "F.Mask")
            (uuid "12000000-0000-4000-8000-000000000001")
            (effects (font (size 1 1.2) (thickness 0.1)) (justify mirror)))"#,
        r#"(footprint "Test" (layer "F.Cu") (at 10 20 90)
            (uuid "12000000-0000-4000-8000-000000000002")
            (fp_text user "A" (at 1 2 90) (layer "B.Cu")
                (uuid "12000000-0000-4000-8000-000000000001")
                (effects (font (size 1 1.2) (thickness 0.1)) (justify mirror))))"#,
    ] {
        let pcb = format!("{header}{item})");
        assert!(matches!(
            export_snapshot_from_bytes(pcb.as_bytes(), None, None, ExportOptions::default()),
            Err(FormatError::Fallback(FallbackReason::CopperOrMaskText, _))
        ));
    }
}

#[test]
fn mask_polygon_start_depends_on_fill_and_the_top_scan_line() {
    use kicad_route_engine::model::GraphicShape;
    for (points, start) in [
        (vec![[0, 2], [3, 1], [6, 3], [9, 1], [10, 5], [1, 9]], 4),
        (
            vec![
                [0, 0],
                [3, 0],
                [3, 2],
                [7, 2],
                [7, 0],
                [10, 0],
                [10, 10],
                [0, 10],
            ],
            2,
        ),
    ] {
        let pts = points
            .iter()
            .map(|[x, y]| format!("(xy {x} {y})"))
            .collect::<Vec<_>>()
            .join(" ");
        for fill in ["yes", "no"] {
            let board = format!(
                r#"{} (gr_poly (pts {pts}) (stroke (width 0.08) (type solid))
                (fill {fill}) (layer "F.Mask") (uuid "12000000-0000-4000-8000-000000000001")))"#,
                minimal_board_header()
            );
            let result =
                export_snapshot_from_bytes(board.as_bytes(), None, None, ExportOptions::default())
                    .unwrap();
            let GraphicShape::Polygon { outer, .. } = &result.input.mask_apertures[0].shape else {
                panic!("expected a mask polygon");
            };
            let mut expected: Vec<Point> =
                points.iter().map(|p| p.map(|x| x * 1_000_000)).collect();
            if fill == "yes" {
                expected.rotate_left(start);
            }
            assert_eq!(outer, &expected);
        }
    }
}

#[test]
fn tangent_arcs_on_a_notched_outline_match_kicad() {
    // One convex corner and two concave arcs, with unequal radii,
    // shuffled primitives and a mixture of forward and reverse edges.
    let mut board = minimal_board_header()
        .split("(gr_line")
        .next()
        .unwrap()
        .to_owned();
    for (i, shape) in [
        "gr_arc (start 11 10) (mid 10.292893 10.292893) (end 10 11)",
        "gr_line (start 50 10) (end 30 10)",
        "gr_line (start 20 10) (end 20 18)",
        "gr_arc (start 20 18) (mid 20.585786 19.414214) (end 22 20)",
        "gr_line (start 10 11) (end 10 40)",
        "gr_line (start 50 10) (end 50 40)",
        "gr_line (start 22 20) (end 28 20)",
        "gr_arc (start 30 18) (mid 29.414214 19.414214) (end 28 20)",
        "gr_line (start 50 40) (end 10 40)",
        "gr_line (start 20 10) (end 11 10)",
        "gr_line (start 30 10) (end 30 18)",
    ]
    .iter()
    .enumerate()
    {
        board.push_str(&format!(r#"({shape} (stroke (width 0.1) (type solid)) (layer "Edge.Cuts") (uuid "10000000-0000-4000-8000-{i:012}"))"#));
    }
    board.push(')');
    let export = |board: &str, error: &str| {
        let pro =
            format!(r#"{{"board":{{"design_settings":{{"rules":{{"max_error":{error}}}}}}}}}"#);
        export_snapshot_from_bytes(
            board.as_bytes(),
            Some(pro.as_bytes()),
            None,
            ExportOptions::default(),
        )
    };
    // KiCad 10.0.9 GetBoardPolygonOutlines, including the contour start.
    for (error, len, digest) in [
        (
            "0.005",
            41,
            "ac93be5f222c0597f94ded4234c26e0ce0b8e2845e5c0a78ed5946407196b915",
        ),
        (
            "0.002",
            59,
            "05bd94d56c95acfc925264773fe322f2c7746d7ad1c4a0af4094fda5c356fbbf",
        ),
        (
            "0.001",
            79,
            "eeda57b4c60b4862530dbce277314286a3c53cf6e3b2bdca36a98bf783b69923",
        ),
    ] {
        let outline = export(&board, error).unwrap().input.board_outline.unwrap();
        assert_eq!(
            outline.curves,
            [
                OutlineCurve::Arc {
                    start: [10_000_000, 11_000_000],
                    mid: [10_292_893, 10_292_893],
                    end: [11_000_000, 10_000_000],
                },
                OutlineCurve::Arc {
                    start: [20_000_000, 18_000_000],
                    mid: [20_585_786, 19_414_214],
                    end: [22_000_000, 20_000_000],
                },
                OutlineCurve::Arc {
                    start: [28_000_000, 20_000_000],
                    mid: [29_414_214, 19_414_214],
                    end: [30_000_000, 18_000_000],
                },
            ]
        );
        let outer = &outline.polygons[0].outer;
        assert_eq!(outer.len(), len);
        assert_eq!(sha256_hex(&serde_json::to_vec(outer).unwrap()), digest);
    }
    for other in [
        // Wrong tangent, perturbed midpoint, open chain and a second loop.
        board.replace("20 10", "19 10"),
        board.replace("20.585786", "20.585780"),
        board.replacen("end 30 10", "end 29 10", 1),
        format!(
            r#"{} (gr_line (start 13 30) (end 14 30) (layer "Edge.Cuts"))
          (gr_line (start 14 30) (end 14 31) (layer "Edge.Cuts"))
          (gr_line (start 14 31) (end 13 30) (layer "Edge.Cuts")))"#,
            &board[..board.len() - 1]
        ),
    ] {
        assert!(matches!(
            export(&other, "0.005"),
            Err(FormatError::Fallback(
                FallbackReason::ComplexEdgeCutsOutline,
                _
            ))
        ));
    }
}

#[test]
fn semicircular_slots_round_absolute_axis_ties_before_centering() {
    let header = minimal_board_header().split("(gr_line").next().unwrap();
    let drawings = r#"
        (gr_line (start 10 10) (end 18.5 10) (layer "Edge.Cuts"))
        (gr_line (start 18.5 10) (end 18.5 11) (layer "Edge.Cuts"))
        (gr_arc (start 21.5 11) (mid 20 12.5) (end 18.5 11) (layer "Edge.Cuts"))
        (gr_line (start 21.5 11) (end 21.5 10) (layer "Edge.Cuts"))
        (gr_line (start 21.5 10) (end 30 10) (layer "Edge.Cuts"))
        (gr_line (start 30 10) (end 30 30) (layer "Edge.Cuts"))
        (gr_line (start 21.5 30) (end 30 30) (layer "Edge.Cuts"))
        (gr_line (start 21.5 30) (end 21.5 29) (layer "Edge.Cuts"))
        (gr_arc (start 21.5 29) (mid 20 27.5) (end 18.5 29) (layer "Edge.Cuts"))
        (gr_line (start 18.5 29) (end 18.5 30) (layer "Edge.Cuts"))
        (gr_line (start 10 30) (end 18.5 30) (layer "Edge.Cuts"))
        (gr_line (start 10 30) (end 10 10) (layer "Edge.Cuts"))"#;
    let export = |shapes: &str| {
        export_snapshot_from_bytes(
            format!("{header}{shapes})").as_bytes(),
            None,
            None,
            ExportOptions::default(),
        )
    };
    let outline = export(drawings).unwrap().input.board_outline.unwrap();
    assert_eq!(outline.curves.len(), 2);
    let ring = &outline.polygons[0].outer;
    // Both samples are exactly at .5 nm, on opposite sides of the center.
    assert!(ring.contains(&[20_000_000, 12_502_571]));
    assert!(ring.contains(&[20_000_000, 27_497_430]));
    // Compact JSON of all KiCad 10.0.9 GetBoardPolygonOutlines vertices.
    assert_eq!(
        sha256_hex(&serde_json::to_vec(&outline.polygons).unwrap()),
        "edd4415839d081a48de4060b055e8d354562758f6d81a58826d91002ce94973d"
    );
    for malformed in [
        drawings.replace("20 12.5", "20 9.5"),
        drawings.replace("20 12.5", "20 12.500001"),
        drawings.replace("20 12.5", "20 12.5000001"),
        drawings.replace("21.5 11", "21.5 11.001"),
        drawings.replace("18.5 10", "18.4 10"),
        drawings.replace("gr_line (start 10 30)", "gr_line (start 10 31)"),
    ] {
        assert!(matches!(export(&malformed), Err(FormatError::Fallback(..))));
    }
}

fn signed_rounded_board(variant: u8) -> String {
    let mut parts = [
        "gr_line (start -10 -4) (end 6 -4)",
        "gr_arc (start 6.000001 -4.000001) (mid 7.414214 -3.414214) (end 8 -2)",
        "gr_line (start 8 -2) (end 8 14)",
        "gr_arc (start 8 14) (mid 7.414214 15.414214) (end 6.000001 15.999999)",
        "gr_line (start 6 16) (end -10 16)",
        "gr_arc (start -10 16) (mid -11.414214 15.414214) (end -11.999999 14.000001)",
        "gr_line (start -12 14) (end -12 -2)",
        "gr_arc (start -12 -2) (mid -11.414214 -3.414214) (end -10 -4)",
    ];
    match variant {
        0 => (),
        1 => parts[0] = "gr_line (start 6 -4) (end -10 -4)",
        2 => parts.rotate_left(1),
        3 => parts.rotate_right(1),
        4 => parts[7] = "gr_arc (start -10 -4) (mid -11.414214 -3.414214) (end -12 -2)",
        5 => parts[1] = "gr_arc (start 6.000002 -4.000001) (mid 7.414214 -3.414214) (end 8 -2)",
        6 => parts[3] = "gr_arc (start 8 14) (mid 7.414214 15.414218) (end 6.000001 15.999999)",
        7 => parts[6] = "gr_line (start -12 14.000001) (end -12 -2)",
        8 => parts[5] = parts[3],
        9 | 10 => {
            // The nominal quarter turn is just on a side-count boundary.
            parts[7] =
                "gr_arc (start -12.000001 -2.000001) (mid -11.414214 -3.414214) (end -10 -4)";
            if variant == 9 {
                parts[0] = "gr_line (start 6 -4) (end -10 -4)";
            } else {
                parts.rotate_right(1);
            }
        }
        _ => unreachable!(),
    }
    let mut board = minimal_board_header()
        .split("(gr_line")
        .next()
        .unwrap()
        .to_owned();
    for (i, drawing) in parts.iter().enumerate() {
        board.push_str(&format!(r#"({drawing} (stroke (width 0.05) (type solid)) (layer "Edge.Cuts") (uuid "11000000-0000-4000-8000-{i:012}"))"#));
    }
    board.push(')');
    board
}

#[test]
fn signed_arc_joins_match_kicad_in_both_traversal_directions() {
    // KiCad 10.0.9 GetBoardPolygonOutlines. Both the seed and the first
    // line direction can change which endpoints move before interpolation.
    for (variant, error, vertices, expected) in [
        (
            0,
            "0.005",
            52,
            "f6b97a73992712a3454299f27420f43b94a69d2685ceb54831615a96de266b60",
        ),
        (
            1,
            "0.005",
            52,
            "0ce93366390149b5ff69b6418b87578a847602a573e625dc79e8807aa9eba197",
        ),
        (
            2,
            "0.005",
            52,
            "db92645c420643c0290f2debfa7011a50e9fc631b34be548b62bcacb12b930ad",
        ),
        (
            3,
            "0.005",
            52,
            "f6b97a73992712a3454299f27420f43b94a69d2685ceb54831615a96de266b60",
        ),
        (
            0,
            "0.01",
            40,
            "83a9b5ab2a6a19686dec04ed08231267eecba72f775c7dcc2f370ffb349894b1",
        ),
        (
            1,
            "0.01",
            40,
            "f3260bfa89deb8ca9a290803afcff09210d7d2a862690200f2b0e3325555f8c4",
        ),
        (
            2,
            "0.01",
            40,
            "cd30096549e09383b07a593627b1d6b41e449554626fa83ec58473709af92edb",
        ),
        (
            3,
            "0.01",
            40,
            "83a9b5ab2a6a19686dec04ed08231267eecba72f775c7dcc2f370ffb349894b1",
        ),
    ] {
        let project =
            format!(r#"{{"board":{{"design_settings":{{"rules":{{"max_error":{error}}}}}}}}}"#);
        let snapshot = export_snapshot_from_bytes(
            signed_rounded_board(variant).as_bytes(),
            Some(project.as_bytes()),
            None,
            ExportOptions::default(),
        )
        .unwrap();
        let outline = snapshot.input.board_outline.unwrap();
        let ring = &outline.polygons[0].outer;
        assert_eq!(ring.len(), vertices);
        assert_eq!(sha256_hex(&serde_json::to_vec(ring).unwrap()), expected);
        // Clearance uses the original source curve, including its 1 nm offset.
        assert_eq!(outline.curves.len(), 4);
        assert!(outline.curves.contains(&OutlineCurve::Arc {
            start: [6_000_001, -4_000_001],
            mid: [7_414_214, -3_414_214],
            end: [8_000_000, -2_000_000],
        }));
    }
}

#[test]
fn ambiguous_signed_joins_defer_to_the_native_reader() {
    let pro = br#"{"board":{"design_settings":{"rules":{"max_error":0.005}}}}"#;
    // A reversed arc, a larger gap, a displaced midpoint, unequal corner
    // offsets, a duplicate and ambiguous side counts need the native reader.
    for variant in 4..=10 {
        assert!(
            matches!(
                export_snapshot_from_bytes(
                    signed_rounded_board(variant).as_bytes(),
                    Some(pro),
                    None,
                    ExportOptions::default()
                ),
                Err(FormatError::Fallback(..))
            ),
            "unexpected export for variant {variant}"
        );
    }
}

fn rounded_board_with_top(top: &[&str]) -> String {
    let header = minimal_board_header().split("(gr_line").next().unwrap();
    // The bottom-right and top-left arcs and two sides run in reverse.
    let drawings = [
        "gr_arc (start 49 40) (mid 49.707107 39.707107) (end 50 39)",
        "gr_arc (start 49 10) (mid 49.707107 10.292893) (end 50 11)",
        "gr_line (start 50 11) (end 50 39)",
        "gr_line (start 11 40) (end 49 40)",
        "gr_arc (start 11 10) (mid 10.292893 10.292893) (end 10 11)",
        "gr_line (start 10 39) (end 10 11)",
        "gr_arc (start 11 40) (mid 10.292893 39.707107) (end 10 39)",
    ];
    let mut board = header.to_owned();
    for (i, shape) in drawings.iter().chain(top).enumerate() {
        board.push_str(&format!(r#"({shape} (stroke (width 0.1) (type solid)) (layer "Edge.Cuts") (uuid "10000000-0000-4000-8000-{i:012}"))"#));
    }
    board.push(')');
    board
}

#[test]
fn rounded_split_edges_and_circular_holes_match_kicad() {
    let read = |extra: &[&str]| {
        export_snapshot_from_bytes(
            rounded_board_with_top(extra).as_bytes(),
            Some(br#"{"board":{"design_settings":{"rules":{"max_error":0.005}}}}"#),
            None,
            ExportOptions::default(),
        )
        .map(|result| result.input.board_outline.unwrap())
    };
    // KiCad 10.0.9 GetBoardPolygonOutlines, including the starting
    // vertex and every collinear point in the closed contour.
    let split = read(&[
        "gr_line (start 25.25 10) (end 11 10)",
        "gr_line (start 25.25 10) (end 49 10)",
    ])
    .unwrap();
    assert_eq!(
        sha256_hex(&serde_json::to_vec(&split.polygons[0].outer).unwrap()),
        "bea7261e4bee9c77096fc31d22e001089164504c45d98c6376abb786f69718d9"
    );
    let notch = [
        "gr_line (start 11 10) (end 20 10)",
        "gr_line (start 20 10) (end 20 14)",
        "gr_line (start 20 14) (end 25 14)",
        "gr_line (start 25 14) (end 25 10)",
        "gr_line (start 25 10) (end 49 10)",
    ];
    let with_holes = |extra: &[&str]| read(&[&notch[..], extra].concat());
    let outline = with_holes(&[
        "gr_circle (center 31 32) (end 31.55 32) (fill no)",
        "gr_circle (center 18.7 32) (end 19.25 32) (fill no)",
        "gr_circle (center 36 20) (end 36.65 20) (fill no)",
    ])
    .unwrap();
    assert_eq!(outline.curves.len(), 7);
    assert_eq!(
        sha256_hex(&serde_json::to_vec(&outline.polygons[0].outer).unwrap()),
        "405da9531db40ee458d02a621d7dd040c8584594bc4326f9517538bfd4834d39"
    );
    assert_eq!(
        sha256_hex(&serde_json::to_vec(&outline.polygons[0].holes).unwrap()),
        "09efb5348abe5d4b9a4e72cc787a56bd912376ec7cf1d80b8ba56083eb215c2d"
    );
    // The first circle lies wholly inside the notch. The remaining ones
    // touch the notch, cross a rounded corner or touch the outer side.
    for hole in [
        "gr_circle (center 22 12) (end 22.5 12) (fill no)",
        "gr_circle (center 19 12) (end 20 12) (fill no)",
        "gr_circle (center 10.6 10.6) (end 11.15 10.6) (fill no)",
        "gr_circle (center 11 22) (end 12 22) (fill no)",
    ] {
        assert!(matches!(
            with_holes(&[hole]),
            Err(FormatError::Fallback(..))
        ));
    }
    assert!(matches!(
        read(&[
            "gr_line (start 11 10) (end 30 10)",
            "gr_line (start 30 10) (end 23 10)",
            "gr_line (start 23 10) (end 49 10)",
        ]),
        Err(FormatError::Fallback(..))
    ));
}

#[test]
fn rounded_rectangle_matches_kicad_at_multiple_project_tolerances() {
    let header = minimal_board_header().split("(gr_line").next().unwrap();
    let board = rounded_board_with_top(&["gr_line (start 49 10) (end 11 10)"]);
    let export = |source: &str, error: &str| {
        let pro =
            format!(r#"{{"board":{{"design_settings":{{"rules":{{"max_error":{error}}}}}}}}}"#);
        export_snapshot_from_bytes(
            source.as_bytes(),
            Some(pro.as_bytes()),
            None,
            ExportOptions::default(),
        )
    };
    // Hash the compact JSON of the complete ring from KiCad 10.0.9's
    // GetBoardPolygonOutlines, including its start vertex and winding.
    for (error, vertices, expected) in [
        (
            "0.005",
            40,
            "d7f02c9d0c79d3d681a9ab53e6cb89d3d99870da901678d445b1afadee851817",
        ),
        (
            "0.001",
            80,
            "4551b6815568e9dee1dfbb1a68aa61a4932f491be83bbf70d3d6f20c439a9a98",
        ),
        (
            "0.008",
            32,
            "58a296927ac9e086a8a7314f950b7352f6ce29466d91aabb6fd3783587b4810a",
        ),
    ] {
        let input = export(&board, error).unwrap().input;
        let outline = input.board_outline.unwrap();
        let ring = &outline.polygons[0].outer;
        assert_eq!(ring.len(), vertices);
        assert_eq!(sha256_hex(&serde_json::to_vec(ring).unwrap()), expected);
    }
    // Rounded 6 mm windows, with one tied scan line. File order and
    // winding differ from the contours returned by GetBoardPolygonOutlines.
    let window = |x: i32, y: i32| {
        let (a, b, c, d, e, f) = (x + 1, x + 5, x + 6, y + 1, y + 5, y + 6);
        format!(
            r#"
        (gr_line (start {a} {y}) (end {b} {y}) (layer "Edge.Cuts"))
        (gr_arc (start {a} {y}) (mid {x}.292893 {y}.292893) (end {x} {d}) (layer "Edge.Cuts"))
        (gr_line (start {x} {d}) (end {x} {e}) (layer "Edge.Cuts"))
        (gr_arc (start {x} {e}) (mid {x}.292893 {e}.707107) (end {a} {f}) (layer "Edge.Cuts"))
        (gr_line (start {b} {f}) (end {a} {f}) (layer "Edge.Cuts"))
        (gr_arc (start {b} {f}) (mid {b}.707107 {e}.707107) (end {c} {e}) (layer "Edge.Cuts"))
        (gr_line (start {c} {e}) (end {c} {d}) (layer "Edge.Cuts"))
        (gr_arc (start {c} {d}) (mid {b}.707107 {y}.292893) (end {b} {y}) (layer "Edge.Cuts"))"#
        )
    };
    let inside = |body: String| {
        export(
            &format!("{}{body})", board.strip_suffix(')').unwrap()),
            "0.005",
        )
    };
    let windows = window(32, 16) + &window(13, 16) + &window(20, 29);
    let outline = inside(windows).unwrap().input.board_outline.unwrap();
    assert_eq!(outline.curves.len(), 16);
    assert_eq!(outline.polygons[0].holes.len(), 3);
    assert_eq!(
        sha256_hex(&serde_json::to_vec(&outline.polygons).unwrap()),
        "b8f621987539bd411c86c5a0699cf655588d07ae5522c2e0cc6a479ea347391e"
    );
    for invalid in [
        window(11, 16),
        window(45, 16),
        window(55, 16),
        window(24, 16) + &window(25, 17),
        window(20, 16) + &window(26, 16),
    ] {
        assert!(matches!(inside(invalid), Err(FormatError::Fallback(..))));
    }
    // A shape generator that truncates absolute coordinates shifts the two
    // negative diagonals. Check a native 3 mm radius ring in shuffled order.
    let mut truncated = header.to_owned();
    for (i, shape) in [
        "gr_line (start 47 10) (end 13 10)",
        "gr_arc (start 50 13) (mid 49.121320 10.878679) (end 47 10)",
        "gr_arc (start 10 37) (mid 10.878679 39.121320) (end 13 40)",
        "gr_line (start 50 13) (end 50 37)",
        "gr_line (start 13 40) (end 47 40)",
        "gr_arc (start 47 40) (mid 49.121320 39.121320) (end 50 37)",
        "gr_line (start 10 13) (end 10 37)",
        "gr_arc (start 10 13) (mid 10.878679 10.878679) (end 13 10)",
    ]
    .iter()
    .enumerate()
    {
        truncated.push_str(&format!(r#"({shape} (stroke (width 0.1) (type solid)) (layer "Edge.Cuts") (uuid "20000000-0000-4000-8000-{i:012}"))"#));
    }
    truncated.push(')');
    for (error, expected) in [
        (
            "0.005",
            "105cf9facc24473fd3db50b5a1bedda9322bda0f782152d1496ae8d6874c3c97",
        ),
        (
            "0.001",
            "5a813652329937a705031159c1bcf35827621db3f53636df311b9a719569ac87",
        ),
        (
            "0.008",
            "2e96c059798b2af2f869e7812ccbeb4da2f38510471cb8b52e11cacda35503d1",
        ),
    ] {
        let outline = export(&truncated, error)
            .unwrap()
            .input
            .board_outline
            .unwrap();
        // KiCad 10.0.9 GetArcMid keeps the upper-left control point as
        // drawn. The other arcs run backwards, so KiCad swaps their ends
        // and recalculates the midpoints used for edge clearance.
        let arc = |start, mid, end| OutlineCurve::Arc { start, mid, end };
        assert_eq!(
            outline.curves,
            [
                arc(
                    [10_000_000, 13_000_000],
                    [10_878_679, 10_878_679],
                    [13_000_000, 10_000_000]
                ),
                arc(
                    [10_000_000, 37_000_000],
                    [10_878_680, 39_121_320],
                    [13_000_000, 40_000_000]
                ),
                arc(
                    [47_000_000, 10_000_000],
                    [49_121_320, 10_878_680],
                    [50_000_000, 13_000_000]
                ),
                arc(
                    [47_000_000, 40_000_000],
                    [49_121_320, 39_121_320],
                    [50_000_000, 37_000_000]
                ),
            ]
        );
        let ring = &outline.polygons[0].outer;
        assert_eq!(sha256_hex(&serde_json::to_vec(ring).unwrap()), expected);
    }
    // Reverse only the upper-left drawing. Both of its midpoint
    // coordinates change even though the outline vertices are identical.
    let flipped = truncated.replace(
        "(start 10 13) (mid 10.878679 10.878679) (end 13 10)",
        "(start 13 10) (mid 10.878679 10.878679) (end 10 13)",
    );
    let outline = export(&flipped, "0.005")
        .unwrap()
        .input
        .board_outline
        .unwrap();
    assert_eq!(
        outline.curves[0],
        OutlineCurve::Arc {
            start: [10_000_000, 13_000_000],
            mid: [10_878_680, 10_878_680],
            end: [13_000_000, 10_000_000],
        }
    );
    assert_eq!(
        outline.polygons,
        export(&truncated, "0.005")
            .unwrap()
            .input
            .board_outline
            .unwrap()
            .polygons
    );
    for other in [
        // Mixing midpoint conventions or exceeding the snap tolerance
        // must leave the polygon construction to pcbnew.
        truncated.replacen("10.878679", "10.878680", 1),
        board
            .replace("49.707107", "49.707106")
            .replace("39.707107", "39.707106"),
        board.replacen("49.707107", "49.707108", 1),
        board.replacen("50 11", "50.000001 11", 1),
        board.replacen("10 39", "10 38", 1),
        board.replace("10 11", "10 11.000001"),
        board.replacen("gr_arc", "gr_circle", 1),
    ] {
        assert!(matches!(
            export(&other, "0.005"),
            Err(FormatError::Fallback(
                FallbackReason::ComplexEdgeCutsOutline,
                _
            ))
        ));
    }
    assert!(matches!(
        export(&board, "0.2"),
        Err(FormatError::Fallback(
            FallbackReason::ComplexEdgeCutsOutline,
            _
        ))
    ));
}

#[test]
fn footprint_windows_keep_the_transformed_corners_and_winding() {
    let window = r#"(footprint "opening" (layer "B.Cu") (at 29 24 90)
        (fp_rect (start -3 -1) (end 5 2) (fill no) (layer "Edge.Cuts")))"#;
    let top = "gr_line (start 11 10) (end 49 10)";
    let rounded = rounded_board_with_top(&[top]);
    let rect = minimal_board_header();
    for outer in [rect, rounded.strip_suffix(')').unwrap()] {
        for version in ["20241229", "20260206"] {
            // List the right opening first. Both finish on the same scan line.
            let left = window
                .replace("29 24 90", "19 24 -270")
                .replace("B.Cu", "F.Cu");
            let board = format!("{outer}{window}{left})").replace("20260206", version);
            let root = parse_single_root(&board, false).unwrap();
            kicad_route_engine::kicad_format::export::precheck_board(
                &root,
                ExportOptions::default(),
            )
            .unwrap();
            let input =
                export_snapshot_from_bytes(board.as_bytes(), None, None, ExportOptions::default())
                    .expect("orthogonal footprint opening inside a simple perimeter")
                    .input;
            let shape = input.board_outline.unwrap();
            assert_eq!(shape.polygons.len(), 1);
            assert_eq!(
                shape.polygons[0].holes,
                [
                    vec![
                        [18_000_000, 27_000_000],
                        [21_000_000, 27_000_000],
                        [21_000_000, 19_000_000],
                        [18_000_000, 19_000_000],
                    ],
                    vec![
                        [28_000_000, 27_000_000],
                        [31_000_000, 27_000_000],
                        [31_000_000, 19_000_000],
                        [28_000_000, 19_000_000],
                    ]
                ]
            );
            assert_eq!(shape.curves.len(), if outer == rect { 0 } else { 4 });
        }
    }
}

#[test]
fn ambiguous_footprint_windows_require_the_native_reader() {
    let window = r#"(footprint "opening" (layer "F.Cu") (at 20 15 0)
        (fp_rect (start -3 -1) (end 5 2) (fill no) (layer "Edge.Cuts")))"#;
    let reject = |board: &str| {
        assert!(
            matches!(
                export_snapshot_from_bytes(board.as_bytes(), None, None, ExportOptions::default()),
                Err(FormatError::Fallback(FallbackReason::FootprintEdgeCuts, _))
            ),
            "{board}"
        );
    };
    let rounded = rounded_board_with_top(&["gr_line (start 11 10) (end 49 10)"]);
    let inset = window.replace("20 15 0", "14.01 24 0");
    reject(&format!("{}{inset})", rounded.strip_suffix(')').unwrap()));
    reject(&format!(
        "{}{window})",
        minimal_board_header().replace("20260206", "20240108")
    ));
    reject(&format!(
        r#"{}{window}(gr_circle (center 33 20) (end 34 20) (fill no) (layer "Edge.Cuts")))"#,
        minimal_board_header()
    ));
    for content in [
        window.replace("20 15 0", "20 15 45"),
        window.replace("20 15 0", "20 15 90.000001"),
        window.replace("20 15 0", "3 15"),
        window.replace("20 15 0", "3.001 15"),
        window.replace("20 15 0", "0 0"),
        window.replace("20 15 0", "50 50"),
        window.replace("20 15 0", "20.0000005 15 0"),
        window.replace("(at 20 15 0)", ""),
        window.replace("fill no", "fill yes"),
        window.replace("end 5 2", "end -3 2"),
        window.replace("end 5 2", "end 5 2) (radius 0.2"),
        window.replace("end 5 2", "end 5 2) (end 6 2"),
        format!("{window}{window}"),
        format!("{window}{}", window.replace("20 15 0", "28 15 0")),
    ] {
        reject(&format!("{}{content})", minimal_board_header()));
    }
}

#[test]
fn rectangular_cutouts_preserve_kicad_scan_order_and_winding() {
    let header = minimal_board_header().split("(gr_line").next().unwrap();
    let outer = r#"(gr_rect (start 0 0) (end 40 30) (fill no) (layer "Edge.Cuts"))"#;
    let slot = r#"(gr_rect (start 2 1) (end 6 9) (fill no) (layer "Edge.Cuts"))"#;
    let lines = r#"
        (gr_line (start 2 1) (end 6 1) (layer "Edge.Cuts"))
        (gr_line (start 2 9) (end 2 1) (layer "Edge.Cuts"))
        (gr_line (start 6 9) (end 2 9) (layer "Edge.Cuts"))
        (gr_line (start 6 1) (end 6 9) (layer "Edge.Cuts"))"#;
    let export = |body: &str| {
        export_snapshot_from_bytes(
            format!("{header}{body})").as_bytes(),
            Some(br#"{"board":{"design_settings":{"rules":{"max_error":0.005}}}}"#),
            None,
            ExportOptions::default(),
        )
    };
    // KiCad 10.0.9 GetBoardPolygonOutlines for two rectangles tied at y=9
    // and a circle whose polygon ends just short of its nominal maximum.
    let extra = r#"
        (gr_circle (center 12 7) (end 14 7) (fill no) (layer "Edge.Cuts"))
        (gr_rect (start 20 3) (end 28 9) (fill no) (layer "Edge.Cuts"))"#;
    for (perimeter, first) in [
        (outer, slot),
        (minimal_board_header().strip_prefix(header).unwrap(), slot),
        (outer, lines),
    ] {
        let input = export(&format!("{extra}{perimeter}{first}")).unwrap().input;
        assert_eq!(input.bounds.min, [0, 0]);
        assert_eq!(input.bounds.max, [40_000_000, 30_000_000]);
        let mut outline = input.board_outline.unwrap();
        assert_eq!(outline.polygons[0].holes.len(), 3);
        // Keep the original KiCad polygon digest as a separate invariant.
        assert_eq!(
            std::mem::take(&mut outline.curves),
            [OutlineCurve::Circle {
                center: [12_000_000, 7_000_000],
                radius_nm: 2_000_000,
            }]
        );
        assert_eq!(
            sha256_hex(&serde_json::to_vec(&outline).unwrap()),
            "1fa73b81ae2a5ce5d82306b474affa78d61154cf95cc2173077f5d424e55d316"
        );
    }
    for shape in [
        slot,
        r#"(gr_rect (start 3 2) (end 4 3) (fill no) (layer "Edge.Cuts"))"#,
        r#"(gr_rect (start 5 6) (end 10 10) (fill no) (layer "Edge.Cuts"))"#,
        r#"(gr_rect (start 6 1) (end 9 8) (fill no) (layer "Edge.Cuts"))"#,
        r#"(gr_rect (start 6.000016 1) (end 9 8) (fill no) (layer "Edge.Cuts"))"#,
        r#"(gr_rect (start 0 10) (end 1 12) (fill no) (layer "Edge.Cuts"))"#,
        r#"(gr_rect (start 41 4) (end 42 5) (fill no) (layer "Edge.Cuts"))"#,
        r#"(gr_rect (start 11 1) (end 11 4) (fill no) (layer "Edge.Cuts"))"#,
        r#"(gr_rect (start 11 1) (end 12 4) (fill yes) (layer "Edge.Cuts"))"#,
        r#"(gr_circle (center 7 2) (end 8 2) (fill no) (layer "Edge.Cuts"))"#,
    ] {
        assert!(
            matches!(
                export(&format!("{outer}{slot}{shape}")),
                Err(FormatError::Fallback(..))
            ),
            "{shape}"
        );
    }

    // A nearby unused rectangle can be chained to the four line segments
    // in KiCad, depending on the order. Leave the tolerance boundary to it.
    let adjacent = |x: &str| {
        export(&format!(
            r#"{outer}{lines}(gr_rect (start {x} 9) (end 10 15) (fill no) (layer "Edge.Cuts"))"#
        ))
    };
    for x in ["6.001", "6.009999", "6.01"] {
        assert!(matches!(adjacent(x), Err(FormatError::Fallback(..))), "{x}");
    }
    assert_eq!(
        adjacent("6.010001")
            .unwrap()
            .input
            .board_outline
            .unwrap()
            .polygons[0]
            .holes
            .len(),
        2
    );
}

#[test]
fn circular_cutouts_keep_kicad_winding_order_and_rounding() {
    let header = minimal_board_header().split("(gr_line").next().unwrap();
    let rect = r#"(gr_rect (start 0 0) (end 40 30) (fill no) (layer "Edge.Cuts"))"#;
    let cutouts = r#"
        (gr_circle (center 32 22) (end 33.5 22) (fill no) (layer "Edge.Cuts"))
        (gr_circle (center 10 5) (end 10 7) (fill no) (layer "Edge.Cuts"))
        (gr_circle (center 8 22) (end 6.5 22) (fill no) (layer "Edge.Cuts"))
        (gr_circle (center 23 21.5) (end 23 19.5) (fill no) (layer "Edge.Cuts"))
        (gr_circle (center 21 6) (end 22 6) (fill no) (layer "Edge.Cuts"))"#;
    let export = |body: &str| {
        export_snapshot_from_bytes(
            format!("{header}{body})").as_bytes(),
            Some(br#"{"board":{"design_settings":{"rules":{"max_error":0.005}}}}"#),
            None,
            ExportOptions::default(),
        )
    };
    // KiCad 10.0.9 GetBoardPolygonOutlines. Two holes tie at maximum y,
    // and a third has the same nominal extent but a different polygon.
    for perimeter in [rect, minimal_board_header().strip_prefix(header).unwrap()] {
        let input = export(&format!("{cutouts}{perimeter}")).unwrap().input;
        assert_eq!(input.bounds.min, [0, 0]);
        assert_eq!(input.bounds.max, [40_000_000, 30_000_000]);
        let mut outline = input.board_outline.unwrap();
        assert_eq!(outline.polygons[0].holes.len(), 5);
        let circle = |center, radius_nm| OutlineCurve::Circle { center, radius_nm };
        assert_eq!(
            std::mem::take(&mut outline.curves),
            [
                circle([8_000_000, 22_000_000], 1_500_000),
                circle([10_000_000, 5_000_000], 2_000_000),
                circle([21_000_000, 6_000_000], 1_000_000),
                circle([23_000_000, 21_500_000], 2_000_000),
                circle([32_000_000, 22_000_000], 1_500_000),
            ]
        );
        assert_eq!(
            sha256_hex(&serde_json::to_vec(&outline).unwrap()),
            "f64cd7f9c2ba01a258e9f83eb40f3179b578f0e59d30d05c6c1d3f0ca5395534"
        );
    }
    for extra in [
        r#"(gr_circle (center 10 5) (end 11 5) (fill no) (layer "Edge.Cuts"))"#,
        r#"(gr_circle (center 12 5) (end 13 5) (fill no) (layer "Edge.Cuts"))"#,
        r#"(gr_circle (center 2 15) (end 0 15) (fill no) (layer "Edge.Cuts"))"#,
        r#"(gr_circle (center 14.1234565 15) (end 15.1234565 15) (fill no) (layer "Edge.Cuts"))"#,
        // Positive nominal gap, but KiCad's approximation crosses the edge.
        r#"(gr_circle (center 1.001 15) (end 2.001 15) (fill no) (layer "Edge.Cuts"))"#,
        r#"(gr_circle (center 45 15) (end 46 15) (fill no) (layer "Edge.Cuts"))"#,
        r#"(gr_circle (center 20 15) (end 21 15) (fill yes) (layer "Edge.Cuts"))"#,
        r#"(gr_line (start 0 0) (end 1 1) (layer "Edge.Cuts"))"#,
    ] {
        assert!(
            matches!(
                export(&format!("{rect}{cutouts}{extra}")),
                Err(FormatError::Fallback(..))
            ),
            "{extra}"
        );
    }
    assert!(matches!(export(cutouts), Err(FormatError::Fallback(..))));
}

#[test]
fn single_circle_matches_kicad_ring_order_and_polygon_bounds() {
    let header = minimal_board_header().split("(gr_line").next().unwrap();
    let board = |end: &str| {
        format!(
            r#"{header}(gr_circle (center 27 31) (end {end})
            (stroke (width 0.1) (type solid)) (fill no) (layer "Edge.Cuts")
            (uuid "10000000-0000-4000-8000-000000000001")))"#
        )
    };
    let export = |source: &str, error: &str| {
        let pro =
            format!(r#"{{"board":{{"design_settings":{{"rules":{{"max_error":{error}}}}}}}}}"#);
        export_snapshot_from_bytes(
            source.as_bytes(),
            Some(pro.as_bytes()),
            None,
            ExportOptions::default(),
        )
    };
    // KiCad 10.0.9 GetBoardPolygonOutlines, one case for each remainder
    // of the subdivision count modulo four, all four end directions,
    // absolute half-nanometer rounding on the axes, and a diagonal radius.
    for (end, error, min, max, expected) in [
        (
            "27 46",
            "0.010",
            [12_005_004, 15_994_993],
            [42_000_000, 46_005_007],
            "a31838b313506890ac9605ae053b0de8b8d2fbe3ca412ee74e6001126b0f072b",
        ),
        (
            "12 31",
            "0.001",
            [12_000_500, 16_000_500],
            [42_000_000, 45_999_500],
            "94d17492182d26129e2f9e6328f8cf954d400be54dac0bb1e9b7bf6b5bc8193f",
        ),
        (
            "27 16",
            "0.007",
            [11_996_510, 15_998_255],
            [42_000_000, 46_001_745],
            "73b76ea30b3b88f21e4bc74a6da3dd2e4c05cb73591ecbb04e08fba79250d4ae",
        ),
        (
            "37 31",
            "0.002",
            [16_998_999, 20_999_500],
            [37_000_000, 41_000_500],
            "12d6013c55a6a66840dca73595cb06833ebe2cd39c4020da868bbb0463c8e83e",
        ),
        (
            "42 31",
            "0.005",
            [12_002_486, 15_997_513],
            [42_000_000, 46_002_488],
            "c100bef3d7b0523626e193cfd686e5d89b538664c40a3047d1db97fc1c756723",
        ),
        (
            "30 35",
            "0.010",
            [22_004_933, 25_995_057],
            [32_000_000, 36_004_943],
            "7fbbd5d040c19c400616a9cbd5a0aec497bfef562f9b3579c34d40527ecea1ba",
        ),
    ] {
        let input = export(&board(end), error).unwrap().input;
        assert_eq!(input.bounds.min, min);
        assert_eq!(input.bounds.max, max);
        let outline = input.board_outline.unwrap();
        assert_eq!(
            outline.curves,
            [OutlineCurve::Circle {
                center: [27_000_000, 31_000_000],
                radius_nm: match end {
                    "30 35" => 5_000_000,
                    "37 31" => 10_000_000,
                    _ => 15_000_000,
                },
            }]
        );
        assert_eq!(outline.polygons.len(), 1);
        let ring = &outline.polygons[0].outer;
        assert_eq!(sha256_hex(&serde_json::to_vec(ring).unwrap()), expected);
    }
    let shape = board("42 31");
    for (source, error) in [
        (board("27.216 31"), "0.005"), // A non-axis vertex lies on a half nanometer.
        (shape.clone(), "0.0001"),
        (board("27 31"), "0.010"),
        (board("27.01 31"), "0.010"),
        (board("52 31.005"), "0.010"), // Radius is within 1e-6 nm of a tie.
        (shape.replace("(fill no)", "(fill yes)"), "0.010"),
        (shape.replace("(fill no)", "(fill no) (fill no)"), "0.010"),
        (shape.replace("(center", "(unknown 1) (center"), "0.010"),
        (
            shape.replace(
                "(gr_circle",
                r#"(gr_line (start 0 0) (end 0 1) (layer "Edge.Cuts")) (gr_circle"#,
            ),
            "0.010",
        ),
    ] {
        assert!(matches!(
            export(&source, error),
            Err(FormatError::Fallback(
                FallbackReason::ComplexEdgeCutsOutline,
                _
            ))
        ));
    }
}

#[test]
fn streaming_parser_preserves_token_errors_and_escaped_pad_values() {
    use kicad_route_engine::kicad_format::sexpr::{tokenize, MAX_SEXPR_DEPTH};

    // The tokenizer used to finish before either consumer saw the
    // unmatched ')' or invalid pad. A later lexical error still wins.
    for prefix in [")", "(pad 1 smd (size 0 1))", "(pad 1 smd (padstack))"] {
        for tail in ["\"unclosed", "\"bad\\"] {
            let malformed = format!("{prefix} {tail}");
            let err = tokenize(&malformed, false).unwrap_err();
            assert_eq!(parse_single_root(&malformed, false).unwrap_err(), err);
            assert_eq!(
                validate_native_pad_scalars(malformed.as_bytes()).unwrap_err(),
                err
            );
        }
    }
    let deep = "(".repeat(MAX_SEXPR_DEPTH + 1);
    assert!(matches!(
        parse_single_root(&deep, false),
        Err(FormatError::Unsupported(_))
    ));
    let broken = format!("{deep}\"bad\\");
    assert_eq!(
        parse_single_root(&broken, false).unwrap_err(),
        tokenize(&broken, false).unwrap_err()
    );

    let board = br#"(footprint "A\"B" ("pa\d" "P1" "thru_hole" circle
        ("si\ze" "1" "1") (drill "oval" 0.3 0.4 (offset 0 -0.001))))"#;
    validate_native_pad_scalars(board).unwrap();
    let invalid = br#"(pad "1" smd rect ("si\ze" "0" "1"))"#;
    assert!(matches!(
        validate_native_pad_scalars(invalid),
        Err(FormatError::Invalid(m)) if m.contains("pad dimensions")
    ));
}

#[test]
fn validate_native_pad_scalars_and_fallback_triggers() {
    assert!(matches!(
        validate_native_pad_scalars(
            br#"(kicad_pcb (footprint "FP" (pad "1" smd roundrect (size 2 1)
                (roundrect_rratio 0.1) (chamfer_ratio 0.25) (chamfer top_left))))"#
        ),
        Err(FormatError::Fallback(FallbackReason::UnsupportedNativeFeature, reason))
            if reason.contains("chamfered pad")
    ));
    assert!(matches!(
        validate_native_pad_scalars(
            br#"(kicad_pcb (footprint "FP" (pad "1" thru_hole roundrect (size 2 1)
                (drill 0.5) (chamfer_ratio 0.25) (chamfer top_right))))"#
        ),
        Err(FormatError::Unsupported(_))
    ));
    assert!(validate_native_pad_scalars(
        br#"(kicad_pcb (property "note" "(pad x (size 0 1) (roundrect_rratio 9))"))"#
    )
    .is_ok());
    assert!(validate_native_pad_scalars(
        br#"(kicad_pcb (footprint "FP" (pad "1" smd rect (size 0 1))))"#
    )
    .is_err());
    assert!(validate_native_pad_scalars(
        br#"(kicad_pcb (footprint "FP" (pad "1" smd rect (size 2 1) (roundrect_rratio 0.6))))"#
    )
    .is_err());
    assert!(matches!(
        validate_native_pad_scalars(
            br#"(kicad_pcb (footprint "FP" (pad "1" smd rect (size 2 1) (padstack))))"#
        ),
        Err(FormatError::Unsupported(_))
    ));
    assert!(matches!(
        validate_native_pad_scalars(
            br#"(kicad_pcb (footprint "FP" (pad "1" smd rect (size 2 1) (chamfer_ratio 0.2))))"#
        ),
        Err(FormatError::Unsupported(_))
    ));

    // Legacy (module ...) fallback
    let legacy = b"(kicad_pcb (version 20171130) (module \"M\"))";
    assert!(matches!(
        export_snapshot_from_bytes(legacy, None, None, ExportOptions::default()),
        Err(FormatError::Fallback(FallbackReason::LegacyModuleFormat, _))
    ));

    // Visible gr_text on copper fallback
    let cu_text = format!(
        "{}\t(gr_text \"LOGO\" (at 10 10 0) (layer \"F.Cu\") (uuid \"20000000-0000-4000-8000-000000000001\") (effects (font (size 1 1))))\n)\n",
        minimal_board_header()
    );
    assert!(matches!(
        export_snapshot_from_bytes(cu_text.as_bytes(), None, None, ExportOptions::default()),
        Err(FormatError::Fallback(FallbackReason::CopperOrMaskText, _))
    ));

    // (gr_rect) on Edge.Cuts fallback
    let rect_edge = r#"(kicad_pcb (version 20260206) (generator "pcbnew")
        (layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
        (gr_rect (start 0 0) (end 20 20) (layer "Edge.Cuts") (uuid "20000000-0000-4000-8000-000000000002"))
    )"#;
    assert!(matches!(
        export_snapshot_from_bytes(rect_edge.as_bytes(), None, None, ExportOptions::default()),
        Err(FormatError::Fallback(
            FallbackReason::EdgeCutsGraphicPrimitive,
            _
        ))
    ));

    // Footprint Edge.Cuts fallback
    let fp_edge = format!(
        "{}\t(footprint \"F\" (layer \"F.Cu\") (at 10 10) (uuid \"20000000-0000-4000-8000-000000000003\")\n\t\t(fp_line (start 0 0) (end 5 0) (layer \"Edge.Cuts\") (uuid \"20000000-0000-4000-8000-000000000004\"))\n\t)\n)\n",
        minimal_board_header()
    );
    assert!(matches!(
        export_snapshot_from_bytes(fp_edge.as_bytes(), None, None, ExportOptions::default()),
        Err(FormatError::Fallback(FallbackReason::FootprintEdgeCuts, _))
    ));

    // Curved Edge.Cuts fallback
    let arc_edge = r#"(kicad_pcb (version 20260206) (generator "pcbnew")
        (layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
        (gr_arc (start 0 0) (mid 5 5) (end 10 0) (layer "Edge.Cuts") (uuid "20000000-0000-4000-8000-000000000005"))
    )"#;
    assert!(matches!(
        export_snapshot_from_bytes(arc_edge.as_bytes(), None, None, ExportOptions::default()),
        Err(FormatError::Fallback(
            FallbackReason::ComplexEdgeCutsOutline,
            _
        ))
    ));

    // Unfilled copper zone triggers MissingZoneFills unless zones_refilled == true
    let unfilled_zone = format!(
        "{}\t(zone (net \"GND\") (layer \"F.Cu\") (uuid \"20000000-0000-4000-8000-000000000006\")\n\t\t(connect_pads (clearance 0.2))\n\t\t(min_thickness 0.2)\n\t\t(fill yes (thermal_gap 0.3) (thermal_bridge_width 0.3))\n\t\t(polygon (pts (xy 5 5) (xy 15 5) (xy 15 15) (xy 5 15)))\n\t)\n)\n",
        minimal_board_header()
    );
    assert!(matches!(
        export_snapshot_from_bytes(
            unfilled_zone.as_bytes(),
            None,
            None,
            ExportOptions::default()
        ),
        Err(FormatError::Fallback(FallbackReason::MissingZoneFills, _))
    ));
    let refilled_ok = export_snapshot_from_bytes(
        unfilled_zone.as_bytes(),
        None,
        None,
        ExportOptions {
            max_expansions: 1000,
            zones_refilled: true,
        },
    );
    assert!(refilled_ok.is_ok());
    assert!(refilled_ok.unwrap().has_copper_zones);
}

#[test]
fn export_rotated_pads_roundrect_custom_keepouts_zones_and_centering() {
    // Include 45 deg rotated rect, roundrect, oval, trapezoid, custom primitives, keepout,
    // filled_polygon, jumper_pad_groups, and coordinates > 100mm requiring centering!
    let pcb = r#"(kicad_pcb
	(version 20260206)
	(generator "pcbnew")
	(general (thickness 1.6))
	(layers
		(0 "F.Cu" signal)
		(2 "B.Cu" signal)
		(1 "F.Mask" user)
		(3 "B.Mask" user)
		(25 "Edge.Cuts" user)
	)
	(setup (pad_to_mask_clearance 0.05) (tenting (front yes) (back yes)))
	(gr_line (start 120 120) (end 160 120) (stroke (width 0.1)) (layer "Edge.Cuts") (uuid "30000000-0000-4000-8000-000000000001"))
	(gr_line (start 160 120) (end 160 150) (stroke (width 0.1)) (layer "Edge.Cuts") (uuid "30000000-0000-4000-8000-000000000002"))
	(gr_line (start 160 150) (end 120 150) (stroke (width 0.1)) (layer "Edge.Cuts") (uuid "30000000-0000-4000-8000-000000000003"))
	(gr_line (start 120 150) (end 120 120) (stroke (width 0.1)) (layer "Edge.Cuts") (uuid "30000000-0000-4000-8000-000000000004"))
	(footprint "U1" (layer "F.Cu") (at 130 135 45) (uuid "30000000-0000-4000-8000-000000000010")
		(property "Reference" "U1" (at 0 0 0) (layer "F.SilkS") (uuid "30000000-0000-4000-8000-000000000011"))
		(jumper_pad_groups ("1" "2"))
		(pad "1" smd roundrect (at 0 0 45) (size 2 1) (roundrect_rratio 0.25) (layers "F.Cu" "F.Mask") (net "SIG") (uuid "30000000-0000-4000-8000-000000000012"))
		(pad "2" smd oval (at 2 0 45) (size 2 1) (layers "F.Cu" "F.Mask") (net "SIG") (uuid "30000000-0000-4000-8000-000000000013"))
		(pad "3" smd trapezoid (at 4 0 45) (size 2 1) (rect_delta 0.4 0) (layers "F.Cu" "F.Mask") (net "GND") (uuid "30000000-0000-4000-8000-000000000014"))
		(pad "4" smd custom (at -2 0 30) (size 0.5 0.5) (layers "F.Cu" "F.Mask") (net "GND")
			(options (clearance outline) (anchor circle))
			(primitives
				(gr_circle (center 0 0.3) (end 0.3 0.3) (width 0) (fill yes))
				(gr_poly (pts (xy 0 0) (xy 1 0) (xy 1 1) (xy 0 1)) (width 0) (fill yes))
			)
			(uuid "30000000-0000-4000-8000-000000000015"))
	)
	(zone (layer "F.Cu") (uuid "30000000-0000-4000-8000-000000000020")
		(keepout (tracks not_allowed) (vias not_allowed) (pads allowed) (copperpour allowed) (footprints allowed))
		(polygon (pts (xy 140 125) (xy 145 125) (xy 145 130) (xy 140 130)))
	)
	(zone (net "GND") (layer "B.Cu") (uuid "30000000-0000-4000-8000-000000000021")
		(connect_pads (clearance 0.2))
		(min_thickness 0.2)
		(fill yes (thermal_gap 0.3) (thermal_bridge_width 0.3))
		(polygon (pts (xy 122 122) (xy 158 122) (xy 158 148) (xy 122 148)))
		(filled_polygon (layer "B.Cu") (pts (xy 122 122) (xy 158 122) (xy 158 148) (xy 122 148)))
	)
)"#;

    let res =
        export_snapshot_from_bytes(pcb.as_bytes(), None, None, ExportOptions::default()).unwrap();
    assert_ne!(res.centering_shift, [0, 0]);
    assert!(res.has_copper_zones);
    assert!(detect_board_has_copper_zones(pcb.as_bytes()).unwrap());
    let mut inp = res.input;
    resolve_effective_rules(&mut inp).unwrap();
    inp.validate().unwrap();

    assert_eq!(inp.pads.len(), 4);
    assert_eq!(inp.rule_areas.len(), 1);
    assert_eq!(inp.zones.len(), 1);
    assert_eq!(inp.zones[0].layer_fills.len(), 1);
    assert_eq!(inp.components.len(), 1);
    assert_eq!(inp.components[0].jumper_pad_groups.len(), 1);

    // Check 45 deg roundrect pad 1 shape
    let p1 = inp
        .pads
        .iter()
        .find(|p| p.pad_number.as_deref() == Some("1"))
        .unwrap();
    assert!(matches!(
        p1.shape,
        Shape::ConvexPolygon {
            radius_nm: 250_000,
            ..
        }
    ));
    let p2 = inp
        .pads
        .iter()
        .find(|p| p.pad_number.as_deref() == Some("2"))
        .unwrap();
    assert!(matches!(
        p2.shape,
        Shape::Capsule {
            width_nm: 1_000_000,
            ..
        }
    ));
    let p3 = inp
        .pads
        .iter()
        .find(|p| p.pad_number.as_deref() == Some("3"))
        .unwrap();
    assert!(matches!(
        p3.shape,
        Shape::ConvexPolygon { radius_nm: 0, .. }
    ));
    let p4 = inp
        .pads
        .iter()
        .find(|p| p.pad_number.as_deref() == Some("4"))
        .unwrap();
    assert!(matches!(p4.shape, Shape::Union { .. }));
}

#[test]
fn connectivity_teardrops_dp_coupled_and_size_checks() {
    let base_pcb = format!(
        r#"{}	(footprint "J1" (layer "F.Cu") (at 10 10) (uuid "40000000-0000-4000-8000-000000000010")
		(pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask") (net "USB_P") (uuid "40000000-0000-4000-8000-000000000011"))
		(pad "2" smd rect (at 2 0) (size 1 1) (layers "F.Cu" "F.Mask") (net "USB_N") (uuid "40000000-0000-4000-8000-000000000012"))
		(pad "3" smd rect (at 4 0) (size 1 1) (layers "F.Cu" "F.Mask") (net "AUX") (uuid "40000000-0000-4000-8000-000000000013"))
		(pad "4" smd rect (at 8 0) (size 1 1) (layers "F.Cu" "F.Mask") (net "AUX") (uuid "40000000-0000-4000-8000-000000000014"))
	)
	(footprint "J2" (layer "F.Cu") (at 20 10) (uuid "40000000-0000-4000-8000-000000000020")
		(pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask") (net "USB_P") (uuid "40000000-0000-4000-8000-000000000021"))
		(pad "2" smd rect (at 2 0) (size 1 1) (layers "F.Cu" "F.Mask") (net "USB_N") (uuid "40000000-0000-4000-8000-000000000022"))
	)
	(segment (start 14 10) (end 18 10) (width 0.25) (layer "F.Cu") (net "AUX") (uuid "40000000-0000-4000-8000-000000000030"))
)
"#,
        minimal_board_header()
    );
    let routed_pcb = base_pcb.replacen(
        "\n)\n",
        "\n\t(segment (start 10 10) (end 20 10) (width 0.25) (layer \"F.Cu\") (net \"USB_P\") (uuid \"40000000-0000-4000-8000-000000000031\"))\n\t(segment (start 12 10) (end 22 10) (width 0.25) (layer \"F.Cu\") (net \"USB_N\") (uuid \"40000000-0000-4000-8000-000000000032\"))\n)\n",
        1,
    );
    let sel: BTreeSet<String> = ["USB_P".to_owned(), "USB_N".to_owned()]
        .into_iter()
        .collect();
    // Selected nets are connected, unselected AUX preserves its single connected pair.
    verify_saved_connectivity(
        base_pcb.as_bytes(),
        routed_pcb.as_bytes(),
        &[],
        &[],
        Some(&sel),
    )
    .unwrap();

    // If unselected AUX segment is removed, verify_saved_connectivity detects lost connection!
    let broken_unselected = routed_pcb.replace(
        "\t(segment (start 14 10) (end 18 10) (width 0.25) (layer \"F.Cu\") (net \"AUX\") (uuid \"40000000-0000-4000-8000-000000000030\"))\n",
        "",
    );
    assert!(verify_saved_connectivity(
        base_pcb.as_bytes(),
        broken_unselected.as_bytes(),
        &[],
        &[],
        Some(&sel),
    )
    .is_err());

    // Teardrop zone on unselected net AUX
    let with_teardrop = routed_pcb.replacen(
        "\n)\n",
        "\n\t(zone (net \"AUX\") (layer \"F.Cu\") (uuid \"40000000-0000-4000-8000-000000000040\") (teardrop (enabled yes)) (polygon (pts (xy 13 9) (xy 15 9) (xy 15 11) (xy 13 11))) (filled_polygon (layer \"F.Cu\") (pts (xy 13 9) (xy 15 9) (xy 15 11) (xy 13 11))))\n)\n",
        1,
    );
    let outside = detect_unselected_refill_teardrops(with_teardrop.as_bytes(), &sel).unwrap();
    assert_eq!(outside, vec!["AUX".to_owned()]);
    let refilled =
        extract_refilled_copper(with_teardrop.as_bytes(), [1_000_000, -1_000_000]).unwrap();
    assert_eq!(refilled.teardrops.len(), 1);

    // DpCoupledNet & size checks
    let nets = vec![
        Net {
            id: 0,
            name: "".into(),
        },
        Net {
            id: 1,
            name: "USB_P".into(),
        },
        Net {
            id: 2,
            name: "USB_N".into(),
        },
        Net {
            id: 3,
            name: "AUX".into(),
        },
    ];
    let coupled = resolve_dp_coupled_nets(&nets, &[], true);
    assert_eq!(coupled.get("USB_P").map(String::as_str), Some("USB_N"));
    assert_eq!(coupled.get("USB_N").map(String::as_str), Some("USB_P"));
    assert!(!coupled.contains_key("AUX"));

    let mut exp =
        export_snapshot_from_bytes(base_pcb.as_bytes(), None, None, ExportOptions::default())
            .unwrap();
    exp.input.routing_options = Some(RoutingOptions {
        diff_pairs_mode: Some(kicad_route_engine::model::DiffPairsMode::Auto),
        ..Default::default()
    });
    let eff = resolve_effective_rules(&mut exp.input).unwrap();
    let ok_track = Track {
        id: "40000000-0000-4000-8000-000000000099".into(),
        net: 3,
        start: [14_000_000, 10_000_000],
        end: [18_000_000, 10_000_000],
        width_nm: 200_000,
        locked: false,
        layer: "F.Cu".into(),
    };
    assert!(verify_added_copper_sizes(&exp.input, &eff, &[ok_track], &[], &[]).is_ok());
    let thin_track = Track {
        id: "40000000-0000-4000-8000-000000000098".into(),
        net: 3,
        start: [14_000_000, 10_000_000],
        end: [18_000_000, 10_000_000],
        width_nm: 100_000,
        locked: false,
        layer: "F.Cu".into(),
    };
    assert!(verify_added_copper_sizes(&exp.input, &eff, &[thin_track], &[], &[]).is_err());
}

#[test]
fn apply_edits_dru_probe_drc_parser_and_kicad_cli_roundtrip() {
    let pcb = format!(
        r#"{}	(footprint "R1" (layer "F.Cu") (at 10 10) (uuid "50000000-0000-4000-8000-000000000010")
		(pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask") (net "SIG") (uuid "50000000-0000-4000-8000-000000000011"))
	)
	(footprint "R2" (layer "B.Cu") (at 20 10) (uuid "50000000-0000-4000-8000-000000000020")
		(pad "1" smd rect (at 0 0) (size 1 1) (layers "B.Cu" "B.Mask") (net "SIG") (uuid "50000000-0000-4000-8000-000000000021"))
	)
)
"#,
        minimal_board_header()
    );
    let exp =
        export_snapshot_from_bytes(pcb.as_bytes(), None, None, ExportOptions::default()).unwrap();
    let req_bytes = serde_json::to_vec(&exp.input).unwrap();
    let req_sha = sha256_hex(&req_bytes);
    let sig_id = exp.input.nets.iter().find(|n| n.name == "SIG").unwrap().id;

    let plan = Output {
        diff_pairs: Vec::new(),
        bus_groups: Vec::new(),
        version: RESULT_VERSION,
        request_sha256: Some(req_sha),
        source_id: exp.input.source_id.clone(),
        status: Status::Complete,
        added_tracks: vec![
            Track {
                id: "50000000-0000-4000-8000-000000000101".into(),
                net: sig_id,
                start: [10_000_000, 10_000_000],
                end: [15_000_000, 10_000_000],
                width_nm: 250_000,
                locked: false,
                layer: "F.Cu".into(),
            },
            Track {
                id: "50000000-0000-4000-8000-000000000102".into(),
                net: sig_id,
                start: [15_000_000, 10_000_000],
                end: [20_000_000, 10_000_000],
                width_nm: 250_000,
                locked: false,
                layer: "B.Cu".into(),
            },
        ],
        added_vias: vec![Via {
            id: "50000000-0000-4000-8000-000000000103".into(),
            net: sig_id,
            at: [15_000_000, 10_000_000],
            diameter_nm: 600_000,
            drill_nm: 300_000,
            start_layer: "F.Cu".into(),
            end_layer: "B.Cu".into(),
            kind: ViaKind::Through,
            locked: false,
        }],
        removed_track_ids: Vec::new(),
        expanded_states: 1,
        work_used: 1,
        reason: None,
    };

    let applied = apply_edits_to_pcb_bytes(pcb.as_bytes(), &plan, &req_bytes).unwrap();
    let applied_str = String::from_utf8(applied.bytes.clone()).unwrap();
    // Original prefix before final ')' is preserved byte-for-byte
    let orig_prefix_end = pcb.rfind(')').unwrap();
    assert!(applied_str.starts_with(&pcb[..orig_prefix_end]));
    assert!(applied_str.contains("50000000-0000-4000-8000-000000000101"));
    assert!(applied_str.contains("50000000-0000-4000-8000-000000000103"));

    let verify = |saved: &str| {
        verify_saved_route(
            pcb.as_bytes(),
            saved.as_bytes(),
            &[],
            &[],
            None,
            &exp.input,
            &plan,
        )
    };
    verify(&applied_str).unwrap();
    // A refill can renumber nets without changing their names.
    let renumbered = applied_str.replacen("(kicad_pcb", "(kicad_pcb (net 42 \"SIG\")", 1);
    verify(&renumbered).unwrap();
    let measured = |saved: &str| extract_route_refill(saved.as_bytes(), [0, 0], &exp.input, &plan);
    let refill = format!(
        r#"{}(zone (net "SIG") (layer "F.Cu") (attr (teardrop (type padvia)))
        (polygon (pts (xy 9 9) (xy 11 9) (xy 11 11)))
        (filled_polygon (layer "F.Cu") (pts (xy 9 9) (xy 11 9) (xy 11 11)))))"#,
        &renumbered[..renumbered.rfind(')').unwrap()]
    );
    let teardrops = measured(&refill).unwrap().teardrops;
    assert_eq!(teardrops.len(), 1);
    assert_ne!(sig_id, 42);
    assert_eq!(teardrops[0].net, sig_id);
    let unknown = refill.replace("(zone (net \"SIG\")", "(zone (net \"OTHER\")");
    assert!(
        matches!(measured(&unknown), Err(FormatError::NativeValidation(message))
        if message.contains("teardrop") && message.contains("OTHER"))
    );
    for id in [&plan.added_tracks[0].id, &plan.added_vias[0].id] {
        let original = format!("(net \"SIG\") (uuid \"{id}\")");
        let changed = applied_str.replace(&original, &format!("(net \"OTHER\") (uuid \"{id}\")"));
        assert_ne!(changed, applied_str);
        assert!(matches!(
            measured(&changed),
            Err(FormatError::NativeValidation(_))
        ));
        assert!(
            matches!(verify(&changed), Err(FormatError::NativeValidation(message))
            if message.contains(id) && message.contains("SIG") && message.contains("OTHER"))
        );
    }
    let duplicate = applied_str.replace(&plan.added_vias[0].id, &plan.added_tracks[0].id);
    assert!(
        matches!(verify(&duplicate), Err(FormatError::NativeValidation(message))
        if message.contains("duplicate"))
    );
    let missing = applied_str
        .lines()
        .filter(|line| !line.contains(&plan.added_vias[0].id))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        matches!(verify(&missing), Err(FormatError::NativeValidation(message))
        if message.contains("missing"))
    );

    // Curved traces are represented as copper graphics. A protected arc's
    // assignment must survive even when all the generated segments agree.
    let arc_id = "50000000-0000-4000-8000-000000000104";
    let with_arc = |board: &str, net: &str| {
        let start = board.rfind(')').unwrap();
        format!(
            r#"{}(arc (start 25 10) (mid 26 11) (end 27 10) (width 0.25)
                (layer "F.Cu") (locked yes) (net "{net}") (uuid "{arc_id}")))"#,
            &board[..start]
        )
    };
    let original = with_arc(&pcb, "SIG");
    let protected =
        export_snapshot_from_bytes(original.as_bytes(), None, None, ExportOptions::default())
            .unwrap();
    let verify_arc = |net: &str| {
        verify_saved_route(
            original.as_bytes(),
            with_arc(&applied_str, net).as_bytes(),
            &[],
            &[],
            None,
            &protected.input,
            &plan,
        )
    };
    verify_arc("SIG").unwrap();
    assert!(
        matches!(verify_arc("OTHER"), Err(FormatError::NativeValidation(message))
        if message.contains(arc_id) && message.contains("SIG") && message.contains("OTHER"))
    );

    // DRU probe unused positive net code check
    let dru = b"(version 1)\n(rule \"min_clr\" (constraint clearance (min 0.2mm)))\n";
    let probe = generate_dru_probe(&applied.bytes, dru, "test-salt").unwrap();
    assert!(probe.unused_net_code >= 2);
    assert!(String::from_utf8_lossy(&probe.board_bytes).contains(&probe.probe_track_uuid));

    // Legacy net table board probe check: selects unused positive net code (e.g. 2 when 1 is used)
    let legacy_pcb = r#"(kicad_pcb (version 20240108) (generator "pcbnew")
        (layers (0 "F.Cu" signal) (31 "B.Cu" signal))
        (net 0 "")
        (net 1 "SIG")
    )"#;
    let leg_probe = generate_dru_probe(legacy_pcb.as_bytes(), dru, "leg").unwrap();
    assert_eq!(leg_probe.unused_net_code, 2);
    assert!(String::from_utf8_lossy(&leg_probe.board_bytes)
        .contains("(net 2 \"kicad_route_rule_check_"));

    // Finding key & multiset diff check
    let f1 = serde_json::json!({
        "type": "text_height",
        "severity": "warning",
        "items": [
            {"uuid": "11111111-1111-4111-8111-111111111111", "description": "Text"},
            {"uuid": NIL_UUID, "description": "Rule Area on F.Cu", "pos": {"x": 1.0, "y": 2.0}}
        ]
    });
    let f2 = serde_json::json!({
        "type": "text_height",
        "severity": "warning",
        "items": [
            {"uuid": "11111111-1111-4111-8111-111111111111", "description": "Text"},
            {"uuid": NIL_UUID, "description": "Rule Area on F.Cu", "pos": {"x": 9.0, "y": 8.0}}
        ]
    });
    assert_eq!(native_finding_key(&f1), native_finding_key(&f2));

    let before_rep = parse_drc_report(
        serde_json::json!({
            "coordinate_units": "mm",
            "violations": [f1],
            "unconnected_items": []
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let after_rep = parse_drc_report(
        serde_json::json!({
            "coordinate_units": "mm",
            "violations": [f2, {"type": "clearance", "severity": "error", "items": []}],
            "unconnected_items": [{"items": [{"uuid": "a"}, {"uuid": "b"}]}]
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let diff = diff_violations(&before_rep, &after_rep);
    assert_eq!(diff.len(), 1);
    assert_eq!(
        extract_unconnected_pairs(&after_rep).unwrap(),
        vec![("a".into(), "b".into())]
    );

    // If kicad-cli is installed, round-trip both candidate and DRU probe through native DRC!
    if Command::new("kicad-cli")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let tmp = TempDir::new("kicad-cli-roundtrip");
        let cand_path = tmp.path().join("cand.kicad_pcb");
        let cand_json = tmp.path().join("cand.json");
        fs::write(&cand_path, &applied.bytes).unwrap();
        let st = Command::new("kicad-cli")
            .args([
                "pcb",
                "drc",
                "--format",
                "json",
                "--severity-all",
                "--all-track-errors",
                "--units",
                "mm",
                "--output",
            ])
            .arg(&cand_json)
            .arg(&cand_path)
            .status()
            .unwrap();
        assert!(st.success(), "kicad-cli drc failed on applied board");
        let cand_rep = parse_drc_report(&fs::read(&cand_json).unwrap()).unwrap();
        assert_eq!(cand_rep.unconnected_items.len(), 0);

        let probe_pcb_path = tmp.path().join("probe.kicad_pcb");
        let probe_dru_path = tmp.path().join("probe.kicad_dru");
        let probe_json = tmp.path().join("probe.json");
        fs::write(&probe_pcb_path, &probe.board_bytes).unwrap();
        fs::write(&probe_dru_path, &probe.dru_bytes).unwrap();
        let st2 = Command::new("kicad-cli")
            .args([
                "pcb",
                "drc",
                "--format",
                "json",
                "--severity-all",
                "--all-track-errors",
                "--units",
                "mm",
                "--output",
            ])
            .arg(&probe_json)
            .arg(&probe_pcb_path)
            .status()
            .unwrap();
        assert!(st2.success(), "kicad-cli drc failed on DRU probe board");
        let probe_rep = parse_drc_report(&fs::read(&probe_json).unwrap()).unwrap();
        verify_dru_probe_report(&probe_rep, &probe.marker, &probe.probe_track_uuid).unwrap();
    }
}

fn ring_eq_up_to_cycle_rev(a: &[Point], b: &[Point]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if a.is_empty() {
        return true;
    }
    let n = a.len();
    for start in 0..n {
        if (0..n).all(|i| a[i] == b[(start + i) % n])
            || (0..n).all(|i| a[i] == b[(start + n - i) % n])
        {
            return true;
        }
    }
    false
}

fn pad_shape_within_1nm(a: &Shape, b: &Shape) -> bool {
    let pt_close = |p: Point, q: Point| (p[0] - q[0]).abs() <= 1 && (p[1] - q[1]).abs() <= 1;
    match (a, b) {
        (Shape::Circle { radius_nm: r1 }, Shape::Circle { radius_nm: r2 }) => (r1 - r2).abs() <= 1,
        (Shape::Rect { half_size_nm: h1 }, Shape::Rect { half_size_nm: h2 }) => pt_close(*h1, *h2),
        (
            Shape::RoundRect {
                half_size_nm: h1,
                radius_nm: r1,
            },
            Shape::RoundRect {
                half_size_nm: h2,
                radius_nm: r2,
            },
        ) => pt_close(*h1, *h2) && (r1 - r2).abs() <= 1,
        (
            Shape::BoxExact {
                center_2x: c1,
                half_size_2x: h1,
                radius_2x: r1,
            },
            Shape::BoxExact {
                center_2x: c2,
                half_size_2x: h2,
                radius_2x: r2,
            },
        ) => {
            (c1[0] - c2[0]).abs() <= 2
                && (c1[1] - c2[1]).abs() <= 2
                && (h1[0] - h2[0]).abs() <= 2
                && (h1[1] - h2[1]).abs() <= 2
                && (r1 - r2).abs() <= 2
        }
        (
            Shape::Capsule {
                start_nm: s1,
                end_nm: e1,
                width_nm: w1,
            },
            Shape::Capsule {
                start_nm: s2,
                end_nm: e2,
                width_nm: w2,
            },
        ) => {
            (w1 - w2).abs() <= 1
                && ((pt_close(*s1, *s2) && pt_close(*e1, *e2))
                    || (pt_close(*s1, *e2) && pt_close(*e1, *s2)))
        }
        (
            Shape::ConvexPolygon {
                vertices: v1,
                radius_nm: r1,
            },
            Shape::ConvexPolygon {
                vertices: v2,
                radius_nm: r2,
            },
        ) => {
            (r1 - r2).abs() <= 1
                && v1.len() == v2.len()
                && v1.iter().zip(v2.iter()).all(|(p, q)| pt_close(*p, *q))
        }
        (Shape::Union { shapes: s1 }, Shape::Union { shapes: s2 }) => {
            s1.len() == s2.len()
                && s1
                    .iter()
                    .zip(s2.iter())
                    .all(|(x, y)| pad_shape_within_1nm(x, y))
        }
        _ => false,
    }
}

#[test]
fn real_benchmark_boards_parity_and_fallbacks() {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let bench_root = PathBuf::from(home).join(".local/share/agent-ee/krt-matched-20261109/boards");
    if !bench_root.is_dir() {
        return;
    }

    // Fallback-required boards
    for (name, expected_reasons) in [
        ("complex_hierarchy", vec![FallbackReason::CopperOrMaskText]),
        ("flat_hierarchy", vec![FallbackReason::CopperOrMaskText]),
        ("sonde_u", vec![FallbackReason::CopperOrMaskText]),
        (
            "stickhub",
            vec![
                FallbackReason::CopperOrMaskText,
                FallbackReason::ComplexEdgeCutsOutline,
            ],
        ),
    ] {
        let pcb = bench_root
            .join(name)
            .join("route-in")
            .join(format!("{name}.kicad_pcb"));
        if !pcb.exists() {
            continue;
        }
        let err = export_snapshot(&pcb, None, ExportOptions::default()).unwrap_err();
        match err {
            FormatError::Fallback(reason, _) => {
                assert!(
                    expected_reasons.contains(&reason),
                    "{name}: unexpected fallback reason {reason:?}"
                );
            }
            other => panic!("{name}: expected Fallback, got {other:?}"),
        }
    }

    // Supported boards: esp_prog, tigard, esp32_devkit_lipo
    let bridge_py = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tools/rust_engine_kicad.py");
    let has_pcbnew = bridge_py.is_file()
        && Command::new("python3")
            .args(["-c", "import pcbnew"])
            .output()
            .is_ok_and(|o| o.status.success());

    for name in ["esp_prog", "tigard", "esp32_devkit_lipo"] {
        let pcb = bench_root
            .join(name)
            .join("route-in")
            .join(format!("{name}.kicad_pcb"));
        if !pcb.exists() {
            continue;
        }
        let res = export_snapshot(&pcb, None, ExportOptions::default())
            .unwrap_or_else(|e| panic!("{name}: Rust export_snapshot failed: {e}"));
        let mut rust_inp = res.input;
        resolve_effective_rules(&mut rust_inp)
            .unwrap_or_else(|e| panic!("{name}: resolve_effective_rules failed: {}", e.reason));
        rust_inp
            .validate()
            .unwrap_or_else(|e| panic!("{name}: Rust Input::validate failed: {}", e.reason));

        if has_pcbnew {
            let tmp = TempDir::new(&format!("parity-{name}"));
            let py_json = tmp.path().join("py.json");
            let st = Command::new("python3")
                .arg(&bridge_py)
                .arg("export")
                .arg(&pcb)
                .arg(&py_json)
                .status()
                .unwrap();
            assert!(st.success(), "{name}: python export failed");
            let mut py_inp: Input = serde_json::from_slice(&fs::read(&py_json).unwrap()).unwrap();
            resolve_effective_rules(&mut py_inp).unwrap();

            assert_eq!(rust_inp.layers, py_inp.layers, "{name}: layers");
            assert_eq!(rust_inp.bounds.min, py_inp.bounds.min, "{name}: bounds.min");
            assert_eq!(rust_inp.bounds.max, py_inp.bounds.max, "{name}: bounds.max");
            match (&rust_inp.board_outline, &py_inp.board_outline) {
                (None, None) => {}
                (Some(ro), Some(po)) => {
                    assert_eq!(
                        ro.polygons.len(),
                        po.polygons.len(),
                        "{name}: outline poly count"
                    );
                    for (rp, pp) in ro.polygons.iter().zip(po.polygons.iter()) {
                        assert!(
                            ring_eq_up_to_cycle_rev(&rp.outer, &pp.outer),
                            "{name}: board_outline outer {:?} vs {:?}",
                            rp.outer,
                            pp.outer
                        );
                        assert_eq!(rp.holes.len(), pp.holes.len(), "{name}: outline holes len");
                        for (rh, ph) in rp.holes.iter().zip(pp.holes.iter()) {
                            assert!(ring_eq_up_to_cycle_rev(rh, ph), "{name}: outline hole");
                        }
                    }
                }
                _ => panic!("{name}: board_outline presence mismatch"),
            }
            assert_eq!(rust_inp.nets.len(), py_inp.nets.len(), "{name}: nets len");
            for (rn, pn) in rust_inp.nets.iter().zip(py_inp.nets.iter()) {
                assert_eq!((rn.id, &rn.name), (pn.id, &pn.name), "{name}: net");
            }
            assert_eq!(rust_inp.pads.len(), py_inp.pads.len(), "{name}: pads len");
            for (rp, pp) in rust_inp.pads.iter().zip(py_inp.pads.iter()) {
                assert_eq!(rp.id, pp.id, "{name}: pad id");
                assert_eq!(rp.net, pp.net, "{name}: pad {} net", rp.id);
                assert!(
                    (rp.at[0] - pp.at[0]).abs() <= 1 && (rp.at[1] - pp.at[1]).abs() <= 1,
                    "{name}: pad {} at {:?} vs {:?}",
                    rp.id,
                    rp.at,
                    pp.at
                );
                let r_layers: BTreeSet<&str> = rp.layers.iter().map(String::as_str).collect();
                let p_layers: BTreeSet<&str> = pp.layers.iter().map(String::as_str).collect();
                assert_eq!(r_layers, p_layers, "{name}: pad {} layers", rp.id);
                assert_eq!(rp.drill, pp.drill, "{name}: pad {} drill", rp.id);
                assert_eq!(
                    rp.local_clearance_nm, pp.local_clearance_nm,
                    "{name}: pad {} local_clearance",
                    rp.id
                );
                assert!(
                    pad_shape_within_1nm(&rp.shape, &pp.shape),
                    "{name}: pad {} shape {:?} vs {:?}",
                    rp.id,
                    rp.shape,
                    pp.shape
                );
            }
            assert_eq!(
                rust_inp.holes.len(),
                py_inp.holes.len(),
                "{name}: holes len"
            );
            assert_eq!(
                rust_inp.rule_areas.len(),
                py_inp.rule_areas.len(),
                "{name}: rule_areas len"
            );
            assert_eq!(
                rust_inp.zones.len(),
                py_inp.zones.len(),
                "{name}: zones len"
            );
            assert_eq!(
                rust_inp.graphics.len(),
                py_inp.graphics.len(),
                "{name}: graphics len"
            );
            assert_eq!(
                rust_inp.mask_apertures.len(),
                py_inp.mask_apertures.len(),
                "{name}: mask_apertures len"
            );
            assert_eq!(
                rust_inp.components.len(),
                py_inp.components.len(),
                "{name}: components len"
            );
        }
    }
}

#[test]
fn route_demo_export_apply_and_connectivity_parity() {
    let demo =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/route_demo/route_demo.kicad_pcb");
    if !demo.exists() {
        return;
    }
    let pcb_bytes = fs::read(&demo).unwrap();
    let pro_bytes = fs::read(demo.with_extension("kicad_pro")).unwrap();
    let dru_bytes = fs::read(demo.with_extension("kicad_dru")).unwrap();
    if !Command::new("kicad-cli")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return;
    }
    let tmp = TempDir::new("route-demo-parity");
    let before_pcb = tmp.path().join("before.kicad_pcb");
    let after_pcb = tmp.path().join("after.kicad_pcb");
    let before_json = tmp.path().join("before.json");
    let after_json = tmp.path().join("after.json");
    fs::write(&before_pcb, &pcb_bytes).unwrap();
    for p in [&before_pcb, &after_pcb] {
        fs::write(p.with_extension("kicad_pro"), &pro_bytes).unwrap();
        fs::write(p.with_extension("kicad_dru"), &dru_bytes).unwrap();
    }
    assert!(Command::new("kicad-cli")
        .args([
            "pcb",
            "drc",
            "--format",
            "json",
            "--severity-all",
            "--all-track-errors",
            "--units",
            "mm",
            "--refill-zones",
            "--save-board",
            "--output"
        ])
        .arg(&before_json)
        .arg(&before_pcb)
        .status()
        .unwrap()
        .success());
    let saved_before_bytes = fs::read(&before_pcb).unwrap();
    let mut exp = export_snapshot_from_bytes(
        &saved_before_bytes,
        Some(&pro_bytes),
        Some(&dru_bytes),
        ExportOptions {
            max_expansions: 100_000,
            zones_refilled: true,
        },
    )
    .unwrap();
    exp.input.source_id = sha256_hex(&pcb_bytes);
    exp.input.routing_options = Some(kicad_route_engine::model::RoutingOptions {
        net_filters: vec!["!SIG_[AB]".to_owned()],
        protect_mode: Some(kicad_route_engine::model::ProtectMode::Existing),
        ..Default::default()
    });
    let net_map: std::collections::BTreeMap<u32, String> = exp
        .input
        .nets
        .iter()
        .filter(|n| n.id != 0)
        .map(|n| (n.id, n.name.clone()))
        .collect();
    let sel_codes = kicad_route_engine::kicad_format::apply::selected_net_codes(
        &net_map,
        exp.input.routing_options.as_ref(),
    )
    .unwrap()
    .unwrap();
    let sel: BTreeSet<String> = sel_codes.iter().map(|c| net_map[c].clone()).collect();
    let expected_sel: BTreeSet<String> = ["/VIN", "GND", "/SIG_A_OUT", "/SIG_B_OUT"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(sel, expected_sel);
    let req_bytes = serde_json::to_vec(&exp.input).unwrap();
    let parsed_inp: Input = serde_json::from_slice(&req_bytes).unwrap();
    let plan = kicad_route_engine::run_with_threads(parsed_inp, 1);
    eprintln!(
        "route_demo plan work_used={} tracks={} vias={}",
        plan.work_used,
        plan.added_tracks.len(),
        plan.added_vias.len()
    );
    assert_eq!(plan.status, Status::Complete);
    let applied = apply_edits_to_pcb_bytes(&pcb_bytes, &plan, &req_bytes).unwrap();
    let drc_pro =
        kicad_route_engine::kicad_format::sidecars::clear_drc_exclusions(&pro_bytes).unwrap();
    fs::write(&after_pcb, &applied.bytes).unwrap();
    fs::write(after_pcb.with_extension("kicad_pro"), &drc_pro).unwrap();
    assert!(Command::new("kicad-cli")
        .args([
            "pcb",
            "drc",
            "--format",
            "json",
            "--severity-all",
            "--all-track-errors",
            "--units",
            "mm",
            "--refill-zones",
            "--save-board",
            "--output"
        ])
        .arg(&after_json)
        .arg(&after_pcb)
        .status()
        .unwrap()
        .success());
    let b_rep = parse_drc_report(&fs::read(&before_json).unwrap()).unwrap();
    let a_rep = parse_drc_report(&fs::read(&after_json).unwrap()).unwrap();
    eprintln!("after unconnected_items: {:?}", a_rep.unconnected_items);
    let b_opens = extract_unconnected_pairs(&b_rep).unwrap();
    let a_opens = extract_unconnected_pairs(&a_rep).unwrap();
    verify_saved_connectivity(
        &saved_before_bytes,
        &fs::read(&after_pcb).unwrap(),
        &b_opens,
        &a_opens,
        Some(&sel),
    )
    .unwrap();
}

#[test]
fn kicad10_attr_teardrop_zone_classification_parity() {
    let pcb = r#"(kicad_pcb
  (version 20241229)
  (generator "pcbnew")
  (general (thickness 1.6))
  (layers
    (0 "F.Cu" signal)
    (31 "B.Cu" signal)
    (44 "Edge.Cuts" user)
  )
  (setup (pad_to_mask_clearance 0))
  (net 0 "")
  (net 1 "SIG")
  (gr_line (start 0 0) (end 20 0) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "10000000-0000-4000-8000-000000000001"))
  (gr_line (start 20 0) (end 20 10) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "10000000-0000-4000-8000-000000000002"))
  (gr_line (start 20 10) (end 0 10) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "10000000-0000-4000-8000-000000000003"))
  (gr_line (start 0 10) (end 0 0) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "10000000-0000-4000-8000-000000000004"))
  (zone
    (net "SIG")
    (layer "F.Cu")
    (hatch none 0.1)
    (priority 30000)
    (attr
      (teardrop
        (type padvia)
      )
    )
    (connect_pads yes (clearance 0))
    (min_thickness 0.0254)
    (fill yes (island_removal_mode 1))
    (polygon
      (pts (xy 2 2) (xy 4 2) (xy 4 4) (xy 2 4))
    )
    (filled_polygon
      (layer "F.Cu")
      (pts (xy 2 2) (xy 4 2) (xy 4 4) (xy 2 4))
    )
  )
)"#;

    assert!(!detect_board_has_copper_zones(pcb.as_bytes()).unwrap());

    let err = export_snapshot_from_bytes(pcb.as_bytes(), None, None, ExportOptions::default())
        .expect_err("pre-existing KiCad 10 attr teardrop zone must be rejected");
    assert!(
        matches!(err, FormatError::Unsupported(ref msg) if msg.contains("teardrop zones are not represented")),
        "unexpected error: {err:?}"
    );

    let snap = parse_board_copper_snapshot(pcb.as_bytes()).unwrap();
    assert!(
        snap.zones.is_empty(),
        "KiCad 10 teardrop zone must not be misclassified as an ordinary copper zone: {:?}",
        snap.zones
    );
    assert_eq!(snap.teardrop_zones.len(), 1);
    assert_eq!(snap.teardrop_zones[0].0, 1);
    assert_eq!(snap.teardrop_zones[0].1, "SIG");

    let copper = extract_refilled_copper(pcb.as_bytes(), [1_000_000, -500_000]).unwrap();
    assert!(
        copper.zones.is_empty(),
        "extract_refilled_copper must not emit fallback-UUID zones for KiCad 10 teardrops: {:?}",
        copper.zones
    );
    assert_eq!(copper.teardrops.len(), 1);
    assert_eq!(copper.teardrops[0].net, 1);
    assert_eq!(copper.teardrops[0].layer, "F.Cu");
    assert!(!copper.teardrops[0].id.is_empty());
    assert_ne!(copper.teardrops[0].id, NIL_UUID);

    let empty_sel = BTreeSet::new();
    let outside = detect_unselected_refill_teardrops(pcb.as_bytes(), &empty_sel).unwrap();
    assert_eq!(outside, vec!["SIG".to_owned()]);
}

#[test]
fn gate2_centering_shift_curved_edge_cuts_and_bounds_mismatch() {
    // Off-origin board at (200, 200)..(220, 220) mm with curved gr_arc Edge.Cuts.
    let pcb = r#"(kicad_pcb
  (version 20241229)
  (generator "pcbnew")
  (general (thickness 1.6))
  (layers
    (0 "F.Cu" signal)
    (31 "B.Cu" signal)
    (44 "Edge.Cuts" user)
  )
  (setup (pad_to_mask_clearance 0))
  (net 0 "")
  (net 1 "SIG")
  (gr_line (start 200 200) (end 220 200) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "70000000-0000-4000-8000-000000000001"))
  (gr_line (start 220 200) (end 220 220) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "70000000-0000-4000-8000-000000000002"))
  (gr_arc (start 220 220) (mid 210 225) (end 200 220) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "70000000-0000-4000-8000-000000000003"))
  (gr_line (start 200 220) (end 200 200) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "70000000-0000-4000-8000-000000000004"))
  (footprint "R1" (layer "F.Cu") (at 205 210) (uuid "70000000-0000-4000-8000-000000000010")
    (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask") (net 1 "SIG") (uuid "70000000-0000-4000-8000-000000000011"))
  )
  (footprint "R2" (layer "F.Cu") (at 215 210) (uuid "70000000-0000-4000-8000-000000000020")
    (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask") (net 1 "SIG") (uuid "70000000-0000-4000-8000-000000000021"))
  )
)"#;
    let shift = [-210_000_000_i64, -212_500_000_i64];
    let snap = parse_board_copper_snapshot(pcb.as_bytes()).unwrap();
    let mut shifted_pads = snap.pads.clone();
    for p in &mut shifted_pads {
        p.at[0] += shift[0];
        p.at[1] += shift[1];
    }
    let req = Input {
        version: kicad_route_engine::model::INPUT_VERSION,
        source_id: sha256_hex(pcb.as_bytes()),
        layer: "F.Cu".into(),
        bounds: kicad_route_engine::model::Bounds {
            min: [200_000_000 + shift[0], 200_000_000 + shift[1]],
            max: [220_000_000 + shift[0], 225_000_000 + shift[1]],
        },
        board_outline: None,
        layers: vec!["F.Cu".into(), "B.Cu".into()],
        nets: vec![Net {
            id: 1,
            name: "SIG".into(),
        }],
        pads: shifted_pads,
        holes: Vec::new(),
        tracks: Vec::new(),
        vias: Vec::new(),
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        rule_areas: Vec::new(),
        zones: Vec::new(),
        rules: kicad_route_engine::model::Rules {
            width_nm: 250_000,
            clearance_nm: 200_000,
            grid_nm: 50_000,
            edge_clearance_nm: 200_000,
            hole_clearance_nm: 0,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        },
        board_design_settings: None,
        project_rules: None,
        custom_rules: None,
        effective_rules: None,
        max_expansions: 100_000,
        limits: kicad_route_engine::model::Limits::default(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    let req_bytes = serde_json::to_vec(&req).unwrap();
    let plan = Output {
        version: RESULT_VERSION,
        source_id: sha256_hex(pcb.as_bytes()),
        request_sha256: Some(sha256_hex(&req_bytes)),
        status: Status::Complete,
        work_used: 0,
        expanded_states: 0,
        reason: None,
        added_tracks: vec![Track {
            id: "70000000-0000-4000-8000-000000000099".into(),
            net: 1,
            start: [205_000_000 + shift[0], 210_000_000 + shift[1]],
            end: [215_000_000 + shift[0], 210_000_000 + shift[1]],
            width_nm: 250_000,
            locked: false,
            layer: "F.Cu".into(),
        }],
        added_vias: Vec::new(),
        removed_track_ids: Vec::new(),
        diff_pairs: Vec::new(),
        bus_groups: Vec::new(),
    };
    let applied = apply_edits_to_pcb_bytes(pcb.as_bytes(), &plan, &req_bytes).unwrap();
    assert_eq!(applied.centering_shift, shift);
    let written = std::str::from_utf8(&applied.bytes).unwrap();
    assert!(
        written.contains("(start 205 210) (end 215 210)"),
        "inverse centering shift not applied:\n{written}"
    );

    // Mismatched bounds must fail with FormatError::Invalid rather than silently zeroing shift.
    let mut bad_req = req;
    bad_req.bounds.max[0] += 5_000_000;
    let bad_req_bytes = serde_json::to_vec(&bad_req).unwrap();
    let mut bad_plan = plan;
    bad_plan.request_sha256 = Some(sha256_hex(&bad_req_bytes));
    let err = apply_edits_to_pcb_bytes(pcb.as_bytes(), &bad_plan, &bad_req_bytes)
        .err()
        .expect("mismatched bounds must be rejected");
    assert!(matches!(err, FormatError::Invalid(_)), "got {err:?}");
}

#[test]
fn empty_title_fields_have_no_copper_or_mask_strokes() {
    let label = r#"(gr_text "${REVISION}" (at 12 11 0) (layer "B.Cu")
        (uuid "12000000-0000-4000-8000-000000000001")
        (effects (font (size 0.8 0.8) (thickness 0.12)) (justify left bottom mirror)))"#;
    let export = |version: &str, title: &str, drawing: &str| {
        let header = minimal_board_header().replace("20260206", version);
        let pro = br#"{"text_variables":{"REVISION":"shadow","COMMENT9":"project"}}"#;
        let source = format!("{header}{title}{drawing})");
        export_snapshot_from_bytes(source.as_bytes(), Some(pro), None, ExportOptions::default())
    };
    for version in ["20260206", "20241229"] {
        for layer in ["F.Cu", "B.Cu", "F.Mask", "B.Mask"] {
            for (title, field) in [
                ("", "REVISION"),
                (r#"(title_block (rev "") (comment 9 "B"))"#, "REVISION"),
                (r#"(title_block (rev "A") (comment 9 ""))"#, "COMMENT9"),
                (r#"(title_block (title "Board"))"#, "ISSUE_DATE"),
            ] {
                let drawing = label.replace("B.Cu", layer).replace("REVISION", field);
                let board = export(version, title, &drawing).unwrap();
                assert!(board.input.graphics.is_empty() && board.input.mask_apertures.is_empty());
            }
        }
    }

    for (version, title, drawing) in [
        ("20251028", "", label.to_owned()),
        ("20260206", r#"(title_block (rev "A"))"#, label.to_owned()),
        (
            "20260206",
            "",
            label.replace("(font", r#"(font (face "Other")"#),
        ),
        (
            "20260206",
            "",
            label.replace("(at", r#"(render_cache "old" 0) (at"#),
        ),
        ("20260206", "", label.replace("(at", "(at 5 6) (at")),
        (
            "20260206",
            "",
            label.replace(r#""B.Cu""#, r#""B.Cu" knockout"#),
        ),
    ] {
        assert!(
            matches!(
                export(version, title, &drawing),
                Err(FormatError::Fallback(FallbackReason::CopperOrMaskText, _))
            ),
            "{drawing}"
        );
    }
    for title in [
        r#"(title_block (rev "${REVISION}"))"#,
        r#"(title_block (rev "R@{1+1}"))"#,
        r#"(title_block (rev "") (rev ""))"#,
        r#"(variants (variant "Prototype"))"#,
    ] {
        assert!(
            matches!(
                export("20260206", title, label),
                Err(FormatError::Unsupported(_))
            ),
            "{title}"
        );
    }
    assert!(matches!(
        export("20260206", "", &label.replace("B.Cu", "In1.Cu")),
        Err(FormatError::Unsupported(_))
    ));
}

#[test]
fn board_title_block_text_requires_literal_fields_and_native_strokes() {
    use kicad_route_engine::kicad_format::export::precheck_board;

    let check = |title: &str, token: &str| {
        let source =
            format!(r#"(kicad_pcb {title} (gr_text "{token}" (at 1 2) (layer "B.Mask")))"#);
        let root = parse_single_root(&source, false).unwrap();
        precheck_board(&root, ExportOptions::default())
    };
    let fixed = r#"(title_block (title "Device") (date "2025-09-01") (rev "B")
                     (company "Company") (comment 1 "ok") (comment 9 "ok"))"#;
    for field in [
        "${TITLE}",
        "${COMPANY}",
        "${REVISION}",
        "${ISSUE_DATE}",
        "${COMMENT1}",
        "${COMMENT5}",
        "${COMMENT9}",
    ] {
        for title in [fixed, "", r#"(property "REVISION" "cached value")"#] {
            assert!(matches!(
                check(title, field),
                Err(FormatError::Fallback(FallbackReason::CopperOrMaskText, _))
            ));
        }
    }
    for (title, token) in [
        (fixed, "Rev ${REVISION}"),
        (fixed, "${COMMENT0}"),
        (fixed, "${COMMENT10}"),
        (fixed, "${CURRENT_DATE}"),
        (r#"(title_block (comment 9 "${FILEPATH}"))"#, "${COMMENT9}"),
        (r#"(title_block (title "${TITLE}"))"#, "${TITLE}"),
        (r#"(title_block (date "CURRENT_DATE"))"#, "${ISSUE_DATE}"),
        (r#"(title_block (rev "R@{1+1}"))"#, "${REVISION}"),
        (r#"(title_block (rev "A") (rev "B"))"#, "${REVISION}"),
        (
            r#"(title_block) (title_block (rev "${PROJECTNAME}"))"#,
            "${REVISION}",
        ),
        (r#"(variants (variant "Prototype"))"#, "${REVISION}"),
    ] {
        assert!(
            matches!(check(title, token), Err(FormatError::Unsupported(_))),
            "{title} {token}"
        );
    }
}

#[test]
fn gate2_text_variables_buried_vias_dp_mutual_module_and_pro_null_parity() {
    // 1. Text variables on silkscreen (${FILEPATH}) and hidden/visible copper/mask.
    let base_4l = r#"(kicad_pcb
  (version 20241229)
  (generator "pcbnew")
  (general (thickness 1.6))
  (layers
    (0 "F.Cu" signal)
    (1 "In1.Cu" signal)
    (2 "In2.Cu" signal)
    (31 "B.Cu" signal)
    (37 "F.SilkS" user)
    (44 "Edge.Cuts" user)
  )
  (setup (pad_to_mask_clearance 0))
  (net 0 "")
  (net 1 "A_P")
  (net 2 "A_N")
  (net 3 "B_P")
  (net 4 "B_N")
  (gr_line (start 0 0) (end 30 0) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "80000000-0000-4000-8000-000000000001"))
  (gr_line (start 30 0) (end 30 20) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "80000000-0000-4000-8000-000000000002"))
  (gr_line (start 30 20) (end 0 20) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "80000000-0000-4000-8000-000000000003"))
  (gr_line (start 0 20) (end 0 0) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "80000000-0000-4000-8000-000000000004"))
"#;
    let silk_filepath = format!(
        "{base_4l}  (gr_text \"${{FILEPATH}}\" (at 5 5) (layer \"F.SilkS\") (uuid \"80000000-0000-4000-8000-000000000010\"))\n)"
    );
    let err = export_snapshot_from_bytes(
        silk_filepath.as_bytes(),
        None,
        None,
        ExportOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(err, FormatError::Unsupported(ref m) if m.contains("absolute PCB path")));

    let silk_alias = format!(
        "{base_4l}  (gr_text \"${{LEGEND}}\" (at 5 5) (layer \"F.SilkS\") (uuid \"80000000-0000-4000-8000-000000000011\"))\n)"
    );
    let pro_filepath = br#"{"meta":{"version":1},"text_variables":{"LEGEND":"${FILEPATH}"}}"#;
    let err2 = export_snapshot_from_bytes(
        silk_alias.as_bytes(),
        Some(pro_filepath),
        None,
        ExportOptions::default(),
    )
    .unwrap_err();
    assert!(
        matches!(err2, FormatError::Unsupported(ref m) if m.contains("80000000-0000-4000-8000-000000000011") && m.contains("absolute PCB path"))
    );

    let pro_projname = br#"{"meta":{"version":1},"text_variables":{"LEGEND":"${PROJECTNAME}"}}"#;
    assert!(export_snapshot_from_bytes(
        silk_alias.as_bytes(),
        Some(pro_projname),
        None,
        ExportOptions::default(),
    )
    .is_ok());

    let hidden_cu = format!(
        "{base_4l}  (gr_text \"${{PROJECTNAME}}\" (at 5 5) (layer \"F.Cu\") (effects (hide yes)) (uuid \"80000000-0000-4000-8000-000000000012\"))\n)"
    );
    let err3 =
        export_snapshot_from_bytes(hidden_cu.as_bytes(), None, None, ExportOptions::default())
            .unwrap_err();
    assert!(
        matches!(err3, FormatError::Unsupported(ref m) if m.contains("${PROJECTNAME}") && m.contains("F.Cu"))
    );

    let mask_field = format!(
        "{base_4l}  (footprint \"R1\" (layer \"F.Cu\") (at 10 10) (attr allow_soldermask_bridges) (uuid \"80000000-0000-4000-8000-000000000020\")\n    (property \"Value\" \"${{ALIAS}}\" (at 0 0) (layer \"B.Mask\") (uuid \"80000000-0000-4000-8000-000000000021\"))\n  )\n)"
    );
    let err4 =
        export_snapshot_from_bytes(mask_field.as_bytes(), None, None, ExportOptions::default())
            .unwrap_err();
    assert!(
        matches!(err4, FormatError::Unsupported(ref m) if m.contains("80000000-0000-4000-8000-000000000021") && m.contains("${ALIAS}"))
    );

    // 2. Buried via parse + apply roundtrip, plus .kicad_pro null & solder_mask_* propagation.
    let buried_pcb = format!(
        "{base_4l}  (via buried (at 15 10) (size 0.5) (drill 0.25) (layers \"In1.Cu\" \"In2.Cu\") (net 1) (uuid \"80000000-0000-4000-8000-000000000030\"))\n)"
    );
    let minimal_pcb = format!(
        "{}",
        buried_pcb.replace("(setup (pad_to_mask_clearance 0))", "(setup)")
    );
    let pro_null_and_mask = br#"{
      "meta": {"version": 1},
      "board": {"design_settings": {"rules": {
        "allow_blind_buried_vias": true,
        "min_track_width": null,
        "solder_mask_expansion": 0.08,
        "solder_mask_min_width": 0.05,
        "solder_mask_to_copper_clearance": 0.04
      }}},
      "net_settings": {"classes": [{"name": "Default", "clearance": 0.2, "track_width": 0.25, "diff_pair_width": 0.35, "via_diameter": 0.6, "via_drill": 0.3}]}
    }"#;
    let exp = export_snapshot_from_bytes(
        minimal_pcb.as_bytes(),
        Some(pro_null_and_mask),
        None,
        ExportOptions::default(),
    )
    .unwrap();
    assert_eq!(exp.input.vias.len(), 1);
    assert_eq!(exp.input.vias[0].kind, ViaKind::BlindBuried);
    let bds = exp.input.board_design_settings.as_ref().unwrap();
    assert_eq!(bds.min_track_width_nm, 200_000);
    assert_eq!(bds.solder_mask_expansion_nm, 80_000);
    assert_eq!(bds.solder_mask_min_width_nm, 50_000);
    assert_eq!(bds.solder_mask_to_copper_clearance_nm, 40_000);

    let req_bytes = serde_json::to_vec(&exp.input).unwrap();
    let plan = Output {
        version: RESULT_VERSION,
        source_id: sha256_hex(minimal_pcb.as_bytes()),
        request_sha256: Some(sha256_hex(&req_bytes)),
        status: Status::Complete,
        work_used: 0,
        expanded_states: 0,
        reason: None,
        added_tracks: Vec::new(),
        added_vias: vec![
            Via {
                id: "80000000-0000-4000-8000-000000000031".into(),
                net: 1,
                at: [18_000_000, 10_000_000],
                diameter_nm: 600_000,
                drill_nm: 300_000,
                start_layer: "In1.Cu".into(),
                end_layer: "In2.Cu".into(),
                kind: ViaKind::BlindBuried,
                locked: false,
            },
            Via {
                id: "80000000-0000-4000-8000-000000000032".into(),
                net: 1,
                at: [20_000_000, 10_000_000],
                diameter_nm: 600_000,
                drill_nm: 300_000,
                start_layer: "F.Cu".into(),
                end_layer: "In1.Cu".into(),
                kind: ViaKind::BlindBuried,
                locked: false,
            },
        ],
        removed_track_ids: Vec::new(),
        diff_pairs: Vec::new(),
        bus_groups: Vec::new(),
    };
    let applied = apply_edits_to_pcb_bytes(minimal_pcb.as_bytes(), &plan, &req_bytes).unwrap();
    let out_str = std::str::from_utf8(&applied.bytes).unwrap();
    assert!(out_str.contains("(via buried (at 18 10)"), "{out_str}");
    assert!(out_str.contains("(via blind (at 20 10)"), "{out_str}");

    // 3. Mutual DpCoupledNet verification: A_P paired with B_N must NOT get diff_pair_width floor.
    let mut dp_inp = exp.input.clone();
    dp_inp.routing_options = Some(RoutingOptions {
        diff_pairs_mode: Some(kicad_route_engine::model::DiffPairsMode::Auto),
        ..Default::default()
    });
    let eff = resolve_effective_rules(&mut dp_inp).unwrap();
    let mismatched_pair = vec![kicad_route_engine::model::RoutedPair {
        pos_net: 1,
        neg_net: 4,
        pos_name: "A_P".into(),
        neg_name: "B_N".into(),
        class_name: "Default".into(),
        width_nm: 350_000,
        gap_nm: 250_000,
        class_width_nm: 350_000,
        impedance: None,
        disposition: kicad_route_engine::model::PairDisposition::Coupled,
    }];
    let matched_pair = vec![kicad_route_engine::model::RoutedPair {
        pos_net: 1,
        neg_net: 2,
        pos_name: "A_P".into(),
        neg_name: "A_N".into(),
        class_name: "Default".into(),
        width_nm: 350_000,
        gap_nm: 250_000,
        class_width_nm: 350_000,
        impedance: None,
        disposition: kicad_route_engine::model::PairDisposition::Coupled,
    }];
    let non_dp_track = Track {
        id: "80000000-0000-4000-8000-000000000040".into(),
        net: 1,
        start: [5_000_000, 5_000_000],
        end: [10_000_000, 5_000_000],
        width_nm: 250_000,
        locked: false,
        layer: "F.Cu".into(),
    };
    assert!(verify_added_copper_sizes(
        &dp_inp,
        &eff,
        &[non_dp_track.clone()],
        &[],
        &mismatched_pair
    )
    .is_ok());
    assert!(verify_added_copper_sizes(&dp_inp, &eff, &[non_dp_track], &[], &matched_pair).is_err());

    // 4. Legacy (module ...) pad extraction in parse_board_copper_snapshot.
    let legacy_mod = format!(
        "{base_4l}  (module \"R1\" (layer \"F.Cu\") (at 10 10)\n    (pad \"1\" smd rect (at 0 0) (size 1 1) (layers \"F.Cu\" \"F.Mask\") (net 1 \"A_P\") (uuid \"80000000-0000-4000-8000-000000000050\"))\n  )\n)"
    );
    let mod_snap = parse_board_copper_snapshot(legacy_mod.as_bytes()).unwrap();
    assert_eq!(mod_snap.pads.len(), 1);
    assert_eq!(mod_snap.pads[0].id, "80000000-0000-4000-8000-000000000050");
}

#[test]
fn net_tie_saved_copper_cannot_be_removed_reassigned_or_moved() {
    let source = format!(
        r#"{}(footprint "Tie" (layer "F.Cu") (at 10 10)
        (uuid "70000000-0000-4000-8000-000000000001")
        (property "Reference" "NT1" (at 0 -2 0) (layer "F.SilkS"))
        (net_tie_pad_groups "A,B")
        (fp_poly (pts (xy -1 -0.1) (xy 1 -0.1) (xy 1 0.1) (xy -1 0.1))
            (stroke (width 0) (type solid)) (fill yes) (layer "F.Cu")
            (uuid "70000000-0000-4000-8000-000000000002"))
        (pad "A" smd circle (at -1 0) (size 0.4 0.4) (layers "F.Cu")
            (net "A") (uuid "70000000-0000-4000-8000-000000000003"))
        (pad "B" smd circle (at 1 0) (size 0.4 0.4) (layers "F.Cu")
            (net "B") (uuid "70000000-0000-4000-8000-000000000004"))))"#,
        minimal_board_header()
    );
    let req = export_snapshot_from_bytes(source.as_bytes(), None, None, ExportOptions::default())
        .unwrap()
        .input;
    let bytes = serde_json::to_vec(&req).unwrap();
    let mut result = Output {
        version: RESULT_VERSION,
        source_id: req.source_id.clone(),
        status: Status::Complete,
        request_sha256: Some(sha256_hex(&bytes)),
        added_tracks: Vec::new(),
        added_vias: Vec::new(),
        bus_groups: Vec::new(),
        diff_pairs: Vec::new(),
        removed_track_ids: Vec::new(),
        expanded_states: 0,
        work_used: 0,
        reason: None,
    };
    let applied = apply_edits_to_pcb_bytes(source.as_bytes(), &result, &bytes).unwrap();
    let saved = String::from_utf8(applied.bytes).unwrap();
    let verify = |pcb: &str| {
        let a = verify_saved_route(
            source.as_bytes(),
            pcb.as_bytes(),
            &[],
            &[],
            None,
            &req,
            &result,
        );
        let b = extract_route_refill(pcb.as_bytes(), applied.centering_shift, &req, &result);
        let c = verify_saved_connectivity(source.as_bytes(), pcb.as_bytes(), &[], &[], None);
        [a.is_ok(), b.is_ok(), c.is_ok()]
    };
    assert_eq!(verify(&saved), [true; 3]);
    let old = "70000000-0000-4000-8000-000000000001";
    let other = "70000000-0000-4000-8000-000000000008";
    assert_eq!(saved.matches(old).count(), 1);
    assert!(!saved.contains(other));
    assert_eq!(
        verify(&saved.replace(old, other)),
        [false; 3],
        "net tie parent ID"
    );
    for (old, new) in [
        ("(net_tie_pad_groups \"A,B\")", ""),
        ("(net \"B\")", "(net \"A\")"),
        ("(xy -1 0.1)", "(xy -1 0.099999)"),
        ("(at 1 0)", "(at 1.000001 0)"),
        ("(size 0.4 0.4)", "(size 0.38 0.38)"),
        ("(at 10 10)", "(at 10 10.000001)"),
        (
            "70000000-0000-4000-8000-000000000002",
            "70000000-0000-4000-8000-000000000009",
        ),
    ] {
        assert!(saved.contains(old));
        assert_eq!(verify(&saved.replace(old, new)), [false; 3], "{old}");
    }
    let mut changed = serde_json::to_value(&req).unwrap();
    changed["components"][0]
        .as_object_mut()
        .unwrap()
        .remove("net_tie")
        .unwrap();
    let other = serde_json::to_vec(&changed).unwrap();
    result.request_sha256 = Some(sha256_hex(&other));
    assert!(apply_edits_to_pcb_bytes(source.as_bytes(), &result, &other).is_err());
    let stripped: Input = serde_json::from_slice(&other).unwrap();
    let missing = saved.replace("(net_tie_pad_groups \"A,B\")", "");
    assert_ne!(missing, saved);
    assert!(
        verify_saved_route(
            source.as_bytes(),
            missing.as_bytes(),
            &[],
            &[],
            None,
            &stripped,
            &result,
        )
        .is_err(),
        "source tie missing from both request and candidate"
    );
}

#[test]
fn stackup_sheets_preserve_height_material_order_and_series_permittivity() {
    use kicad_route_engine::{kicad_format::export::parse_stackup_from_bytes, model::StackupKind};
    let text = r#"(kicad_pcb (setup (stackup
      (layer "dielectric 1" (type "prepreg")
        (thickness 0.060 locked) (material "A") (epsilon_r 3)
        addsublayer (thickness 0.140) (material "B") (epsilon_r 5))
      (layer "dielectric 2" (type "core")
        (thickness 0.03) (material "2116") (epsilon_r 1)
        addsublayer (thickness 0.14) (material "2116") (epsilon_r 4.5)
        addsublayer (thickness 0.03) (material "2116") (epsilon_r 1))
      (layer "dielectric 3" (type "core") (thickness 0.2)
        (material "addsublayer") (epsilon_r 4.2))
    )))"#;
    let layers = parse_stackup_from_bytes(text.as_bytes()).unwrap();
    assert_eq!(layers.len(), 3);
    assert_eq!(layers[0].kind, StackupKind::Prepreg);
    assert_eq!(layers[0].thickness_nm, 200_000);
    assert!((layers[0].epsilon_r.unwrap() - 25.0 / 6.0).abs() < 1e-13);
    assert_eq!(layers[0].material.as_deref(), Some("A + B"));
    assert_eq!(layers[1].kind, StackupKind::Core);
    assert_eq!(layers[1].thickness_nm, 200_000);
    assert_eq!(layers[1].epsilon_r, Some(4.5));
    assert_eq!(layers[1].material.as_deref(), Some("2116"));
    assert_eq!(layers[2].material.as_deref(), Some("addsublayer"));
    assert_eq!(layers[2].epsilon_r, Some(4.2));
}

#[test]
fn stackup_sheets_reject_ambiguous_and_nonpositive_thickness() {
    use kicad_route_engine::kicad_format::export::parse_stackup_from_bytes;
    for body in [
        "(type core) addsublayer (thickness .2)",
        "(type core) (thickness .1) addsublayer",
        "(type core) (thickness .1) addsublayer addsublayer (thickness .2)",
        "(type core) (thickness .1) (thickness .2) addsublayer (thickness .3)",
        "(type core) (thickness -.01) addsublayer (thickness .1)",
        "(type core) (thickness 0) addsublayer (thickness .1)",
        "(type prepreg) (thickness 200) addsublayer (thickness .1)",
        "(type copper) (thickness .02) addsublayer (thickness .01)",
    ] {
        let board = format!("(kicad_pcb (setup (stackup (layer X {body}))))");
        assert!(
            matches!(
                parse_stackup_from_bytes(board.as_bytes()),
                Err(FormatError::Unsupported(s)) if s.contains("sheet")
            ),
            "{body}"
        );
    }
}
