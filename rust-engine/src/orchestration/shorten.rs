//! Revisit generated signal joins after stitching the measured planes.
//! The successful, refilled board stays private and intact until a complete
//! second native validation also preserves its measured pours.
use super::*;
use crate::{
    corners, diff_pair,
    model::{Failure, Track, Via},
    Engine,
};

type Error = (OperationStatus, String);

mod landings;

fn eligible(q: &Input, plan: &Output) -> bool {
    if (q.layers.len() <= 2 && !(crate::refill_search::eligible(q) && plan.diff_pairs.is_empty()))
        || plan.status != Status::Complete
        || !plan.removed_track_ids.is_empty()
        || plan.added_tracks.len() < 2
        || !plan.bus_groups.is_empty()
        || q.routing_options.as_ref().is_some_and(|o| {
            !o.net_filters.is_empty()
                || o.bus.is_some()
                || !o.length_match_groups.is_empty()
                || !o.ac_couple_chains.is_empty()
                || o.pair_impedance_ohm.is_some()
        })
        || plan
            .work_used
            .saturating_add((plan.added_tracks.len() + plan.added_vias.len()) as u64)
            >= q.limits.max_work
    {
        return false;
    }
    // Use the same occupied-face test as the engine. Ordinary multilayer
    // routing already ran its join pass and needs no extra native work.
    let mut face = BTreeMap::new();
    q.zones.iter().filter(|z| z.refillable).any(|z| {
        z.layer_fills.iter().any(|f| {
            !f.polygons.is_empty() && *face.entry(z.net).or_insert(f.layer.as_str()) != f.layer
        })
    })
}

fn rewrite(e: &mut Engine, plan: &Output) -> Result<(Vec<Track>, Vec<Via>), Failure> {
    e.operation(|tx| {
        let e = &mut *tx.engine;
        for t in &plan.added_tracks {
            e.copper.insert(t.clone(), &e.work)?;
        }
        for v in &plan.added_vias {
            e.copper.insert_via(v.clone(), &e.work)?;
        }
        // The copper store owns temporary sequence IDs. Index the original
        // tracks in insertion order so an unchanged item keeps its plan ID.
        let n = plan.added_tracks.len();
        e.work.search_storage(n.saturating_mul(2))?;
        e.work
            .charge_each(n as u64 * (2 + n.max(1).ilog2() as u64))?;
        let original: BTreeMap<_, _> = e
            .copper
            .generated()
            .zip(&plan.added_tracks)
            .map(|(t, old)| (t.id.clone(), old))
            .collect();
        let pairs = diff_pair::plan_diff_pairs(e)?;
        e.delay_profile_layers = diff_pair::delay_profile_layers(e, &pairs);
        let mut fixed = pairs.protected_nets;
        fixed.extend(pairs.routed_pair_nets);
        for pair in &plan.diff_pairs {
            e.work.charge_each(2)?;
            fixed.extend([pair.pos_net, pair.neg_net]);
        }
        let vias = if e.layer_count() == 2 {
            diff_pair::protect_named_pairs(e, &mut fixed)?;
            landings::tighten(e, fixed, &original, &plan.added_vias)?
        } else {
            corners::after_refill(e, fixed)?;
            plan.added_vias.clone()
        };
        let mut tracks = Vec::with_capacity(n);
        for t in e.copper.generated() {
            e.work.charge_each(2 + n.max(1).ilog2() as u64)?;
            let mut out = t.clone();
            if let Some(&old) = original.get(&t.id) {
                out.id.clone_from(&old.id);
                if &out != old {
                    return Err(Failure::new(Status::Unroutable, "retained segment changed"));
                }
            } else {
                out.id = rail::make_id(&plan.source_id, t.net, t.start, t.end, &t.layer);
            }
            tracks.push(out);
        }
        Ok((tracks, vias))
    })
}

