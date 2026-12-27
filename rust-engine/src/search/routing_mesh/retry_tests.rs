use super::*;
use crate::components::Copper;
use crate::model::{DrillShape, Input, Net};

fn obstacle_grid(width_mm: i64, rows: u32, full: bool, surfaces: u8) -> Engine {
    let mut input: Input = serde_json::from_str(include_str!(
        "../../../tests/fixtures/multiterminal-native-two-nets.json"
    ))
    .unwrap();
    input.layers = vec!["F.Cu".into(), "B.Cu".into()];
    input.bounds.max = [width_mm * 1_000_000, 20_000_000];
    input.pads.retain(|p| p.net == 1 && p.at[1] == 10_000_000);
    input.pads[1].at[0] = (width_mm - 3) * 1_000_000;
    for (index, pad) in input.pads.iter_mut().enumerate() {
        if surfaces & (1 << index) == 0 {
            pad.layers = input.layers.clone();
            pad.drill = Some(DrillShape::Circle {
                diameter_nm: 400_000,
            });
        } else {
            pad.layers = vec![input.layers[0].clone()];
        }
    }
    let wall = input.tracks.pop().unwrap();
    for i in 0..rows {
        let x = ((width_mm * i64::from(i + 1)) / i64::from(rows + 1)) * 1_000_000;
        let bounds = if full {
            (625_000, 19_375_000)
        } else if i % 2 == 0 {
            (625_000, 13_000_000)
        } else {
            (7_000_000, 19_375_000)
        };
        let mut occupied = wall.clone();
        occupied.id = format!("7d7419a8-9526-4ea4-ab07-{:012x}", i + 1);
        occupied.start = [x, bounds.0];
        occupied.end = [x, bounds.1];
        occupied.layer = input.layers[(i % 2) as usize].clone();
        input.tracks.push(occupied.clone());
        occupied.id = format!("7d7419a8-9526-4ea4-cc07-{:012x}", i + 1);
        occupied.layer = input.layers[(1 - i % 2) as usize].clone();
        input.tracks.push(occupied);
    }
    // Other unrouted nets share the graph budget in a board search.
    for id in 4..64 {
        input.nets.push(Net {
            id,
            name: format!("signal-{id}"),
        });
    }
    let mut engine = Engine::new(input).unwrap();
    engine.set_prefer_higher_g(true);
    engine.surface_search_share = Some(256);
    engine
}

fn run_case(engine: &Engine, reverse: bool, limit: u64) -> (u64, Result<Path, Failure>) {
    let a = usize::from(reverse);
    let source = Copper::Pad(&engine.input.pads[a]);
    let target = Copper::Pad(&engine.input.pads[1 - a]);
    let mut expanded = 0;
    let path = crate::search::join_components_negotiated(
        engine,
        1,
        &[source],
        &[vec![target]],
        limit,
        &mut expanded,
        &CongestionHistory::new(),
        &mut BlockedFrontier::new(),
    );
    assert!(expanded <= limit);
    (expanded, path)
}
// Copper on both faces alternates between the upper and lower board edge.
// Neither a layer change nor a direct elbow bypasses the whole obstruction.
#[test]
fn plated_pair_can_pass_alternating_ends_on_one_layer() {
    for width in [40, 60, 80] {
        for columns in [2, 5] {
            let engine = obstacle_grid(width, columns, false, 0);
            let mut paths = 0;
            for reverse in [false, true] {
                let (_, attempt) = run_case(&engine, reverse, 4096);
                let path = match attempt {
                    Ok(p) => p,
                    Err(failure) => {
                        assert_eq!(failure.status, Status::BudgetExhausted);
                        continue;
                    }
                };
                paths += 1;
                assert!(!path.edges.is_empty());
                assert_eq!(path.points.len(), path.edges.len() + 1);
                for pad in &engine.input.pads {
                    assert!(crate::search::path_lands_on(
                        &engine,
                        1,
                        &path,
                        [Copper::Pad(pad)].into_iter()
                    )
                    .unwrap());
                }
                let mut face = None;
                for (&edge, points) in path.edges.iter().zip(path.points.windows(2)) {
                    let PathEdge::Track { start, end, layer } = edge else {
                        panic!("plated terminals do not need a new hole")
                    };
                    assert_eq!(face.get_or_insert(layer), &layer);
                    assert_eq!(points, [start, end]);
                    assert!(engine
                        .legal_edge_on(1, usize::from(layer), start, end)
                        .unwrap());
                }
            }
            // Either terminal can initiate a board-level join. An exhausted
            // direction must leave the opposite direction available.
            assert!(paths > 0, "no path at {width} mm across {columns} columns");
        }
    }
}

