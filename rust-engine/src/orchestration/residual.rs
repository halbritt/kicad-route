//! Reconnect a measured pair of disconnected copper items. Search a local window first with existing copper fixed, then allow one generated net to move. Keep earlier recovered nets fixed to prevent cycling between equivalent open connections.

use super::{
    exit_search,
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
    model::{Point, Track, Via, ViaKind},
};
fn position(o: Copper<'_>) -> Point {
    match o {
        Copper::Pad(p) => p.at,
        Copper::Via(v) => v.at,
        Copper::Track(t) => t.start,
        _ => unreachable!(),
    }
}

// KiCad may identify a track or the via at its end in otherwise identical
// unconnected-item reports. On a two-layer repair, prefer their shared
// point when it lies in the original window between the terminals. The
// actual reported IDs still select the components to reconnect.
fn anchor(terminal: Copper<'_>, opposite: Point, vias: &[Via]) -> Point {
    let Copper::Track(t) = terminal else {
        return position(terminal);
    };
    if (0..2)
        .all(|k| (t.start[k].min(opposite[k])..=t.start[k].max(opposite[k])).contains(&t.end[k]))
        && vias.iter().any(|v| {
            v.net == t.net && v.at == t.end && (v.start_layer == t.layer || v.end_layer == t.layer)
        })
    {
        t.end
    } else {
        t.start
    }
}

