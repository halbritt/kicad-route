//! Seed adjacent surface-to-header routes before the ordinary maze search.
use super::{Copper, Engine, Failure, PathEdge, PlacedViaKey, Point, ViaKind};
use crate::diff_pair::octilinear_elbow_paths;
use crate::model::Status;
use crate::negotiate::{RouteUnitId, TrialBudget, UnitSpec};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy)]
struct Pair {
    net: u32,
    source: usize,
    target: usize,
    face: usize,
    axis: usize,
    start: Point,
    end: Point,
}

pub(crate) fn seed_ordered_banks(
    engine: &mut Engine,
    units: &[UnitSpec],
    batch_limit: u64,
    expanded: &mut u64,
) -> Result<(), Failure> {
    if engine.layer_count() != 2 {
        return Ok(());
    }
    let Some(share) = engine.surface_search_share.filter(|&share| share > 0) else {
        return Ok(());
    };
    let banks = ordered_banks(engine, units)?;
    let mut visited = BTreeSet::new();
    let mut budget = TrialBudget::fixed(batch_limit);
    for bank in banks {
        for pair in bank {
            engine.work.charge(1)?;
            if visited.contains(&pair.net) || engine.copper.has_generated_for_net(pair.net) {
                continue;
            }
            // Divide this join's allowance between its seed and a possible
            // maze search. Other joins retain their entire allowance.
            let stop = expanded.saturating_add(share / 2).min(batch_limit);
            if *expanded >= stop {
                return Ok(());
            }
            let source = &engine.input.pads[pair.source];
            let target = &engine.input.pads[pair.target];
            if !super::allowed_track_layers(engine, pair.net)?[pair.face]
                || !crate::geometry::point_in_pad(pair.start, source)
                || !crate::geometry::point_in_pad(pair.end, target)
            {
                continue;
            }
            let groups = engine.components(pair.net)?;
            let contains = |group: &[Copper<'_>], pad: &_| {
                group
                    .iter()
                    .any(|item| matches!(item, Copper::Pad(p) if std::ptr::eq(*p, pad)))
            };
            engine
                .work
                .charge(groups.iter().map(|group| 2 * group.len() as u64).sum())?;
            if groups
                .iter()
                .any(|group| contains(group, source) && contains(group, target))
            {
                continue;
            }
            visited.insert(pair.net);
            seed_pair(engine, pair, &mut budget, expanded, stop)?;
        }
    }

    Ok(())
}

