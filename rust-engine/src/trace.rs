//! Optional observer on the owning solve budget (never a worker's cloned budget).
//! Only read committed counters. Neither recording nor a failed write may charge
//! work, influence routing, or overwrite a previous run.
use crate::{
    budget::WorkBudget,
    model::{Output, Status},
    negotiate::{BlockedFrontier, RouteUnitId},
    SolveStrategy,
};
use serde::Serialize;
use std::{cell::RefCell, collections::BTreeMap, fs::OpenOptions, io::Write};

const MAX_ROWS: usize = 4096;
const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, Serialize)]
struct Charges {
    work: u64,
    expansions: u64,
    via_legality: u64,
    blocker_analysis: u64,
    blocker_enumeration: u64,
    sampled_tree: u64,
}

impl Charges {
    fn delta(self, base: Self) -> Option<Self> {
        Some(Self {
            work: self.work.checked_sub(base.work)?,
            expansions: self.expansions.checked_sub(base.expansions)?,
            via_legality: self.via_legality.checked_sub(base.via_legality)?,
            blocker_analysis: self.blocker_analysis.checked_sub(base.blocker_analysis)?,
            blocker_enumeration: self
                .blocker_enumeration
                .checked_sub(base.blocker_enumeration)?,
            sampled_tree: self.sampled_tree.checked_sub(base.sampled_tree)?,
        })
    }
    fn add(&mut self, other: Self) {
        self.work += other.work;
        self.expansions += other.expansions;
        self.via_legality += other.via_legality;
        self.blocker_analysis += other.blocker_analysis;
        self.blocker_enumeration += other.blocker_enumeration;
        self.sampled_tree += other.sampled_tree;
    }
}

#[derive(Debug, Serialize)]
struct Event {
    id: u64,
    parent: Option<u64>,
    stage: &'static str,
    unit: Option<RouteUnitId>,
    groups: usize,
    #[cfg(feature = "congestion-experiment")]
    #[serde(skip_serializing_if = "Option::is_none")]
    history: Option<crate::negotiate::congestion_experiment::Snapshot>,
    starting_work: u64,
    starting_expansions: u64,
    inclusive: Charges,
    exclusive: Charges,
    status: Status,
    outcome: &'static str,
    fixed_probes: usize,
    generated_probes: usize,
    truncated_frontier: bool,
}

#[derive(Debug)]
struct Frame {
    id: u64,
    stage: &'static str,
    unit: Option<RouteUnitId>,
    groups: usize,
    #[cfg(feature = "congestion-experiment")]
    history: Option<crate::negotiate::congestion_experiment::Snapshot>,
    start: Charges,
    children: Charges,
}

#[derive(Default, Debug)]
pub(crate) struct Trace(RefCell<Option<Box<Ledger>>>);

#[derive(Default, Debug, Serialize)]
struct Ledger {
    #[serde(skip)]
    stack: Vec<Frame>,
    totals: Charges,
    stages: BTreeMap<&'static str, Charges>,
    events_seen: u64,
    events: Vec<Event>,
}

pub(crate) enum Cost {
    ViaLegality,
    BlockerAnalysis,
    BlockerEnumeration,
    SampledTree,
}

pub(crate) struct Scope<'a>(&'a WorkBudget, Cost, u64);

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        if let Some(ledger) = self.0.trace.0.borrow_mut().as_mut() {
            let units = self.0.used() - self.2;
            let t = &mut ledger.totals;
            match self.1 {
                Cost::ViaLegality => t.via_legality += units,
                Cost::BlockerAnalysis => t.blocker_analysis += units,
                Cost::BlockerEnumeration => t.blocker_enumeration += units,
                Cost::SampledTree => t.sampled_tree += units,
            }
        }
    }
}

