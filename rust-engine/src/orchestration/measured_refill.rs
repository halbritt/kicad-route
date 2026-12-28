//! Route two-layer boards whose connectivity depends on refilled copper. Each trial is serialized against the admitted source, refilled in private staging, and measured by KiCad. Carry the original work and expansion budgets across trials and validate the final edit list through the normal publication path.

use super::early_drc::{Checked, Inputs, Report};
use super::*;

type OpError = (OperationStatus, String);

fn io_error(e: std::io::Error) -> OpError {
    (OperationStatus::InternalError, e.to_string())
}

pub(super) enum Measured {
    Disconnected(String),
    // A successful native check rejected speculative copper. Keep this
    // distinct from a failure to obtain or verify the native evidence.
    RejectedDraft(String),
    Connected(Output),
}

// A face is present only when the source actually has copper there.
// The experiment broadens the trigger, never the existing repair allowance.
fn eligible(
    layers: usize,
    filtered: bool,
    faces: &BTreeMap<u32, BTreeSet<String>>,
    include_dual_only: bool,
) -> bool {
    layers == 2
        && !filtered
        && faces.values().any(|s| s.len() == 2)
        && (include_dual_only || faces.values().any(|s| s.len() == 1))
}

fn measured_faces(original: &Input) -> Option<BTreeMap<u32, BTreeSet<String>>> {
    if original.layers.len() != 2 {
        return None;
    }
    let mut faces = BTreeMap::<u32, BTreeSet<String>>::new();
    for zone in original.zones.iter().filter(|z| z.refillable) {
        for f in zone.layer_fills.iter().filter(|f| !f.polygons.is_empty()) {
            faces.entry(zone.net).or_default().insert(f.layer.clone());
        }
    }
    eligible(
        original.layers.len(),
        original
            .routing_options
            .as_ref()
            .is_some_and(|o| !o.net_filters.is_empty()),
        &faces,
        cfg!(feature = "refill-experiment") || crate::refill_search::eligible(original),
    )
    .then_some(faces)
}

fn islands(input: &Input, faces: &BTreeMap<u32, BTreeSet<String>>) -> bool {
    crate::refill_search::eligible(input)
        && !faces.is_empty()
        && faces.values().all(|s| s.len() == 2)
}

// Both exporters already have the typed input before starting search.
// Only decode again for measurement when a refill trial is possible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RefillMode {
    NoZones,
    Validate,
    Measure,
    Islands,
}

impl RefillMode {
    pub(super) fn for_input(input: &Input) -> Self {
        if input.zones.is_empty() {
            Self::NoZones
        } else if let Some(faces) = measured_faces(input) {
            if islands(input, &faces) {
                return Self::Islands;
            }
            Self::Measure
        } else {
            Self::Validate
        }
    }

    pub(super) fn plan(self, threads: usize, files_available: bool) -> crate::PortfolioPlan {
        if self == Self::Islands && threads >= crate::NUM_PORTFOLIO_ARMS && files_available {
            crate::PortfolioPlan::ReserveIslands
        } else {
            crate::PortfolioPlan::Ordinary
        }
    }
}

// Resolve every end by its saved object ID. A name can occur in the
// description of a different pad, footprint, zone or bracketed bus.
fn gap_counts(
    q: &Input,
    draft: &Output,
    report: &apply::DrcReport,
    work: &mut u64,
) -> Result<BTreeMap<u32, usize>, OpError> {
    let mut counts = BTreeMap::new();
    if report.unconnected_items.is_empty() {
        return Ok(counts);
    }
    let n = q.pads.len()
        + q.tracks.len()
        + q.vias.len()
        + q.graphics.len()
        + q.zones.len()
        + draft.added_tracks.len()
        + draft.added_vias.len();
    let gaps = report.unconnected_items.len();
    if n + gaps > q.limits.max_search_entries {
        return Err((
            OperationStatus::AdmissionExceeded,
            "gap index exceeds storage allowance".into(),
        ));
    }
    let cost = (n + 3 * gaps) as u64 * (3 + u64::from((n + gaps).ilog2()));
    if cost > q.limits.max_work.saturating_sub(*work) {
        return Err((
            OperationStatus::WorkExhausted,
            "gap index exceeds work allowance".into(),
        ));
    }
    *work += cost;
    let invalid = || {
        (
            OperationStatus::NativeValidationFailed,
            "cannot resolve a native copper gap".to_owned(),
        )
    };
    let mut ids = BTreeMap::new();
    for (id, net) in q
        .pads
        .iter()
        .map(|p| (&p.id, p.net))
        .chain(
            q.tracks
                .iter()
                .chain(&draft.added_tracks)
                .map(|t| (&t.id, t.net)),
        )
        .chain(
            q.vias
                .iter()
                .chain(&draft.added_vias)
                .map(|v| (&v.id, v.net)),
        )
        .chain(q.graphics.iter().map(|g| (&g.id, g.net)))
        .chain(q.zones.iter().map(|z| (&z.id, z.net)))
    {
        if ids.insert(id.as_str(), net).is_some() {
            return Err(invalid());
        }
    }
    for entry in &report.unconnected_items {
        let pair = entry["items"]
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or_else(invalid)?;
        let net = |v: &serde_json::Value| {
            v["uuid"]
                .as_str()
                .and_then(|uid| ids.get(uid))
                .copied()
                .filter(|&n| n != 0)
                .ok_or_else(invalid)
        };
        // Disjoint filled islands can share the same zone UUID. Each
        // reported pair counts even if both IDs are equal.
        let a = net(&pair[0])?;
        if a != net(&pair[1])? {
            return Err(invalid());
        }
        *counts.entry(a).or_insert(0) += 1;
    }
    Ok(counts)
}

