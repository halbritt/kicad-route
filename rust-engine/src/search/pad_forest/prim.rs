//! Choose the next component in Prim order. Geometry and trial budgets
//! remain with the caller, which may stop before the forest is complete.
use super::Point;
use crate::{budget::WorkBudget, model::Failure};
mod shared;
mod spatial;
pub(crate) use shared::Forests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Choice {
    pub group: usize,
    // Origin component, origin pin and destination pin.
    pub edge: Option<(usize, usize, usize)>,
}

pub(super) struct Prim<'a, T> {
    pins: &'a [Vec<(Point, u32, T)>],
    in_tree: Vec<bool>,
    nearest: Vec<Option<(u128, usize, usize, usize)>>,
    indexed: Option<Indexed>,
}

struct Indexed {
    order: Order,
    remaining: usize,
    singletons: bool,
}

enum Order {
    Spatial(spatial::Tree),
    Prefix(std::vec::IntoIter<Choice>),
}

// Each new tree consumes a previously unused layer. Every incoming
// span consumes an expansion or terminates the search. Include the
// final attempt even if this arm has already used its allowance.
pub(super) fn prefix_len(groups: usize, share: u64) -> usize {
    groups.min(share.saturating_add(33).min(8192) as usize)
}

impl<'a, T> Prim<'a, T> {
    pub fn planned(
        shared: &Forests,
        pins: &'a [Vec<(Point, u32, T)>],
        share: u64,
        spare: usize,
    ) -> Self {
        match shared.order(pins, share, spare) {
            Some(order) => Self::with_order(pins, order),
            None => Self::new(pins, share, spare),
        }
    }

    pub fn new(pins: &'a [Vec<(Point, u32, T)>], share: u64, spare: usize) -> Self {
        #[cfg(feature = "cuda")]
        if let Some(order) = super::device::order(pins, share, spare) {
            return Self::with_order(pins, order);
        }
        // Amortize construction only over a substantial run of updates.
        if pins.len() >= 256 && share >= 64 {
            if let Some(tree) = spatial::Tree::new(pins, spare) {
                return Self::indexed(pins, Order::Spatial(tree));
            }
        }
        Self::cpu(pins)
    }

    fn with_order(pins: &'a [Vec<(Point, u32, T)>], order: Vec<Choice>) -> Self {
        Self::indexed(pins, Order::Prefix(order.into_iter()))
    }

    fn indexed(pins: &'a [Vec<(Point, u32, T)>], order: Order) -> Self {
        Self {
            pins,
            in_tree: vec![false; pins.len()],
            nearest: Vec::new(),
            indexed: Some(Indexed {
                order,
                remaining: pins.iter().map(Vec::len).sum(),
                singletons: pins.iter().all(|group| group.len() == 1),
            }),
        }
    }

    fn cpu(pins: &'a [Vec<(Point, u32, T)>]) -> Self {
        Self {
            pins,
            in_tree: vec![false; pins.len()],
            nearest: vec![None; pins.len()],
            indexed: None,
        }
    }

    pub fn next(&mut self, work: &WorkBudget) -> Result<Choice, Failure> {
        work.charge(self.pins.len() as u64)?;
        if let Some(indexed) = &mut self.indexed {
            return Ok(match &mut indexed.order {
                Order::Spatial(tree) => tree.next(),
                Order::Prefix(choices) => choices
                    .next()
                    .expect("forest covers the expansion allowance"),
            });
        }
        let group = (0..self.pins.len())
            .filter(|&i| !self.in_tree[i])
            .min_by_key(|&i| (self.nearest[i].is_none(), self.nearest[i], i))
            .expect("one choice per unvisited component");
        Ok(Choice {
            group,
            edge: self.nearest[group].map(|(_, i, a, b)| (i, a, b)),
        })
    }

