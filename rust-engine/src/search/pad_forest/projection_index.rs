//! Existing forest paths are append-only. Summarize completed runs of
//! tracks so distant runs cost four interval queries regardless of length.
//! Near runs still visit individual contacts in insertion order.
use super::{distant_visits, projections, Failure, Length, PathEdge, Point};
use crate::budget::WorkBudget;

/// Valid for one append-only sequence. Existing segments never move or
/// change clusters when the next group joins the tree.
pub(super) struct ProjectionIndex {
    enabled: bool,
    blocks: Vec<Option<RangeBlock>>,
}

impl ProjectionIndex {
    pub(super) fn new(groups: usize, share: u64, spare: &mut usize) -> Self {
        // One direct edge or two elbow segments per accepted expansion.
        // Per track, allow a pair of events on each of four axes and
        // one more entry for the block. Prim can use all remaining space.
        let steps = share.min(groups as u64) as usize;
        let size = steps.saturating_mul(2 * (4 * 2 + 1));
        let enabled = steps >= 256 && size <= *spare / 2;
        if enabled {
            *spare -= size;
        }
        Self {
            enabled,
            blocks: Vec::new(),
        }
    }

    pub(super) fn nearest(
        &mut self,
        edges: &[(usize, PathEdge)],
        cluster: usize,
        layer: usize,
        a: Point,
        b: Point,
        work: &WorkBudget,
    ) -> Result<Point, Failure> {
        let mut nearest_contact = b;
        let mut shortest = Length::between(a, b);
        let reach = (a[0] - b[0]).abs() + (a[1] - b[1]).abs();
        if self.enabled {
            while self.blocks.len() < edges.len() / BLOCK {
                let start = self.blocks.len() * BLOCK;
                self.blocks
                    .push(RangeBlock::new(&edges[start..start + BLOCK]));
            }
        }
        for (index, chunk) in edges.chunks(BLOCK).enumerate() {
            if let Some(Some(block)) = self.blocks.get(index) {
                if let Some(amount) = block.count(cluster, layer, a, reach) {
                    work.charge_each(amount)?;
                    continue;
                }
            }
            for &(tree, edge) in chunk {
                work.charge(1)?;
                let PathEdge::Track {
                    start,
                    end,
                    layer: face,
                } = edge
                else {
                    continue;
                };
                if tree != cluster || usize::from(face) != layer {
                    continue;
                }
                if let Some(visits) = distant_visits(start, end, a, reach) {
                    work.charge_each(visits)?;
                    continue;
                }
                for q in projections(start, end, a) {
                    work.charge(1)?;
                    let length = Length::between(a, q);
                    if length.compare(shortest).is_lt() {
                        nearest_contact = q;
                        shortest = length;
                    }
                }
            }
        }
        Ok(nearest_contact)
    }
}

// Counts and signed event deltas fit in i8, even with coincident intervals.
const BLOCK: usize = 32;
const _: () = assert!(BLOCK <= i8::MAX as usize);
type Events = Vec<(i64, [i8; 2])>;

struct RangeBlock {
    tree: usize,
    layer: usize,
    low: Point,
    high: Point,
    table: [Events; 4],
}

fn extents([x, y]: Point) -> [i64; 4] {
    [x, y, x + y, x - y]
}

impl RangeBlock {
    fn new(edges: &[(usize, PathEdge)]) -> Option<Self> {
        debug_assert_eq!(edges.len(), BLOCK);
        let tree = edges[0].0;
        let PathEdge::Track { layer, .. } = edges[0].1 else {
            return None;
        };
        let mut low = [i64::MAX; 2];
        let mut high = [i64::MIN; 2];
        let mut table: [Events; 4] = std::array::from_fn(|_| Vec::with_capacity(2 * BLOCK));
        for &(which, edge) in edges {
            let PathEdge::Track {
                start,
                end,
                layer: face,
            } = edge
            else {
                return None;
            };
            if which != tree || layer != face {
                return None;
            }
            let dx = start[0].abs_diff(end[0]);
            let dy = start[1].abs_diff(end[1]);
            let diagonal = dx != 0 && dy != 0;
            if diagonal && dx != dy {
                return None;
            }
            for k in 0..2 {
                low[k] = low[k].min(start[k]).min(end[k]);
                high[k] = high[k].max(start[k]).max(end[k]);
            }
            // An interval starts strictly after the first endpoint and
            // ends at the second. On a diagonal the nonconstant rotated
            // coordinate advances by two, so keep separate parity counts.
            for (axis, (l, r)) in extents(start).into_iter().zip(extents(end)).enumerate() {
                let (a, b) = (l.min(r), l.max(r));
                if b - a <= 1 {
                    continue;
                }
                let delta = if diagonal && axis >= 2 {
                    if a & 1 == 0 {
                        [1, 0]
                    } else {
                        [0, 1]
                    }
                } else {
                    [1, 1]
                };
                table[axis].push((a + 1, delta));
                table[axis].push((b, [-delta[0], -delta[1]]));
            }
        }
        for events in &mut table {
            events.sort_unstable_by_key(|p| p.0);
            let mut count = [0i8; 2];
            for (_, entry) in &mut *events {
                count[0] += entry[0];
                count[1] += entry[1];
                *entry = count;
            }
        }
        Some(Self {
            tree,
            layer: layer as usize,
            low,
            high,
            table,
        })
    }

