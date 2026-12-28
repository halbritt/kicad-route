//! Shorten two consecutive right turns while retaining both approaches.
use super::*;

#[derive(Clone, Copy, PartialEq, Debug)]
struct Cut {
    enter: Point,
    // A diagonal crosses the middle leg. A U-turn runs parallel to it.
    cross: Option<Point>,
    exit: Point,
}

#[derive(Clone, Copy)]
pub(super) enum Placement<'a> {
    Centered(&'a Boundaries),
    Shifted(&'a Boundaries),
    Landings(&'a dyn Fn(&Engine, &Track) -> Result<bool, Failure>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Turn {
    Jog,
    UTurn,
}

struct Pass<'a> {
    placement: Placement<'a>,
    stop: u64,
    opposite: &'a mut Option<Boundaries>,
    result: Sweep,
    turn: Turn,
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

// When A-B and C-D point the same way, crossing at
// distance s along B-C removes s at B and h-s at C. The added diagonal
// has length sqrt(2)*h and replaces exactly 2*h of axial copper.
fn cuts([a, b, c, d]: [Point; 4], width: i64) -> Option<(Turn, impl Iterator<Item = Cut>)> {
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
    if h < width || dir == 0 || last == 0 {
        return None;
    }
    // On a U, the two approaches extend to the same side. Slide
    // the returning segment inward, leaving at least a width at
    // either end. Try the full distance first, then smaller steps.
    let turn = if dir == last.signum() {
        Turn::Jog
    } else {
        Turn::UTurn
    };
    let (lo, center, hi) = if turn == Turn::UTurn {
        let extent = first.abs().min(last.abs()) - width;
        if extent < width || h <= width {
            return None;
        }
        (0, extent, extent)
    } else {
        let lo = (h - (last.abs() - width)).max(1);
        let hi = (first.abs() - width).min(h - 1);
        if lo > hi {
            return None;
        }
        (lo, (h / 2).clamp(lo, hi), hi)
    };
    Some((
        turn,
        std::iter::once(center)
            .chain(positions(lo, center, hi))
            .map(move |s| {
                let mut enter = b;
                let mut cross = b;
                let mut exit = c;
                enter[along] -= dir * s;
                if turn == Turn::UTurn {
                    exit[along] -= dir * s;
                    return Cut {
                        enter,
                        cross: None,
                        exit,
                    };
                }
                cross[across] += (c[across] - b[across]).signum() * s;
                exit[along] += dir * (h - s);
                Cut {
                    enter,
                    cross: Some(cross),
                    exit,
                }
            }),
    ))
}

pub(super) fn shorten(
    e: &mut Engine,
    pads: &BTreeMap<u32, Vec<usize>>,
    fixed: &BTreeSet<u32>,
    via_nets: &BTreeSet<u32>,
    placement: Placement<'_>,
) -> Result<Sweep, Failure> {
    // Make every diagonal placement before moving a U-turn. Otherwise
    // the first U-turn can consume a shared leg and keep two right angles.
    let reserve = e.work.remaining().div_ceil(4);
    // Both sweeps see the same accepted fill. Build the opposite-face
    // boundary index lazily and share it until this board is refilled.
    let mut opposite = None;
    let mut result = run(
        e,
        pads,
        fixed,
        via_nets,
        placement,
        Turn::Jog,
        &mut opposite,
    )?;
    if result.has_u_turn && matches!(placement, Placement::Landings(_)) {
        let allowance = e.work.remaining().saturating_sub(reserve);
        result.changed |=
            shorten_u_turns(e, pads, fixed, via_nets, placement, allowance, opposite)?;
    }
    Ok(result)
}

pub(super) fn shorten_u_turns(
    e: &mut Engine,
    pads: &BTreeMap<u32, Vec<usize>>,
    fixed: &BTreeSet<u32>,
    via_nets: &BTreeSet<u32>,
    placement: Placement<'_>,
    allowance: u64,
    mut opposite: Option<Boundaries>,
) -> Result<bool, Failure> {
    let trial = super::super::limited(e, allowance, |e| {
        run(
            e,
            pads,
            fixed,
            via_nets,
            placement,
            Turn::UTurn,
            &mut opposite,
        )
    });
    match trial {
        Ok(pass) => Ok(pass.changed),
        // The U-turn can need more intersections or index space.
        // Its transaction is gone. Keep all earlier diagonals.
        Err(err) if err.status == Status::AdmissionExceeded => Ok(false),
        Err(err) => Err(err),
    }
}

fn run(
    e: &mut Engine,
    pads: &BTreeMap<u32, Vec<usize>>,
    fixed: &BTreeSet<u32>,
    via_nets: &BTreeSet<u32>,
    placement: Placement<'_>,
    turn: Turn,
    opposite: &mut Option<Boundaries>,
) -> Result<Sweep, Failure> {
    // Reserve the last quarter of the first sweep for checking
    // all landings. The second sweep has its own hard limit.
    let left = e.work.remaining();
    let stop = e.work.used()
        + match placement {
            Placement::Landings(_) if turn == Turn::Jog => left - left.div_ceil(4),
            Placement::Landings(_) => left,
            _ => left / 4,
        };
    let mut pass = Pass {
        placement,
        stop,
        opposite,
        result: Sweep::default(),
        turn,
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
        let Some((turn, options)) = cuts([a, b, c, d], w) else {
            continue;
        };
        if turn != pass.turn {
            pass.result.has_u_turn |= turn == Turn::UTurn;
            continue;
        }
        if w != e.effective_rules.track_width_for(net, &mid.layer)? {
            continue;
        }
        'position: for (index, cut) in options.enumerate() {
            if index == 0 {
                if matches!(pass.placement, Placement::Shifted(_)) {
                    continue;
                }
            } else {
                if turn == Turn::Jog && matches!(pass.placement, Placement::Centered(_)) {
                    pass.result.blocked_jog = true;
                    break;
                }
                if e.work.used() >= stop {
                    break 'step;
                }
                e.work.charge_each(16)?;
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
            let link = segment(x, y);
            if let Placement::Landings(near) = pass.placement {
                // Both retained shoulders acquire new track identities.
                // Check their entire lengths as well as the new link.
                if near(e, &segment(a, x))? || near(e, &link)? || near(e, &segment(y, d))? {
                    continue;
                }
            }
            if !e.legal_edge_on(net, layer, x, y)?
                || !e.legal_edge_on(net, layer, a, x)?
                || !e.legal_edge_on(net, layer, y, d)?
            {
                continue;
            }
            if !crate::corners::parallel::clear(e, layer, [u, v], &link)? {
                continue;
            }
            // A diagonal crosses the old center leg. Split the check at
            // that point. A U-turn replaces the entire three-sided path.
            let covered = |faces: &Boundaries| -> Result<bool, Failure> {
                match p {
                    Some(p) => Ok(faces.clear(e, layer, [x, b, p, p])?
                        && faces.clear(e, layer, [p, c, y, y])?),
                    None => faces.shorter_u_turn(e, layer, [x, b, c, y]),
                }
            };
            if let Placement::Centered(edges) | Placement::Shifted(edges) = pass.placement {
                if !covered(edges)? {
                    continue;
                }
            }
            // The unchanged portions extend to the original ends in their
            // original directions. The whole removed region and its replacement
            // must be free of taps, including contacts away from track centers.
            let changes = [segment(x, b), mid.clone(), segment(c, y), link];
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
                // Only a move free of taps needs the reference check.
                let edges = match pass.opposite {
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
        cuts(points, width)?.1.next()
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
    fn return_leg_keeps_its_span_and_shortens_both_arms_equally() {
        for w in 1..=5 {
            for len in w..=17 {
                for h in [w, w + 1, 10 * w] {
                    for (dx, dy) in [(1, 1), (-1, 1), (1, -1), (-1, -1)] {
                        let [a, b, c, d] =
                            [[0, 0], [len * dx, 0], [len * dx, h * dy], [-dx, h * dy]];
                        let Some((Turn::UTurn, options)) = cuts([a, b, c, d], w) else {
                            assert!(h <= w || len < 2 * w);
                            continue;
                        };
                        assert!(h > w && len >= 2 * w);
                        let mut seen = BTreeSet::new();
                        let rev = cuts([d, c, b, a], w).unwrap().1.collect::<Vec<_>>();
                        for (i, cut) in options.enumerate() {
                            assert!(cut.cross.is_none() && seen.insert(cut.enter));
                            assert_eq!((cut.enter, cut.exit), (rev[i].exit, rev[i].enter));
                            let remaining = cut.enter[0] * dx;
                            assert!(remaining >= w && remaining < len);
                            assert_eq!(cut.enter, [remaining * dx, 0]);
                            assert_eq!(cut.exit, [remaining * dx, h * dy]);
                        }
                        assert_eq!(seen.len(), rev.len());
                        assert!(seen.contains(&[w * dx, 0]));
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
                    let (turn, options) = cuts(jog, 3).unwrap();
                    assert_eq!(turn, Turn::Jog);
                    let options: Vec<_> = options.collect();
                    assert_eq!(options.len(), 5);
                    for choice in options {
                        let span =
                            |a: Point, b: Point| (a[0] - b[0]).abs().max((a[1] - b[1]).abs());
                        let dist = span(jog[1], choice.cross.unwrap());
                        assert_eq!(choice.enter, p(18 - dist, 0));
                        assert_eq!(choice.cross, Some(p(18, dist)));
                        assert_eq!(choice.exit, p(34 - dist, 16));
                        assert!(span(jog[0], choice.enter) >= 3 && span(choice.exit, jog[3]) >= 3);
                    }
                    let [a, b, c, d] = [p(0, 0), p(4, 0), p(4, 10), p(20, 10)];
                    let got = cut([a, b, c, d], 2).unwrap();
                    assert_eq!(
                        got,
                        Cut {
                            enter: p(2, 0),
                            cross: Some(p(4, 2)),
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
                    // Opposite directions cannot take a diagonal. Both
                    // approaches can shrink by two without a new turn.
                    assert_eq!(
                        cut([a, b, c, p(-10, 10)], 2),
                        Some(Cut {
                            enter: p(2, 0),
                            cross: None,
                            exit: p(2, 10)
                        })
                    );
                    assert!(cut([a, b, c, p(1, 10)], 2).is_none());
                    assert!(cut([a, b, p(5, 10), d], 2).is_none());
                    assert!(cut([a, b, p(4, 1), p(20, 1)], 2).is_none());
                }
            }
        }
    }
}
