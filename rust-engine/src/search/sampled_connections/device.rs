//! Exact batched nearest-neighbour search for disconnected components.
//! Keep the CUDA workspace linear even though the comparison count is quadratic.
use super::{distance, BTreeSet, Minimum, Point};
use crate::{budget::WorkBudget, model::MAX_NM};
use std::sync::atomic::{AtomicBool, Ordering};

#[repr(C)]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct Terminal {
    x: i32,
    y: i32,
    group: u32,
    layer: u32,
}

const _: () = assert!(std::mem::size_of::<Terminal>() == 16);
const _: () = assert!(MAX_NM <= i32::MAX as i64 / 4);
const MAX_POINTS: usize = 16_384;
static WARM: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn route_nearest(host: *const Terminal, n: u32, grid: u32, output: *mut u32) -> i32;
}

pub(super) fn accelerate(
    groups: &[BTreeSet<(Point, u8)>],
    grid: u64,
    work: &WorkBudget,
    comparisons: u64,
) -> Option<Vec<Option<Minimum>>> {
    // Avoid paying context startup for a handful of terminals. The force
    // setting is useful to exercise the real kernel on smaller workloads.
    let mode = std::env::var_os("KICAD_ROUTE_CUDA");
    let threshold = if WARM.load(Ordering::Relaxed) {
        65_536
    } else {
        32_000_000
    };
    if comparisons == 0
        || mode.as_deref() == Some("off".as_ref())
        || (comparisons < threshold && mode.as_deref() != Some("force".as_ref()))
    {
        return None;
    }
    let n = groups.iter().map(BTreeSet::len).sum::<usize>();
    if n > MAX_POINTS
        || 2 * n + groups.len() > work.limits.max_search_entries
        || (n as u64).pow(2) > 8 * comparisons
    {
        return None;
    }
    let result = run(groups, grid, n);
    if std::env::var_os("KICAD_ROUTE_CUDA_TRACE").is_some() {
        eprintln!(
            "route_nearest points={n} comparisons={comparisons} device_status={}",
            result.as_ref().err().copied().unwrap_or(0)
        );
    }
    result.ok()
}

fn run(groups: &[BTreeSet<(Point, u8)>], grid: u64, n: usize) -> Result<Vec<Option<Minimum>>, i32> {
    if n == 0 || n > MAX_POINTS || grid > MAX_NM as u64 {
        return Err(-1);
    }
    let mut points = Vec::with_capacity(n);
    for (i, group) in groups.iter().enumerate() {
        for &([x, y], layer) in group {
            if !(-MAX_NM..=MAX_NM).contains(&x) || !(-MAX_NM..=MAX_NM).contains(&y) {
                return Err(-1);
            }
            points.push(Terminal {
                x: x as i32,
                y: y as i32,
                group: u32::try_from(i).map_err(|_| -1)?,
                layer: u32::from(layer),
            });
        }
    }
    if points.len() != n {
        return Err(-1);
    }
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
    WARM.store(true, Ordering::Relaxed);
    let mut minima = vec![None; groups.len()];
    for (source, j) in points.iter().zip(indices) {
        let target = points.get(j as usize).ok_or(-2)?;
        if source.group == target.group {
            return Err(-2);
        }
        let i = source.group as usize;
        let p = [i64::from(source.x), i64::from(source.y)];
        let q = [i64::from(target.x), i64::from(target.y)];
        let cost = distance(p, q) + (source.layer != target.layer) as u64 * grid;
        let key = (cost, p, q, i);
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
            }
            let work = WorkBudget::new(Limits::default());
            let now = std::time::Instant::now();
            let reference = super::super::scalar_minima(&groups, 100_001, &work).unwrap();
            let cpu = now.elapsed();
            let now = std::time::Instant::now();
            let actual = run(&groups, 100_001, n).expect("CUDA invocation failed");
            eprintln!(
                "points={n} comparisons={} CPU={cpu:?} CUDA={:?}",
                work.used(),
                now.elapsed()
            );
            assert_eq!(actual, reference);
        }
    }
}
