//! Phase 2 measured conflict analysis and targeted candidate revision for stranded pairs.

use super::conflict::{BankEdge, CandidateFamily, CandidatePath, CompiledCandidate, ConflictGraph};
use super::detect::{BankPair, DetectedBank};
use super::generate::{
    build_face_escape, connect_opp_layer, lane_shifted_polylines, legal_polyline_on,
    push_candidate, spread_indices, EscapeRay,
};
use crate::geometry;
use crate::model::{Failure, Point, ViaKind};
use crate::search::PlacedViaKey;
use crate::Engine;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Measured conflict breakdown for a pair stranded after joint selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StrandedConflictReport {
    pub net: u32,
    pub candidate_count: usize,
    pub min_conflict_count: usize,
    pub minimal_blockers: Vec<u32>,
    pub face_blocked: usize,
    pub opp_blocked: usize,
    pub via_blocked: usize,
}

pub(crate) struct ConflictAnalysis {
    pub reports: Vec<StrandedConflictReport>,
    pub stranded_net_indices: Vec<usize>,
    pub minimal_blocker_indices: BTreeSet<usize>,
}

pub(crate) fn measure_stranded_conflicts(
    graph: &ConflictGraph,
    pairs: &[BankPair],
    chosen: &BTreeMap<usize, usize>,
) -> ConflictAnalysis {
    let mut reports = Vec::new();
    let mut stranded_net_indices = Vec::new();
    let mut minimal_blocker_indices = BTreeSet::new();

    for (net_idx, pair) in pairs.iter().enumerate() {
        if chosen.contains_key(&net_idx) {
            continue;
        }
        stranded_net_indices.push(net_idx);
        let domain = &graph.by_net[net_idx];
        let mut min_conf = usize::MAX;
        let mut min_blocker_counts = BTreeMap::<usize, usize>::new();
        let mut face_blocked = 0usize;
        let mut opp_blocked = 0usize;
        let mut via_blocked = 0usize;

        for &cand_idx in domain {
            let cand = &graph.candidates[cand_idx];
            let mut hit_nets = Vec::new();
            let mut hit_face = false;
            let mut hit_opp = false;
            let mut hit_via = false;
            for (&placed_net_idx, &placed_cand_idx) in chosen {
                let lc = graph.measure_conflict(cand, &graph.candidates[placed_cand_idx]);
                if lc.any() {
                    hit_nets.push(placed_net_idx);
                    if (pair.face == 0 && lc.layer0) || (pair.face == 1 && lc.layer1) {
                        hit_face = true;
                    }
                    if (pair.face == 0 && lc.layer1) || (pair.face == 1 && lc.layer0) {
                        hit_opp = true;
                    }
                    if lc.via_via {
                        hit_via = true;
                    }
                }
            }
            if hit_face {
                face_blocked += 1;
            }
            if hit_opp {
                opp_blocked += 1;
            }
            if hit_via {
                via_blocked += 1;
            }
            if hit_nets.len() < min_conf {
                min_conf = hit_nets.len();
                min_blocker_counts.clear();
                for bn in hit_nets {
                    *min_blocker_counts.entry(bn).or_insert(0) += 1;
                }
            } else if hit_nets.len() == min_conf {
                for bn in hit_nets {
                    *min_blocker_counts.entry(bn).or_insert(0) += 1;
                }
            }
        }

        let mut ranked_blockers: Vec<(usize, usize)> = min_blocker_counts.into_iter().collect();
        ranked_blockers.sort_by_key(|&(bn, cnt)| (std::cmp::Reverse(cnt), bn));
        let minimal_blockers: Vec<u32> = ranked_blockers
            .iter()
            .take(4)
            .map(|&(bn, _)| {
                minimal_blocker_indices.insert(bn);
                pairs[bn].net
            })
            .collect();

        reports.push(StrandedConflictReport {
            net: pair.net,
            candidate_count: domain.len(),
            min_conflict_count: if min_conf == usize::MAX { 0 } else { min_conf },
            minimal_blockers,
            face_blocked,
            opp_blocked,
            via_blocked,
        });
    }

    ConflictAnalysis {
        reports,
        stranded_net_indices,
        minimal_blocker_indices,
    }
}

