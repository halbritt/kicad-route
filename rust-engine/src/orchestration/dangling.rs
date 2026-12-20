//! Retry a rejected plan when KiCad identifies a single dangling branch.
//! The caller must reapply the edits and repeat native validation. A track
//! may contact copper along its length, even with one unconnected endpoint.
use crate::model::{Input, Output};
use std::collections::BTreeMap;

pub(super) fn prune_branch(
    input: &Input,
    plan: &mut Output,
    introduced: &BTreeMap<String, usize>,
) -> Option<String> {
    // Avoid changing tuned or coupled geometry. Multiple reports can
    // describe interacting branches, so leave those plans untouched.
    if introduced.len() != 1
        || !plan.diff_pairs.is_empty()
        || !plan.bus_groups.is_empty()
        || input.routing_options.as_ref().is_some_and(|o| {
            o.bus.is_some()
                || o.diff_pairs_mode.is_some()
                || !o.explicit_pairs.is_empty()
                || o.length_match_tolerance_nm.is_some()
                || !o.length_match_groups.is_empty()
                || !o.ac_couple_chains.is_empty()
                || !o.net_filters.is_empty()
        })
    {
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
}
