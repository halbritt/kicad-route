use super::*;
use crate::{
    model::Net,
    search::{Path, PathEdge},
};

#[test]
fn an_existing_legal_path_and_supplemental_probes_preserve_the_blocking_net() {
    let mut input = tests::test_input();
    input.layers = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]
        .map(str::to_owned)
        .to_vec();
    input.nets.push(Net {
        id: 2,
        name: "SHIELD".into(),
    });
    input.rules.same_net_hole_clearance_nm = 0;
    for pad in &mut input.pads {
        pad.layers = vec!["F.Cu".into()];
    }
    let mut engine = Engine::new(input).unwrap();
    let mut frontier = BlockedFrontier::new();
    for layer in [1, 2] {
        let (start, end) = ([20, 20], [60, 20]);
        engine
            .insert_path(
                2,
                Path {
                    points: vec![start, end],
                    edges: vec![PathEdge::Track { start, end, layer }],
                    steps: 4,
                },
            )
            .unwrap();
        assert!(!engine
            .legal_edge_on(1, layer as usize, [40, 10], [40, 30])
            .unwrap());
        frontier.push_edge(layer, [40, 10], [40, 30]);
    }
    frontier.push_via_site(0, 3, [40, 20]);
    let groups = engine.components(1).unwrap();
    let path =
        crate::search::join_components(&engine, 1, &groups[0], &groups[1..], 1000, &mut 0).unwrap();
    assert!(!path.edges.is_empty());
    for edge in &path.edges {
        let PathEdge::Track { layer, start, end } = *edge else {
            panic!("expected surface route")
        };
        assert!(engine.legal_edge_on(1, layer as usize, start, end).unwrap());
    }
    let units = SingleEndedAdapter::all().units(&engine).unwrap();
    let specs: BTreeMap<_, _> = units.into_iter().map(|u| (u.id, u)).collect();
    let observations = std::cell::RefCell::new(Vec::new());
    let mut observe = |eng: &Engine, f: &BlockedFrontier, spent, _available| {
        let ranked = analyze_blockers(
            eng,
            &specs[&RouteUnitId::SingleNet(1)],
            f,
            &SingleEndedAdapter::all(),
            &specs,
            &BTreeMap::new(),
        )?;
        assert_eq!(ranked[0].unit, RouteUnitId::SingleNet(2));
        assert_eq!(ranked[0].edge_layers, 0b0110);
        assert!(ranked[0].blocks_via);
        let mut calls = observations.borrow_mut();
        calls.push(spent);
        Ok(calls.len() == 2)
    };
    let mut budget = TrialBudget::fixed(100);
    budget.crossing = Some(CrossingCheck {
        origin: 0,
        next_size: 1,
        next_effort: 4,
        observe: &mut observe,
    });
    budget
        .check_before_expand(&engine, 4, Some(&frontier))
        .unwrap();
    budget
        .check_interlayer_exchange(&engine, 2, Some(&frontier), None, || 0)
        .unwrap();
    budget
        .check_interlayer_exchange(&engine, 4, Some(&frontier), Some(path.steps), || 0)
        .unwrap();
    assert!(observations.borrow().is_empty());
    budget
        .check_interlayer_exchange(&engine, 4, Some(&frontier), None, || 0)
        .unwrap();
    budget
        .check_interlayer_exchange(&engine, 8, Some(&frontier), None, || 0)
        .unwrap();
    assert!(!engine.legal_edge_on(1, 1, [30, 10], [30, 30]).unwrap());
    frontier.push_edge(1, [30, 10], [30, 30]);
    assert!(!budget.aborted);
    let err = budget
        .check_interlayer_exchange(&engine, 8, Some(&frontier), None, || 0)
        .unwrap_err();
    assert_eq!(err.status, Status::BudgetExhausted);
    assert_eq!(*observations.borrow(), [4, 8]);
    assert_eq!(engine.copper().net_generated_tracks(2).len(), 2);
}