/// Measure unoccupied axis-coordinate lanes on `layer` overlapping the pair's longitudinal span.
fn find_free_lanes(
    graph: &ConflictGraph,
    chosen: &BTreeMap<usize, usize>,
    bank: &DetectedBank,
    pair: &BankPair,
    layer: usize,
    exclude_net_idx: usize,
) -> Vec<i64> {
    let axis = pair.axis;
    let along = 1 - axis;
    let pitch = if layer == pair.face {
        pair.rules.track_pitch_face_nm
    } else {
        pair.rules.track_pitch_opp_nm
    };
    let via_margin = if layer == pair.face {
        pair.rules.via_track_pitch_face_nm
    } else {
        pair.rules.via_track_pitch_opp_nm
    };
    let y_lo = pair.src[along].min(pair.dst[along]) - pair.rules.via_pitch_nm;
    let y_hi = pair.src[along].max(pair.dst[along]) + pair.rules.via_pitch_nm;
    let x_min = bank.inward_bound_nm.min(bank.outward_bound_nm);
    let x_max = bank.inward_bound_nm.max(bank.outward_bound_nm);

    let mut blocked: Vec<(i64, i64)> = Vec::new();
    for (&placed_net_idx, &cand_idx) in chosen {
        if placed_net_idx == exclude_net_idx {
            continue;
        }
        let c = &graph.candidates[cand_idx];
        for &(s, e) in &c.segs[layer] {
            let sy_lo = s[along].min(e[along]);
            let sy_hi = s[along].max(e[along]);
            if sy_hi < y_lo || sy_lo > y_hi {
                continue;
            }
            let sx_lo = s[axis].min(e[axis]) - pitch;
            let sx_hi = s[axis].max(e[axis]) + pitch;
            // Only segments running substantially along `along` occupy a vertical trunk lane;
            // diagonal/transverse segments still block locally, so mark their midpoint band.
            if (s[axis] - e[axis]).abs() <= pitch {
                blocked.push((sx_lo, sx_hi));
            } else {
                let mid = (s[axis] + e[axis]) / 2;
                blocked.push((mid - pitch, mid + pitch));
            }
        }
        for &v in &c.vias {
            if v[along] >= y_lo && v[along] <= y_hi {
                blocked.push((v[axis] - via_margin, v[axis] + via_margin));
            }
        }
    }

    blocked.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (lo, hi) in blocked {
        let lo = lo.max(x_min);
        let hi = hi.min(x_max);
        if lo > hi {
            continue;
        }
        if let Some(last) = merged.last_mut() {
            if lo <= last.1 {
                last.1 = last.1.max(hi);
                continue;
            }
        }
        merged.push((lo, hi));
    }

    let mut gaps: Vec<(i64, i64)> = Vec::new();
    let mut cursor = x_min;
    for (lo, hi) in merged {
        if lo > cursor {
            gaps.push((cursor, lo));
        }
        cursor = cursor.max(hi);
    }
    if x_max > cursor {
        gaps.push((cursor, x_max));
    }

    let mut lanes = Vec::new();
    for (glo, ghi) in gaps {
        let width = ghi - glo;
        if width < 0 {
            continue;
        }
        if width < pitch {
            lanes.push((glo + ghi) / 2);
        } else {
            lanes.push(glo);
            lanes.push((glo + ghi) / 2);
            lanes.push(ghi);
            if width >= 3 * pitch {
                let step = (width / 4).max(pitch);
                let mut x = glo + step;
                while x < ghi {
                    lanes.push(x);
                    x += step;
                }
            }
        }
    }

    // Prioritize lanes closest to the pair's corridor midpoint, deduplicating within half a pitch.
    let target_x = (pair.src[axis] + pair.dst[axis]) / 2;
    lanes.sort_by_key(|&x| x.abs_diff(target_x));
    let mut deduped = Vec::new();
    let min_sep = (pitch / 2).max(1);
    for x in lanes {
        if deduped
            .iter()
            .all(|&prev: &i64| prev.abs_diff(x) as i64 >= min_sep)
        {
            deduped.push(x);
            if deduped.len() >= 14 {
                break;
            }
        }
    }
    deduped
}

