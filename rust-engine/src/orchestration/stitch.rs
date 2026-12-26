//! Reconnect a measured isolated pour to live copper on another layer.
//! Placement only produces a new draft. KiCad must refill and check it again.
use crate::{
    budget::{RouteControl, WorkBudget},
    geometry as g,
    model::{Failure, Input, OutlinePolygon, Point, Status, Via, ViaKind, ZoneConnection},
    Engine,
};
use std::collections::BTreeSet;

pub(super) type Islands = BTreeSet<(String, String, usize)>;
type Positions<'a> = BTreeSet<(&'a str, &'a str, usize)>;

fn fits(p: &OutlinePolygon, pt: Point, d: i64, work: &WorkBudget) -> Result<bool, Failure> {
    if p.outer.len() < 3 || !p.holes.is_empty() {
        return Ok(false);
    }
    work.charge(2 * p.outer.len() as u64)?;
    Ok(g::point_in_simple_polygon(pt, &p.outer)
        && p.outer
            .iter()
            .zip(p.outer.iter().cycle().skip(1))
            .all(|(&a, &b)| !g::point_near_segment(pt, a, b, i128::from(d), true)))
}

fn supported(
    e: &Engine,
    flags: &Positions<'_>,
    net: u32,
    source: &str,
    pt: Point,
    d: i64,
) -> Result<bool, Failure> {
    for z in &e.input.zones {
        e.work.charge(1)?;
        if z.net != net || z.connection == ZoneConnection::None {
            continue;
        }
        for f in &z.layer_fills {
            e.work.charge(1)?;
            if source == f.layer {
                continue;
            }
            for (i, p) in f.polygons.iter().enumerate() {
                e.work.charge(1)?;
                if !flags.contains(&(z.id.as_str(), f.layer.as_str(), i))
                    && fits(p, pt, d, &e.work)?
                {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn site(
    e: &Engine,
    islands: &Positions<'_>,
    key: &(String, String, usize),
    tried: &mut u64,
) -> Result<Option<Via>, Failure> {
    let (id, layer, idx) = key;
    e.work.charge(e.input.zones.len() as u64)?;
    let Some(zone) = e.input.zones.iter().find(|z| &z.id == id) else {
        return Ok(None);
    };
    let net = zone.net;
    if net == 0 || zone.connection == ZoneConnection::None || e.layer_names.len() < 2 {
        return Ok(None);
    }
    e.work.charge(zone.layer_fills.len() as u64)?;
    let Some(poly) = zone
        .layer_fills
        .iter()
        .find(|f| &f.layer == layer)
        .and_then(|f| f.polygons.get(*idx))
    else {
        return Ok(None);
    };
    if poly.outer.len() < 3 || !poly.holes.is_empty() {
        return Ok(None);
    }
    let last = e.layer_names.len() - 1;
    let kind = ViaKind::Through;
    let Some(plan) = e.via_plan(net, 0, last, kind, 0)? else {
        return Ok(None);
    };
    let d = plan.diam;
    e.work.charge(poly.outer.len() as u64)?;
    let b = crate::ring_aabb(&poly.outer);
    let margin = (d + 1) / 2;
    let lo = [b.min[0] + margin, b.min[1] + margin];
    let span = [b.max[0] - margin - lo[0], b.max[1] - margin - lo[1]];
    if span.iter().any(|x| *x <= 0) {
        return Ok(None);
    }
    // Test the center first, then offsets of one eighth of the available span.
    let mut best = None;
    let mut width = d;
    for a in [4, 3, 5, 2, 6, 1, 7] {
        for b in [4, 3, 5, 2, 6, 1, 7] {
            if *tried >= e.input.max_expansions {
                return Err(Failure::new(
                    Status::BudgetExhausted,
                    "isolated fill stitch expansion limit",
                ));
            }
            *tried += 1;
            e.work.charge(1)?;
            let pt = [lo[0] + span[0] * a / 8, lo[1] + span[1] * b / 8];
            if !fits(poly, pt, width, &e.work)? || !supported(e, islands, net, layer, pt, d)? {
                continue;
            }
            let Some((diameter_nm, drill_nm)) = e.legal_via(net, pt, 0, last, kind, &[])? else {
                continue;
            };
            if diameter_nm != d || drill_nm != plan.drill {
                continue;
            }
            best = Some(Via {
                id: String::new(),
                net,
                at: pt,
                diameter_nm,
                drill_nm,
                start_layer: e.layer_names[0].clone(),
                end_layer: e.layer_names[last].clone(),
                kind,
                locked: false,
            });
            let mut hi = d + span[0].min(span[1]) + 2;
            while hi - width > 1 {
                let mid = (width + hi) / 2;
                if fits(poly, pt, mid, &e.work)? {
                    width = mid
                } else {
                    hi = mid
                }
            }
        }
    }
    Ok(best)
}

pub(super) fn propose(
    q: &Input,
    islands: &Islands,
    control: RouteControl,
    states: &mut u64,
    work: &mut u64,
) -> Result<Option<Vec<Via>>, Failure> {
    if islands.is_empty()
        || q.routing_options
            .as_ref()
            .is_some_and(|o| !o.net_filters.is_empty())
    {
        return Ok(None);
    }
    if q.max_expansions == 0 {
        return Err(Failure::new(
            Status::BudgetExhausted,
            "no expansions remain for isolated fill",
        ));
    }
    if q.limits.max_work == 0 {
        return Err(Failure::new(
            Status::WorkExhausted,
            "no work remains for isolated fill",
        ));
    }
    let mut e = Engine::new_with_control(q.clone(), Some(control))
        .inspect_err(|err| *work = err.work_used)?;
    let trial = e.operation(|tx| {
        let e = &mut *tx.engine;
        e.work.search_storage(islands.len())?;
        e.work.charge(islands.len() as u64)?;
        let flags: Positions<'_> = islands
            .iter()
            .map(|(z, l, i)| (z.as_str(), l.as_str(), *i))
            .collect();
        for key in islands {
            let Some(v) = site(e, &flags, key, states)? else {
                return Ok(false);
            };
            e.copper.insert_via(v, &e.work)?;
        }
        e.work.charge(islands.len() as u64)?;
        Ok(true)
    });
    *work = e.work_used();
    if !trial? {
        return Ok(None);
    }
    let vias: Vec<_> = e.copper.generated_vias().cloned().collect();
    Ok((vias.len() == islands.len()).then_some(vias))
}

/// Only a warning attributed to a single zone is eligible. Native
/// validation still compares the entire set on the subsequent pass.
pub(super) fn warning_zone(finding: &serde_json::Value) -> Option<&str> {
    if finding["type"] != "isolated_copper" || finding["severity"] != "warning" {
        return None;
    }
    let [item] = finding["items"].as_array()?.as_slice() else {
        return None;
    };
    let id = item["uuid"].as_str()?;
    crate::model::canonical_uuid(id).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        kicad_format::export,
        model::{Limits, ZoneLayerFill},
    };
    use serde_json::json;
    use std::{
        collections::BTreeMap,
        time::{Duration, Instant},
    };
    const ZONE: &str = "12345678-4321-4abc-a000-000000000001";
    fn window() -> RouteControl {
        RouteControl {
            deadline: Instant::now() + Duration::from_secs(30),
            cancelled: || false,
        }
    }
    fn rect(x: i64, y: i64, size: i64) -> OutlinePolygon {
        OutlinePolygon {
            outer: vec![[x, y], [x + size, y], [x + size, y + size], [x, y + size]],
            holes: vec![],
        }
    }
    fn flagged() -> Islands {
        [(ZONE.to_owned(), "F.Cu".to_owned(), 0)]
            .into_iter()
            .collect()
    }
    fn sample() -> Input {
        let mut q: Input = serde_json::from_value(json!({
         "version":1,"source_id":"0".repeat(64),"layer":"F.Cu","layers":["F.Cu","B.Cu"],
         "bounds":{"min":[0,0],"max":[100,100]},
         "rules":{"width_nm":3,"clearance_nm":1,"edge_clearance_nm":1,"grid_nm":10},
         "nets":[{"id":1,"name":"rail"},{"id":2,"name":"other"}],
         "pads":[],"tracks":[],"max_expansions":1000,
         "zones":[{"id":ZONE,"net":1,"layers":["F.Cu","B.Cu"],"outer":rect(4,4,92).outer,
          "filled":true,"island_removal":"never","layer_fills":[
          {"layer":"F.Cu","polygons":[rect(20,20,20)]},
          {"layer":"B.Cu","polygons":[rect(4,4,92)]}]}]
        }))
        .unwrap();
        q.project_rules=Some(json!({
   "meta":{"version":3},"board":{"design_settings":{"rules":{"min_via_diameter":0.000004,"min_through_hole_diameter":0.000002}}},
   "net_settings":{"classes":[{"name":"Default","track_width":0.000003,"clearance":0.000001,"via_diameter":0.000004,"via_drill":0.000002}]}
  }).to_string());
        q
    }
    #[test]
    fn only_one_native_warning_item_can_identify_an_island() {
        let mut finding =
            json!({"severity":"warning","type":"isolated_copper","items":[{"uuid":ZONE}]});
        assert_eq!(warning_zone(&finding), Some(ZONE));
        for (key, value) in [
            ("severity", json!("error")),
            ("type", json!("via_dangling")),
            ("items", json!([])),
            ("items", json!([{"uuid":ZONE},{"uuid":ZONE}])),
            ("items", json!([{"uuid":"bad"}])),
        ] {
            let prev = finding[key].clone();
            finding[key] = value;
            assert_eq!(warning_zone(&finding), None);
            finding[key] = prev;
        }
    }
    #[test]
    fn shifted_islands_must_match_every_saved_marker_exactly_once() {
        let board = format!(
            r#"(kicad_pcb (zone (uuid "{ZONE}")
   (filled_polygon (layer "F.Cu") (island yes) (pts (xy 0 0) (xy 1 0) (xy 1 1) (xy 0 1)))
   (filled_polygon (layer "F.Cu") (island yes) (pts (xy 2 2) (xy 3 2) (xy 3 3) (xy 2 3)))))"#
        );
        let mut f = BTreeMap::from([(
            ZONE.to_owned(),
            vec![ZoneLayerFill {
                layer: "F.Cu".into(),
                polygons: vec![rect(7, -9, 1000000), rect(2000007, 1999991, 1000000)],
            }],
        )]);
        let expected = |n| BTreeMap::from([(ZONE.to_owned(), n)]);
        let parse = |b: &str, m: &BTreeMap<String, Vec<ZoneLayerFill>>, shift, n| {
            export::isolated_fills(b.as_bytes(), shift, m, &expected(n))
        };
        assert_eq!(parse(&board, &f, [7, -9], 2).unwrap().len(), 2);
        assert!(parse(&board, &f, [7, -9], 1).is_none());
        assert!(parse(&board, &f, [7, -8], 2).is_none());
        assert!(parse(
            &board.replace("island yes", "island perhaps"),
            &f,
            [7, -9],
            2
        )
        .is_none());
        for marker in [
            "(island yes)(island no)",
            "(island yes no)",
            "(island)",
            "(island no)",
        ] {
            assert!(parse(&board.replacen("(island yes)", marker, 1), &f, [7, -9], 2).is_none());
        }
        f.get_mut(ZONE).unwrap()[0].polygons.reverse();
        assert_eq!(parse(&board, &f, [7, -9], 2).unwrap().len(), 2);
        f.get_mut(ZONE).unwrap()[0]
            .polygons
            .push(rect(7, -9, 1000000));
        assert!(parse(&board, &f, [7, -9], 2).is_none());
    }
    #[test]
    fn full_disc_requires_clearance_from_all_edges() {
        let w = WorkBudget::new(Limits::default());
        let mut r = rect(0, 0, 10);
        assert!(fits(&r, [5, 5], 9, &w).unwrap());
        assert!(!fits(&r, [5, 5], 10, &w).unwrap());
        assert!(!fits(&r, [9, 4], 3, &w).unwrap());
        assert!(!fits(&r, [20, 5], 1, &w).unwrap());
        r.holes.push(rect(4, 4, 2).outer);
        assert!(!fits(&r, [5, 5], 1, &w).unwrap());
    }
    #[test]
    fn through_stitch_needs_two_layers_and_selected_support() {
        let mut q = sample();
        let (mut states, mut work) = (0, 0);
        let result = propose(&q, &flagged(), window(), &mut states, &mut work)
            .unwrap()
            .unwrap();
        assert_eq!(result.len(), 1);
        let via = &result[0];
        assert_eq!(
            (via.net, via.at, via.diameter_nm, via.drill_nm),
            (1, [30, 30], 4, 2)
        );
        assert_eq!(via.kind, ViaKind::Through);
        assert!(q.vias.is_empty() && work > 0 && states > 0);
        let mut both = flagged();
        both.insert((ZONE.into(), "B.Cu".into(), 0));
        assert!(propose(&q, &both, window(), &mut 0, &mut 0)
            .unwrap()
            .is_none());
        q.routing_options = Some(serde_json::from_value(json!({"net_filters":["other"]})).unwrap());
        assert!(propose(&q, &flagged(), window(), &mut 0, &mut 0)
            .unwrap()
            .is_none());
        q.routing_options = None;
        q.zones[0].layer_fills.pop();
        assert!(propose(&q, &flagged(), window(), &mut 0, &mut 0)
            .unwrap()
            .is_none());
    }
    #[test]
    fn a_later_via_limit_cannot_leave_partial_edits() {
        let mut q = sample();
        q.zones[0].layer_fills[0].polygons.push(rect(60, 60, 20));
        let mut flags = flagged();
        flags.insert((ZONE.into(), "F.Cu".into(), 1));
        assert_eq!(
            propose(&q, &flags, window(), &mut 0, &mut 0)
                .unwrap()
                .unwrap()
                .len(),
            2
        );
        q.custom_rules = Some("(version 1)\n(rule \"one\" (constraint via_count (max 1)))".into());
        assert!(propose(&q, &flags, window(), &mut 0, &mut 0)
            .unwrap()
            .is_none());
        assert!(q.vias.is_empty());
    }
    #[test]
    fn work_and_expansion_limits_preserve_the_failure_kind() {
        let mut q = sample();
        let (mut states, mut work) = (0, 0);
        assert!(propose(&q, &flagged(), window(), &mut states, &mut work)
            .unwrap()
            .is_some());
        let cap = q.limits.max_work;
        q.limits.max_work = work - 1;
        let mut spent = 0;
        assert_eq!(
            propose(&q, &flagged(), window(), &mut 0, &mut spent)
                .unwrap_err()
                .status,
            Status::WorkExhausted
        );
        assert!(spent <= q.limits.max_work);
        q.limits.max_work = cap;
        q.max_expansions = states - 1;
        let mut tried = 0;
        assert_eq!(
            propose(&q, &flagged(), window(), &mut tried, &mut 0)
                .unwrap_err()
                .status,
            Status::BudgetExhausted
        );
        assert_eq!(tried, q.max_expansions);
        let cancelled = RouteControl {
            cancelled: || true,
            ..window()
        };
        assert_eq!(
            propose(&q, &flagged(), cancelled, &mut 0, &mut 0)
                .unwrap_err()
                .status,
            Status::Cancelled
        );
    }
    fn measured(q: &Input) -> super::super::refill::RefilledCopper {
        super::super::refill::RefilledCopper {
            zones: q
                .zones
                .iter()
                .map(|z| (z.id.clone(), z.layer_fills.clone()))
                .collect(),
            teardrops: vec![],
            introduced_violations: 1,
            islands: Some(flagged()),
            native_detail: None,
            thermal_contacts: Default::default(),
        }
    }
    fn draft(q: &Input) -> crate::model::Output {
        crate::model::Output {
            diff_pairs: vec![],
            bus_groups: vec![],
            version: crate::model::RESULT_VERSION,
            source_id: q.source_id.clone(),
            request_sha256: None,
            status: Status::Complete,
            added_tracks: vec![],
            removed_track_ids: vec![],
            added_vias: vec![Via {
                id: "12345678-4321-4abc-b000-000000000002".into(),
                net: 1,
                at: [77, 77],
                diameter_nm: 4,
                drill_nm: 2,
                start_layer: "F.Cu".into(),
                end_layer: "B.Cu".into(),
                kind: ViaKind::Through,
                locked: false,
            }],
            expanded_states: 4,
            work_used: 7,
            reason: None,
        }
    }
    #[test]
    fn reject_inconsistent_native_counts_before_search() {
        use super::super::{refill::repair, OperationStatus};
        for n in [0, 2] {
            let q = sample();
            let mut c = measured(&q);
            c.introduced_violations = n;
            let mut first = draft(&q);
            assert_eq!(
                repair(q, c, &mut first, window()).unwrap_err().0,
                OperationStatus::NativeValidationFailed
            );
            assert_eq!((first.expanded_states, first.work_used), (4, 7));
        }
    }
    #[test]
    fn typed_refill_failures_discard_draft_and_keep_totals() {
        use super::super::{map_routing_status, refill::repair};
        for expected in [
            Status::BudgetExhausted,
            Status::WorkExhausted,
            Status::Cancelled,
        ] {
            let mut q = sample();
            let c = measured(&q);
            let mut first = draft(&q);
            let mut control = window();
            match expected {
                Status::BudgetExhausted => q.max_expansions = first.expanded_states,
                Status::WorkExhausted => q.limits.max_work = first.work_used,
                Status::Cancelled => control.cancelled = || true,
                _ => unreachable!(),
            }
            let (st, _) = repair(q, c, &mut first, control).unwrap_err();
            assert_eq!(st, map_routing_status(expected));
            assert_eq!(first.status, expected);
            assert!(first.added_vias.is_empty());
            assert_eq!(first.expanded_states, 4);
            assert!(first.work_used >= 7);
        }
    }
}
