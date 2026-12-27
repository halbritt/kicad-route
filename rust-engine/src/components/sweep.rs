//! Recompute just the contacts whose bounding boxes can intersect.
//! During a measured plane search, many single joins require an immediate
//! connectivity check. Charge for the sweep, sorting, candidate contacts
//! and exact tests. Preserve the ordinary walk order within each group.
use super::{Copper, Failure, Properties};
use crate::Engine;

fn sorting(n: usize) -> u64 {
    (n as u64) * (1 + u64::from(n.max(1).ilog2()))
}

pub(crate) fn swept<'a>(
    engine: &Engine,
    net: u32,
    items: Vec<Copper<'a>>,
    held: usize,
) -> Result<Vec<Vec<Copper<'a>>>, Failure> {
    if !engine.jumper_groups.is_empty() {
        return engine.partitions.groups(engine, net, items);
    }
    let work = &engine.work;
    let n = items.len();
    let base = held + 20 * n;
    work.search_storage(base)?;
    work.charge(10 * n as u64 + sorting(n))?;
    let properties: Vec<_> = items
        .iter()
        .map(|p| Properties {
            layers: p.layer_mask(&engine.layer_names),
            bounds: crate::spatial::CopperAabb::from_bounds(p.copper_bounds()),
            parts: p.primitive_count(),
        })
        .collect();
    let mut ix: Vec<_> = (0..n).collect();
    ix.sort_unstable_by_key(|&i| (properties[i].bounds.min[0], i));
    let mut active: Vec<usize> = Vec::new();
    let mut candidates = vec![Vec::new(); n];
    let mut pairs = 0usize;
    for i in ix {
        let a = &properties[i];
        work.charge(1 + active.len() as u64 * 2)?;
        let mut kept = 0;
        for k in 0..active.len() {
            let j = active[k];
            let b = &properties[j];
            if b.bounds.max[0] < a.bounds.min[0] {
                continue;
            }
            active[kept] = j;
            kept += 1;
            if a.layers & b.layers != 0 && a.bounds.overlaps(b.bounds) {
                pairs += 1;
                work.search_storage(base + 4 * pairs)?;
                work.charge(2)?;
                candidates[i].push(j);
                candidates[j].push(i);
            }
        }
        active.truncate(kept);
        active.push(i);
    }
    let available = work.limits().max_search_entries - (base + 4 * pairs);
    let input = |a: &str, b: &str| engine.copper.is_input_id(a) && engine.copper.is_input_id(b);
    let mut groups = Vec::new();
    let mut pending = Vec::new();
    let mut seen = vec![false; n];
    for r in 0..n {
        work.charge(1)?;
        if seen[r] {
            continue;
        }
        seen[r] = true;
        let mut connected = Vec::new();
        pending.push(r);
        while let Some(i) = pending.pop() {
            connected.push(items[i]);
            let row = &mut candidates[i];
            work.charge(1 + sorting(row.len()))?;
            row.sort_unstable();
            let mut fill = items[i].fill_contacts(&properties[i], available);
            for &j in row.iter() {
                work.charge(1)?;
                if seen[j] {
                    continue;
                }
                work.charge(properties[i].parts * properties[j].parts)?;
                if items[i].touches_on_shared_layer(items[j], input, fill.as_mut()) {
                    seen[j] = true;
                    pending.push(j);
                }
            }
        }
        groups.push(connected);
    }
    Ok(groups)
}
