//! One bounded routing strategy. Every emitted draft goes back to KiCad
//! before the next decision. A removed signal must be restored before
//! submitting the draft. Failure discards the entire trial.
use super::*;
use crate::state::GeneratedIds;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
enum Step {
    #[default]
    Grid,
    FirstSignals,
    Adjacent,
    Plane,
    OpenExit(u32),
    Rejoin(u32, usize),
    End,
}

#[derive(Default)]
pub(crate) struct Planner {
    next: Step,
    ids: GeneratedIds,
    gaps: BTreeMap<u32, usize>,
    closed_signals: Vec<u32>,
}

pub(crate) fn eligible(q: &Input) -> bool {
    let opts = q.routing_options.as_ref();
    q.layers.len() == 2
        && q.tracks.is_empty()
        && q.vias.is_empty()
        && !q.zones.is_empty()
        && q.zones
            .iter()
            .all(|z| z.refillable && !z.locked && z.net != 0)
        && opts.is_none_or(|v| {
            v == &RoutingOptions::default()
                || v == &RoutingOptions {
                    protect_mode: Some(ProtectMode::Existing),
                    ..Default::default()
                }
        })
}

impl Planner {
    /// A native observation replaces all predicted connectivity. New gaps
    /// on already reconnected signals cannot be carried into plane repair.
    pub(crate) fn observe(&mut self, gaps: BTreeMap<u32, usize>, planes: &BTreeSet<u32>) -> R<()> {
        if gaps
            .keys()
            .any(|n| *n == 0 || self.closed_signals.contains(n))
        {
            return Err(miss("native check found a lost signal"));
        }
        if !matches!(self.next, Step::FirstSignals)
            && gaps
                .iter()
                .any(|(n, k)| !planes.contains(n) && *k > self.gaps.get(n).copied().unwrap_or(0))
        {
            return Err(miss("signal lost connectivity during refill"));
        }
        self.gaps = gaps;
        Ok(())
    }

    pub(crate) fn propose(
        &mut self,
        input: Input,
        planes: &BTreeSet<u32>,
        control: RouteControl,
        states: &mut u64,
        work: &mut u64,
    ) -> R<RefillDraft> {
        let mut trial = Trial {
            input,
            control,
            states,
            work,
            ids: &mut self.ids,
        };
        let mut open = self
            .gaps
            .iter()
            .filter_map(|(&n, &k)| (!planes.contains(&n)).then_some((k, n)))
            .collect::<Vec<_>>();
        open.sort_unstable();
        let nets = open.into_iter().map(|(_, n)| n).collect::<Vec<_>>();
        let one_plane = || -> R<u32> {
            if !nets.is_empty() || self.gaps.len() != 1 {
                return Err(miss("requires a single open plane"));
            }
            self.gaps
                .keys()
                .next()
                .copied()
                .ok_or_else(|| miss("empty plane request"))
        };
        self.next = match self.next {
            Step::Grid => {
                if !eligible(&trial.input) {
                    return Err(miss(
                        "survey requires an empty board with refillable planes",
                    ));
                }
                trial.search(Part::Survey, crate::negotiate::survey_draft)?;
                if trial.input.tracks.is_empty() && trial.input.vias.is_empty() {
                    return Err(miss("no grid connections"));
                }
                Step::FirstSignals
            }
            Step::FirstSignals if !nets.is_empty() => {
                self.closed_signals =
                    trial.search(Part::FirstSignals, |e, x| signals(e, &nets, true, x))?;
                if self.closed_signals.is_empty() {
                    return Err(miss("no signal progress"));
                }
                Step::Adjacent
            }
            Step::Adjacent if !nets.is_empty() => {
                let targets = self
                    .gaps
                    .iter()
                    .filter_map(|(&n, &k)| (!planes.contains(&n)).then_some((n, k)))
                    .collect();
                let choice = trial.search(Part::Repair, |e, x| adjacent(e, &targets, x))?;
                trial.cut(&choice.lift, None)?;
                self.closed_signals = choice.targets.into_iter().chain(choice.lift).collect();
                trial.restore(&self.closed_signals)?;
                Step::Plane
            }
            Step::FirstSignals | Step::Adjacent | Step::Plane => {
                let net = one_plane()?;
                trial.search(Part::Repair, |e, x| plane(e, net, x, false))?;
                Step::OpenExit(net)
            }
            Step::OpenExit(net) if one_plane()? == net => {
                let cut = trial.search(Part::Repair, |e, x| plane_access(e, net, &self.gaps, x))?;
                trial.cut(&cut.nets, Some(&cut.remove))?;
                trial.search(Part::Repair, |e, x| plane(e, net, x, true))?;
                trial.restore(&cut.restore)?;
                self.closed_signals = cut.nets;
                Step::Rejoin(net, self.gaps[&net])
            }
            Step::Rejoin(net, before) if one_plane()? == net && self.gaps[&net] < before => {
                // The restored traces can split a pour. Try one last join
                // only when the measured plane gap count has decreased.
                trial.search(Part::Repair, |e, x| plane(e, net, x, true))?;
                Step::End
            }
            _ => return Err(miss("plane remains disconnected")),
        };
        Ok(RefillDraft {
            tracks: trial.input.tracks,
            vias: trial.input.vias,
        })
    }