fn ordered_banks(engine: &Engine, units: &[UnitSpec]) -> Result<Vec<Vec<Pair>>, Failure> {
    // This is a speculative census. Bound the pads, map entries and
    // Cartesian products before allocation, leaving the ordinary router
    // its storage and work when a board has no useful bank.
    let pads = engine.input.pads.len();
    let census_entries = units.len().saturating_add(pads.saturating_mul(2));
    let free_entries = engine
        .limits()
        .max_search_entries
        .saturating_sub(census_entries);
    let mut comparisons = pads.min(free_entries / 6);
    let sort_work = 1 + comparisons.max(1).ilog2() as u64;
    let estimate =
        (units.len() + pads) as u64 + (comparisons as u64).saturating_mul(1 + 6 * sort_work);
    if comparisons < 3 || estimate > engine.work.remaining() {
        return Ok(Vec::new());
    }
    engine.work.charge(units.len() as u64)?;
    let active: BTreeSet<_> = units
        .iter()
        .filter_map(|u| match u.id {
            RouteUnitId::SingleNet(n) if u.rippable_by_single => Some(n),
            _ => None,
        })
        .collect();
    let stack = engine.all_layers_slice();
    let mut surface = BTreeMap::<u32, Vec<(usize, usize)>>::new();
    let mut holes = BTreeMap::<u32, Vec<usize>>::new();
    for (i, pad) in engine.input.pads.iter().enumerate() {
        engine.work.charge(1)?;
        if !active.contains(&pad.net) || pad.footprint_ref.as_deref().is_none_or(str::is_empty) {
            continue;
        }
        let mask = Copper::Pad(pad).layer_mask(stack);
        if pad.drill.is_none() && mask.is_power_of_two() {
            surface
                .entry(pad.net)
                .or_default()
                .push((i, mask.trailing_zeros() as usize));
        } else if pad.drill.is_some() && mask == 3 {
            holes.entry(pad.net).or_default().push(i);
        }
    }
    let mut rows = BTreeMap::<(&str, &str, usize, usize, i64, i64), Vec<Pair>>::new();
    for (net, sources) in surface {
        let Some(targets) = holes.get(&net) else {
            continue;
        };
        // A supply net can have many pads of both kinds without defining
        // an ordered bank. Consider the entire product or skip this net.
        let pairs = sources.len().saturating_mul(targets.len());
        if pairs > comparisons {
            continue;
        }
        comparisons -= pairs;
        for (source, face) in sources {
            let p = &engine.input.pads[source];
            let start = p.copper_center();
            for &target in targets {
                engine.work.charge(1)?;
                let q = &engine.input.pads[target];
                if p.footprint_ref == q.footprint_ref {
                    continue;
                }
                let end = q.copper_center();
                for axis in 0..2 {
                    if start[axis] == end[axis] {
                        continue;
                    }
                    let key = (
                        p.footprint_ref.as_deref().unwrap(),
                        q.footprint_ref.as_deref().unwrap(),
                        face,
                        axis,
                        start[axis],
                        end[axis],
                    );
                    rows.entry(key).or_default().push(Pair {
                        net,
                        source,
                        target,
                        face,
                        axis,
                        start,
                        end,
                    });
                }
            }
        }
    }
    let mut banks = Vec::new();
    for (_, mut row) in rows {
        engine
            .work
            .charge((row.len() as u64) * (1 + 2 * row.len().max(1).ilog2() as u64))?;
        if row.len() < 3 {
            continue;
        }
        let along = 1 - row[0].axis;
        row.sort_by_key(|p| p.start[along]);
        let mut frequency = BTreeMap::new();
        for p in &row {
            *frequency.entry(p.net).or_insert(0usize) += 1;
        }
        row.retain(|p| frequency[&p.net] == 1);
        if row.len() < 3
            || row.windows(2).any(|p| {
                p[0].start[along] >= p[1].start[along] || p[0].end[along] >= p[1].end[along]
            })
        {
            continue;
        }
        if engine.strategy().bank_skew_first {
            row.sort_by_key(|p| std::cmp::Reverse(p.start[along].abs_diff(p.end[along])));
        } else {
            row.sort_by_key(|p| p.start[along].abs_diff(p.end[along]));
        }
        banks.push(row);
    }
    engine
        .work
        .charge((banks.len() as u64) * (1 + banks.len().max(1).ilog2() as u64))?;
    banks.sort_by_key(|b| std::cmp::Reverse(b.len()));
    Ok(banks)
}

fn segments(layer: usize, points: &[Point]) -> impl Iterator<Item = PathEdge> + '_ {
    points
        .windows(2)
        .filter(|p| p[0] != p[1])
        .map(move |p| PathEdge::Track {
            layer: layer as u8,
            start: p[0],
            end: p[1],
        })
}

fn via(at: Point) -> PlacedViaKey {
    PlacedViaKey {
        at,
        start_layer: 0,
        end_layer: 1,
        kind: 0,
    }
}

fn elbows(a: Point, b: Point) -> impl Iterator<Item = Vec<Point>> {
    octilinear_elbow_paths(a, b)
        .into_iter()
        .chain([vec![a, [a[0], b[1]], b], vec![a, [b[0], a[1]], b]])
}

struct Probes<'a, 'b> {
    budget: &'a mut TrialBudget<'b>,
    expanded: &'a mut u64,
    stop: u64,
}

impl Probes<'_, '_> {
    fn exhausted(&self) -> bool {
        *self.expanded >= self.stop
    }

    fn next(&mut self, engine: &Engine) -> Result<bool, Failure> {
        if self.exhausted() {
            return Ok(false);
        }
        self.budget
            .check_before_expand(engine, *self.expanded, None)?;
        *self.expanded += 1;
        Ok(true)
    }

