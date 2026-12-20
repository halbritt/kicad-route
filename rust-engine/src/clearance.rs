//! Cache dimensions and query radii from the immutable board model.
//! The current copper, prior holes, delay constraints and work charges
//! are still checked by each caller.
//! An empty static index has no root to visit and therefore charges
//! no work. Only those static visits can be skipped unconditionally.

use super::{Bounds, DruItemKind, Engine, Failure, Status, ViaKind};
use std::cell::Cell;

// The allowed centreline interval is inclusive. Rounding up the half
// width retains the doubled-distance test even for odd widths. An edge
// that cannot fit will have an inverted interval. All inputs have passed
// the board and rule dimension checks (MAX_NM and 2 * MAX_NM).
fn inset_for_copper(mut bounds: Bounds, inset: i64) -> Bounds {
    for i in 0..2 {
        bounds.min[i] += inset;
        bounds.max[i] -= inset;
    }
    bounds
}

#[derive(Clone, Copy)]
pub(super) struct EdgePlan {
    pub(super) bounds: Bounds,
    pub(super) width_nm: i64,
    pub(super) edge_clearance: i64,
    pub(super) pad_radius: i64,
    pub(super) hole_radius: i64,
    pub(super) pair_radius: i64,
    net: u32,
    layer: u8,
    pub(super) has_areas: bool,
    pub(super) has_holes: bool,
    pub(super) has_artwork_or_mask: bool,
}

#[derive(Clone, Copy)]
pub(super) struct ViaPlan {
    net: u32,
    start: usize,
    end: usize,
    kind: ViaKind,
    pub(super) bounds: Bounds,
    pub(super) diam: i64,
    pub(super) drill: i64,
    pub(super) edge_clearance: i64,
    max_count: Option<u32>,
    pub(super) keepout_radius: i64,
    pub(super) copper_radius: i64,
    pub(super) zone_radius: i64,
    pub(super) hole_radius: i64,
    pub(super) via_radius: i64,
    pub(super) has_areas: bool,
    pub(super) has_artwork_or_mask: bool,
    pub(super) has_holes: bool,
}

// A walk often revisits the same net on a few layers. Keep a bounded
// direct-mapped table per engine. Layer collisions only evict a plan.
// Clones and parallel workers start with their own empty tables.
#[derive(Default)]
pub(super) struct Plans {
    edges: [Cell<Option<EdgePlan>>; 4],
    via: Cell<Option<ViaPlan>>,
}

impl Engine {
    #[inline]
    pub(super) fn edge_plan(&self, net: u32, layer: usize) -> Result<Option<EdgePlan>, Failure> {
        let slots = &self.clearance.edges;
        if let Some(plan) = slots[layer % slots.len()].get() {
            if plan.net == net && usize::from(plan.layer) == layer {
                return Ok(Some(plan));
            }
        }
        self.prepare_edge(net, layer)
    }

    fn too_many_vias(&self, net: u32, max: Option<u32>, prior_count: usize) -> bool {
        max.is_some_and(|limit| self.copper.via_count_for_net(net) + prior_count >= limit as usize)
    }

    #[inline]
    pub(super) fn via_plan(
        &self,
        net: u32,
        start: usize,
        end: usize,
        kind: ViaKind,
        prior_count: usize,
    ) -> Result<Option<ViaPlan>, Failure> {
        if let Some(plan) = self.clearance.via.get() {
            if plan.net == net && plan.start == start && plan.end == end && plan.kind == kind {
                // Both the committed copper and the holes in this candidate
                // path can change between adjacent visits to the same layer.
                if self.too_many_vias(net, plan.max_count, prior_count) {
                    return Ok(None);
                }
                return Ok(Some(plan));
            }
        }
        self.prepare_via(net, start, end, kind, prior_count)
    }

