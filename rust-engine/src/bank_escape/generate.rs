//! Phase 1 geometry-driven candidate path generation for parallel pad banks.

use super::conflict::{BankEdge, CandidateFamily, CandidatePath};
use super::detect::{BankPair, DetectedBank};
use crate::diff_pair::octilinear_elbow_paths;
use crate::geometry;
use crate::model::{Failure, Point, ViaKind};
use crate::search::PlacedViaKey;
use crate::Engine;
use std::collections::HashSet;

/// Fixed candidate displacement strategy for Phase 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixedDisplacementMode {
    /// Grid-multiple displacements mirroring the initial diagnostic prototype.
    PrototypeGrid,
    /// Rule-derived displacements from track/via pitches, pad extents, and bank geometry.
    RuleDerived,
}

#[derive(Clone, Debug)]
pub(crate) struct EscapeRay {
    pub via: Point,
    pub face_edges: Vec<BankEdge>,
}

pub(crate) fn path_length_nm(edges: &[BankEdge]) -> u64 {
    let mut total = 0u64;
    for e in edges {
        if let BankEdge::Track { start, end, .. } = *e {
            let dx = start[0].abs_diff(end[0]);
            let dy = start[1].abs_diff(end[1]);
            let (lo, hi) = if dx < dy { (dx, dy) } else { (dy, dx) };
            // Octilinear length approximation: hi + (sqrt(2) - 1) * lo.
            total = total.saturating_add(hi + (lo.saturating_mul(4142)) / 10_000);
        }
    }
    total
}

pub(crate) fn normalize_edges(raw: Vec<BankEdge>) -> Vec<BankEdge> {
    let mut out: Vec<BankEdge> = Vec::with_capacity(raw.len());
    for e in raw {
        match e {
            BankEdge::Track { start, end, layer } => {
                if start == end {
                    continue;
                }
                if let Some(BankEdge::Track {
                    start: ps,
                    end: pe,
                    layer: pl,
                }) = out.last_mut()
                {
                    if *pl == layer
                        && *pe == start
                        && (*ps).cmp(&start) == start.cmp(&end)
                        && geometry::orientation(*ps, start, end) == 0
                    {
                        *pe = end;
                        continue;
                    }
                }
                out.push(BankEdge::Track { start, end, layer });
            }
            BankEdge::Via { .. } => out.push(e),
        }
    }
    out
}

pub(crate) fn self_same_net_hole_ok(engine: &Engine, pair: &BankPair, edges: &[BankEdge]) -> bool {
    let hclr = engine.input.rules.same_net_hole_clearance_nm;
    if hclr <= 0 {
        return true;
    }
    let vias: Vec<Point> = edges
        .iter()
        .filter_map(|e| match *e {
            BankEdge::Via { at, .. } => Some(at),
            _ => None,
        })
        .collect();
    if vias.is_empty() {
        return true;
    }
    for e in edges {
        if let BankEdge::Track { start, end, layer } = *e {
            let w = if usize::from(layer) == pair.face {
                pair.rules.width_face_nm
            } else {
                pair.rules.width_opp_nm
            };
            let gap2 = i128::from(w) + i128::from(pair.rules.via_drill_nm) + 2 * i128::from(hclr);
            for &v in &vias {
                // Incident tracks ending on the via center are legal connections.
                if start == v || end == v {
                    continue;
                }
                if geometry::point_near_segment(v, start, end, gap2, false) {
                    return false;
                }
            }
        }
    }
    true
}

pub(crate) fn push_candidate(
    engine: &Engine,
    pair: &BankPair,
    raw_edges: Vec<BankEdge>,
    family: CandidateFamily,
    seen: &mut HashSet<Vec<BankEdge>>,
    out: &mut Vec<CandidatePath>,
    cap: usize,
) -> bool {
    if out.len() >= cap {
        return false;
    }
    let edges = normalize_edges(raw_edges);
    if edges.is_empty() || !self_same_net_hole_ok(engine, pair, &edges) {
        return false;
    }
    if !seen.insert(edges.clone()) {
        return false;
    }
    let via_count = edges
        .iter()
        .filter(|e| matches!(e, BankEdge::Via { .. }))
        .count() as u8;
    let length_nm = path_length_nm(&edges);
    out.push(CandidatePath {
        net: pair.net,
        edges,
        via_count,
        length_nm,
        family,
    });
    true
}

