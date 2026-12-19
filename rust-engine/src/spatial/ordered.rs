//! Repeated queries while the generated copper is unchanged. When a
//! subtree is pruned only by its extent, a node is charged exactly if
//! its parent's envelope overlaps the query. All ancestors enclose that
//! envelope. Check parent and item bounds in parallel in traversal order.
use super::{
    CopperAabb, Failure, SpatialIndex, SpatialKey, WorkBudget, NONE_U32, TREAP_UNIFORM_SKIP_CAP,
};
use std::arch::x86_64::*;
use std::ops::ControlFlow;
use std::sync::{
    atomic::{AtomicU32, Ordering::Relaxed},
    OnceLock,
};

#[derive(Default, Debug)]
pub(super) struct Cache {
    count: AtomicU32,
    view: OnceLock<Option<Box<View>>>,
}
impl Clone for Cache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

#[derive(Debug)]
struct View {
    // One bit per residue of a net with a bulk-charged subtree.
    // A collision simply uses the scalar walk for that query.
    skip: u64,
    pinned: Option<u32>,
    chunks: Vec<Chunk>,
}

type Boxes = [[i32; 16]; 4];
#[derive(Debug, Default)]
#[repr(C, align(64))]
struct Chunk {
    parents: Boxes,
    items: Boxes,
    index: [u32; 16],
    live: u16,
}

fn pack(b: CopperAabb) -> Option<[i32; 4]> {
    Some([
        b.min[0].try_into().ok()?,
        b.min[1].try_into().ok()?,
        b.max[0].try_into().ok()?,
        b.max[1].try_into().ok()?,
    ])
}

impl View {
    fn new<K: SpatialKey, V>(
        tree: &SpatialIndex<K, V>,
        size: usize,
        filter: Option<u32>,
    ) -> Option<Box<Self>> {
        if !is_x86_feature_detected!("avx512f") || !is_x86_feature_detected!("popcnt") {
            return None;
        }
        let mut view = View {
            skip: 0,
            pinned: None,
            chunks: Vec::with_capacity(size.div_ceil(16)),
        };
        // Preorder preserves callback order. The root is visited on
        // every query and gets a parent covering the entire domain.
        let mut stack = vec![(tree.root, [i32::MIN, i32::MIN, i32::MAX, i32::MAX], false)];
        let mut i = 0;
        while let Some((idx, parent, held)) = stack.pop() {
            let node = tree.node(idx);
            let mut nested = held;
            if node.subtree_uniform_net != 0
                && node.subtree_len > 1
                && node.subtree_len <= TREAP_UNIFORM_SKIP_CAP
            {
                if filter == Some(node.subtree_uniform_net) {
                    view.pinned = filter;
                    nested = true;
                } else {
                    view.skip |= 1 << (node.subtree_uniform_net & 63);
                }
            }
            let pos = i % 16;
            if pos == 0 {
                view.chunks.push(Chunk::default());
            }
            let chunk = view.chunks.last_mut().unwrap();
            let b = pack(node.copper)?;
            chunk.live |= 1 << pos;
            chunk.index[pos] = idx;
            for k in 0..4 {
                chunk.parents[k][pos] = parent[k];
                chunk.items[k][pos] = b[k];
            }
            // In a matching small uniform subtree every descendant
            // is charged when the root envelope overlaps. Carry that
            // same envelope through all its descendants.
            let envelope = if held { parent } else { pack(node.envelope)? };
            if node.right != NONE_U32 {
                stack.push((node.right, envelope, nested));
            }
            if node.left != NONE_U32 {
                stack.push((node.left, envelope, nested));
            }
            i += 1;
        }
        Some(Box::new(view))
    }
}