fn terminals(engine: &Engine) -> ([Copper<'_>; 1], TargetBounds<'_>) {
    let goal = TargetBounds::new(
        Copper::Pad(&engine.input.pads[1]),
        engine.all_layers_slice(),
        &engine.work,
    )
    .unwrap();
    ([Copper::Pad(&engine.input.pads[0])], goal)
}

#[test]
fn directed_retry_requires_multi_face_pads_in_both_components() {
    for mask in 0..4 {
        let engine = obstacle_grid(40, 2, false, mask);
        let _scope = engine.work.scope();
        let (source, goal) = terminals(&engine);
        let targets = std::slice::from_ref(&goal);
        for faces in [[true, true], [false, true], [true, false], [false, false]] {
            assert_eq!(
                plated_pair(&engine, &source, targets, &faces).unwrap(),
                mask == 0 && faces == [true, true]
            );
        }
        assert!(!plated_pair(&engine, &[], targets, &[true, true]).unwrap());
        assert!(!plated_pair(&engine, &source, &[], &[true, true]).unwrap());
    }
}

#[test]
fn a_closed_wall_stays_closed_and_a_retry_obeys_the_active_limits() {
    let engine = obstacle_grid(40, 2, true, 0);
    for reverse in [false, true] {
        let (_, result) = run_case(&engine, reverse, 4096);
        assert!(matches!(
            result.unwrap_err().status,
            Status::BudgetExhausted | Status::Unroutable
        ));
    }
    let _scope = engine.work.scope();
    let (_, goal) = terminals(&engine);
    let a = engine.input.pads[0].at;
    let attempt = |occupied, cap, stop| {
        let mut states = 100;
        let result = retry(
            &engine,
            1,
            &[(a, 0, false), (a, 1, false)],
            std::slice::from_ref(&goal),
            &[true, true],
            occupied,
            engine.base_via_cost(),
            &mut TrialBudget::fixed(cap),
            &mut states,
            None,
            stop,
        );
        (result, states)
    };
    let (result, states) = attempt(0, 102, 101);
    assert!(result.unwrap().is_none());
    assert_eq!(states, 101);
    let (result, states) = attempt(0, 101, 105);
    assert_eq!(result.unwrap_err().status, Status::BudgetExhausted);
    assert_eq!(states, 101);
    let (result, states) = attempt(usize::MAX, 105, 105);
    assert_eq!(result.unwrap_err().status, Status::AdmissionExceeded);
    assert_eq!(states, 100);
}

#[test]
fn a_lattice_via_must_not_wrap_or_clip_the_queue_priority() {
    let engine = obstacle_grid(40, 2, true, 0);
    let _scope = engine.work.scope();
    let (_, goal) = terminals(&engine);
    let a = engine.input.pads[0].at;
    let mut states = 0;
    // Start on one of the permitted faces. Exploring a drill from a
    // nonzero distance cannot represent the total in a u64.
    let error = retry(
        &engine,
        1,
        &[(a, 0, false)],
        std::slice::from_ref(&goal),
        &[true, true],
        0,
        u64::MAX,
        &mut TrialBudget::fixed(4096),
        &mut states,
        None,
        4096,
    )
    .unwrap_err();
    assert_eq!(error.status, Status::Invalid);
}

#[test]
fn queue_bounds_include_the_extra_distance_only_on_retry() {
    let max = u64::MAX;
    assert_eq!(SearchOrder::Ordinary.priority(max - 1, 1).unwrap(), max);
    assert_eq!(SearchOrder::Directed.priority(max - 2, 1).unwrap(), max);
    for (order, g, h) in [
        (SearchOrder::Ordinary, max, 1),
        (SearchOrder::Directed, max - 1, 1),
        (SearchOrder::Directed, 0, 1 << 63),
    ] {
        assert_eq!(order.priority(g, h).unwrap_err().status, Status::Invalid);
    }
}