#[test]
fn failed_exchange_restores_victim_ids_prices_and_paid_expansions() {
    let mut input = tests::test_input();
    input.nets.push(Net {
        id: 2,
        name: "BUS".into(),
    });
    input.pads[0].at = [50, 2];
    input.pads[1].at = [50, 98];
    for (i, at) in [[2, 50], [98, 50]].into_iter().enumerate() {
        let mut pad = input.pads[i].clone();
        pad.net = 2;
        pad.id = format!("20000000-0000-4000-8000-{:012x}", i + 3);
        pad.at = at;
        input.pads.push(pad);
    }
    let run = |speculate: bool| {
        let mut engine = Engine::new(input.clone()).unwrap();
        let mut adapter = SingleEndedAdapter::all();
        engine
            .transaction(|tx| {
                let (requester, victim) = (RouteUnitId::SingleNet(1), RouteUnitId::SingleNet(2));
                let mut expanded = 0;
                let mut history = CongestionHistory::new();
                adapter
                    .route_unit(tx.engine, victim, &history, 10_000, &mut expanded)
                    .unwrap();
                let original: Vec<_> = tx.engine.copper.generated().cloned().collect();
                assert!(!original.is_empty());
                if speculate {
                    let specs: BTreeMap<_, _> = adapter
                        .units(tx.engine)
                        .unwrap()
                        .into_iter()
                        .map(|u| (u.id, u))
                        .collect();
                    let net_to_unit = BTreeMap::from([(1, requester), (2, victim)]);
                    let mut frontier = BlockedFrontier::new();
                    frontier.push_edge(0, [50, 40], [50, 60]);
                    let mut stats = NegotiationStats::default();
                    let mut counts = BTreeMap::new();
                    let mut no_cap = BTreeSet::new();
                    let charged = (expanded, tx.engine.work.used());
                    let RoundReport {
                        resolved,
                        top_blocker: blocker,
                        ..
                    } = try_local_ripup_round(
                        tx,
                        &mut adapter,
                        &net_to_unit,
                        &specs,
                        &specs[&requester],
                        &frontier,
                        None,
                        &mut history,
                        &mut counts,
                        &mut stats,
                        10_000,
                        &mut expanded,
                        Some(100),
                        true,
                        Some(1000),
                        None,
                        &BTreeMap::new(),
                        &mut no_cap,
                        &mut 0,
                        ChainPolicy::default(),
                    )
                    .unwrap();
                    assert!(!resolved);
                    assert_eq!(blocker.unwrap().unit, victim);
                    assert_eq!((stats.units_ripped, stats.rounds_rolled_back), (1, 1));
                    assert!(counts.is_empty() && no_cap.is_empty() && history.is_empty());
                    assert!(expanded > charged.0 && tx.engine.work.used() > charged.1);
                    assert_eq!(
                        tx.engine.copper.generated().cloned().collect::<Vec<_>>(),
                        original
                    );
                    let retry_limit = expanded + 2;
                    assert!(adapter
                        .route_unit(tx.engine, requester, &history, retry_limit, &mut expanded)
                        .is_err());
                    assert_eq!(expanded, retry_limit);
                }
                adapter.rip_unit(tx.engine, victim).unwrap();
                adapter
                    .route_unit(tx.engine, requester, &history, 10_000, &mut expanded)
                    .unwrap();
                Ok::<_, Failure>(tx.engine.copper.generated().cloned().collect::<Vec<_>>())
            })
            .unwrap()
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn a_requester_reuses_its_joined_terminals_only_during_local_repair() {
    for retain in [false, true] {
        let mut input = tests::test_input();
        input.nets.push(Net {
            id: 2,
            name: "WALL".into(),
        });
        let mut middle = input.pads[0].clone();
        middle.id = "10000000-0000-4000-8000-000000000003".into();
        middle.at = [30, 50];
        input.pads.push(middle);
        let mut engine = Engine::new(input).unwrap();
        engine
            .transaction(|tx| -> Result<(), Failure> {
                tx.engine.insert_edges(
                    2,
                    vec![PathEdge::Track {
                        start: [50, 1],
                        end: [50, 99],
                        layer: 0,
                    }],
                )?;
                let mut budget = TrialBudget::fixed(10_000);
                budget.retain_completed_branches = retain;
                let mut expanded = 0;
                let prices = CongestionHistory::new();
                let result = tx.engine.route_net_negotiated_with_budget(
                    1,
                    &mut budget,
                    &mut expanded,
                    &prices,
                );
                assert!(matches!(result, Err(UnitRouteError::Blocked(_))));
                let saved: Vec<_> = tx
                    .engine
                    .copper
                    .net_generated_tracks(1)
                    .into_iter()
                    .cloned()
                    .collect();
                assert_eq!(saved.len(), usize::from(retain));
                assert_eq!(tx.engine.components(1)?.len(), if retain { 2 } else { 3 });
                let spent = expanded;
                tx.engine.remove_generated_net(2)?;
                tx.engine
                    .route_net_negotiated(1, 10_000, &mut expanded, &prices)
                    .unwrap();
                assert!(expanded >= spent);
                assert_eq!(tx.engine.components(1)?.len(), 1);
                assert!(saved.iter().all(|old| tx
                    .engine
                    .copper
                    .net_generated_tracks(1)
                    .contains(&old)));
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn a_partial_branch_on_an_unscheduled_net_can_wait_for_its_turn() {
    let mut input = tests::test_input();
    input.nets.push(Net {
        id: 2,
        name: "BUS".into(),
    });
    input.pads[0].at = [50, 2];
    input.pads[1].at = [50, 98];
    for (i, at) in [[2, 50], [98, 50], [80, 80]].into_iter().enumerate() {
        let mut pad = input.pads[0].clone();
        pad.net = 2;
        pad.id = format!("20000000-0000-4000-8000-{:012x}", i + 3);
        pad.at = at;
        input.pads.push(pad);
    }
    let mut engine = Engine::new(input).unwrap();
    let mut adapter = SingleEndedAdapter::all();
    let (requester, pending) = (RouteUnitId::SingleNet(1), RouteUnitId::SingleNet(2));
    engine
        .transaction(|tx| {
            let (start, end) = ([2, 50], [98, 50]);
            tx.engine.insert_path(
                2,
                Path {
                    points: vec![start, end],
                    edges: vec![PathEdge::Track {
                        start,
                        end,
                        layer: 0,
                    }],
                    steps: 10,
                },
            )?;
            assert_eq!(tx.engine.components(2)?.len(), 2);
            let specs: BTreeMap<_, _> = adapter
                .units(tx.engine)?
                .into_iter()
                .map(|u| (u.id, u))
                .collect();
            let mut frontier = BlockedFrontier::new();
            frontier.push_edge(0, [50, 40], [50, 60]);
            let mut stats = NegotiationStats::default();
            let RoundReport { resolved: ok, .. } = try_local_ripup_round(
                tx,
                &mut adapter,
                &BTreeMap::from([(1, requester), (2, pending)]),
                &specs,
                &specs[&requester],
                &frontier,
                None,
                &mut CongestionHistory::new(),
                &mut BTreeMap::new(),
                &mut stats,
                10_000,
                &mut 0,
                None,
                false,
                None,
                Some(&BTreeMap::from([(requester, 0), (pending, 1)])),
                &BTreeMap::from([(1, 2), (2, 3)]),
                &mut BTreeSet::new(),
                &mut 0,
                ChainPolicy::default(),
            )?;
            assert!(ok && adapter.is_unit_complete(tx.engine, requester)?);
            assert!(!adapter.is_unit_complete(tx.engine, pending)?);
            assert_eq!(stats.victim_recoveries, 0);
            Ok::<_, Failure>(())
        })
        .unwrap();
}

/// One layer: a fixed wall leaves an upper and a lower corridor. `CUT` crosses
/// the upper corridor between its own pads, so it cannot return once the
/// requester takes that corridor. `ARCH` bridges the lower corridor and can
/// return beneath the requester. The frontier ranks `CUT` first.
fn two_corridor_exchange() -> (Engine, BlockedFrontier) {
    let mut input = tests::test_input();
    input.bounds.max = [100, 60];
    input.nets = ["", "REQ", "CUT", "ARCH"]
        .into_iter()
        .enumerate()
        .map(|(id, name)| Net {
            id: id as u32,
            name: name.into(),
        })
        .collect();
    let template = input.pads[0].clone();
    input.pads = [(1, [10, 30]), (1, [90, 30]), (2, [50, 2]), (2, [50, 26])]
        .into_iter()
        .chain([(3, [40, 55]), (3, [60, 55])])
        .enumerate()
        .map(|(n, (net, at))| {
            let mut pad = template.clone();
            pad.id = format!("10000000-0000-4000-8000-{:012x}", n + 1);
            pad.net = net;
            pad.at = at;
            pad
        })
        .collect();
    input.tracks.push(crate::model::Track {
        id: "10000000-0000-4000-8000-000000000100".into(),
        net: 0,
        start: [30, 30],
        end: [70, 30],
        width_nm: 2,
        locked: true,
        layer: "F.Cu".into(),
    });
    let mut engine = Engine::new(input).unwrap();
    let track = |start, end| PathEdge::Track {
        start,
        end,
        layer: 0,
    };
    engine
        .transaction(|tx| -> Result<(), Failure> {
            tx.engine.insert_edges(2, vec![track([50, 2], [50, 26])])?;
            tx.engine.insert_edges(
                3,
                vec![
                    track([40, 55], [40, 40]),
                    track([40, 40], [60, 40]),
                    track([60, 40], [60, 55]),
                ],
            )
        })
        .unwrap();
    let mut frontier = BlockedFrontier::new();
    frontier.push_edge(0, [40, 10], [60, 10]);
    frontier.push_edge(0, [40, 20], [60, 20]);
    frontier.push_edge(0, [50, 35], [50, 45]);
    (engine, frontier)
}

#[test]
fn a_distinct_chain_replaces_a_rolled_back_exchange_within_shared_work() {
    let (requester, cut, arch) = (
        RouteUnitId::SingleNet(1),
        RouteUnitId::SingleNet(2),
        RouteUnitId::SingleNet(3),
    );
    let net_to_unit = BTreeMap::from([(1, requester), (2, cut), (3, arch)]);
    for alternatives in [false, true] {
        let (mut engine, frontier) = two_corridor_exchange();
        let mut adapter = SingleEndedAdapter::all();
        engine
            .transaction(|tx| -> Result<(), Failure> {
                let specs: BTreeMap<_, _> = adapter
                    .units(tx.engine)?
                    .into_iter()
                    .map(|u| (u.id, u))
                    .collect();
                let ranked = analyze_blockers_with_lookup(
                    tx.engine,
                    &specs[&requester],
                    &frontier,
                    &|n| net_to_unit.get(&n).copied(),
                    &specs,
                    &BTreeMap::new(),
                )?;
                assert_eq!(
                    ranked.iter().map(|b| b.unit).collect::<Vec<_>>(),
                    [cut, arch]
                );
                let original: Vec<_> = tx.engine.copper.generated().cloned().collect();
                let mut stats = NegotiationStats::default();
                let mut history = CongestionHistory::new();
                let mut counts = BTreeMap::new();
                let mut failed_first = BTreeMap::new();
                let mut expanded = 0;
                let resolved = if alternatives {
                    ripup_with_alternatives(
                        tx,
                        &mut adapter,
                        &net_to_unit,
                        &specs,
                        &specs[&requester],
                        &frontier,
                        None,
                        &mut history,
                        &mut counts,
                        &mut stats,
                        10_000,
                        &mut expanded,
                        None,
                        false,
                        None,
                        None,
                        &BTreeMap::new(),
                        &mut BTreeSet::new(),
                        &mut 0,
                        &mut failed_first,
                        0,
                    )?
                    .0
                } else {
                    try_local_ripup_round(
                        tx,
                        &mut adapter,
                        &net_to_unit,
                        &specs,
                        &specs[&requester],
                        &frontier,
                        None,
                        &mut history,
                        &mut counts,
                        &mut stats,
                        10_000,
                        &mut expanded,
                        None,
                        false,
                        None,
                        None,
                        &BTreeMap::new(),
                        &mut BTreeSet::new(),
                        &mut 0,
                        ChainPolicy::default(),
                    )?
                    .resolved
                };
                assert_eq!(resolved, alternatives);
                if !alternatives {
                    // The single chain rips CUT, which cannot return; it restores everything.
                    assert_eq!(stats.rounds_rolled_back, 1);
                    assert_eq!(
                        tx.engine.copper.generated().cloned().collect::<Vec<_>>(),
                        original
                    );
                    return Ok(());
                }
                assert_eq!(
                    (
                        stats.rounds_rolled_back,
                        stats.alternative_chains,
                        stats.alternative_chains_committed
                    ),
                    (1, 1, 1)
                );
                assert_eq!(
                    failed_first,
                    BTreeMap::from([(requester, BTreeSet::from([cut]))])
                );
                assert_eq!(counts, BTreeMap::from([(arch, 1)]));
                for unit in [requester, cut, arch] {
                    assert!(adapter.is_unit_complete(tx.engine, unit)?);
                }
                // CUT keeps its exact copper; only ARCH moved.
                let cut_copper = |tracks: Vec<crate::model::Track>| -> Vec<_> {
                    tracks.into_iter().filter(|t| t.net == 2).collect()
                };
                let now: Vec<_> = tx.engine.copper.generated().cloned().collect();
                assert_eq!(cut_copper(now), cut_copper(original));
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn an_alternative_chain_rolls_back_at_its_shared_limit_and_avoids_failed_victims() {
    let (requester, cut, arch) = (
        RouteUnitId::SingleNet(1),
        RouteUnitId::SingleNet(2),
        RouteUnitId::SingleNet(3),
    );
    let net_to_unit = BTreeMap::from([(1, requester), (2, cut), (3, arch)]);
    let (mut engine, frontier) = two_corridor_exchange();
    let mut adapter = SingleEndedAdapter::all();
    engine
        .transaction(|tx| -> Result<(), Failure> {
            let specs: BTreeMap<_, _> = adapter
                .units(tx.engine)?
                .into_iter()
                .map(|u| (u.id, u))
                .collect();
            let original: Vec<_> = tx.engine.copper.generated().cloned().collect();
            let mut stats = NegotiationStats::default();
            let mut expanded = 0;
            let mut round = |tx: &mut Transaction<'_>,
                             expanded: &mut u64,
                             stats: &mut NegotiationStats,
                             chain: ChainPolicy<'_>| {
                try_local_ripup_round(
                    tx,
                    &mut adapter,
                    &net_to_unit,
                    &specs,
                    &specs[&requester],
                    &frontier,
                    None,
                    &mut CongestionHistory::new(),
                    &mut BTreeMap::new(),
                    stats,
                    10_000,
                    expanded,
                    None,
                    false,
                    None,
                    None,
                    &BTreeMap::new(),
                    &mut BTreeSet::new(),
                    &mut 0,
                    chain,
                )
            };
            // With both blockers excluded there is no distinct chain to try.
            let both = BTreeSet::from([cut, arch]);
            let none = round(
                tx,
                &mut expanded,
                &mut stats,
                ChainPolicy {
                    avoid: Some(&both),
                    ..ChainPolicy::default()
                },
            )?;
            assert!(!none.resolved && none.first_victim.is_none());
            assert_eq!((stats.rounds_attempted, expanded), (0, 0));
            // A one-expansion limit cannot finish the ARCH chain. Reaching it rolls
            // the chain back instead of ending the whole operation.
            let avoid = BTreeSet::from([cut]);
            let limited = round(
                tx,
                &mut expanded,
                &mut stats,
                ChainPolicy {
                    round_limit: Some(1),
                    avoid: Some(&avoid),
                    failed_first: None,
                },
            )?;
            assert!(!limited.resolved);
            assert_eq!(limited.first_victim, Some(arch));
            assert_eq!(expanded, 1);
            assert_eq!(stats.rounds_rolled_back, 1);
            assert_eq!(
                tx.engine.copper.generated().cloned().collect::<Vec<_>>(),
                original
            );
            // A remembered failure is tried last, not forbidden.
            let failed = BTreeSet::from([cut]);
            let ranked = round(
                tx,
                &mut expanded,
                &mut stats,
                ChainPolicy {
                    failed_first: Some(&failed),
                    ..ChainPolicy::default()
                },
            )?;
            assert!(ranked.resolved);
            assert_eq!(ranked.first_victim, Some(arch));
            Ok(())
        })
        .unwrap();
}