    #[inline(never)]
    fn prepare_edge(&self, net: u32, layer_idx: usize) -> Result<Option<EdgePlan>, Failure> {
        let layer_name = &self.layer_names[layer_idx];
        if !self.layer_policy.track_allowed(net, layer_idx)
            || self.effective_rules.disallow_track_on(net, layer_name)
        {
            return Ok(None);
        }
        let r = self.input.rules;
        let width_nm = if net == 0 {
            r.width_nm
        } else {
            match self.effective_rules.track_width_for(net, layer_name) {
                Ok(w) => w,
                Err(e) if e.status == Status::Unroutable => return Ok(None),
                Err(e) => return Err(e),
            }
        };
        let layer_slice = std::slice::from_ref(layer_name);
        let edge_clr =
            self.effective_rules
                .edge_clearance_for(net, DruItemKind::Track, layer_slice);

        let half = (width_nm + 1) / 2;
        let bounds = inset_for_copper(self.input.bounds, half + edge_clr);
        let mask = if layer_name == "F.Cu" || layer_name == "B.Cu" {
            self.max_pad_mask_clearance_nm
        } else {
            0
        };
        let pair = half + self.effective_rules.max_pair_clearance_nm;
        let plan = EdgePlan {
            bounds,
            width_nm,
            edge_clearance: edge_clr,
            pad_radius: pair.max(half + self.max_pad_local_clearance_nm.max(mask)),
            pair_radius: pair,
            hole_radius: half
                + self
                    .effective_rules
                    .max_hole_clearance_nm
                    .max(r.same_net_hole_clearance_nm),
            net,
            layer: layer_idx as u8,
            has_areas: !self.keepout_spatial[layer_idx].is_empty()
                || !self.zone_fill_spatial[layer_idx].is_empty()
                || !self.spoke_corridor_spatial[layer_idx].is_empty(),
            has_holes: !self.hole_spatial.is_empty(),
            has_artwork_or_mask: !self.artwork_spatial[layer_idx].is_empty()
                || !self.input.mask_apertures.is_empty(),
        };
        self.clearance.edges[layer_idx % self.clearance.edges.len()].set(Some(plan));
        Ok(Some(plan))
    }

    #[inline(never)]
    fn prepare_via(
        &self,
        net: u32,
        start_idx: usize,
        end_idx: usize,
        kind: ViaKind,
        prior_count: usize,
    ) -> Result<Option<ViaPlan>, Failure> {
        let l_count = self.layer_names.len();
        if l_count < 2
            || start_idx >= end_idx
            || end_idx >= l_count
            || !self.layer_policy.via_allowed(net, start_idx, end_idx)
        {
            return Ok(None);
        }
        match kind {
            ViaKind::Through => {
                if start_idx != 0 || end_idx + 1 != l_count {
                    return Ok(None);
                }
            }
            ViaKind::BlindBuried => {
                if !self.effective_rules.allow_blind_buried_vias
                    || (start_idx == 0 && end_idx + 1 == l_count)
                {
                    return Ok(None);
                }
            }
            ViaKind::Micro => {
                if !self.effective_rules.allow_microvias
                    || end_idx != start_idx + 1
                    || (start_idx != 0 && end_idx + 1 != l_count)
                {
                    return Ok(None);
                }
            }
        }
        let max_count = self.effective_rules.net(net).max_via_count;
        if self.too_many_vias(net, max_count, prior_count) {
            return Ok(None);
        }
        let span_layers = &self.layer_names[start_idx..=end_idx];
        if self.effective_rules.disallow_via_on(net, span_layers) {
            return Ok(None);
        }
        let (diam, drill) =
            match self
                .effective_rules
                .via_dims_for(net, kind == ViaKind::Micro, span_layers)
            {
                Ok(dims) => dims,
                Err(e) if e.status == Status::Unroutable => return Ok(None),
                Err(e) => return Err(e),
            };
        let edge_clr = self
            .effective_rules
            .edge_clearance_for(net, DruItemKind::Via, span_layers);

        let half = (diam + 1) / 2;
        let bounds = inset_for_copper(self.input.bounds, half + edge_clr);
        let r = self.input.rules;
        let mask_pad_clr = self.max_pad_mask_clearance_nm;
        let any_outer_layer = (start_idx..=end_idx)
            .any(|idx| matches!(self.layer_names[idx].as_str(), "F.Cu" | "B.Cu"));
        let max_copper_query_clr = self
            .effective_rules
            .max_pair_clearance_nm
            .max(self.max_pad_local_clearance_nm)
            .max(self.max_zone_local_clearance_nm)
            .max(self.effective_rules.max_hole_clearance_nm)
            .max(if any_outer_layer { mask_pad_clr } else { 0 });

        let max_hole_clr = self
            .effective_rules
            .max_hole_clearance_nm
            .max(self.effective_rules.max_hole_to_hole_nm)
            .max(r.same_net_hole_clearance_nm);

        let plan = ViaPlan {
            net,
            start: start_idx,
            end: end_idx,
            kind,
            bounds,
            diam,
            drill,
            edge_clearance: edge_clr,
            max_count,
            keepout_radius: half,
            zone_radius: half
                + self
                    .effective_rules
                    .max_pair_clearance_nm
                    .max(self.max_zone_local_clearance_nm),
            copper_radius: (diam.max(drill) + 1) / 2
                + max_copper_query_clr.max(r.same_net_hole_clearance_nm),
            hole_radius: half + max_hole_clr,
            via_radius: half + max_copper_query_clr.max(max_hole_clr),
            has_areas: (start_idx..=end_idx).any(|l| {
                !self.keepout_spatial[l].is_empty()
                    || !self.zone_fill_spatial[l].is_empty()
                    || !self.spoke_corridor_spatial[l].is_empty()
            }),
            has_artwork_or_mask: (start_idx..=end_idx).any(|l| !self.artwork_spatial[l].is_empty())
                || !self.input.mask_apertures.is_empty(),
            has_holes: !self.hole_spatial.is_empty(),
        };
        self.clearance.via.set(Some(plan));
        Ok(Some(plan))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Input, Via};
    use crate::search::PlacedViaKey;

