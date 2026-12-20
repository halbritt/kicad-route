//! Exact batched nearest-neighbour search for disconnected components.
//! Keep the CUDA workspace linear even though the comparison count is quadratic.
use super::{
    minima::{Packed, Terminal},
    Minimum,
};
use crate::{budget::WorkBudget, cuda, model::MAX_NM};

const MAX_POINTS: usize = 16_384;
// Each rank takes 16 bits. The octile distance is at most 3 * MAX_NM,
// plus at most one grid step for a change of layer.
const _: () = assert!(MAX_POINTS <= u16::MAX as usize && 4 * MAX_NM < u32::MAX as i64);

unsafe extern "C" {
    fn route_nearest_groups(
        host: *const Terminal,
        n: u32,
        grid: u32,
        groups: u32,
        output: *mut u64,
    ) -> i32;
}

pub(super) fn accelerate(
    packed: &Packed,
    groups: usize,
    grid: u64,
    work: &WorkBudget,
) -> Option<Vec<Option<Minimum>>> {
    let comparisons = packed.point_pairs;
    let n = packed.points.len();
    // A tree on the CPU avoids cold context startup and wins over
    // transferring a small packet even with an initialized device.
    let automatic = if packed.use_tree(work) {
        cuda::warm() && n >= 1536
    } else if cuda::warm() {
        comparisons >= 65_536
    } else {
        comparisons >= 32_000_000
    };
    if comparisons == 0 || !cuda::use_device(automatic) {
        return None;
    }
    // Reuse the original per-terminal allowance. The device now returns
    // one key per group, including any groups with no packed terminals.
    if n > MAX_POINTS
        || packed.points.capacity() + n + n.max(groups) + 2 * groups + 1
            > work.limits().max_search_entries
        || (n as u64).pow(2) > 8 * comparisons
    {
        return None;
    }
    let result = run(&packed.points, groups, grid);
    if std::env::var_os("KICAD_ROUTE_CUDA_TRACE").is_some() {
        eprintln!(
            "route_nearest points={n} comparisons={comparisons} device_status={}",
            result.as_ref().err().copied().unwrap_or(0)
        );
    }
    result.ok()
}

// Packed emits one sorted run per group and merges equal points within
// each run. A stable merge by signed (x, y) therefore retains group order
// on ties. Keep the in-place sort for mostly singleton inputs.
fn ordered(input: &[Terminal], groups: usize) -> Vec<Terminal> {
    let mut points = input.to_vec();
    if groups <= input.len() / 4 {
        // The sign bit in each word puts negative values first. The sort
        // scratch is gone before allocating the component minima.
        points.sort_by_key(|p| {
            let [x, y] = p.at();
            ((x as u64) << 32 | y as u32 as u64) ^ 0x8000_0000_8000_0000
        });
    } else {
        points.sort_unstable();
    }
    debug_assert!(points.is_sorted());
    points
}

fn run(input: &[Terminal], groups: usize, grid: u64) -> Result<Vec<Option<Minimum>>, i32> {
    let n = input.len();
    if n == 0 || n > MAX_POINTS || groups == 0 || groups > 32_768 || grid > MAX_NM as u64 {
        return Err(-1);
    }
    let points = ordered(input, groups);
    let mut keys = vec![u64::MAX; groups];
    // SAFETY: the slices have n terminals and groups keys, respectively.
    // The stream synchronizes before returning. Coordinates and grid are
    // bounded by MAX_NM and the kernel checks the output group index.
    let status = unsafe {
        route_nearest_groups(
            points.as_ptr(),
            n as u32,
            grid as u32,
            groups as u32,
            keys.as_mut_ptr(),
        )
    };
    if status != 0 {
        return Err(status);
    }
    cuda::mark_warm();
    decode(&points, &keys, grid)
}

