//! Join overlapping zone islands on opposite faces by moving short portions of generated tracks around a proposed stitching via. Both the via and replacement segments must fit local copper clearance.

use super::{
    neck::Window,
    neck_search::{Limit, Map, Meter},
    paired_exit::conflict,
    rail::{id, make_id, net},
    *,
};
use crate::{
    components::Copper,
    geometry as g,
    model::{Point, Track, Via, ViaKind},
};
type Bounds = (Point, Point);
fn bounds(points: &[Point]) -> Bounds {
    (
        std::array::from_fn(|k| points.iter().map(|p| p[k]).min().unwrap()),
        std::array::from_fn(|k| points.iter().map(|p| p[k]).max().unwrap()),
    )
}
fn close((a, b): Bounds, (c, d): Bounds, r: i64) -> bool {
    (0..2).all(|i| a[i] <= d[i] + r && c[i] <= b[i] + r)
}
fn options(
    q: &Input,
    t: &Track,
    v: &Via,
    other: &[(Copper<'_>, Bounds)],
    clear: i64,
    hole: i64,
    m: &mut Meter,
) -> Result<Vec<Vec<Track>>, Limit> {
    let src = t.start;
    let xy: [f64; 2] = std::array::from_fn(|i| (t.end[i] - src[i]) as f64);
    let len = xy[0].hypot(xy[1]);
    if len == 0. {
        return Ok(vec![]);
    }
    let tan = xy.map(|u| u / len);
    let norm = [-tan[1], tan[0]];
    let site = v.at;
    let dot = |a: [f64; 2]| (site[0] - src[0]) as f64 * a[0] + (site[1] - src[1]) as f64 * a[1];
    let proj = dot(tan);
    let dir = if dot(norm) > 0. { -1. } else { 1. };
    let mut out = Vec::new();
    let separation = (v.diameter_nm + t.width_nm) / 2 + clear;
    for mult in [1.03, 1.1, 1.21, 1.37] {
        for span in [0.37, 0.63, 1.05, 1.58, 2.1] {
            for side in [dir, -dir] {
                let space = span * separation as f64;
                if space > proj.min(len - proj) {
                    continue;
                }
                m.state()?;
                let waypoint = |sign: f64| {
                    std::array::from_fn(|i| {
                        site[i]
                            + (side * mult * separation as f64 * norm[i] + sign * space * tan[i])
                                .round() as i64
                    })
                };
                let coords = [src, waypoint(-1.), waypoint(1.), t.end];
                let mut route = Vec::new();
                let mut ok = true;
                for w in coords.windows(2) {
                    let mut seg = t.clone();
                    seg.start = w[0];
                    seg.end = w[1];
                    if conflict(Copper::Track(&seg), Copper::Via(v), clear, hole) {
                        ok = false;
                        break;
                    }
                    let b = Copper::Track(&seg).copper_bounds();
                    for &(o, bb) in other {
                        m.w(1)?;
                        if net(o) == t.net || !close(b, bb, clear) {
                            continue;
                        }
                        let hit = match o {
                            Copper::Pad(p) => {
                                q.layers
                                    .iter()
                                    .position(|a| *a == t.layer)
                                    .is_some_and(|f| o.layer_mask(&q.layers) & (1 << f) != 0)
                                    && g::track_near_pad(
                                        seg.start,
                                        seg.end,
                                        seg.width_nm,
                                        clear,
                                        p,
                                        true,
                                    )
                            }
                            _ => conflict(Copper::Track(&seg), o, clear, hole),
                        };
                        if hit {
                            ok = false;
                            break;
                        }
                    }
                    if !ok {
                        break;
                    }
                    let mask = if t.layer == "F.Cu" {
                        "F.Mask"
                    } else {
                        "B.Mask"
                    };
                    for ap in &q.mask_apertures {
                        m.w(1)?;
                        if ap.layer == mask
                            && close(b, ap.copper_bounds(), clear)
                            && g::track_near_mask(seg.start, seg.end, seg.width_nm, clear, ap, true)
                        {
                            ok = false;
                            break;
                        }
                    }
                    if !ok {
                        break;
                    }
                    seg.id = make_id(&q.source_id, t.net, seg.start, seg.end, &t.layer);
                    route.push(seg)
                }
                if ok {
                    out.push(route)
                }
            }
        }
    }
    Ok(out)
}
pub(super) fn change(
    q: &Input,
    original: &Input,
    plan: &Output,
    nets: &[u32],
    states: &mut u64,
    work: &mut u64,
) -> Option<(Vec<Track>, Vec<Via>)> {
    let mut m = Meter {
        exp: 0,
        work: 0,
        max_exp: original.max_expansions - *states,
        max_work: original.limits.max_work - *work,
    };
    let result = (|| -> Result<Option<(Vec<Track>, Vec<Via>)>, Limit> {
        let Some(cfg) = &q.board_design_settings else {
            return Ok(None);
        };
        if q.layers.len() != 2 {
            return Ok(None);
        }
        let diam = cfg.default_via_diameter_nm;
        let drill = cfg.default_via_drill_nm;
        let clear = cfg.default_clearance_nm;
        let pitch = (clear.min(cfg.default_track_width_nm) / 5).max(1);
        let all = q
            .pads
            .iter()
            .map(Copper::Pad)
            .chain(q.tracks.iter().map(Copper::Track))
            .chain(q.vias.iter().map(Copper::Via))
            .map(|o| (o, o.copper_bounds()))
            .collect::<Vec<_>>();
        let generated = plan
            .added_tracks
            .iter()
            .filter(|t| !t.locked)
            .map(|t| t.id.as_str())
            .collect::<BTreeSet<_>>();
        for &n in nets {
            let mut small = Vec::new();
            let mut big = Vec::new();
            for z in q.zones.iter().filter(|z| z.net == n) {
                for f in &z.layer_fills {
                    let Some(face) = q.layers.iter().position(|l| *l == f.layer) else {
                        continue;
                    };
                    for p in &f.polygons {
                        if p.outer.is_empty() {
                            continue;
                        }
                        let bb = bounds(&p.outer);
                        let inside = |at: Point, m: &mut Meter| -> Result<bool, Limit> {
                            if !close((at, at), bb, 0) {
                                return Ok(false);
                            }
                            m.w(
                                (p.outer.len() + p.holes.iter().map(Vec::len).sum::<usize>())
                                    as u64,
                            )?;
                            Ok(g::point_in_polygon_with_holes(at, &p.outer, &p.holes))
                        };
                        let mut pad = false;
                        let mut wired = false;
                        for &(o, ob) in &all {
                            if net(o) != n
                                || o.layer_mask(&q.layers) & (1 << face) == 0
                                || !close(bb, ob, 0)
                            {
                                continue;
                            }
                            match o {
                                Copper::Track(t) => {
                                    if inside(t.start, &mut m)? || inside(t.end, &mut m)? {
                                        wired = true;
                                        break;
                                    }
                                }
                                Copper::Via(v) => {
                                    if inside(v.at, &mut m)? {
                                        wired = true;
                                        break;
                                    }
                                }
                                Copper::Pad(j) => {
                                    if !pad && inside(j.at, &mut m)? {
                                        pad = true
                                    }
                                }
                                _ => (),
                            }
                        }
                        if wired {
                            big.push((p, bb, face))
                        } else if pad {
                            small.push((p, bb, face))
                        }
                    }
                }
            }
            for (poly, bb, face) in small {
                let dims: [i64; 2] = std::array::from_fn(|i| (bb.1[i] - bb.0[i]) / pitch + 3);
                if dims[0] * dims[1] > q.limits.max_search_entries as i64 {
                    continue;
                }
                let w = Window {
                    map: Map {
                        nx: dims[0] as i32,
                        ny: dims[1] as i32,
                    },
                    origin: bb.0,
                    pitch,
                };
                let a = w.islands(std::slice::from_ref(poly), &mut m)?;
                let mut b = vec![false; w.n()];
                for &(other, obox, f) in &big {
                    if f == face || !close(bb, obox, 0) {
                        continue;
                    }
                    let pixels = w.islands(std::slice::from_ref(other), &mut m)?;
                    for (v, p) in b.iter_mut().zip(pixels) {
                        *v |= p != 0
                    }
                }
                let visible = all
                    .iter()
                    .filter(|(_, ob)| close(*ob, bb, diam + clear))
                    .copied()
                    .collect::<Vec<_>>();
                let mut proposals = Vec::new();
                for i in 0..w.n() {
                    if !b[i] || a[i] == 0 {
                        continue;
                    }
                    let at = w.point((i as i32 % w.map.nx, i as i32 / w.map.nx));
                    let v = Via {
                        id: String::new(),
                        at,
                        net: n,
                        diameter_nm: diam,
                        drill_nm: drill,
                        start_layer: q.layers[0].clone(),
                        end_layer: q.layers[1].clone(),
                        kind: ViaKind::Through,
                        locked: false,
                    };
                    let mut obs = Vec::new();
                    let mut legal = true;
                    for &(o, ob) in &visible {
                        m.w(1)?;
                        if !close(ob, (at, at), diam / 2 + clear + pitch / 2) {
                            continue;
                        }
                        match o {
                            Copper::Pad(p) => {
                                if g::track_near_pad(
                                    at,
                                    at,
                                    diam,
                                    if n == p.net {
                                        pitch / 2
                                    } else {
                                        clear + pitch / 2
                                    },
                                    p,
                                    true,
                                ) {
                                    legal = false;
                                    break;
                                }
                            }
                            Copper::Via(x) => {
                                if conflict(
                                    Copper::Via(x),
                                    Copper::Via(&v),
                                    clear,
                                    cfg.min_hole_to_hole_nm,
                                ) {
                                    legal = false;
                                    break;
                                }
                            }
                            Copper::Track(t) => {
                                if t.net != n
                                    && conflict(
                                        Copper::Track(t),
                                        Copper::Via(&v),
                                        clear + pitch / 2,
                                        0,
                                    )
                                {
                                    if !generated.contains(t.id.as_str()) || obs.len() >= 2 {
                                        legal = false;
                                        break;
                                    }
                                    obs.push(t)
                                }
                            }
                            _ => (),
                        }
                    }
                    if legal {
                        proposals.push((obs.len(), i, obs, v))
                    }
                }
                proposals.sort_by_key(|p| (p.0, p.1));
                for (_, _, obs, mut v) in proposals {
                    if obs.is_empty() || obs.len() > 2 {
                        continue;
                    }
                    let obounds = obs
                        .iter()
                        .map(|&t| Copper::Track(t).copper_bounds())
                        .collect::<Vec<_>>();
                    let nearby = all
                        .iter()
                        .filter(|(o, b)| {
                            !obs.iter().any(|t| t.id == id(*o))
                                && obounds.iter().any(|bb| close(*bb, *b, 2 * (diam + clear)))
                        })
                        .copied()
                        .collect::<Vec<_>>();
                    let x = options(
                        q,
                        obs[0],
                        &v,
                        &nearby,
                        clear,
                        cfg.min_hole_to_hole_nm,
                        &mut m,
                    )?;
                    if x.is_empty() {
                        continue;
                    }
                    let y = if obs.len() == 2 {
                        options(
                            q,
                            obs[1],
                            &v,
                            &nearby,
                            clear,
                            cfg.min_hole_to_hole_nm,
                            &mut m,
                        )?
                    } else {
                        vec![vec![]]
                    };
                    for r in &x {
                        for s in &y {
                            m.w((r.len() * s.len() + 1) as u64)?;
                            if r.iter().any(|t| {
                                s.iter().any(|u| {
                                    t.net != u.net
                                        && conflict(Copper::Track(t), Copper::Track(u), clear, 0)
                                })
                            }) {
                                continue;
                            }
                            let mut ts = plan.added_tracks.clone();
                            ts.retain(|t| !obs.iter().any(|u| u.id == t.id));
                            ts.extend_from_slice(r);
                            ts.extend_from_slice(s);
                            v.id = make_id(&q.source_id, n, v.at, v.at, "shove-via");
                            let mut vs = plan.added_vias.clone();
                            vs.push(v);
                            return Ok(Some((ts, vs)));
                        }
                    }
                }
            }
        }
        Ok(None)
    })();
    *states += m.exp;
    *work += m.work;
    result.ok().flatten()
}
