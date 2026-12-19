//! Exact nearest terminal outside the source component.
//!
//! Median splits keep the recursion bounded. The axis gaps to a
//! subtree's rectangle lower-bound both terms of the distance.
//! A layer change is unavoidable only when the source shares no
//! layer with the union of all terminals in that subtree.
use super::{Minimum, Terminal};
const BLOCK: usize = 16;
// At level ceil(log2(ceil(n/BLOCK))), even the largest half fits
// in a leaf. Include both the index nodes and the reordered points.
fn capacity(n: usize) -> usize {
    2 * n.div_ceil(BLOCK).next_power_of_two() - 1
}
pub(super) fn storage(n: usize) -> usize {
    n + capacity(n)
}

struct Node {
    lo: [i32; 2],
    hi: [i32; 2],
    layers: u32,
    group: u32,
    right: usize,
}
impl Node {
    fn bounds(points: &[Terminal]) -> Self {
        let p = points[0];
        let mut v = Self {
            lo: [p.x, p.y],
            hi: [p.x, p.y],
            group: p.group,
            layers: p.layers,
            right: 0,
        };
        for p in &points[1..] {
            if v.group != p.group {
                v.group = u32::MAX;
            }
            v.layers |= p.layers;
            v.lo[0] = v.lo[0].min(p.x);
            v.hi[0] = v.hi[0].max(p.x);
            v.lo[1] = v.lo[1].min(p.y);
            v.hi[1] = v.hi[1].max(p.y);
        }
        v
    }
    fn build(nodes: &mut Vec<Node>, points: &mut [Terminal]) {
        let me = Self::bounds(points);
        let axis = me.hi[1] - me.lo[1] > me.hi[0] - me.lo[0];
        let root = nodes.len();
        nodes.push(me);
        if points.len() > BLOCK {
            let cut = points.len() / 2;
            if axis {
                points.select_nth_unstable_by_key(cut, |p| p.y);
            } else {
                points.select_nth_unstable_by_key(cut, |p| p.x);
            }
            let (left, right) = points.split_at_mut(cut);
            Self::build(nodes, left);
            nodes[root].right = nodes.len();
            Self::build(nodes, right);
        }
    }
    #[inline]
    fn bound(&self, p: Terminal, grid: u64) -> u64 {
        if p.group == self.group {
            return u64::MAX;
        }
        let dx = (p.x - self.hi[0]).max(self.lo[0] - p.x).max(0) as u64;
        let dy = (p.y - self.hi[1]).max(self.lo[1] - p.y).max(0) as u64;
        dx.max(dy) + dx.min(dy) / 2 + if p.layers & self.layers == 0 { grid } else { 0 }
    }
}
fn visit(
    p: Terminal,
    grid: u64,
    best: &mut Minimum,
    nodes: &[Node],
    idx: usize,
    points: &[Terminal],
) {
    if points.len() <= BLOCK {
        for &q in points {
            if p.group == q.group {
                continue;
            }
            let d = p.cost(q, grid);
            if d <= best.0 {
                *best = (*best).min((d, p.at(), q.at(), p.group as usize));
            }
        }
    } else {
        let i = idx + 1;
        let j = nodes[idx].right;
        let dl = nodes[i].bound(p, grid);
        let dr = nodes[j].bound(p, grid);
        let (left, right) = points.split_at(points.len() / 2);
        let branches = if dl <= dr {
            [(dl, i, left), (dr, j, right)]
        } else {
            [(dr, j, right), (dl, i, left)]
        };
        for (d, child, pts) in branches {
            if d == u64::MAX || d > best.0 {
                continue;
            }
            // Keep equal distances when a lower endpoint can still win.
            // The two minima need not belong to the same point.
            if d == best.0 && (p.at(), nodes[child].lo.map(i64::from)) >= (best.1, best.2) {
                continue;
            }
            visit(p, grid, best, nodes, child, pts);
        }
    }
}
pub(super) fn query(points: &[Terminal], groups: usize, grid: u64) -> Vec<Option<Minimum>> {
    let mut out = vec![None; groups];
    if points.is_empty() {
        return out;
    }
    let mut order = points.to_vec();
    let mut nodes = Vec::with_capacity(capacity(order.len()));
    Node::build(&mut nodes, &mut order);
    debug_assert!(nodes.len() <= capacity(order.len()));
    for &p in &order {
        let dst = &mut out[p.group as usize];
        let mut best = dst.unwrap_or((u64::MAX, [i64::MAX; 2], [i64::MAX; 2], 0));
        visit(p, grid, &mut best, &nodes, 0, &order);
        if best.0 != u64::MAX {
            *dst = Some(best);
        }
    }
    out
}
