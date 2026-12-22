//! Jointly route two signals with nearby surface launches and terminals on the opposite face. Reuse fixed clearance masks while reserving the first path for the second search.

use super::{
    exit_search,
    neck::Window,
    neck_search::{Limit, Map, Meter},
    rail::{id, make_id, net, paint},
    *,
};
use crate::{
    components::Copper,
    geometry as g,
    model::{Pad, Point, Track, Via, ViaKind},
};
struct Lane<'a> {
    net: u32,
    launch: [&'a Pad; 2],
    dest: &'a Pad,
}
fn on(p: &Pad, face: &str) -> bool {
    p.layers.as_slice() == [face] || (p.layers.is_empty() && face == "F.Cu")
}
pub(super) fn conflict(a: Copper<'_>, b: Copper<'_>, clear: i64, hole: i64) -> bool {
    match (a, b) {
        (Copper::Track(a), Copper::Track(b)) => {
            a.layer == b.layer
                && g::segments_near(
                    a.start,
                    a.end,
                    b.start,
                    b.end,
                    i128::from(a.width_nm + b.width_nm + 2 * clear),
                    true,
                )
        }
        (Copper::Track(a), Copper::Via(b)) | (Copper::Via(b), Copper::Track(a)) => {
            g::point_near_segment(
                b.at,
                a.start,
                a.end,
                i128::from(a.width_nm + b.diameter_nm + 2 * clear),
                true,
            )
        }
        (Copper::Via(a), Copper::Via(b)) => g::point_near_segment(
            a.at,
            b.at,
            b.at,
            i128::from(
                (a.diameter_nm + b.diameter_nm + 2 * clear).max(a.drill_nm + b.drill_nm + 2 * hole),
            ),
            true,
        ),
        _ => false,
    }
}
pub(super) fn change(
    q: &Input,
    original: &Input,
    plan: &Output,
    opens: &BTreeMap<u32, usize>,
    tried: &mut BTreeSet<u32>,
    states: &mut u64,
    work: &mut u64,
) -> Option<(Vec<Track>, Vec<Via>, Vec<u32>)> {
    let mut m = Meter {
        exp: 0,
        work: 0,
        max_exp: original.max_expansions - *states,
        max_work: original.limits.max_work - *work,
    };
    let answer = (|| -> Result<Option<(Vec<Track>, Vec<Via>, Vec<u32>)>, Limit> {
        let Some(cfg) = q.board_design_settings.as_ref() else {
            return Ok(None);
        };
        let width = cfg.default_track_width_nm;
        let clear = cfg.default_clearance_nm;
        let pitch = (width.min(clear) / 4).max(1);
        let diameter = cfg.default_via_diameter_nm;
        let drill = cfg.default_via_drill_nm;
        let mut pads = BTreeMap::<u32, Vec<&Pad>>::new();
        for p in &q.pads {
            pads.entry(p.net).or_default().push(p)
        }
        let mut families = BTreeMap::new();
        let mut lanes = BTreeMap::new();
        for (&n, ps) in &pads {
            if ps.len() != 3 {
                continue;
            }
            for layer in 0..2 {
                let launch = ps
                    .iter()
                    .copied()
                    .filter(|p| on(p, &q.layers[layer]))
                    .collect::<Vec<_>>();
                let dest = ps
                    .iter()
                    .copied()
                    .filter(|p| on(p, &q.layers[1 - layer]))
                    .collect::<Vec<_>>();
                if launch.len() != 2 || dest.len() != 1 {
                    continue;
                }
                let Some(d) = dest[0].footprint_ref.as_ref() else {
                    continue;
                };
                for from in &launch {
                    if let Some(a) = from.footprint_ref.as_ref() {
                        if a != d {
                            families
                                .entry((a.clone(), d.clone(), layer))
                                .or_insert_with(Vec::new)
                                .push(n);
                        }
                    }
                }
                lanes.insert(
                    n,
                    Lane {
                        net: n,
                        launch: [launch[0], launch[1]],
                        dest: dest[0],
                    },
                );
            }
        }
        let Some(((.., layer), ns)) = families
            .iter()
            .filter(|(_, ns)| {
                ns.len() == 2
                    && ns[0] != ns[1]
                    && ns.iter().any(|n| opens.contains_key(n))
                    && !ns.iter().any(|n| tried.contains(n))
            })
            .min_by_key(|(_, ns)| {
                ns.iter()
                    .map(|n| {
                        let l = &lanes[n];
                        let a = l.launch[0].at;
                        let b = l.dest.at;
                        a[0].abs_diff(b[0]) + a[1].abs_diff(b[1])
                    })
                    .sum::<u64>()
            })
        else {
            return Ok(None);
        };
        let layer = *layer;
        let mut ordered = ns.clone();
        ordered.sort_by_key(|n| (!opens.contains_key(n), *n));
        if opens.len() == 1 {
            ordered.reverse()
        }
        tried.extend(ns);
        if original.tracks.iter().any(|t| ns.contains(&t.net))
            || original.vias.iter().any(|v| ns.contains(&v.net))
        {
            return Ok(None);
        }
        let mut keep = BTreeSet::new();
        let mut points = Vec::new();
        for n in ns {
            let l = &lanes[n];
            let a = l.launch[0].at;
            let b = l.launch[1].at;
            points.extend([a, b, l.dest.at]);
            for t in plan
                .added_tracks
                .iter()
                .filter(|t| t.net == *n && t.layer == q.layers[layer])
            {
                if [t.start, t.end]
                    .iter()
                    .all(|&v| g::point_near_segment(v, a, b, i128::from(5 * width), true))
                {
                    keep.insert(t.id.clone());
                }
            }
        }
        let margin = if opens.len() == 1 {
            3 * diameter
        } else {
            5 * diameter
        };
        let origin: Point =
            std::array::from_fn(|i| points.iter().map(|p| p[i]).min().unwrap() - margin);
        let origin: Point = if opens.len() == 1 {
            let anchor = q
                .board_outline
                .as_ref()
                .and_then(|o| o.polygons.first())
                .map(|p| {
                    std::array::from_fn(|i| {
                        p.outer
                            .iter()
                            .map(|a| a[i])
                            .min()
                            .unwrap_or(q.bounds.min[i])
                    })
                })
                .unwrap_or(q.bounds.min);
            std::array::from_fn(|i| anchor[i] + (origin[i] - anchor[i]).div_euclid(pitch) * pitch)
        } else {
            origin
        };
        let dims: [i64; 2] = std::array::from_fn(|i| {
            (points.iter().map(|p| p[i]).max().unwrap() + margin - origin[i] + pitch - 1) / pitch
                + 1
        });
        if dims.iter().any(|&c| c > 32767) || dims[0] * dims[1] > q.limits.max_search_entries as i64
        {
            return Ok(None);
        }
        let w = Window {
            origin,
            pitch,
            map: Map {
                nx: dims[0] as i32,
                ny: dims[1] as i32,
            },
        };
        let cells = w.n();
        m.w(cells as u64 * 12)?;
        let mut tbase = plan.added_tracks.clone();
        tbase.retain(|t| !ns.contains(&t.net) || keep.contains(&t.id));
        let mut vbase = plan.added_vias.clone();
        vbase.retain(|v| !ns.contains(&v.net));
        let all = q
            .pads
            .iter()
            .map(Copper::Pad)
            .chain(original.tracks.iter().chain(&tbase).map(Copper::Track))
            .chain(original.vias.iter().chain(&vbase).map(Copper::Via))
            .collect::<Vec<_>>();
        let fixed: BTreeSet<_> = original
            .tracks
            .iter()
            .map(|t| t.id.as_str())
            .chain(original.vias.iter().map(|v| v.id.as_str()))
            .collect();
        let plane_nets = q.zones.iter().map(|z| z.net).collect::<BTreeSet<_>>();
        let debt = opens
            .keys()
            .filter(|n| !ns.contains(n) && pads.get(n).is_some_and(|ps| ps.len() >= 4))
            .min_by_key(|n| (plane_nets.contains(n), std::cmp::Reverse(pads[n].len())))
            .copied();
        let debt = if opens.len() == 1 || debt.is_none() {
            q.zones
                .iter()
                .filter(|z| {
                    q.zones
                        .iter()
                        .filter(|x| x.net == z.net)
                        .flat_map(|x| {
                            x.layer_fills
                                .iter()
                                .filter(|f| !f.polygons.is_empty())
                                .map(|f| &f.layer)
                        })
                        .collect::<BTreeSet<_>>()
                        .len()
                        == 1
                })
                .map(|z| z.net)
                .max_by_key(|&n| {
                    q.tracks
                        .iter()
                        .filter(|t| {
                            t.net == n
                                && [t.start, t.end].iter().any(|p| {
                                    (0..2).all(|i| {
                                        p[i] >= origin[i] && p[i] <= origin[i] + dims[i] * pitch
                                    })
                                })
                        })
                        .count()
                })
                .or(debt)
        } else {
            debt
        };

        let may_move = |o: Copper<'_>| {
            let n = net(o);
            let unlocked = match o {
                Copper::Track(t) => !t.locked,
                Copper::Via(v) => !v.locked,
                _ => false,
            };
            unlocked && !fixed.contains(id(o)) && !ns.contains(&n) && debt == Some(n)
        };
        let mut guards = vec![vec![0; cells]; 3];
        let mut additions = Vec::new();
        let mut through = Vec::new();
        let edge = w.boundaries(q, width, &mut m)?;
        let via_edge = w.boundaries(q, diameter, &mut m)?;
        let mut common = vec![vec![0; cells]; 3];
        let mut soft = common.clone();
        for (o, layers) in all.iter().copied().map(|o| (o, o.layer_mask(&q.layers))) {
            m.w(1)?;
            if ns.contains(&net(o)) {
                continue;
            }
            let map = if may_move(o) { &mut soft } else { &mut common };
            for face in 0..2 {
                if layers & (1 << face) != 0 {
                    paint(&w, &mut map[face], o, width / 2 + clear + pitch / 2, &mut m)?;
                }
            }
            if layers != 0 {
                paint(&w, &mut map[2], o, diameter / 2 + clear + pitch / 2, &mut m)?;
            }
            if let Copper::Via(v) = o {
                let r = (drill + v.drill_nm) / 2 + cfg.min_hole_to_hole_nm + pitch / 2;
                w.paint(&mut map[2], (v.at, v.at), r, &mut m, |pt| {
                    g::point_near_segment(pt, v.at, v.at, i128::from(2 * r), true)
                })?;
            }
        }
        for ap in &q.mask_apertures {
            let face = if ap.layer == "F.Mask" {
                0
            } else if ap.layer == "B.Mask" {
                1
            } else {
                continue;
            };
            for (k, r) in [
                (face, width / 2 + clear + pitch / 2),
                (2, diameter / 2 + clear + pitch / 2),
            ] {
                w.paint(&mut common[k], ap.copper_bounds(), r, &mut m, |p| {
                    g::track_near_mask(p, p, 0, r, ap, true)
                })?
            }
        }
        let pair_members = all
            .iter()
            .copied()
            .filter(|o| ns.contains(&net(*o)))
            .collect::<Vec<_>>();
        for n in ordered {
            let l = &lanes[&n];
            let mut hard = common.clone();
            m.w((3 * cells) as u64)?;
            let mut source = vec![vec![0; cells]; 2];
            let mut dest = vec![vec![0; cells]; 2];
            for &o in &pair_members {
                let layers = o.layer_mask(&q.layers);
                let own = net(o) == n;
                for face in 0..2 {
                    if layers & (1 << face) == 0 {
                        continue;
                    }
                    if !own {
                        paint(
                            &w,
                            &mut hard[face],
                            o,
                            width / 2 + clear + pitch / 2,
                            &mut m,
                        )?;
                    } else if face == layer {
                        paint(&w, &mut source[face], o, 0, &mut m)?
                    } else {
                        paint(&w, &mut dest[face], o, 0, &mut m)?
                    }
                }
                if !own || matches!(o, Copper::Pad(_)) {
                    paint(
                        &w,
                        &mut hard[2],
                        o,
                        diameter / 2 + if own { 0 } else { clear } + pitch / 2,
                        &mut m,
                    )?;
                }
                if let Copper::Via(v) = o {
                    let r = (drill + v.drill_nm) / 2 + cfg.min_hole_to_hole_nm + pitch / 2;
                    w.paint(&mut hard[2], (v.at, v.at), r, &mut m, |pt| {
                        g::point_near_segment(pt, v.at, v.at, i128::from(2 * r), true)
                    })?;
                }
            }
            if opens.len() == 1 {
                std::mem::swap(&mut source, &mut dest);
            }
            let mut field = Vec::with_capacity(cells * 3);
            for face in 0..3 {
                for i in 0..cells {
                    let mut value = 0;
                    if hard[face][i] == 0
                        && guards[face][i] == 0
                        && (if face == 2 { via_edge[i] } else { edge[i] }) == 0
                    {
                        value = 1;
                        if soft[face][i] == 0 {
                            value |= 2
                        }
                        if face < 2 {
                            if source[face][i] != 0 {
                                value |= 4
                            }
                            if dest[face][i] != 0 {
                                value |= 8
                            }
                        }
                    }
                    field.push(value)
                }
            }
            m.w(cells as u64 * 9)?;
            let Some(path) = exit_search::path(w.map.nx, w.map.ny, &field, 2, 48, 100, &mut m)?
            else {
                return Ok(None);
            };
            for e in path.windows(2) {
                let (a, b) = (e[0], e[1]);
                let start = w.point((a.0, a.1));
                let end = w.point((b.0, b.1));
                if a.2 == b.2 && start != end {
                    let face = a.2 as usize;
                    additions.push(Track {
                        id: make_id(&q.source_id, l.net, start, end, &q.layers[face]),
                        net: n,
                        start,
                        end,
                        width_nm: width,
                        layer: q.layers[face].clone(),
                        locked: false,
                    });
                    for (k, r) in [
                        (face, width + clear + pitch / 2),
                        (2, (width + diameter) / 2 + clear + pitch / 2),
                    ] {
                        w.map.sweep(
                            &mut guards[k],
                            (a.0, a.1),
                            (b.0, b.1),
                            ((r + pitch - 1) / pitch) as i32,
                            &mut m,
                        )?
                    }
                } else if a.2 != b.2 {
                    if start != end {
                        return Ok(None);
                    }
                    through.push(Via {
                        id: make_id(&q.source_id, n, start, end, "switch"),
                        net: n,
                        at: start,
                        diameter_nm: diameter,
                        drill_nm: drill,
                        start_layer: q.layers[0].clone(),
                        end_layer: q.layers[1].clone(),
                        kind: ViaKind::Through,
                        locked: false,
                    });
                    for k in 0..3 {
                        let r = if k == 2 {
                            (diameter + clear).max(drill + cfg.min_hole_to_hole_nm)
                        } else {
                            (diameter + width) / 2 + clear
                        };
                        w.map.disk(
                            &mut guards[k],
                            (a.0, a.1),
                            ((r + 2 * pitch - 1) / pitch) as i32,
                            &mut m,
                        )?
                    }
                }
            }
        }
        let mut removed = BTreeSet::new();
        let mut victims = BTreeSet::new();
        for a in additions
            .iter()
            .map(Copper::Track)
            .chain(through.iter().map(Copper::Via))
        {
            for &o in &all {
                m.w(1)?;
                if may_move(o) && conflict(a, o, clear, cfg.min_hole_to_hole_nm) {
                    removed.insert(id(o).to_string());
                    victims.insert(net(o));
                }
            }
        }

        tbase.retain(|t| !removed.contains(&t.id));
        vbase.retain(|v| !removed.contains(&v.id));
        tbase.extend(additions);
        vbase.extend(through);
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
        Ok(Some((tbase, vbase, ns.clone())))
    })();
    *states += m.exp;
    *work += m.work;
    answer.ok().flatten()
}
