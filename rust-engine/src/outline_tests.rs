use super::*;
use serde_json::json;

const NOTCH: OutlineCurve = OutlineCurve::Arc {
    start: [-5_000_000, 0],
    mid: [0, 5_000_000],
    end: [5_000_000, 0],
};

pub(super) fn notch() -> Input {
    // A 5 mm semicircular cutout. Deliberately coarse containment chords
    // expose the gap between polygon and circular clearance.
    serde_json::from_value(json!({
        "version":1, "source_id":"1".repeat(64), "layer":"F.Cu",
        "layers":["F.Cu","In1.Cu","In2.Cu","B.Cu"],
        "bounds":{"min":[-10_000_000,0],"max":[10_000_000,10_000_000]},
        "rules":{"width_nm":200_000,"grid_nm":10_000,"clearance_nm":100_000,
                 "edge_clearance_nm":75_000},
        "nets":[{"id":1,"name":"signal"}], "pads":[], "tracks":[], "max_expansions":1000,
        "board_outline":{"polygons":[{"outer":[[-10_000_000,0],[-5_000_000,0],
            [0,5_000_000],[5_000_000,0],[10_000_000,0],[10_000_000,10_000_000],[-10_000_000,10_000_000]]}],
            "curves":[NOTCH]}
    })).unwrap()
}

#[test]
fn arc_clearance_checks_the_whole_track_and_via_annulus() {
    let mut input = notch();
    let a = [2_810_000, 4_470_000];
    let b = [4_470_000, 2_810_000];
    // At a 3:4 radial offset, a 0.6 mm via at radius 5.35 mm leaves
    // 50 um clearance, below the required 75 um. Both track ends are clear.
    let via = [3_210_000, 4_280_000];
    let check_via = |e: &Engine, at| e.legal_via(1, at, 0, 3, ViaKind::Through, &[]).unwrap();
    let engine = Engine::new(input.clone()).unwrap();
    assert_eq!(check_via(&engine, via), None);
    assert_eq!(
        check_via(&engine, [3_300_000, 4_400_000]),
        Some((600_000, 300_000))
    );
    assert!(!engine.legal_edge_on(1, 0, a, b).unwrap());
    assert!(!engine.legal_edge_on(1, 3, b, a).unwrap());
    for p in [a, b] {
        assert!(engine.legal_edge_on(1, 0, p, [p[0], 6_000_000]).unwrap());
    }

    let mut blind = input.clone();
    let mut rules = rules::resolve_effective_rules(&mut blind).unwrap();
    rules.minimums.allow_blind_buried_vias = true;
    rules.allow_blind_buried_vias = true;
    blind.effective_rules = Some(rules);
    let blind = Engine::new(blind).unwrap();
    for (at, clear) in [(via, false), ([3_300_000, 4_400_000], true)] {
        assert_eq!(
            blind
                .legal_via(1, at, 0, 1, ViaKind::BlindBuried, &[])
                .unwrap()
                .is_some(),
            clear
        );
    }

    input.board_outline.as_mut().unwrap().curves.clear();
    let old = serde_json::to_value(&input).unwrap();
    assert!(old["board_outline"].get("curves").is_none());
    let legacy = Engine::new(serde_json::from_value(old).unwrap()).unwrap();
    assert!(check_via(&legacy, via).is_some());
    assert!(legacy.legal_edge_on(1, 0, a, b).unwrap());
}

#[test]
fn arc_extremum_outside_all_chord_boxes_is_still_checked() {
    let mid = [3_000_000, 4_000_000];
    for sign in [-1, 1] {
        let mut input = notch();
        let outline = input.board_outline.as_mut().unwrap();
        outline.polygons[0].outer[2] = mid;
        let start = [sign * 5_000_000, 0];
        let end = [-start[0], 0];
        outline.curves[0] = OutlineCurve::Arc { start, mid, end };
        // None of the subdivision rays hits the top of the circle.
        let (chords, sag) = geometry::arc_to_conservative_chords(start, mid, end);
        let high = chords.iter().map(|p| p[1]).max().unwrap();
        assert!(high < 4_999_999 && high + sag >= 5_000_000);
        let engine = Engine::new(input).unwrap();
        let legal = |y| {
            engine
                .legal_edge_on(1, 0, [-1_000_000, y], [1_000_000, y])
                .unwrap()
        };
        assert!(!legal(5_174_999));
        assert!(legal(5_175_000 + sag));
    }
}

#[test]
fn circle_cutout_respects_exact_clearance_and_one_nm_steps() {
    let mut input = notch();
    input.bounds.min[1] = -10_000_000;
    input.board_outline = Some(BoardOutline {
        polygons: vec![OutlinePolygon {
            outer: vec![
                [-10_000_000, -10_000_000],
                [10_000_000, -10_000_000],
                [10_000_000, 10_000_000],
                [-10_000_000, 10_000_000],
            ],
            holes: vec![vec![
                [0, -5_000_000],
                [5_000_000, 0],
                [0, 5_000_000],
                [-5_000_000, 0],
            ]],
        }],
        curves: vec![OutlineCurve::Circle {
            center: [0, 0],
            radius_nm: 5_000_000,
        }],
    });
    let engine = Engine::new(input).unwrap();
    for delta in [-1, 0, 1] {
        let via = [3_225_000 + delta, 4_300_000];
        assert_eq!(
            engine
                .legal_via(1, via, 0, 3, ViaKind::Through, &[])
                .unwrap()
                .is_some(),
            delta >= 0
        );
        let a = [3_105_000 + delta, 4_140_000];
        assert_eq!(
            engine.legal_edge_on(1, 0, a, [a[0], 6_000_000]).unwrap(),
            delta >= 0
        );
    }
}

#[test]
fn invalid_or_oversized_outline_curves_fail_before_indexing() {
    for curve in [
        OutlineCurve::Circle {
            center: [0, 0],
            radius_nm: 0,
        },
        OutlineCurve::Circle {
            center: [i64::MIN, 0],
            radius_nm: 1,
        },
        OutlineCurve::Arc {
            start: [0, 0],
            mid: [1, 0],
            end: [0, 0],
        },
        OutlineCurve::Arc {
            start: [0, 0],
            mid: [1, i64::MAX],
            end: [1, 1],
        },
    ] {
        let mut input = notch();
        input.board_outline.as_mut().unwrap().curves = vec![curve];
        assert_eq!(input.validate().unwrap_err().status, Status::Invalid);
    }
    let mut input = notch();
    input.board_outline.as_mut().unwrap().curves = vec![NOTCH; 1025];
    assert_eq!(
        input.validate().unwrap_err().status,
        Status::AdmissionExceeded
    );
}
