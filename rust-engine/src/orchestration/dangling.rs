//! Clean generated branches after rip-up or a native dangling warning.
//! The caller must reapply the edits and repeat native validation. A track
//! may contact copper along its length, even with one unconnected endpoint.
use super::neck_search::{Limit, Meter};
use crate::geometry::{point_near_segment, segments_near, tracks_land_together};
use crate::model::{Input, Output, Track, Via};
use std::collections::{BTreeMap, BTreeSet};

/// A displaced track can leave its generated via with no attached copper.
/// KiCad may silently assign that via to a different pour on the next save.
/// Only drop newly detached vias. A via serving pours on more than one
/// layer may be a stitch, even in the absence of tracks.
pub(super) fn prune_detached_vias(
    input: &Input,
    prior: &[Track],
    removed: impl Fn(&str) -> bool,
    tracks: &[Track],
    vias: &mut Vec<Via>,
    meter: &mut Meter,
) -> Result<(), Limit> {
    use crate::geometry::{track_connects_via, via_connects_pad, vias_connect};
    meter.w(prior.len() as u64)?;
    let lost: Vec<_> = prior.iter().filter(|t| removed(&t.id)).collect();
    if lost.is_empty() {
        return Ok(());
    }
    let mut drop = BTreeSet::new();
    'next: for (i, via) in vias.iter().enumerate() {
        meter.w(lost.len() as u64)?;
        if via.locked
            || !lost
                .iter()
                .any(|t| t.net == via.net && track_connects_via(t, via))
        {
            continue;
        }
        let mut plane = None;
        for z in &input.zones {
            meter.w(1)?;
            if z.net == via.net {
                for face in &z.layers {
                    meter.w(1)?;
                    if plane.replace(face).is_some_and(|old| old != face) {
                        continue 'next;
                    }
                }
            }
        }
        for t in input.tracks.iter().chain(tracks) {
            meter.w(1)?;
            if t.net == via.net && track_connects_via(t, via) {
                continue 'next;
            }
        }
        for v in input.vias.iter().chain(vias.iter()) {
            meter.w(1)?;
            if !std::ptr::eq(v, via) && v.net == via.net && vias_connect(v, via) {
                continue 'next;
            }
        }
        for pad in &input.pads {
            meter.w(1 + pad.shape.parts().len() as u64)?;
            if pad.net == via.net && via_connects_pad(via, pad) {
                continue 'next;
            }
        }
        // Be conservative about arbitrary artwork.
        meter.w(input.graphics.len() as u64)?;
        if !input.graphics.iter().any(|g| g.net == via.net) {
            drop.insert(i);
        }
    }
    if !drop.is_empty() {
        meter.w(vias.len() as u64)?;
        let mut i = 0;
        vias.retain(|_| {
            let keep = !drop.contains(&i);
            i += 1;
            keep
        });
    }
    Ok(())
}

pub(super) fn prune_branch(
    input: &Input,
    plan: &mut Output,
    introduced: &BTreeMap<String, usize>,
) -> Option<String> {
    // Multiple reports can describe interacting branches.
    if introduced.len() != 1 || !unconstrained_route(input, plan) {
        return None;
    }
    let (key, &1) = introduced.first_key_value()? else {
        return None;
    };
    let finding: serde_json::Value = serde_json::from_str(key).ok()?;
    if finding["type"] != "track_dangling" || finding["severity"] != "warning" {
        return None;
    }
    let [item] = finding["items"].as_array()?.as_slice() else {
        return None;
    };
    let id = item["uuid"]
        .as_str()
        .filter(|id| crate::model::canonical_uuid(id))?;
    let tracks = &mut plan.added_tracks;
    // Allow for the identifier lookup, counting incident edges and moving
    // the remaining tracks. Subsequent repair inherits the reduced budget.
    let cost = 1 + 3 * tracks.len() as u64;
    let work = plan.work_used.checked_add(cost)?;
    if work > input.limits.max_work {
        return None;
    }
    let index = tracks.iter().position(|t| t.id == id && !t.locked)?;
    let branch = &tracks[index];
    let mut at_start = 0;
    let mut at_end = 0;
    for (i, t) in tracks.iter().enumerate() {
        if i == index || t.net != branch.net || t.layer != branch.layer {
            continue;
        }
        at_start += usize::from(t.start == branch.start || t.end == branch.start);
        at_end += usize::from(t.start == branch.end || t.end == branch.end);
    }
    if !matches!((at_start, at_end), (0, 2..) | (2.., 0)) {
        return None;
    }
    plan.work_used = work;
    Some(tracks.remove(index).id)
}

