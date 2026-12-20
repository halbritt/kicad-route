//! Keep the common A* heap entry in a single ordered word. If any
//! priority or state needs more space, widen the queue once. No
//! priority, history or ordering distinction is discarded.
//! The upper 32 bits contain f and ordered g, each 16 bits.
//! The lower 96 hold the lane rank followed by the search key.
//! Within a queue all ties prefer the same direction of g.

use super::{Position, State, TieG};
use std::{cmp::Reverse, collections::BinaryHeap};

type Item<K> = Reverse<(u64, TieG, K)>;
pub(super) trait Key: Ord + Copy {
    fn pack(self, rank: u32) -> Option<u128>;
    fn unpack(body: u128) -> (u32, Self);
}

impl Key for Position {
    #[inline]
    fn pack(self, rank: u32) -> Option<u128> {
        Some(u128::from(rank) << 64 | u128::from(self.0))
    }
    #[inline]
    fn unpack(body: u128) -> (u32, Self) {
        ((body >> 64) as u32, Self(body as u64))
    }
}

impl Key for State {
    // The tuple suffix is constant before any via or run history.
    // Store the prefix in derived Ord order. Flip each coordinate's
    // sign bit so that unsigned order matches signed order.
    #[inline]
    fn pack(self, rank: u32) -> Option<u128> {
        if self.via_history != 0
            || self.track_via_blocked != 0
            || self.via_count != 0
            || self.run_origin_nm != 0
            || rank > 255
        {
            return None;
        }
        let pack_coord = |n| {
            i32::try_from(n)
                .ok()
                .map(|v| u128::from((v as u32) ^ (1 << 31)))
        };
        let flags = (u8::from(self.arrived_by_via) << 2)
            | (u8::from(self.is_via_goal) << 1)
            | u8::from(self.via_only);
        Some(
            (u128::from(rank) << 88)
                | (pack_coord(self.at[0])? << 56)
                | (pack_coord(self.at[1])? << 24)
                | (u128::from(self.layer) << 16)
                | (u128::from(self.direction) << 8)
                | u128::from(flags),
        )
    }
    #[inline]
    fn unpack(body: u128) -> (u32, Self) {
        let coord = |v: u128| i64::from(((v as u32) ^ (1 << 31)) as i32);
        (
            (body >> 88) as u8 as u32,
            Self {
                at: [coord(body >> 56), coord(body >> 24)],
                layer: (body >> 16) as u8,
                direction: (body >> 8) as u8,
                arrived_by_via: body & 4 != 0,
                is_via_goal: body & 2 != 0,
                via_only: body & 1 != 0,
                via_history: 0,
                via_count: 0,
                track_via_blocked: 0,
                run_origin_nm: 0,
            },
        )
    }
}

enum Heap<K: Key> {
    Short(BinaryHeap<Reverse<u128>>),
    Full(BinaryHeap<Item<K>>),
}

