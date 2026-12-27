//! Bridge overlapping pours, then use clear corridors between islands.
//! Physical IDs record the earlier membership of each group. Each insertion
//! must join its source and preserve every connection made up to that point.
use super::*;

pub(crate) fn plane(e: &mut Engine, net: u32, expanded: &mut u64, fine: bool) -> R<(usize, usize)> {
    let (before, overlaps) =
        crate::search::sampled_connections::drill_grid::bridge_islands(e, net, expanded)?;
    let remaining = connect(
        e,
        net,
        expanded,
        overlaps,
        if fine { Pitch::Fine } else { Pitch::Wide },
    )?;
    if remaining >= before {
        return Err(miss("no plane progress"));
    }
    Ok((before, remaining))
}
fn object_key<'a>(o: Copper<'a>) -> Option<&'a str> {
    Some(match o {
        Copper::ZoneFill { .. } => return None,
        Copper::Pad(p) => &p.id,
        Copper::Track(p) => &p.id,
        Copper::Graphic(p) => &p.id,
        Copper::Via(p) => &p.id,
    })
}

/// An interval search can stop with only the end cap touching a surface
/// pad. A direct connection inside the pad is a more robust landing. Keep
/// both routes until exact insertion and a new component census succeed.
fn interior_landings(
    e: &Engine,
    net: u32,
    widths: [i64; 2],
    path: &[PathEdge],
    held: usize,
) -> R<Option<Vec<PathEdge>>> {
    if path.is_empty() {
        return Ok(None);
    }
    let mut proposal: Option<Vec<PathEdge>> = None;
    for first in [true, false] {
        let index = if first { 0 } else { path.len() - 1 };
        let PathEdge::Track { start, end, layer } = path[index] else {
            continue;
        };
        let point = if first { start } else { end };
        let width = widths[layer as usize];
        let mut center = None;
        e.work.charge(e.input.pads.len() as u64)?;
        for pad in &e.input.pads {
            if pad.net != net || pad.drill.is_some() {
                continue;
            }
            let item = Copper::Pad(pad);
            if item.layer_mask(e.all_layers_slice()) & (1 << layer) == 0 {
                continue;
            }
            e.work.charge(4 + 3 * item.primitive_count())?;
            let (lo, hi) = pad.copper_bounds();
            let r = (width + 1) / 2;
            if (0..2).any(|i| point[i] < lo[i] - r || point[i] > hi[i] + r)
                || !geometry::track_near_pad(point, point, width, 0, pad, false)
            {
                continue;
            }
            if center.is_some() || geometry::point_in_pad(point, pad) {
                center = None;
                break;
            }
            let at = pad.copper_center();
            if geometry::point_in_pad(at, pad) {
                center = Some(at);
            }
        }
        if let Some(at) = center {
            if proposal.is_none() {
                e.work.search_storage(held + 2 * path.len())?;
                e.work.charge(path.len() as u64)?;
            }
            let edits = proposal.get_or_insert_with(|| path.to_vec());
            if let PathEdge::Track { start, end, .. } = &mut edits[index] {
                if first {
                    *start = at;
                } else {
                    *end = at;
                }
                if start == end {
                    return Ok(None);
                }
            }
        }
    }
    Ok(proposal)
}

#[test]
fn prefer_a_pad_interior_to_an_end_cap_on_the_boundary() {
    let bytes = include_bytes!("../../tests/fixtures/multiterminal-native-two-nets.json");
    let q: Input = serde_json::from_slice(bytes).unwrap();
    let pad = q.pads[0].at;
    let e = Engine::new(q).unwrap();
    let at = |dx| [pad[0] + dx, pad[1]];
    let plan = |net, a, b| {
        interior_landings(
            &e,
            net,
            [250_000; 2],
            &[PathEdge::Track {
                start: at(a),
                end: at(b),
                layer: 0,
            }],
            0,
        )
        .unwrap()
    };
    let reach = plan(1, 500_000, 2_000_000).unwrap();
    assert!(
        matches!(reach[0], PathEdge::Track{ start, end, .. } if start==pad && end==at(2_000_000))
    );
    let back = plan(1, 2_000_000, 540_000).unwrap();
    assert!(
        matches!(back[0], PathEdge::Track{ start, end, .. } if end==pad && start==at(2_000_000))
    );
    assert!(plan(2, 500_000, 2_000_000).is_none());
    assert!(plan(1, 450_000, 2_000_000).is_none());
    assert!(plan(1, 650_000, 2_000_000).is_none());
}