impl WorkBudget {
    pub(crate) fn observe(&self, cost: Cost) -> Scope<'_> {
        Scope(self, cost, self.used())
    }
    #[cfg(feature = "congestion-experiment")]
    pub(crate) fn history_snapshot(
        &self,
        history: crate::negotiate::congestion_experiment::Snapshot,
    ) {
        if let Some(frame) = self
            .trace
            .0
            .borrow_mut()
            .as_mut()
            .and_then(|l| l.stack.last_mut())
        {
            frame.history = Some(history);
        }
    }
    pub(crate) fn start_trace(&self) {
        if std::env::var_os("KICAD_ROUTE_TRACE").as_deref() == Some("1".as_ref()) {
            self.trace.0.replace(Some(Box::default()));
            self.enter("solve", None, 0, 0);
            // The shared board-model admission was already charged before entry.
            self.trace.0.borrow_mut().as_mut().unwrap().stack[0]
                .start
                .work = 0;
        }
    }
    pub(crate) fn enter(
        &self,
        stage: &'static str,
        unit: Option<RouteUnitId>,
        groups: usize,
        expanded: u64,
    ) {
        if let Some(l) = self.trace.0.borrow_mut().as_mut() {
            l.events_seen += 1;
            l.stack.push(Frame {
                id: l.events_seen,
                stage,
                unit,
                groups,
                #[cfg(feature = "congestion-experiment")]
                history: None,
                start: Charges {
                    work: self.used(),
                    expansions: expanded,
                    ..l.totals
                },
                children: Charges::default(),
            });
        }
    }
    pub(crate) fn leave(
        &self,
        expanded: u64,
        status: Status,
        outcome: &'static str,
        frontier: Option<&BlockedFrontier>,
    ) {
        let mut state = self.trace.0.borrow_mut();
        let Some(l) = state.as_mut() else { return };
        let frame = l.stack.pop().unwrap();
        let end = Charges {
            work: self.used(),
            expansions: expanded,
            ..l.totals
        };
        // A failed outer operation can report fewer expansions than the
        // observed subcalls. Drop an inconsistent trace instead of wrapping
        // a counter or turning diagnostics into a routing failure.
        let Some(inclusive) = end.delta(frame.start) else {
            *state = None;
            return;
        };
        let Some(exclusive) = inclusive.delta(frame.children) else {
            *state = None;
            return;
        };
        l.stages.entry(frame.stage).or_default().add(exclusive);
        if let Some(parent) = l.stack.last_mut() {
            parent.children.add(inclusive);
        } else {
            l.totals = end;
        }
        if frame.id <= MAX_ROWS as u64 {
            l.events.push(Event {
                id: frame.id,
                parent: l.stack.last().map(|p| p.id),
                stage: frame.stage,
                unit: frame.unit,
                groups: frame.groups,
                #[cfg(feature = "congestion-experiment")]
                history: frame.history,
                starting_work: frame.start.work,
                starting_expansions: frame.start.expansions,
                inclusive,
                exclusive,
                status,
                outcome,
                fixed_probes: frontier.map_or(0, |f| f.static_probes().len()),
                generated_probes: frontier.map_or(0, |f| f.probes().len()),
                truncated_frontier: frontier.is_some_and(BlockedFrontier::is_truncated),
            });
        }
    }
    pub(crate) fn finish_trace(&self, strategy: SolveStrategy, out: &Output) {
        if self.trace.0.borrow().is_none() {
            return;
        }
        self.leave(
            out.expanded_states,
            out.status,
            if out.status == Status::Complete {
                "commit"
            } else {
                "rollback"
            },
            None,
        );
        let Some(mut ledger) = self.trace.0.take() else {
            return;
        };
        ledger.events.sort_unstable_by_key(|e| e.id);
        #[derive(Serialize)]
        struct Report<'a> {
            schema: &'static str,
            arm: &'static str,
            status: Status,
            ledger: &'a Ledger,
        }
        let report = Report {
            schema: "kicad-route/solve-trace/1",
            arm: strategy.name,
            status: out.status,
            ledger: &ledger,
        };
        let Ok(bytes) = serde_json::to_vec(&report) else {
            return;
        };
        if bytes.len() <= MAX_BYTES {
            let path = format!("route-trace-{}.json", strategy.arm_index);
            if let Ok(mut file) = OpenOptions::new().write(true).create_new(true).open(path) {
                let _ = file.write_all(&bytes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Limits;

    fn budget() -> WorkBudget {
        let work = WorkBudget::new(Limits::default());
        work.trace.0.replace(Some(Box::default()));
        work.enter("solve", None, 0, 0);
        work
    }

    #[test]
    fn charges_exclude_nested_work_even_on_rollback_and_exhaustion() {
        let mut work = budget();
        work.limits.max_work = 10;
        let unit = Some(RouteUnitId::SingleNet(8));
        work.charge(1).unwrap();
        work.enter("ripup", unit, 0, 1);
        work.charge(2).unwrap();
        work.enter("join", unit, 2, 3);
        {
            let _via = work.observe(Cost::ViaLegality);
            work.charge(7).unwrap();
            assert_eq!(work.charge(1).unwrap_err().status, Status::WorkExhausted);
        }
        work.leave(6, Status::WorkExhausted, "failed", None);
        work.leave(6, Status::WorkExhausted, "rollback", None);
        work.leave(6, Status::WorkExhausted, "rollback", None);
        let ledger = work.trace.0.take().unwrap();
        assert_eq!((ledger.totals.work, ledger.totals.expansions), (10, 6));
        assert_eq!(ledger.stages["ripup"].work, 2);
        assert_eq!(ledger.stages["join"].via_legality, 7);
        assert_eq!(ledger.events[0].parent, Some(2));
        assert_eq!(ledger.events[1].outcome, "rollback");
        assert_eq!(
            ledger.stages.values().map(|s| s.work).sum::<u64>(),
            work.used()
        );
    }

    #[test]
    fn only_detail_is_truncated_and_no_ledger_is_reused() {
        let work = budget();
        for i in 0..MAX_ROWS as u64 {
            work.enter("join", Some(RouteUnitId::SingleNet(1)), 2, i);
            work.charge(1).unwrap();
            work.leave(i + 1, Status::Complete, "path", None);
        }
        work.leave(MAX_ROWS as u64, Status::BudgetExhausted, "rollback", None);
        let ledger = work.trace.0.take().unwrap();
        assert_eq!(ledger.events.len(), MAX_ROWS);
        assert_eq!(ledger.events_seen, MAX_ROWS as u64 + 1);
        assert_eq!(ledger.stages["join"].work, MAX_ROWS as u64);
        assert!(serde_json::to_vec(&ledger).unwrap().len() < MAX_BYTES);
        assert!(WorkBudget::new(Limits::default())
            .trace
            .0
            .borrow()
            .is_none());
    }

    #[test]
    fn failed_outer_ledger_cannot_underflow_on_lost_expansion_counts() {
        let work = budget();
        work.enter("attempt", Some(RouteUnitId::SingleNet(1)), 0, 0);
        work.leave(2, Status::Complete, "routed", None);
        work.leave(0, Status::WorkExhausted, "rollback", None);
        assert!(work.trace.0.borrow().is_none());
    }
}