fn unconstrained_route(input: &Input, plan: &Output) -> bool {
    plan.diff_pairs.is_empty()
        && plan.bus_groups.is_empty()
        && !input.routing_options.as_ref().is_some_and(|o| {
            o.bus.is_some()
                || o.diff_pairs_mode.is_some()
                || !o.explicit_pairs.is_empty()
                || o.length_match_tolerance_nm.is_some()
                || !o.length_match_groups.is_empty()
                || !o.ac_couple_chains.is_empty()
                || !o.net_filters.is_empty()
        })
}

// Use only generated, surviving copper as evidence. A dangling end can
// extend past an interior junction. Dropping the whole segment would split
// the two remaining runs. The next native refill still checks the result.
fn shorten_to_junction(branch: &mut Track, peers: &[Track], marked: &BTreeSet<&str>) -> bool {
    let touches = |a: &Track, b: &Track| {
        segments_near(
            a.start,
            a.end,
            b.start,
            b.end,
            i128::from(a.width_nm) + i128::from(b.width_nm),
            true,
        )
    };
    let mut contacts = peers.iter().filter(|t| {
        t.net == branch.net
            && t.layer == branch.layer
            && !marked.contains(t.id.as_str())
            && touches(t, branch)
    });
    let (Some(a), Some(b), None) = (contacts.next(), contacts.next(), contacts.next()) else {
        return false;
    };
    if touches(a, b) {
        return false;
    }
    // A contact computed in integer nanometres can be rounded by half a
    // nanometre. Snap to the actual neighboring endpoint. Do not infer a
    // junction from an arbitrary crossing or adjacent copper.
    let endpoint = |t: &Track| {
        let mut on_line = [t.start, t.end]
            .into_iter()
            .filter(|&p| point_near_segment(p, branch.start, branch.end, 1, true));
        let p = on_line.next()?;
        on_line.next().is_none().then_some(p)
    };
    let (Some(p), Some(q)) = (endpoint(a), endpoint(b)) else {
        return false;
    };
    let mut trimmed = branch.clone();
    match ([p, q].contains(&branch.start), [p, q].contains(&branch.end)) {
        (true, false) => trimmed.end = if p == branch.start { q } else { p },
        (false, true) => trimmed.start = if p == branch.end { q } else { p },
        _ => return false,
    }
    if trimmed.start == trimmed.end
        || !tracks_land_together(&trimmed, a)
        || !tracks_land_together(&trimmed, b)
    {
        return false;
    }
    *branch = trimmed;
    true
}