    pub fn advance(&mut self, i: usize, work: &WorkBudget) -> Result<(), Failure> {
        self.in_tree[i] = true;
        work.charge(self.pins.len() as u64)?;
        if let Some(indexed) = &mut self.indexed {
            indexed.remaining -= self.pins[i].len();
            // Each origin pin inspects all remaining pins. Preserve the
            // indivisible charge per destination group at control boundaries.
            if indexed.singletons {
                work.charge_each(indexed.remaining as u64)?;
            } else if !work.try_replay(indexed.remaining as u64 * self.pins[i].len() as u64) {
                for (k, other) in self.pins.iter().enumerate() {
                    if !self.in_tree[k] {
                        for _ in &self.pins[i] {
                            work.charge(other.len() as u64)?;
                        }
                    }
                }
            }
            match &mut indexed.order {
                Order::Spatial(tree) => tree.advance(i, &self.pins[i]),
                Order::Prefix(_) => {}
            }
            return Ok(());
        }
        for (k, other) in self.pins.iter().enumerate() {
            if self.in_tree[k] {
                continue;
            }
            for (source_pin, &(a, mask, _)) in self.pins[i].iter().enumerate() {
                work.charge(other.len() as u64)?;
                for (destination_pin, &(b, layers, _)) in other.iter().enumerate() {
                    if mask & layers == 0 {
                        continue;
                    }
                    let distance = u128::from(a[0].abs_diff(b[0])).pow(2)
                        + u128::from(a[1].abs_diff(b[1])).pow(2);
                    let value = (distance, i, source_pin, destination_pin);
                    if self.nearest[k].is_none_or(|old| value < old) {
                        self.nearest[k] = Some(value);
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Limits, Status};

    type Group = Vec<(Point, u32, ())>;

    fn tied_pins() -> Vec<Group> {
        vec![
            vec![([0, 0], 1, ()), ([10, 0], 2, ())],
            vec![([80, 0], 1, ()), ([1, 0], 1, ())],
            vec![([-1, 0], 1, ()), ([10, 2], 2, ())],
            vec![([11, 0], 2, ())],
            vec![([0, 0], 4, ()), ([0, 0], 4, ())],
        ]
    }

    fn collect(
        forest: &mut Prim<'_, ()>,
        n: usize,
        limit: u64,
    ) -> (Vec<Choice>, Result<(), Status>, u64) {
        let work = WorkBudget::new(Limits {
            max_work: limit,
            ..Limits::default()
        });
        let mut path = Vec::new();
        let result = (|| -> Result<(), Failure> {
            for _ in 0..n {
                let c = forest.next(&work)?;
                path.push(c);
                forest.advance(c.group, &work)?;
            }
            Ok(())
        })();
        (path, result.map_err(|e| e.status), work.used())
    }

    #[test]
    fn shared_prefix_preserves_order_membership_and_each_work_boundary() {
        let cache = Forests::default();
        let mut pins: Vec<Group> = (0..256)
            .map(|i| vec![([i * 11, 0], 1, ()), ([i * 11, 5], 2, ())])
            .collect();
        for variant in 0..5 {
            match variant {
                1 => pins[1][0].0[0] = 9999,
                2 => pins[0][1].1 = 4,
                3 => {
                    let pin = pins[1].remove(0);
                    pins[0].push(pin);
                }
                4 => pins[0].reverse(),
                _ => {}
            }
            for share in [64, 111] {
                let n = prefix_len(pins.len(), share);
                let order = cache.order(&pins, share, 100_000).unwrap();
                assert_eq!(order.len(), n);
                for cap in [0, 257, 513, 1029, 15_000, 100_000_000] {
                    assert_eq!(
                        collect(&mut Prim::planned(&cache, &pins, share, 100_000), n, cap),
                        collect(&mut Prim::cpu(&pins), n, cap)
                    );
                }
            }
        }
        assert!(cache.order(&pins, 64, 10).is_none());
        pins[0].clear();
        assert!(cache.order(&pins, 64, 100_000).is_none());
    }

    #[test]
    fn ties_prefer_origin_then_local_pin_then_destination_group() {
        let pins = tied_pins();
        let (path, status, work) = collect(&mut Prim::cpu(&pins), pins.len(), 100);
        // 2 n^2 visits and one comparison per cross-group pair.
        assert_eq!((status, work), (Ok(()), 50 + 32));
        let order: Vec<_> = path.iter().map(|c| (c.group, c.edge)).collect();
        assert_eq!(
            order,
            vec![
                (0, None),
                (2, Some((0, 0, 0))),
                (1, Some((0, 0, 1))),
                (3, Some((0, 1, 0))),
                (4, None),
            ]
        );
    }

    #[test]
    fn spatial_orders_reproduce_scalar_choices_and_budget_stops() {
        let check = |pins: &[Group], limit| {
            let tree = spatial::Tree::new(pins, usize::MAX).unwrap();
            let mut indexed = Prim::indexed(pins, Order::Spatial(tree));
            assert_eq!(
                collect(&mut indexed, pins.len(), limit),
                collect(&mut Prim::cpu(pins), pins.len(), limit),
                "limit {limit} for {} groups",
                pins.len()
            );
        };
        for limit in 0..=84 {
            check(&tied_pins(), limit);
        }
        // Spread source visits in multiple groups, including incomplete
        // powers of two. Later visits can win a tie on original pin index.
        for size in [12, 13, 17, 32, 65, 129] {
            let mut pins = tied_pins();
            let row: Group = (0..size)
                .map(|i| ([i * 10 - 80, i % 3], 1 << (i % 4), ()))
                .collect();
            pins[0].extend_from_slice(&row);
            pins[1].extend(row.iter().rev().copied());
            pins.push(row);
            for limit in [0, 137, 1024, 8192, 5_000_000] {
                check(&pins, limit);
            }
        }
        // Ties between leaves, duplicate sites, and disconnected islands.
        for size in [12, 13, 24, 25, 256, 513] {
            let mut pins = vec![];
            for i in 0..size {
                let p = [i % 17 - 8, i % 7 - 4];
                pins.push(vec![(p, 1 << (i % 3), ())]);
            }
            for limit in [8191, 8192, 8193, 5_000_000] {
                check(&pins, limit);
            }
            for (i, group) in pins.iter_mut().enumerate().step_by(5) {
                group.push(([i as i64 - 37, 11], 3, ()));
                group.push(([7, 0], 4, ()));
            }
            for limit in [8191, 8192, 8193, 5_000_000] {
                check(&pins, limit);
            }
        }
    }

    #[test]
    fn spatial_build_declines_unsupported_pins_and_small_allowances() {
        for pins in [
            vec![],
            vec![vec![]],
            vec![vec![([0, 0], 0, ())]],
            vec![vec![([0, -(1 << 30)], 1, ())]],
            vec![vec![([1 << 30, 0], 1, ())]],
        ] {
            assert!(spatial::Tree::new(&pins, usize::MAX).is_none());
        }
        let pins = vec![vec![([0, 0], 1, ())]; 256];
        assert!(Prim::new(&pins, 100, 1).indexed.is_none());
        assert!(Prim::new(&pins, 2, usize::MAX).indexed.is_none());
        assert!(Prim::new(&pins, 100, usize::MAX).indexed.is_some());
    }

    #[cfg(feature = "cuda")]
    #[test]
    fn invalid_or_oversize_device_forests_use_cpu() {
        use super::super::device::dispatch;
        for pins in [
            vec![],
            vec![vec![]],
            vec![vec![([0, 0], 0, ())]],
            vec![vec![([100_000_001, 0], 1, ())]],
            vec![vec![([0, 0], 1, ()); 8193]],
        ] {
            assert!(dispatch(&pins, 100, usize::MAX, |_, _| true).is_none());
        }
        assert!(dispatch(&tied_pins(), 100, 1, |_, _| true).is_none());
        assert!(dispatch(&tied_pins(), 100, 500, |_, _| false).is_none());
    }

    #[cfg(feature = "cuda")]
    #[test]
    #[ignore = "requires a CUDA device"]
    fn device_single_pin_groups_preserve_lexicographic_ties_and_restarts() {
        use super::super::device::dispatch;
        for count in [1, 31, 32, 33, 1024, 1025, 2048, 2049, 4096, 4097, 8192] {
            // Identical low words, different high words, duplicate sites and
            // disconnected layers exercise all four words in the reduction.
            let groups: Vec<Group> = (0..count)
                .map(|j| {
                    let x = ((j * 7 % 23) as i64 - 11) * 8_388_608;
                    let y = ((j % 5) as i64 - 2) * 65_536 + (j % 3) as i64;
                    vec![([x, y], 1u32 << (j % 7), ())]
                })
                .collect();
            let share = if count <= 2048 { u64::MAX } else { 243 };
            let order = dispatch(&groups, share, usize::MAX, |_, _| true).expect("GPU required");
            let steps = prefix_len(count, share);
            assert_eq!(order.len(), steps);
            let expected = collect(&mut Prim::cpu(&groups), steps, 100_000_000);
            let actual = collect(&mut Prim::with_order(&groups, order), steps, 100_000_000);
            assert_eq!(actual, expected, "{count} single-pin groups");
        }
    }

    #[cfg(feature = "cuda")]
    #[test]
    #[ignore = "requires a CUDA device"]
    fn device_large_initial_component_preserves_pin_numbers_and_work() {
        use super::super::device::dispatch;
        for (first, count) in [
            (63, 127),
            (64, 127),
            (65, 128),
            (128, 129),
            (129, 130),
            (255, 1024),
            (256, 1025),
            (513, 2049),
            (4096, 4097),
        ] {
            // Source pin zero and the last pin tie. A third layer can only be
            // reached from the middle of the initial component. Other layers
            // require restarts and use previously selected singleton sources.
            let mut seed = vec![([0, 0], 1, ()); first];
            seed[first / 2] = ([100_000_000, 100_000_000], 4, ());
            seed[first - 1] = ([0, 0], 3, ());
            let mut groups = vec![seed];
            for j in 1..count {
                let x = ((j % 11) as i64 - 5) * 65_536;
                let y = ((j % 7) as i64 - 3) * 8_388_608;
                groups.push(vec![([x, y], 1u32 << (j % 5), ())]);
            }
            let share = if count < 1024 { u64::MAX } else { 171 };
            let order = dispatch(&groups, share, usize::MAX, |_, _| true).expect("GPU required");
            let steps = prefix_len(count, share);
            assert_eq!(order.len(), steps);
            let expected = collect(&mut Prim::cpu(&groups), steps, 100_000_000);
            assert!(expected.1.is_ok());
            let result = collect(
                &mut Prim::with_order(&groups, order.clone()),
                steps,
                100_000_000,
            );
            assert_eq!(result, expected, "{first} source pins, {count} groups");
            if count < 1024 {
                for cap in [0, 1, expected.2 / 2, expected.2 - 1, expected.2] {
                    assert_eq!(
                        collect(&mut Prim::with_order(&groups, order.clone()), steps, cap),
                        collect(&mut Prim::cpu(&groups), steps, cap)
                    );
                }
            }
        }
    }

    #[cfg(feature = "cuda")]
    #[test]
    #[ignore = "requires a CUDA device"]
    fn device_grid_distance_and_rank_boundaries_preserve_order_and_work() {
        use super::super::device::dispatch;
        let check = |groups: &[Group]| {
            let order = dispatch(groups, u64::MAX, usize::MAX, |_, _| true).expect("GPU required");
            let expected = collect(&mut Prim::cpu(groups), groups.len(), 100_000_000);
            assert!(expected.1.is_ok());
            let actual = collect(
                &mut Prim::with_order(groups, order),
                groups.len(),
                100_000_000,
            );
            assert_eq!(actual, expected);
        };
        // A pitch of 5792 nm would turn the first nonzero cost into
        // a false tie with group 2 if the low 25 bits were dropped.
        for pitch in [0, 5792, 5793, 1_000_000, 200_000_000] {
            let mut groups = vec![vec![([100_000_000, -100_000_000], 1, ())]; 128];
            groups[1][0].0[0] -= pitch;
            groups[3][0].0[1] += pitch;
            groups[4][0] = ([100_000_000 - pitch, -100_000_000 + pitch], 2, ());
            check(&groups);
            groups[0].resize(64, ([100_000_000, -100_000_000], 1, ()));
            check(&groups);
        }
        // Local pin 511 in group 511 has rank 2^18 - 1. Its layer
        // is the only way to reach that group from the root.
        for target in [510, 511] {
            let mut groups = vec![vec![([0, 0], 1, ())]; 512];
            groups[target] = vec![([0, 0], 2, ()); 512];
            groups[target][511] = ([0, 0], 1, ());
            check(&groups);
        }
    }

    #[cfg(feature = "cuda")]
    #[test]
    #[ignore = "requires a CUDA device"]
    fn device_forest_matches_cpu_choices_and_work_boundaries() {
        use super::super::device::dispatch;
        let pins = tied_pins();
        let order = dispatch(&pins, 100, usize::MAX, |_, _| true).expect("GPU required");
        for limit in 0..=84 {
            let want = collect(&mut Prim::cpu(&pins), pins.len(), limit);
            let got = collect(
                &mut Prim::with_order(&pins, order.clone()),
                pins.len(),
                limit,
            );
            assert_eq!(got, want);
        }
        // Exercise every kernel size, disconnected layers, exact ties,
        // duplicate sites and prefixes shortened by the expansion limit.
        for count in [32, 511, 512, 513, 1024, 1025, 2048, 2049, 4096, 4097, 8192] {
            let mut groups = Vec::<Group>::new();
            let mut random = 0x71c983u32;
            for j in 0..count {
                random = random.wrapping_mul(1664525).wrapping_add(1013904223);
                if j == 0 || j % 3 != 1 {
                    groups.push(Vec::new());
                }
                let layer = 1u32 << (random % 32);
                let point = match j {
                    0 => [100_000_000, -100_000_000],
                    1 => [-100_000_000, 100_000_000],
                    _ => [
                        i64::from(random >> 28) - 8,
                        i64::from((random >> 11) % 16) - 8,
                    ],
                };
                groups.last_mut().unwrap().push((point, layer, ()));
            }
            let share = if count < 2049 { u64::MAX } else { 91 };
            let path = dispatch(&groups, share, usize::MAX, |_, _| true).expect("GPU required");
            let steps = path.len();
            assert_eq!(steps, groups.len().min(share.saturating_add(33) as usize));
            let want = collect(&mut Prim::cpu(&groups), steps, 100_000_000);
            let got = collect(&mut Prim::with_order(&groups, path), steps, 100_000_000);
            assert_eq!(got, want, "{count} contacts");
        }
    }
}
