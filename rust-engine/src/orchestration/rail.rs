//! Restore a zone connection and a displaced generated power route together. Keep the original copper fixed and connect the donor fragments through a shared multilayer search window.

use super::{
    neck::{paint_track, Window},
    neck_search::{Limit, Map, Meter},
    *,
};
use crate::{
    budget::WorkBudget,
    components::{self, Copper},
    geometry as geom,
    model::{Point, Track, Via, ViaKind},
};
fn distance(t: &Track, p: Point) -> f64 {
    let dx = (t.end[0] - t.start[0]) as f64;
    let dy = (t.end[1] - t.start[1]) as f64;
    let x = (p[0] - t.start[0]) as f64;
    let y = (p[1] - t.start[1]) as f64;
    let ratio = ((x * dx + y * dy) / (dx * dx + dy * dy).max(1.0)).clamp(0.0, 1.0);
    (x - ratio * dx).hypot(y - ratio * dy)
}
pub(super) fn paint(
    w: &Window,
    b: &mut [u8],
    o: Copper<'_>,
    r: i64,
    m: &mut Meter,
) -> Result<(), Limit> {
    match o {
        Copper::Pad(p) => w.paint(b, p.copper_bounds(), r, m, |pt| {
            geom::track_near_pad(pt, pt, 0, r, p, true)
        }),
        Copper::Track(t) => paint_track(w, b, t, r, m),
        Copper::Via(v) => super::neck::paint_capsule(w, b, v.at, v.at, v.diameter_nm + 2 * r, m),
        _ => Ok(()),
    }
}
pub(super) fn net(o: Copper<'_>) -> u32 {
    match o {
        Copper::Pad(p) => p.net,
        Copper::Track(t) => t.net,
        Copper::Via(v) => v.net,
        _ => 0,
    }
}
pub(super) fn id(o: Copper<'_>) -> &str {
    match o {
        Copper::Pad(p) => &p.id,
        Copper::Track(t) => &t.id,
        Copper::Via(v) => &v.id,
        _ => "",
    }
}
pub(super) fn make_id(source: &str, net: u32, a: Point, b: Point, face: &str) -> String {
    let hash = Sha256::digest(format!("{source}/rail/{net}/{a:?}/{b:?}/{face}").as_bytes());
    let mut raw: [u8; 16] = hash[..16].try_into().unwrap();
    raw[6] = (raw[6] & 15) | 0x40;
    raw[8] = (raw[8] & 63) | 0x80;
    kicad_format::format_uuid_bytes(&raw)
}
pub(super) fn change(
    q: &Input,
    plan: &Output,
    report: &apply::DrcReport,
    states: &mut u64,
    work: &mut u64,
    original: &Input,
    deadline: Instant,
) -> Option<(Vec<Track>, Vec<Via>)> {
    let mut m = Meter {
        exp: 0,
        work: 0,
        max_exp: original.max_expansions - *states,
        max_work: original.limits.max_work - *work,
    };
    let route = (|| -> Result<Option<(Vec<Track>, Vec<Via>)>, Limit> {
        let Some(cfg) = original.board_design_settings.as_ref() else {
            return Ok(None);
        };
        let width = cfg.default_track_width_nm;
        let clear = cfg.default_clearance_nm;
        let diam = cfg.default_via_diameter_nm;
        let drill = cfg.default_via_drill_nm;
        let pitch = width.min(clear) / 5;
        if pitch <= 0 || diam <= 0 {
            return Ok(None);
        }
        let planes = q.zones.iter().map(|z| z.net).collect::<BTreeSet<_>>();
        let reported = report
            .unconnected_items
            .iter()
            .filter_map(|j| j["items"].as_array())
            .flatten()
            .filter_map(|v| v["uuid"].as_str())
            .collect::<BTreeSet<_>>();
        let mut candidates = Vec::new();
        for p in &q.pads {
            if !reported.contains(p.id.as_str()) || !planes.contains(&p.net) || p.layers.len() != 1
            {
                continue;
            }
            m.w(q.tracks.len() as u64 * 6)?;
            if q.tracks
                .iter()
                .any(|t| t.net == p.net && t.layer == p.layers[0] && geom::track_connects_pad(t, p))
            {
                continue;
            }
            if let Some(t) = plan
                .added_tracks
                .iter()
                .filter(|t| t.net != p.net && !t.locked && t.layer == p.layers[0])
                .min_by(|a, b| {
                    distance(a, p.at)
                        .total_cmp(&distance(b, p.at))
                        .then(a.id.cmp(&b.id))
                })
            {
                candidates.push((distance(t, p.at), p, t))
            }
        }
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
        let Some((_, pad, donor)) = candidates.first().copied() else {
            return Ok(None);
        };
        let layers = [
            pad.layers[0].clone(),
            q.layers
                .iter()
                .find(|l| **l != pad.layers[0])
                .ok_or(Limit)?
                .clone(),
        ];
        let nets = [pad.net, donor.net];
        let radius = (9 * diam).max(
            3 * (((donor.end[0] - donor.start[0]) as f64)
                .hypot((donor.end[1] - donor.start[1]) as f64) as i64),
        );
        let size = (2 * radius + pitch - 1) / pitch + 1;
        if size > 32767 || size * size > q.limits.max_search_entries as i64 {
            return Ok(None);
        }
        let w = Window {
            map: Map {
                nx: size as i32,
                ny: size as i32,
            },
            origin: pad.at.map(|c| c - radius),
            pitch,
        };
        let n = w.n();
        m.w(n as u64 * 10)?;
        let all = q
            .pads
            .iter()
            .map(Copper::Pad)
            .chain(
                q.tracks
                    .iter()
                    .filter(|t| t.id != donor.id)
                    .map(Copper::Track),
            )
            .chain(q.vias.iter().map(Copper::Via))
            .collect::<Vec<_>>();
        let rec: Vec<_> = all
            .iter()
            .copied()
            .filter(|o| net(*o) == pad.net && id(*o) != pad.id)
            .collect();
        // The native report identifies isolated pads. The donor can split into more
        // than two components, so compute the actual partitions after its withdrawal.
        let mut donor_items = all
            .iter()
            .copied()
            .filter(|o| net(*o) == donor.net)
            .collect::<Vec<_>>();
        for z in q.zones.iter().filter(|z| z.net == donor.net) {
            for f in &z.layer_fills {
                if let Some(l) = q.layers.iter().position(|l| l == &f.layer) {
                    for poly in &f.polygons {
                        donor_items.push(Copper::ZoneFill {
                            layer_idx: l,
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
        let _scope = budget.scope();
        let group_result = components::jumper_groups(q, &budget).and_then(|jumpers| {
            components::partition(donor_items, &q.layers, &budget, &jumpers, |_, _| true)
        });
        m.w(budget.used())?;
        let Ok(mut groups) = group_result else {
            return Ok(None);
        };
        for g in &mut groups {
            g.retain(|o| !id(*o).is_empty())
        }
        groups.retain(|g| !g.is_empty());
        groups.sort_by_key(|g| {
            (
                g.iter().filter(|o| matches!(o, Copper::Pad(_))).count(),
                g.len(),
                g.iter().map(|o| id(*o)).min().unwrap_or(""),
            )
        });
        if groups.len() != 3
            || groups
                .iter()
                .any(|g| !g.iter().any(|o| matches!(o, Copper::Pad(_))))
        {
            return Ok(None);
        }
        let ng = groups.len();
        let recipient = vec![vec![Copper::Pad(pad)], rec];
        let mut fields = Vec::new();
        let edge = w.boundaries(q, width, &mut m)?;
        let via_edge = w.boundaries(q, diam, &mut m)?;
        let stack = layers
            .iter()
            .map(|l| q.layers.iter().position(|v| v == l).ok_or(Limit))
            .collect::<Result<Vec<_>, _>>()?;
        let paint_collision = |o: Copper<'_>,
                               b: &mut [Vec<u8>],
                               route_net: Option<u32>,
                               m: &mut Meter|
         -> Result<(), Limit> {
            let foreign = Some(net(o)) != route_net;
            let faces = o.layer_mask(&q.layers);
            if foreign {
                for (i, &f) in stack.iter().enumerate() {
                    if faces & (1 << f) != 0 {
                        paint(&w, &mut b[i], o, width / 2 + clear + pitch / 2, m)?
                    }
                }
            }
            if faces != 0 && (foreign || matches!(o, Copper::Pad(_))) {
                paint(
                    &w,
                    &mut b[2],
                    o,
                    diam / 2 + if foreign { clear } else { 0 } + pitch / 2,
                    m,
                )?
            }
            if let Copper::Via(v) = o {
                let r = (drill + v.drill_nm) / 2 + cfg.min_hole_to_hole_nm + pitch;
                w.paint(&mut b[2], (v.at, v.at), r, m, |pt| {
                    geom::point_near_segment(pt, v.at, v.at, i128::from(2 * r), true)
                })?
            }
            Ok(())
        };
        let mut shared = vec![edge.clone(), edge, via_edge];
        m.w(n as u64)?;
        let mut local = Vec::new();
        for &o in &all {
            m.w(1)?;
            if nets.contains(&net(o)) {
                local.push(o)
            } else {
                paint_collision(o, &mut shared, None, &mut m)?
            }
        }
        for (i, layer) in layers.iter().enumerate() {
            let mask = if layer == "F.Cu" { "F.Mask" } else { "B.Mask" };
            for a in &q.mask_apertures {
                m.w(1)?;
                if a.layer == mask {
                    for (j, r) in [
                        (i, width / 2 + clear + pitch / 2),
                        (2, diam / 2 + clear + pitch / 2),
                    ] {
                        w.paint(&mut shared[j], a.copper_bounds(), r, &mut m, |pt| {
                            geom::track_near_mask(pt, pt, 0, r, a, true)
                        })?
                    }
                }
            }
        }
        for (route_net, parts) in nets.into_iter().zip([recipient, groups]) {
            let mut blocked = shared.clone();
            m.w(3 * n as u64)?;
            for &o in &local {
                m.w(1)?;
                paint_collision(o, &mut blocked, Some(route_net), &mut m)?
            }
            fields.append(&mut blocked);
            for g in parts {
                for layer in &layers {
                    let l = q.layers.iter().position(|a| a == layer).ok_or(Limit)?;
                    let mut b = vec![0; n];
                    for &o in &g {
                        m.w(1)?;
                        if o.layer_mask(&q.layers) & (1 << l) != 0 {
                            paint(&w, &mut b, o, 0, &mut m)?
                        }
                    }
                    fields.push(b);
                }
            }
        }

        let Some(paths) = super::rail_search::solve(
            &w.map,
            &fields,
            ng,
            ((width + clear + 2 * pitch - 1) / pitch) as i32,
            ((diam - width + 2 * pitch - 1) / (2 * pitch)) as i32,
            &mut m,
        )?
        else {
            return Ok(None);
        };
        let mut ts = plan.added_tracks.clone();
        ts.retain(|t| t.id != donor.id);
        let mut vs = plan.added_vias.clone();
        for (ix, path) in paths {
            let n = nets[ix];
            for e in path.windows(2) {
                let (x, y, z) = e[0];
                let (u, v, h) = e[1];
                let a = w.point((x, y));
                let b = w.point((u, v));
                if h == z && a != b {
                    ts.push(Track {
                        id: make_id(&q.source_id, n, a, b, &layers[z as usize]),
                        net: n,
                        start: a,
                        end: b,
                        width_nm: width,
                        locked: false,
                        layer: layers[z as usize].clone(),
                    })
                }
                if h != z {
                    if a != b {
                        return Ok(None);
                    }
                    vs.push(Via {
                        id: make_id(&q.source_id, n, a, b, "via"),
                        net: n,
                        at: a,
                        diameter_nm: diam,
                        drill_nm: drill,
                        start_layer: q.layers[0].clone(),
                        end_layer: q.layers[1].clone(),
                        kind: ViaKind::Through,
                        locked: false,
                    })
                }
            }
        }
        Ok(Some((ts, vs)))
    })();
    *states += m.exp;
    *work += m.work;
    route.ok().flatten()
}
