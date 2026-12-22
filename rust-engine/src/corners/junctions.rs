//! Replace a sharp join by a shorter octilinear path between the same
//! endpoints. A via or a branch elsewhere on the net stays in place.
use crate::{
    components::Copper,
    geometry,
    model::{Failure, Point, Status, Track, Via},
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
    // Partial cuts are optional. Stop probing while most work is
    // still available for subsequent cleanup and verification.
    let stop = engine.work.used() + engine.work.remaining() / 8;
    for (&net, pins) in pads {
        if net == 0
            || fixed.contains(&net)
            || pins.len() < 2
            || (pins.len() == 2 && !via_nets.contains(&net))
        {
            continue;
        }
        engine.work.charge(1)?;
        let Some(edit) = plan(engine, net, pins, stop)? else {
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
    // Adjacent entries can come from different paths across a terminal.
    // Only the geometric join check may remove those endpoints.
    engine.insert_edge_batch(net, edit.new, false)?;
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

// A full two-piece shortcut can be blocked even when both approaches
// would fit unchanged. Keep just one candidate so the existing checks
// for full shortcuts get priority and need no extra index entries.
struct Corner {
    indices: [usize; 2],
    layer: usize,
    at: Point,
    room: i64,
}

impl Corner {
    fn bevel(
        self,
        e: &Engine,
        tracks: &[&Track],
        vias: &[&crate::model::Via],
        pins: &[usize],
        stop: u64,
    ) -> Result<Option<Edit>, Failure> {
        let [i, j] = self.indices;
        let (u, v) = (tracks[i], tracks[j]);
        let net = u.net;
        if e.effective_rules.whole_net_length_limit(net).is_some()
            || e.input
                .routing_options
                .as_ref()
                .is_some_and(|o| o.pair_impedance_ohm.is_some())
            || !e.copper.has_item_capacity(&e.work)
            || !e.copper.can_replace_branch(net, &e.work)
        {
            return Ok(None);
        }
        let (a, b, c) = (far(u, self.at).unwrap(), self.at, far(v, self.at).unwrap());
        let mut d = self.room;
        while e.work.used() < stop {
            let tests = 8 + 3 * tracks.len() as u64;
            if tests > stop - e.work.used() {
                break;
            }
            e.work.charge_each(tests)?;
            let cut = |p: Point| [0, 1].map(|k| b[k] + (p[k] - b[k]).signum() * d);
            let (x, y) = (cut(a), cut(c));
            // For either two axial or two diagonal legs, equal coordinate
            // projections give two 135 degree bends and shorten the path.
            if e.legal_edge_on(net, self.layer, x, y)? {
                let changed = [(x, b), (b, y), (x, y)].map(|(start, end)| Track {
                    start,
                    end,
                    ..u.clone()
                });
                // Refuse even a tangency with any other same-layer trace.
                // A tap outside these three capsules stays on the old leg.
                let mut clear = !tracks.iter().enumerate().any(|(k, t)| {
                    k != i
                        && k != j
                        && t.layer == u.layer
                        && changed.iter().any(|s| {
                            geometry::segments_near(
                                t.start,
                                t.end,
                                s.start,
                                s.end,
                                i128::from(t.width_nm) + i128::from(s.width_nm),
                                true,
                            )
                        })
                });
                if clear {
                    'contacts: for terminal in pins
                        .iter()
                        .map(|&idx| Copper::Pad(&e.input.pads[idx]))
                        .chain(vias.iter().map(|&v| Copper::Via(v)))
                    {
                        for s in &changed {
                            if terminal.native_contact(Copper::Track(s), &e.layer_names, &e.work)? {
                                clear = false;
                                break 'contacts;
                            }
                        }
                    }
                }
                if clear
                    && e.legal_edge_on(net, self.layer, a, x)?
                    && e.legal_edge_on(net, self.layer, y, c)?
                {
                    return Ok(Some(Edit {
                        old: vec![u.clone(), v.clone()],
                        new: Vec::from([(a, x), (x, y), (y, c)].map(|(start, end)| {
                            PathEdge::Track {
                                start,
                                end,
                                layer: self.layer as u8,
                            }
                        })),
                    }));
                }
            }
            if d == u.width_nm {
                break;
            }
            d = (d / 2).max(u.width_nm);
        }
        Ok(None)
    }
}

// Two independent shortcuts can leave a straight run split at the old
// endpoint. Coalesce only replacement pieces, never retained copper.
fn join_straight(
    engine: &Engine,
    pins: &[usize],
    vias: &[&Via],
    proposed: &mut [Option<Track>],
    replacements: &[(usize, usize)],
    stop: u64,
) -> Result<(), Failure> {
    let count = replacements.len();
    if count < 2 || engine.work.used() >= stop {
        return Ok(());
    }
    // The endpoint map in plan has been dropped. Reuse its storage allowance.
    engine
        .work
        .charge_each(count as u64 * (4 + 2 * u64::from(count.ilog2())))?;
    let mut touches = BTreeMap::<(usize, Point), Vec<usize>>::new();
    for &(i, layer) in replacements {
        let t = proposed[i].as_ref().unwrap();
        for at in [t.start, t.end] {
            touches.entry((layer, at)).or_default().push(i);
        }
    }
    'joins: for ((layer, b), incident) in touches {
        if engine.work.used() >= stop {
            break;
        }
        let &[i, j] = incident.as_slice() else {
            continue;
        };
        let (Some(u), Some(v)) = (&proposed[i], &proposed[j]) else {
            continue;
        };
        let (Some(a), Some(c)) = (far(u, b), far(v, b)) else {
            continue;
        };
        if u.width_nm != v.width_nm || geometry::orientation(a, b, c) != 0 || dot(a, b, c) >= 0 {
            continue;
        }
        // Keep a vertex wherever a terminal or third trace meets the join.
        for &index in pins {
            let pad = &engine.input.pads[index];
            engine.work.charge(Copper::Pad(pad).primitive_count())?;
            if engine.pad_layers(pad).contains(&u.layer)
                && geometry::track_near_pad(b, b, u.width_nm, 0, pad, true)
            {
                continue 'joins;
            }
        }
        engine
            .work
            .charge_each((vias.len() + proposed.len()) as u64)?;
        let width = i128::from(u.width_nm);
        // Keep endpoints on a via land. The other anchor allowed by
        // via_anchored_on_track, a via center on the trace, cannot move.
        if vias
            .iter()
            .any(|v| geometry::point_near_segment(b, v.at, v.at, i128::from(v.diameter_nm), true))
            || proposed.iter().enumerate().any(|(k, t)| {
                k != i
                    && k != j
                    && t.as_ref().is_some_and(|t| {
                        t.layer == u.layer
                            && geometry::point_near_segment(
                                b,
                                t.start,
                                t.end,
                                width + i128::from(t.width_nm),
                                true,
                            )
                    })
            })
            || !engine.legal_edge_on(u.net, layer, a, c)?
        {
            continue;
        }
        // Endpoints are visited in coordinate order. Keep the slot already
        // referenced at the farther, still unvisited end of this line.
        let (keep, drop) = if a < c { (j, i) } else { (i, j) };
        let span = proposed[keep].as_mut().unwrap();
        span.start = a.min(c);
        span.end = a.max(c);
        proposed[drop] = None;
    }
    Ok(())
}

fn plan(engine: &Engine, net: u32, pins: &[usize], stop: u64) -> Result<Option<Edit>, Failure> {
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
    let mut candidate = None;
    let mut used = vec![false; n];
    let mut old = Vec::new();
    let mut replacements = Vec::new();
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
            replacements.push((i, layer));
            if second.is_some() {
                replacements.push((j, layer));
            }
            old.extend([u.clone(), v.clone()]);
            proposed[i] = Some(first);
            proposed[j] = second;
            used[i] = true;
            used[j] = true;
            break;
        }
        if !used[i]
            && old.is_empty()
            && !vias.is_empty()
            && engine.work.used() < stop
            && dot(a, b, c) == 0
        {
            engine.work.charge_each(4)?;
            let span = |p: Point| (p[0] - b[0]).abs().max((p[1] - b[1]).abs());
            let room = span(a).min(span(c)) - u.width_nm;
            if room >= u.width_nm && candidate.as_ref().is_none_or(|v: &Corner| room > v.room) {
                candidate = Some(Corner {
                    indices: [i, j],
                    layer,
                    at: b,
                    room,
                });
            }
        }
    }
    if old.is_empty() {
        if let Some(corner) = candidate {
            return corner.bevel(engine, &source, &vias, pins, stop);
        }
        return Ok(None);
    }
    // The two legs of a single shortcut are never collinear.
    if old.len() > 2 {
        join_straight(engine, pins, &vias, &mut proposed, &replacements, stop)?;
    }
    let new = replacements
        .into_iter()
        .filter_map(|(i, layer)| {
            proposed[i].as_ref().map(|t| PathEdge::Track {
                start: t.start,
                end: t.end,
                layer: layer as u8,
            })
        })
        .collect();
    Ok(Some(Edit { old, new }))
}

#[cfg(test)]
mod tests;