struct Membership {
    ids: std::collections::BTreeMap<String, usize>,
    roots: Vec<usize>,
    count: usize,
}
impl Membership {
    fn new(e: &Engine, groups: &[Vec<Copper<'_>>]) -> R<Self> {
        let mut ids = std::collections::BTreeMap::new();
        let total = groups.iter().map(Vec::len).sum::<usize>();
        e.work.search_storage(total * 4 + groups.len() * 6)?;
        e.work
            .charge((total + groups.len()) as u64 * (8 + u64::from(total.max(1).ilog2())))?;
        for (r, g) in groups.iter().enumerate() {
            let old = ids.len();
            for key in g.iter().copied().filter_map(object_key) {
                if ids.insert(key.to_string(), r).is_some() {
                    return Err(miss("repeated object key"));
                }
            }
            if old == ids.len() {
                return Err(miss("component without physical objects"));
            }
        }
        Ok(Self {
            ids,
            roots: (0..groups.len()).collect(),
            count: groups.len(),
        })
    }
    fn next(&self, e: &Engine, groups: &[Vec<Copper<'_>>]) -> R<Vec<usize>> {
        let mut parent = vec![NONE; self.count];
        let total = groups.iter().map(Vec::len).sum::<usize>();
        e.work.charge(
            (total + 3 * self.roots.len()) as u64 * (6 + u64::from(self.ids.len().max(1).ilog2())),
        )?;
        let mut seen = 0;
        for (j, g) in groups.iter().enumerate() {
            let mut found = false;
            for k in g.iter().copied().filter_map(object_key) {
                let Some(&seed) = self.ids.get(k) else {
                    continue;
                };
                let old = self.roots[seed];
                if parent[old] != NONE && parent[old] != j {
                    return Err(miss("lost old connectivity"));
                }
                parent[old] = j;
                seen += 1;
                found = true;
            }
            if !found {
                return Err(miss("isolated added copper"));
            }
        }
        if seen != self.ids.len() || parent.contains(&NONE) {
            return Err(miss("missing contact"));
        }
        Ok(self.roots.iter().map(|&s| parent[s]).collect())
    }
}

/// Each refinement halves the pitch. Via access checks both faces
/// at once and may have a much narrower opening than either track.
enum Pitch {
    Wide,
    Fine,
    ViaAccess,
}

/// On an otherwise finished signal draft, the remaining plane may
/// depend on a short via transition. Give one portfolio strategy a
/// finer search on the actual filled copper. We insert connections only.
/// The draft, including any locked zone outlines, stays immutable.
pub(crate) fn join_draft(e: &mut Engine, expanded: &mut u64) -> R<()> {
    let Some(zone) = e.input.zones.first() else {
        return Ok(());
    };
    let net = zone.net;
    e.work.charge(e.input.zones.len() as u64)?;
    if !plain_two_layer(&e.input)
        || net == 0
        || !e.input.zones.iter().all(|z| z.net == net && z.refillable)
    {
        return Ok(());
    }
    let count = e.components(net)?.len();
    connect(e, net, expanded, count, Pitch::ViaAccess)?;
    Ok(())
}

fn connect(
    e: &mut Engine,
    net: u32,
    expanded: &mut u64,
    initial: usize,
    resolution: Pitch,
) -> R<usize> {
    let div = match resolution {
        Pitch::Wide => 3,
        Pitch::Fine => 6,
        Pitch::ViaAccess => 12,
    };
    if initial < 2 {
        return Ok(initial);
    }
    if e.layer_count() != 2 || *expanded >= e.remaining_max_expansions {
        return Err(miss("no remaining plane search"));
    }
    let w = [
        e.effective_rules
            .track_width_for(net, &e.all_layers_slice()[0])?,
        e.effective_rules
            .track_width_for(net, &e.all_layers_slice()[1])?,
    ];
    let pitch = ((w[0].min(w[1]) + e.effective_rules.net(net).clearance_nm + 2 * div - 1)
        / (2 * div))
        .max(1)
        * 2;
    let groups = e.components(net)?;
    if groups.len() != initial {
        return Err(miss("plane contacts changed"));
    }
    let mut merged = Membership::new(e, &groups)?;
    let held = 4 * merged.ids.len() + 16 * initial;
    let mut cache = Atlas::plane(matches!(resolution, Pitch::Wide));
    let mut g = Graph::build(e, net, pitch, &groups, w, &mut cache, held)?;
    drop(groups);
    let seeds = g.points.iter().map(Vec::len).sum::<usize>();
    g.storage += 2 * seeds;
    e.work.search_storage(g.storage)?;
    e.work
        .charge(2 * seeds as u64 + initial as u64 * (6 + u64::from(initial.ilog2())))?;
    let mut order = (0..initial).collect::<Vec<_>>();
    order.sort_unstable_by_key(|&i| (g.points[i].len(), i));
    let anchor = order.pop().ok_or_else(|| miss("missing plane contacts"))?;
    let mut attempted = vec![false; initial];
    for (i, &src) in order.iter().enumerate() {
        if merged.count < 2 {
            return Ok(merged.count);
        }
        let root = merged.roots[src];
        if root == merged.roots[anchor] || attempted[src] {
            continue;
        }
        let remain = e.remaining_max_expansions.saturating_sub(*expanded);
        if remain == 0 {
            return Err(Failure::new(
                Status::BudgetExhausted,
                "all plane states spent",
            ));
        }
        let share = remain.div_ceil((order.len() - i) as u64);
        let stop = *expanded + share;
        e.work.charge(2 * (seeds + initial) as u64)?;
        g.starts[0].clear();
        g.starts[1].clear();
        for (j, p) in g.points.iter().enumerate() {
            let same = merged.roots[j] == root;
            if same {
                attempted[j] = true
            }
            g.starts[usize::from(!same)].extend_from_slice(p);
        }
        let mut join = || -> R<(usize, Vec<usize>)> {
            let path = g.walk(e, expanded, stop, false)?;
            let edges = g.extract(e, &path)?;
            let relaxed = !matches!(resolution, Pitch::Wide);
            let reserve = if relaxed {
                g.storage + 10 * path.steps.len() + edges.len() + 16
            } else {
                g.storage
            };
            let axis = if relaxed {
                Some(g.orthogonal(e, &path, edges.len())?)
            } else {
                None
            };
            drop(path);
            if edges.is_empty() {
                return Err(miss("empty path"));
            }
            let anchored = interior_landings(e, net, w, &edges, reserve)?;
            let reserve = reserve + if anchored.is_some() { edges.len() } else { 0 };
            let mut proposal = |edges: Vec<PathEdge>| {
                e.operation(|tx| {
                    let e = &mut *tx.engine;
                    e.insert_edges(net, edges)?;
                    let next = e.update_groups(net, Some(reserve + 2 * merged.roots.len()))?;
                    if next.len() >= merged.count {
                        return Err(miss("still disconnected"));
                    }
                    e.work.search_storage(
                        g.storage
                            + next.iter().map(Vec::len).sum::<usize>()
                            + 2 * merged.roots.len(),
                    )?;
                    let owners = merged.next(e, &next)?;
                    if !(0..initial).any(|k| merged.roots[k] != root && owners[k] == owners[src]) {
                        return Err(miss("not joined to source"));
                    }
                    Ok((next.len(), owners))
                })
            };
            if let Some(candidate) = anchored {
                match proposal(candidate) {
                    Err(f) if f.status == Status::Unroutable => (),
                    other => return other,
                }
            }
            match (proposal(edges), axis) {
                (Err(f), Some(orthogonal)) if f.status == Status::Unroutable => {
                    proposal(orthogonal)
                }
                (result, _) => result,
            }
        };
        match join() {
            Ok((n, labels)) => {
                merged.count = n;
                merged.roots = labels;
            }
            Err(f) if matches!(f.status, Status::BudgetExhausted | Status::Unroutable) => (),
            Err(f) => return Err(f),
        }
    }
    Ok(merged.count)
}

pub(crate) fn trapped(
    e: &Engine,
    net: u32,
    groups: &[Vec<Copper<'_>>],
    held: usize,
) -> R<Vec<bool>> {
    let div = 6;
    let w = [
        e.effective_rules
            .track_width_for(net, &e.all_layers_slice()[0])?,
        e.effective_rules
            .track_width_for(net, &e.all_layers_slice()[1])?,
    ];
    let pitch = ((w[0].min(w[1]) + e.effective_rules.net(net).clearance_nm + 2 * div - 1)
        / (2 * div))
        .max(1)
        * 2;
    let mut cache = Atlas::plane(true);
    let g = Graph::build(e, net, pitch, groups, w, &mut cache, held)?;
    let size = g.next.len();
    e.work
        .search_storage(g.storage + 4 * size + 3 * groups.len())?;
    e.work.charge((size * 4 + groups.len() * 2) as u64)?;
    let mut regions = vec![NONE; size];
    let mut queue = Vec::new();
    for first in 0..size {
        if regions[first] != NONE {
            continue;
        }
        regions[first] = first;
        queue.push(first);
        while let Some(u) = queue.pop() {
            e.work.charge(1 + 3 * g.next[u].len() as u64)?;
            for d in &g.next[u] {
                let v = g.strips[d.to].cell;
                if regions[v] == NONE {
                    regions[v] = first;
                    queue.push(v)
                }
            }
        }
    }
    let mut owner = vec![NONE; size];
    let mut closed = vec![true; groups.len()];
    for (i, candidates) in g.points.iter().enumerate() {
        e.work.charge(1 + 4 * candidates.len() as u64)?;
        for &(strip, _) in candidates {
            let k = regions[g.strips[strip].cell];
            let j = owner[k];
            if j == NONE {
                owner[k] = i
            } else if j != i {
                closed[i] = false;
                closed[j] = false
            }
        }
    }
    Ok(closed)
}