    fn engine() -> Engine {
        let mut input: Input = serde_json::from_value(serde_json::json!({
            "version": 1, "source_id": "0".repeat(64),
            "layer":"F.Cu", "layers":["F.Cu","B.Cu"],
            "bounds":{"min":[0,0],"max":[100,100]},
            "rules":{"width_nm":3, "clearance_nm":1, "edge_clearance_nm":1, "grid_nm":10},
            "nets":[{"id":1,"name":"A"},{"id":2,"name":"B"}],
            "pads":[], "tracks":[], "max_expansions":1000
        }))
        .unwrap();
        input.project_rules = Some(
            serde_json::json!({
                "meta":{"version":3},
                "board":{"design_settings":{"rules":{
                    "min_via_diameter":0.000004, "min_through_hole_diameter":0.000002
                }}},
                "net_settings":{"classes":[{
                    "name":"Default", "track_width":0.000003, "clearance":0.000001,
                    "via_diameter":0.000004, "via_drill":0.000002
                }]}
            })
            .to_string(),
        );
        input.custom_rules =
            Some("(version 1)\n(rule \"one\" (constraint via_count (max 1)))".into());
        Engine::new(input).unwrap()
    }

    #[test]
    fn odd_width_preserves_both_limits_and_follows_delay_layers() {
        let mut e = engine();
        assert!(e.legal_edge(1, [3, 20], [97, 20]).unwrap());
        assert!(!e.legal_edge(1, [2, 20], [97, 20]).unwrap());
        assert!(!e.legal_edge(1, [3, 20], [98, 20]).unwrap());
        assert!(!e.legal_edge(1, [i64::MIN, 20], [i64::MAX, 20]).unwrap());
        e.delay_profile_layers.insert(1, ["B.Cu".into()].into());
        assert!(!e.legal_edge(1, [3, 20], [97, 20]).unwrap());
        assert!(e.legal_edge(2, [3, 20], [97, 20]).unwrap());
        assert!(e.legal_edge_on(1, 1, [3, 20], [97, 20]).unwrap());
    }

    #[test]
    fn via_limit_counts_pending_and_generated_holes_after_a_hit() {
        let mut e = engine();
        let probe = |e: &Engine, prior: &[PlacedViaKey]| {
            e.legal_via(1, [60, 60], 0, 1, ViaKind::Through, prior)
                .unwrap()
        };
        assert_eq!(probe(&e, &[]), Some((4, 2)));
        let prior = PlacedViaKey {
            at: [30, 30],
            start_layer: 0,
            end_layer: 1,
            kind: 0,
        };
        assert_eq!(probe(&e, &[prior]), None);
        let via = Via {
            id: String::new(),
            net: 1,
            at: prior.at,
            diameter_nm: 4,
            drill_nm: 2,
            start_layer: "F.Cu".into(),
            end_layer: "B.Cu".into(),
            kind: ViaKind::Through,
            locked: false,
        };
        e.copper.begin(&e.work).unwrap();
        e.copper.insert_via(via, &e.work).unwrap();
        assert_eq!(probe(&e, &[]), None);
        e.copper.rollback();
        assert_eq!(probe(&e, &[]), Some((4, 2)));
    }
}