fn propose(
    q: &Input,
    fill: &export::RefilledCopperData,
    plan: &mut Output,
    deadline: Instant,
) -> Result<Option<Output>, Failure> {
    let mut input = q.clone();
    for zone in &mut input.zones {
        let Some(data) = fill.zones.get(&zone.id) else {
            return Ok(None);
        };
        zone.layer_fills.clone_from(data);
    }
    if fill.zones.len() != q.zones.len() || !fill.teardrops.is_empty() || !eligible(&input, plan) {
        return Ok(None);
    }
    if input.layers.len() == 2 {
        // Limit the optional joins to free space in the accepted refill.
        // Only the private clearance index sees fixed polygons. Publication
        // still uses the original request and requires a new native refill.
        for zone in &mut input.zones {
            zone.refillable = false;
            zone.filled = zone.layer_fills.iter().any(|f| !f.polygons.is_empty());
        }
    }
    // Keep the cumulative counters even if the edit is later rejected.
    // No search expansions or changes to existing copper are allowed.
    let count = (plan.added_tracks.len() + plan.added_vias.len()) as u64;
    plan.work_used += count;
    input.limits.max_work -= plan.work_used;
    let mut e = match Engine::new_with_control(input, Some(route_control(deadline))) {
        Ok(e) => e,
        Err(err) => {
            plan.work_used += err.work_used;
            return Err(err);
        }
    };
    let edits = rewrite(&mut e, plan);
    plan.work_used += e.work_used();
    let (tracks, vias) = edits?;
    if (tracks == plan.added_tracks && vias == plan.added_vias)
        || tracks.len() > plan.added_tracks.len()
    {
        return Ok(None);
    }
    let trial = Output {
        added_tracks: tracks,
        added_vias: vias,
        ..plan.clone()
    };
    // On two layers a shorter path can also eliminate a layer change.
    // Require a length saving even when there are fewer vias. Lengths
    // are rounded down per segment, so allow one nm for each new segment.
    if q.layers.len() == 2
        && crate::generated_track_length_nm(&trial) + trial.added_tracks.len() as u128
            >= crate::generated_track_length_nm(plan)
    {
        return Ok(None);
    }
    Ok((copper_metric(&trial) < copper_metric(plan)).then_some(trial))
}

// Require the saved polygons, including every antipad, to stay fixed
// underneath both the untouched signals and the new outer joins.
fn same_internal_fill(
    q: &Input,
    before: &export::RefilledCopperData,
    after: &export::RefilledCopperData,
) -> bool {
    let inner = &q.layers[1..q.layers.len() - 1];
    after.teardrops.is_empty()
        && before.zones.len() == after.zones.len()
        && before.zones.iter().all(|(id, faces)| {
            after.zones.get(id).is_some_and(|other| {
                faces
                    .iter()
                    .filter(|f| inner.contains(&f.layer))
                    .eq(other.iter().filter(|f| inner.contains(&f.layer)))
            })
        })
}

pub(super) fn after_validation(
    writer: &apply::CopperWriter<'_>,
    measured_route: bool,
    saved: Vec<u8>,
    plan: &mut Output,
    deadline: Instant,
    result: &mut OperationResult,
    validate: impl FnOnce(&mut Output, &[u8], Instant, &mut OperationResult) -> Result<Vec<u8>, Error>,
) -> Result<Vec<u8>, Error> {
    let q = writer.request().map_err(format_error_to_op_status)?;
    if (q.layers.len() == 2 && !measured_route) || !eligible(q, plan) {
        return Ok(saved);
    }
    check_cancel_or_deadline(deadline)?;
    let start = Instant::now();
    // Reserve time to publish the checked route even if an optional DRC
    // cannot finish. Cancellation and the parent deadline still take priority.
    let stop = start + deadline.saturating_duration_since(start) / 2;
    let Some(shift) = writer.applied_shift() else {
        return Ok(saved);
    };
    let Ok(fill) = export::extract_route_refill(&saved, shift, q, plan) else {
        return Ok(saved);
    };
    let next = propose(q, &fill, plan, stop);
    check_cancel_or_deadline(deadline)?;
    result.routing = Some(summarize_routing(plan));
    let detail = match &next {
        Ok(Some(_)) => "checking shorter signal joins after plane stitching".to_owned(),
        Ok(None) => "retained the validated joins after plane stitching".to_owned(),
        Err(e) => format!(
            "retained the validated joins after {:?}: {}",
            e.status, e.reason
        ),
    };
    let phase = result.phases.len();
    result.phases.push(PhaseRecord {
        phase: "rust_shorten".into(),
        status: if next.is_err() { "failed" } else { "ok" }.into(),
        elapsed_ms: start.elapsed().as_millis() as u64,
        detail: Some(detail),
        child: None,
    });
    let mut trial = match next {
        Ok(Some(trial)) => trial,
        Err(e) if matches!(e.status, Status::InternalError | Status::Cancelled) => {
            return Err((map_routing_status(e.status), e.reason));
        }
        _ => return Ok(saved),
    };
    let checked = validate(&mut trial, &saved, stop, result).and_then(|bytes| {
        let next = export::extract_route_refill(&bytes, shift, q, &trial)
            .map_err(format_error_to_op_status)?;
        if !same_internal_fill(q, &fill, &next) {
            return Err((
                OperationStatus::NativeValidationFailed,
                "internal fill changed".into(),
            ));
        }
        Ok(bytes)
    });
    check_cancel_or_deadline(deadline)?;
    let bytes = select(plan, saved, trial, checked, &mut result.phases[phase])?;
    result.routing = Some(summarize_routing(plan));
    Ok(bytes)
}

