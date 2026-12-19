//! A single CUDA block computes a prefix of the spanning forest. Each
//! thread retains the best incoming edge for its destination contacts.
use super::{Choice, Point};
use crate::cuda;

#[repr(C)]
struct Site {
    x: i32,
    y: i32,
    layers: u32,
    rank: u32,
}
const _: () = assert!(std::mem::size_of::<Site>() == 16);

unsafe extern "C" {
    fn route_forest(
        host: *const Site,
        starts: *const u32,
        n: u32,
        groups: u32,
        steps: u32,
        output: *mut [u32; 2],
    ) -> i32;
}

pub(super) fn order<T>(
    pins: &[Vec<(Point, u32, T)>],
    share: u64,
    limit: usize,
) -> Option<Vec<Choice>> {
    dispatch(pins, share, limit, |n, steps| {
        cuda::use_device(n >= 2048 && steps >= 64 && cuda::warm())
    })
}

pub(super) fn dispatch<T>(
    pins: &[Vec<(Point, u32, T)>],
    share: u64,
    limit: usize,
    use_device: impl FnOnce(usize, usize) -> bool,
) -> Option<Vec<Choice>> {
    let n: usize = pins.iter().map(Vec::len).sum();
    let groups = pins.len();
    // Every new tree without an incoming edge uses at least one previously
    // unseen layer. An incoming edge consumes at least one expansion or
    // terminates the search. Include the last attempted edge, too.
    let steps = groups.min(share.saturating_add(33).min(8192) as usize);
    if n == 0
        || n > 8192
        || groups == 0
        || groups > n
        || 2 * (n + groups + 1) + groups + 3 * steps > limit
        || !use_device(n, steps)
    {
        return None;
    }
    let mut data = Vec::with_capacity(n);
    let mut starts = Vec::with_capacity(groups + 1);
    starts.push(0);
    for (i, group) in pins.iter().enumerate() {
        if group.is_empty() {
            return None;
        }
        for (local, &(at, layers, _)) in group.iter().enumerate() {
            if layers == 0
                || at
                    .iter()
                    .any(|v| v.unsigned_abs() > crate::model::MAX_NM as u64)
            {
                return None;
            }
            // Sources are flat in (component, pin) order. Break remaining
            // ties by (destination pin, component), just like CPU Prim.
            data.push(Site {
                x: at[0] as i32,
                y: at[1] as i32,
                layers,
                rank: (local * groups + i) as u32,
            });
        }
        starts.push(data.len() as u32);
    }
    let mut results = vec![[u32::MAX; 2]; steps];
    let start = std::time::Instant::now();
    // SAFETY: all sites use repr(C) with bounded i32 coordinates. The
    // group offsets span n sites, including the final sentinel. The
    // synchronous call fills at most steps pairs and retains no pointers.
    let status = unsafe {
        route_forest(
            data.as_ptr(),
            starts.as_ptr(),
            n as u32,
            groups as u32,
            steps as u32,
            results.as_mut_ptr(),
        )
    };
    if std::env::var_os("KICAD_ROUTE_CUDA_TRACE").is_some() {
        eprintln!(
            "route_forest pins={n} groups={groups} steps={steps} device_status={status} us={}",
            start.elapsed().as_micros()
        );
    }
    if status != 0 || results[0] != [0, u32::MAX] {
        return None;
    }
    cuda::mark_warm();
    let mut seen = vec![false; groups];
    let mut layers = 0;
    let mut path = Vec::with_capacity(steps);
    for [rank, source] in results {
        let j = rank as usize % groups;
        let local = rank as usize / groups;
        let dest = pins[j].get(local)?;
        if seen[j] {
            return None;
        }
        let edge = if source == u32::MAX {
            // A disconnected root needs a layer absent from all previous
            // components. Thus there can be no more than 32 roots.
            if local != 0 || pins[j].iter().any(|p| p.1 & layers != 0) {
                return None;
            }
            None
        } else {
            let origin = data.get(source as usize)?;
            let i = origin.rank as usize % groups;
            if !seen[i] || (origin.layers & dest.1) == 0 {
                return None;
            }
            Some((i, origin.rank as usize / groups, local))
        };
        seen[j] = true;
        for pin in &pins[j] {
            layers |= pin.1;
        }
        path.push(Choice { group: j, edge });
    }
    Some(path)
}
