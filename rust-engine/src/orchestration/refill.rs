use super::{map_routing_status, OperationStatus};
use crate::model::{CopperGraphic, Input, Output, Status, ZoneLayerFill};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
pub(super) struct RefilledCopper {
    pub(super) zones: BTreeMap<String, Vec<ZoneLayerFill>>,
    pub(super) teardrops: Vec<CopperGraphic>,
    pub(super) introduced_violations: usize,
    #[serde(skip)]
    pub(super) islands: Option<super::stitch::Islands>,
    #[serde(skip)]
    pub(super) native_detail: Option<String>,
    #[serde(default)]
    pub(super) thermal_contacts: std::collections::BTreeSet<(String, String)>,
}

/// Keep repeated KiCad markers distinct even when a zone's UUID and position
/// are identical. Bound both class and item samples, never the validation diff.
pub(super) fn diagnostic(introduced: &BTreeMap<String, usize>, opens: usize) -> String {
    const LIMIT: usize = 8;
    let mut classes = BTreeMap::<(String, String), usize>::new();
    let mut ids = std::collections::BTreeSet::new();
    let mut other = 0;
    for (key, count) in introduced {
        let finding: serde_json::Value = serde_json::from_str(key).unwrap_or_default();
        let label = |field: &str| {
            finding[field]
                .as_str()
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 64
                        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                })
                .unwrap_or("unknown")
                .to_owned()
        };
        let class = (label("type"), label("severity"));
        if classes.len() < LIMIT || classes.contains_key(&class) {
            *classes.entry(class).or_default() += count;
        } else {
            other += count;
        }
        if let Some(items) = finding["items"].as_array() {
            for item in items {
                if ids.len() >= LIMIT {
                    break;
                }
                if let Some(id) = item["uuid"]
                    .as_str()
                    .filter(|id| crate::model::canonical_uuid(id))
                {
                    ids.insert(id.to_owned());
                }
            }
        }
    }
    let mut parts = classes
        .into_iter()
        .map(|((kind, severity), n)| format!("{kind} ({n}) {severity}"))
        .collect::<Vec<_>>();
    if other != 0 {
        parts.push(format!("other ({other})"));
    }
    parts.push(format!("{opens} opens"));
    if !ids.is_empty() {
        parts.push(format!(
            "item sample {}",
            ids.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    parts.join(", ")
}

/// Rejoin components on the measured fill. Previous edits become fixed copper in
/// the second search. Only a complete combined plan can go back to native apply.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn repair(
    input: Input,
    copper: RefilledCopper,
    first: &mut Output,
    control: crate::budget::RouteControl,
) -> Result<(), (OperationStatus, String)> {
    repair_with_threads(input, copper, first, control, 1)
}

fn reject_routing(first: &mut Output, status: Status) {
    first.status = status;
    first.added_tracks.clear();
    first.added_vias.clear();
    first.removed_track_ids.clear();
}

pub(super) fn repair_with_threads(
    mut input: Input,
    mut copper: RefilledCopper,
    first: &mut Output,
    control: crate::budget::RouteControl,
    threads: usize,
) -> Result<(), (OperationStatus, String)> {
    let consistent = match &copper.islands {
        Some(flags) => {
            !flags.is_empty()
                && flags.len() == copper.introduced_violations
                && copper.thermal_contacts.is_empty()
        }
        None => copper.introduced_violations == 0,
    };
    if !consistent {
        return Err((
            OperationStatus::NativeValidationFailed,
            format!(
                "native refill reports {} new DRC violations{}",
                copper.introduced_violations,
                copper
                    .native_detail
                    .map(|s| format!(": {s}"))
                    .unwrap_or_default()
            ),
        ));
    }
    for zone in &mut input.zones {
        zone.layer_fills = copper.zones.remove(&zone.id).ok_or_else(|| {
            (
                OperationStatus::ChildProcessError,
                format!("missing native fill for zone {}", zone.id),
            )
        })?;
    }
    if !copper.zones.is_empty() {
        return Err((
            OperationStatus::ChildProcessError,
            "unrecognized native zone in refill".into(),
        ));
    }
    input.graphics.extend(copper.teardrops);
    let input_copper =
        crate::InputCopper::append_draft(&mut input, &first.added_tracks, &first.added_vias);
    input.max_expansions = input.max_expansions.saturating_sub(first.expanded_states);
    input.limits.max_work = input.limits.max_work.saturating_sub(first.work_used);
    if let Some(flags) = copper.islands.as_ref() {
        let mut tried = 0;
        let mut spent = 0;
        let added = super::stitch::propose(&input, flags, control, &mut tried, &mut spent);
        first.expanded_states += tried;
        first.work_used += spent;
        input.max_expansions = input.max_expansions.saturating_sub(tried);
        input.limits.max_work = input.limits.max_work.saturating_sub(spent);
        let Some(vias) = added.map_err(|failure| {
            reject_routing(first, failure.status);
            (map_routing_status(failure.status), failure.reason)
        })?
        else {
            return Err((
                OperationStatus::NativeValidationFailed,
                format!(
                    "no legal stitch for {}",
                    copper.native_detail.as_deref().unwrap_or("isolated fill")
                ),
            ));
        };
        input.vias.extend_from_slice(&vias);
        first.added_vias.extend(vias);
    }
    let remainder = if input.max_expansions == 0 {
        Err((
            Status::BudgetExhausted,
            "no expansions remain after zone refill",
        ))
    } else if input.limits.max_work == 0 {
        Err((Status::WorkExhausted, "no work remains after zone refill"))
    } else {
        Ok(())
    };
    let extra = match remainder {
        Ok(()) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::run_with_thermal_contacts_outcome(
                input,
                Some(control),
                &copper.thermal_contacts,
                threads,
                None,
                crate::PortfolioPlan::Ordinary,
                input_copper,
            )
            .output
        }))
        .map_err(|_| {
            (
                OperationStatus::InternalError,
                "refill routing panicked".into(),
            )
        })?,
        Err((status, reason)) => Output::failure(
            first.source_id.clone(),
            crate::model::Failure::new(status, reason),
        ),
    };
    first.expanded_states += extra.expanded_states;
    first.work_used += extra.work_used;
    if extra.status != Status::Complete {
        reject_routing(first, extra.status);
        return Err((
            map_routing_status(extra.status),
            extra
                .reason
                .unwrap_or_else(|| "zone refill repair failed".into()),
        ));
    }
    if !extra.removed_track_ids.is_empty() {
        return Err((
            OperationStatus::InternalError,
            "zone repair attempted to remove fixed copper".into(),
        ));
    }
    first.status = extra.status;
    first.added_tracks.extend(extra.added_tracks);
    first.added_vias.extend(extra.added_vias);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_refill_keeps_multiplicity_severity_and_bounded_item_evidence() {
        let mut introduced = BTreeMap::new();
        for i in 0..20 {
            let finding = serde_json::json!({
                "type": format!("isolated_copper_{i:02}"),
                "severity": "warning",
                "items": [{"uuid": format!("12345678-1234-4321-8000-{i:012}")}],
            });
            introduced.insert(finding.to_string(), 5);
        }
        let detail = diagnostic(&introduced, 7);
        assert!(detail.contains("isolated_copper_00 (5) warning"));
        assert!(detail.contains("other (60), 7 opens"));
        assert_eq!(detail.matches("12345678-").count(), 8);
    }

    #[test]
    fn repair_uses_only_unspent_expansions_and_work() {
        let fixture = include_bytes!("../../tests/fixtures/multiterminal-native-two-nets.json");
        for (expansions, work, expected) in [
            (100, 25, Status::BudgetExhausted),
            (50, 100, Status::WorkExhausted),
        ] {
            let mut input: Input = serde_json::from_slice(fixture).unwrap();
            input.max_expansions = 100;
            input.limits.max_work = 100;
            let mut first = Output {
                diff_pairs: Vec::new(),
                bus_groups: Vec::new(),
                version: crate::model::RESULT_VERSION,
                source_id: input.source_id.clone(),
                request_sha256: None,
                status: Status::Complete,
                added_tracks: vec![],
                added_vias: vec![],
                removed_track_ids: vec![],
                expanded_states: expansions,
                work_used: work,
                reason: None,
            };
            let fill = RefilledCopper {
                zones: BTreeMap::new(),
                teardrops: vec![],
                introduced_violations: 0,
                islands: None,
                native_detail: None,
                thermal_contacts: Default::default(),
            };
            let (status, _) = repair(
                input,
                fill,
                &mut first,
                super::super::route_control(std::time::Instant::now()),
            )
            .unwrap_err();
            assert_eq!(status, map_routing_status(expected));
            assert_eq!(first.status, expected);
            assert_eq!((first.expanded_states, first.work_used), (expansions, work));
        }
    }
}