// Commit the plan and its validated bytes together. The original plan
// already includes the work charged for the optional attempt.
fn select(
    plan: &mut Output,
    saved: Vec<u8>,
    trial: Output,
    checked: Result<Vec<u8>, Error>,
    phase: &mut PhaseRecord,
) -> Result<Vec<u8>, Error> {
    match checked {
        Ok(board) => {
            *plan = trial;
            phase.detail = Some("accepted shorter signal joins after native refill".into());
            Ok(board)
        }
        Err(e @ (OperationStatus::Cancelled | OperationStatus::InternalError, _)) => Err(e),
        Err((status, _)) => {
            phase.status = "failed".into();
            phase.detail = Some(format!(
                "retained the validated route after {status:?} on shorter joins"
            ));
            Ok(saved)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub(super) fn board() -> (Input, Output) {
        let outline = [[5, 5], [95, 5], [95, 95], [5, 95]];
        let pads = [[10, 10], [50, 50], [80, 50]]
            .into_iter()
            .enumerate()
            .map(|(i, at)| {
                json!({
                    "id":format!("10000000-0000-4000-8000-{:012}",i+1),"net":1,"at":at,
                    "shape":{"kind":"circle","radius_nm":2}
                })
            })
            .collect::<Vec<_>>();
        let q:Input = serde_json::from_value(json!({
          "version":1,"source_id":"1".repeat(64),"layer":"F.Cu","bounds":{"min":[0,0],"max":[100,100]},
          "layers":["F.Cu","In1.Cu","In2.Cu","B.Cu"],
          "rules":{"width_nm":2,"grid_nm":2,"clearance_nm":1,"edge_clearance_nm":0},
          "nets":[{"id":1,"name":"signal"},{"id":2,"name":"plane"}],
          "pads":pads,"tracks":[],"max_expansions":10000,
          "zones":[{"id":"30000000-0000-4000-8000-000000000001","net":2,
          "layers":["In1.Cu","In2.Cu"],"connection":"solid","refillable":true,"filled":true,
          "outer":outline,"layer_fills":[{"layer":"In1.Cu","polygons":[{"outer":outline}]},
          {"layer":"In2.Cu","polygons":[{"outer":outline}]}]}]
        })).unwrap();
        let added_tracks = [
            ([50, 10], [10, 10]),
            ([50, 10], [50, 50]),
            ([80, 50], [50, 50]),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (start, end))| Track {
            id: format!("50000000-0000-4000-8000-{:012}", i + 1),
            net: 1,
            layer: q.layer.clone(),
            start,
            end,
            width_nm: 2,
            locked: false,
        })
        .collect();
        let plan = Output {
            diff_pairs: Vec::new(),
            bus_groups: Vec::new(),
            version: RESULT_VERSION,
            source_id: q.source_id.clone(),
            request_sha256: Some("a".repeat(64)),
            status: Status::Complete,
            added_tracks,
            added_vias: Vec::new(),
            removed_track_ids: Vec::new(),
            expanded_states: q.max_expansions,
            work_used: 400,
            reason: None,
        };
        (q, plan)
    }
    fn measured(q: &Input) -> export::RefilledCopperData {
        export::RefilledCopperData {
            zones: q
                .zones
                .iter()
                .map(|z| (z.id.clone(), z.layer_fills.clone()))
                .collect(),
            teardrops: Vec::new(),
        }
    }
    fn limit() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    #[test]
    fn shortcuts_use_the_saved_fill_on_the_actual_face() {
        let (mut q, first) = board();
        q.layers = vec!["F.Cu".into(), "B.Cu".into()];
        let zone = &mut q.zones[0];
        zone.layers.clone_from(&q.layers);
        for (layer, fill) in q.layers.iter().zip(&mut zone.layer_fills) {
            fill.layer.clone_from(layer);
        }
        let mut fill = measured(&q);
        let faces = fill.zones.values_mut().next().unwrap();
        faces[0].polygons[0].outer = vec![[27, 27], [33, 27], [33, 33], [27, 33]];
        faces[1].polygons[0].outer = vec![[67, 67], [73, 67], [73, 73], [67, 73]];
        let mut plan = first.clone();
        assert!(propose(&q, &fill, &mut plan, limit()).unwrap().is_none());
        assert!(plan.work_used > first.work_used);
        assert_eq!(plan.added_tracks, first.added_tracks);
        assert!(q.zones[0].refillable);

        let (front, back) = fill.zones.values_mut().next().unwrap().split_at_mut(1);
        std::mem::swap(&mut front[0].polygons, &mut back[0].polygons);
        let trial = propose(&q, &fill, &mut plan, limit()).unwrap().unwrap();
        assert_eq!(trial.added_tracks.len(), 2);
        assert_eq!(trial.request_sha256, first.request_sha256);
        assert_eq!(trial.expanded_states, first.expanded_states);
    }

    #[test]
    fn two_layer_jog_keeps_taps_landings_and_opposite_fill_crossings() {
        for case in ["clear", "shift", "return", "thermal", "tap", "pair"] {
            let (mut q, first) = board();
            q.layers = vec!["F.Cu".into(), "B.Cu".into()];
            let z = &mut q.zones[0];
            z.layers.clone_from(&q.layers);
            for (layer, face) in q.layers.iter().zip(&mut z.layer_fills) {
                face.layer.clone_from(layer);
                face.polygons[0].outer = vec![[65, 65], [75, 65], [75, 75], [65, 75]];
            }
            // The old path crosses a small island twice around the first bend.
            if case == "return" {
                z.layer_fills[1].polygons[0].outer = vec![[48, 8], [52, 8], [52, 12], [48, 12]];
            }
            // Taps on both shoulders prevent either full elbow from moving.
            q.pads[1].at = [17, 10];
            let mut tap = q.pads[1].clone();
            tap.at = [75, 50];
            tap.id = "10000000-0000-4000-8000-000000000004".into();
            q.pads.push(tap);
            if matches!(case, "thermal" | "tap" | "shift") {
                let mut p = q.pads[1].clone();
                p.id = "10000000-0000-4000-8000-000000000005".into();
                p.net = 2;
                match case {
                    "tap" => {
                        p.net = 1;
                        p.at = [50, 30];
                    }
                    // A legal approach beside the pad still occupies its relief.
                    "thermal" => {
                        p.at = [15, 17];
                        p.thermal_gap_nm = Some(5);
                    }
                    _ => p.at = [40, 20],
                }
                q.pads.push(p);
            }
            if case == "pair" {
                q.nets[0].name = "CLKP".into();
                q.nets.push(crate::model::Net {
                    id: 3,
                    name: "CLKN".into(),
                });
            }
            let mut plan = first.clone();
            let trial = propose(&q, &measured(&q), &mut plan, limit()).unwrap();
            assert_eq!(plan.added_tracks, first.added_tracks);
            assert!(plan.work_used > first.work_used && plan.work_used <= q.limits.max_work);
            if !matches!(case, "clear" | "shift") {
                assert!(trial.is_none(), "{case}");
                continue;
            }
            let trial = trial.unwrap_or_else(|| panic!("missing legal jog {case}"));
            assert_eq!(trial.added_tracks.len(), 3);
            assert_eq!(trial.expanded_states, first.expanded_states);
            assert_eq!(trial.added_vias, first.added_vias);
            let diagonal = trial
                .added_tracks
                .iter()
                .find(|t| t.start[1] != t.end[1] && t.start[0] != t.end[0])
                .unwrap();
            let [x, y] = diagonal.start;
            assert_eq!(y, 10);
            assert_eq!(diagonal.end, [x + 40, 50]);
            assert_eq!(x == 30, case == "clear");
            assert!(x > 20 && x + 40 < 72);
            if case == "clear" {
                // A tighter global limit leaves a smaller share for this
                // sweep. Its failure must not consume the publication reserve.
                q.limits.max_work = plan.work_used;
                let mut limited = first.clone();
                let skipped = propose(&q, &measured(&q), &mut limited, limit()).unwrap();
                assert!(skipped.is_none());
                assert_eq!(limited.added_tracks, first.added_tracks);
                assert!(
                    limited.work_used > first.work_used && limited.work_used <= q.limits.max_work
                );
            }
        }
    }

    #[test]
    fn measured_shortcuts_keep_complementary_signals_fixed() {
        let (mut q, first) = board();
        q.layers = vec!["F.Cu".into(), "B.Cu".into()];
        let zone = &mut q.zones[0];
        zone.layers.clone_from(&q.layers);
        for (layer, face) in q.layers.iter().zip(&mut zone.layer_fills) {
            face.layer.clone_from(layer);
            face.polygons[0].outer = vec![[65, 65], [75, 65], [75, 75], [65, 75]];
        }
        let fill = measured(&q);
        let mut positive = first.clone();
        q.nets[0].name = "/bus/D+".into();
        q.nets.push(crate::model::Net {
            id: 3,
            name: "/other/D-".into(),
        });
        assert!(propose(&q, &fill, &mut positive, limit())
            .unwrap()
            .is_some());

        for (a, b) in [
            ("/bus/D+", "/bus/D-"),
            ("RX_N_2", "RX_P_2"),
            ("CLKP", "CLKN"),
        ] {
            q.nets[0].name = a.into();
            q.nets[2].name = b.into();
            let mut plan = first.clone();
            assert!(propose(&q, &fill, &mut plan, limit()).unwrap().is_none());
            assert_eq!(plan.added_tracks, first.added_tracks);
            assert_eq!(plan.added_vias, first.added_vias);
            assert_eq!(plan.expanded_states, first.expanded_states);
            assert!(plan.work_used > first.work_used);
        }
    }

    #[test]
    fn proposal_reuses_no_search_and_preserves_existing_identities() {
        let (q, mut first) = board();
        let original = first.clone();
        let trial = propose(&q, &measured(&q), &mut first, limit())
            .unwrap()
            .unwrap();
        assert_eq!(first.added_tracks, original.added_tracks);
        assert!(trial.work_used > original.work_used && trial.work_used <= q.limits.max_work);
        assert_eq!(trial.work_used, first.work_used);
        assert_eq!(trial.expanded_states, original.expanded_states);
        assert_eq!(trial.request_sha256, original.request_sha256);
        assert_eq!(trial.added_tracks.len(), 2);
        assert!(trial.added_tracks.contains(&first.added_tracks[2]));
        assert!(trial
            .added_tracks
            .iter()
            .all(|t| !first.added_tracks[..2].iter().any(|old| old.id == t.id)));
        assert!(copper_metric(&trial) < copper_metric(&first));
        let mut repeat = original;
        let second = propose(&q, &measured(&q), &mut repeat, limit())
            .unwrap()
            .unwrap();
        assert_eq!(trial.added_tracks, second.added_tracks);
        assert_eq!(first.work_used, repeat.work_used);
    }

    #[test]
    fn missing_or_one_sided_refill_cannot_trigger_shortcuts() {
        let (q, mut first) = board();
        let mut no_faces = measured(&q);
        no_faces.zones.clear();
        let mut one = measured(&q);
        one.zones.values_mut().next().unwrap().pop();
        for fill in [no_faces, one] {
            assert!(propose(&q, &fill, &mut first, limit()).unwrap().is_none());
            assert_eq!(first.work_used, 400);
        }
    }

    #[test]
    fn no_partial_edits_escape_a_work_limit() {
        let (mut q, mut first) = board();
        let initial = first.added_tracks.clone();
        q.limits.max_work = first.work_used;
        assert!(!eligible(&q, &first));
        q.limits.max_work += 5;
        let failure = propose(&q, &measured(&q), &mut first, limit()).unwrap_err();
        assert_eq!(failure.status, Status::WorkExhausted);
        assert_eq!(first.added_tracks, initial);
        assert!(first.work_used <= q.limits.max_work && first.work_used > 400);
    }

    #[test]
    fn keep_bytes_and_plan_together_when_a_shortcut_fails_validation() {
        let (q, mut first) = board();
        let alt = propose(&q, &measured(&q), &mut first, limit())
            .unwrap()
            .unwrap();
        let prior = first.clone();
        let mut phase = PhaseRecord {
            phase: "rust_shorten".into(),
            status: "ok".into(),
            elapsed_ms: 0,
            detail: None,
            child: None,
        };
        for status in [
            OperationStatus::NativeValidationFailed,
            OperationStatus::ChildProcessError,
            OperationStatus::OperationTimeout,
            OperationStatus::Cancelled,
            OperationStatus::InternalError,
        ] {
            let answer = select(
                &mut first,
                b"accepted".to_vec(),
                alt.clone(),
                Err((status, "trial failed".into())),
                &mut phase,
            );
            if matches!(
                status,
                OperationStatus::Cancelled | OperationStatus::InternalError
            ) {
                assert_eq!(answer.unwrap_err().0, status);
            } else {
                assert_eq!(answer.unwrap(), b"accepted");
                assert_eq!(phase.status, "failed");
            }
            assert_eq!(first.added_tracks, prior.added_tracks);
            assert_eq!(first.work_used, prior.work_used);
        }
        phase.status = "ok".into();
        let bytes = select(
            &mut first,
            b"accepted".to_vec(),
            alt.clone(),
            Ok(b"shorter".to_vec()),
            &mut phase,
        )
        .unwrap();
        assert_eq!(bytes, b"shorter");
        assert_eq!(first.added_tracks, alt.added_tracks);
        assert_eq!(first.work_used, prior.work_used);
    }

    #[test]
    fn avoid_new_openings_and_keep_the_original_reference_at_each_join() {
        for (layer, square, allowed) in [
            ("In1.Cu", [26, 26], false), // New diagonal crosses this opening.
            ("In1.Cu", [24, 30], false), // One corner touches the diagonal.
            ("In1.Cu", [26, 7], false),  // The old horizontal leg crossed it.
            ("In1.Cu", [24, 31], true),  // One unit clear of the corner.
            ("In2.Cu", [26, 26], true),  // Not the neighboring layer.
        ] {
            let (q, mut first) = board();
            let mut fill = measured(&q);
            let [x, y] = square;
            let face = fill
                .zones
                .values_mut()
                .next()
                .unwrap()
                .iter_mut()
                .find(|f| f.layer == layer)
                .unwrap();
            face.polygons[0]
                .holes
                .push(vec![[x, y], [x, y + 6], [x + 6, y + 6], [x + 6, y]]);
            let before = first.added_tracks.clone();
            let trial = propose(&q, &fill, &mut first, limit()).unwrap();
            assert_eq!(trial.is_some(), allowed, "{layer} {square:?}");
            assert_eq!(first.added_tracks, before);
        }
    }

    #[test]
    fn same_area_or_missing_polygon_does_not_prove_saved_coverage() {
        let (q, _) = board();
        let before = measured(&q);
        let mut after = before.clone();
        assert!(same_internal_fill(&q, &before, &after));
        let face = &mut after.zones.values_mut().next().unwrap()[1];
        for p in &mut face.polygons[0].outer {
            p[0] += 1;
        }
        assert!(!same_internal_fill(&q, &before, &after));
        after.zones.values_mut().next().unwrap().pop();
        assert!(!same_internal_fill(&q, &before, &after));
        after.zones.clear();
        assert!(!same_internal_fill(&q, &before, &after));
    }

    #[test]
    fn internal_signals_keep_their_original_tracks() {
        for layer in ["In1.Cu", "In2.Cu"] {
            let (q, mut first) = board();
            for t in &mut first.added_tracks {
                t.layer = layer.into();
            }
            assert!(propose(&q, &measured(&q), &mut first, limit())
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn back_joins_use_the_adjacent_inner_layer() {
        let (mut q, mut first) = board();
        for t in &mut first.added_tracks {
            t.layer = "B.Cu".into();
        }
        for pad in &mut q.pads {
            pad.layers = vec!["B.Cu".into()];
        }
        let mut fill = measured(&q);
        let faces = fill.zones.values_mut().next().unwrap();
        faces[1].polygons[0]
            .holes
            .push(vec![[24, 24], [24, 32], [32, 32], [32, 24]]);
        let mut prior = first.clone();
        assert!(propose(&q, &measured(&q), &mut prior, limit())
            .unwrap()
            .is_some());
        assert!(propose(&q, &fill, &mut first, limit()).unwrap().is_none());
    }

    #[test]
    fn require_every_interval_next_to_a_hole_to_stay_short_or_shrink() {
        for (hole, allowed) in [
            // Both paths cross x+y=32 and x+y=48. The direct path
            // shortens the prefix, the opening and the remaining run.
            (vec![[8, 24], [8, 40], [40, 8], [24, 8]], true),
            // Crossing the same hole twice can still expose more copper.
            // The diagonal spends 11 sqrt(2) units in this hole, not 11.
            (vec![[20, 8], [20, 38], [31, 38], [31, 8]], false),
        ] {
            let (q, mut first) = board();
            let mut fill = measured(&q);
            fill.zones.values_mut().next().unwrap()[0].polygons[0]
                .holes
                .push(hole);
            assert_eq!(
                propose(&q, &fill, &mut first, limit()).unwrap().is_some(),
                allowed
            );
        }
    }
}