impl Cache {
    #[inline]
    pub(super) fn scan<'a, K: SpatialKey, V>(
        &self,
        tree: &'a SpatialIndex<K, V>,
        q: CopperAabb,
        net: Option<u32>,
        work: &WorkBudget,
        visitor: &mut impl FnMut(&'a K, &'a V) -> Result<ControlFlow<()>, Failure>,
    ) -> Option<Result<ControlFlow<()>, Failure>> {
        let view = match self.view.get() {
            None => {
                let n = tree.node(tree.root).subtree_len;
                if !(20..=512).contains(&n) || n as usize > work.limits().max_search_entries {
                    return None;
                }
                // Bound construction to frequently reused copper. The
                // counter only affects whether to build, never the result.
                let count = self.count.load(Relaxed);
                if count < n / 2 {
                    self.count.store(count + 1, Relaxed);
                    return None;
                }
                if !work.can_batch(n.into()) {
                    return None;
                }
                self.view
                    .get_or_init(|| {
                        View::new(tree, n as usize, net.filter(|_| work.control().is_none()))
                    })
                    .as_ref()?
            }
            Some(m) => m.as_ref()?,
        };
        // A view containing collapsed uniform subtrees is valid only
        // for the filter used to build it. Near a budget or control
        // boundary keep the original bulk charge and poll behavior.
        if !work.can_batch(tree.node(tree.root).subtree_len.into())
            || (view.pinned.is_some() && (net != view.pinned || work.control().is_some()))
            || net.is_some_and(|n| n != 0 && view.skip & (1 << (n & 63)) != 0)
        {
            return None;
        }
        let probe = pack(q)?;
        // SAFETY: a View can only be built after runtime detection
        // of both target features on this machine.
        Some(unsafe { scan(view, tree, probe, net, work, visitor) })
    }
}

