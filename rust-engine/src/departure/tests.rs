use super::*;
use crate::{
    negotiate::{CongestionHistory, TrialBudget},
    Input, Status,
};
use serde_json::json;

const ORIGIN: Point = [2_500_000, 2_500_000];
const EDGE: Point = [960_000, 720_000];

fn shifted(p: Point, v: Point, factor: i64) -> Point {
    std::array::from_fn(|i| p[i] + v[i] * factor)
}

// A 1.2 x 0.3 mm land on a 3:4:5 axis between neighbours on a
// 0.46 mm pitch. A 0.4 mm trace has 10 um of free room per side.
fn land(i: u32, net: u32, center: Point) -> Pad {
    let at = |x, y| {
        shifted(
            shifted(center, [480_000, 360_000], x),
            [-90_000, 120_000],
            y,
        )
    };
    serde_json::from_value(json!({
        "id": format!("10000000-0000-4000-8000-{i:012}"), "net":net, "at":center,
        "layers":["F.Cu"], "shape":{"kind":"convex_polygon", "radius_nm":0,
            "vertices":[at(-1,-1),at(1,-1),at(1,1),at(-1,1)]}
    }))
    .unwrap()
}

fn fixture() -> Input {
    let step = [-276_000, 368_000];
    let mut end = land(2, 1, shifted(ORIGIN, EDGE, 4));
    end.shape = Shape::Circle { radius_nm: 300_000 };
    serde_json::from_value(json!({
        "version":1,"source_id":"1".repeat(64),"layer":"F.Cu",
        "bounds":{"min":[0,0],"max":[8_000_000,8_000_000]},
        "rules":{"width_nm":400_000,"grid_nm":250_000,"clearance_nm":100_000,"edge_clearance_nm":0},
        "nets":[{"id":1,"name":"A"},{"id":2,"name":"B"}],
        "pads":[land(1,1,ORIGIN),end,
                land(3,2,shifted(ORIGIN,step,1)),land(4,2,shifted(ORIGIN,step,-1))],
        "tracks":[], "max_expansions":10000
    }))
    .unwrap()
}

#[test]
fn accepts_only_narrow_rotated_rectangles_on_one_face() {
    let mut p = land(1, 1, ORIGIN);
    assert!(Axis::narrow(&p, 300_000).is_none());
    assert!(Axis::narrow(&p, 1_200_000).is_none());
    let axis = Axis::narrow(&p, 400_000).unwrap();
    assert_eq!(axis.edge, EDGE);
    assert_eq!(axis.project(4), (shifted(ORIGIN, [4, 3], 1), 0));
    assert_eq!(axis.project(-4), (shifted(ORIGIN, [4, 3], -1), 0));
    assert_eq!(axis.project(3).0, shifted(ORIGIN, [3, 2], 1));
    p.layers.push("B.Cu".into());
    assert!(Axis::narrow(&p, 400_000).is_none());
    p.layers.pop();
    if let Shape::ConvexPolygon { vertices, .. } = &mut p.shape {
        vertices.rotate_left(2);
    }
    assert_eq!(Axis::narrow(&p, 400_000).unwrap().edge, EDGE);
    if let Shape::ConvexPolygon { vertices, .. } = &mut p.shape {
        vertices[2][1] += 100;
        vertices[3][1] += 100;
    }
    // Opposite edges still match, but the corners are no longer square.
    assert!(Axis::narrow(&p, 400_000).is_none());
}

#[test]
fn oblique_departure_uses_clearance_checked_copper_and_budget() {
    let engine = Engine::new(fixture()).unwrap();
    assert!(engine.narrow_pad_nets.contains(&1));
    let groups = engine.components(1).unwrap();
    assert_eq!(groups.len(), 2);
    for x in -1..=1 {
        for y in -1..=1 {
            if x != 0 || y != 0 {
                assert!(!engine
                    .legal_edge_on(1, 0, ORIGIN, shifted(ORIGIN, [x, y], 250_000))
                    .unwrap());
            }
        }
    }
    let mut used = 0;
    let before = engine.work.used();
    let path = engine
        .departure(1, &groups, &mut used, &mut TrialBudget::fixed(1))
        .unwrap()
        .unwrap();
    let PathEdge::Track { start, end, layer } = path else {
        panic!()
    };
    assert_eq!((start, end, layer), (ORIGIN, shifted(ORIGIN, EDGE, 1), 0));
    assert!(engine.legal_edge_on(1, 0, start, end).unwrap());
    assert_eq!(used, 1);
    assert!(engine.work.used() > before);
    assert!(engine
        .departure(1, &groups, &mut used, &mut TrialBudget::fixed(1))
        .unwrap()
        .is_none());
    assert_eq!(used, 1);
    assert!(!engine.copper.has_generated_for_net(1));
}