    pub(crate) fn finish(&mut self) {
        self.next = Step::End;
    }
}

#[derive(Clone, Copy)]
enum Part {
    Survey,
    FirstSignals,
    Repair,
}

struct Trial<'a> {
    input: Input,
    control: RouteControl,
    states: &'a mut u64,
    work: &'a mut u64,
    ids: &'a mut GeneratedIds,
}

impl Trial<'_> {
    fn charge(&mut self, amount: u64) -> R<()> {
        if amount > self.input.limits.max_work.saturating_sub(*self.work) {
            return Err(Failure::new(
                Status::WorkExhausted,
                "draft inventory exceeds allowance",
            ));
        }
        *self.work += amount;
        Ok(())
    }

    fn search<T>(&mut self, part: Part, run: impl FnOnce(&mut Engine, &mut u64) -> R<T>) -> R<T> {
        let count = self.input.tracks.len() + self.input.vias.len();
        self.charge(count as u64)?;
        let mut request = self.input.clone();
        request.limits.max_work = request.limits.max_work.saturating_sub(*self.work);
        request.max_expansions = request.max_expansions.saturating_sub(*self.states);
        if matches!(part, Part::FirstSignals) {
            request.max_expansions = request.max_expansions * 3 / 4;
        }
        let max = request.max_expansions;
        if max == 0 {
            return Err(Failure::new(
                Status::BudgetExhausted,
                "draft states exhausted",
            ));
        }
        if request.limits.max_work == 0 {
            return Err(Failure::new(Status::WorkExhausted, "draft work exhausted"));
        }
        let control = Some(self.control);
        let model = match BoardModel::new_with_control(request, control, false) {
            Ok(model) => model,
            Err(f) => {
                self.charge(f.work_used)?;
                return Err(f);
            }
        };
        let strategy = if matches!(part, Part::Survey) {
            SolveStrategy::for_arm(2)
        } else {
            SolveStrategy::baseline()
        };
        let mut engine = Engine::from_model(Arc::new(model), control, strategy, false);
        engine.copper.resume_ids(self.ids);
        let mut used = 0;
        let outcome = engine.operation(|tx| {
            let value = run(tx.engine, &mut used)?;
            let e = &*tx.engine;
            let n = e.copper.generated().count() + e.copper.generated_vias().count();
            e.work.search_storage(n + count)?;
            e.work.charge(n as u64)?;
            Ok(value)
        });
        self.charge(engine.work_used())?;
        if used > max {
            return Err(Failure::new(
                Status::InternalError,
                "pass exceeded remaining states",
            ));
        }
        *self.states += used;
        let value = outcome?;
        engine.copper.remember_ids(self.ids);
        self.input.tracks.extend(engine.copper.generated().cloned());
        self.input
            .vias
            .extend(engine.copper.generated_vias().cloned());
        Ok(value)
    }

    fn restore(&mut self, order: &[u32]) -> R<()> {
        if order.is_empty() {
            return Ok(());
        }
        let restored = self.search(Part::Repair, |e, x| signals(e, order, false, x))?;
        if restored != order {
            return Err(miss("signal restoration incomplete"));
        }
        Ok(())
    }

    fn cut(&mut self, nets: &[u32], selected: Option<&BTreeSet<String>>) -> R<()> {
        let total = self.input.tracks.len() + self.input.vias.len();
        let log = u64::from(total.max(1).ilog2()) + 2;
        self.charge(
            (2 + log) * total as u64
                + (self.input.zones.len() + self.input.graphics.len()) as u64 * 2,
        )?;
        if nets.is_empty()
            || nets.len() > 2
            || nets.contains(&0)
            || self.input.zones.iter().any(|z| nets.contains(&z.net))
            || self.input.graphics.iter().any(|g| nets.contains(&g.net))
        {
            return Err(miss("protected signal"));
        }
        let mut changed = BTreeSet::new();
        let mut removed = 0;
        let mut keep = |net: u32, locked: bool, id: &str| {
            if locked || !nets.contains(&net) || selected.is_some_and(|ids| !ids.contains(id)) {
                return true;
            }
            changed.insert(net);
            removed += 1;
            false
        };
        self.input.tracks.retain(|t| keep(t.net, t.locked, &t.id));
        self.input.vias.retain(|v| keep(v.net, v.locked, &v.id));
        if changed.len() != nets.len() || selected.is_some_and(|ids| ids.len() != removed) {
            return Err(miss("generated cut failed protection check"));
        }
        self.charge(removed as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_observations_cannot_reopen_signals() {
        let mut planner = Planner {
            next: Step::FirstSignals,
            ..Default::default()
        };
        let planes = BTreeSet::from([1]);
        planner
            .observe(BTreeMap::from([(1, 3), (2, 2), (3, 1)]), &planes)
            .unwrap();
        planner.closed_signals = vec![2];
        planner.next = Step::Adjacent;
        assert!(planner
            .observe(BTreeMap::from([(1, 1), (2, 1)]), &planes)
            .is_err());
        assert!(planner
            .observe(BTreeMap::from([(1, 1), (4, 1)]), &planes)
            .is_err());
        assert!(planner
            .observe(BTreeMap::from([(1, 1), (3, 2)]), &planes)
            .is_err());
        planner
            .observe(BTreeMap::from([(1, 4), (3, 1)]), &planes)
            .unwrap();
    }

    #[test]
    fn cut_costs_survive_failure_and_only_named_unlocked_copper_moves() {
        let mut q = super::super::tests::fixture();
        let mut t = q.tracks[0].clone();
        t.locked = false;
        t.net = 2;
        let mut locked = t.clone();
        locked.id = "locked".to_string();
        locked.locked = true;
        let mut keep = t.clone();
        keep.id = "untouched".to_string();
        q.tracks = vec![t.clone(), locked.clone(), keep.clone()];
        let (mut work, mut states, mut ids) = (0, 0, GeneratedIds::default());
        let mut trial = Trial {
            input: q,
            control: RouteControl {
                deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
                cancelled: || false,
            },
            work: &mut work,
            states: &mut states,
            ids: &mut ids,
        };
        assert!(trial.cut(&[1], None).is_err());
        assert!(trial
            .cut(&[2], Some(&BTreeSet::from([locked.id.clone()])))
            .is_err());
        assert_eq!(trial.input.tracks.len(), 3);
        let spent = *trial.work;
        assert!(spent > 0);
        trial.cut(&[2], Some(&BTreeSet::from([t.id]))).unwrap();
        assert_eq!(trial.input.tracks, vec![locked, keep]);
        assert!(*trial.work > spent);
        trial.input.limits.max_work = *trial.work;
        assert_eq!(
            trial.cut(&[2], None).unwrap_err().status,
            Status::WorkExhausted
        );
        assert_eq!(trial.input.tracks.len(), 2);
    }
}