fn paint_bit(
    w: &Window,
    b: &mut [u64],
    o: Copper<'_>,
    r: i64,
    bit: u64,
    m: &mut Meter,
) -> Result<(), Limit> {
    let (a, c) = o.copper_bounds();
    let (lx, ly) = w.grid(a.map(|k| k - r - w.pitch));
    let (hx, hy) = w.grid(c.map(|k| k + r + w.pitch));
    let (lx, ly, hx, hy) = (
        lx.max(0),
        ly.max(0),
        hx.min(w.map.nx - 1),
        hy.min(w.map.ny - 1),
    );
    if lx > hx || ly > hy {
        return Ok(());
    }
    let tile = Window {
        map: Map {
            nx: hx - lx + 1,
            ny: hy - ly + 1,
        },
        origin: w.point((lx, ly)),
        pitch: w.pitch,
    };
    let mut mask = vec![0; tile.n()];
    m.w((tile.n() * 2) as u64)?;
    paint(&tile, &mut mask, o, r, m)?;
    for y in 0..tile.map.ny {
        let i = w.map.idx((lx, ly + y));
        let j = tile.map.idx((0, y));
        for x in 0..tile.map.nx as usize {
            if mask[j + x] != 0 {
                b[i + x] |= bit
            }
        }
    }
    Ok(())
}
pub(super) fn change(
    q: &Input,
    original: &Input,
    plan: &Output,
    report: &apply::DrcReport,
    protect: &BTreeSet<u32>,
    states: &mut u64,
    work: &mut u64,
    deadline: Instant,
) -> Option<(Vec<Track>, Vec<Via>, u32)> {
    let mut m = Meter {
        exp: 0,
        work: 0,
        max_exp: original.max_expansions - *states,
        max_work: original.limits.max_work - *work,
    };
    let result = (|| -> Result<Option<(Vec<Track>, Vec<Via>, u32)>, Limit> {
        let Some(cfg) = &q.board_design_settings else {
            return Ok(None);
        };
        let width = cfg.default_track_width_nm;
        let clear = cfg.default_clearance_nm;
        let diameter = cfg.default_via_diameter_nm;
        let drill = cfg.default_via_drill_nm;
        let pitch = width.min(clear) / 4;
        if pitch <= 0 || q.layers.len() != 2 {
            return Ok(None);
        }
        let all = q
            .pads
            .iter()
            .map(Copper::Pad)
            .chain(q.tracks.iter().map(Copper::Track))
            .chain(q.vias.iter().map(Copper::Via))
            .collect::<Vec<_>>();
        let Some(items) = report
            .unconnected_items
            .first()
            .and_then(|row| row["items"].as_array())
        else {
            return Ok(None);
        };
        let ends = items
            .iter()
            .filter_map(|a| {
                a["uuid"]
                    .as_str()
                    .and_then(|i| all.iter().copied().find(|o| id(*o) == i))
            })
            .collect::<Vec<_>>();
        if ends.len() != 2 || net(ends[0]) != net(ends[1]) {
            return Ok(None);
        }
        let n = net(ends[0]);
        if protect.contains(&n) {
            return Ok(None);
        };
        let a = anchor(ends[0], position(ends[1]), &q.vias);
        let b = anchor(ends[1], position(ends[0]), &q.vias);
        let edge = q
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
        let margin = 8 * width;
        let origin = std::array::from_fn(|i| {
            edge[i] + (a[i].min(b[i]) - edge[i] - margin).div_euclid(pitch) * pitch
        });
        let dims: [i64; 2] =
            std::array::from_fn(|i| (a[i].max(b[i]) + margin - origin[i]) / pitch + 1);
        if dims.iter().any(|&d| d <= 0 || d >= 32768)
            || dims[0] * dims[1] > q.limits.max_search_entries as i64
        {
            return Ok(None);
        }
        let w = Window {
            map: Map {
                nx: dims[0] as i32,
                ny: dims[1] as i32,
            },
            origin,
            pitch,
        };
        let area = w.n();
        let last = w.point((w.map.nx - 1, w.map.ny - 1));
        let near = |o: Copper<'_>| {
            let (lo, hi) = o.copper_bounds();
            (0..2).all(|i| {
                lo[i] <= last[i] + diameter + clear && hi[i] >= origin[i] - diameter - clear
            })
        };
        let mut members = all
            .iter()
            .copied()
            .filter(|o| net(*o) == n)
            .collect::<Vec<_>>();
        for z in q.zones.iter().filter(|z| z.net == n) {
            for f in &z.layer_fills {
                if let Some(layer) = q.layers.iter().position(|k| *k == f.layer) {
                    for poly in &f.polygons {
                        members.push(Copper::ZoneFill {
                            layer_idx: layer,
                            zone: z,
                            poly,
                        })
                    }
                }
            }
        }
        let mut lim = q.limits;
        lim.max_work = m.max_work - m.work;
        let budget = WorkBudget::with_control(lim, Some(route_control(deadline)));
        let guard = budget.scope();
        let groups = components::jumper_groups(q, &budget)
            .and_then(|j| components::partition(members, &q.layers, &budget, &j, |_, _| true));
        drop(guard);
        m.w(budget.used())?;
        let Ok(groups) = groups else { return Ok(None) };
        let group = |i: usize| {
            groups
                .iter()
                .position(|row| row.iter().any(|o| id(*o) == id(ends[i])))
        };
        let (Some(g0), Some(g1)) = (group(0), group(1)) else {
            return Ok(None);
        };
        if g0 == g1 {
            return Ok(None);
        }
        let mut terminals = vec![vec![0u8; area]; 4];
        for (j, k) in [g0, g1].into_iter().enumerate() {
            for &o in &groups[k] {
                if id(o).is_empty() || !near(o) {
                    continue;
                }
                for f in 0..2 {
                    if o.layer_mask(&q.layers) & (1 << f) != 0 {
                        paint(&w, &mut terminals[2 * j + f], o, 0, &mut m)?
                    }
                }
            }
        }
        let movable_ids = plan
            .added_tracks
            .iter()
            .map(|t| t.id.as_str())
            .chain(plan.added_vias.iter().map(|v| v.id.as_str()))
            .collect::<BTreeSet<_>>();
        let visible = all.iter().copied().filter(|o| near(*o)).collect::<Vec<_>>();
        let mut pad_counts = BTreeMap::<u32, usize>::new();
        for p in &q.pads {
            *pad_counts.entry(p.net).or_default() += 1
        }
        let allowed = |o: Copper<'_>| {
            !protect.contains(&net(o))
                && pad_counts.get(&net(o)).copied().unwrap_or(0) <= 3
                && movable_ids.contains(id(o))
                && match o {
                    Copper::Track(t) => !t.locked,
                    Copper::Via(v) => !v.locked,
                    _ => false,
                }
        };
        let nets = visible
            .iter()
            .copied()
            .filter(|o| allowed(*o) && net(*o) != n)
            .map(net)
            .collect::<BTreeSet<_>>();
        if nets.len() > 62 {
            return Ok(None);
        }
        let bits = nets
            .into_iter()
            .enumerate()
            .map(|(k, n)| (n, 1u64 << k))
            .collect::<BTreeMap<_, _>>();
        const HARD: u64 = 1 << 63;
        let mut mask = vec![vec![0u64; area]; 3];
        for &o in &visible {
            let own = net(o) == n;
            let flags = if !own && allowed(o) {
                bits[&net(o)]
            } else {
                HARD
            };
            if !own {
                for f in 0..2 {
                    if o.layer_mask(&q.layers) & (1 << f) != 0 {
                        paint_bit(
                            &w,
                            &mut mask[f],
                            o,
                            width / 2 + clear + pitch / 2,
                            flags,
                            &mut m,
                        )?
                    }
                }
            }
            if !own || matches!(o, Copper::Pad(_)) {
                let mut rad = diameter / 2 + if own { 0 } else { clear } + pitch / 2;
                if let Copper::Via(v) = o {
                    rad = rad.max(
                        (drill + v.drill_nm - v.diameter_nm) / 2
                            + cfg.min_hole_to_hole_nm
                            + pitch / 2,
                    )
                }
                paint_bit(&w, &mut mask[2], o, rad, flags, &mut m)?
            }
        }
        for (k, d) in [width, width, diameter].into_iter().enumerate() {
            let mut border = w.boundaries(q, d, &mut m)?;
            for ap in &q.mask_apertures {
                if k == 2 || ((k == 0) == (ap.layer == "F.Mask")) {
                    let r = d / 2 + clear + pitch / 2;
                    w.paint(&mut border, ap.copper_bounds(), r, &mut m, |p| {
                        g::track_near_mask(p, p, 0, r, ap, true)
                    })?
                }
            }
            for (a, b) in mask[k].iter_mut().zip(border) {
                if b != 0 {
                    *a |= HARD
                }
            }
        }
        let mut attempts = vec![0, !HARD];
        let mut cursor = 0;
        while cursor < attempts.len() {
            let permissive = attempts[cursor];
            cursor += 1;
            let mut field = Vec::with_capacity(3 * area);
            m.w((6 * area) as u64)?;
            for k in 0..3 {
                for i in 0..area {
                    let b = mask[k][i];
                    let mut val = if b & !permissive == 0 {
                        1 + 2 * u8::from(b == 0)
                    } else {
                        0
                    };
                    if val != 0 && k < 2 {
                        if terminals[k][i] != 0 {
                            val |= 4
                        }
                        if terminals[k + 2][i] != 0 {
                            val |= 8
                        }
                    }
                    field.push(val)
                }
            }
            let Some(path) = exit_search::path(w.map.nx, w.map.ny, &field, 2, 48, 100, &mut m)?
            else {
                continue;
            };
            let mut ts = Vec::new();
            let mut vs = Vec::new();
            for e in path.windows(2) {
                let a = e[0];
                let b = e[1];
                let from = w.point((a.0, a.1));
                let to = w.point((b.0, b.1));
                if a.2 == b.2 && from != to {
                    ts.push(Track {
                        id: make_id(&q.source_id, n, from, to, &q.layers[a.2 as usize]),
                        start: from,
                        end: to,
                        width_nm: width,
                        layer: q.layers[a.2 as usize].clone(),
                        net: n,
                        locked: false,
                    })
                } else if a.2 != b.2 {
                    vs.push(Via {
                        id: make_id(&q.source_id, n, from, to, "terminal-via"),
                        at: from,
                        diameter_nm: diameter,
                        drill_nm: drill,
                        start_layer: q.layers[0].clone(),
                        end_layer: q.layers[1].clone(),
                        kind: ViaKind::Through,
                        net: n,
                        locked: false,
                    })
                }
            }
            let mut victims = BTreeSet::new();
            let mut drop_ids = BTreeSet::new();
            for x in ts
                .iter()
                .map(Copper::Track)
                .chain(vs.iter().map(Copper::Via))
            {
                for &o in &visible {
                    m.w(1)?;
                    if allowed(o) && net(o) != n && conflict(x, o, clear, cfg.min_hole_to_hole_nm) {
                        victims.insert(net(o));
                        drop_ids.insert(id(o));
                    }
                }
            }

            if victims.len() > 1 {
                if permissive == !HARD {
                    attempts.extend(victims.iter().map(|n| bits[n]))
                }
                continue;
            }
            let mut t = plan.added_tracks.clone();
            t.retain(|x| !drop_ids.contains(x.id.as_str()));
            t.extend(ts);
            let mut v = plan.added_vias.clone();
            v.retain(|x| !drop_ids.contains(x.id.as_str()));
            v.extend(vs);
            if !drop_ids.is_empty() {
                dangling::prune_detached_vias(
                    original,
                    &plan.added_tracks,
                    |id| drop_ids.contains(id),
                    &t,
                    &mut v,
                    &mut m,
                )?;
            }
            return Ok(Some((t, v, n)));
        }
        Ok(None)
    })();
    *states += m.exp;
    *work += m.work;
    result.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_window_uses_the_coincident_inward_terminal() {
        let track = Track {
            id: String::new(),
            net: 3,
            start: [120, -70],
            end: [80, -30],
            width_nm: 7,
            layer: "B.Cu".into(),
            locked: false,
        };
        let via = Via {
            id: String::new(),
            net: 3,
            at: track.end,
            diameter_nm: 20,
            drill_nm: 10,
            start_layer: "F.Cu".into(),
            end_layer: "B.Cu".into(),
            kind: ViaKind::Through,
            locked: false,
        };
        let copper = Copper::Track(&track);
        let other = [0, 0];
        let vias = std::slice::from_ref(&via);
        assert_eq!(
            anchor(copper, other, vias),
            anchor(Copper::Via(&via), other, vias)
        );
        let reversed = Track {
            start: track.end,
            end: track.start,
            ..track.clone()
        };
        assert_eq!(anchor(Copper::Track(&reversed), other, vias), track.end);
        assert_eq!(anchor(copper, [80, -30], vias), track.end);
        assert_eq!(anchor(copper, [80, -31], vias), track.start);
        assert_eq!(anchor(copper, [130, 20], vias), track.start);
        assert_eq!(anchor(copper, other, &[]), track.start);
        assert_eq!(
            anchor(
                copper,
                other,
                &[Via {
                    net: 7,
                    ..via.clone()
                }]
            ),
            track.start
        );
        assert_eq!(
            anchor(
                copper,
                other,
                &[Via {
                    at: [81, -30],
                    ..via.clone()
                }]
            ),
            track.start
        );
        assert_eq!(
            anchor(
                copper,
                other,
                &[Via {
                    end_layer: "In1.Cu".into(),
                    ..via
                }]
            ),
            track.start
        );
    }
}
