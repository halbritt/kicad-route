//! Standalone geometry-driven joint two-via escape generation and selection for parallel pad banks.

mod conflict;
mod detect;
mod generate;
mod revise;
mod select;
#[cfg(test)]
mod tests;

pub use conflict::{BankEdge, CandidateFamily, CandidatePath};
pub use detect::{detect_parallel_banks, BankPair, DetectedBank, PairRules};
pub use generate::FixedDisplacementMode;
pub use revise::StrandedConflictReport;

use conflict::{CompiledCandidate, ConflictGraph};
use generate::{generate_phase1_for_pair, EscapeRay};
use revise::{measure_stranded_conflicts, revise_candidates_for_net};
use select::{select_joint, SelectParams};

use crate::model::{Failure, Point, Status};
use crate::Engine;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Configuration for standalone bank escape planning and selection.
#[derive(Clone, Copy, Debug)]
pub struct BankEscapeConfig {
    pub fixed_mode: FixedDisplacementMode,
    pub enable_conflict_revision: bool,
    pub max_revision_rounds: usize,
    pub max_candidates_per_net: usize,
    pub max_revised_per_net_per_round: usize,
    pub max_probing_work: u64,
    pub beam_width: usize,
    pub lns_iterations: usize,
    pub backtrack_nodes: usize,
}

impl Default for BankEscapeConfig {
    fn default() -> Self {
        Self {
            fixed_mode: FixedDisplacementMode::RuleDerived,
            enable_conflict_revision: true,
            max_revision_rounds: 3,
            max_candidates_per_net: 96,
            max_revised_per_net_per_round: 64,
            max_probing_work: 20_000_000,
            beam_width: 256,
            lns_iterations: 500,
            backtrack_nodes: 8_000,
        }
    }
}

/// Measured outcome of planning (and optionally applying) parallel bank escapes.
#[derive(Clone, Debug)]
pub struct BankEscapeReport {
    pub banks_detected: usize,
    pub pairs_detected: usize,
    pub pairs_selected_phase1: usize,
    pub pairs_selected: usize,
    pub pairs_accepted: usize,
    pub pairs_rejected: Vec<(u32, String)>,
    pub stranded_nets: Vec<u32>,
    pub stranded_conflicts: Vec<StrandedConflictReport>,
    pub total_candidates_generated: usize,
    pub active_candidates_after_pruning: usize,
    pub revision_rounds_run: usize,
    pub work_used: u64,
    pub selected: BTreeMap<u32, CandidatePath>,
}