/// Keep the original plan as the contact snapshot throughout the pass.
/// Never rely on a track that the same report marked for removal.
pub(super) fn clean_measured(
    input: &Input,
    plan: &Output,
    marked: &BTreeSet<&str>,
    tracks: &mut Vec<Track>,
    work: &mut u64,
) -> bool {
    // Reserve a complete pass over the peer list for each flagged track.
    let scan = plan.added_tracks.len() as u64;
    let allow_trim = unconstrained_route(input, plan);
    let mut changed = false;
    tracks.retain_mut(|t| {
        if t.locked || !marked.contains(t.id.as_str()) {
            return true;
        }
        changed = true;
        if !allow_trim || scan > input.limits.max_work.saturating_sub(*work) {
            return false;
        }
        *work += scan;
        shorten_to_junction(t, &plan.added_tracks, marked)
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{RoutingOptions, Status, Track, RESULT_VERSION};
    use serde_json::json;

    const ID: &str = "00000000-0000-0000-0000-000000000002";

    fn junction() -> (Input, Output) {
        let input: Input = serde_json::from_slice(include_bytes!(
            "../../tests/fixtures/multiterminal-native-two-nets.json"
        ))
        .unwrap();
        let tracks = [[0, 1], [1, 2], [2, 1]]
            .into_iter()
            .enumerate()
            .map(|(i, end)| Track {
                id: format!("00000000-0000-0000-0000-{:012}", i + 1),
                start: [1, 1],
                end,
                layer: "F.Cu".into(),
                net: 1,
                width_nm: 1,
                locked: false,
            })
            .collect();
        let plan = Output {
            version: RESULT_VERSION,
            source_id: input.source_id.clone(),
            request_sha256: None,
            status: Status::Complete,
            added_tracks: tracks,
            added_vias: vec![],
            removed_track_ids: vec![],
            diff_pairs: vec![],
            bus_groups: vec![],
            expanded_states: 5,
            work_used: 20,
            reason: None,
        };
        (input, plan)
    }

    fn warning(id: &str) -> BTreeMap<String, usize> {
        let finding = json!({"type":"track_dangling", "severity":"warning", "items":[{"uuid":id}]});
        BTreeMap::from([(finding.to_string(), 1)])
    }

    fn detached_fixture() -> (Input, Track, Via, Meter) {
        let (mut input, plan) = junction();
        input.layers = vec!["F.Cu".into(), "B.Cu".into()];
        let mut track = plan.added_tracks[0].clone();
        track.start = [7_000_000, 6_000_000];
        track.end = [8_000_000, 6_000_000];
        track.width_nm = 200_000;
        let via = Via {
            id: ID.to_owned(),
            net: track.net,
            at: track.end,
            diameter_nm: 600_000,
            drill_nm: 300_000,
            start_layer: input.layers[0].clone(),
            end_layer: input.layers[1].clone(),
            kind: crate::model::ViaKind::Through,
            locked: false,
        };
        input.zones.push(
            serde_json::from_value(json!({
                "id": "00000000-0000-0000-0000-000000000004", "net": via.net,
                "layers": ["B.Cu"], "outer": [[0,0],[12000000,0],[12000000,12000000],[0,12000000]]
            }))
            .unwrap(),
        );
        let meter = Meter {
            exp: 0,
            max_exp: 0,
            work: 0,
            max_work: 1_000,
        };
        (input, track, via, meter)
    }

    #[test]
    fn rip_up_removes_only_a_via_that_lost_its_last_trace() {
        let (mut input, track, via, mut meter) = detached_fixture();
        let mut separate = via.clone();
        separate.at[1] += 2_000_000;
        separate.id = "00000000-0000-0000-0000-000000000003".into();
        let mut added = vec![via.clone(), separate.clone()];
        let old = std::slice::from_ref(&track);
        prune_detached_vias(&input, old, |_| false, &[], &mut added, &mut meter).unwrap();
        assert_eq!(added.len(), 2);
        let mut crossing = track.clone();
        crossing.end[0] += 1_000_000;
        crossing.layer = "B.Cu".into();
        prune_detached_vias(
            &input,
            old,
            |_| true,
            &[crossing.clone()],
            &mut added,
            &mut meter,
        )
        .unwrap();
        assert_eq!(added.len(), 2);
        input.tracks.push(crossing);
        prune_detached_vias(&input, old, |_| true, &[], &mut added, &mut meter).unwrap();
        assert_eq!(added.len(), 2);
        input.tracks.clear();
        prune_detached_vias(&input, old, |_| true, &[], &mut added, &mut meter).unwrap();
        assert_eq!(added, [separate]);
        assert!(meter.work > 0);
    }

    #[test]
    fn displaced_track_keeps_locked_pad_and_plane_connections() {
        let (mut input, track, via, mut meter) = detached_fixture();
        let mut added = vec![via.clone()];
        let old = std::slice::from_ref(&track);
        added[0].locked = true;
        prune_detached_vias(&input, old, |_| true, &[], &mut added, &mut meter).unwrap();
        added[0].locked = false;
        input.zones[0].layers.push("F.Cu".into());
        prune_detached_vias(&input, old, |_| true, &[], &mut added, &mut meter).unwrap();
        assert_eq!(added.len(), 1);
        input.zones.clear();
        input.pads[0].net = via.net;
        input.pads[0].at = via.at;
        prune_detached_vias(&input, old, |_| true, &[], &mut added, &mut meter).unwrap();
        assert_eq!(added, [via]);
    }

    #[test]
    fn via_cleanup_exhaustion_leaves_the_draft_intact() {
        let (input, track, via, mut meter) = detached_fixture();
        let mut added = vec![via.clone()];
        let old = std::slice::from_ref(&track);
        prune_detached_vias(&input, old, |_| true, &[], &mut added, &mut meter).unwrap();
        assert!(added.is_empty());
        meter.max_work = meter.work - 1;
        meter.work = 0;
        added.push(via.clone());
        assert!(prune_detached_vias(&input, old, |_| true, &[], &mut added, &mut meter).is_err());
        assert_eq!(meter.work, meter.max_work);
        assert_eq!(added, [via]);
    }

    #[test]
    fn removes_only_the_warned_leaf_in_either_direction_and_charges_work() {
        for reverse in [false, true] {
            let (mut input, mut plan) = junction();
            input.limits.max_work = 30;
            if reverse {
                let branch = &mut plan.added_tracks[1];
                std::mem::swap(&mut branch.start, &mut branch.end);
            }
            let mut expected = plan.added_tracks.clone();
            expected.remove(1);
            assert_eq!(
                prune_branch(&input, &mut plan, &warning(ID)).as_deref(),
                Some(ID)
            );
            assert_eq!(plan.added_tracks, expected);
            assert_eq!((plan.work_used, plan.expanded_states), (30, 5));
            assert!(plan.removed_track_ids.is_empty());
        }
    }

    fn unchanged(input: &Input, mut plan: Output, findings: BTreeMap<String, usize>) {
        let before = serde_json::to_vec(&plan).unwrap();
        assert_eq!(prune_branch(input, &mut plan, &findings), None);
        assert_eq!(serde_json::to_vec(&plan).unwrap(), before);
    }

    #[test]
    fn refuses_ambiguous_findings_errors_and_imported_copper() {
        let (mut input, mut plan) = junction();
        let key = warning(ID).into_keys().next().unwrap();
        for other in [
            BTreeMap::from([(key.clone(), 2)]),
            BTreeMap::from([(key.replace("warning", "error"), 1)]),
            BTreeMap::from([(key.replace("track_dangling", "via_dangling"), 1)]),
            BTreeMap::from([(key.clone(), 1), ("{}".into(), 1)]),
            BTreeMap::from([(
                json!({"type":"track_dangling","severity":"warning",
                "items":[{"uuid":ID}, {"uuid":ID}]})
                .to_string(),
                1,
            )]),
        ] {
            unchanged(&input, plan.clone(), other);
        }
        input.tracks.push(plan.added_tracks.remove(1));
        unchanged(&input, plan, warning(ID));
    }

    #[test]
    fn requires_a_single_ended_same_net_and_layer_junction() {
        let (input, plan) = junction();
        let mut other = plan.clone();
        other.added_tracks[0].net = 2;
        unchanged(&input, other, warning(ID));
        let mut other = plan.clone();
        other.added_tracks[0].layer = "B.Cu".into();
        unchanged(&input, other, warning(ID));
        let mut other = plan.clone();
        other.added_tracks[2].end = other.added_tracks[1].end;
        unchanged(&input, other, warning(ID));
        let mut other = plan.clone();
        other.added_tracks[1].locked = true;
        unchanged(&input, other, warning(ID));
        let mut bus = plan;
        bus.bus_groups.push(vec![1, 2]);
        unchanged(&input, bus, warning(ID));
    }

    #[test]
    fn preserves_filtered_plans_and_respects_remaining_budget() {
        let (mut input, plan) = junction();
        input.routing_options = Some(RoutingOptions {
            net_filters: vec!["CLK".into()],
            ..Default::default()
        });
        unchanged(&input, plan.clone(), warning(ID));
        input.routing_options = None;
        input.limits.max_work = 29;
        unchanged(&input, plan, warning(ID));
    }

    fn loose_tail() -> (Input, Output) {
        let (input, mut plan) = junction();
        for t in &mut plan.added_tracks {
            t.width_nm = 100_000;
        }
        let [a, branch, b] = plan.added_tracks.as_mut_slice() else {
            unreachable!()
        };
        a.start = [0, -1_000_000];
        a.end = [0, 0];
        branch.start = [0, 0];
        branch.end = [4_000_000, 0];
        b.start = [2_000_000, 0];
        b.end = [2_000_000, 1_000_000];
        (input, plan)
    }

    #[test]
    fn trims_only_the_excess_past_a_live_junction_in_either_direction() {
        for reverse in [false, true] {
            let (mut input, mut plan) = loose_tail();
            input.limits.max_work = 23;
            if reverse {
                let t = &mut plan.added_tracks[1];
                std::mem::swap(&mut t.start, &mut t.end);
            }
            let mut work = 20;
            let mut tracks = plan.added_tracks.clone();
            assert!(clean_measured(
                &input,
                &plan,
                &BTreeSet::from([ID]),
                &mut tracks,
                &mut work
            ));
            let mut expected = plan.added_tracks.clone();
            let contact = expected[2].start;
            if reverse {
                expected[1].start = contact;
            } else {
                expected[1].end = contact;
            }
            assert_eq!(tracks, expected);
            assert_eq!(work, 23);
            assert_ne!(tracks, plan.added_tracks);
        }
    }

    #[test]
    fn respects_integer_rounding_at_an_oblique_junction() {
        let (_, mut plan) = loose_tail();
        let tracks = &mut plan.added_tracks;
        tracks[1].end = [4_000_000, 1_000_001];
        tracks[2].start = [2_000_000, 500_001];
        let mut branch = tracks[1].clone();
        assert!(shorten_to_junction(
            &mut branch,
            tracks,
            &BTreeSet::from([ID])
        ));
        assert_eq!(branch.end, tracks[2].start);
        tracks[2].start[1] += 1;
        let mut untouched = tracks[1].clone();
        assert!(!shorten_to_junction(
            &mut untouched,
            tracks,
            &BTreeSet::from([ID])
        ));
        assert_eq!(untouched, tracks[1]);
    }

    #[test]
    fn rejects_crossings_ambiguity_and_already_connected_neighbors() {
        let (_, plan) = loose_tail();
        let refuse = |v: Vec<Track>| {
            let mut t = v[1].clone();
            assert!(!shorten_to_junction(&mut t, &v, &BTreeSet::from([ID])));
            assert_eq!(t, v[1]);
        };
        let mut peers = plan.added_tracks.clone();
        peers[2].start[1] = -500_000;
        refuse(peers);
        let mut peers = plan.added_tracks.clone();
        peers[2].start[0] = 20_000;
        refuse(peers);
        let mut peers = plan.added_tracks.clone();
        peers[2].net = 2;
        refuse(peers);
        let mut peers = plan.added_tracks.clone();
        peers[2].layer = "B.Cu".into();
        refuse(peers);
        let mut peers = plan.added_tracks.clone();
        peers[2].end = [3_000_000, 0];
        refuse(peers);
        let mut peers = plan.added_tracks.clone();
        let mut extra = peers[2].clone();
        extra.id = "00000000-0000-0000-0000-000000000004".into();
        extra.start[0] += 1_000_000;
        peers.push(extra);
        refuse(peers);
    }

    #[test]
    fn skips_locked_stubs_and_excludes_other_pending_removals() {
        let (input, mut plan) = loose_tail();
        let mut done = 20;
        plan.added_tracks[1].locked = true;
        let mut tracks = plan.added_tracks.clone();
        assert!(!clean_measured(
            &input,
            &plan,
            &BTreeSet::from([ID]),
            &mut tracks,
            &mut done
        ));
        assert_eq!(tracks, plan.added_tracks);
        assert_eq!(done, 20);
        plan.added_tracks[1].locked = false;
        let mut tracks = plan.added_tracks.clone();
        let marked = BTreeSet::from([ID, plan.added_tracks[2].id.as_str()]);
        assert!(clean_measured(
            &input,
            &plan,
            &marked,
            &mut tracks,
            &mut done
        ));
        assert_eq!(tracks, plan.added_tracks[..1]);
    }

    #[test]
    fn falls_back_to_whole_tail_removal_without_scan_budget_or_on_tuned_nets() {
        for tuned in [false, true] {
            let (mut input, plan) = loose_tail();
            if tuned {
                input.routing_options = Some(RoutingOptions {
                    net_filters: vec!["CLK".into()],
                    ..Default::default()
                });
            } else {
                input.limits.max_work = 22;
            }
            let mut work = 20;
            let mut tracks = plan.added_tracks.clone();
            assert!(clean_measured(
                &input,
                &plan,
                &BTreeSet::from([ID]),
                &mut tracks,
                &mut work
            ));
            assert_eq!(work, 20);
            assert_eq!(
                tracks,
                [plan.added_tracks[0].clone(), plan.added_tracks[2].clone()]
            );
        }
    }
}
