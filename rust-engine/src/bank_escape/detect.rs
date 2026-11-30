//! Geometry-driven detection of order-preserving parallel pad banks and rule-derived spacing bounds.

use crate::components::Copper;
use crate::model::{Failure, Pad, Point, Status};
use crate::rules::DruItemKind;
use crate::Engine;
use std::collections::{BTreeMap, BTreeSet};

/// Rule-derived spacing dimensions for a single bank net.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairRules {
    pub width_face_nm: i64,
    pub width_opp_nm: i64,
    pub via_diam_nm: i64,
    pub via_drill_nm: i64,
    pub track_pitch_face_nm: i64,
    pub track_pitch_opp_nm: i64,
    pub via_pitch_nm: i64,
    pub via_track_pitch_face_nm: i64,
    pub via_track_pitch_opp_nm: i64,
    pub edge_margin_via_nm: i64,
    pub grid_nm: i64,
}

/// One surface-pad to through-hole pad pair in a detected parallel bank.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BankPair {
    pub net: u32,
    pub src: Point,
    pub dst: Point,
    pub face: usize,
    pub axis: usize,
    pub bank_id: usize,
    pub bank_index: usize,
    pub bank_len: usize,
    pub src_half_axis_nm: i64,
    pub dst_half_axis_nm: i64,
    pub rules: PairRules,
}

/// A detected order-preserving bank of parallel surface-to-through-hole pad pairs.
#[derive(Clone, Debug)]
pub struct DetectedBank {
    pub bank_id: usize,
    pub axis: usize,
    pub face: usize,
    pub dir: i64,
    pub src_axis_nm: i64,
    pub dst_axis_nm: i64,
    pub corridor_width_nm: i64,
    pub min_src_pitch_nm: i64,
    pub min_dst_pitch_nm: i64,
    pub src_along_min_nm: i64,
    pub src_along_max_nm: i64,
    pub dst_along_min_nm: i64,
    pub dst_along_max_nm: i64,
    pub inward_bound_nm: i64,
    pub outward_bound_nm: i64,
    pub pairs: Vec<BankPair>,
}

fn pad_half_extent(pad: &Pad, axis: usize) -> i64 {
    if let Some((_, half2)) = pad.axial_extents_2x() {
        (half2[axis] + 1) / 2
    } else {
        0
    }
}

