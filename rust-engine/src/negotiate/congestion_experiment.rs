//! Controlled changes to pricing only. Copper always goes through the same
//! transaction, occupancy checks and charging as the control policy.
use super::{
    BTreeMap, BTreeSet, CongestionHistory, Engine, Failure, RouteUnitId, BASE_CONTEST_INC,
};

type Key = (u8, i64, i64);
const MAX_RETAINED_UPDATES: usize = 64;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    #[default]
    Control,
    Movable,
    Suspend,
    Both,
    Retain,
}

#[derive(Clone, Default, Debug)]
pub(super) struct Experiment {
    mode: Mode,
    // Record only this round's actually applied footprint increments, after
    // saturation. Other owners and earlier history retain their full price.
    discounts: BTreeMap<Key, Vec<(RouteUnitId, u64)>>,
    focus: Option<RouteUnitId>,
    owner: Option<RouteUnitId>,
    withheld: u64,
    suspensions: u64,
    retained: usize,
    changed: usize,
    active: bool,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(crate) struct Snapshot {
    cells_before: usize,
    cells_after: usize,
    evictions: u64,
    withheld: u64,
    suspensions: u64,
    retained_updates: usize,
    retained_increments: usize,
}

impl Experiment {
    pub(super) fn configured() -> Self {
        let mode = match std::env::var("KICAD_ROUTE_CONGESTION").as_deref() {
            Ok("movable") => Mode::Movable,
            Ok("suspend") => Mode::Suspend,
            Ok("movable-suspend") => Mode::Both,
            Ok("retain") => Mode::Retain,
            _ => Mode::Control,
        };
        Self {
            mode,
            ..Default::default()
        }
    }

    pub(super) fn reset_round(&mut self, active: bool) {
        self.active = active;
        self.discounts.clear();
        self.focus = None;
        self.owner = None;
    }

    pub(super) fn withhold_raw_probe(&mut self) -> bool {
        let withhold = matches!(self.mode, Mode::Movable | Mode::Both);
        self.withheld += u64::from(withhold);
        withhold
    }

    pub(super) fn stamping(&mut self, owner: Option<RouteUnitId>) {
        if self.active && matches!(self.mode, Mode::Suspend | Mode::Both) {
            self.owner = owner;
        }
    }

    pub(super) fn increment(&mut self, key: Key, delta: u64) {
        if let Some(owner) = self.owner {
            self.discounts.entry(key).or_default().push((owner, delta));
        }
    }

    pub(super) fn evict(&mut self, key: Key) {
        self.discounts.remove(&key);
    }

    pub(super) fn focus(&mut self, victim: Option<RouteUnitId>) {
        if matches!(self.mode, Mode::Suspend | Mode::Both) {
            self.focus = victim;
            self.suspensions += u64::from(victim.is_some());
        }
    }

    pub(super) fn effective(&self, key: Key, weight: u64) -> u64 {
        let Some(victim) = self.focus else {
            return weight;
        };
        let Some(record) = self.discounts.get(&key) else {
            return weight;
        };
        record
            .iter()
            .filter(|(owner, _)| *owner == victim)
            .fold(weight, |remaining, (_, delta)| {
                remaining.saturating_sub(*delta)
            })
    }
}

impl CongestionHistory {
    pub(super) fn snapshot(&self, before: usize) -> Snapshot {
        Snapshot {
            cells_before: before,
            cells_after: self.len(),
            evictions: self.evictions(),
            withheld: self.experiment.withheld,
            suspensions: self.experiment.suspensions,
            retained_updates: self.experiment.retained,
            retained_increments: self.experiment.changed,
        }
    }

