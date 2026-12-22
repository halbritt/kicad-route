//! Repair adjacent copper pours by moving generated copper at a measured clearance boundary.

use super::{
    neck::Window,
    neck_search::{Limit, Map, Meter},
    paired_exit::conflict,
    rail::{id, make_id, net, paint},
    *,
};
use crate::{
    budget::WorkBudget,
    components::{self, Copper},
    geometry as g,
    model::{OutlinePolygon, Point, Track, Via, ViaKind},
};
type Bounds = (Point, Point);
fn ring_box(r: &[Point]) -> Bounds {
    (
        std::array::from_fn(|i| r.iter().map(|p| p[i]).min().unwrap_or(0)),
        std::array::from_fn(|i| r.iter().map(|p| p[i]).max().unwrap_or(0)),
    )
}
fn seg_box(a: Point, b: Point) -> Bounds {
    (
        std::array::from_fn(|i| a[i].min(b[i])),
        std::array::from_fn(|i| a[i].max(b[i])),
    )
}
fn close((a, b): Bounds, (c, d): Bounds, r: i64) -> bool {
    (0..2).all(|i| a[i] <= d[i] + r && c[i] <= b[i] + r)
}
fn project(p: Point, a: Point, b: Point) -> Point {
    let dx = (b[0] - a[0]) as f64;
    let dy = (b[1] - a[1]) as f64;
    let u = (((p[0] - a[0]) as f64 * dx + (p[1] - a[1]) as f64 * dy) / (dx * dx + dy * dy).max(1.))
        .clamp(0., 1.);
    [
        a[0] + (u * dx).round() as i64,
        a[1] + (u * dy).round() as i64,
    ]
}
fn distance(a: Point, b: Point) -> i64 {
    ((a[0] - b[0]) as f64).hypot((a[1] - b[1]) as f64).round() as i64
}
fn local_edges(
    p: &OutlinePolygon,
    b: Bounds,
    rad: i64,
    m: &mut Meter,
) -> Result<Vec<(Point, Point, Bounds)>, Limit> {
    let mut e = Vec::new();
    for ring in std::iter::once(&p.outer).chain(&p.holes) {
        m.w(ring.len() as u64)?;
        for (&a, &z) in ring.iter().zip(ring.iter().cycle().skip(1)) {
            let bb = seg_box(a, z);
            if close(b, bb, rad) {
                e.push((a, z, bb))
            }
        }
    }
    Ok(e)
}
#[derive(Clone)]
struct Cut {
    net: u32,
    layer: usize,
    donor: Track,
    a: Point,
    b: Point,
}
fn cut(
    q: &Input,
    plan: &Output,
    nets: &BTreeSet<u32>,
    m: &mut Meter,
    width: i64,
    clear: i64,
    diam: i64,
) -> Result<Option<Cut>, Limit> {
    let physical = q
        .pads
        .iter()
        .map(Copper::Pad)
        .chain(q.tracks.iter().map(Copper::Track))
        .chain(q.vias.iter().map(Copper::Via))
        .collect::<Vec<_>>();
    let generated = plan
        .added_tracks
        .iter()
        .filter(|t| !t.locked)
        .map(|t| t.id.as_str())
        .collect::<BTreeSet<_>>();
    let mut best = i64::MAX;
    let mut chosen = None;
    for zone in q.zones.iter().filter(|z| nets.contains(&z.net)) {
        for f in &zone.layer_fills {
            let Some(layer) = q.layers.iter().position(|l| l == &f.layer) else {
                continue;
            };
            if f.polygons.len() < 2 {
                continue;
            }
            let physical = physical
                .iter()
                .copied()
                .filter(|o| o.layer_mask(&q.layers) & (1 << layer) != 0)
                .map(|o| (o, o.copper_bounds()))
                .collect::<Vec<_>>();
            let mut islands = Vec::new();
            for p in &f.polygons {
                let bb = ring_box(&p.outer);
                let mut pads = 0;
                let mut other = false;
                for (o, box2) in &physical {
                    m.w(1)?;
                    if net(*o) != zone.net || !close(bb, *box2, 0) {
                        continue;
                    }
                    let (a, b) = match *o {
                        Copper::Pad(p) => (p.at, p.at),
                        Copper::Track(t) => (t.start, t.end),
                        Copper::Via(v) => (v.at, v.at),
                        _ => continue,
                    };
                    let cost = (p.outer.len() + p.holes.iter().map(Vec::len).sum::<usize>()) as u64;
                    m.w(cost)?;
                    if g::point_in_polygon_with_holes(a, &p.outer, &p.holes)
                        || (a != b && g::point_in_polygon_with_holes(b, &p.outer, &p.holes))
                    {
                        if matches!(o, Copper::Pad(_)) {
                            pads += 1
                        } else {
                            other = true
                        }
                        if pads >= 2 || other {
                            break;
                        }
                    }
                }
                islands.push((p, bb, pads, other))
            }
            for &(small, sbox, _, _) in islands.iter().filter(|(_, _, p, t)| *p == 1 && !t) {
                let reach = 4 * diam;
                let edges = local_edges(small, sbox, 0, m)?;
                let nearby = physical
                    .iter()
                    .filter(|(o, b)| net(*o) != zone.net && close(sbox, *b, reach + width + clear))
                    .copied()
                    .collect::<Vec<_>>();
                for &(p, bb, ps, t) in &islands {
                    if std::ptr::eq(small, p) || !(t || ps > 0) || !close(bb, sbox, reach) {
                        continue;
                    }
                    let other = local_edges(p, sbox, reach, m)?;
                    for &(a, b, ba) in &edges {
                        for &(c, d, bc) in &other {
                            m.w(1)?;
                            if !close(ba, bc, reach.min(best)) {
                                continue;
                            }
                            let pairs = [
                                (a, project(a, c, d)),
                                (b, project(b, c, d)),
                                (project(c, a, b), c),
                                (project(d, a, b), d),
                            ];
                            for (a, b) in pairs {
                                let dist = distance(a, b);
                                if dist == 0 || dist >= best || dist > reach {
                                    continue;
                                }
                                let box2 = seg_box(a, b);
                                let mut donor = None;
                                let mut reject = false;
                                for &(o, ob) in &nearby {
                                    m.w(1)?;
                                    if !close(box2, ob, width / 2 + clear) {
                                        continue;
                                    }
                                    let hit = match o {
                                        Copper::Pad(p) => {
                                            g::track_near_pad(a, b, width, clear, p, true)
                                        }
                                        Copper::Track(t) => g::segments_near(
                                            a,
                                            b,
                                            t.start,
                                            t.end,
                                            i128::from(width + t.width_nm + 2 * clear),
                                            true,
                                        ),
                                        Copper::Via(v) => g::point_near_segment(
                                            v.at,
                                            a,
                                            b,
                                            i128::from(width + v.diameter_nm + 2 * clear),
                                            true,
                                        ),
                                        _ => false,
                                    };
                                    if hit {
                                        if let Copper::Track(t) = o {
                                            if generated.contains(t.id.as_str()) && donor.is_none()
                                            {
                                                donor = Some(t);
                                                continue;
                                            }
                                        }
                                        reject = true;
                                        break;
                                    }
                                }
                                if !reject {
                                    if let Some(t) = donor {
                                        best = dist;
                                        chosen = Some(Cut {
                                            net: zone.net,
                                            layer,
                                            donor: t.clone(),
                                            a,
                                            b,
                                        })
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(chosen)
}
pub(super) fn change(
    q: &Input,
    original: &Input,
    plan: &Output,
    counts: &BTreeMap<u32, usize>,
    previous: &BTreeMap<u32, usize>,
    states: &mut u64,
    work: &mut u64,
    deadline: Instant,
) -> Option<(Vec<Track>, Vec<Via>)> {
    let mut m = Meter {
        exp: 0,
        work: 0,
        max_exp: original.max_expansions - *states,
        max_work: original.limits.max_work - *work,
    };
    let result = (|| -> Result<Option<(Vec<Track>, Vec<Via>)>, Limit> {
        let Some(cfg) = q.board_design_settings.as_ref() else {
            return Ok(None);
        };
        let width = cfg.default_track_width_nm;
        let clear = cfg.default_clearance_nm;
        let diameter = cfg.default_via_diameter_nm;
        let drill = cfg.default_via_drill_nm;
        let pitch = (width.min(clear) / 4).max(1);
        let debts = counts
            .iter()
            .filter(|(n, c)| previous.get(n).copied().unwrap_or(0) < **c)
            .map(|(n, _)| *n)
            .collect();
        let Some(cut) = cut(q, plan, &debts, &mut m, width, clear, diameter)? else {
            return Ok(None);
        };
        let n = cut.donor.net;
        let all = q
            .pads
            .iter()
            .map(Copper::Pad)
            .chain(
                q.tracks
                    .iter()
                    .filter(|t| t.id != cut.donor.id)
                    .map(Copper::Track),
            )
            .chain(q.vias.iter().map(Copper::Via))
            .collect::<Vec<_>>();
        let mut lim = q.limits;
        lim.max_work = m.max_work - m.work;
        let budget = WorkBudget::with_control(lim, Some(route_control(deadline)));
        let _sc = budget.scope();
        let mut items = all
            .iter()
            .copied()
            .filter(|o| net(*o) == n)
            .collect::<Vec<_>>();
        for z in q.zones.iter().filter(|z| z.net == n) {
            for f in &z.layer_fills {
                if let Some(layer) = q.layers.iter().position(|l| l == &f.layer) {
                    for p in &f.polygons {
                        items.push(Copper::ZoneFill {
                            layer_idx: layer,
                            zone: z,
                            poly: p,
                        });
                    }
                }
            }
        }
        let calc = components::jumper_groups(q, &budget).and_then(|jumpers| {
            components::partition(items, &q.layers, &budget, &jumpers, |_, _| true)
        });
        m.w(budget.used())?;
        let Ok(mut groups) = calc else {
            return Ok(None);
        };
        for g in &mut groups {
            g.retain(|o| !id(*o).is_empty())
        }
        groups.retain(|g| !g.is_empty());
        if groups.len() != 3 {
            return Ok(None);
        }
        let mut ends = [cut.donor.start, cut.donor.end];
        ends.sort_by_key(|p| distance(*p, cut.a));
        let nearest = |p| {
            groups
                .iter()
                .enumerate()
                .min_by_key(|(_, g)| {
                    g.iter()
                        .filter(|o| o.layer_mask(&q.layers) & (1 << cut.layer) != 0)
                        .map(|o| match *o {
                            Copper::Pad(j) => distance(j.at, p),
                            Copper::Via(v) => distance(v.at, p),
                            Copper::Track(t) => distance(project(p, t.start, t.end), p),
                            _ => i64::MAX,
                        })
                        .min()
                        .unwrap_or(i64::MAX)
                })
                .map(|(i, _)| i)
                .unwrap()
        };
        let near = nearest(ends[0]);
        let far = nearest(ends[1]);
        if near == far {
            return Ok(None);
        }
        let mid = 3 - near - far;
        let radius = distance(ends[0], ends[1]);
        let boxes = groups[near]
            .iter()
            .map(|o| o.copper_bounds())
            .collect::<Vec<_>>();
        let edge = q
            .board_outline
            .as_ref()
            .and_then(|o| o.polygons.first())
            .map(|p| ring_box(&p.outer))
            .unwrap_or((q.bounds.min, q.bounds.max));
        let origin: Point = std::array::from_fn(|i| {
            let lo =
                (boxes.iter().map(|b| b.0[i]).min().unwrap() - radius).max(edge.0[i] - 3 * pitch);
            edge.0[i] - 3 * pitch + (lo - edge.0[i] + 3 * pitch).div_euclid(pitch) * pitch
        });
        let dim: [i64; 2] = std::array::from_fn(|i| {
            let hi =
                (boxes.iter().map(|b| b.1[i]).max().unwrap() + radius).min(edge.1[i] + 3 * pitch);
            1 + (hi - origin[i] + pitch - 1) / pitch
        });
        if dim.iter().any(|&x| x < 1 || x > 32767)
            || dim[0] * dim[1] > q.limits.max_search_entries as i64
        {
            return Ok(None);
        }
        let w = Window {
            origin,
            pitch,
            map: Map {
                nx: dim[0] as i32,
                ny: dim[1] as i32,
            },
        };
        let cells = w.n();
        m.w(12 * cells as u64)?;
        let fixed = original
            .tracks
            .iter()
            .map(|t| t.id.as_str())
            .chain(original.vias.iter().map(|v| v.id.as_str()))
            .collect::<BTreeSet<_>>();
        let movable = |o: Copper<'_>| {
            net(o) == cut.net
                && match o {
                    Copper::Track(t) => !t.locked && !fixed.contains(t.id.as_str()),
                    Copper::Via(v) => !v.locked && !fixed.contains(v.id.as_str()),
                    _ => false,
                }
        };
        let mut hard = vec![vec![0; cells]; 3];
        let mut soft = hard.clone();
        let mut targets = vec![vec![vec![0; cells]; 2]; 3];
        for &o in &all {
            let masks = if movable(o) { &mut soft } else { &mut hard };
            for face in 0..2 {
                m.w(1)?;
                if o.layer_mask(&q.layers) & (1 << face) == 0 {
                    continue;
                }
                if net(o) == n {
                    if let Some(i) = groups
                        .iter()
                        .position(|g| g.iter().any(|p| id(*p) == id(o)))
                    {
                        paint(&w, &mut targets[i][face], o, 0, &mut m)?
                    }
                } else {
                    paint(
                        &w,
                        &mut masks[face],
                        o,
                        width / 2 + clear + pitch / 2,
                        &mut m,
                    )?
                }
                if net(o) != n || matches!(o, Copper::Pad(_)) {
                    paint(
                        &w,
                        &mut masks[2],
                        o,
                        diameter / 2 + if net(o) == n { 0 } else { clear } + pitch / 2,
                        &mut m,
                    )?
                }
            }
            if let Copper::Via(v) = o {
                let r = (v.drill_nm + drill) / 2 + cfg.min_hole_to_hole_nm + pitch / 2;
                w.paint(&mut masks[2], (v.at, v.at), r, &mut m, |p| {
                    g::point_near_segment(p, v.at, v.at, i128::from(2 * r), true)
                })?
            }
        }
        for a in &q.mask_apertures {
            let face = if a.layer == "F.Mask" {
                0
            } else if a.layer == "B.Mask" {
                1
            } else {
                continue;
            };
            for (k, r) in [
                (face, width / 2 + clear + pitch / 2),
                (2, diameter / 2 + clear + pitch / 2),
            ] {
                w.paint(&mut hard[k], a.copper_bounds(), r, &mut m, |p| {
                    g::track_near_mask(p, p, 0, r, a, true)
                })?
            }
        }
        let edge = w.boundaries(q, width, &mut m)?;
        let via_edge = w.boundaries(q, diameter, &mut m)?;
        for i in 0..cells {
            if edge[i] != 0 {
                hard[0][i] = 1;
                hard[1][i] = 1
            }
            if via_edge[i] != 0 {
                hard[2][i] = 1
            }
        }
        let mut ts = Vec::new();
        let mut vs = Vec::new();
        let mut removed = BTreeSet::from([cut.donor.id.clone()]);
        for pass in 0..2 {
            if pass == 1 {
                for (k, d) in [(cut.layer, width), (2, diameter)] {
                    let (a, b) = (w.grid(cut.a), w.grid(cut.b));
                    let rad = ((d + 2 * clear + width / 2 + 2 * pitch - 1) / (2 * pitch)) as i32;
                    w.map.sweep(&mut hard[k], a, b, rad, &mut m)?;
                }
            }
            let (left, top, right, bottom) = if pass == 0 {
                let a = w.grid(ends[0]);
                let b = w.grid(ends[1]);
                let r = ((2 * diameter + pitch - 1) / pitch) as i32;
                (
                    (a.0.min(b.0) - r).max(0),
                    (a.1.min(b.1) - r).max(0),
                    (a.0.max(b.0) + r + 1).min(w.map.nx),
                    (a.1.max(b.1) + r + 1).min(w.map.ny),
                )
            } else {
                (0, 0, w.map.nx, w.map.ny)
            };
            if left >= right || top >= bottom {
                return Ok(None);
            }
            let mut img = Vec::new();
            m.w(((right - left) * (bottom - top)) as u64 * 11)?;
            for z in 0..3 {
                for y in top..bottom {
                    for x in left..right {
                        let i = w.map.idx((x, y));
                        let mut value = 0;
                        if hard[z][i] == 0 && (pass == 1 || soft[z][i] == 0) {
                            value = if soft[z][i] == 0 { 3 } else { 1 };
                            if z < 2 {
                                if targets[if pass == 0 { mid } else { near }][z][i] != 0 {
                                    value |= 4
                                }
                                if targets[far][z][i] != 0 || (pass == 1 && targets[mid][z][i] != 0)
                                {
                                    value |= 8
                                }
                            }
                        }
                        img.push(value)
                    }
                }
            }
            let Some(path) =
                super::exit_search::path(right - left, bottom - top, &img, 2, 48, 3000, &mut m)?
            else {
                return Ok(None);
            };
            for e in path.windows(2) {
                let (a, b) = (e[0], e[1]);
                let start = w.point((a.0 + left, a.1 + top));
                let end = w.point((b.0 + left, b.1 + top));
                let o = if a.2 == b.2 {
                    if start == end {
                        continue;
                    }
                    ts.push(Track {
                        id: make_id(&q.source_id, n, start, end, &q.layers[a.2 as usize]),
                        net: n,
                        start,
                        end,
                        width_nm: width,
                        layer: q.layers[a.2 as usize].clone(),
                        locked: false,
                    });
                    Copper::Track(ts.last().unwrap())
                } else {
                    if start != end {
                        return Ok(None);
                    }
                    vs.push(Via {
                        id: make_id(&q.source_id, n, start, end, "zone"),
                        net: n,
                        at: start,
                        diameter_nm: diameter,
                        drill_nm: drill,
                        start_layer: q.layers[0].clone(),
                        end_layer: q.layers[1].clone(),
                        kind: ViaKind::Through,
                        locked: false,
                    });
                    Copper::Via(vs.last().unwrap())
                };
                if pass == 0 {
                    for face in 0..2 {
                        if o.layer_mask(&q.layers) & (1 << face) != 0 {
                            paint(&w, &mut targets[mid][face], o, 0, &mut m)?
                        }
                    }
                } else {
                    for &victim in &all {
                        m.w(1)?;
                        if movable(victim) && conflict(o, victim, clear, cfg.min_hole_to_hole_nm) {
                            removed.insert(id(victim).to_string());
                        }
                    }
                }
            }
        }
        let mut tbase = plan.added_tracks.clone();
        let mut vbase = plan.added_vias.clone();
        tbase.retain(|t| !removed.contains(&t.id));
        vbase.retain(|v| !removed.contains(&v.id));
        tbase.extend(ts);
        vbase.extend(vs);
        if !removed.is_empty() {
            dangling::prune_detached_vias(
                original,
                &plan.added_tracks,
                |id| removed.contains(id),
                &tbase,
                &mut vbase,
                &mut m,
            )?;
        }
        Ok(Some((tbase, vbase)))
    })();
    *states += m.exp;
    *work += m.work;
    result.ok().flatten()
}