fn via_point_clear_of_chosen(
    graph: &ConflictGraph,
    chosen: &BTreeMap<usize, usize>,
    pair: &BankPair,
    via_pt: Point,
    exclude_net_idx: usize,
) -> bool {
    let gap_vv = 2 * i128::from(pair.rules.via_pitch_nm);
    let gap_tv_face = 2 * i128::from(pair.rules.via_track_pitch_face_nm);
    for (&placed_net_idx, &cand_idx) in chosen {
        if placed_net_idx == exclude_net_idx {
            continue;
        }
        let c = &graph.candidates[cand_idx];
        for &pv in &c.vias {
            if geometry::point_near_segment(via_pt, pv, pv, gap_vv, false) {
                return false;
            }
        }
        for &(s, e) in &c.segs[pair.face] {
            if geometry::point_near_segment(via_pt, s, e, gap_tv_face, false) {
                return false;
            }
        }
    }
    true
}

fn face_edges_clear_of_chosen(
    graph: &ConflictGraph,
    chosen: &BTreeMap<usize, usize>,
    pair: &BankPair,
    edges: &[BankEdge],
    exclude_net_idx: usize,
) -> bool {
    let gap_tt = 2 * i128::from(pair.rules.track_pitch_face_nm);
    let gap_tv = 2 * i128::from(pair.rules.via_track_pitch_face_nm);
    for (&placed_net_idx, &cand_idx) in chosen {
        if placed_net_idx == exclude_net_idx {
            continue;
        }
        let c = &graph.candidates[cand_idx];
        for edge in edges {
            if let BankEdge::Track { start, end, layer } = *edge {
                if usize::from(layer) != pair.face {
                    continue;
                }
                for &(s, e) in &c.segs[pair.face] {
                    if geometry::segments_near(start, end, s, e, gap_tt, false) {
                        return false;
                    }
                }
                for &pv in &c.vias {
                    if geometry::point_near_segment(pv, start, end, gap_tv, false) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// Generate conflict-revised candidates for a single stranded pair or minimal blocker.
#[allow(clippy::too_many_arguments)]
pub(crate) fn revise_candidates_for_net(
    engine: &Engine,
    graph: &ConflictGraph,
    chosen: &BTreeMap<usize, usize>,
    bank: &DetectedBank,
    pair: &BankPair,
    net_idx: usize,
    rays: &mut Vec<EscapeRay>,
    valid_via2: &mut Vec<Point>,
    cap_new: usize,
    work_deadline: u64,
    seen: &mut HashSet<Vec<BankEdge>>,
) -> Result<Vec<CandidatePath>, Failure> {
    let mut out = Vec::new();
    let axis = pair.axis;
    let along = 1 - axis;
    let a = pair.src;
    let q = pair.dst;
    let dir = bank.dir;
    let opp = 1 - pair.face;
    let r = pair.rules;

    // 1. Expand `via1` rays across the full board inward bound with finer near-pad jogs.
    let mut existing_vias: HashSet<Point> = rays.iter().map(|ray| ray.via).collect();
    let mut jog_deltas = vec![0i64];
    for d in [
        r.track_pitch_face_nm,
        r.via_track_pitch_face_nm,
        bank.min_src_pitch_nm / 2,
    ] {
        if d > 0 {
            jog_deltas.push(d);
            jog_deltas.push(-d);
        }
    }
    let step_x = r.track_pitch_opp_nm.max(r.grid_nm);
    let full_offset = if dir > 0 {
        (bank.inward_bound_nm - q[axis]).max(0)
    } else {
        (q[axis] - bank.inward_bound_nm).max(0)
    };
    for &delta in &jog_deltas {
        let mut offset = 0i64;
        while offset <= full_offset {
            if engine.work.used() >= work_deadline {
                break;
            }
            let cur = offset;
            offset += step_x;
            let mut via = a;
            via[axis] = q[axis] + dir * cur;
            via[along] += delta;
            if !existing_vias.insert(via) {
                continue;
            }
            // Prefer probing positions that are not already blocked on `face` by `chosen`.
            if !via_point_clear_of_chosen(graph, chosen, pair, via, net_idx) {
                continue;
            }
            let Some(face_edges) = build_face_escape(engine, pair, via, true)? else {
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

    // 2. Expand `via2` return positions at finer 0.5*via_pitch resolution, filtering for `chosen`-clear sites.
    let mut existing_v2: HashSet<Point> = valid_via2.iter().copied().collect();
    let half_vp = (r.via_pitch_nm / 2).max(r.track_pitch_face_nm);
    let d0 = ((r.via_diam_nm + 1) / 2 + r.track_pitch_face_nm).max(r.via_track_pitch_face_nm);
    let max_span = bank.corridor_width_nm + 3 * r.via_pitch_nm;
    let mut spans = vec![-d0];
    let mut s = d0;
    while s <= max_span {
        spans.push(s);
        s += half_vp;
    }
    let side_unit = (bank.min_dst_pitch_nm / 4).max(r.track_pitch_face_nm);
    let sides = [
        0,
        side_unit,
        -side_unit,
        2 * side_unit,
        -2 * side_unit,
        3 * side_unit,
        -3 * side_unit,
    ];
    for &span in &spans {
        for &side in &sides {
            if engine.work.used() >= work_deadline {
                break;
            }
            let mut last = q;
            last[axis] += dir * span;
            last[along] += side;
            if last == q || !existing_v2.insert(last) {
                continue;
            }
            if !via_point_clear_of_chosen(graph, chosen, pair, last, net_idx) {
                continue;
            }
            let tail = [BankEdge::Track {
                start: last,
                end: q,
                layer: pair.face as u8,
            }];
            if !face_edges_clear_of_chosen(graph, chosen, pair, &tail, net_idx) {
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

    // 3. Rank rays and `via2` sites so `chosen`-clear positions are tried first.
    let mut clear_ray_idx: Vec<usize> = (0..rays.len())
        .filter(|&i| {
            via_point_clear_of_chosen(graph, chosen, pair, rays[i].via, net_idx)
                && face_edges_clear_of_chosen(graph, chosen, pair, &rays[i].face_edges, net_idx)
        })
        .collect();
    if clear_ray_idx.is_empty() {
        clear_ray_idx = spread_indices(rays.len(), 16);
    } else {
        let pick = spread_indices(clear_ray_idx.len(), 18);
        clear_ray_idx = pick.into_iter().map(|i| clear_ray_idx[i]).collect();
    }

    let mut clear_v2_idx: Vec<usize> = (0..valid_via2.len())
        .filter(|&i| {
            let last = valid_via2[i];
            let tail = [BankEdge::Track {
                start: last,
                end: q,
                layer: pair.face as u8,
            }];
            via_point_clear_of_chosen(graph, chosen, pair, last, net_idx)
                && face_edges_clear_of_chosen(graph, chosen, pair, &tail, net_idx)
        })
        .collect();
    if clear_v2_idx.is_empty() {
        clear_v2_idx = spread_indices(valid_via2.len(), 12);
    } else {
        let pick = spread_indices(clear_v2_idx.len(), 14);
        clear_v2_idx = pick.into_iter().map(|i| clear_v2_idx[i]).collect();
    }

    // 4. Measure free lanes on `opp` and `face`, generate revised candidates into a larger
    //    scratch pool, score each candidate against `chosen`, and keep the `cap_new` lowest-conflict ones.
    let free_opp_lanes = find_free_lanes(graph, chosen, bank, pair, opp, net_idx);
    let free_face_lanes = find_free_lanes(graph, chosen, bank, pair, pair.face, net_idx);
    let raw_cap = cap_new.saturating_mul(6).max(192);
    let mut raw_out: Vec<CandidatePath> = Vec::new();

    // 4a. Revised planar detours on `face` along free lanes.
    for &lane in free_face_lanes.iter().take(6) {
        if engine.work.used() >= work_deadline || raw_out.len() >= raw_cap {
            break;
        }
        for pts in lane_shifted_polylines(a, q, axis, lane) {
            let mut edges = Vec::new();
            if legal_polyline_on(engine, pair.net, pair.face, &pts, &mut edges)?
                && !edges.is_empty()
            {
                push_candidate(
                    engine,
                    pair,
                    edges,
                    CandidateFamily::PlanarRevised,
                    seen,
                    &mut raw_out,
                    raw_cap,
                );
            }
        }
    }

    // 4b. Revised 1-via lane-shifted trunks along free `opp` lanes.
    let one_via_cap = (raw_cap / 4).max(48).min(raw_cap);
    for &ri in &clear_ray_idx {
        if engine.work.used() >= work_deadline || raw_out.len() >= one_via_cap {
            break;
        }
        let ray = &rays[ri];
        let mut extra = Vec::new();
        for &lane in free_opp_lanes.iter().take(10) {
            extra.extend(lane_shifted_polylines(ray.via, q, axis, lane));
        }
        let opp_paths = connect_opp_layer(engine, pair, ray.via, q, axis, false, &extra)?;
        for opp_edges in opp_paths {
            let mut full = ray.face_edges.clone();
            full.push(BankEdge::Via {
                at: ray.via,
                start_layer: 0,
                end_layer: 1,
            });
            full.extend(opp_edges);
            push_candidate(
                engine,
                pair,
                full,
                CandidateFamily::OneViaRevised,
                seen,
                &mut raw_out,
                one_via_cap,
            );
            if raw_out.len() >= one_via_cap {
                break;
            }
        }
    }

    // 4c. Revised 2-via trunks: standard elbows + lane-shifted 3-segment trunks on free `opp` lanes.
    for &vi in &clear_v2_idx {
        let last = valid_via2[vi];
        for &ri in &clear_ray_idx {
            if engine.work.used() >= work_deadline || raw_out.len() >= raw_cap {
                break;
            }
            let ray = &rays[ri];
            if ray.via == last {
                continue;
            }
            let first = PlacedViaKey {
                at: ray.via,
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
            let mut extra = Vec::new();
            for &lane in free_opp_lanes.iter().take(10) {
                extra.extend(lane_shifted_polylines(ray.via, last, axis, lane));
            }
            let opp_paths = connect_opp_layer(engine, pair, ray.via, last, axis, false, &extra)?;
            for opp_edges in opp_paths {
                let mut full = ray.face_edges.clone();
                full.push(BankEdge::Via {
                    at: ray.via,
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
                    CandidateFamily::TwoViaRevised,
                    seen,
                    &mut raw_out,
                    raw_cap,
                );
                if raw_out.len() >= raw_cap {
                    break;
                }
            }
        }
    }

    // Rank revised candidates by measured conflict count against `chosen`, keeping the best `cap_new`.
    let mut scored: Vec<(usize, u8, u64, CandidatePath)> = Vec::with_capacity(raw_out.len());
    for cand in raw_out {
        if engine.work.used() >= work_deadline {
            break;
        }
        let compiled = CompiledCandidate::new(net_idx, cand.clone());
        let confs = graph.conflict_count_against_chosen(engine, &compiled, chosen, net_idx)?;
        scored.push((confs, cand.via_count, cand.length_nm, cand));
    }
    scored.sort_by_key(|&(confs, vc, len, _)| (confs, vc, len));
    scored.truncate(cap_new);
    for (_, _, _, cand) in scored {
        out.push(cand);
    }
    Ok(out)
}