pub(crate) fn legal_polyline_on(
    engine: &Engine,
    net: u32,
    layer: usize,
    pts: &[Point],
    out: &mut Vec<BankEdge>,
) -> Result<bool, Failure> {
    let start_len = out.len();
    for pair in pts.windows(2) {
        if pair[0] == pair[1] {
            continue;
        }
        if !engine.legal_edge_on(net, layer, pair[0], pair[1])? {
            out.truncate(start_len);
            return Ok(false);
        }
        out.push(BankEdge::Track {
            start: pair[0],
            end: pair[1],
            layer: layer as u8,
        });
    }
    Ok(true)
}

/// Build an escape polyline on `pair.face` from `pair.src` to `via`:
/// tries far-jog (`src -> knee -> via`), and when `delta != 0` also near-pad jog
/// (`src -> exit -> jog -> via`) to slip past obstacles adjacent to the pad row.
pub(crate) fn build_face_escape(
    engine: &Engine,
    pair: &BankPair,
    via: Point,
    allow_near_jog: bool,
) -> Result<Option<Vec<BankEdge>>, Failure> {
    let a = pair.src;
    let axis = pair.axis;
    let along = 1 - axis;
    let d_axis = via[axis] - a[axis];
    let d_along = via[along] - a[along];

    // 1. Far-jog (straight out along `axis`, then 45° to `via`).
    let mut knee = via;
    knee[along] = a[along];
    let seg = d_axis.signum();
    if seg != 0 && d_along != 0 {
        knee[axis] -= seg * (d_along.abs().min(d_axis.abs()));
    }
    let mut edges = Vec::with_capacity(3);
    if legal_polyline_on(engine, pair.net, pair.face, &[a, knee, via], &mut edges)? {
        return Ok(Some(edges));
    }

    // 2. Near-pad jog (clear adjacent pad row, 45° to target `along`, then straight to `via`).
    if allow_near_jog && d_along != 0 && d_axis != 0 {
        let exit_dist = pair.src_half_axis_nm + pair.rules.track_pitch_face_nm;
        if d_axis.abs() > exit_dist + d_along.abs() {
            let mut p1 = a;
            p1[axis] += seg * exit_dist;
            let mut p2 = p1;
            p2[axis] += seg * d_along.abs();
            p2[along] = via[along];
            edges.clear();
            if legal_polyline_on(engine, pair.net, pair.face, &[a, p1, p2, via], &mut edges)? {
                return Ok(Some(edges));
            }
        }
    }

    Ok(None)
}

/// Build octilinear 3-segment lane-shifted polylines from `p0` to `p1` through vertical/axis lane `lane_coord`.
pub(crate) fn lane_shifted_polylines(
    p0: Point,
    p1: Point,
    axis: usize,
    lane_coord: i64,
) -> Vec<Vec<Point>> {
    let along = 1 - axis;
    let dy = p1[along] - p0[along];
    let sy = dy.signum();
    let d0 = (lane_coord - p0[axis]).abs();
    let d1 = (p1[axis] - lane_coord).abs();
    let mut routes = Vec::with_capacity(3);

    // 1. 45° into lane -> straight along lane -> 45° out of lane (when longitudinal span fits).
    if sy != 0 && d0 + d1 <= dy.abs() {
        let mut t1 = p0;
        t1[axis] = lane_coord;
        t1[along] = p0[along] + sy * d0;
        let mut t2 = p1;
        t2[axis] = lane_coord;
        t2[along] = p1[along] - sy * d1;
        routes.push(vec![p0, t1, t2, p1]);
    }
    // 2. Orthogonal into lane -> straight along lane -> 45° out (when d1 <= |dy|).
    if sy != 0 && d1 <= dy.abs() {
        let mut t1 = p0;
        t1[axis] = lane_coord;
        let mut t2 = p1;
        t2[axis] = lane_coord;
        t2[along] = p1[along] - sy * d1;
        routes.push(vec![p0, t1, t2, p1]);
    }
    // 3. Pure orthogonal Z-route through lane.
    let mut z1 = p0;
    z1[axis] = lane_coord;
    let mut z2 = p1;
    z2[axis] = lane_coord;
    routes.push(vec![p0, z1, z2, p1]);

    routes
}