fn net_pair_rules(engine: &Engine, net: u32, face: usize) -> Result<Option<PairRules>, Failure> {
    let opp = 1 - face;
    if !engine.layer_policy.track_allowed(net, face)
        || !engine.layer_policy.track_allowed(net, opp)
        || !engine.layer_policy.via_allowed(net, 0, 1)
    {
        return Ok(None);
    }
    let face_name = engine.layer_name(face);
    let opp_name = engine.layer_name(opp);
    let all_layers = engine.all_layers_slice();
    if engine.effective_rules.disallow_track_on(net, face_name)
        || engine.effective_rules.disallow_track_on(net, opp_name)
        || engine.effective_rules.disallow_via_on(net, all_layers)
    {
        return Ok(None);
    }
    let width_face_nm = match engine.effective_rules.track_width_for(net, face_name) {
        Ok(w) => w,
        Err(e) if e.status == Status::Unroutable => return Ok(None),
        Err(e) => return Err(e),
    };
    let width_opp_nm = match engine.effective_rules.track_width_for(net, opp_name) {
        Ok(w) => w,
        Err(e) if e.status == Status::Unroutable => return Ok(None),
        Err(e) => return Err(e),
    };
    let (via_diam_nm, via_drill_nm) =
        match engine.effective_rules.via_dims_for(net, false, all_layers) {
            Ok(d) => d,
            Err(e) if e.status == Status::Unroutable => return Ok(None),
            Err(e) => return Err(e),
        };
    let face_slice = &all_layers[face..=face];
    let opp_slice = &all_layers[opp..=opp];
    let clr_tt_face = engine.effective_rules.pair_clearance(
        net,
        DruItemKind::Track,
        net,
        DruItemKind::Track,
        face_name,
        None,
    );
    let clr_tt_opp = engine.effective_rules.pair_clearance(
        net,
        DruItemKind::Track,
        net,
        DruItemKind::Track,
        opp_name,
        None,
    );
    let clr_tv_face = engine.effective_rules.pair_clearance_on_layer(
        (net, DruItemKind::Track, face_slice),
        (net, DruItemKind::Via, all_layers),
        face_name,
        None,
    );
    let clr_tv_opp = engine.effective_rules.pair_clearance_on_layer(
        (net, DruItemKind::Track, opp_slice),
        (net, DruItemKind::Via, all_layers),
        opp_name,
        None,
    );
    let hclr_face = engine.effective_rules.pair_hole_clearance(
        net,
        DruItemKind::Track,
        face_slice,
        net,
        DruItemKind::Via,
        all_layers,
    );
    let hclr_opp = engine.effective_rules.pair_hole_clearance(
        net,
        DruItemKind::Track,
        opp_slice,
        net,
        DruItemKind::Via,
        all_layers,
    );
    let clr_vv = engine
        .effective_rules
        .pair_clearance_on_layer(
            (net, DruItemKind::Via, all_layers),
            (net, DruItemKind::Via, all_layers),
            face_name,
            None,
        )
        .max(engine.effective_rules.pair_clearance_on_layer(
            (net, DruItemKind::Via, all_layers),
            (net, DruItemKind::Via, all_layers),
            opp_name,
            None,
        ));
    let h2h = engine.effective_rules.pair_hole_to_hole(
        net,
        DruItemKind::Via,
        all_layers,
        net,
        DruItemKind::Via,
        all_layers,
    );
    let vhclr = engine.effective_rules.pair_hole_clearance(
        net,
        DruItemKind::Via,
        all_layers,
        net,
        DruItemKind::Via,
        all_layers,
    );
    let edge_clr = engine
        .effective_rules
        .edge_clearance_for(net, DruItemKind::Via, all_layers);
    let via_pitch_nm = (via_diam_nm + clr_vv)
        .max(via_drill_nm + h2h)
        .max((via_diam_nm + via_drill_nm + 1) / 2 + vhclr);
    let via_track_pitch_face_nm = ((via_diam_nm + width_face_nm + 1) / 2 + clr_tv_face)
        .max((via_drill_nm + width_face_nm + 1) / 2 + hclr_face);
    let via_track_pitch_opp_nm = ((via_diam_nm + width_opp_nm + 1) / 2 + clr_tv_opp)
        .max((via_drill_nm + width_opp_nm + 1) / 2 + hclr_opp);
    Ok(Some(PairRules {
        width_face_nm,
        width_opp_nm,
        via_diam_nm,
        via_drill_nm,
        track_pitch_face_nm: width_face_nm + clr_tt_face,
        track_pitch_opp_nm: width_opp_nm + clr_tt_opp,
        via_pitch_nm,
        via_track_pitch_face_nm,
        via_track_pitch_opp_nm,
        edge_margin_via_nm: (via_diam_nm + 1) / 2 + edge_clr,
        grid_nm: engine.input.rules.grid_nm.max(1),
    }))
}

#[derive(Clone, Copy)]
struct RawPair {
    net: u32,
    src: Point,
    dst: Point,
    face: usize,
    src_half_axis_nm: i64,
    dst_half_axis_nm: i64,
}

