//! Records for the one-way search. Reopening a settled state is legal:
//! a cheaper path supersedes the previous cost, but the earlier visits
//! still count towards the work and storage limits.
use super::{
    records::History, Failure, FxHashMap, PathEdge, PlacedViaKey, Position, Records, State,
    TrackViaBlockedArena, ViaHistoryArena, WorkBudget,
};

// Track arrivals have one of four directions, or no direction when
// direction is immaterial. Only a source or a via may have the other
// flags, and neither has an incoming track direction.
#[inline]
fn pack(s: State) -> Option<Position> {
    if s.via_history != 0 || s.track_via_blocked != 0 || s.via_count != 0 || s.run_origin_nm != 0 {
        return None;
    }
    let code = match (s.direction, s.arrived_by_via, s.is_via_goal, s.via_only) {
        (d @ 0..=4, false, false, false) => d,
        (4, false, false, true) => 5,
        (4, true, goal, false) => 6 + u8::from(goal),
        _ => return None,
    };
    Position::with_code(s.at, s.layer, code)
}

#[inline]
fn unpack(p: Position) -> State {
    let code = (p.0 & 7) as u8;
    let base = p.backward();
    State {
        at: base.at,
        layer: base.layer,
        direction: code.min(4),
        arrived_by_via: code >= 6,
        is_via_goal: code == 7,
        via_only: code == 5,
        via_history: 0,
        via_count: 0,
        track_via_blocked: 0,
        run_origin_nm: 0,
    }
}

const PARENT: u8 = 1;
const VIA: u8 = 2;
const SETTLED: u8 = 4;

// The endpoints and layer of a track are in the two keys. A via also
// needs its full span and kind, which may differ from the search move.
#[derive(Default)]
struct Record {
    cost: u64,
    previous: u64,
    visits: u32,
    flags: u8,
    span: [u8; 3],
}
const _: () = assert!(crate::model::MAX_EXPANSIONS < u32::MAX as u64);

#[derive(Default)]
pub(super) struct Compact {
    records: FxHashMap<Position, Record>,
    parents: usize,
    settled: usize,
}
impl Compact {
    #[inline]
    fn popped(&self, state: State, cost: u64, work: &WorkBudget) -> Result<bool, Failure> {
        let Some(r) = self.records.get(&pack(state).expect("queued state")) else {
            return Ok(false);
        };
        if r.cost != cost {
            return Ok(false);
        }
        // Every prior visit had a strictly greater cost except possibly
        // the last one. A dominance scan would inspect them all.
        if r.visits != 0 {
            work.charge_each(u64::from(r.visits))?;
        }
        Ok(r.flags & SETTLED == 0)
    }

    #[inline]
    fn extra(&self, state: State, cost: u64, work: &WorkBudget) -> Result<Option<usize>, Failure> {
        let Some(r) = pack(state).and_then(|p| self.records.get(&p)) else {
            return Ok(Some(3));
        };
        if r.cost <= cost {
            return Ok(None);
        }
        if r.visits != 0 {
            work.charge_each(u64::from(r.visits))?;
        }
        Ok(Some(1 + usize::from(r.flags & PARENT == 0)))
    }

    #[inline]
    fn update(&mut self, key: State, cost: u64, prev: State, edge: PathEdge) {
        let r = self
            .records
            .entry(pack(key).expect("admitted arrival"))
            .or_default();
        self.parents += usize::from(r.flags & PARENT == 0);
        r.cost = cost;
        r.previous = pack(prev).expect("admitted predecessor").0;
        r.flags = PARENT;
        match edge {
            PathEdge::Via(v) => {
                debug_assert_eq!((v.at, v.at), (prev.at, key.at));
                r.flags |= VIA;
                r.span = [v.start_layer, v.end_layer, v.kind];
            }
            PathEdge::Track { start, end, layer } => {
                debug_assert_eq!((start, end, layer), (prev.at, key.at, prev.layer));
            }
        }
    }

    #[inline]
    fn visit(&mut self, state: State) {
        let r = self
            .records
            .get_mut(&pack(state).expect("settled state"))
            .expect("queued state");
        self.settled += usize::from(r.visits == 0);
        r.visits += 1;
        r.flags |= SETTLED;
    }

    #[inline]
    fn parent(&self, state: State) -> Option<(State, PathEdge)> {
        let r = self.records.get(&pack(state)?)?;
        if r.flags & PARENT == 0 {
            return None;
        }
        let prev = unpack(Position(r.previous));
        let edge = if r.flags & VIA == 0 {
            PathEdge::Track {
                start: prev.at,
                end: state.at,
                layer: prev.layer,
            }
        } else {
            let [start_layer, end_layer, kind] = r.span;
            PathEdge::Via(PlacedViaKey {
                at: state.at,
                start_layer,
                end_layer,
                kind,
            })
        };
        Some((prev, edge))
    }
}