fn decode(points: &[Terminal], keys: &[u64], grid: u64) -> Result<Vec<Option<Minimum>>, i32> {
    // Empty components have no minimum. Every nonempty component must
    // have at least one external target whenever point_pairs is positive.
    if points
        .iter()
        .any(|p| keys.get(p.group as usize).is_none_or(|k| *k == u64::MAX))
    {
        return Err(-2);
    }
    let mut minima = Vec::with_capacity(keys.len());
    for (group, &key) in keys.iter().enumerate() {
        if key == u64::MAX {
            minima.push(None);
            continue;
        }
        let source = points.get((key >> 16) as u16 as usize).ok_or(-2)?;
        let target = points.get(key as u16 as usize).ok_or(-2)?;
        let cost = key >> 32;
        if source.group as usize != group
            || source.group == target.group
            || source.cost(*target, grid) != cost
        {
            return Err(-2);
        }
        minima.push(Some((cost, source.at(), target.at(), group)));
    }
    Ok(minima)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Limits;
    use std::collections::BTreeSet;

    #[test]
    fn component_results_require_valid_ranks_costs_and_group_membership() {
        let groups = vec![
            BTreeSet::from([([-2, 0], 0)]),
            BTreeSet::from([([2, 0], 0)]),
            BTreeSet::new(),
        ];
        let work = WorkBudget::new(Limits::default());
        let points = Packed::new(&groups, &work).unwrap().points;
        let left = (4_u64 << 32) | 1;
        let right = (4_u64 << 32) | (1 << 16);
        assert_eq!(
            decode(&points, &[left, right, u64::MAX], 1).unwrap(),
            vec![
                Some((4, [-2, 0], [2, 0], 0)),
                Some((4, [2, 0], [-2, 0], 1)),
                None,
            ]
        );
        for invalid in [
            u64::MAX,
            right,
            0,
            left | (2 << 16),
            left | 2,
            left + (1 << 32),
        ] {
            assert!(decode(&points, &[invalid, right, u64::MAX], 1).is_err());
        }
        assert!(decode(&points, &[left], 1).is_err());
    }

    #[test]
    #[ignore = "requires a CUDA device"]
    fn device_component_minima_preserve_last_rank_and_layer_ties() {
        let mut groups = vec![BTreeSet::new(); 3];
        for i in 0..MAX_POINTS - 1 {
            let x = -MAX_NM + i as i64;
            groups[0].insert(([x, x], 0));
        }
        groups[1].insert(([MAX_NM, MAX_NM], 31));
        let work = WorkBudget::new(Limits::default());
        let packed = Packed::new(&groups, &work).unwrap();
        assert_eq!(packed.points.len(), MAX_POINTS);
        let grid = MAX_NM as u64;
        let result = run(&packed.points, groups.len(), grid).unwrap();
        let last = -MAX_NM + (MAX_POINTS - 2) as i64;
        assert_eq!(result[0].unwrap().1, [last, last]);
        assert_eq!(result[1].unwrap().2, [last, last]);
        assert_eq!(
            result,
            super::super::scalar_minima(&groups, grid, &work).unwrap()
        );
        assert!(result[2].is_none());

        // Several sources and targets tie at zero cost after layers
        // merge. Keep the lowest source coordinate across warp blocks.
        for group in &mut groups {
            group.clear();
            for i in -129..=129 {
                group.insert(([i, 1], 0));
                group.insert(([i, 1], 31));
            }
        }
        let packed = Packed::new(&groups, &work).unwrap();
        let result = run(&packed.points, groups.len(), grid).unwrap();
        for (i, minimum) in result.iter().enumerate() {
            assert_eq!(*minimum, Some((0, [-129, 1], [-129, 1], i)));
        }
    }

    #[test]
    fn terminal_order_includes_signed_coordinates_and_equal_points_across_groups() {
        let work = WorkBudget::new(Limits::default());
        for n in [1, 3, 4, 9, 64] {
            let mut groups = vec![BTreeSet::new(); 19];
            for (i, group) in groups.iter_mut().enumerate() {
                let points = [
                    [-MAX_NM, MAX_NM],
                    [-1, -MAX_NM],
                    [0, -1],
                    [0, 0],
                    [0, MAX_NM],
                    [MAX_NM, -MAX_NM],
                    [i as i64, -7],
                    [-7, i as i64],
                    [i as i64 - 9, 0],
                ];
                for &point in points.iter().take(n) {
                    group.insert((point, (i % 8) as u8));
                    group.insert((point, 31));
                }
                if n > points.len() {
                    for j in 0..n {
                        group.insert(([j as i64 - 32, i as i64 - 9], 0));
                    }
                }
            }
            let mut reference = Packed::new(&groups, &work).unwrap().points;
            let sorted = ordered(&reference, groups.len());
            reference.sort_unstable();
            assert!(sorted == reference);
        }
    }

    #[test]
    #[ignore = "requires a CUDA device"]
    fn device_keeps_ties_at_and_beyond_scan_boundaries() {
        for axis in 0..2 {
            let point = |v| {
                let mut at = [0, 0];
                at[axis] = v;
                at
            };
            // Only the two equidistant endpoints share the source layer.
            // Put the lower endpoint on either side of each scan boundary.
            // Stopping at equality would choose the upper one instead.
            for gap in [15, 16, 17, 31, 32, 33, 64, 65, 127, 128, 129, 256, 257] {
                let mut groups = vec![BTreeSet::new(); gap + 2];
                groups[0].insert((point(0), 31));
                groups[1].insert((point(-(gap as i64)), 31));
                groups[2].insert((point(gap as i64), 31));
                for i in 1..gap {
                    groups[i + 2].insert((point(-(i as i64)), 0));
                }
                let work = WorkBudget::new(Limits::default());
                let points = Packed::new(&groups, &work).unwrap().points;
                let actual = run(&points, groups.len(), 500).unwrap();
                assert_eq!(
                    actual[0],
                    Some((gap as u64, point(0), point(-(gap as i64)), 0))
                );
                assert_eq!(
                    actual,
                    super::super::scalar_minima(&groups, 500, &work).unwrap()
                );
            }
        }

        // All points coincide. A matching layer may first occur in the
        // second batch, and another group may have no layer match at all.
        let mut groups = vec![BTreeSet::new(); 67];
        for (i, group) in groups.iter_mut().enumerate() {
            let layer = match i {
                0 | 64 => 31,
                65 => 10,
                _ => 0,
            };
            group.insert(([9, -11], layer));
        }
        let work = WorkBudget::new(Limits::default());
        let points = Packed::new(&groups, &work).unwrap().points;
        for grid in [0, 100] {
            assert_eq!(
                run(&points, groups.len(), grid).unwrap(),
                super::super::scalar_minima(&groups, grid, &work).unwrap()
            );
        }
    }

    #[test]
    #[ignore = "requires a CUDA device"]
    fn device_minima_match_across_nested_workspace_scopes() {
        let compare = |n: usize| {
            // Change the output offset and leave empty groups between runs.
            let mut groups = vec![BTreeSet::new(); 11];
            for i in 0..n {
                groups[i % 7].insert(([i as i64 * 100, 0], (i % 2) as u8));
            }
            let work = WorkBudget::new(Limits::default());
            let packed = Packed::new(&groups, &work).unwrap();
            assert_eq!(
                run(&packed.points, groups.len(), 100).unwrap(),
                super::super::scalar_minima(&groups, 100, &work).unwrap()
            );
        };
        {
            let _outer = cuda::Workspace::enter();
            compare(2);
            {
                let _inner = cuda::Workspace::enter();
                compare(257);
                compare(9);
            }
            compare(65);
        }
        compare(31);
    }

    #[test]
    #[ignore = "requires a CUDA device"]
    fn device_matches_scalar_including_ties_and_partial_warps() {
        for n in [2, 9, 31, 33, 255, 8_192] {
            let mut groups = vec![BTreeSet::new(); 19];
            for i in 0..n {
                let p = match i {
                    0 => [-MAX_NM, MAX_NM],
                    1 => [MAX_NM, -MAX_NM],
                    _ => [
                        ((i % 64) as i64 - 31) * 100_001,
                        ((i / 64) as i64 - 62) * 100_001,
                    ],
                };
                groups[i % 17].insert((p, (i % 3) as u8));
                if i % 4 == 0 {
                    groups[i % 17].insert((p, 31));
                }
            }
            let work = WorkBudget::new(Limits::default());
            let now = std::time::Instant::now();
            let reference = super::super::scalar_minima(&groups, 100_001, &work).unwrap();
            let cpu = now.elapsed();
            let now = std::time::Instant::now();
            let packed = Packed::new(&groups, &work).unwrap();
            let actual =
                run(&packed.points, groups.len(), 100_001).expect("CUDA invocation failed");
            eprintln!(
                "points={n} comparisons={} CPU={cpu:?} CUDA={:?}",
                work.used(),
                now.elapsed()
            );
            assert_eq!(actual, reference);
        }
    }
}
