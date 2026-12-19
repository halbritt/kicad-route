//! Choose the next component in Prim order. Geometry and trial budgets
//! remain with the caller, which may stop before the forest is complete.
use super::Point;
use crate::{budget::WorkBudget, model::Failure};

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
    #[cfg(feature = "cuda")]
    device: Option<DeviceOrder>,
}

#[cfg(feature = "cuda")]
struct DeviceOrder {
    choices: std::vec::IntoIter<Choice>,
    remaining: usize,
}

impl<'a, T> Prim<'a, T> {
    pub fn new(pins: &'a [Vec<(Point, u32, T)>], share: u64, spare: usize) -> Self {
        #[cfg(feature = "cuda")]
        if let Some(order) = super::device::order(pins, share, spare) {
            return Self::with_order(pins, order);
        }
        #[cfg(not(feature = "cuda"))]
        let _ = (share, spare);
        Self::cpu(pins)
    }

    #[cfg(feature = "cuda")]
    fn with_order(pins: &'a [Vec<(Point, u32, T)>], order: Vec<Choice>) -> Self {
        Self {
            pins,
            in_tree: vec![false; pins.len()],
            nearest: Vec::new(),
            device: Some(DeviceOrder {
                choices: order.into_iter(),
                remaining: pins.iter().map(Vec::len).sum(),
            }),
        }
    }

    fn cpu(pins: &'a [Vec<(Point, u32, T)>]) -> Self {
        Self {
            pins,
            in_tree: vec![false; pins.len()],
            nearest: vec![None; pins.len()],
            #[cfg(feature = "cuda")]
            device: None,
        }
    }

    pub fn next(&mut self, work: &WorkBudget) -> Result<Choice, Failure> {
        work.charge(self.pins.len() as u64)?;
        #[cfg(feature = "cuda")]
        if let Some(device) = &mut self.device {
            return Ok(device
                .choices
                .next()
                .expect("forest covers the expansion allowance"));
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
        #[cfg(feature = "cuda")]
        if let Some(device) = &mut self.device {
            device.remaining -= self.pins[i].len();
            // Each origin pin inspects all remaining pins. Preserve the
            // indivisible charge per destination group at control boundaries.
            if !work.try_replay(device.remaining as u64 * self.pins[i].len() as u64) {
                for (k, other) in self.pins.iter().enumerate() {
                    if !self.in_tree[k] {
                        for _ in &self.pins[i] {
                            work.charge(other.len() as u64)?;
                        }
                    }
                }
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