#[test]
fn blocked_pad_exhausts_only_the_allowed_probes() {
    let mut input = fixture();
    for (i, dir) in [(5, -1), (6, 1)] {
        let mut p = land(i, 2, shifted(ORIGIN, EDGE, dir));
        p.shape = Shape::Circle { radius_nm: 175_000 };
        input.pads.push(p);
    }
    let engine = Engine::new(input).unwrap();
    let groups = engine.components(1).unwrap();
    let mut used = 3;
    assert!(engine
        .departure(1, &groups, &mut used, &mut TrialBudget::fixed(11))
        .unwrap()
        .is_none());
    assert_eq!(used, 11);
    assert!(!engine.copper.has_generated_for_net(1));
}

#[test]
fn incomplete_departure_is_not_a_branch_to_retain() {
    let mut engine = Engine::new(fixture()).unwrap();
    let mut used = 0;
    let mut budget = TrialBudget::fixed(1);
    budget.retain_completed_branches = true;
    let result = engine.route_net_negotiated_with_budget(
        1,
        &mut budget,
        &mut used,
        &CongestionHistory::new(),
    );
    assert!(result.is_err());
    assert_eq!(used, 1);
    assert!(!engine.copper.has_generated_for_net(1));
    assert_eq!(engine.components(1).unwrap().len(), 2);
}

#[test]
fn charged_search_stops_at_the_work_limit() {
    let mut engine = Engine::new(fixture()).unwrap();
    engine.work.set_max_work(engine.work.used() + 100);
    let mut used = 0;
    let groups = vec![
        vec![Copper::Pad(&engine.input.pads[0])],
        vec![Copper::Pad(&engine.input.pads[1])],
    ];
    let err = engine
        .departure(1, &groups, &mut used, &mut TrialBudget::fixed(500))
        .unwrap_err();
    assert_eq!(err.status, Status::WorkExhausted);
    assert_eq!(used, 0);
}

#[test]
fn grid_directions_keep_the_ordinary_search() {
    let mut pad = land(1, 1, ORIGIN);
    for v in [
        [600_000, 0],
        [0, 600_000],
        [400_000, 400_000],
        [-400_000, 400_000],
    ] {
        let u = [-v[1] / 4, v[0] / 4];
        let pt = |a, b| shifted(shifted(ORIGIN, v, a), u, b);
        pad.shape = Shape::ConvexPolygon {
            vertices: vec![pt(-1, -1), pt(1, -1), pt(1, 1), pt(-1, 1)],
            radius_nm: 0,
        };
        assert!(Axis::narrow(&pad, 400_000).is_none());
    }
}

#[test]
fn departures_respect_the_initial_search_share() {
    for (state_limit, work_left, expected) in
        [(0, 1_000_000, 0), (1, 1_000_000, 1), (50, 10_000, 0)]
    {
        let mut input = fixture();
        // Block both ends. A full departure search would try many more points.
        for (i, dir) in [(5, -1), (6, 1)] {
            let mut p = land(i, 2, shifted(ORIGIN, EDGE, dir));
            p.shape = Shape::Circle { radius_nm: 175_000 };
            input.pads.push(p);
        }
        let mut engine = Engine::new(input).unwrap();
        engine.recovery_budget = Some((state_limit, engine.work.used() + work_left));
        let mut used = 0;
        let mut budget = TrialBudget::fixed(1000);
        let outcome = engine.route_net_negotiated_with_budget(
            1,
            &mut budget,
            &mut used,
            &CongestionHistory::new(),
        );
        assert!(
            matches!(outcome, Err(crate::negotiate::UnitRouteError::Fatal(e))
            if e.status == Status::WorkExhausted)
        );
        assert!(engine.recovery_due.get());
        assert_eq!(used, expected);
        assert!(!engine.copper.has_generated_for_net(1));
    }
}