pub(super) fn initial(
    bytes: &[u8],
    stage: &Path,
    admitted: &AdmittedInputs,
    python: &Path,
    deadline: Instant,
    output_limit: usize,
    lease: Option<&std::process::ChildStdin>,
    evidence: &mut ValidationEvidence,
    result: &mut OperationResult,
) -> Result<Option<Measured>, OpError> {
    let Ok(original) = serde_json::from_slice::<Input>(bytes) else {
        return Ok(None);
    };
    let Some(faces) = measured_faces(&original) else {
        return Ok(None);
    };
    let mut survey = islands(&original, &faces).then(crate::refill_search::Planner::default);
    let planes = original
        .zones
        .iter()
        .map(|z| z.net)
        .collect::<BTreeSet<_>>();
    let writer = apply::CopperWriter::new(&admitted.source_bytes, bytes);
    let source = &original.source_id;
    let project = prepare_drc_pro_bytes(admitted.project_bytes.as_deref())?;
    let mut request = original.clone();
    // Start from the same bounded draft when the caller grants a larger budget.
    // Later repairs can spend the full remaining allowance on measured gaps.
    request.max_expansions = request.max_expansions.min(DEFAULT_MAX_EXPANSIONS);
    request.limits.max_work = request.limits.max_work.min(Limits::default().max_work);
    let mut tried = BTreeSet::new();
    // Export, measured routing and publication use the same admitted source,
    // cleared DRC exclusions and native refill. Retain this operation's saved
    // reference only. Every new copper proposal still gets its own report.
    let before = &mut evidence.reference;
    if before.is_none() {
        *before = Some(
            prepare_before_drc_in_dir(
                &stage.join("measured-original"),
                admitted,
                project.as_deref(),
                true,
                None,
                deadline,
                output_limit,
                lease,
            )
            .map_err(|(s, m, _)| (s, m))?,
        );
    }
    let baseline = before.as_ref().expect("measured reference was prepared");
    let mut best = None;
    let mut previous = BTreeMap::<u32, usize>::new();
    let mut selected = None;
    let mut best_score = usize::MAX;
    let mut provisional = false;
    let mut plane_attempts = BTreeMap::<u32, usize>::new();
    let mut repair = None;
    let mut states = 0;
    let mut work = 0;
    let mut tracks = Vec::new();
    let mut vias = Vec::new();
    let mut summary = String::new();
    let mut pending: Option<Output> = None;
    let mut pair_attempted = false;
    let mut rail_attempted = false;
    let mut endgame = false;
    let mut protected = BTreeSet::new();
    let mut cut_attempted = false;
    let mut shove_attempted = false;
    let mut signal_before_planes = false;
    let mut signal_proposal = false;
    let mut attempted_signals = BTreeSet::new();
    for round in 0..17 {
        check_cancel_or_deadline(deadline)?;
        let mut output = if let Some(proposal) = pending.take() {
            proposal
        } else if let Some(planner) = survey.as_mut() {
            let proposal = planner.propose(
                request,
                &planes,
                route_control(deadline),
                &mut states,
                &mut work,
            );
            let next = match proposal {
                Ok(v) => v,
                Err(mut f) => {
                    f.expanded_states = states;
                    f.work_used = work;
                    let why = (map_routing_status(f.status), f.reason.clone());
                    let mut failed = Output::failure(source.clone(), f);
                    failed.request_sha256 = crate::request_sha256(bytes);
                    result.routing = Some(summarize_routing(&failed));
                    return Err(why);
                }
            };
            tracks = next.tracks;
            vias = next.vias;
            Output::failure(
                source.clone(),
                crate::model::Failure::new(
                    Status::BudgetExhausted,
                    "draft requires native validation",
                ),
            )
        } else {
            let pass = selected.map_or(crate::RoutePass::Measured, crate::RoutePass::PlaneRepair);
            let mut engine =
                crate::Engine::with_geometry(request, Some(route_control(deadline)), pass)
                    .map_err(|e| (map_routing_status(e.status), e.reason))?;
            engine.measure_initial = round == 0;
            engine.measured_repair = repair;
            let mut output =
                crate::solve_engine_with_thermal_contacts(&mut engine, source, &Default::default());
            states += output.expanded_states;
            work += engine.work_used().max(output.work_used);
            if states > original.max_expansions || work > original.limits.max_work {
                return Err((
                    OperationStatus::InternalError,
                    "measured routing exceeded original limits".into(),
                ));
            }
            match output.status {
                Status::Complete => {
                    tracks.append(&mut output.added_tracks);
                    vias.append(&mut output.added_vias);
                }
                Status::BudgetExhausted | Status::Unroutable => {
                    if let Some(mut d) = engine.refill_draft.take() {
                        tracks.append(&mut d.tracks);
                        vias.append(&mut d.vias);
                    }
                }
                s => return Err((map_routing_status(s), output.reason.unwrap_or_default())),
            }
            output
        };
        output.source_id = source.clone();
        output.request_sha256 = crate::request_sha256(bytes);
        output.added_tracks = tracks.clone();
        output.added_vias = vias.clone();
        output.expanded_states = states;
        output.work_used = work;
        output.status = Status::BudgetExhausted;
        result.routing = Some(summarize_routing(&output));
        let board = writer.draft(&output).map_err(format_error_to_op_status)?;
        let dir = stage.join(format!("measured-fill-{round}"));
        create_dir_0700(&dir).map_err(io_error)?;
        let path = dir.join(admitted.source_path.file_name().unwrap());
        write_file_create_new(&path, &board.bytes, 0o600).map_err(io_error)?;
        write_drc_sidecars(
            &path,
            project.as_deref(),
            admitted.dru_bytes.as_deref(),
            None,
        )?;
        let start = Instant::now();
        let (mut report, child) = run_kicad_cli_drc(
            &path,
            &dir.join("drc.json"),
            true,
            None,
            deadline,
            output_limit,
            lease,
        )
        .map_err(|(s, m, _)| (s, m))?;
        let introduced = apply::diff_violations(&baseline.report, &report);
        let errors: usize = report
            .violations
            .iter()
            .filter(|v| v["severity"] == "error")
            .map(apply::native_finding_key)
            .collect::<BTreeSet<_>>()
            .iter()
            .filter_map(|key| introduced.get(key))
            .sum();
        let opens = report.unconnected_items.len();
        let measured = gap_counts(&original, &output, &report, &mut work);
        output.work_used = work;
        result.routing = Some(summarize_routing(&output));
        let mut counts = measured?;
        summary=format!("{opens} open connections, {errors} new DRC errors, {states} expansions, {work} work, repaired {selected:?}, residuals {counts:?}");
        result.phases.push(PhaseRecord {
            phase: "measure_refilled_copper".into(),
            status: "ok".into(),
            elapsed_ms: start.elapsed().as_millis() as u64,
            detail: Some(summary.clone()),
            child: Some(child.clone()),
        });
        if survey.is_some() {
            let invalid = report.violations.iter().any(|v| {
                introduced.contains_key(&apply::native_finding_key(v))
                    && (v["severity"] != "warning"
                        || !matches!(v["type"].as_str(), Some("track_dangling" | "via_dangling")))
            });
            if invalid || errors != 0 {
                return Ok(Some(Measured::RejectedDraft(summary)));
            }
        }
        if states >= original.max_expansions
            || work >= original.limits.max_work
            || round == 16
            || (opens == 0 && errors != 0)
            || (round == 0 && errors > 0)
        {
            break;
        }
        let filled = read_bounded_regular(&path, MAX_CANDIDATE_BYTES, "measured board")
            .map_err(|e| e.into_status())?;
        let mut copper =
            export::extract_route_refill(&filled, board.centering_shift, &original, &output)
                .map_err(format_error_to_op_status)?;
        request = original.clone();
        for zone in &mut request.zones {
            zone.layer_fills = copper.zones.remove(&zone.id).ok_or_else(|| {
                (
                    OperationStatus::NativeValidationFailed,
                    "refill lost zone".into(),
                )
            })?;
        }
        if !copper.zones.is_empty() {
            return Err((
                OperationStatus::NativeValidationFailed,
                "unexpected zone after refill".into(),
            ));
        }
        request.graphics.extend(copper.teardrops);
        request.tracks.extend_from_slice(&tracks);
        request.vias.extend_from_slice(&vias);
        if let Some(planner) = survey.as_mut() {
            if opens == 0 {
                planner.finish();
            } else {
                planner
                    .observe(counts.clone(), &planes)
                    .map_err(|f| (map_routing_status(f.status), f.reason))?;
                continue;
            }
        } else {
            request.source_id = sha256_hex(&filled);
        }
        if opens == 0 && errors == 0 {
            let stubs = report
                .violations
                .iter()
                .filter(|v| {
                    matches!(v["type"].as_str(), Some("track_dangling" | "via_dangling"))
                        && introduced.contains_key(&apply::native_finding_key(v))
                })
                .filter_map(|v| v["items"].as_array())
                .flatten()
                .filter_map(|v| v["uuid"].as_str())
                .collect::<BTreeSet<_>>();
            if !stubs.is_empty() {
                let inspected = (tracks.len() + vias.len() + report.violations.len()) as u64;
                if inspected > original.limits.max_work - work {
                    break;
                }
                work += inspected;
                let changed =
                    dangling::clean_measured(&original, &output, &stubs, &mut tracks, &mut work);
                if survey.is_some() && changed && request.graphics.len() == original.graphics.len()
                {
                    dangling::follow_removed_ends(
                        &original,
                        &output,
                        &stubs,
                        &protected,
                        &mut tracks,
                        &mut work,
                    );
                }
                let before = vias.len();
                vias.retain(|v| v.locked || !stubs.contains(v.id.as_str()));
                if changed || vias.len() < before {
                    pending = Some(output);
                    continue;
                }
            }
            if survey.is_some() && !introduced.is_empty() {
                return Err((
                    OperationStatus::NativeValidationFailed,
                    "draft retained new native findings".into(),
                ));
            }
            let proof_input = if result.export_backend.as_deref() == Some("rust") {
                export::export_snapshot_from_bytes(
                    &filled,
                    admitted.project_bytes.as_deref(),
                    admitted.dru_bytes.as_deref(),
                    export::ExportOptions {
                        max_expansions: original.max_expansions,
                        zones_refilled: true,
                    },
                )
                .map_err(format_error_to_op_status)?
                .input
            } else {
                let out = dir.join("refilled-proof.json");
                let mut args: Vec<OsString> = vec![
                    "-B".into(),
                    admitted.bridge_path.as_os_str().into(),
                    "export".into(),
                    path.as_os_str().into(),
                    out.as_os_str().into(),
                    "--max-expansions".into(),
                    original.max_expansions.to_string().into(),
                    "--original-source".into(),
                    admitted.source_path.as_os_str().into(),
                ];
                if let Some(rules) = admitted.rules_bytes.as_deref() {
                    let rulefile = dir.join("proof-rules.json");
                    write_file_create_new(&rulefile, rules, 0o600).map_err(io_error)?;
                    args.extend(["--rules".into(), rulefile.into_os_string()])
                }
                let child = run_bounded_child(python, &args, deadline, output_limit, lease);
                if child.spawn_error.is_some() || child.record.exit_code != Some(0) {
                    return Err(parse_child_failure(&child, "refilled proof export"));
                }
                let data = read_bounded_regular(&out, MAX_REQUEST_BYTES, "re-exported proof input")
                    .map_err(|e| e.into_status())?;
                serde_json::from_slice::<Input>(&data)
                    .map_err(|e| (OperationStatus::NativeValidationFailed, e.to_string()))?
            };
            if proof_input.source_id != sha256_hex(&filled) {
                return Err((
                    OperationStatus::NativeValidationFailed,
                    "re-exported proof input does not match measured board".into(),
                ));
            }
            request = proof_input;
            request.routing_options = original.routing_options.clone();
            request.limits = original.limits;
            request.limits.max_work = original.limits.max_work - work;
            request.max_expansions = original.max_expansions - states;
            let proof = crate::run_with_thermal_contacts_and_threads(
                request,
                Some(route_control(deadline)),
                &Default::default(),
                1,
            );
            states += proof.expanded_states;
            work += proof.work_used;
            if states > original.max_expansions || work > original.limits.max_work {
                return Err((
                    OperationStatus::InternalError,
                    "connectivity proof exceeded budget".into(),
                ));
            }
            if proof.status != Status::Complete
                || !proof.added_tracks.is_empty()
                || !proof.added_vias.is_empty()
                || !proof.removed_track_ids.is_empty()
            {
                summary=format!("refilled board has zero opens but native connectivity proof returned {:?} with {} new copper edits",proof.status,proof.added_tracks.len()+proof.added_vias.len());
                break;
            }
            let mut combined = proof;
            combined.source_id = original.source_id.clone();
            combined.request_sha256 = crate::request_sha256(bytes);
            combined.added_tracks = tracks;
            combined.added_vias = vias;
            combined.expanded_states = states;
            combined.work_used = work;
            if admitted.dru_bytes.is_none() && admitted.footprint_table.is_none() {
                evidence.checked = Some(Checked {
                    inputs: Inputs {
                        name: path.file_name().unwrap().to_owned(),
                        draft: board.bytes,
                        project,
                    },
                    refill: true,
                    detail: "used final measure_refilled_copper DRC and saved board",
                    result: Ok(Report {
                        reference: None,
                        filled: Some(filled),
                        report,
                        child,
                    }),
                });
            }
            return Ok(Some(Measured::Connected(combined)));
        }
        let debt = counts
            .iter()
            .filter(|(n, c)| faces.contains_key(n) && **c > previous.get(n).copied().unwrap_or(0))
            .max_by_key(|(n, c)| **c - previous.get(n).copied().unwrap_or(0))
            .map(|(n, _)| *n);
        let mut preferred = None;
        if errors == 0
            && (opens < best_score
                || (signal_proposal
                    && opens == best_score
                    && previous.iter().any(|(n, c)| {
                        attempted_signals.contains(n) && counts.get(n).copied().unwrap_or(0) < *c
                    })))
        {
            tried.clear();
            if let Some(n) = selected {
                tried.insert(n);
            }
            best_score = opens;
            best = Some((
                request.clone(),
                tracks.clone(),
                vias.clone(),
                counts.clone(),
                report.clone(),
            ));
            provisional = false;
        } else if errors == 0
            && !provisional
            && opens <= best_score.saturating_add(1)
            && selected.is_some_and(|n| {
                counts.get(&n).copied().unwrap_or(0) < previous.get(&n).copied().unwrap_or(0)
            })
            && debt.is_some()
        {
            provisional = true;
            preferred = debt;
        } else if let Some((saved, t, v, c, saved_report)) = &best {
            request = saved.clone();
            tracks = t.clone();
            vias = v.clone();
            counts = c.clone();
            report = saved_report.clone();
            provisional = false;
        } else {
            break;
        }
        output.added_tracks = tracks.clone();
        output.added_vias = vias.clone();
        signal_proposal = false;
        if !pair_attempted
            && errors == 0
            && opens == best_score
            && selected.is_some()
            && counts.values().all(|&v| v == 1)
        {
            pair_attempted = true;
            let mut plan = output.clone();
            plan.added_tracks = tracks.clone();
            plan.added_vias = vias.clone();
            let restore = |p: &Output| {
                let board = writer.draft(p).map_err(format_error_to_op_status)?;
                let dir = stage.join(format!(
                    "pair-refill-{}",
                    OP_SEQ.fetch_add(1, Ordering::Relaxed)
                ));
                create_dir_0700(&dir).map_err(io_error)?;
                let path = dir.join(admitted.source_path.file_name().unwrap());
                write_file_create_new(&path, &board.bytes, 0o600).map_err(io_error)?;
                write_drc_sidecars(
                    &path,
                    project.as_deref(),
                    admitted.dru_bytes.as_deref(),
                    None,
                )?;
                run_kicad_cli_drc(
                    &path,
                    &dir.join("drc.json"),
                    true,
                    None,
                    deadline,
                    output_limit,
                    lease,
                )
                .map_err(|(s, m, _)| (s, m))?;
                let filled =
                    read_bounded_regular(&path, MAX_CANDIDATE_BYTES, "refilled pair window")
                        .map_err(|e| e.into_status())?;
                export::extract_route_refill(&filled, board.centering_shift, &original, p)
                    .map_err(format_error_to_op_status)
            };
            if let Some(new_tracks) = super::neck::change(
                &request,
                &original,
                &plan,
                &counts,
                &mut states,
                &mut work,
                restore,
            )? {
                tracks = new_tracks;
                selected = None;
                previous = counts;
                pending = Some(plan);
                continue;
            }
            if states >= original.max_expansions || work >= original.limits.max_work {
                break;
            }
        }
        if pair_attempted
            && !rail_attempted
            && selected.is_none()
            && opens == best_score
            && errors == 0
        {
            rail_attempted = true;
            if let Some((t, v)) = super::rail::change(
                &request,
                &output,
                &report,
                &mut states,
                &mut work,
                &original,
                deadline,
            ) {
                tracks = t;
                vias = v;
                previous = counts;
                pending = Some(output);
                continue;
            }
            if states >= original.max_expansions || work >= original.limits.max_work {
                break;
            }
        }
        if rail_attempted
            && !shove_attempted
            && selected.is_none()
            && opens == best_score
            && errors == 0
        {
            shove_attempted = true;
            let debts = counts
                .iter()
                .filter(|(n, c)| previous.get(n).copied().unwrap_or(0) < **c)
                .map(|(n, _)| *n)
                .collect::<Vec<_>>();
            if let Some((t, v)) =
                super::shove::change(&request, &original, &output, &debts, &mut states, &mut work)
            {
                tracks = t;
                vias = v;
                previous = counts;
                pending = Some(output);
                continue;
            }
        }
        if rail_attempted
            && !cut_attempted
            && selected.is_none()
            && opens == best_score
            && errors == 0
        {
            cut_attempted = true;
            if let Some((t, v)) = super::zone_cut::change(
                &request,
                &original,
                &output,
                &counts,
                &previous,
                &mut states,
                &mut work,
                deadline,
            ) {
                tracks = t;
                vias = v;
                previous = counts;
                pending = Some(output);
                continue;
            }
            if states >= original.max_expansions || work >= original.limits.max_work {
                break;
            }
        }
        if cut_attempted
            && !endgame
            && !counts.keys().any(|k| faces.contains_key(k))
            && selected.is_none()
            && opens == best_score
            && errors == 0
        {
            if let Some((t, v, _nets)) = super::paired_exit::change(
                &request,
                &original,
                &output,
                &counts,
                &mut attempted_signals,
                &mut states,
                &mut work,
            ) {
                tracks = t;
                vias = v;
                signal_proposal = true;
                endgame = true;
                protected.extend(attempted_signals.iter().copied());
                previous = counts;
                pending = Some(output);
                continue;
            }
            if states >= original.max_expansions || work >= original.limits.max_work {
                break;
            }
        }
        if endgame && errors == 0 && opens == 1 && opens == best_score {
            if let Some((t, v, n)) = super::residual::change(
                &request,
                &original,
                &output,
                &report,
                &protected,
                &mut states,
                &mut work,
                deadline,
            ) {
                tracks = t;
                vias = v;
                selected = None;
                previous = counts;
                pending = Some(output);
                protected.insert(n);
                attempted_signals.insert(n);
                signal_proposal = true;
                continue;
            }
        }
        if !signal_before_planes && round == 0 && errors == 0 {
            signal_before_planes = true;
            if let Some((t, v, _)) = super::paired_exit::change(
                &request,
                &original,
                &output,
                &counts,
                &mut attempted_signals,
                &mut states,
                &mut work,
            ) {
                tracks = t;
                vias = v;
                signal_proposal = true;
                previous = counts;
                pending = Some(output);
                continue;
            }
        }
        let mut choices = original
            .nets
            .iter()
            .filter(|n| {
                faces.contains_key(&n.id)
                    && counts.contains_key(&n.id)
                    && (preferred == Some(n.id) || !tried.contains(&n.id))
            })
            .collect::<Vec<_>>();
        choices.sort_by_key(|n| {
            (
                preferred != Some(n.id),
                std::cmp::Reverse(counts[&n.id]),
                std::cmp::Reverse(faces[&n.id].len()),
                &n.name,
            )
        });
        let Some(chosen) = choices.first() else { break };
        let net = chosen.id;
        let layers = faces[&net].len();
        selected = Some(net);
        previous = counts;
        let attempt = plane_attempts.entry(net).or_default();
        *attempt += 1;
        request.limits.max_work = original.limits.max_work - work;
        request.max_expansions =
            (original.max_expansions - states).min(if layers == 2 { 1600 } else { 3850 });
        repair = Some(if layers == 2 && *attempt >= 3 {
            "dense-plane"
        } else if layers == 2 {
            "plane-landings"
        } else {
            "power-region-search"
        });
        tried.insert(net);
    }
    if let Some(r) = result.routing.as_mut() {
        r.expanded_states = states;
        r.work_used = work;
    }
    Ok(Some(Measured::Disconnected(summary)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_admitted_full_native_portfolio_can_defer_measurement() {
        use crate::PortfolioPlan::{Ordinary, ReserveIslands};
        for mode in [
            RefillMode::NoZones,
            RefillMode::Validate,
            RefillMode::Measure,
        ] {
            assert_eq!(mode.plan(8, true), Ordinary);
        }
        assert_eq!(RefillMode::Islands.plan(7, true), Ordinary);
        assert_eq!(RefillMode::Islands.plan(8, false), Ordinary);
        assert_eq!(RefillMode::Islands.plan(8, true), ReserveIslands);
    }

    #[test]
    fn plane_repairs_select_the_measured_net_id_without_interpreting_its_name() {
        use crate::RoutePass::PlaneRepair;
        let fixture = include_bytes!("../../tests/fixtures/multiterminal-native-two-nets.json");
        for (plane, other) in [
            ("A[0]", "A0"),
            ("!RESET", "RESET"),
            ("V*", "VDD"),
            ("CLK", "/other/CLK"),
            ("D?", "D1"),
        ] {
            let mut q: Input = serde_json::from_slice(fixture).unwrap();
            q.nets[1].name = plane.into();
            q.nets[2].name = other.into();
            let mut engine = crate::Engine::with_geometry(q, None, PlaneRepair(1)).unwrap();
            let plan = crate::diff_pair::plan_diff_pairs(&engine).unwrap();
            assert_eq!(plan.active_single_ended_nets, Some(BTreeSet::from([1])));
            assert_eq!(engine.route(2, 1).unwrap_err().status, Status::Invalid);
        }
    }

    #[test]
    fn plane_repair_rejects_unknown_or_filtered_targets_and_obeys_limits() {
        use crate::budget::WorkBudget;
        use crate::RoutePass::PlaneRepair;
        let fixture = include_bytes!("../../tests/fixtures/multiterminal-native-two-nets.json");
        let mut q: Input = serde_json::from_slice(fixture).unwrap();
        let select = |q: &Input, id| PlaneRepair(id).active_nets(q, &WorkBudget::new(q.limits));
        for id in [0, 4] {
            assert_eq!(select(&q, id).unwrap_err().status, Status::Invalid);
        }
        q.limits.max_work = q.nets.len() as u64 - 1;
        assert_eq!(select(&q, 1).unwrap_err().status, Status::WorkExhausted);
        q.limits.max_work += 1;
        assert_eq!(select(&q, 1).unwrap(), Some(BTreeSet::from([1])));
        q.limits.max_search_entries = 0;
        assert_eq!(select(&q, 1).unwrap_err().status, Status::AdmissionExceeded);
        q.limits = Limits::default();
        q.routing_options
            .get_or_insert_with(Default::default)
            .net_filters = vec!["SECOND_SIGNAL".into()];
        assert_eq!(select(&q, 1).unwrap_err().status, Status::Invalid);
    }

    #[test]
    fn native_gap_endpoints_are_physical_objects_on_the_same_net() {
        let fixture = include_bytes!("../../tests/fixtures/multiterminal-native-two-nets.json");
        let mut q: Input = serde_json::from_slice(fixture).unwrap();
        let mut draft = Output::failure(
            q.source_id.clone(),
            crate::model::Failure::new(Status::Unroutable, "test draft"),
        );
        let mut added = q.tracks.remove(0);
        added.net = 1;
        let track = added.id.clone();
        draft.added_tracks.push(added);
        let (a, b) = (q.pads[0].id.clone(), q.pads[1].id.clone());
        let report = |left: &str, right: &str| apply::DrcReport {
            raw: serde_json::Value::Null,
            violations: vec![],
            unconnected_items: vec![serde_json::json!({"items": [
                {"uuid":left,"description":"Pad [SECOND_SIGNAL]"},
                {"uuid":right,"description":"Track [SECOND_SIGNAL]"}
            ]})],
        };
        let mut work = 0;
        let gap = report(&a, &track);
        assert_eq!(
            gap_counts(&q, &draft, &gap, &mut work).unwrap(),
            BTreeMap::from([(1, 1)])
        );
        assert!(work > 0);
        let ring = [[0, 0], [10, 0], [10, 10]];
        q.zones.push(
            serde_json::from_value(serde_json::json!({
                "id":"pour", "net":2, "outer":ring, "layers":["F.Cu"]
            }))
            .unwrap(),
        );
        let mut split = report("pour", "pour");
        split
            .unconnected_items
            .extend(report("pour", "pour").unconnected_items);
        assert_eq!(
            gap_counts(&q, &draft, &split, &mut work).unwrap(),
            BTreeMap::from([(2, 2)])
        );
        for bad in [report(&a, &b), report(&a, "unknown")] {
            assert_eq!(
                gap_counts(&q, &draft, &bad, &mut work).unwrap_err().0,
                OperationStatus::NativeValidationFailed
            );
        }
        let mut duplicate = draft.clone();
        duplicate.added_tracks[0].id = a.clone();
        assert_eq!(
            gap_counts(&q, &duplicate, &gap, &mut work).unwrap_err().0,
            OperationStatus::NativeValidationFailed
        );
        let spent = work;
        q.limits.max_work = spent;
        assert_eq!(
            gap_counts(&q, &draft, &gap, &mut work).unwrap_err().0,
            OperationStatus::WorkExhausted
        );
        assert_eq!(work, spent);
        q.limits.max_search_entries = 0;
        assert_eq!(
            gap_counts(&q, &draft, &gap, &mut work).unwrap_err().0,
            OperationStatus::AdmissionExceeded
        );
    }

    #[test]
    fn export_distinguishes_ordinary_fills_from_measured_routes() {
        use RefillMode::{Measure, NoZones, Validate};
        let fixture = include_bytes!("../../tests/fixtures/multiterminal-native-two-nets.json");
        let mut input: Input = serde_json::from_slice(fixture).unwrap();
        input.layers = vec!["F.Cu".into(), "B.Cu".into()];
        let fill = |net, layer: &str| {
            let ring = [[0, 0], [10, 0], [10, 10]];
            serde_json::from_value(serde_json::json!({
                "id": format!("{net}-{layer}"), "net": net, "outer": ring, "layers":[layer],
                "layer_fills": [{"layer":layer, "polygons":[{"outer":ring}]}]
            }))
            .unwrap()
        };
        assert_eq!(RefillMode::for_input(&input), NoZones);
        input.zones = vec![fill(1, "F.Cu"), fill(2, "B.Cu")];
        assert_eq!(RefillMode::for_input(&input), Validate);
        input.zones.push(fill(1, "B.Cu"));
        assert_eq!(RefillMode::for_input(&input), Measure);
        input.zones[2].refillable = false;
        assert_eq!(RefillMode::for_input(&input), Validate);
        input.zones[2].refillable = true;
        input
            .routing_options
            .get_or_insert_with(Default::default)
            .net_filters
            .push("A".into());
        assert_eq!(RefillMode::for_input(&input), Validate);
        input.routing_options = None;
        input.zones[2].layer_fills[0].polygons.clear();
        assert_eq!(RefillMode::for_input(&input), Validate);
    }

    #[test]
    fn measurement_identifies_the_draft_and_the_cleared_project() {
        let name = OsStr::new("board.kicad_pcb");
        let inputs = Inputs {
            name: name.to_owned(),
            draft: b"draft".to_vec(),
            project: Some(b"rules".to_vec()),
        };
        assert!(inputs.matches(name, b"draft", Some(b"rules")));
        assert!(!inputs.matches(OsStr::new("other.kicad_pcb"), b"draft", Some(b"rules")));
        assert!(!inputs.matches(name, b"other", Some(b"rules")));
        assert!(!inputs.matches(name, b"draft", Some(b"other")));
        assert!(!inputs.matches(name, b"draft", None));
    }

    #[test]
    fn optional_trigger_adds_only_unfiltered_dual_face_planes() {
        let front = BTreeSet::from(["F.Cu".to_owned()]);
        let both = BTreeSet::from(["F.Cu".to_owned(), "B.Cu".to_owned()]);
        let single = BTreeMap::from([(1, front.clone())]);
        let double = BTreeMap::from([(1, both.clone())]);
        let mixed = BTreeMap::from([(1, front), (2, both)]);
        for enabled in [false, true] {
            assert!(!eligible(2, false, &BTreeMap::new(), enabled));
            assert!(!eligible(2, false, &single, enabled));
            assert_eq!(eligible(2, false, &double, enabled), enabled);
            assert!(eligible(2, false, &mixed, enabled));
            for planes in [&single, &double, &mixed] {
                assert!(!eligible(2, true, planes, enabled));
                assert!(!eligible(4, false, planes, enabled));
            }
        }
    }
}
