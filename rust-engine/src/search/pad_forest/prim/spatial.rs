//! Grouped Euclidean Prim updates. Every unvisited contact keeps its
//! cheapest incoming span. A source can skip a whole box when even its
//! closest point costs more than the most expensive offer in that box.
use super::{Choice, Point};

const LEAF: usize = 12;
// (distance squared, source group, source pin, destination pin, destination group).
type Offer = (u64, u32, u32, u32, u32);
const EMPTY: Offer = (u64::MAX, u32::MAX, u32::MAX, u32::MAX, u32::MAX);

struct Contact {
    at: Point,
    layers: u32,
    best: Offer,
}

#[derive(Clone, Copy)]
struct Node {
    lo: Point,
    hi: Point,
    layers: u32,
    worst: u64,
    best: Offer,
}

impl Node {
    const EMPTY: Self = Self {
        lo: [i64::MAX; 2],
        hi: [i64::MIN; 2],
        layers: 0,
        worst: 0,
        best: EMPTY,
    };

    fn update(&mut self, c: &Contact) {
        if c.layers != 0 {
            self.layers |= c.layers;
            self.worst = self.worst.max(c.best.0);
            self.best = self.best.min(c.best);
        }
    }

    fn combine(&mut self, a: Self, b: Self) {
        self.layers = a.layers | b.layers;
        self.worst = a.worst.max(b.worst);
        self.best = a.best.min(b.best);
    }

    fn distance(&self, p: Point) -> u64 {
        let delta = |i: usize| p[i].abs_diff(p[i].clamp(self.lo[i], self.hi[i]));
        delta(0).pow(2) + delta(1).pow(2)
    }
}

pub(super) struct Tree {
    nodes: Vec<Node>,
    contacts: Vec<Contact>,
}

impl Tree {
    pub fn new<T>(pins: &[Vec<(Point, u32, T)>], spare: usize) -> Option<Self> {
        let n = pins.iter().map(Vec::len).sum::<usize>();
        if n == 0 || n >= u32::MAX as usize {
            return None;
        }
        let capacity = n.div_ceil(LEAF).next_power_of_two() * 2;
        if n.checked_add(capacity)? > spare {
            return None;
        }
        let mut contacts = Vec::with_capacity(n);
        for (group, items) in pins.iter().enumerate() {
            if items.is_empty() {
                return None;
            }
            for (pin, &(at, layers, _)) in items.iter().enumerate() {
                if layers == 0 || at.iter().any(|x| x.unsigned_abs() >= 1 << 30) {
                    return None;
                }
                contacts.push(Contact {
                    at,
                    layers,
                    best: (u64::MAX, u32::MAX, u32::MAX, pin as u32, group as u32),
                });
            }
        }
        let mut nodes = vec![Node::EMPTY; capacity];
        Self::build(&mut nodes, 1, &mut contacts);
        Some(Self { nodes, contacts })
    }

    fn build(nodes: &mut [Node], i: usize, items: &mut [Contact]) {
        let mut node = Node::EMPTY;
        for c in &*items {
            for d in 0..2 {
                node.lo[d] = node.lo[d].min(c.at[d]);
                node.hi[d] = node.hi[d].max(c.at[d]);
            }
            node.update(c);
        }
        nodes[i] = node;
        if items.len() > LEAF {
            let d = usize::from(node.hi[1] - node.lo[1] > node.hi[0] - node.lo[0]);
            let mid = items.len() / 2;
            items.select_nth_unstable_by_key(mid, |c| c.at[d]);
            let (a, b) = items.split_at_mut(mid);
            Self::build(nodes, i * 2, a);
            Self::build(nodes, i * 2 + 1, b);
        }
    }

    pub fn next(&self) -> Choice {
        let (d, source, a, b, group) = self.nodes[1].best;
        Choice {
            group: group as usize,
            edge: (d != u64::MAX).then_some((source as usize, a as usize, b as usize)),
        }
    }

    pub fn advance<T>(&mut self, group: usize, pins: &[(Point, u32, T)]) {
        // Pins within a component often arrive in spatial order. Consecutive
        // sources on one side can each improve most of the other side of
        // the board. Spread the first offers across the component so the
        // distance bound can prune those subtrees sooner.
        //
        // A component advances atomically. Offers take the lexicographic
        // minimum with the original pin index, including equal distances.
        let spread = pins.len() > LEAF;
        let count = if spread {
            pins.len().next_power_of_two()
        } else {
            pins.len()
        };
        for i in 0..count {
            let pin = if spread {
                i.reverse_bits() >> (count - 1).leading_zeros()
            } else {
                i
            };
            let Some(&(at, layers, _)) = pins.get(pin) else {
                continue;
            };
            Self::visit(
                &mut self.nodes,
                1,
                &mut self.contacts,
                at,
                layers,
                group as u32,
                pin as u32,
            );
        }
    }

    fn visit(
        nodes: &mut [Node],
        i: usize,
        items: &mut [Contact],
        at: Point,
        layers: u32,
        group: u32,
        pin: u32,
    ) -> bool {
        let mut node = nodes[i];
        // Equality can still improve one of the tie breakers.
        if node.layers & layers == 0 || node.distance(at) > node.worst {
            return false;
        }
        if items.len() > LEAF {
            let (a, b) = items.split_at_mut(items.len() / 2);
            let changed = Self::visit(nodes, i * 2, a, at, layers, group, pin)
                | Self::visit(nodes, i * 2 + 1, b, at, layers, group, pin);
            if !changed {
                return false;
            }
            node.combine(nodes[i * 2], nodes[i * 2 + 1]);
        } else {
            node.layers = 0;
            node.best = EMPTY;
            node.worst = 0;
            for c in items {
                if c.best.4 == group {
                    // Each selected contact is its own zero-distance
                    // source, so at least that visit will remove it.
                    c.layers = 0;
                } else if c.layers & layers != 0 {
                    let d = at[0].abs_diff(c.at[0]).pow(2) + at[1].abs_diff(c.at[1]).pow(2);
                    c.best = c.best.min((d, group, pin, c.best.3, c.best.4));
                }
                node.update(c);
            }
        }
        nodes[i] = node;
        true
    }
}
