//! Exact batched nearest-neighbour search for disconnected components.
//! Keep the CUDA workspace linear even though the comparison count is quadratic.
use super::{
    minima::{Packed, Terminal},
    Minimum,
};
use crate::{budget::WorkBudget, cuda, model::MAX_NM};

const MAX_POINTS: usize = 16_384;

unsafe extern "C" {
    fn route_nearest(host: *const Terminal, n: u32, grid: u32, output: *mut u32) -> i32;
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
    if n > MAX_POINTS
        || packed.points.capacity() + 2 * n + 2 * groups + 1 > work.limits().max_search_entries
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

fn run(input: &[Terminal], groups: usize, grid: u64) -> Result<Vec<Option<Minimum>>, i32> {
    let n = input.len();
    if n == 0 || n > MAX_POINTS || grid > MAX_NM as u64 {
        return Err(-1);
    }
    let mut points = input.to_vec();
    points.sort_unstable();
    let mut indices = vec![u32::MAX; n];
    // SAFETY: both slices have n elements with the C ABI declared above.
    // The call synchronizes its own stream before returning. No pointers
    // escape and all coordinate differences and costs fit the kernel types.
    let status =
        unsafe { route_nearest(points.as_ptr(), n as u32, grid as u32, indices.as_mut_ptr()) };
    if status != 0 {
        return Err(status);
    }
    cuda::mark_warm();
    let mut minima = vec![None; groups];
    for (source, j) in points.iter().zip(indices) {
        let target = points.get(j as usize).ok_or(-2)?;
        if source.group == target.group {
            return Err(-2);
        }
        let i = source.group as usize;
        let key = (source.cost(*target, grid), source.at(), target.at(), i);
        if minima[i].is_none_or(|v| key < v) {
            minima[i] = Some(key);
        }
    }
    Ok(minima)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Limits;
    use std::collections::BTreeSet;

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
