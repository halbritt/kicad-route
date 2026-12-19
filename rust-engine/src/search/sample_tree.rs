//! Append-only vertices of a sampled search. Roots enter in sorted order and
//! ties go to the earliest vertex. A layer scan only reads coordinates and
//! insertion ordinals. It accounts for the full logical scan in either solver.
use super::{Engine, Failure, PathEdge, PlacedViaKey, Point};
use crate::model::MAX_NM;
use rustc_hash::FxHashMap;
use std::collections::BTreeSet;

pub(super) fn distance(a: Point, b: Point) -> u64 {
    let dx = a[0].abs_diff(b[0]);
    let dy = a[1].abs_diff(b[1]);
    dx.max(dy) + dx.min(dy) / 2
}

pub(super) fn track(start: Point, end: Point, layer: u8) -> PathEdge {
    PathEdge::Track { start, end, layer }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Node {
    pub p: Point,
    pub layer: u8,
    parent: u32,
}

struct Site {
    x: i32,
    y: i32,
    index: u32,
}

const ROOT: u32 = u32::MAX;

// The two existing search policies charge different work for insertion,
// sorting and path reconstruction. Keep both schedules exact.
pub(super) struct Tree<const DETAILED_WORK: bool> {
    pub nodes: Vec<Node>,
    keys: FxHashMap<(Point, u8), u32>,
    layers: Vec<Vec<Site>>,
}

impl<const DETAILED_WORK: bool> Tree<DETAILED_WORK> {
    pub fn new(roots: BTreeSet<(Point, u8)>) -> Self {
        let mut tree = Self {
            nodes: Vec::with_capacity(roots.len()),
            keys: FxHashMap::default(),
            layers: Vec::new(),
        };
        tree.keys.reserve(roots.len());
        for (p, layer) in roots {
            tree.insert(p, layer, ROOT);
        }
        tree
    }

    pub fn index(&self, p: Point, layer: u8) -> Option<usize> {
        self.keys.get(&(p, layer)).map(|&i| i as usize)
    }

    fn insert(&mut self, p: Point, layer: u8, parent: u32) -> Option<usize> {
        use std::collections::hash_map::Entry;
        let Entry::Vacant(key) = self.keys.entry((p, layer)) else {
            return None;
        };
        // The maximum search entry count is below ROOT. All new sites
        // pass the board bounds check and roots are admitted copper.
        let index = self.nodes.len() as u32;
        key.insert(index);
        let i = layer as usize;
        if self.layers.len() <= i {
            self.layers.resize_with(i + 1, Vec::new);
        }
        self.layers[i].push(Site {
            x: i32::try_from(p[0]).expect("bounded copper"),
            y: i32::try_from(p[1]).expect("bounded copper"),
            index,
        });
        self.nodes.push(Node { p, layer, parent });
        Some(index as usize)
    }

    pub fn push(
        &mut self,
        engine: &Engine,
        p: Point,
        layer: u8,
        parent: usize,
    ) -> Result<Option<usize>, Failure> {
        if DETAILED_WORK {
            engine
                .work
                .charge(1 + self.keys.len().max(1).ilog2() as u64)?;
        }
        Ok(self.insert(p, layer, parent as u32))
    }

    fn sites(&self, layer: u8) -> &[Site] {
        self.layers.get(layer as usize).map_or(&[], Vec::as_slice)
    }

    fn closest(&self, p: Point, layer: Option<u8>) -> Option<usize> {
        if let Some(layer) = layer {
            // Even the distance from an extreme i32 to an in-board
            // probe fits a u32. Pack it above the tie-breaking index.
            const _: () = assert!(
                (i32::MIN.unsigned_abs() as u64 + MAX_NM as u64) * 3 / 2 <= u32::MAX as u64
            );
            if p[0].abs_diff(0).max(p[1].abs_diff(0)) <= MAX_NM as u64 {
                let [x, y] = p.map(|n| n as i32);
                return self
                    .sites(layer)
                    .iter()
                    .map(|s| {
                        let dx = s.x.abs_diff(x);
                        let dy = s.y.abs_diff(y);
                        let d = dx.max(dy) + dx.min(dy) / 2;
                        (u64::from(d) << 32) | u64::from(s.index)
                    })
                    .min()
                    .map(|k| k as u32 as usize);
            }
        }
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| layer.is_none_or(|l| l == n.layer))
            .min_by_key(|(_, n)| distance(n.p, p))
            .map(|(i, _)| i)
    }

    pub fn nearest(
        &self,
        engine: &Engine,
        p: Point,
        layer: Option<u8>,
    ) -> Result<Option<usize>, Failure> {
        #[cfg(feature = "route-trace")]
        let _scan = DETAILED_WORK.then(|| engine.work.observe(crate::trace::Cost::SampledTree));
        engine.work.charge(self.nodes.len() as u64)?;
        Ok(self.closest(p, layer))
    }

    // Keep an approach from each octant, even when a closer vertex
    // in another octant is obstructed by a pin row.
    fn sectors(&self, p: Point, layer: u8) -> [Option<(u64, usize)>; 8] {
        let mut sectors = [None; 8];
        for s in self.sites(layer) {
            let dx = i64::from(s.x) - p[0];
            let dy = i64::from(s.y) - p[1];
            let sector = (usize::from(dx < 0) << 2)
                + (usize::from(dy < 0) << 1)
                + usize::from(dx.abs() < dy.abs());
            let key = (distance([dx, dy], [0, 0]), s.index as usize);
            if sectors[sector].is_none_or(|k| key < k) {
                sectors[sector] = Some(key);
            }
        }
        sectors
    }

    pub fn neighbors(
        &self,
        engine: &Engine,
        p: Point,
        layer: u8,
    ) -> Result<impl Iterator<Item = usize>, Failure> {
        #[cfg(feature = "route-trace")]
        let _scan = DETAILED_WORK.then(|| engine.work.observe(crate::trace::Cost::SampledTree));
        engine.work.charge(self.nodes.len() as u64)?;
        let mut choices = self.sectors(p, layer);
        if DETAILED_WORK {
            let n = choices.iter().flatten().count();
            engine
                .work
                .charge(n as u64 * (1 + n.max(1).ilog2() as u64))?;
        }
        choices.sort_unstable();
        Ok(choices.into_iter().flatten().map(|(_, i)| i))
    }

    pub fn path(&self, engine: &Engine, mut i: usize, last: u8) -> Result<Vec<PathEdge>, Failure> {
        let mut edges = Vec::new();
        while self.nodes[i].parent != ROOT {
            if DETAILED_WORK {
                engine.work.charge(1)?;
            }
            let b = self.nodes[i];
            i = b.parent as usize;
            let a = self.nodes[i];
            edges.push(if a.layer == b.layer {
                track(a.p, b.p, a.layer)
            } else {
                PathEdge::Via(PlacedViaKey {
                    at: b.p,
                    start_layer: 0,
                    end_layer: last,
                    kind: 0,
                })
            });
        }
        if DETAILED_WORK {
            engine.work.charge(edges.len() as u64)?;
        }
        edges.reverse();
        Ok(edges)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layer_index_matches_full_scan_for_ties_extremes_and_empty_layers() {
        let mut tree = Tree::<true>::new(BTreeSet::from([
            ([5, 1], 2),
            ([-5, 1], 2),
            ([0, 0], 0),
            ([-MAX_NM, MAX_NM], 1),
            ([MAX_NM, -MAX_NM], 1),
        ]));
        assert_eq!(tree.closest([0, 0], Some(2)), tree.index([-5, 1], 2));
        assert_eq!(tree.insert([-5, 1], 2, 0), None);
        assert_eq!(tree.closest([0, 0], Some(3)), None);
        let mut word = 13_u64;
        let mut coord = || {
            word = word.wrapping_mul(6364136223846793005).wrapping_add(1);
            (word >> 16) as i64 % (2 * MAX_NM + 1) - MAX_NM
        };
        for i in 0..1024 {
            let p = [coord(), coord()];
            tree.insert(p, (i % 5) as u8, i);
        }
        for p in [
            [0, 0],
            [MAX_NM, MAX_NM],
            [-MAX_NM, -MAX_NM],
            [MAX_NM + 1, 0],
            [-3 * MAX_NM, 2 * MAX_NM],
        ]
        .into_iter()
        .chain((0..64).map(|_| [coord(), coord()]))
        {
            let nodes = || tree.nodes.iter().enumerate();
            let full = nodes().min_by_key(|(_, n)| distance(n.p, p)).unwrap().0;
            assert_eq!(tree.closest(p, None), Some(full));
            for layer in 0..=5 {
                let mut sectors = [None; 8];
                let mut ranked = Vec::new();
                for (i, n) in nodes().filter(|(_, n)| n.layer == layer) {
                    let dx = n.p[0] - p[0];
                    let dy = n.p[1] - p[1];
                    let sector = usize::from(dx < 0) * 4
                        + usize::from(dy < 0) * 2
                        + usize::from(dx.abs() < dy.abs());
                    let key = (distance(n.p, p), i);
                    if sectors[sector].is_none_or(|v| key < v) {
                        sectors[sector] = Some(key);
                    }
                    ranked.push(key);
                }
                assert_eq!(
                    tree.closest(p, Some(layer)),
                    ranked.into_iter().min().map(|(_, i)| i)
                );
                assert_eq!(tree.sectors(p, layer), sectors);
            }
        }
    }
}