type Visit = (u32, u32, u16, u64);
type Settled = FxHashMap<State, History<Visit>>;

// Group comparable histories while retaining direction, arrival flags
// and the run origin used for same-net hole clearance.
#[inline]
fn group(s: State) -> State {
    State {
        via_history: 0,
        track_via_blocked: 0,
        via_count: 0,
        ..s
    }
}

#[inline]
fn dominated(
    settled: &Settled,
    arena: &ViaHistoryArena,
    tv: &TrackViaBlockedArena,
    state: State,
    g: u64,
    work: &WorkBudget,
) -> Result<bool, Failure> {
    if let Some(list) = settled.get(&group(state)) {
        for &(v, b, n, cost) in list.as_slice() {
            work.charge(1)?;
            if cost <= g
                && n <= state.via_count
                && arena.is_subset(v, state.via_history)
                && tv.is_subset(b, state.track_via_blocked)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) enum ForwardRecords {
    Compact(Compact),
    Full {
        best: Records<State, (State, PathEdge)>,
        settled: Settled,
    },
}

impl ForwardRecords {
    pub(super) fn new(simple: bool) -> Self {
        if simple {
            Self::Compact(Compact::default())
        } else {
            Self::Full {
                best: Records::new(),
                settled: Settled::default(),
            }
        }
    }
    #[inline]
    pub(super) fn entries(&self) -> usize {
        match self {
            Self::Compact(c) => c.records.len() + c.parents,
            Self::Full { best, .. } => best.len() + best.parents(),
        }
    }
    #[inline]
    pub(super) fn settled(&self) -> usize {
        match self {
            Self::Compact(c) => c.settled,
            Self::Full { settled, .. } => settled.len(),
        }
    }
    #[inline]
    pub(super) fn add_root(&mut self, state: State) {
        match self {
            Self::Compact(c) => {
                c.records
                    .insert(pack(state).expect("admitted root"), Record::default());
            }
            Self::Full { best, .. } => best.add_root(state),
        }
    }
    #[inline]
    pub(super) fn visit(&mut self, s: State, cost: u64) {
        match self {
            Self::Compact(c) => c.visit(s),
            Self::Full { settled, .. } => {
                let item = (s.via_history, s.track_via_blocked, s.via_count, cost);
                settled
                    .entry(group(s))
                    .and_modify(|v| v.push(item))
                    .or_insert(History::One(item));
            }
        }
    }
    #[inline]
    pub(super) fn popped(
        &self,
        state: State,
        cost: u64,
        arena: &ViaHistoryArena,
        tv: &TrackViaBlockedArena,
        work: &WorkBudget,
    ) -> Result<bool, Failure> {
        match self {
            Self::Compact(c) => c.popped(state, cost, work),
            Self::Full { best, settled } => Ok(best.get(&state) == Some(&cost)
                && !dominated(settled, arena, tv, state, cost, work)?),
        }
    }
    #[inline]
    pub(super) fn extra(
        &self,
        state: State,
        cost: u64,
        arena: &ViaHistoryArena,
        tv: &TrackViaBlockedArena,
        work: &WorkBudget,
    ) -> Result<Option<usize>, Failure> {
        match self {
            Self::Compact(c) => c.extra(state, cost, work),
            Self::Full { best, settled } => {
                let Some(extra) = best.extra(&state, cost, false) else {
                    return Ok(None);
                };
                Ok((!dominated(settled, arena, tv, state, cost, work)?).then_some(extra))
            }
        }
    }
    #[inline]
    pub(super) fn update(&mut self, key: State, cost: u64, parent: (State, PathEdge)) {
        match self {
            Self::Compact(c) => c.update(key, cost, parent.0, parent.1),
            Self::Full { best, .. } => {
                best.update(key, cost, parent);
            }
        }
    }
    #[inline]
    pub(super) fn parent(&self, state: &State) -> Option<(State, PathEdge)> {
        match self {
            Self::Compact(c) => c.parent(*state),
            Self::Full { best, .. } => best.parent(state).copied(),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Limits, MAX_NM};
    fn root() -> State {
        State {
            at: [0, 0],
            layer: 31,
            arrived_by_via: false,
            direction: 4,
            is_via_goal: false,
            via_only: false,
            via_history: 0,
            track_via_blocked: 0,
            via_count: 0,
            run_origin_nm: 0,
        }
    }
    #[test]
    fn every_legal_arrival_has_a_distinct_position() {
        let mut seen = std::collections::HashSet::new();
        for at in [
            [-MAX_NM, MAX_NM],
            [MAX_NM, -MAX_NM],
            [0, 0],
            [-1, 0],
            [0, -1],
        ] {
            for layer in 0..32 {
                let source = State {
                    at,
                    layer,
                    ..root()
                };
                for state in (0..=4)
                    .map(|direction| State {
                        direction,
                        ..source
                    })
                    .chain([
                        State {
                            via_only: true,
                            ..source
                        },
                        State {
                            arrived_by_via: true,
                            ..source
                        },
                        State {
                            arrived_by_via: true,
                            is_via_goal: true,
                            ..source
                        },
                    ])
                {
                    let pos = pack(state).unwrap();
                    assert!(seen.insert(pos));
                    assert_eq!(unpack(pos), state);
                }
            }
        }
        for state in [
            State {
                at: [1 << 27, 0],
                ..root()
            },
            State {
                at: [0, -(1 << 27) - 1],
                ..root()
            },
            State {
                at: [i64::MAX, i64::MIN],
                ..root()
            },
            State {
                layer: 32,
                ..root()
            },
            State {
                direction: 5,
                ..root()
            },
            State {
                via_history: 1,
                ..root()
            },
            State {
                via_count: 1,
                ..root()
            },
            State {
                track_via_blocked: 1,
                ..root()
            },
            State {
                run_origin_nm: -1,
                ..root()
            },
            State {
                is_via_goal: true,
                ..root()
            },
            State {
                via_only: true,
                arrived_by_via: true,
                ..root()
            },
            State {
                direction: 2,
                arrived_by_via: true,
                ..root()
            },
        ] {
            assert!(pack(state).is_none(), "{state:?}");
        }
    }
    #[test]
    fn reopened_states_match_full_history_and_work_limits() {
        let arena = ViaHistoryArena::new();
        let blocked = TrackViaBlockedArena::new();
        let start = root();
        let at = [-100, 0];
        let target = State {
            at,
            direction: 2,
            ..start
        };
        let track = PathEdge::Track {
            start: start.at,
            end: at,
            layer: start.layer,
        };
        for max_work in [
            0, 1, 2, 3, 6, 7, 12, 47, 126, 127, 128, 255, 256, 257, 1024, 4096, 65536,
        ] {
            let test = |simple: bool| {
                let mut b = ForwardRecords::new(simple);
                let work = WorkBudget::new(Limits {
                    max_work,
                    ..Limits::default()
                });
                b.add_root(start);
                b.add_root(start);
                assert!(b.popped(start, 0, &arena, &blocked, &work).unwrap());
                b.visit(start, 0);
                assert_eq!((b.entries(), b.settled(), b.parent(&start)), (1, 1, None));
                let mut run = || -> Result<(), Failure> {
                    for g in (1..=80).rev() {
                        let extra = b.extra(target, g, &arena, &blocked, &work)?;
                        assert_eq!(extra, Some(if g == 80 { 3 } else { 1 }));
                        b.update(target, g, (start, track));
                        assert_eq!(b.parent(&target), Some((start, track)));
                        assert!(!b.popped(target, g + 1, &arena, &blocked, &work)?);
                        assert!(b.popped(target, g, &arena, &blocked, &work)?);
                        b.visit(target, g);
                        assert_eq!((b.entries(), b.settled()), (3, 2));
                        assert_eq!(b.extra(target, g, &arena, &blocked, &work)?, None);
                        assert!(!b.popped(target, g, &arena, &blocked, &work)?);
                    }
                    Ok(())
                };
                (run(), work.used(), b.entries(), b.settled())
            };
            let full = test(false);
            assert_eq!(test(true), full, "limit {max_work}");
            if max_work == 65536 {
                assert_eq!(full, (Ok(()), 9560, 3, 2));
            }
        }
    }

    #[test]
    fn via_span_and_kind_survive_reverse_travel_and_replacement() {
        let start = State {
            via_only: true,
            ..root()
        };
        let end = State {
            layer: 3,
            via_only: false,
            arrived_by_via: true,
            is_via_goal: true,
            ..start
        };
        let mut b = ForwardRecords::new(true);
        b.add_root(start);
        for (cost, start_layer, end_layer, kind) in [(9, 0, 31, 0), (7, 3, 31, 1)] {
            let edge = PathEdge::Via(PlacedViaKey {
                at: start.at,
                start_layer,
                end_layer,
                kind,
            });
            b.update(end, cost, (start, edge));
            assert_eq!(b.parent(&end), Some((start, edge)));
            assert_eq!(b.entries(), 3);
        }
    }
}