/// Collect legal `opp`-layer connectors between `start` and `end`.
/// If `first_only` is true, stops after the first clear route (matching prototype behavior).
pub(crate) fn connect_opp_layer(
    engine: &Engine,
    pair: &BankPair,
    start: Point,
    end: Point,
    axis: usize,
    first_only: bool,
    extra_routes: &[Vec<Point>],
) -> Result<Vec<Vec<BankEdge>>, Failure> {
    let opp = 1 - pair.face;
    let along = 1 - axis;
    let mut bridge = start;
    bridge[along] = end[along];
    let mut candidates = octilinear_elbow_paths(start, end);
    candidates.push(vec![start, bridge, end]);
    candidates.extend(extra_routes.iter().cloned());

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for pts in candidates {
        let mut edges = Vec::with_capacity(pts.len());
        if legal_polyline_on(engine, pair.net, opp, &pts, &mut edges)? && !edges.is_empty() {
            let norm = normalize_edges(edges);
            if seen.insert(norm.clone()) {
                out.push(norm);
                if first_only {
                    break;
                }
            }
        }
    }
    Ok(out)
}

/// Phase 1 candidate generation for one pair, returning `(candidates, valid_via1_rays, valid_via2_points)`.
pub(crate) fn generate_phase1_for_pair(
    engine: &Engine,
    bank: &DetectedBank,
    pair: &BankPair,
    mode: FixedDisplacementMode,
    cap: usize,
    work_deadline: u64,
    seen: &mut HashSet<Vec<BankEdge>>,
) -> Result<(Vec<CandidatePath>, Vec<EscapeRay>, Vec<Point>), Failure> {
    let mut out = Vec::new();
    let mut rays = Vec::new();
    let mut valid_via2 = Vec::new();

    let axis = pair.axis;
    let along = 1 - axis;
    let a = pair.src;
    let q = pair.dst;
    let dir = bank.dir;
    let sdir = (q[along] - a[along]).signum();
    let sdir_nz = if sdir == 0 { 1 } else { sdir };
    let opp = 1 - pair.face;
    let r = pair.rules;

    // 1. Planar 0-via candidates on `pair.face`.
    let mut planar_routes = octilinear_elbow_paths(a, q);
    planar_routes.push(vec![a, [q[0], a[1]], q]);
    planar_routes.push(vec![a, [a[0], q[1]], q]);
    if mode == FixedDisplacementMode::RuleDerived {
        let mid_axis = a[axis] + (q[axis] - a[axis]) / 2;
        planar_routes.extend(lane_shifted_polylines(a, q, axis, mid_axis));
    }
    for pts in planar_routes {
        if engine.work.used() >= work_deadline || out.len() >= cap {
            break;
        }
        let mut edges = Vec::new();
        if legal_polyline_on(engine, pair.net, pair.face, &pts, &mut edges)? && !edges.is_empty() {
            push_candidate(
                engine,
                pair,
                edges,
                CandidateFamily::Planar,
                seen,
                &mut out,
                cap,
            );
        }
    }

    // 2. Build fixed displacement tables (PrototypeGrid vs RuleDerived).
    let (deltas, via1_step, via1_inward_limit, via2_spans, via2_sides, first_elbow_only) =
        match mode {
            FixedDisplacementMode::PrototypeGrid => {
                let p = r.grid_nm;
                let deltas = vec![0, p * 3 * sdir_nz, -p * 3 * sdir_nz];
                let step = p * 2;
                let inward_limit = bank.inward_bound_nm;
                let spans = vec![4 * p, 8 * p, 16 * p, -4 * p, -8 * p];
                let sides = vec![-8 * p, -4 * p, 0, 4 * p, 8 * p];
                (deltas, step, inward_limit, spans, sides, true)
            }
            FixedDisplacementMode::RuleDerived => {
                let d_jog = r.via_track_pitch_face_nm.min(bank.min_src_pitch_nm / 2);
                let deltas = if d_jog > 0 {
                    vec![0, d_jog * sdir_nz, -d_jog * sdir_nz]
                } else {
                    vec![0]
                };
                let step = r.track_pitch_opp_nm.max(r.grid_nm);
                // Natural bank-width reach: enough parallel lanes for the bank plus margin.
                let lane_span = (pair.bank_len as i64) * r.track_pitch_opp_nm + 2 * r.via_pitch_nm;
                let desired = a[axis] + dir * lane_span;
                let inward_limit = if dir > 0 {
                    desired.min(bank.inward_bound_nm)
                } else {
                    desired.max(bank.inward_bound_nm)
                };
                let d0 = ((r.via_diam_nm + 1) / 2 + r.track_pitch_face_nm)
                    .max(r.via_track_pitch_face_nm);
                let mut spans = vec![
                    d0,
                    d0 + r.via_pitch_nm,
                    d0 + 2 * r.via_pitch_nm,
                    d0 + 3 * r.via_pitch_nm,
                ];
                // If `q[along]` lies outside the source bank's longitudinal span, `face` is open
                // further inward past `src_axis_nm`, so include an additional inward return column.
                if q[along] > bank.src_along_max_nm + r.via_pitch_nm
                    || q[along] < bank.src_along_min_nm - r.via_pitch_nm
                {
                    spans.push(bank.corridor_width_nm + r.via_pitch_nm);
                }
                spans.push(-d0);
                let side_step = (bank.min_dst_pitch_nm / 3)
                    .max(r.via_track_pitch_face_nm)
                    .min(bank.min_dst_pitch_nm / 2);
                let sides = if side_step > 0 {
                    vec![-2 * side_step, -side_step, 0, side_step, 2 * side_step]
                } else {
                    vec![0]
                };
                (deltas, step, inward_limit, spans, sides, false)
            }
        };

    // 3. Pre-filter legal return vias (`via2`) near `dst` once per pair!
    let mut seen_via2 = HashSet::new();
    for &span in &via2_spans {
        for &side in &via2_sides {
            if engine.work.used() >= work_deadline {
                break;
            }
            let mut last = q;
            last[axis] += dir * span;
            last[along] += side;
            if last == q || !seen_via2.insert(last) {
                continue;
            }
            if !engine.legal_edge_on(pair.net, pair.face, last, q)? {
                continue;
            }
            if engine
                .legal_via(pair.net, last, 0, 1, ViaKind::Through, &[])?
                .is_none()
            {
                continue;
            }
            valid_via2.push(last);
        }
    }

    // 4. Collect all legal `via1` escape rays across the full axis sweep first, so the
    //    candidate cap never starves inward columns in favor of the first few positions.
    let max_offset = (inward_bound_diff(q[axis], via1_inward_limit, dir)).max(0);
    let two_via_offset_cap = match mode {
        FixedDisplacementMode::PrototypeGrid => 2 * bank.corridor_width_nm + 4 * r.grid_nm,
        FixedDisplacementMode::RuleDerived => max_offset,
    };

    let mut seen_via1 = HashSet::new();
    for &delta in &deltas {
        let mut offset = 0i64;
        while offset <= max_offset {
            if engine.work.used() >= work_deadline {
                break;
            }
            let cur_offset = offset;
            offset += via1_step;
            let mut via = a;
            via[axis] = q[axis] + dir * cur_offset;
            via[along] += delta;
            if !seen_via1.insert(via) {
                continue;
            }
            let allow_near = mode == FixedDisplacementMode::RuleDerived;
            let Some(face_edges) = build_face_escape(engine, pair, via, allow_near)? else {
                continue;
            };
            if engine
                .legal_via(pair.net, via, 0, 1, ViaKind::Through, &[])?
                .is_none()
            {
                continue;
            }
            rays.push(EscapeRay { via, face_edges });
        }
    }

    // Evenly sample rays and return vias so every geometric zone is represented within `cap`.
    let one_via_budget = (cap / 3).max(24).min(cap);
    let two_via_budget = cap.saturating_sub(one_via_budget);
    let sampled_one_via_rays = spread_indices(rays.len(), one_via_budget.min(40));
    let sampled_two_via_rays = spread_indices(rays.len(), 20);
    let sampled_via2 = spread_indices(valid_via2.len(), 14);

    // 4a. One-via candidates (`src -> via1 -> opp -> dst`).
    for &ri in &sampled_one_via_rays {
        if engine.work.used() >= work_deadline || out.len() >= one_via_budget {
            break;
        }
        let ray = &rays[ri];
        let via = ray.via;
        let mut extra = Vec::new();
        let mut back_knee = via;
        back_knee[along] = q[along];
        let step_ds = match mode {
            FixedDisplacementMode::PrototypeGrid => r.grid_nm,
            FixedDisplacementMode::RuleDerived => r.track_pitch_opp_nm,
        };
        for m in [1i64, -1, 2, -2, 3, -3, 4, -4] {
            let ds = m * step_ds;
            let mut y = back_knee;
            y[along] += ds;
            let mut end = q;
            end[along] = y[along];
            end[axis] += dir * ds.abs();
            extra.push(vec![via, y, end, q]);
        }
        let opp_paths = connect_opp_layer(engine, pair, via, q, axis, first_elbow_only, &extra)?;
        for opp_edges in opp_paths {
            let mut full = ray.face_edges.clone();
            full.push(BankEdge::Via {
                at: via,
                start_layer: 0,
                end_layer: 1,
            });
            full.extend(opp_edges);
            push_candidate(
                engine,
                pair,
                full,
                CandidateFamily::OneVia,
                seen,
                &mut out,
                one_via_budget,
            );
            if out.len() >= one_via_budget {
                break;
            }
        }
    }

    // 4b. Two-via candidates (`src -> via1 -> opp -> via2 -> dst`), interleaved over rays
    //     and return vias so every column gets both elbows before hitting `cap`.
    let total_cap = out.len().saturating_add(two_via_budget).min(cap);
    for &vi in &sampled_via2 {
        let last = valid_via2[vi];
        for &ri in &sampled_two_via_rays {
            if engine.work.used() >= work_deadline || out.len() >= total_cap {
                break;
            }
            let ray = &rays[ri];
            let via = ray.via;
            if inward_bound_diff(q[axis], via[axis], dir) > two_via_offset_cap {
                continue;
            }
            if last == via {
                continue;
            }
            let first = PlacedViaKey {
                at: via,
                start_layer: 0,
                end_layer: 1,
                kind: 0,
            };
            if engine
                .legal_via(pair.net, last, 0, 1, ViaKind::Through, &[first])?
                .is_none()
            {
                continue;
            }
            let opp_paths =
                connect_opp_layer(engine, pair, via, last, axis, first_elbow_only, &[])?;
            for opp_edges in opp_paths {
                let mut full = ray.face_edges.clone();
                full.push(BankEdge::Via {
                    at: via,
                    start_layer: 0,
                    end_layer: 1,
                });
                full.extend(opp_edges);
                full.push(BankEdge::Via {
                    at: last,
                    start_layer: 0,
                    end_layer: 1,
                });
                full.push(BankEdge::Track {
                    start: last,
                    end: q,
                    layer: pair.face as u8,
                });
                push_candidate(
                    engine,
                    pair,
                    full,
                    CandidateFamily::TwoViaFixed,
                    seen,
                    &mut out,
                    total_cap,
                );
                if out.len() >= total_cap {
                    break;
                }
            }
        }
    }

    // Keep deterministic ordering: prefer lower via count, then shorter copper length.
    out.sort_by_key(|c| (c.via_count, c.length_nm));
    let _ = opp;
    Ok((out, rays, valid_via2))
}

pub(crate) fn spread_indices(len: usize, limit: usize) -> Vec<usize> {
    if len == 0 || limit == 0 {
        return Vec::new();
    }
    if len <= limit {
        return (0..len).collect();
    }
    if limit == 1 {
        return vec![0];
    }
    (0..limit).map(|i| ((len - 1) * i) / (limit - 1)).collect()
}

fn inward_bound_diff(from: i64, limit: i64, dir: i64) -> i64 {
    if dir > 0 {
        limit - from
    } else {
        from - limit
    }
}