/// Detect order-preserving parallel banks pairing single-layer surface pads with
/// through-hole pads on distinct footprints.
pub fn detect_parallel_banks(
    engine: &Engine,
    eligible_nets: Option<&BTreeSet<u32>>,
) -> Result<Vec<DetectedBank>, Failure> {
    if engine.layer_count() != 2
        || engine
            .input
            .routing_options
            .as_ref()
            .is_some_and(|o| o.bus.is_some())
    {
        return Ok(Vec::new());
    }

    let mut pins = BTreeMap::<u32, Vec<&Pad>>::new();
    for pad in &engine.input.pads {
        engine.work.charge(1)?;
        if pad.net == 0 {
            continue;
        }
        if let Some(allowed) = eligible_nets {
            if !allowed.contains(&pad.net) {
                continue;
            }
        }
        if engine.copper.has_generated_for_net(pad.net) {
            continue;
        }
        pins.entry(pad.net).or_default().push(pad);
    }

    let all_layers = engine.all_layers_slice();
    type BankKey = (String, String, usize, i64, i64, usize);
    let mut grouped = BTreeMap::<BankKey, Vec<RawPair>>::new();

    for (net, pads) in &pins {
        if pads.len() < 2 {
            continue;
        }
        for (si, p) in pads.iter().enumerate() {
            engine.work.charge(1)?;
            let Some(sr) = p.footprint_ref.as_ref() else {
                continue;
            };
            if p.drill.is_some() {
                continue;
            }
            let mask = Copper::Pad(p).layer_mask(all_layers);
            if mask.count_ones() != 1 {
                continue;
            }
            let face = mask.trailing_zeros() as usize;
            let a = p.copper_center();
            for (di, q) in pads.iter().enumerate() {
                if si == di {
                    continue;
                }
                engine.work.charge(1)?;
                let Some(dr) = q.footprint_ref.as_ref() else {
                    continue;
                };
                if sr == dr || q.drill.is_none() {
                    continue;
                }
                if Copper::Pad(q).layer_mask(all_layers) != 3 {
                    continue;
                }
                let b = q.copper_center();
                for axis in 0..2 {
                    if a[axis] == b[axis] {
                        continue;
                    }
                    grouped
                        .entry((sr.clone(), dr.clone(), axis, a[axis], b[axis], face))
                        .or_default()
                        .push(RawPair {
                            net: *net,
                            src: a,
                            dst: b,
                            face,
                            src_half_axis_nm: pad_half_extent(p, axis),
                            dst_half_axis_nm: pad_half_extent(q, axis),
                        });
                }
            }
        }
    }

    let mut rows: Vec<_> = grouped.into_iter().filter(|(_, v)| v.len() >= 3).collect();
    rows.sort_by_key(|(k, v)| (std::cmp::Reverse(v.len()), k.clone()));

    let mut claimed_nets = BTreeSet::new();
    let mut banks = Vec::new();
    let bounds = engine.input.bounds;

    for ((_, _, axis, src_axis_nm, dst_axis_nm, face), mut row) in rows {
        let along = 1 - axis;
        let mut freq = BTreeMap::<u32, usize>::new();
        for p in &row {
            *freq.entry(p.net).or_insert(0) += 1;
        }
        row.retain(|p| freq[&p.net] == 1 && !claimed_nets.contains(&p.net));
        if row.len() < 3 {
            continue;
        }
        row.sort_by_key(|p| p.src[along]);
        if row
            .windows(2)
            .any(|w| w[0].src[along] >= w[1].src[along] || w[0].dst[along] >= w[1].dst[along])
        {
            continue;
        }

        let bank_id = banks.len();
        let mut pairs = Vec::with_capacity(row.len());
        let mut max_edge_margin = 0i64;
        for raw in &row {
            engine.work.charge(1)?;
            let Some(rules) = net_pair_rules(engine, raw.net, face)? else {
                continue;
            };
            max_edge_margin = max_edge_margin.max(rules.edge_margin_via_nm);
            pairs.push(BankPair {
                net: raw.net,
                src: raw.src,
                dst: raw.dst,
                face: raw.face,
                axis,
                bank_id,
                bank_index: 0,
                bank_len: 0,
                src_half_axis_nm: raw.src_half_axis_nm,
                dst_half_axis_nm: raw.dst_half_axis_nm,
                rules,
            });
        }
        if pairs.len() < 3 {
            continue;
        }
        let bank_len = pairs.len();
        for (i, p) in pairs.iter_mut().enumerate() {
            p.bank_index = i;
            p.bank_len = bank_len;
            claimed_nets.insert(p.net);
        }

        let dir = (src_axis_nm - dst_axis_nm).signum();
        let min_src_pitch_nm = pairs
            .windows(2)
            .map(|w| w[1].src[along] - w[0].src[along])
            .min()
            .unwrap_or(0);
        let min_dst_pitch_nm = pairs
            .windows(2)
            .map(|w| w[1].dst[along] - w[0].dst[along])
            .min()
            .unwrap_or(0);
        let (inward_bound_nm, outward_bound_nm) = if dir > 0 {
            (
                bounds.max[axis] - max_edge_margin,
                bounds.min[axis] + max_edge_margin,
            )
        } else {
            (
                bounds.min[axis] + max_edge_margin,
                bounds.max[axis] - max_edge_margin,
            )
        };
        let src_along_min_nm = pairs.first().map(|p| p.src[along]).unwrap_or(0);
        let src_along_max_nm = pairs.last().map(|p| p.src[along]).unwrap_or(0);
        let dst_along_min_nm = pairs.first().map(|p| p.dst[along]).unwrap_or(0);
        let dst_along_max_nm = pairs.last().map(|p| p.dst[along]).unwrap_or(0);

        banks.push(DetectedBank {
            bank_id,
            axis,
            face,
            dir,
            src_axis_nm,
            dst_axis_nm,
            corridor_width_nm: src_axis_nm.abs_diff(dst_axis_nm) as i64,
            min_src_pitch_nm,
            min_dst_pitch_nm,
            src_along_min_nm,
            src_along_max_nm,
            dst_along_min_nm,
            dst_along_max_nm,
            inward_bound_nm,
            outward_bound_nm,
            pairs,
        });
    }

    Ok(banks)
}