pub(super) struct Queue<K: Key> {
    heap: Heap<K>,
    high: bool,
}
impl<K: Key> Queue<K> {
    pub(super) fn new(high: bool) -> Self {
        Self {
            heap: Heap::Short(BinaryHeap::new()),
            high,
        }
    }
    pub(super) fn len(&self) -> usize {
        match &self.heap {
            Heap::Short(h) => h.len(),
            Heap::Full(h) => h.len(),
        }
    }
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[inline]
    fn order(high: bool, g: u16) -> u16 {
        if high {
            !g
        } else {
            g
        }
    }
    #[inline]
    pub(super) fn push(&mut self, item: Item<K>) {
        let Reverse((f, t, key)) = item;
        debug_assert_eq!(self.high, t.prefer_higher);
        match &mut self.heap {
            Heap::Short(h) => {
                if (f | t.g) <= u16::MAX as u64 {
                    if let Some(body) = key.pack(t.lane_rank) {
                        let g = Self::order(self.high, t.g as u16);
                        h.push(Reverse(
                            (u128::from(f) << 112) | (u128::from(g) << 96) | body,
                        ));
                        return;
                    }
                }
                self.widen(item)
            }
            Heap::Full(h) => h.push(item),
        }
    }
    #[cold]
    fn widen(&mut self, item: Item<K>) {
        let Heap::Short(q) = &mut self.heap else {
            unreachable!()
        };
        let mut entries = Vec::with_capacity(q.len() + 1);
        entries.extend(q.iter().map(|&v| Self::decode(self.high, v)));
        entries.push(item);
        self.heap = Heap::Full(BinaryHeap::from(entries));
    }
    #[inline]
    fn decode(high: bool, Reverse(word): Reverse<u128>) -> Item<K> {
        let (lane_rank, key) = K::unpack(word);
        let g = u64::from(Self::order(high, (word >> 96) as u16));
        Reverse((
            (word >> 112) as u64,
            TieG {
                g,
                lane_rank,
                prefer_higher: high,
            },
            key,
        ))
    }
    #[inline]
    pub(super) fn peek(&self) -> Option<Item<K>> {
        match &self.heap {
            Heap::Short(h) => h.peek().map(|&v| Self::decode(self.high, v)),
            Heap::Full(h) => h.peek().copied(),
        }
    }
    #[inline]
    pub(super) fn pop(&mut self) -> Option<Item<K>> {
        match &mut self.heap {
            Heap::Short(h) => h.pop().map(|v| Self::decode(self.high, v)),
            Heap::Full(h) => h.pop(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check<K: Key>(high: bool, keys: &[K], overflow: Option<(u64, u64, u32, K)>) {
        let mut queue = Queue::new(high);
        let mut reference = BinaryHeap::new();
        let item = |f, g, lane_rank, key| {
            Reverse((
                f,
                TieG {
                    g,
                    lane_rank,
                    prefer_higher: high,
                },
                key,
            ))
        };
        for &key in keys {
            for (f, g, rank) in [
                (65535, 0, 0),
                (0, 65535, 255),
                (0, 65535, 0),
                (0, 0, 0),
                (0, 1, 0),
                (1, 1, 1),
            ] {
                let entry = item(f, g, rank, key);
                queue.push(entry);
                reference.push(entry);
                assert!(queue.peek() == reference.peek().copied());
            }
        }
        assert!(matches!(queue.heap, Heap::Short(_)));
        // Widen a nonempty heap after a removal. Subsequent short items
        // still need to interleave correctly with its decoded entries.
        assert!(queue.pop() == reference.pop());
        if let Some((f, g, rank, key)) = overflow {
            for entry in [item(f, g, rank, key), item(0, 1, 0, keys[0])] {
                queue.push(entry);
                reference.push(entry);
                assert!(matches!(queue.heap, Heap::Full(_)));
            }
        }
        while !reference.is_empty() {
            assert_eq!(queue.len(), reference.len());
            assert!(queue.peek() == reference.peek().copied());
            assert!(queue.pop() == reference.pop());
        }
        assert!(queue.is_empty());
        assert!(queue.peek().is_none() && queue.pop().is_none());
    }

    #[test]
    fn position_order_and_priority_overflow() {
        let keys = [
            Position(u64::MAX),
            Position(1),
            Position(0),
            Position(1 << 63),
        ];
        for high in [false, true] {
            check(high, &keys, None);
            check(high, &keys, Some((65536, 0, 0, keys[0])));
            check(high, &keys, Some((0, 65536, 0, keys[1])));
            check(high, &keys, Some((u64::MAX, u64::MAX, u32::MAX, keys[2])));
            let pos = keys[0];
            assert_eq!(
                Position::unpack(pos.pack(u32::MAX).unwrap()),
                (u32::MAX, pos)
            );
        }
    }

    #[test]
    fn state_order_and_history_overflow() {
        let plain = State {
            at: [0, 0],
            layer: 0,
            direction: 0,
            arrived_by_via: false,
            is_via_goal: false,
            via_only: false,
            via_history: 0,
            via_count: 0,
            track_via_blocked: 0,
            run_origin_nm: 0,
        };
        let min = i64::from(i32::MIN);
        let max = i64::from(i32::MAX);
        let mut keys = Vec::new();
        for at in [[max, min], [-1, -1], [min, max], [0, 0], [0, -1], [0, 1]] {
            for bits in 0..8 {
                keys.push(State {
                    at,
                    arrived_by_via: bits & 4 != 0,
                    is_via_goal: bits & 2 != 0,
                    via_only: bits & 1 != 0,
                    ..plain
                });
            }
            keys.push(State {
                at,
                layer: 255,
                ..plain
            });
            keys.push(State {
                at,
                direction: 255,
                ..plain
            });
        }
        for high in [false, true] {
            check(high, &keys, None);
            check(high, &keys, Some((0, 0, 256, plain)));
            for state in [
                State {
                    at: [min - 1, 0],
                    ..plain
                },
                State {
                    at: [0, max + 1],
                    ..plain
                },
                State {
                    via_history: u32::MAX,
                    ..plain
                },
                State {
                    via_count: u16::MAX,
                    ..plain
                },
                State {
                    track_via_blocked: u32::MAX,
                    ..plain
                },
                State {
                    run_origin_nm: i64::MIN,
                    ..plain
                },
            ] {
                check(high, &keys, Some((0, 1, 0, state)));
            }
        }
    }
}