    pub(super) fn retain_conflicts(
        &mut self,
        cells: &BTreeSet<Key>,
        engine: &Engine,
    ) -> Result<(), Failure> {
        if self.experiment.mode == Mode::Retain {
            // Start from the fully rolled-back history. Only the confirmed
            // conflict cells of the top movable blocker may be re-stamped.
            for &key in cells
                .iter()
                .take(MAX_RETAINED_UPDATES - self.experiment.retained)
            {
                let before = self.cells.get(&key).copied();
                self.add_weight_logged(key, BASE_CONTEST_INC, engine, None)?;
                self.experiment.changed += usize::from(before != self.cells.get(&key).copied());
                self.experiment.retained += 1;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Net;
    use crate::negotiate::{
        analyze_blockers, BlockedFrontier, RouteUnitAdapter, SingleEndedAdapter,
    };
    use crate::search::PathEdge;

    #[test]
    fn legal_escape_keeps_fixed_obstacles_and_excludes_raw_witnesses() {
        let mut input = crate::negotiate::tests::test_input();
        input.nets.push(Net {
            id: 2,
            name: "MOVABLE".into(),
        });
        input.nets.push(Net {
            id: 3,
            name: "FIXED".into(),
        });
        let mut fixed = input.pads[0].clone();
        fixed.net = 3;
        fixed.id = "10000000-0000-4000-8000-000000000003".into();
        fixed.at = [30, 50];
        input.pads.push(fixed);
        let mut engine = Engine::new(input).unwrap();
        let start = [60, 40];
        let end = [60, 60];
        engine
            .insert_edges(
                2,
                vec![PathEdge::Track {
                    start,
                    end,
                    layer: 0,
                }],
            )
            .unwrap();
        let mut frontier = BlockedFrontier::new();
        for (a, b, movable) in [([20, 50], [40, 50], false), ([50, 50], [70, 50], true)] {
            assert!(!engine.legal_edge_on(1, 0, a, b).unwrap());
            frontier.push_edge_classified(0, a, b, movable);
        }
        let adapter = SingleEndedAdapter::all();
        let specs: BTreeMap<_, _> = adapter
            .units(&engine)
            .unwrap()
            .into_iter()
            .map(|u| (u.id, u))
            .collect();
        let scores = analyze_blockers(
            &engine,
            &specs[&RouteUnitId::SingleNet(1)],
            &frontier,
            &adapter,
            &specs,
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(scores.len(), 1);
        assert_eq!(scores[0].unit, RouteUnitId::SingleNet(2));
        for mode in [Mode::Control, Mode::Movable, Mode::Suspend, Mode::Both] {
            let mut history = CongestionHistory::new();
            history.experiment.mode = mode;
            history
                .stamp_frontier_logged(&frontier, &engine, None)
                .unwrap();
            history
                .stamp_cells_logged(&scores[0].contested_cells, BASE_CONTEST_INC, &engine, None)
                .unwrap();
            assert_eq!(
                history.step_penalty(0, [40, 50], [0, 0], 10) > 0,
                matches!(mode, Mode::Control | Mode::Suspend)
            );
            assert!(history.step_penalty(0, [70, 50], [0, 0], 10) > 0);
            let groups = engine.components(1).unwrap();
            let path = crate::search::join_components_negotiated(
                &engine,
                1,
                &groups[0],
                &groups[1..],
                1000,
                &mut 0,
                &history,
                &mut BlockedFrontier::new(),
            )
            .unwrap();
            assert!(!path.edges.is_empty());
            for edge in path.edges {
                let PathEdge::Track { layer, start, end } = edge else {
                    panic!("single layer")
                };
                assert!(engine.legal_edge_on(1, layer as usize, start, end).unwrap());
            }
        }
    }
    #[test]
    fn suspension_keeps_other_owner_and_prior_weights_across_cap() {
        let engine = Engine::new(crate::negotiate::tests::test_input()).unwrap();
        let mut h = CongestionHistory::new();
        h.experiment.mode = Mode::Suspend;
        h.experiment.reset_round(true);
        let key = (0, 4, 4);
        let a = RouteUnitId::SingleNet(1);
        let b = RouteUnitId::SingleNet(2);
        h.add_weight(key, 18, &engine).unwrap();
        h.experiment.stamping(Some(a));
        h.add_weight(key, 4, &engine).unwrap();
        h.experiment.stamping(Some(b));
        h.add_weight(key, 4, &engine).unwrap();
        h.experiment.stamping(None);
        for (focus, price) in [(Some(a), 20), (Some(b), 22), (None, 24)] {
            h.experiment.focus(focus);
            assert_eq!(h.step_penalty(0, [40, 40], [0, 0], 10), price);
            assert_eq!(h.via_penalty([40, 40], 0, 1, [0, 0], 10), price);
            assert_eq!(
                h.octilinear_penalty(&engine, 0, [30, 40], [40, 40])
                    .unwrap(),
                price
            );
        }
        assert!(h.index_consistent());
    }
    #[test]
    fn retention_is_charged_bounded_and_request_local() {
        let engine = Engine::new(crate::negotiate::tests::test_input()).unwrap();
        let mut h = CongestionHistory::new();
        h.experiment.mode = Mode::Retain;
        let ckpt = h.checkpoint();
        let before = engine.work.used();
        let mut ckpt = Some(ckpt);
        h.add_weight_logged((0, 100, 0), 4, &engine, ckpt.as_mut())
            .unwrap();
        h.rollback(ckpt.unwrap());
        let cells = (0..80).map(|x| (0, x, 0)).collect();
        for _ in 0..2 {
            h.retain_conflicts(&cells, &engine).unwrap();
        }
        assert_eq!(h.len(), MAX_RETAINED_UPDATES);
        assert_eq!(engine.work.used() - before, MAX_RETAINED_UPDATES as u64 + 1);
        assert!(h.index_consistent());
        assert!(!h.cells.contains_key(&(0, 100, 0)));
        assert!(CongestionHistory::new().is_empty());
    }

    #[test]
    fn all_arms_restore_failed_trial_copper_after_paying_for_the_search() {
        use crate::negotiate::{try_local_ripup_round, NegotiationStats};
        let mut input = crate::negotiate::tests::test_input();
        input.nets.push(Net {
            id: 2,
            name: "CROSSING".into(),
        });
        for (i, at) in [[2, 50], [98, 50]].into_iter().enumerate() {
            input.pads[i].at = [50, at[0]];
            let mut pad = input.pads[i].clone();
            pad.net = 2;
            pad.at = at;
            pad.id = format!("20000000-0000-4000-8000-{:012x}", i + 3);
            input.pads.push(pad);
        }
        for mode in [
            Mode::Control,
            Mode::Movable,
            Mode::Suspend,
            Mode::Both,
            Mode::Retain,
        ] {
            let mut engine = Engine::new(input.clone()).unwrap();
            engine
                .transaction(|tx| -> Result<(), Failure> {
                    let (requester, victim) =
                        (RouteUnitId::SingleNet(1), RouteUnitId::SingleNet(2));
                    let mut adapter = SingleEndedAdapter::all();
                    let mut history = CongestionHistory::new();
                    history.experiment.mode = mode;
                    let mut expanded = 0;
                    adapter
                        .route_unit(tx.engine, victim, &history, 10_000, &mut expanded)
                        .unwrap();
                    let original = tx.engine.copper.generated().cloned().collect::<Vec<_>>();
                    let specs: BTreeMap<_, _> = adapter
                        .units(tx.engine)?
                        .into_iter()
                        .map(|u| (u.id, u))
                        .collect();
                    let mut frontier = BlockedFrontier::new();
                    frontier.push_edge(0, [50, 40], [50, 60]);
                    let mut stats = NegotiationStats::default();
                    let before = (tx.engine.work.used(), expanded);
                    let (committed, blocker) = try_local_ripup_round(
                        tx,
                        &mut adapter,
                        &BTreeMap::from([(1, requester), (2, victim)]),
                        &specs,
                        &specs[&requester],
                        &frontier,
                        None,
                        &mut history,
                        &mut BTreeMap::new(),
                        &mut stats,
                        10_000,
                        &mut expanded,
                        Some(100),
                        true,
                        Some(1000),
                        None,
                        &BTreeMap::new(),
                        &mut BTreeSet::new(),
                        &mut 0,
                        None,
                    )?;
                    assert!(!committed);
                    assert_eq!(blocker.unwrap().unit, victim);
                    assert_eq!(stats.rounds_rolled_back, 1);
                    assert!(tx.engine.work.used() > before.0 && expanded > before.1);
                    assert_eq!(
                        tx.engine.copper.generated().cloned().collect::<Vec<_>>(),
                        original
                    );
                    assert_eq!(history.is_empty(), mode != Mode::Retain);
                    assert!(history.index_consistent());
                    assert!(history.experiment.discounts.is_empty());
                    assert!(!tx.engine.legal_edge_on(1, 0, [50, 40], [50, 60])?);
                    Ok(())
                })
                .unwrap();
        }
    }
}
