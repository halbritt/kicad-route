//! Identify neighboring exits on the same package face. If the adjacent
//! generated signals terminate at one remote footprint, reconsider them
//! together. Break ties with the geometry of both ends.
use super::*;

#[derive(Clone, Copy)]
struct Exit {
    target: u32,
    adjacent: u32,
    pad: Point,
    neighbor: Point,
    far: Point,
    gap: u128,
}
fn distance(a: Point, b: Point) -> u128 {
    [0, 1]
        .into_iter()
        .map(|k| u128::from(a[k].abs_diff(b[k])).pow(2))
        .sum()
}

pub(crate) struct Reorder {
    pub(crate) targets: [u32; 2],
    pub(crate) lift: [u32; 2],
}

pub(crate) fn adjacent(e: &Engine, targets: &BTreeMap<u32, usize>, used: &mut u64) -> R<Reorder> {
    let scope = Scope::new(e, targets)?;
    let pads = &e.input.pads;
    let count = pads.len()
        + e.copper.input().len()
        + e.copper.input_vias().len()
        + targets.len()
        + scope.eligible.len()
        + scope.solo.len();
    let log = 2 + u64::from(count.max(1).ilog2());
    e.work.search_storage(32 * count)?;
    e.work
        .charge(24 * count as u64 + pads.len() as u64 * 6 * log)?;
    let mut locations = BTreeMap::<u32, BTreeMap<Point, BTreeSet<Option<&str>>>>::new();
    let mut faces = BTreeMap::<(&str, &str), Vec<&Pad>>::new();
    for p in pads {
        let owner = p.footprint_ref.as_deref().filter(|v| !v.is_empty());
        locations
            .entry(p.net)
            .or_default()
            .entry(p.at)
            .or_default()
            .insert(owner);
        if let Some(owner) = owner {
            for layer in e.pad_layers(p) {
                e.work.charge(log)?;
                faces.entry((owner, layer)).or_default().push(p);
            }
        }
    }
    let mut material = BTreeMap::<u32, u64>::new();
    for t in e.copper.input() {
        if scope.eligible.contains(&t.net) {
            e.work.charge(16)?;
            *material.entry(t.net).or_default() += distance(t.start, t.end).isqrt() as u64;
        }
    }
    for v in e.copper.input_vias() {
        if scope.eligible.contains(&v.net) {
            e.work.charge(16)?;
            *material.entry(v.net).or_default() += v.diameter_nm as u64;
        }
    }
    let visit = |work, used: &mut u64| -> R<()> {
        if *used >= e.batch_max_expansions() {
            return Err(Failure::new(
                Status::BudgetExhausted,
                "exit search allowance exhausted",
            ));
        }
        e.work.charge(work)?;
        *used += 1;
        Ok(())
    };
    let mut offers = BTreeMap::<&str, Vec<Exit>>::new();
    let mut n = 0;
    for p in pads {
        let Some(owner) = p.footprint_ref.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let [face] = e.pad_layers(p) else { continue };
        if p.drill.is_some() || !targets.contains_key(&p.net) || !scope.solo.contains(&p.id) {
            continue;
        }
        let mut best = u128::MAX;
        let mut closest = Vec::new();
        for &pad in &faces[&(owner, face.as_str())] {
            visit(16, used)?;
            if p.at == pad.at {
                continue;
            }
            let gap = distance(p.at, pad.at);
            if gap < best {
                closest.clear();
                best = gap;
            }
            if gap == best {
                closest.push(pad);
            }
        }
        for pad in closest {
            e.work.charge(16 + 3 * log)?;
            let points = &locations[&pad.net];
            if material.get(&pad.net).copied().unwrap_or_default() == 0
                || points.len() != 2
                || points[&pad.at].len() != 1
            {
                continue;
            }
            let Some((&far, owners)) = points.iter().find(|(x, _)| **x != pad.at) else {
                continue;
            };
            let Some(&Some(remote)) = owners.first() else {
                continue;
            };
            if owners.len() != 1 || remote == owner {
                continue;
            }
            n += 1;
            e.work.search_storage(32 * (count + n))?;
            offers.entry(remote).or_default().push(Exit {
                target: p.net,
                adjacent: pad.net,
                pad: p.at,
                neighbor: pad.at,
                far,
                gap: best,
            });
        }
    }
    let mut best = None;
    let mut ambiguous = false;
    for row in offers.values() {
        for (j, &a) in row.iter().enumerate() {
            for &b in &row[..j] {
                visit(64 + 2 * log, used)?;
                if a.target == b.target
                    || a.adjacent == b.adjacent
                    || a.far == b.far
                    || a.pad == b.pad
                {
                    continue;
                }
                let ends = if a.pad < b.pad { [a, b] } else { [b, a] };
                let score = (
                    a.gap + b.gap,
                    distance(a.far, b.far),
                    distance(a.pad, b.pad),
                    material[&a.adjacent] + material[&b.adjacent],
                    ends.map(|v| (v.pad, v.neighbor, v.far)),
                );
                let targets = ends.map(|u| u.target);
                let lift = ends.map(|u| u.adjacent);
                match best {
                    Some((cost, x, y)) if cost == score => ambiguous |= x != targets || y != lift,
                    Some((cost, _, _)) if cost < score => (),
                    _ => {
                        best = Some((score, targets, lift));
                        ambiguous = false;
                    }
                }
            }
        }
    }
    let (_, targets, lift) = best
        .filter(|_| !ambiguous)
        .ok_or_else(|| miss("no unique adjacent signal pair"))?;
    Ok(Reorder { targets, lift })
}