#[target_feature(enable = "avx512f,popcnt")]
unsafe fn scan<'a, K: SpatialKey, V>(
    view: &View,
    tree: &'a SpatialIndex<K, V>,
    q: [i32; 4],
    net: Option<u32>,
    work: &WorkBudget,
    visitor: &mut impl FnMut(&'a K, &'a V) -> Result<ControlFlow<()>, Failure>,
) -> Result<ControlFlow<()>, Failure> {
    let [x, y, u, v] = q.map(|n| _mm512_set1_epi32(n));
    let mut pending = 0;
    for c in &view.chunks {
        let overlaps = |b: &Boxes| unsafe {
            // SAFETY: each row has exactly 16 initialized i32 lanes,
            // including the last chunk. Loads may be unaligned.
            let get = |k: usize| _mm512_loadu_si512(b[k].as_ptr().cast());
            _mm512_cmple_epi32_mask(get(0), u)
                & _mm512_cmple_epi32_mask(get(1), v)
                & _mm512_cmpge_epi32_mask(get(2), x)
                & _mm512_cmpge_epi32_mask(get(3), y)
        };
        let mut visits = overlaps(&c.parents) & c.live;
        if visits == 0 {
            continue;
        }
        let mut hits = overlaps(&c.items) & c.live;
        while hits != 0 {
            let step = hits.trailing_zeros() as usize;
            hits &= hits - 1;
            let node = tree.node(c.index[step]);
            if node.net != 0 && net == Some(node.net) {
                continue;
            }
            // Charge through this contact before invoking the visitor.
            // A break or failed predicate must leave the suffix untouched.
            let mask = u16::MAX >> (15 - step);
            pending += u64::from((visits & mask).count_ones());
            visits &= !mask;
            work.charge_each(pending)?;
            pending = 0;
            if visitor(&node.key, &node.value)?.is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        pending += u64::from(visits.count_ones());
    }
    work.charge_each(pending)?;
    Ok(ControlFlow::Continue(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Limits;
    use crate::spatial::SweptAabb;

    type Tree = SpatialIndex<u64, u32>;

    fn bounds(i: u32) -> CopperAabb {
        let x = i64::from(i % 17) * 5;
        let y = i64::from(i / 17) * 7;
        CopperAabb {
            min: [x - 2, y - 2],
            max: [x + 3, y + 2],
        }
    }

    fn build(n: u32, uniform: bool) -> Tree {
        let mut tree = Tree::new();
        for i in 0..n {
            tree.insert(u64::from(i), i, if uniform { 4 } else { i % 7 }, bounds(i));
        }
        tree
    }

    fn compare(tree: &Tree, q: CopperAabb, filter: Option<u32>, stop: usize, max_work: u64) {
        let run = |indexed: bool| {
            let work = WorkBudget::new(Limits {
                max_work,
                ..Default::default()
            });
            let mut visits = Vec::new();
            let visitor = |key: &u64, value: &u32| {
                visits.push((*key, *value, work.used()));
                work.charge(3)?;
                Ok(if visits.len() == stop {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            };
            let result = if indexed {
                let probe = SweptAabb {
                    min: q.min.map(i128::from),
                    max: q.max.map(i128::from),
                };
                tree.visit_matching(probe, filter, &work, visitor)
            } else {
                tree.walk(q, filter, &work, visitor)
            };
            (visits, work.used(), result.map_err(|e| e.status))
        };
        assert_eq!(run(true), run(false));
    }

    #[test]
    fn ordered_contacts_preserve_order_early_exit_and_work_limits() {
        for n in [20, 31, 32, 33, 65, 129, 511, 512] {
            let tree = build(n, false);
            let all = tree.node(tree.root).envelope;
            for _ in 0..=n / 2 {
                compare(&tree, all, None, 1, 8192);
            }
            if is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("popcnt") {
                assert!(tree.ordered.view.get().unwrap().is_some());
            }
            for i in 0..=n {
                let probe = bounds(i);
                for q in [
                    probe,
                    CopperAabb {
                        min: probe.max,
                        max: probe.max,
                    },
                ] {
                    compare(&tree, q, Some(i % 7), i as usize % 4, 8192);
                    compare(&tree, q, None, 0, 8192);
                }
            }
            // Exhaustion can occur in a visitor or in the middle of a mask.
            for cap in [
                0,
                1,
                n as u64 - 1,
                n as u64,
                n as u64 + 1,
                4 * n as u64 - 1,
                4 * n as u64,
            ] {
                compare(&tree, all, None, 0, cap);
            }
            let wide = CopperAabb {
                min: [i64::MIN; 2],
                max: [i64::MAX; 2],
            };
            compare(&tree, wide, None, 3, 8192);
        }
    }

    #[test]
    fn visitor_work_can_reach_a_control_poll_partway_through_a_scan() {
        use crate::{budget::RouteControl, model::Status};
        use std::{
            cell::Cell,
            time::{Duration, Instant},
        };

        thread_local! { static POLLS: Cell<u32> = const { Cell::new(0) }; }
        let tree = build(64, false);
        let q = tree.node(tree.root).envelope;
        for _ in 0..64 {
            compare(&tree, q, None, 1, 8192);
        }
        let run = |indexed: bool| {
            POLLS.set(0);
            let work = WorkBudget::with_control(
                Limits::default(),
                Some(RouteControl {
                    deadline: Instant::now() + Duration::from_secs(60),
                    cancelled: || POLLS.replace(POLLS.get() + 1) > 0,
                }),
            );
            work.charge(1).unwrap();
            // Room for all 64 node charges, but not the additional
            // charge for every visitor. Poll again on the 41st node.
            work.charge(8111).unwrap();
            let mut visits = Vec::new();
            let visitor = |key: &u64, _: &u32| {
                visits.push((*key, work.used()));
                work.charge(1)?;
                Ok(ControlFlow::Continue(()))
            };
            let result = if indexed {
                let probe = SweptAabb {
                    min: q.min.map(i128::from),
                    max: q.max.map(i128::from),
                };
                tree.visit_matching(probe, None, &work, visitor)
            } else {
                tree.walk(q, None, &work, visitor)
            };
            assert_eq!(result.unwrap_err().status, Status::Cancelled);
            assert_eq!((POLLS.get(), visits.len(), work.used()), (2, 40, 8192));
            visits
        };
        assert_eq!(run(true), run(false));
    }

    #[test]
    fn uniform_charges_are_filter_specific_and_mutations_discard_the_view() {
        let mut tree = build(128, true);
        let all = tree.node(tree.root).envelope;
        for i in 0..128 {
            compare(&tree, bounds(i), Some(4), 0, 8192);
        }
        assert!(tree.ordered.view.get().is_some());
        for filter in [None, Some(4), Some(0), Some(68)] {
            compare(&tree, bounds(17), filter, 2, 8192);
        }
        assert!(tree.clone().ordered.view.get().is_none());
        tree.remove(&17, bounds(17));
        assert!(tree.ordered.view.get().is_none());
        for _ in 0..128 {
            compare(&tree, all, None, 2, 8192);
        }
        compare(&tree, all, Some(4), 0, 8192);
        tree.insert(900, 42, 8, bounds(18));
        assert!(tree.ordered.view.get().is_none());
        for _ in 0..128 {
            compare(&tree, bounds(18), Some(4), 0, 8192);
        }
    }

    #[test]
    fn unrepresentable_coordinates_do_not_build_a_packed_view() {
        let mut tree = build(32, false);
        let far = CopperAabb {
            min: [i64::from(i32::MAX) + 1; 2],
            max: [i64::from(i32::MAX) + 2; 2],
        };
        tree.insert(101, 9, 6, far);
        for _ in 0..64 {
            compare(&tree, far, None, 0, 8192);
        }
        assert!(tree.ordered.view.get().unwrap().is_none());
    }
}
