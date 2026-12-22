//! Replace a sharp join by a shorter octilinear path between the same
//! endpoints. A via or a branch elsewhere on the net stays in place.
use crate::{
    components::Copper,
    geometry,
    model::{Failure, Point, Status, Track},
    search::PathEdge,
    Engine,
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn shorten(
    engine: &mut Engine,
    pads: &BTreeMap<u32, Vec<usize>>,
    fixed: &BTreeSet<u32>,
    via_nets: &BTreeSet<u32>,
) -> Result<(), Failure> {
    // On stacks with internal layers the interlayer plane stitcher needs
    // the channels left by the first pass. Moving signal corners before
    // that refill can strand a plane even when all signal nets still pass.
    if engine.layer_count() > 2 && engine.has_multilayer_refill {
        return Ok(());
    }
    // A geometric rejection leaves the original net in place. Budget and
    // control failures must propagate through the enclosing route transaction.
    for (&net, pins) in pads {
        if net == 0
            || fixed.contains(&net)
            || pins.len() < 2
            || (pins.len() == 2 && !via_nets.contains(&net))
        {
            continue;
        }
        engine.work.charge(1)?;
        let Some(edit) = plan(engine, net, pins)? else {
            continue;
        };
        let attempt = engine.transaction(|tx| apply(tx.engine, net, edit));
        if let Err(err) = attempt.map_err(Failure::from) {
            if err.status != Status::Unroutable {
                return Err(err);
            }
        }
    }
    Ok(())
}

struct Edit {
    old: Vec<Track>,
    new: Vec<PathEdge>,
}

fn apply(engine: &mut Engine, net: u32, edit: Edit) -> Result<(), Failure> {
    for t in edit.old {
        if !engine
            .copper
            .remove_one_track(net, &t.layer, t.start, t.end, &engine.work)?
        {
            return Err(Failure::new(
                Status::InternalError,
                "missing generated track at corner",
            ));
        }
    }
    engine.insert_edges(net, edit.new)?;
    if engine.components(net)?.len() > 1 {
        return Err(Failure::new(
            Status::Unroutable,
            "corner disconnected a branch",
        ));
    }
    Ok(())
}

pub(super) fn far(t: &Track, at: Point) -> Option<Point> {
    if t.start == at {
        Some(t.end)
    } else if t.end == at {
        Some(t.start)
    } else {
        None
    }
}

pub(super) fn dot(a: Point, b: Point, c: Point) -> i128 {
    (0..2)
        .map(|k| i128::from(a[k] - b[k]) * i128::from(c[k] - b[k]))
        .sum()
}

fn octilinear(a: Point, b: Point) -> bool {
    a[0] == b[0] || a[1] == b[1] || a[0].abs_diff(b[0]) == a[1].abs_diff(b[1])
}

// Other traces may use a retained endpoint. Reject changes that sharpen
// its bend class or move a tap on the interior of either segment.
fn preserves_branches(
    proposed: &[Option<Track>],
    indices: [usize; 2],
    old: [&Track; 2],
    path: [Option<&Track>; 2],
    [a, b, c, bend]: [Point; 4],
) -> bool {
    for (h, other) in proposed.iter().enumerate() {
        let Some(other) = other else { continue };
        if indices.contains(&h) || other.layer != old[0].layer {
            continue;
        }
        let mut anchored = false;
        for (p, q) in [(a, bend), (c, if bend == c { a } else { bend })] {
            if let Some(end) = far(other, p) {
                anchored = true;
                if dot(end, p, q).signum() > dot(end, p, b).signum() {
                    return false;
                }
            }
        }
        if !anchored
            && old
                .into_iter()
                .chain(path.into_iter().flatten())
                .any(|t| geometry::tracks_connect(other, t))
        {
            return false;
        }
    }
    true
}

// For a right or acute octilinear bend, either shortest octilinear
// replacement strictly reduces length. A straight trace needs no bend.
fn alternatives(a: Point, b: Point, c: Point) -> Option<[Point; 2]> {
    if !octilinear(a, b)
        || !octilinear(b, c)
        || dot(a, b, c) < 0
        || geometry::orientation(a, b, c) == 0
    {
        return None;
    }
    if octilinear(a, c) {
        return Some([c, c]);
    }
    let d = (c[0] - a[0]).abs().min((c[1] - a[1]).abs());
    let diag = [0, 1].map(|i| d * (c[i] - a[i]).signum());
    Some([
        [0, 1].map(|i| a[i] + diag[i]),
        [0, 1].map(|i| c[i] - diag[i]),
    ])
}

fn plan(engine: &Engine, net: u32, pins: &[usize]) -> Result<Option<Edit>, Failure> {
    let source = engine.copper.net_generated_tracks(net);
    let n = source.len();
    engine.work.charge_each(n as u64)?;
    if n < 2 {
        return Ok(None);
    }
    let vias = engine.copper.net_generated_vias(net);
    engine.work.search_storage(
        n.saturating_mul(12)
            .saturating_add(vias.len())
            .saturating_add(pins.len()),
    )?;
    engine
        .work
        .charge_each((vias.len() + pins.len()) as u64 + n as u64 * (4 + 2 * n.ilog2() as u64))?;
    let mut touches = BTreeMap::<(usize, Point), Vec<usize>>::new();
    let mut proposed = Vec::with_capacity(n);
    for (i, t) in source.iter().enumerate() {
        let layer = engine
            .layer_index(&t.layer)
            .expect("generated copper on board");
        for p in [t.start, t.end] {
            touches.entry((layer, p)).or_default().push(i);
        }
        proposed.push(Some((*t).clone()));
    }
    let mut used = vec![false; n];
    let mut edit = Edit {
        old: Vec::new(),
        new: Vec::new(),
    };
    for ((layer, b), incident) in touches {
        let &[i, j] = incident.as_slice() else {
            continue;
        };
        if used[i] || used[j] {
            continue;
        }
        let (u, v) = (source[i], source[j]);
        let (a, c) = (far(u, b).unwrap(), far(v, b).unwrap());
        let Some(options) = alternatives(a, b, c) else {
            continue;
        };
        if u.locked
            || v.locked
            || u.width_nm != v.width_nm
            || u.width_nm != engine.effective_rules.track_width_for(net, &u.layer)?
        {
            continue;
        }
        for (k, m) in options.into_iter().enumerate() {
            if k > 0 && m == options[0] {
                break;
            }
            let first = Track {
                start: a,
                end: m,
                ..u.clone()
            };
            let second = (m != c).then(|| Track {
                start: m,
                end: c,
                ..v.clone()
            });
            let path = [Some(&first), second.as_ref()];
            let mut ok = true;
            for t in path.into_iter().flatten() {
                if !engine.legal_edge_on(net, layer, t.start, t.end)? {
                    ok = false;
                    break;
                }
            }
            if !ok {
                continue;
            }
            engine.work.charge_each(8 * n as u64)?;
            if !preserves_branches(&proposed, [i, j], [u, v], path, [a, b, c, m]) {
                continue;
            }
            let terminals = pins
                .iter()
                .map(|&p| Copper::Pad(&engine.input.pads[p]))
                .chain(vias.iter().map(|&v| Copper::Via(v)));
            for terminal in terminals {
                let contact = |t: &Track| {
                    terminal.native_contact(Copper::Track(t), &engine.layer_names, &engine.work)
                };
                let before = contact(u)? || contact(v)?;
                let after = contact(&first)?
                    || match &second {
                        Some(t) => contact(t)?,
                        None => false,
                    };
                if before != after {
                    ok = false;
                    break;
                }
            }
            if !ok {
                continue;
            }
            for t in path.into_iter().flatten() {
                edit.new.push(PathEdge::Track {
                    start: t.start,
                    end: t.end,
                    layer: layer as u8,
                });
            }
            edit.old.extend([u.clone(), v.clone()]);
            proposed[i] = Some(first);
            proposed[j] = second;
            used[i] = true;
            used[j] = true;
            break;
        }
    }
    Ok((!edit.old.is_empty()).then_some(edit))
}

#[cfg(test)]
mod tests;
