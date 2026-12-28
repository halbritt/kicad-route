//! Reuse at most one segment on a via net whose earlier shortcuts
//! removed copper pieces. Keep all original approaches at both ends.
use super::*;

// Use actual counts on entering the first sweep. A replacement can
// split at a tap even when its proposed edge list was shorter.
pub(super) fn original_counts(
    e: &Engine,
    pads: &BTreeMap<u32, Vec<usize>>,
    fixed: &BTreeSet<u32>,
    via_nets: &BTreeSet<u32>,
) -> Result<Vec<(u32, usize)>, Failure> {
    // signals() already admitted one entry per generated via net.
    let mut before = Vec::new();
    for &net in via_nets {
        e.work.charge(1)?;
        if net != 0 && !fixed.contains(&net) && pads.get(&net).is_some_and(|pins| pins.len() >= 2) {
            before.push((net, e.copper.generated_counts(net).0));
        }
    }
    Ok(before)
}

pub(super) fn finish(
    e: &mut Engine,
    pads: &BTreeMap<u32, Vec<usize>>,
    edges: &Boundaries,
    before: Vec<(u32, usize)>,
    original_count: usize,
) -> Result<(), Failure> {
    if before.is_empty() || e.copper.generated_item_count() >= original_count {
        return Ok(());
    }
    // Allow for copying every track back to the output, including
    // looking up its original ID. The count includes vias, an upper bound.
    let n = original_count as u64;
    let copy = n.saturating_mul(2 + u64::from(n.max(1).ilog2()));
    let free = e.work.remaining();
    let budget = (free / 8).min(free.saturating_sub(copy));
    let stop = e.work.used() + budget;
    let attempt = super::super::limited(e, budget, |e| {
        for (net, limit) in before {
            e.work.charge_each(3)?;
            let (n, vias) = e.copper.generated_counts(net);
            if n < 2 || n >= limit || vias == 0 {
                continue;
            }
            let Some(edit) = best(e, net, &pads[&net], edges, stop)? else {
                continue;
            };
            let applied = e.transaction(|tx| {
                apply(tx.engine, net, edit)?;
                if tx.engine.copper.generated_counts(net) != (n + 1, vias)
                    || tx.engine.copper.generated_item_count() > original_count
                {
                    return Err(Failure::new(
                        Status::Unroutable,
                        "partial cut split another segment",
                    ));
                }
                Ok(())
            });
            match applied.map_err(Failure::from) {
                Ok(()) => (),
                Err(err) if err.status == Status::Unroutable => (),
                Err(err) => return Err(err),
            }
        }
        Ok(())
    });
    // Optional index or copper storage can be tighter than the
    // work limit. The transaction has restored all previous cuts.
    match attempt {
        Err(err) if err.status == Status::AdmissionExceeded => Ok(()),
        other => other,
    }
}

fn best(
    e: &Engine,
    net: u32,
    pins: &[usize],
    edges: &Boundaries,
    stop: u64,
) -> Result<Option<Edit>, Failure> {
    let (n, m) = e.copper.generated_counts(net);
    e.work.search_storage(
        n.saturating_mul(12)
            .saturating_add(m)
            .saturating_add(pins.len()),
    )?;
    e.work
        .charge_each((pins.len() + m) as u64 + n as u64 * (18 + 2 * u64::from(n.ilog2())))?;
    let tracks = e.copper.net_generated_tracks(net);
    let vias = e.copper.net_generated_vias(net);
    let mut best = None;
    for ((layer, b), ids) in incidence(e, &tracks) {
        let &[i, j] = ids.as_slice() else { continue };
        if layer != 0 && layer + 1 != e.layer_count() {
            continue;
        }
        let (u, v) = (tracks[i], tracks[j]);
        let (a, c) = (far(u, b).unwrap(), far(v, b).unwrap());
        if !octilinear(a, b)
            || !octilinear(b, c)
            || dot(a, b, c) != 0
            || u.locked
            || v.locked
            || u.width_nm != v.width_nm
            || u.width_nm != e.effective_rules.track_width_for(net, &u.layer)?
        {
            continue;
        }
        let Some(corner) = Corner::new([i, j], layer, [a, b, c], u.width_nm) else {
            continue;
        };
        let Some(edit) = corner.bevel(e, &tracks, &vias, pins, stop, Some(edges))? else {
            continue;
        };
        // Two equal perpendicular trims save (sqrt(2) - 1) times
        // the length of their chord, for either axial or diagonal legs.
        let PathEdge::Track { start, end, .. } = edit.new[1] else {
            unreachable!()
        };
        let size = start[0].abs_diff(end[0]).pow(2) + start[1].abs_diff(end[1]).pow(2);
        if best.as_ref().is_none_or(|(old, _)| size > *old) {
            best = Some((size, edit));
        }
    }
    Ok(best.map(|(_, edit)| edit))
}
