//! Split one 45-degree segment between the two sides of a short jog.
use super::*;

#[derive(Clone, Copy, PartialEq, Debug)]
struct Cut {
    enter: Point,
    cross: Point,
    exit: Point,
}

#[derive(Clone, Copy)]
pub(super) enum Placement<'a> {
    Centered(&'a Boundaries),
    Shifted(&'a Boundaries),
    Landings(&'a dyn Fn(&Engine, &Track) -> Result<bool, Failure>),
}

struct Pass<'a> {
    placement: Placement<'a>,
    stop: u64,
    opposite: Option<Boundaries>,
    result: Sweep,
}

// The closest balanced position can be blocked. Bisect the space
// remaining on each side, then bisect toward the center once more.
// For either side the distances are distinct unless rounded to zero.
fn positions(lo: i64, center: i64, hi: i64) -> impl Iterator<Item = i64> {
    [2, 4].into_iter().flat_map(move |divisor| {
        [
            center - (center - lo) / divisor,
            center + (hi - center) / divisor,
        ]
        .into_iter()
        .filter(move |&s| s != center)
    })
}

// A-B and C-D point the same way, perpendicular to B-C. Crossing at
// distance s along B-C removes s at B and h-s at C. The added diagonal
// has length sqrt(2)*h and replaces exactly 2*h of axial copper.
fn cuts([a, b, c, d]: [Point; 4], width: i64) -> Option<impl Iterator<Item = Cut>> {
    let along = match (b[0] == c[0], b[1] == c[1]) {
        (true, false) => 0,
        (false, true) => 1,
        _ => return None,
    };
    let across = 1 - along;
    if width <= 0 || a[across] != b[across] || c[across] != d[across] {
        return None;
    }
    let h = (b[across] - c[across]).abs();
    let first = b[along] - a[along];
    let last = d[along] - c[along];
    let dir = first.signum();
    if h < width || dir != last.signum() || dir == 0 {
        return None;
    }
    let lo = (h - (last.abs() - width)).max(1);
    let hi = (first.abs() - width).min(h - 1);
    if lo > hi {
        return None;
    }
    let center = (h / 2).clamp(lo, hi);
    Some(
        std::iter::once(center)
            .chain(positions(lo, center, hi))
            .map(move |s| {
                let mut enter = b;
                let mut cross = b;
                let mut exit = c;
                enter[along] -= dir * s;
                cross[across] += (c[across] - b[across]).signum() * s;
                exit[along] += dir * (h - s);
                Cut { enter, cross, exit }
            }),
    )
}

pub(super) fn shorten(
    e: &mut Engine,
    pads: &BTreeMap<u32, Vec<usize>>,
    fixed: &BTreeSet<u32>,
    via_nets: &BTreeSet<u32>,
    placement: Placement<'_>,
) -> Result<Sweep, Failure> {
    // On two layers the whole sweep is already inside a limited
    // transaction. Reserve the final quarter for checking all landings.
    let left = e.work.remaining();
    let stop = e.work.used()
        + match placement {
            Placement::Landings(_) => left - left.div_ceil(4),
            _ => left / 4,
        };
    let mut pass = Pass {
        placement,
        stop,
        opposite: None,
        result: Sweep::default(),
    };
    for (&net, pins) in pads {
        if e.work.used() >= stop {
            break;
        }
        e.work.charge_each(2)?;
        if net == 0
            || fixed.contains(&net)
            || pins.len() < 2
            || (pins.len() == 2 && !via_nets.contains(&net))
            || e.effective_rules.whole_net_length_limit(net).is_some()
            || e.input
                .routing_options
                .as_ref()
                .is_some_and(|o| o.pair_impedance_ohm.is_some())
        {
            continue;
        }
        let Some(edit) = plan(e, net, pins, &mut pass)? else {
            continue;
        };
        let result = e
            .transaction(|tx| apply(tx.engine, net, edit))
            .map_err(Failure::from);
        match result {
            Ok(()) => pass.result.changed = true,
            Err(err) if err.status == Status::Unroutable => (),
            Err(err) => return Err(err),
        }
    }
    Ok(pass.result)
}

fn other(ids: &[usize], i: usize) -> Option<usize> {
    match ids {
        &[u, v] if u == i => Some(v),
        &[u, v] if v == i => Some(u),
        _ => None,
    }
}

fn plan(
    e: &Engine,
    net: u32,
    pins: &[usize],
    pass: &mut Pass<'_>,
) -> Result<Option<Edit>, Failure> {
    let stop = pass.stop;
    let source = e.copper.net_generated_tracks(net);
    let n = source.len();
    e.work.charge_each(n as u64)?;
    if n < 3 {
        return Ok(None);
    }
    let vias = e.copper.net_generated_vias(net);
    let units = n as u64 * (8 + 4 * n.ilog2() as u64) + vias.len() as u64;
    if e.work.used().saturating_add(units) >= stop {
        return Ok(None);
    }
    e.work.charge_each(units)?;
    e.work.search_storage(
        n.saturating_mul(14)
            .saturating_add(pins.len())
            .saturating_add(vias.len()),
    )?;
    let mut touches = BTreeMap::<(usize, Point), Vec<usize>>::new();
    let mut proposed: Vec<Track> = Vec::with_capacity(n);
    for (i, &t) in source.iter().enumerate() {
        let layer = e
            .layer_index(&t.layer)
            .expect("generated track on a board layer");
        for p in [t.start, t.end] {
            touches.entry((layer, p)).or_default().push(i);
        }
        proposed.push(t.clone());
    }
    let mut used = vec![false; n];
    let mut edit = Edit {
        old: Vec::new(),
        new: Vec::new(),
    };
    'step: for (j, &mid) in source.iter().enumerate() {
        if e.work.used() >= stop {
            break;
        }
        if used[j] || mid.locked {
            continue;
        }
        let layer = e
            .layer_index(&mid.layer)
            .expect("generated track on a board layer");
        let (b, c) = (mid.start, mid.end);
        let Some(i) = other(&touches[&(layer, b)], j) else {
            continue;
        };
        let Some(k) = other(&touches[&(layer, c)], j) else {
            continue;
        };
        if i == k || used[i] || used[k] {
            continue;
        }
        let (u, v) = (source[i], source[k]);
        let (a, d) = (far(u, b).unwrap(), far(v, c).unwrap());
        let w = mid.width_nm;
        e.work.charge_each(16)?;
        if u.locked || v.locked || u.width_nm != w || v.width_nm != w {
            continue;
        }
        let Some(options) = cuts([a, b, c, d], w) else {
            continue;
        };
        if w != e.effective_rules.track_width_for(net, &mid.layer)? {
            continue;
        }
        'position: for (index, cut) in options.enumerate() {
            match (pass.placement, index) {
                (Placement::Centered(_) | Placement::Landings(_), 0) => (),
                (Placement::Centered(_), _) => {
                    // Reaching a second position means the center failed
                    // and there is a distinct way to place this diagonal.
                    pass.result.blocked_jog = true;
                    break;
                }
                (Placement::Shifted(_), 0) => continue,
                (Placement::Shifted(_) | Placement::Landings(_), _) => {
                    if e.work.used() >= stop {
                        break 'step;
                    }
                    e.work.charge_each(16)?;
                }
            }
            let Cut {
                enter: x,
                cross: p,
                exit: y,
            } = cut;
            let segment = |start, end| Track {
                start,
                end,
                ..mid.clone()
            };
            let diagonal = segment(x, y);
            if let Placement::Landings(near) = pass.placement {
                // Both retained shoulders acquire new track identities.
                // Check their entire lengths as well as the diagonal.
                if near(e, &segment(a, x))? || near(e, &diagonal)? || near(e, &segment(y, d))? {
                    continue;
                }
            }
            if !e.legal_edge_on(net, layer, x, y)?
                || !e.legal_edge_on(net, layer, a, x)?
                || !e.legal_edge_on(net, layer, y, d)?
            {
                continue;
            }
            if !crate::corners::parallel::clear(e, layer, [u, v], &diagonal)? {
                continue;
            }
            // Split the diagonal where it crosses the old center leg.
            // Check each removed corner against its original reference.
            let covered = |faces: &Boundaries| -> Result<bool, Failure> {
                Ok(faces.clear(e, layer, [x, b, p, p])? && faces.clear(e, layer, [p, c, y, y])?)
            };
            if let Placement::Centered(edges) | Placement::Shifted(edges) = pass.placement {
                if !covered(edges)? {
                    continue;
                }
            }
            // The unchanged portions extend to the original ends in their
            // original directions. The whole removed region and its replacement
            // must be free of taps, including contacts away from track centers.
            let changes = [segment(x, b), mid.clone(), segment(c, y), diagonal];
            let units = 6 * n as u64 + 4 * (pins.len() + vias.len()) as u64;
            if e.work.used().saturating_add(units) >= stop {
                break 'step;
            }
            e.work.charge_each(units)?;
            for (idx, t) in proposed.iter().enumerate() {
                if [i, j, k].contains(&idx) {
                    continue;
                }
                if t.layer != mid.layer {
                    if overlaid(&changes[3], t) {
                        continue 'position;
                    }
                } else if changes.iter().any(|leg| geometry::tracks_connect(t, leg)) {
                    continue 'position;
                }
            }
            for item in pins
                .iter()
                .map(|&z| Copper::Pad(&e.input.pads[z]))
                .chain(vias.iter().map(|&v| Copper::Via(v)))
            {
                for leg in &changes {
                    if item.native_contact(Copper::Track(leg), &e.layer_names, &e.work)? {
                        continue 'position;
                    }
                }
            }
            if matches!(pass.placement, Placement::Landings(_)) {
                // No other pass needs the opposite-face boundaries on a
                // two-layer board. Build them only after ruling out taps.
                let edges = match &pass.opposite {
                    Some(edges) => edges,
                    None => pass.opposite.insert(Boundaries::build(e)?),
                };
                if !covered(edges)? {
                    continue;
                }
            }
            for (idx, start, end) in [(i, a, x), (j, x, y), (k, y, d)] {
                used[idx] = true;
                proposed[idx].start = start;
                proposed[idx].end = end;
                edit.old.push(source[idx].clone());
                edit.new.push(PathEdge::Track {
                    start,
                    end,
                    layer: layer as u8,
                });
            }
            continue 'step;
        }
    }
    Ok((!edit.old.is_empty()).then_some(edit))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(points: [Point; 4], width: i64) -> Option<Cut> {
        cuts(points, width)?.next()
    }

    #[test]
    fn shifted_positions_are_distinct_and_leave_an_approach_on_both_sides() {
        assert_eq!(
            positions(12, 20, 38).collect::<Vec<_>>(),
            vec![16, 29, 18, 24]
        );
        assert_eq!(positions(1, 1, 2).count(), 0);
        for lo in 1..=20 {
            for mid in lo..=20 {
                for hi in mid..=20 {
                    let mut seen = BTreeSet::new();
                    for s in positions(lo, mid, hi) {
                        assert!(lo < s && s < hi && s != mid && seen.insert(s));
                    }
                }
            }
        }
    }

    #[test]
    fn diagonal_jog_preserves_both_tangents_in_all_orientations() {
        for axis in [0, 1] {
            for dx in [-1, 1] {
                for dy in [-1, 1] {
                    let p = |x: i64, y: i64| {
                        if axis == 0 {
                            [x * dx, y * dy]
                        } else {
                            [y * dy, x * dx]
                        }
                    };
                    let jog = [p(0, 0), p(18, 0), p(18, 16), p(40, 16)];
                    let options: Vec<_> = cuts(jog, 3).unwrap().collect();
                    assert_eq!(options.len(), 5);
                    for choice in options {
                        let span =
                            |a: Point, b: Point| (a[0] - b[0]).abs().max((a[1] - b[1]).abs());
                        let dist = span(jog[1], choice.cross);
                        assert_eq!(choice.enter, p(18 - dist, 0));
                        assert_eq!(choice.cross, p(18, dist));
                        assert_eq!(choice.exit, p(34 - dist, 16));
                        assert!(span(jog[0], choice.enter) >= 3 && span(choice.exit, jog[3]) >= 3);
                    }
                    let [a, b, c, d] = [p(0, 0), p(4, 0), p(4, 10), p(20, 10)];
                    let got = cut([a, b, c, d], 2).unwrap();
                    assert_eq!(
                        got,
                        Cut {
                            enter: p(2, 0),
                            cross: p(4, 2),
                            exit: p(12, 10)
                        }
                    );
                    let rev = cut([d, c, b, a], 2).unwrap();
                    assert_eq!(
                        rev,
                        Cut {
                            enter: got.exit,
                            cross: got.cross,
                            exit: got.enter
                        }
                    );
                    assert!(cut([a, b, c, p(13, 10)], 2).is_none());
                    assert!(cut([a, b, c, p(-10, 10)], 2).is_none());
                    assert!(cut([a, b, p(5, 10), d], 2).is_none());
                    assert!(cut([a, b, p(4, 1), p(20, 1)], 2).is_none());
                }
            }
        }
    }
}
