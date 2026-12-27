//! Zone resolution and deterministic thermal-spoke protection corridors.
use crate::{
    geometry,
    model::{
        DrillShape, GraphicShape, Input, OutlinePolygon, Pad, PadZoneConnection, Point, Shape,
        Zone, ZoneConnection, MAX_NM,
    },
    rules::{DruItemKind, EffectiveRules},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResolvedPadZoneConnection {
    None,
    Thermal,
    Solid,
}

pub(crate) fn resolve_pad_zone_connection(pad: &Pad, zone: &Zone) -> ResolvedPadZoneConnection {
    let is_pth = pad.drill.is_some();
    let resolve_zone_conn = |zc: ZoneConnection| match zc {
        ZoneConnection::None => ResolvedPadZoneConnection::None,
        ZoneConnection::Thermal => ResolvedPadZoneConnection::Thermal,
        ZoneConnection::Solid => ResolvedPadZoneConnection::Solid,
        ZoneConnection::ThtThermal => {
            if is_pth {
                ResolvedPadZoneConnection::Thermal
            } else {
                ResolvedPadZoneConnection::Solid
            }
        }
    };
    match pad.zone_connection {
        PadZoneConnection::Inherited => resolve_zone_conn(zone.connection),
        PadZoneConnection::None => ResolvedPadZoneConnection::None,
        PadZoneConnection::Thermal => ResolvedPadZoneConnection::Thermal,
        PadZoneConnection::Solid => ResolvedPadZoneConnection::Solid,
        PadZoneConnection::ThtThermal => {
            if is_pth {
                ResolvedPadZoneConnection::Thermal
            } else {
                ResolvedPadZoneConnection::Solid
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SpokeCorridor {
    pub layer_idx: usize,
    pub net: u32,
    pub local_clearance_nm: i64,
    pub verts: [Point; 4],
}

pub(crate) fn zone_contains_point(zone: &Zone, pt: Point) -> bool {
    if geometry::point_in_polygon_with_holes(pt, &zone.outer, &zone.holes) {
        return true;
    }
    zone.extra_polygons
        .iter()
        .any(|p| geometry::point_in_polygon_with_holes(pt, &p.outer, &p.holes))
}

fn zone_fill_polys_on_layer<'a>(zone: &'a Zone, layer_name: &str) -> &'a [OutlinePolygon] {
    zone.layer_fills
        .iter()
        .find(|lf| lf.layer == layer_name)
        .map_or(&[], |lf| lf.polygons.as_slice())
}

fn pad_min_side_nm(pad: &Pad) -> i64 {
    match &pad.shape {
        Shape::Union { .. } => unreachable!("compound pad thermal spokes are unsupported"),
        Shape::Circle { radius_nm } => radius_nm.saturating_mul(2),
        Shape::Rect { half_size_nm } | Shape::RoundRect { half_size_nm, .. } => {
            half_size_nm[0].min(half_size_nm[1]).saturating_mul(2)
        }
        Shape::BoxExact { half_size_2x, .. } => half_size_2x[0].min(half_size_2x[1]),
        Shape::Capsule { width_nm, .. } => *width_nm,
        Shape::ConvexPolygon {
            vertices,
            radius_nm,
        } => {
            if vertices.len() < 3 {
                let (lo, hi) = pad.copper_bounds();
                return (hi[0] - lo[0]).min(hi[1] - lo[1]);
            }
            let n = vertices.len();
            let mut min_w = f64::INFINITY;
            for i in 0..n {
                let dx = (vertices[(i + 1) % n][0] - vertices[i][0]) as f64;
                let dy = (vertices[(i + 1) % n][1] - vertices[i][1]) as f64;
                let len = (dx * dx + dy * dy).sqrt();
                if len < 1e-9 {
                    continue;
                }
                let (nx, ny) = (-dy / len, dx / len);
                let mut lo = f64::INFINITY;
                let mut hi = f64::NEG_INFINITY;
                for v in vertices {
                    let p = v[0] as f64 * nx + v[1] as f64 * ny;
                    lo = lo.min(p);
                    hi = hi.max(p);
                }
                min_w = min_w.min(hi - lo + 2.0 * (*radius_nm as f64));
            }
            if min_w.is_finite() {
                min_w.floor().max(0.0) as i64
            } else {
                let (lo, hi) = pad.copper_bounds();
                (hi[0] - lo[0]).min(hi[1] - lo[1])
            }
        }
    }
}

fn dir_unit_kicad(ang_mdeg: i64) -> (f64, f64) {
    let norm = ang_mdeg.rem_euclid(360_000);
    match norm {
        0 => (1.0, 0.0),
        90_000 => (0.0, -1.0),
        180_000 => (-1.0, 0.0),
        270_000 => (0.0, 1.0),
        _ => {
            let rad = (norm as f64 / 1000.0).to_radians();
            (rad.cos(), -rad.sin())
        }
    }
}

fn ray_exit_poly(pts: &[(f64, f64)], cx: f64, cy: f64, dx: f64, dy: f64) -> f64 {
    let mut best = 0.0f64;
    let n = pts.len();
    for i in 0..n {
        let (x1, y1) = pts[i];
        let (x2, y2) = pts[(i + 1) % n];
        let ex = x2 - x1;
        let ey = y2 - y1;
        let den = dx * ey - dy * ex;
        if den.abs() < 1e-12 {
            continue;
        }
        let t = ((x1 - cx) * ey - (y1 - cy) * ex) / den;
        let u = ((x1 - cx) * dy - (y1 - cy) * dx) / den;
        if t > 0.0 && (-1e-9..=1.0 + 1e-9).contains(&u) {
            best = best.max(t);
        }
    }
    best
}

fn box_reach_and_exit(hx: f64, hy: f64, r: f64, dx: f64, dy: f64) -> (f64, f64) {
    let chx = (hx - r).max(0.0);
    let chy = (hy - r).max(0.0);
    let reach = chx * dx.abs() + chy * dy.abs() + r;
    if r <= 0.0 {
        let tx = if dx.abs() > 1e-12 {
            hx / dx.abs()
        } else {
            f64::INFINITY
        };
        let ty = if dy.abs() > 1e-12 {
            hy / dy.abs()
        } else {
            f64::INFINITY
        };
        return (reach, tx.min(ty));
    }
    let mut pts = Vec::with_capacity(32);
    for (sx, sy, a0) in [
        (chx, chy, 0.0f64),
        (-chx, chy, std::f64::consts::FRAC_PI_2),
        (-chx, -chy, std::f64::consts::PI),
        (chx, -chy, 3.0 * std::f64::consts::FRAC_PI_2),
    ] {
        for s in 0..=8 {
            let a = a0 + (s as f64) * (std::f64::consts::FRAC_PI_2 / 8.0);
            pts.push((sx + r * a.cos(), sy + r * a.sin()));
        }
    }
    let exit = ray_exit_poly(&pts, 0.0, 0.0, dx, dy);
    (reach, if exit > 0.0 { exit } else { reach })
}

fn pad_reach_and_exit(pad: &Pad, cx: f64, cy: f64, dx: f64, dy: f64) -> (f64, f64) {
    match &pad.shape {
        Shape::Union { .. } => unreachable!("compound pad thermal spokes are unsupported"),
        Shape::Circle { radius_nm } => (*radius_nm as f64, *radius_nm as f64),
        Shape::Rect { half_size_nm } => {
            box_reach_and_exit(half_size_nm[0] as f64, half_size_nm[1] as f64, 0.0, dx, dy)
        }
        Shape::RoundRect {
            half_size_nm,
            radius_nm,
        } => box_reach_and_exit(
            half_size_nm[0] as f64,
            half_size_nm[1] as f64,
            *radius_nm as f64,
            dx,
            dy,
        ),
        Shape::BoxExact {
            half_size_2x,
            radius_2x,
            ..
        } => box_reach_and_exit(
            half_size_2x[0] as f64 / 2.0,
            half_size_2x[1] as f64 / 2.0,
            *radius_2x as f64 / 2.0,
            dx,
            dy,
        ),
        Shape::Capsule {
            start_nm,
            end_nm,
            width_nm,
        } => {
            let r = *width_nm as f64 / 2.0;
            let p1 = (start_nm[0] as f64 - cx) * dx + (start_nm[1] as f64 - cy) * dy;
            let p2 = (end_nm[0] as f64 - cx) * dx + (end_nm[1] as f64 - cy) * dy;
            let reach = p1.max(p2) + r;
            let sx = end_nm[0] as f64 - start_nm[0] as f64;
            let sy = end_nm[1] as f64 - start_nm[1] as f64;
            let slen = (sx * sx + sy * sy).sqrt();
            if slen < 1e-9 {
                return (r, r);
            }
            let ux = sx / slen;
            let uy = sy / slen;
            let nx = -uy;
            let ny = ux;
            let base_ang = uy.atan2(ux);
            let mut pts = Vec::with_capacity(20);
            for s in 0..=8 {
                let a = base_ang - std::f64::consts::FRAC_PI_2
                    + (s as f64) * (std::f64::consts::PI / 8.0);
                pts.push((
                    end_nm[0] as f64 + r * a.cos(),
                    end_nm[1] as f64 + r * a.sin(),
                ));
            }
            for s in 0..=8 {
                let a = base_ang
                    + std::f64::consts::FRAC_PI_2
                    + (s as f64) * (std::f64::consts::PI / 8.0);
                pts.push((
                    start_nm[0] as f64 + r * a.cos(),
                    start_nm[1] as f64 + r * a.sin(),
                ));
            }
            let _ = (nx, ny);
            let exit = ray_exit_poly(&pts, cx, cy, dx, dy);
            (reach, if exit > 0.0 { exit } else { reach })
        }
        Shape::ConvexPolygon {
            vertices,
            radius_nm,
        } => {
            let r = *radius_nm as f64;
            let reach = vertices
                .iter()
                .map(|v| (v[0] as f64 - cx) * dx + (v[1] as f64 - cy) * dy)
                .fold(0.0f64, f64::max)
                + r;
            let pts: Vec<(f64, f64)> = vertices
                .iter()
                .map(|v| (v[0] as f64, v[1] as f64))
                .collect();
            let exit = ray_exit_poly(&pts, cx, cy, dx, dy) + r;
            (reach, if exit > 0.0 { exit.min(reach) } else { reach })
        }
    }
}

fn pad_near_convex_poly(pad: &Pad, clearance: i64, verts: &[Point; 4]) -> bool {
    if geometry::point_in_convex_poly(pad.copper_center(), verts) {
        return true;
    }
    let n = verts.len();
    for i in 0..n {
        if geometry::track_near_pad(verts[i], verts[(i + 1) % n], 0, clearance, pad, false) {
            return true;
        }
    }
    false
}

fn corridor_conflicts_with_existing_copper(
    input: &Input,
    layer_idx: usize,
    layer_name: &str,
    layers: &[String],
    rules: &EffectiveRules,
    zone: &Zone,
    verts: &[Point; 4],
) -> bool {
    let z_clr = (zone.local_clearance_nm > 0).then_some(zone.local_clearance_nm);
    let max_clearance = rules.max_pair_clearance_nm.max(zone.local_clearance_nm);
    let mut lo = verts[0];
    let mut hi = verts[0];
    for v in &verts[1..] {
        for k in 0..2 {
            lo[k] = lo[k].min(v[k]);
            hi[k] = hi[k].max(v[k]);
        }
    }
    let near = |(min, max): (Point, Point), gap: i64| {
        (0..2).all(|k| min[k] <= hi[k].saturating_add(gap) && max[k] >= lo[k].saturating_sub(gap))
    };
    for pad in &input.pads {
        if pad.net == zone.net
            || !near(
                pad.copper_bounds(),
                max_clearance.max(pad.local_clearance_nm.unwrap_or(0)),
            )
        {
            continue;
        }
        let on_layer = if pad.layers.is_empty() {
            layer_name == input.layer
        } else {
            pad.layers.iter().any(|l| l == layer_name)
        };
        if !on_layer {
            continue;
        }
        let clr = rules
            .pair_clearance(
                pad.net,
                DruItemKind::pad(pad),
                zone.net,
                DruItemKind::Zone,
                layer_name,
                z_clr,
            )
            .max(pad.local_clearance_nm.unwrap_or(0));
        if pad_near_convex_poly(pad, clr, verts) {
            return true;
        }
    }
    for trk in &input.tracks {
        if trk.net == zone.net
            || trk.layer != layer_name
            || !near(trk.copper_bounds(), max_clearance)
        {
            continue;
        }
        let clr = rules.pair_clearance(
            trk.net,
            DruItemKind::Track,
            zone.net,
            DruItemKind::Zone,
            layer_name,
            z_clr,
        );
        if geometry::track_near_convex_poly(trk.start, trk.end, trk.width_nm, clr, verts, 0, false)
        {
            return true;
        }
    }
    for via in &input.vias {
        if via.net == zone.net
            || !near(
                crate::components::Copper::Via(via).copper_bounds(),
                max_clearance,
            )
        {
            continue;
        }
        let Some(s_idx) = layers.iter().position(|l| l == &via.start_layer) else {
            continue;
        };
        let Some(e_idx) = layers.iter().position(|l| l == &via.end_layer) else {
            continue;
        };
        if !(s_idx..=e_idx).contains(&layer_idx) {
            continue;
        }
        let clr = rules.pair_clearance_on_layer(
            (via.net, DruItemKind::Via, &layers[s_idx..=e_idx]),
            (zone.net, DruItemKind::Zone, &[]),
            layer_name,
            z_clr,
        );
        if geometry::track_near_convex_poly(via.at, via.at, via.diameter_nm, clr, verts, 0, false) {
            return true;
        }
    }
    for hole in &input.holes {
        if hole.net == zone.net && zone.net != 0 {
            continue;
        }
        let clr = rules.pair_hole_clearance(
            zone.net,
            DruItemKind::Zone,
            std::slice::from_ref(&layer_name.to_owned()),
            hole.net,
            DruItemKind::Hole,
            layers,
        );
        let hit = match hole.shape {
            DrillShape::Circle { diameter_nm } => geometry::track_near_convex_poly(
                hole.at,
                hole.at,
                diameter_nm,
                clr,
                verts,
                0,
                false,
            ),
            DrillShape::Capsule {
                start_nm,
                end_nm,
                width_nm,
            } => geometry::track_near_convex_poly(start_nm, end_nm, width_nm, clr, verts, 0, false),
        };
        if hit {
            return true;
        }
    }
    for g in &input.graphics {
        if g.net == zone.net || g.layer != layer_name {
            continue;
        }
        let clr = rules.pair_clearance(
            g.net,
            DruItemKind::Graphic,
            zone.net,
            DruItemKind::Zone,
            layer_name,
            z_clr,
        );
        let hit = match &g.shape {
            GraphicShape::Segment {
                start,
                end,
                width_nm,
            } => geometry::track_near_convex_poly(*start, *end, *width_nm, clr, verts, 0, false),
            GraphicShape::Arc {
                start,
                mid,
                end,
                width_nm,
            } => {
                let (chords, sag) = geometry::arc_to_conservative_chords(*start, *mid, *end);
                chords.windows(2).any(|w| {
                    geometry::track_near_convex_poly(
                        w[0],
                        w[1],
                        *width_nm,
                        clr + sag,
                        verts,
                        0,
                        false,
                    )
                })
            }
            GraphicShape::Circle {
                center,
                radius_nm,
                width_nm,
                filled,
            } => {
                if *filled {
                    geometry::track_near_convex_poly(
                        *center,
                        *center,
                        2 * radius_nm + width_nm,
                        clr,
                        verts,
                        0,
                        false,
                    )
                } else {
                    let n = verts.len();
                    (0..n).any(|i| {
                        geometry::track_near_circle(
                            verts[i],
                            verts[(i + 1) % n],
                            0,
                            clr,
                            *center,
                            *radius_nm,
                            *width_nm,
                            false,
                            false,
                        )
                    })
                }
            }
            GraphicShape::Polygon {
                outer,
                holes,
                width_nm,
                filled,
            } => {
                let n = verts.len();
                let gap2 = i128::from(*width_nm) + 2 * i128::from(clr);
                let ring_hit = |ring: &[Point]| {
                    let m = ring.len();
                    (0..n).any(|i| {
                        (0..m).any(|j| {
                            geometry::segments_near(
                                verts[i],
                                verts[(i + 1) % n],
                                ring[j],
                                ring[(j + 1) % m],
                                gap2,
                                false,
                            )
                        })
                    })
                };
                ring_hit(outer)
                    || holes.iter().any(|h| ring_hit(h))
                    || (*filled
                        && (verts
                            .iter()
                            .any(|&p| geometry::point_in_polygon_with_holes(p, outer, holes))
                            || outer
                                .iter()
                                .any(|&p| geometry::point_in_convex_poly(p, verts))))
            }
        };
        if hit {
            return true;
        }
    }
    false
}

// A thermal that enters a narrow neck needs a continuous connection to the
// surrounding pour. Protect its original thin copper on the receiving side.
fn thermal_feed_corridors(
    tip: Point,
    center: Point,
    width: i64,
    gap: i64,
    fills: &[OutlinePolygon],
    index: Option<&[geometry::PolygonRows]>,
    work: &crate::budget::WorkBudget,
) -> Result<Vec<[Point; 4]>, crate::Failure> {
    let step = (width / 2).max(1);
    let radius = (gap * 3 + width * 2).min(16 * step);
    let count = radius / step;
    // Adjacent samples share scanlines. Clip each landing range to the
    // local window before storing it, including the transverse width probes.
    let probe = gap + width;
    let vertices = |polys: &[OutlinePolygon]| {
        polys
            .iter()
            .map(|p| p.outer.len() + p.holes.iter().map(Vec::len).sum::<usize>())
            .sum::<usize>()
    };
    let size = vertices(fills);
    let rings = fills.len() + fills.iter().map(|p| p.holes.len()).sum::<usize>();
    let capacity = work.limits().max_search_entries;
    // The support probes have already indexed these contours. Reuse the
    // index when there is room for the crossings, cuts and intermediate
    // intervals of a whole row. Keep the strip fallback for small limits.
    let scratch = 8 * size + rings;
    let index = index.filter(|rows| rows.len() == fills.len() && size > 32 && scratch <= capacity);
    // Every probe, including transverse ones, lies within this closed band.
    // Filter the contour once before scanning the individual rows.
    let mut band = None;
    if index.is_none() && size > 32 && 2 * size + rings <= capacity {
        work.charge((3 * size + rings) as u64)?;
        let reach = radius + probe;
        let local: Vec<_> = fills
            .iter()
            .map(|p| geometry::horizontal_band(p, tip[1] - reach, tip[1] + reach))
            .filter(|p| !p.outer.is_empty())
            .collect();
        let kept = vertices(&local);
        // A sample row can query itself and two offsets in either direction.
        // Each retained vertex contributes at most one crossing and one
        // boundary cut. Leave room for all rows or use the original contours.
        let max_rows = 5 * (2 * count as usize + 1);
        if kept + rings + max_rows * (1 + 2 * kept) <= capacity {
            band = Some((local, kept));
        }
    }
    let (fills, vertices, mut entries) = match &band {
        Some((local, kept)) => (local.as_slice(), *kept, *kept + rings),
        None => (fills, size, 0),
    };
    let mut rows = std::collections::BTreeMap::new();
    let mut inside = |p: Point| -> Result<bool, crate::Failure> {
        debug_assert!(p[1].abs_diff(tip[1]) <= (radius + probe) as u64);
        if let std::collections::btree_map::Entry::Vacant(slot) = rows.entry(p[1]) {
            let window = (tip[0] - radius - probe, tip[0] + radius + probe);
            let intervals: Vec<_> =
                if let Some(index) = index.filter(|_| entries + scratch <= capacity) {
                    let mut found = Vec::new();
                    for (rows, poly) in index.iter().zip(fills) {
                        found.extend(rows.horizontal_landings(poly, p[1], window, work)?);
                    }
                    found
                } else {
                    work.charge(vertices as u64 * (1 + vertices.max(1).ilog2() as u64))?;
                    fills
                        .iter()
                        .flat_map(|poly| geometry::fill_landing_ranges(poly, 0, p[1]))
                        .filter(|&(lo, hi)| hi >= window.0 && lo <= window.1)
                        .collect()
                };
            entries += 1 + intervals.len();
            work.search_storage(entries)?;
            slot.insert(intervals);
        }
        let intervals = &rows[&p[1]];
        work.charge(1 + intervals.len() as u64)?;
        Ok(intervals.iter().any(|&(lo, hi)| lo <= p[0] && p[0] <= hi))
    };
    let mut out = Vec::new();
    for y in -count..=count {
        let mut first = None;
        for x in -count..=count + 1 {
            let dx = x * step;
            let dy = y * step;
            let p = [tip[0] + dx, tip[1] + dy];
            let within = x * x + y * y <= count * count
                && (i128::from(dx) * i128::from(tip[0] - center[0])
                    + i128::from(dy) * i128::from(tip[1] - center[1])
                    >= -i128::from(width)
                        * i128::from((tip[0] - center[0]).abs() + (tip[1] - center[1]).abs()));
            let mut thin = false;
            if within && inside(p)? {
                for (u, v) in [(1, 0), (0, 1), (1, 1), (-1, 1)] {
                    let distance = if u != 0 && v != 0 {
                        (gap + width) / 2
                    } else {
                        gap + width / 2
                    };
                    if !inside([p[0] + distance * u, p[1] + distance * v])?
                        && !inside([p[0] - distance * u, p[1] - distance * v])?
                    {
                        thin = true;
                        break;
                    }
                }
            }
            if thin {
                first.get_or_insert(p[0] - step / 2);
            } else if let Some(left) = first.take() {
                let right = p[0] - step / 2;
                let lo = p[1] - step / 2;
                let hi = lo + step;
                out.push([[left, lo], [right, lo], [right, hi], [left, hi]]);
            }
        }
    }
    Ok(out)
}

/// Require strict containment in one piece of actual fill. For a convex
/// core one interior corner suffices if the perimeter never touches a
/// ring and no hole lies wholly inside the core.
fn filled_spoke_core(
    core: &[Point; 4],
    fills: &[OutlinePolygon],
    work: &crate::budget::WorkBudget,
) -> Result<bool, crate::Failure> {
    if !geometry::is_ccw_convex_polygon(core) {
        return Ok(false);
    }
    for poly in fills {
        work.charge(1 + poly.holes.len() as u64)?;
        let vertices = poly.outer.len() + poly.holes.iter().map(Vec::len).sum::<usize>();
        work.charge(vertices as u64 * (1 + core.len() as u64))?;
        if geometry::point_in_polygon_with_holes(core[0], &poly.outer, &poly.holes)
            && !geometry::rings_cross(core, &poly.outer)
            && !poly.holes.iter().any(|ring| {
                geometry::point_in_convex_poly(ring[0], core) || geometry::rings_cross(core, ring)
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn plan_spoke_corridors(
    input: &Input,
    layers: &[String],
    rules: &EffectiveRules,
    work: &crate::budget::WorkBudget,
    measured_draft: bool,
) -> Result<Vec<SpokeCorridor>, crate::Failure> {
    if input.zones.is_empty() {
        return Ok(Vec::new());
    }
    let min_spokes = rules.minimums.min_resolved_spokes.unwrap_or(2) as usize;
    if min_spokes == 0 {
        return Ok(Vec::new());
    }
    let max_error_nm = rules.minimums.max_error_nm.unwrap_or(5_000);

    let mut zone_order: Vec<usize> = (0..input.zones.len()).collect();
    zone_order.sort_by_key(|&i| (std::cmp::Reverse(input.zones[i].priority), i));

    let mut out = Vec::new();
    for (l_idx, l_name) in layers.iter().enumerate() {
        // All thermal tips and their 24 support samples query the same fill.
        // Build the index only for zones with a thermal pad on this layer.
        let rows: Vec<std::cell::OnceCell<Vec<geometry::PolygonRows>>> =
            (0..input.zones.len()).map(|_| Default::default()).collect();
        for pad in &input.pads {
            if pad.net == 0 {
                continue;
            }
            let pad_on_layer = if pad.layers.is_empty() {
                l_name == &input.layer
            } else {
                pad.layers.iter().any(|l| l == l_name)
            };
            if !pad_on_layer {
                continue;
            }
            let pad_center = pad.copper_center();
            let Some(&z_idx) = zone_order.iter().find(|&&zi| {
                let z = &input.zones[zi];
                z.net == pad.net
                    && z.refillable
                    && z.layers.iter().any(|zl| zl == l_name)
                    && zone_contains_point(z, pad_center)
            }) else {
                continue;
            };
            let zone = &input.zones[z_idx];
            if resolve_pad_zone_connection(pad, zone) != ResolvedPadZoneConnection::Thermal {
                continue;
            }
            let gap = pad.thermal_gap_nm.unwrap_or(zone.thermal_gap_nm);
            let spoke_w_raw = pad
                .thermal_spoke_width_nm
                .unwrap_or(zone.thermal_spoke_width_nm);
            let spoke_w = spoke_w_raw.min(pad_min_side_nm(pad));
            if spoke_w < zone.min_thickness_nm || spoke_w <= 0 {
                continue;
            }
            let default_spoke_angle_mdeg = match pad.shape {
                Shape::Circle { .. } => 45_000,
                Shape::BoxExact {
                    half_size_2x,
                    radius_2x,
                    ..
                } if half_size_2x[0] == half_size_2x[1] && half_size_2x[0] == radius_2x => 45_000,
                _ => 90_000,
            };
            let spoke_angle_mdeg = pad
                .thermal_spoke_angle_mdeg
                .unwrap_or(default_spoke_angle_mdeg);
            let fill_polys = zone_fill_polys_on_layer(zone, l_name);
            let in_fill = |p: Point| {
                rows[z_idx]
                    .get_or_init(|| fill_polys.iter().map(geometry::PolygonRows::new).collect())
                    .iter()
                    .zip(fill_polys)
                    .any(|(index, poly)| index.contains(p, poly))
            };
            let cx = pad_center[0] as f64;
            let cy = pad_center[1] as f64;
            let half_w = spoke_w as f64 / 2.0;

            struct Candidate {
                k: usize,
                score: usize,
                tip: Point,
                verts: [Point; 4],
            }
            let mut eligible: Vec<Candidate> = Vec::new();
            let mut clipped = Vec::new();
            for k in 0..4 {
                let ang_mdeg = pad.orientation_mdeg + spoke_angle_mdeg + (k as i64) * 90_000;
                let (dx, dy) = dir_unit_kicad(ang_mdeg);
                let (nx, ny) = (-dy, dx);
                let (reach, edge) = pad_reach_and_exit(pad, cx, cy, dx, dy);
                let start = edge.max(0.0);
                let end = reach + (gap + zone.min_thickness_nm + max_error_nm) as f64;
                if end <= start + 1.0 {
                    continue;
                }
                let test_dist =
                    reach + gap as f64 + max_error_nm as f64 + zone.min_thickness_nm as f64 / 2.0;
                let test_pt = [
                    (cx + dx * test_dist).round() as i64,
                    (cy + dy * test_dist).round() as i64,
                ];
                let live = if zone.filled {
                    in_fill(test_pt)
                } else {
                    zone_contains_point(zone, test_pt)
                        && !input.rule_areas.iter().any(|ra| {
                            ra.no_zone_fills
                                && ra.layers.iter().any(|l| l == l_name)
                                && (geometry::point_in_polygon_with_holes(
                                    test_pt, &ra.outer, &ra.holes,
                                ) || ra.extra_polygons.iter().any(|ep| {
                                    geometry::point_in_polygon_with_holes(
                                        test_pt, &ep.outer, &ep.holes,
                                    )
                                }))
                        })
                };
                if !live {
                    continue;
                }
                let mk_pt = |s: f64, h: f64| -> Point {
                    [
                        (cx + dx * s + nx * h)
                            .round()
                            .clamp(-MAX_NM as f64, MAX_NM as f64) as i64,
                        (cy + dy * s + ny * h)
                            .round()
                            .clamp(-MAX_NM as f64, MAX_NM as f64) as i64,
                    ]
                };
                let corridor = |half: f64| {
                    [
                        mk_pt(start, -half),
                        mk_pt(end, -half),
                        mk_pt(end, half),
                        mk_pt(start, half),
                    ]
                };
                let verts = corridor(half_w);
                if !geometry::is_ccw_convex_polygon(&verts) {
                    continue;
                }
                if corridor_conflicts_with_existing_copper(
                    input, l_idx, l_name, layers, rules, zone, &verts,
                ) {
                    if zone.filled
                        && gap > 0
                        && zone.min_thickness_nm > 0
                        && zone.min_thickness_nm < spoke_w
                    {
                        clipped.push(corridor(0.5 * zone.min_thickness_nm as f64));
                    }
                    continue;
                }
                let ext = (end - reach).max(1.0);
                let mut score = 0usize;
                for si in 0..8 {
                    let s = reach
                        + gap as f64
                        + (2.0 * ext - gap as f64).max(1.0) * (si as f64 + 0.5) / 8.0;
                    for sj in [-1.0f64, 0.0, 1.0] {
                        let sample = mk_pt(s, half_w * sj * 0.5);
                        let in_pour = if zone.filled {
                            in_fill(sample)
                        } else {
                            zone_contains_point(zone, sample)
                        };
                        if in_pour {
                            score += 1;
                        }
                    }
                }
                eligible.push(Candidate {
                    k,
                    score,
                    tip: test_pt,
                    verts,
                });
            }
            eligible.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.k.cmp(&b.k)));
            // A neighbour may clip the nominal spoke while leaving a
            // narrower connection in the fill. Prefer full spokes, then
            // protect only enough observed cores to meet the minimum.
            if eligible.len() < min_spokes && !clipped.is_empty() {
                let cost = input.pads.len()
                    + input.tracks.len()
                    + input.vias.len()
                    + input.holes.len()
                    + input.graphics.len();
                let mut missing = min_spokes - eligible.len();
                for verts in clipped {
                    if !filled_spoke_core(&verts, fill_polys, work)? {
                        continue;
                    }
                    work.charge(cost as u64)?;
                    if corridor_conflicts_with_existing_copper(
                        input, l_idx, l_name, layers, rules, zone, &verts,
                    ) {
                        continue;
                    }
                    out.push(SpokeCorridor {
                        layer_idx: l_idx,
                        net: zone.net,
                        local_clearance_nm: zone.local_clearance_nm,
                        verts,
                    });
                    missing -= 1;
                    if missing == 0 {
                        break;
                    }
                }
            }
            let essential = eligible.len() <= min_spokes;
            for cand in eligible.into_iter().take(min_spokes) {
                // The normal support probe uses 24 samples. A turn beyond
                // the gap can leave most of them outside an essential spoke.
                if measured_draft && zone.filled && cand.score < 12 && cand.score > 0 {
                    let (dx, dy) = dir_unit_kicad(
                        pad.orientation_mdeg + spoke_angle_mdeg + cand.k as i64 * 90000,
                    );
                    out.extend(crate::thermal_access::extension(
                        zone,
                        l_name,
                        l_idx,
                        cand.tip,
                        [dx, dy],
                        gap,
                    ));
                } else if !measured_draft
                    && essential
                    && cand.score < 12
                    && zone.filled
                    && pad.drill.is_none()
                    && pad.layers.len() == 1
                {
                    for verts in thermal_feed_corridors(
                        cand.tip,
                        pad_center,
                        zone.min_thickness_nm,
                        gap,
                        fill_polys,
                        rows[z_idx].get().map(Vec::as_slice),
                        work,
                    )? {
                        out.push(SpokeCorridor {
                            layer_idx: l_idx,
                            net: zone.net,
                            local_clearance_nm: zone.local_clearance_nm,
                            verts,
                        });
                    }
                }
                out.push(SpokeCorridor {
                    layer_idx: l_idx,
                    net: zone.net,
                    local_clearance_nm: zone.local_clearance_nm,
                    verts: cand.verts,
                });
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::WorkBudget;
    use crate::model::{Limits, Status};

    // The repeated remote vertices make the unfiltered path expensive.
    // The narrow section and hole put vertices and edges on probe rows.
    fn feeds() -> Vec<OutlinePolygon> {
        let mut outer: Vec<_> = (-300..=300).map(|y| [-90 + y % 2, y]).collect();
        outer.extend([
            [100, 300],
            [100, 9],
            [24, 9],
            [24, -9],
            [100, -9],
            [100, -300],
        ]);
        let hole = vec![[-60, -70], [-24, -70], [-24, 70], [-60, 70]];
        vec![
            OutlinePolygon {
                outer,
                holes: vec![hole],
            },
            OutlinePolygon {
                outer: vec![[-100, 500], [90, 500], [90, 530], [-100, 530]],
                holes: vec![],
            },
        ]
    }

    #[test]
    fn thermal_feed_band_matches_full_contours_including_holes_and_side_probes() {
        let fills = feeds();
        let index: Vec<_> = fills.iter().map(geometry::PolygonRows::new).collect();
        let mut nonempty = 0;
        for y in [-530, -315, -300, -76, -12, 0, 9, 70, 300, 515] {
            for x in [-86, -60, -22, 0, 25, 102] {
                for (width, gap) in [(10, 8), (11, 13), (3, 41)] {
                    let full = WorkBudget::new(Limits {
                        max_search_entries: 1024,
                        ..Limits::default()
                    });
                    let band = WorkBudget::new(Limits::default());
                    let run = |work| {
                        thermal_feed_corridors(
                            [x, y],
                            [x - 10, y + 6],
                            width,
                            gap,
                            &fills,
                            None,
                            work,
                        )
                        .unwrap()
                    };
                    let expected = run(&full);
                    nonempty += usize::from(!expected.is_empty());
                    assert_eq!(run(&band), expected, "{x},{y} width {width} gap {gap}");
                    assert!(band.used() < full.used());
                    let indexed = WorkBudget::new(Limits::default());
                    assert_eq!(
                        thermal_feed_corridors(
                            [x, y],
                            [x - 10, y + 6],
                            width,
                            gap,
                            &fills,
                            Some(&index),
                            &indexed
                        )
                        .unwrap(),
                        expected,
                        "indexed {x},{y} width {width} gap {gap}"
                    );
                    assert!(indexed.used() < full.used());
                }
            }
        }
        assert!(nonempty > 0);
    }

    #[test]
    fn thermal_feed_index_pays_for_rows_and_falls_back_with_limited_storage() {
        let fills = feeds();
        let index: Vec<_> = fills.iter().map(geometry::PolygonRows::new).collect();
        let run = |budget: &WorkBudget, rows| {
            thermal_feed_corridors([0, 0], [-20, 0], 10, 8, &fills, rows, budget)
        };
        let index = Some(index.as_slice());
        let budget = |max_work, max_search_entries| {
            WorkBudget::new(Limits {
                max_work,
                max_search_entries,
                ..Limits::default()
            })
        };
        let normal = WorkBudget::new(Limits::default());
        let direct = WorkBudget::new(Limits::default());
        let expected = run(&normal, index).unwrap();
        assert_eq!(run(&direct, None).unwrap(), expected);
        assert!(normal.used() < direct.used());
        assert_eq!(
            run(&budget(normal.used(), 1_000_000), index).unwrap(),
            expected
        );
        for limit in [0, 1, normal.used() / 2, normal.used() - 1] {
            let work = budget(limit, 1_000_000);
            assert_eq!(run(&work, index).unwrap_err().status, Status::WorkExhausted);
            assert!(work.used() <= limit);
        }
        let small = budget(100_000_000, 1024);
        let control = budget(100_000_000, 1024);
        assert_eq!(run(&small, index).unwrap(), expected);
        assert_eq!(run(&control, None).unwrap(), expected);
        assert_eq!(small.used(), control.used());
    }

    #[test]
    fn thermal_feed_uses_full_contours_if_kept_band_would_crowd_out_rows() {
        let fills = feeds();
        let run = |max_search_entries| {
            let work = WorkBudget::new(Limits {
                max_search_entries,
                ..Limits::default()
            });
            let result =
                thermal_feed_corridors([0, 0], [-20, 0], 10, 8, &fills, None, &work).unwrap();
            (result, work.used())
        };
        let (full, original_cost) = run(1024);
        // Enough scratch to filter the input, but insufficient for retaining
        // the band alongside all possible rows. The filter is still charged.
        let (fallback, fallback_cost) = run(2048);
        let rings = 3;
        let vertices = fills[0].outer.len() + fills[0].holes[0].len() + fills[1].outer.len();
        assert_eq!(fallback, full);
        assert_eq!(fallback_cost, original_cost + 3 * vertices as u64 + rings);
        let (local, local_cost) = run(Limits::default().max_search_entries);
        assert_eq!(local, full);
        assert!(local_cost < original_cost);
    }

    #[test]
    fn thermal_feed_band_pays_for_filtering_before_scanning() {
        let fills = feeds();
        let run = |budget: &WorkBudget| {
            thermal_feed_corridors([0, 0], [-20, 0], 10, 8, &fills, None, budget)
        };
        let zero = WorkBudget::new(Limits {
            max_work: 0,
            ..Limits::default()
        });
        assert_eq!(run(&zero).unwrap_err().status, Status::WorkExhausted);
        assert_eq!(zero.used(), 0);
        let normal = WorkBudget::new(Limits::default());
        let expected = run(&normal).unwrap();
        let budget = |max_work| {
            WorkBudget::new(Limits {
                max_work,
                ..Limits::default()
            })
        };
        assert_eq!(run(&budget(normal.used())).unwrap(), expected);
        assert_eq!(
            run(&budget(normal.used() - 1)).unwrap_err().status,
            Status::WorkExhausted
        );
    }

    #[test]
    fn checking_a_spoke_core_respects_the_work_limit() {
        let polygon = OutlinePolygon {
            outer: vec![[0, 0], [100, 0], [100, 100], [0, 100]],
            holes: vec![],
        };
        let open = [[10, 10], [40, 10], [40, 20], [10, 20]];
        let tangent = [[0, 10], [40, 10], [40, 20], [0, 20]];
        let fills = [polygon];
        let work = WorkBudget::new(Limits::default());
        assert!(filled_spoke_core(&open, &fills, &work).unwrap());
        let short = WorkBudget::new(Limits {
            max_work: work.used() - 1,
            ..Limits::default()
        });
        assert_eq!(
            filled_spoke_core(&open, &fills, &short).unwrap_err().status,
            Status::WorkExhausted
        );
        assert!(!filled_spoke_core(&tangent, &fills, &work).unwrap());
    }

    #[test]
    fn clipped_spoke_reserves_only_a_clear_core_supported_by_the_fill() {
        let bytes = include_bytes!("../tests/fixtures/multiterminal-native-two-nets.json");
        let mut q: Input = serde_json::from_slice(bytes).unwrap();
        q.tracks.clear();
        q.pads.truncate(2);
        q.rules.clearance_nm = 200_000;
        q.pads[0].at = [10_000_000, 10_000_000];
        q.pads[0].thermal_spoke_angle_mdeg = Some(0);
        q.pads[1].at = [10_900_000, 10_500_000];
        q.pads[1].shape = Shape::Circle { radius_nm: 100_000 };
        // To the right the neighbour blocks the full 500 um spoke but
        // leaves a 200 um core. On the left a full spoke is available.
        let band = |low: i64, high: i64| OutlinePolygon {
            outer: vec![
                [low, 9_875_000],
                [high, 9_875_000],
                [high, 10_125_000],
                [low, 10_125_000],
            ],
            holes: vec![],
        };
        let outer = [
            [5_000_000, 5_000_000],
            [15_000_000, 5_000_000],
            [15_000_000, 15_000_000],
            [5_000_000, 15_000_000],
        ];
        q.zones = vec![serde_json::from_value(serde_json::json!({
            "id":"c4e93e3a-741a-43ca-b056-fce92cbbb4a2","net":1,"layers":["F.Cu"],
            "outer":outer,"thermal_spoke_width_nm":500_000,"thermal_gap_nm":400_000,
            "min_thickness_nm":200_000, "filled":true,
            "layer_fills":[{"layer":"F.Cu","polygons":[band(6_000_000,14_000_000)]}]
        }))
        .unwrap()];
        let widths = |q| {
            let e = crate::Engine::new(q).unwrap();
            let mut result: Vec<_> = e
                .spoke_corridors
                .iter()
                .map(|c| {
                    let y = c.verts.map(|p| p[1]);
                    (
                        c.verts[0][0] > 10_000_000,
                        y.iter().max().unwrap() - y.iter().min().unwrap(),
                    )
                })
                .collect();
            result.sort_unstable();
            result
        };
        assert_eq!(widths(q.clone()), [(false, 500_000), (true, 200_000)]);
        let mut blocked = q.clone();
        blocked.pads[1].at[1] = 10_350_000;
        assert_eq!(widths(blocked), [(false, 500_000)]);
        // A hole entirely inside the proposed core can miss a midpoint
        // probe and all four boundary checks.
        let mut broken = q.clone();
        broken.zones[0].layer_fills[0].polygons[0].holes.push(vec![
            [10_560_000, 9_940_000],
            [10_560_000, 9_980_000],
            [10_610_000, 9_980_000],
            [10_610_000, 9_940_000],
        ]);
        assert_eq!(widths(broken), [(false, 500_000)]);
        // A live tip beyond a break in the relief does not prove contact.
        q.zones[0].layer_fills[0].polygons =
            vec![band(6_000_000, 10_500_000), band(10_900_000, 14_000_000)];
        assert_eq!(widths(q), [(false, 500_000)]);
    }
}