/// Detect parallel pad banks, generate rule-bounded escape candidates, optionally revise
/// candidates for stranded pairs based on measured conflicts, and select a conflict-free subset.
pub fn plan_bank_escapes(
    engine: &Engine,
    eligible_nets: Option<&BTreeSet<u32>>,
    config: &BankEscapeConfig,
) -> Result<BankEscapeReport, Failure> {
    let _scope = engine.work.scope();
    let start_work = engine.work.used();
    let remaining_allowed = engine.work.remaining().min(config.max_probing_work);
    let work_deadline = start_work.saturating_add(remaining_allowed);

    let banks = detect_parallel_banks(engine, eligible_nets)?;
    let mut pairs: Vec<BankPair> = Vec::new();
    let mut pair_bank_idx: Vec<usize> = Vec::new();
    for (bi, bank) in banks.iter().enumerate() {
        for &p in &bank.pairs {
            pairs.push(p);
            pair_bank_idx.push(bi);
        }
    }
    if pairs.is_empty() {
        return Ok(BankEscapeReport {
            banks_detected: banks.len(),
            pairs_detected: 0,
            pairs_selected_phase1: 0,
            pairs_selected: 0,
            pairs_accepted: 0,
            pairs_rejected: Vec::new(),
            stranded_nets: Vec::new(),
            stranded_conflicts: Vec::new(),
            total_candidates_generated: 0,
            active_candidates_after_pruning: 0,
            revision_rounds_run: 0,
            work_used: engine.work.used().saturating_sub(start_work),
            selected: BTreeMap::new(),
        });
    }

    let nets: Vec<u32> = pairs.iter().map(|p| p.net).collect();
    let mut graph = ConflictGraph::new(engine, nets)?;
    let mut rays_by_net: Vec<Vec<EscapeRay>> = vec![Vec::new(); pairs.len()];
    let mut via2_by_net: Vec<Vec<Point>> = vec![Vec::new(); pairs.len()];
    let mut seen_by_net: Vec<HashSet<Vec<BankEdge>>> = vec![HashSet::new(); pairs.len()];

    // Phase 1: Fixed candidate generation across all bank pairs.
    let phase1_budget = start_work.saturating_add((remaining_allowed * 45) / 100);
    let mut phase1_compiled = Vec::new();
    for (ni, pair) in pairs.iter().enumerate() {
        if engine.work.used() >= phase1_budget {
            break;
        }
        let bank = &banks[pair_bank_idx[ni]];
        let (cands, rays, via2s) = generate_phase1_for_pair(
            engine,
            bank,
            pair,
            config.fixed_mode,
            config.max_candidates_per_net,
            phase1_budget,
            &mut seen_by_net[ni],
        )?;
        rays_by_net[ni] = rays;
        via2_by_net[ni] = via2s;
        for path in cands {
            phase1_compiled.push(CompiledCandidate::new(ni, path));
        }
    }
    graph.add_candidates(engine, phase1_compiled)?;

    let phase1_select_deadline = if config.enable_conflict_revision {
        start_work.saturating_add((remaining_allowed * 45) / 100)
    } else {
        work_deadline
    };
    let select_params = SelectParams {
        beam_width: config.beam_width,
        lns_iterations: config.lns_iterations,
        backtrack_nodes: config.backtrack_nodes,
        work_deadline: phase1_select_deadline,
    };
    let mut best_sel = select_joint(engine, &graph, None, select_params)?;
    let pairs_selected_phase1 = best_sel.len();
    let mut analysis = measure_stranded_conflicts(&graph, &pairs, &best_sel);
    let mut revision_rounds_run = 0usize;

    // Phase 2: Conflict-driven candidate revision for stranded pairs and minimal blockers.
    if config.enable_conflict_revision {
        for round in 0..config.max_revision_rounds {
            if analysis.stranded_net_indices.is_empty() || engine.work.used() >= work_deadline {
                break;
            }
            revision_rounds_run = round + 1;
            let mut target_nets = BTreeSet::new();
            for &si in &analysis.stranded_net_indices {
                target_nets.insert(si);
            }
            for &bi in &analysis.minimal_blocker_indices {
                target_nets.insert(bi);
            }

            let rounds_left = (config.max_revision_rounds - round) as u64;
            let rem_for_round =
                work_deadline.saturating_sub(engine.work.used()) / rounds_left.max(1);
            let gen_deadline = engine
                .work
                .used()
                .saturating_add((rem_for_round * 55) / 100);
            let round_select_deadline = engine.work.used().saturating_add(rem_for_round);
            let mut new_compiled = Vec::new();
            for &ni in &target_nets {
                if engine.work.used() >= gen_deadline {
                    break;
                }
                let bank = &banks[pair_bank_idx[ni]];
                let pair = &pairs[ni];
                let revised = revise_candidates_for_net(
                    engine,
                    &graph,
                    &best_sel,
                    bank,
                    pair,
                    ni,
                    &mut rays_by_net[ni],
                    &mut via2_by_net[ni],
                    config.max_revised_per_net_per_round,
                    gen_deadline,
                    &mut seen_by_net[ni],
                )?;
                for path in revised {
                    new_compiled.push(CompiledCandidate::new(ni, path));
                }
            }
            if new_compiled.is_empty() {
                break;
            }
            graph.add_candidates(engine, new_compiled)?;
            let round_select_params = SelectParams {
                beam_width: config.beam_width,
                lns_iterations: config.lns_iterations,
                backtrack_nodes: config.backtrack_nodes,
                work_deadline: round_select_deadline,
            };
            let next_sel = select_joint(engine, &graph, Some(&best_sel), round_select_params)?;
            let improved = next_sel.len() > best_sel.len();
            best_sel = next_sel;
            analysis = measure_stranded_conflicts(&graph, &pairs, &best_sel);
            if !improved && round > 0 {
                break;
            }
        }
    }

    let active_domains = graph.dedup_active_domains(engine)?;
    let active_candidates_after_pruning: usize = active_domains.iter().map(Vec::len).sum();
    let mut selected = BTreeMap::new();
    for (&ni, &ci) in &best_sel {
        selected.insert(pairs[ni].net, graph.candidates[ci].path.clone());
    }
    let stranded_nets: Vec<u32> = analysis
        .stranded_net_indices
        .iter()
        .map(|&ni| pairs[ni].net)
        .collect();

    Ok(BankEscapeReport {
        banks_detected: banks.len(),
        pairs_detected: pairs.len(),
        pairs_selected_phase1,
        pairs_selected: selected.len(),
        pairs_accepted: 0,
        pairs_rejected: Vec::new(),
        stranded_nets,
        stranded_conflicts: analysis.reports,
        total_candidates_generated: graph.candidates.len(),
        active_candidates_after_pruning,
        revision_rounds_run,
        work_used: engine.work.used().saturating_sub(start_work),
        selected,
    })
}

/// Apply the planned bank escape paths to `engine`, validating every track and via
/// against the engine's continuous clearance oracle.
pub fn apply_bank_escapes(
    engine: &mut Engine,
    report: &mut BankEscapeReport,
) -> Result<(), Failure> {
    let outer = engine.work.start();
    let start_work = engine.work.used();
    let mut accepted = 0usize;
    let mut rejected = Vec::new();
    let entries: Vec<(u32, Vec<BankEdge>)> = report
        .selected
        .iter()
        .map(|(&net, c)| (net, c.edges.clone()))
        .collect();
    let mut outcome = Ok(());
    for (net, edges) in entries {
        let path_edges = edges.into_iter().map(BankEdge::to_path_edge).collect();
        match engine.insert_edges(net, path_edges) {
            Ok(()) => accepted += 1,
            Err(f) if f.status == Status::Unroutable => rejected.push((net, f.reason)),
            Err(f) => {
                outcome = Err(f);
                break;
            }
        }
    }
    report.pairs_accepted = accepted;
    report.pairs_rejected = rejected;
    report.work_used = report
        .work_used
        .saturating_add(engine.work.used().saturating_sub(start_work));
    engine.work.end(outer);
    outcome
}

/// Plan and apply parallel bank escapes in one call.
pub fn route_parallel_banks(
    engine: &mut Engine,
    eligible_nets: Option<&BTreeSet<u32>>,
    config: &BankEscapeConfig,
) -> Result<BankEscapeReport, Failure> {
    let mut report = plan_bank_escapes(engine, eligible_nets, config)?;
    apply_bank_escapes(engine, &mut report)?;
    Ok(report)
}