    fn insert(
        &mut self,
        engine: &mut Engine,
        net: u32,
        edges: Vec<PathEdge>,
    ) -> Result<bool, Failure> {
        if !self.next(engine)? {
            return Ok(false);
        }
        match engine.insert_edges(net, edges) {
            Ok(()) => Ok(true),
            Err(e) if e.status == Status::Unroutable => Ok(false),
            Err(e) => Err(e),
        }
    }
}

fn seed_pair(
    engine: &mut Engine,
    pair: Pair,
    budget: &mut TrialBudget<'_>,
    expanded: &mut u64,
    stop: u64,
) -> Result<(), Failure> {
    let mut probes = Probes {
        budget,
        expanded,
        stop,
    };
    let Pair {
        net,
        face,
        axis,
        start,
        end,
        ..
    } = pair;

    let src = engine.input.pads[pair.source].copper_bounds();

    let side = (end[axis] - start[axis]).signum();
    for route in elbows(start, end) {
        if probes.insert(engine, net, segments(face, &route).collect())? {
            return Ok(());
        }
    }
    if !super::allowed_track_layers(engine, net)?[1 - face] {
        return Ok(());
    }
    let stack = engine.all_layers_slice();
    if engine.effective_rules.disallow_via_on(net, stack)
        || !engine.layer_policy.via_allowed(net, 0, 1)
    {
        return Ok(());
    }
    let via_size = match engine.effective_rules.via_dims_for(net, false, stack) {
        Ok((diameter, _)) => diameter,
        Err(e) if e.status == Status::Unroutable => return Ok(()),
        Err(e) => return Err(e),
    };
    let width = engine
        .effective_rules
        .track_width_for(net, engine.layer_name(face))?;
    let clearance = engine.effective_rules.net(net).clearance_nm;
    let gap = (via_size + 1) / 2 + clearance + 1;
    let spacing = width + clearance;
    let along = 1 - axis;
    let direction = (end[axis] - start[axis]).signum();
    let (lo, hi) = engine.input.pads[pair.target].copper_bounds();
    let edge = if direction > 0 { lo[axis] } else { hi[axis] };
    let far_edge = if direction > 0 { hi[axis] } else { lo[axis] };
    let inner = edge - direction * gap;
    let outer = far_edge + direction * gap;
    let extended = engine.strategy().extended_bank_escape;
    let span = (inner - start[axis]) * direction;
    if span <= 0 {
        return Ok(());
    }
    let pitch = engine.input.rules.grid_nm;
    let stride = spacing.max(pitch);

    {
        // Fan from the pad's clear normal on the back layer. The inboard side
        // can remain accessible when passives block the header-facing side.
        let extent = (end[axis] - start[axis]).abs();
        for i in 0..=extent / stride {
            for sign in [1, -1] {
                let mut v = start;
                let edge = if side * sign > 0 {
                    src.1[axis]
                } else {
                    src.0[axis]
                };
                v[axis] = edge + side * sign * (gap + stride * i);
                if !probes.next(engine)? {
                    return Ok(());
                }
                if !engine.legal_edge_on(net, face, start, v)?
                    || engine
                        .legal_via(net, v, 0, 1, ViaKind::Through, &[])?
                        .is_none()
                {
                    continue;
                }
                let tails = vec![vec![v, end]];

                for tail in tails.into_iter().chain(elbows(v, end)) {
                    let edges = segments(face, &[start, v])
                        .chain([PathEdge::Via(via(v))])
                        .chain(segments(1 - face, &tail))
                        .collect();
                    if probes.insert(engine, net, edges)? {
                        return Ok(());
                    }
                }
            }
        }
    }
    let mut launches = Vec::new();
    for delta in (0..=span).step_by(stride as usize) {
        if !probes.next(engine)? {
            return Ok(());
        }
        engine.work.charge(1)?;
        let mut at = start;
        at[axis] = inner - direction * delta;
        if engine.legal_edge_on(net, face, start, at)?
            && engine
                .legal_via(net, at, 0, 1, ViaKind::Through, &[])?
                .is_some()
        {
            if launches.len() == engine.limits().max_search_entries {
                return Ok(());
            }
            launches.push(at);
            for tail in elbows(at, end) {
                let edges = segments(face, &[start, at])
                    .chain([PathEdge::Via(via(at))])
                    .chain(segments(1 - face, &tail))
                    .collect();
                if probes.insert(engine, net, edges)? {
                    return Ok(());
                }
            }
        }
    }
    if launches.is_empty() {
        return Ok(());
    }
    let towards = (end[along] - start[along]).signum();
    let mut return_rows = BTreeSet::from([end[along]]);
    let mut channels = BTreeSet::from([inner]);
    let low = start[along].min(end[along]);
    let high = start[along].max(end[along]);
    let cross_low = start[axis].min(end[axis]);
    let cross_high = start[axis].max(end[axis]);
    for pad in &engine.input.pads {
        engine.work.charge(1)?;
        if pad.net == net
            || Copper::Pad(pad).layer_mask(engine.all_layers_slice()) & (1 << face) == 0
        {
            continue;
        }
        let (a, b) = pad.copper_bounds();
        if b[along] + gap < low
            || a[along] - gap > high
            || b[axis] + gap < cross_low
            || a[axis] - gap > cross_high
        {
            continue;
        }
        if launches.len() + return_rows.len() + channels.len() + 4
            > engine.limits().max_search_entries
        {
            return Ok(());
        }
        return_rows.extend(
            [a[along] - gap, b[along] + gap]
                .into_iter()
                .filter(|&v| low <= v && v <= high),
        );
        let margin = (width + 1) / 2 + clearance + 1;
        channels.extend(
            [a[axis] - margin, b[axis] + margin]
                .into_iter()
                .filter(|&v| cross_low <= v && v <= cross_high),
        );
    }
    let mut rows: Vec<_> = return_rows.into_iter().collect();
    rows.sort_by_key(|&y| end[along].abs_diff(y));
    if extended {
        for &launch in &launches {
            for &row in &rows {
                if probes.exhausted() {
                    return Ok(());
                }
                engine.work.charge(1)?;
                if row == launch[along] || (row - launch[along]).signum() != towards {
                    continue;
                }
                let mid = if axis == 0 {
                    [launch[0], row]
                } else {
                    [row, launch[1]]
                };
                for tail in elbows(mid, end) {
                    let edges = segments(face, &[start, launch])
                        .chain([PathEdge::Via(via(launch))])
                        .chain(segments(1 - face, &[launch, mid]))
                        .chain(segments(1 - face, &tail))
                        .collect();
                    if probes.insert(engine, net, edges)? {
                        return Ok(());
                    }
                }
            }
        }
    }
    for launch in launches {
        for &row in &rows {
            engine.work.charge(1)?;
            if (row - launch[along]).signum() != towards {
                continue;
            }
            let cross_choices: &[i64] = if extended {
                &[inner, outer, launch[axis]]
            } else {
                &[inner, launch[axis]]
            };
            for &cross in cross_choices {
                if !probes.next(engine)? {
                    return Ok(());
                }
                let mut at = launch;
                at[axis] = cross;
                at[along] = row;
                if at == launch
                    || engine
                        .legal_via(net, at, 0, 1, ViaKind::Through, &[via(launch)])?
                        .is_none()
                {
                    continue;
                }
                for bridge in elbows(launch, at) {
                    if extended {
                        for finish in elbows(at, end) {
                            if probes.exhausted() {
                                return Ok(());
                            }
                            let edges = segments(face, &[start, launch])
                                .chain([PathEdge::Via(via(launch))])
                                .chain(segments(1 - face, &bridge))
                                .chain([PathEdge::Via(via(at))])
                                .chain(segments(face, &finish))
                                .collect();
                            if probes.insert(engine, net, edges)? {
                                return Ok(());
                            }
                        }
                    }
                    for channel in &channels {
                        if probes.exhausted() {
                            return Ok(());
                        }
                        let mut entry = at;
                        let mut exit = end;
                        entry[axis] = *channel;
                        exit[axis] = *channel;
                        let edges = segments(face, &[start, launch])
                            .chain([PathEdge::Via(via(launch))])
                            .chain(segments(1 - face, &bridge))
                            .chain([PathEdge::Via(via(at))])
                            .chain(segments(face, &[at, entry, exit, end]))
                            .collect();
                        if probes.insert(engine, net, edges)? {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DrillShape, Input, Net};
    use crate::negotiate::{RouteUnitAdapter, SingleEndedAdapter};

    fn bank_input() -> Input {
        let mut input: Input = serde_json::from_str(include_str!(
            "../../tests/fixtures/multiterminal-native-two-nets.json"
        ))
        .unwrap();
        let template = input.pads[0].clone();
        input.layers = vec!["F.Cu".into(), "B.Cu".into()];
        input.pads.clear();
        input.tracks.clear();
        input.nets.truncate(1);
        for net in 1..=4 {
            input.nets.push(Net {
                id: net,
                name: format!("N{net}"),
            });
            for (i, reference) in ["U1", "J1"].into_iter().enumerate() {
                let mut pad = template.clone();
                pad.id = format!("20000000-0000-4000-8000-{:012x}", net as usize * 2 + i);
                pad.net = net;
                pad.footprint_ref = Some(reference.into());
                pad.at = [
                    5_000_000 + 22_000_000 * i as i64,
                    3_000_000 * i64::from(net),
                ];
                pad.layers = input.layers[..=i].to_vec();
                if i == 1 {
                    pad.drill = Some(DrillShape::Circle {
                        diameter_nm: 400_000,
                    });
                }
                input.pads.push(pad);
            }
        }
        input
    }

    #[test]
    fn a_large_mixed_pad_net_does_not_consume_the_optional_census() {
        let mut input = bank_input();
        // Net 1 contributes 64 pairs, more than the complete optional
        // census can hold. The separate three-net bank still qualifies.
        for n in 0..14 {
            let mut pad = input.pads[n % 2].clone();
            pad.id = format!("21000000-0000-4000-8000-{n:012x}");
            pad.at[1] += 10_000 * n as i64 + 1;
            input.pads.push(pad);
        }
        input.limits.max_search_entries = 100;
        let engine = Engine::new(input).unwrap();
        let units = SingleEndedAdapter::all().units(&engine).unwrap();
        let banks = ordered_banks(&engine, &units).unwrap();
        assert_eq!(banks.len(), 1);
        assert_eq!(
            banks[0].iter().map(|p| p.net).collect::<Vec<_>>(),
            [2, 3, 4]
        );
    }

    #[test]
    fn active_bank_seeds_use_the_shared_counter_and_roll_back_on_cancel() {
        use crate::{budget::RouteControl, TransactionError};
        use std::cell::Cell;
        use std::time::{Duration, Instant};

        thread_local! { static CANCEL: Cell<bool> = const { Cell::new(false) }; }
        let control = RouteControl {
            deadline: Instant::now() + Duration::from_secs(30),
            cancelled: || CANCEL.with(Cell::get),
        };
        let mut engine = Engine::new_with_control(bank_input(), Some(control)).unwrap();
        let adapter = SingleEndedAdapter::new(BTreeSet::from([4]), None);
        let mut expanded = 17;
        let result = engine.transaction(|tx| {
            tx.engine.surface_search_share = Some(10);
            let units = adapter.units(tx.engine)?;
            seed_ordered_banks(tx.engine, &units, 100, &mut expanded)?;
            assert_eq!(expanded, 20);
            for n in 1..=3 {
                assert_eq!(tx.engine.components(n)?.len(), 1);
            }
            assert!(!tx.engine.copper.has_generated_for_net(4));

            CANCEL.with(|flag| flag.set(true));
            tx.engine.work.charge(10_000)
        });
        CANCEL.with(|flag| flag.set(false));
        assert!(
            matches!(result, Err(TransactionError::Operation(e)) if e.status == Status::Cancelled)
        );
        assert_eq!(engine.copper.generated_item_count(), 0);
        for n in 1..=4 {
            assert_eq!(engine.components(n).unwrap().len(), 2);
        }
    }
}
