//! Prim order depends on the ordered groups of contact points and layers.
//! Each strategy still charges for the choices it consumes and tests its
//! own copper. Geometry beyond these contacts never enters the ordering.
use super::{prefix_len, spatial, Choice, Point};
use crate::shared::Directory;

#[derive(PartialEq, Eq)]
struct Key {
    pins: Vec<(Point, u32, u32)>,
    steps: usize,
}

#[derive(Default)]
pub(crate) struct Forests(Directory<Key, Vec<Choice>>);

impl Forests {
    pub(super) fn order<T>(
        &self,
        pins: &[Vec<(Point, u32, T)>],
        share: u64,
        spare: usize,
    ) -> Option<Vec<Choice>> {
        let n: usize = pins.iter().map(Vec::len).sum();
        let steps = prefix_len(pins.len(), share);
        let capacity = (spare / 4).min(65_536);
        if !(512..=8192).contains(&n)
            || steps < 64
            || n + steps > capacity
            || pins.iter().any(Vec::is_empty)
        {
            return None;
        }
        let key = Key {
            pins: pins
                .iter()
                .enumerate()
                .flat_map(|(i, group)| {
                    group
                        .iter()
                        .map(move |&(at, layers, _)| (at, layers, i as u32))
                })
                .collect(),
            steps,
        };
        let slot = self.0.slot(key, n + steps, capacity)?;
        slot.get_or_init(|| {
            #[cfg(feature = "cuda")]
            if let Some(order) = super::super::device::order(pins, share, spare - capacity) {
                return Some(order);
            }
            let mut tree = spatial::Tree::new(pins, spare - capacity)?;
            let mut choices = Vec::with_capacity(steps);
            for _ in 0..steps {
                let next = tree.next();
                tree.advance(next.group, &pins[next.group]);
                choices.push(next);
            }
            Some(choices)
        })
        .clone()
    }
}