    fn count(&self, tree: usize, layer: usize, p: Point, reach: i64) -> Option<u64> {
        if tree != self.tree || layer != self.layer {
            return Some(BLOCK as u64);
        }
        if (0..2).all(|k| self.low[k] < p[k] + reach && self.high[k] > p[k] - reach) {
            return None;
        }
        // Each track costs one inspection and two endpoints before
        // the strict interior projections counted by the sweeps below.
        let mut count = BLOCK as u64 * 3;
        for (events, t) in self.table.iter().zip(extents(p)) {
            if events.is_empty() || t < events[0].0 || t >= events[events.len() - 1].0 {
                continue;
            }
            let i = events.partition_point(|item| item.0 <= t);
            count += events[i - 1].1[(t & 1) as usize] as u64;
        }
        Some(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Limits, Status};

    fn tracks() -> Vec<(usize, PathEdge)> {
        let directions = [
            [0, 1],
            [-1, 0],
            [1, 1],
            [-1, 1],
            [1, -1],
            [-1, -1],
            [0, -1],
            [1, 0],
        ];
        (0..3 * BLOCK + 7)
            .map(|i| {
                let [dx, dy] = directions[i % directions.len()];
                let d = (i % 13) as i64;
                let start = [i as i64 % 11 - 4, i as i64 % 5 - 2];
                let end = [start[0] + dx * d, start[1] + dy * d];
                (
                    1,
                    PathEdge::Track {
                        start,
                        end,
                        layer: 3,
                    },
                )
            })
            .collect()
    }

    fn slow(edges: &[(usize, PathEdge)], a: Point, b: Point) -> (Point, u64) {
        let mut best = b;
        let mut cost = edges.len() as u64;
        for &(tree, edge) in edges {
            if let (
                1,
                PathEdge::Track {
                    start,
                    end,
                    layer: 3,
                },
            ) = (tree, edge)
            {
                for p in projections(start, end, a) {
                    cost += 1;
                    if Length::between(a, p)
                        .compare(Length::between(a, best))
                        .is_lt()
                    {
                        best = p;
                    }
                }
            }
        }
        (best, cost)
    }

    #[test]
    fn growing_runs_match_all_projections_and_budget_boundaries() {
        let mut edges = tracks();
        edges[BLOCK + 2].0 = 2;
        if let PathEdge::Track { layer, .. } = &mut edges[BLOCK + 3].1 {
            *layer = 0;
        }
        let mut spare = 100_000;
        let mut index = ProjectionIndex::new(512, 400, &mut spare);
        for len in [BLOCK - 1, BLOCK, 2 * BLOCK, edges.len()] {
            let edges = &edges[..len];
            for x in -19..=19 {
                for a in [[x, 30], [x, -31], [35, x], [-33, x], [x, x + 1]] {
                    let b = [a[0] + 2, a[1] - 1];
                    let (want, cost) = slow(edges, a, b);
                    let w = WorkBudget::new(Limits::default());
                    let got = index.nearest(edges, 1, 3, a, b, &w).unwrap();
                    assert_eq!((got, w.used()), (want, cost));
                }
            }
        }
        assert_eq!(index.blocks.len(), 3);
        assert!(
            index.blocks[0].is_some() && index.blocks[1].is_none() && index.blocks[2].is_some()
        );
        let a = [3, 30];
        let b = [2, 30];
        let (want, cost) = slow(&edges, a, b);
        for max_work in 0..=cost {
            let w = WorkBudget::new(Limits {
                max_work,
                ..Default::default()
            });
            let got = index.nearest(&edges, 1, 3, a, b, &w);
            if max_work == cost {
                assert_eq!(got.unwrap(), want);
            } else {
                assert_eq!(got.unwrap_err().status, Status::WorkExhausted);
            }
            assert_eq!(w.used(), max_work);
        }
    }

    #[test]
    fn rotated_projection_intervals_respect_parity_and_both_open_ends() {
        let edges = tracks();
        let block = RangeBlock::new(&edges[..BLOCK]).unwrap();
        for x in -32..=32 {
            for y in -32..=32 {
                let a = [x, y];
                if let Some(count) = block.count(1, 3, a, 1) {
                    assert_eq!(count, slow(&edges[..BLOCK], a, [x + 1, y]).1);
                }
            }
        }
        assert_eq!(block.count(0, 3, [0, 0], 100), Some(BLOCK as u64));
        assert_eq!(block.count(1, 2, [0, 0], 100), Some(BLOCK as u64));
    }

    #[test]
    fn unsupported_segments_and_small_storage_keep_the_scalar_walk() {
        let mut edges = tracks();
        edges[0].1 = PathEdge::Track {
            start: [0, 0],
            end: [3, 4],
            layer: 3,
        };
        assert!(RangeBlock::new(&edges[..BLOCK]).is_none());
        for (share, mut spare) in [(1, 100_000), (512, 4_096)] {
            let before = spare;
            let mut index = ProjectionIndex::new(512, share, &mut spare);
            assert_eq!(spare, before);
            let w = WorkBudget::new(Limits::default());
            let a = [35, -47];
            let b = [35, -48];
            let got = index.nearest(&edges, 1, 3, a, b, &w).unwrap();
            assert_eq!((got, w.used()), slow(&edges, a, b));
            assert!(index.blocks.is_empty());
        }
    }
}
