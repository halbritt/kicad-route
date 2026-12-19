//! One site per through via, including fully blocked and unpriced sites.
//! A through via has the same span and price from every incoming layer.
//! Store it once and reconstruct the directed moves in original layer order.
//! Partial spans still depend on the incoming layer and keep their full lists.
use super::{Failure, FxHashMap, PlacedViaKey, Point, WorkBudget};
use std::collections::hash_map::Entry;

type Move = (u8, PlacedViaKey, u64);
type Block = (u8, u8, bool);

pub(super) enum Site {
    Allowed(u64),
    Blocked(bool),
    Empty,
}

pub(super) enum ViaCache {
    Through(FxHashMap<Point, Site>),
    General(FxHashMap<(Point, u8), (Box<[Move]>, Box<[Block]>)>),
}

impl ViaCache {
    pub(super) fn new(through_only: bool) -> Self {
        if through_only {
            Self::Through(FxHashMap::default())
        } else {
            Self::General(FxHashMap::default())
        }
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Through(cache) => cache.len(),
            Self::General(cache) => cache.len(),
        }
    }

    // Called only when independent of route history, via count and pad escape.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn transitions(
        &mut self,
        work: &WorkBudget,
        at: Point,
        from: u8,
        layers: usize,
        want_blocked: bool,
        moves: &mut Vec<Move>,
        blocked: &mut Vec<Block>,
        visit: &impl Fn(
            Point,
            usize,
            &[PlacedViaKey],
            u16,
            bool,
            &mut Vec<Move>,
            Option<&mut Vec<Block>>,
        ) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        debug_assert!(moves.is_empty() && blocked.is_empty());
        let size = self.len();
        match self {
            Self::Through(cache) => {
                let last = (layers - 1) as u8;
                match cache.entry(at) {
                    Entry::Occupied(hit) => {
                        work.charge(1)?;
                        match *hit.get() {
                            Site::Allowed(cost) => {
                                let via = PlacedViaKey {
                                    at,
                                    start_layer: 0,
                                    end_layer: last,
                                    kind: 0,
                                };
                                for layer in 0..=last {
                                    if layer != from {
                                        moves.push((layer, via, cost));
                                    }
                                }
                            }
                            Site::Blocked(generated) if want_blocked => {
                                blocked.push((0, last, generated))
                            }
                            _ => (),
                        }
                    }
                    Entry::Vacant(slot) => {
                        visit(at, from as usize, &[], 0, false, moves, Some(blocked))?;
                        work.search_storage(size + 1)?;
                        slot.insert(match (moves.first(), blocked.first()) {
                            (Some(&(_, _, cost)), None) => {
                                debug_assert_eq!(moves.len(), layers - 1);
                                debug_assert!(moves.iter().all(|&(to, via, price)| {
                                    to != from
                                        && price == cost
                                        && via.at == at
                                        && (via.start_layer, via.end_layer, via.kind)
                                            == (0, last, 0)
                                }));
                                Site::Allowed(cost)
                            }
                            (None, Some(&(_, _, generated))) => {
                                debug_assert_eq!(blocked, &[(0, last, generated)]);
                                Site::Blocked(generated)
                            }
                            (None, None) => Site::Empty,
                            _ => unreachable!("a through via has only one span"),
                        });
                    }
                }
            }
            Self::General(cache) => match cache.entry((at, from)) {
                Entry::Occupied(hit) => {
                    work.charge(1)?;
                    let (directions, obstacles) = hit.get();
                    moves.extend_from_slice(directions);
                    if want_blocked {
                        blocked.extend_from_slice(obstacles);
                    }
                }
                Entry::Vacant(slot) => {
                    visit(at, from as usize, &[], 0, false, moves, Some(blocked))?;
                    work.search_storage(size + 1)?;
                    slot.insert((moves.as_slice().into(), blocked.as_slice().into()));
                }
            },
        }
        if !want_blocked {
            blocked.clear();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Limits;

    #[test]
    fn replay_preserves_directed_exits_and_optional_blocked_spans() {
        for through_only in [true, false] {
            for generated in [None, Some(false), Some(true)] {
                let work = WorkBudget::new(Limits::default());
                let mut cache = ViaCache::new(through_only);
                let mut first = [true; 4];
                for from in [1u8, 3, 1, 2, 3, 2] {
                    let at = [18, 99];
                    let key = if through_only { 0 } else { from as usize };
                    let miss = std::mem::take(&mut first[key]);
                    let mut moves = Vec::new();
                    let mut blocked = Vec::new();
                    let want = !miss;
                    let previous = work.used();
                    let start = if through_only { 0 } else { from.min(2) };
                    let via = PlacedViaKey {
                        at,
                        start_layer: start,
                        end_layer: 3,
                        kind: u8::from(!through_only),
                    };
                    let expected: Vec<_> = if through_only && generated.is_some() {
                        Vec::new()
                    } else {
                        (start..4)
                            .filter(|&to| to != from)
                            .map(|to| (to, via, 91))
                            .collect()
                    };
                    let spans: Vec<_> = generated.map(|g| (0, 3, g)).into_iter().collect();
                    cache
                        .transitions(
                            &work,
                            at,
                            from,
                            4,
                            want,
                            &mut moves,
                            &mut blocked,
                            &|_, layer, prior, count, escape, out, obstacles| {
                                assert!(miss && prior.is_empty() && count == 0 && !escape);
                                assert_eq!(layer, usize::from(from));
                                out.extend_from_slice(&expected);
                                obstacles.unwrap().extend_from_slice(&spans);
                                work.charge(17)
                            },
                        )
                        .unwrap();
                    assert_eq!(work.used() - previous, if miss { 17 } else { 1 });
                    assert_eq!(moves, expected);
                    assert_eq!(blocked, if want { spans } else { Vec::new() });
                }
                assert_eq!(cache.len(), if through_only { 1 } else { 3 });
            }
        }
    }
}
