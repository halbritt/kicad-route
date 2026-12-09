//! Surgical S-expression `.kicad_pcb` edit writer, `.kicad_dru` probe generator,
//! and `kicad-cli pcb drc --format json` parser & multiset violation differ.

use super::{
    export::{parse_board_copper_snapshot, verify_added_copper_sizes},
    format_nm_as_mm, parse_mm_to_nm,
    sexpr::{parse_single_root, SexprNode},
    sidecars::parse_json_object_no_dup_keys,
    uuid_v5, FormatError, ENGINE_MAX_NM, UUID_NAMESPACE_URL,
};
use crate::{
    model::{
        canonical_uuid, Input, Output, Point, RoutingOptions, Status, Track, Via, ViaKind,
        RESULT_VERSION,
    },
    rules::resolve_effective_rules,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub const NIL_UUID: &str = "00000000-0000-0000-0000-000000000000";

pub const CRITICAL_PHYSICAL_DRC_CHECKS: &[&str] = &[
    "shorting_items",
    "clearance",
    "copper_edge_clearance",
    "copper_sliver",
    "hole_clearance",
    "holes_co_located",
    "hole_to_hole",
    "track_width",
    "via_diameter",
    "microvia_drill_out_of_range",
    "annular_width",
    "drill_out_of_range",
    "tracks_crossing",
    "zones_intersect",
    "items_not_allowed",
    "isolated_copper",
    "starved_thermal",
    "unconnected_items",
    "connection_width",
    "track_dangling",
    "via_dangling",
];

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn escape_sexpr_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn net_matches_filter_token(pattern: &str, net_name: &str) -> bool {
    fn fnmatch_case(pat: &[char], text: &[char]) -> bool {
        let (mut pi, mut ti) = (0usize, 0usize);
        let mut star_pi: Option<usize> = None;
        let mut match_ti = 0usize;
        while ti < text.len() {
            if pi < pat.len() && pat[pi] == '*' {
                star_pi = Some(pi);
                match_ti = ti;
                pi += 1;
            } else if pi < pat.len() && (pat[pi] == '?' || pat[pi] == text[ti]) {
                pi += 1;
                ti += 1;
            } else if let Some(sp) = star_pi {
                pi = sp + 1;
                match_ti += 1;
                ti = match_ti;
            } else {
                return false;
            }
        }
        while pi < pat.len() && pat[pi] == '*' {
            pi += 1;
        }
        pi == pat.len()
    }
    let pat_chars: Vec<char> = pattern.chars().collect();
    let name_chars: Vec<char> = net_name.chars().collect();
    if fnmatch_case(&pat_chars, &name_chars) {
        return true;
    }
    if !pattern.contains('/') {
        if let Some((_, leaf)) = net_name.rsplit_once('/') {
            let leaf_chars: Vec<char> = leaf.chars().collect();
            if fnmatch_case(&pat_chars, &leaf_chars) {
                return true;
            }
        }
    }
    false
}

pub fn selected_net_codes(
    names: &BTreeMap<u32, String>,
    options: Option<&RoutingOptions>,
) -> Result<Option<BTreeSet<u32>>, FormatError> {
    let Some(opts) = options else {
        return Ok(None);
    };
    if opts.net_filters.is_empty() {
        return Ok(None);
    }
    let mut positive: BTreeSet<u32> = BTreeSet::new();
    let mut negative: BTreeSet<u32> = BTreeSet::new();
    let mut has_inclusion = false;
    for token in &opts.net_filters {
        if token.is_empty() || token == "!" {
            return Err(FormatError::invalid(
                "expected request net_filters requires nonempty patterns",
            ));
        }
        let excludes = token.starts_with('!');
        let body = token.strip_prefix('!').unwrap_or(token);
        let pattern = body.strip_prefix("\\!").unwrap_or(body);
        let matches: BTreeSet<u32> = names
            .iter()
            .filter(|(&code, name)| code > 0 && net_matches_filter_token(pattern, name))
            .map(|(&code, _)| code)
            .collect();
        if excludes {
            if matches.is_empty()
                && names
                    .iter()
                    .any(|(&c, name)| c > 0 && net_matches_filter_token(token, name))
            {
                return Err(FormatError::invalid(format!(
                    "ambiguous --nets exclusion {token:?}; escape the literal leading !"
                )));
            }
            negative.extend(matches);
        } else {
            has_inclusion = true;
            positive.extend(matches);
        }
    }
    let base: BTreeSet<u32> = if has_inclusion {
        positive
    } else {
        names.keys().copied().filter(|&c| c > 0).collect()
    };
    let active: BTreeSet<u32> = base.difference(&negative).copied().collect();
    if active.is_empty() {
        return Err(FormatError::invalid(
            "--nets selection matched zero native nets",
        ));
    }
    Ok(Some(active))
}

fn collect_board_used_ids(root: &SexprNode<'_>) -> HashSet<String> {
    let mut ids = HashSet::new();
    fn walk(node: &SexprNode<'_>, ids: &mut HashSet<String>) {
        if let Some(tag) = node.head() {
            if tag == "uuid" || tag == "tstamp" {
                if let Some(s) = node.children().first().and_then(|c| c.as_str()) {
                    ids.insert(s.to_ascii_lowercase());
                }
                return;
            }
        }
        for ch in node.children() {
            walk(ch, ids);
        }
    }
    walk(root, &mut ids);
    ids
}

fn extract_board_raw_bounds(root: &SexprNode<'_>) -> Result<([i64; 2], [i64; 2]), FormatError> {
    let mut min_pt = [i64::MAX, i64::MAX];
    let mut max_pt = [i64::MIN, i64::MIN];
    let mut any = false;
    let parse_pt = |n: &SexprNode<'_>| -> Result<Point, FormatError> {
        let ch = n.children();
        if ch.len() < 2 {
            return Err(FormatError::invalid("Edge.Cuts point requires x and y"));
        }
        Ok([
            parse_mm_to_nm(ch[0].as_str().unwrap_or(""), false)?,
            parse_mm_to_nm(ch[1].as_str().unwrap_or(""), false)?,
        ])
    };
    for gr in root.children() {
        let is_edge = gr
            .find_child("layer")
            .and_then(|l| l.children().first())
            .and_then(|c| c.as_str())
            == Some("Edge.Cuts");
        if !is_edge {
            continue;
        }
        for key in ["start", "end"] {
            if let Some(pt_node) = gr.find_child(key) {
                let p = parse_pt(pt_node)?;
                any = true;
                for k in 0..2 {
                    min_pt[k] = min_pt[k].min(p[k]);
                    max_pt[k] = max_pt[k].max(p[k]);
                }
            }
        }
    }
    if !any {
        return Err(FormatError::unsupported(
            "source board is missing Edge.Cuts bounds",
        ));
    }
    Ok((min_pt, max_pt))
}

fn collect_board_net_table(
    root: &SexprNode<'_>,
) -> (bool, BTreeMap<u32, String>, HashMap<String, u32>) {
    let mut legacy = false;
    let mut by_code: BTreeMap<u32, String> = BTreeMap::new();
    let mut by_name: HashMap<String, u32> = HashMap::new();
    for n in root.find_children("net") {
        let ch = n.children();
        if ch.len() >= 2 {
            if let Some(code) = ch[0].as_str().and_then(|s| s.parse::<u32>().ok()) {
                let name = ch[1].as_str().unwrap_or("").to_owned();
                legacy = true;
                by_code.insert(code, name.clone());
                if !name.is_empty() {
                    by_name.insert(name, code);
                }
            }
        }
    }
    (legacy, by_code, by_name)
}

pub struct AppliedBoard {
    pub bytes: Vec<u8>,
    pub centering_shift: [i64; 2],
}

/// Surgically insert routed `(segment ...)` and `(via ...)` elements immediately before
/// the closing `)` of `(kicad_pcb ...)`, preserving all original tokens, footprints, zones,
/// and `(teardrop ...)`.
pub fn apply_edits_to_pcb_bytes(
    source_bytes: &[u8],
    plan: &Output,
    expected_request_bytes: &[u8],
) -> Result<AppliedBoard, FormatError> {
    if plan.version != RESULT_VERSION || plan.status != Status::Complete {
        return Err(FormatError::invalid(
            "only a complete version3 Rust result can be written",
        ));
    }
    let req_digest = sha256_hex(expected_request_bytes);
    if plan.request_sha256.as_deref() != Some(req_digest.as_str()) {
        return Err(FormatError::invalid(
            "Rust plan request_sha256 does not match the expected request",
        ));
    }
    let source_digest = sha256_hex(source_bytes);
    if plan.source_id != source_digest {
        return Err(FormatError::invalid(
            "Rust plan does not match the input board",
        ));
    }
    if !plan.removed_track_ids.is_empty() {
        return Err(FormatError::unsupported(
            "this slice cannot remove input copper",
        ));
    }

    // Strict duplicate-key JSON rejection on expected_request.
    let _raw_obj = parse_json_object_no_dup_keys(expected_request_bytes)?;
    let mut req_input: Input = serde_json::from_slice(expected_request_bytes)
        .map_err(|e| FormatError::invalid(format!("expected request is invalid Input: {e}")))?;
    if (0..2).any(|k| {
        !(req_input.bounds.min[k] >= -ENGINE_MAX_NM
            && req_input.bounds.min[k] < req_input.bounds.max[k]
            && req_input.bounds.max[k] <= ENGINE_MAX_NM)
    }) {
        return Err(FormatError::invalid(
            "Rust plan expected_request bounds are invalid",
        ));
    }

    let source_text = std::str::from_utf8(source_bytes)
        .map_err(|e| FormatError::invalid(format!("source board is not valid UTF-8: {e}")))?;
    let root = parse_single_root(source_text, false)?;
    if root.head() != Some("kicad_pcb") {
        return Err(FormatError::invalid("expected (kicad_pcb ...) root"));
    }

    // Compute centering shift if board coordinates were shifted during export.
    let (orig_min, orig_max) = match extract_board_raw_bounds(&root) {
        Ok(b) => b,
        Err(_) => (req_input.bounds.min, req_input.bounds.max),
    };
    let mut shift = [0i64; 2];
    for k in 0..2 {
        let sk = req_input.bounds.min[k] - orig_min[k];
        if req_input.bounds.max[k] - orig_max[k] == sk {
            shift[k] = sk;
        }
    }

    let eff_rules =
        resolve_effective_rules(&mut req_input).map_err(|f| FormatError::invalid(f.reason))?;
    let mut req_net_names: BTreeMap<u32, String> = BTreeMap::new();
    for n in &req_input.nets {
        if n.id > 0 {
            req_net_names.insert(n.id, n.name.clone());
        }
    }
    let selected = selected_net_codes(&req_net_names, req_input.routing_options.as_ref())?;

    // Validate diff_pairs and bus_groups against request nets & --nets selection.
    for pair in &plan.diff_pairs {
        for (code, name) in [
            (pair.pos_net, &pair.pos_name),
            (pair.neg_net, &pair.neg_name),
        ] {
            let Some(expected_name) = req_net_names.get(&code) else {
                return Err(FormatError::invalid(
                    "Rust output differential pair requires a known nonzero integer net",
                ));
            };
            if selected.as_ref().is_some_and(|s| !s.contains(&code)) {
                return Err(FormatError::native_validation(format!(
                    "Rust output differential pair references net {expected_name:?} outside --nets selection"
                )));
            }
            if expected_name != name {
                return Err(FormatError::invalid(
                    "Rust output differential pair name and native net disagree",
                ));
            }
        }
        if pair.pos_net == pair.neg_net {
            return Err(FormatError::invalid(
                "Rust output differential pair requires two distinct nets",
            ));
        }
    }
    for group in &plan.bus_groups {
        if group.len() < 2 {
            return Err(FormatError::invalid(
                "Rust output bus group requires at least two nets",
            ));
        }
        let mut seen_lanes = HashSet::new();
        for &code in group {
            let Some(expected_name) = req_net_names.get(&code) else {
                return Err(FormatError::invalid(
                    "Rust output bus group requires a known nonzero integer net",
                ));
            };
            if selected.as_ref().is_some_and(|s| !s.contains(&code)) {
                return Err(FormatError::native_validation(format!(
                    "Rust output bus group references net {expected_name:?} outside --nets selection"
                )));
            }
            if !seen_lanes.insert(code) {
                return Err(FormatError::invalid(
                    "Rust output bus group contains duplicate lanes",
                ));
            }
        }
    }

    let snap = parse_board_copper_snapshot(source_bytes)?;
    let mut board_layer_idx: HashMap<String, usize> = HashMap::new();
    for (idx, l) in snap.layers.iter().enumerate() {
        board_layer_idx.insert(l.clone(), idx);
    }
    let mut used_ids = collect_board_used_ids(&root);
    let (legacy_nets, _, board_net_by_name) = collect_board_net_table(&root);

    let min_track_width = req_input
        .board_design_settings
        .as_ref()
        .map_or(0, |b| b.min_track_width_nm);

    let format_net_expr = |net_id: u32| -> Result<String, FormatError> {
        let name = req_net_names
            .get(&net_id)
            .ok_or_else(|| FormatError::invalid(format!("unknown net id {net_id}")))?;
        if legacy_nets {
            let code = board_net_by_name.get(name).copied().unwrap_or(net_id);
            Ok(code.to_string())
        } else {
            Ok(escape_sexpr_str(name))
        }
    };

    let mut insertions = String::new();
    for t in &plan.added_tracks {
        if !canonical_uuid(&t.id) || !used_ids.insert(t.id.clone()) {
            return Err(FormatError::invalid(
                "Rust output item identity must be canonical, nonzero and unique",
            ));
        }
        let Some(net_name) = req_net_names.get(&t.net) else {
            return Err(FormatError::invalid(
                "Rust output track requires a known nonzero integer net",
            ));
        };
        if selected.as_ref().is_some_and(|s| !s.contains(&t.net)) {
            return Err(FormatError::native_validation(format!(
                "Rust output track references net {net_name:?} outside --nets selection"
            )));
        }
        if !board_layer_idx.contains_key(&t.layer) {
            return Err(FormatError::invalid(format!(
                "Rust output track references unknown copper layer: {}",
                t.layer
            )));
        }
        if !(1..=1_000_000_000).contains(&t.width_nm) {
            return Err(FormatError::invalid(
                "Rust output track width must be within the supported native range",
            ));
        }
        if t.width_nm < min_track_width {
            return Err(FormatError::native_validation(
                "Rust output track width is below the native minimum",
            ));
        }
        let orig_start = [t.start[0] - shift[0], t.start[1] - shift[1]];
        let orig_end = [t.end[0] - shift[0], t.end[1] - shift[1]];
        if orig_start
            .iter()
            .chain(orig_end.iter())
            .any(|v| v.abs() > 1_000_000_000)
        {
            return Err(FormatError::invalid(
                "Rust output coordinates exceed the supported native range",
            ));
        }
        if orig_start == orig_end {
            return Err(FormatError::invalid(
                "Rust output track must have distinct endpoints",
            ));
        }
        let net_expr = format_net_expr(t.net)?;
        let locked_str = if t.locked { " (locked yes)" } else { "" };
        insertions.push_str(&format!(
            "\t(segment (start {} {}) (end {} {}) (width {}) (layer {}) (net {net_expr}){locked_str} (uuid \"{}\"))\n",
            format_nm_as_mm(orig_start[0]),
            format_nm_as_mm(orig_start[1]),
            format_nm_as_mm(orig_end[0]),
            format_nm_as_mm(orig_end[1]),
            format_nm_as_mm(t.width_nm),
            escape_sexpr_str(&t.layer),
            t.id,
        ));
    }

    for v in &plan.added_vias {
        if !canonical_uuid(&v.id) || !used_ids.insert(v.id.clone()) {
            return Err(FormatError::invalid(
                "Rust output via identity must be canonical, nonzero and unique",
            ));
        }
        let Some(net_name) = req_net_names.get(&v.net) else {
            return Err(FormatError::invalid(
                "Rust output via requires a known nonzero integer net",
            ));
        };
        if selected.as_ref().is_some_and(|s| !s.contains(&v.net)) {
            return Err(FormatError::native_validation(format!(
                "Rust output via references net {net_name:?} outside --nets selection"
            )));
        }
        if v.drill_nm <= 0 || v.diameter_nm < v.drill_nm || v.diameter_nm > 1_000_000_000 {
            return Err(FormatError::invalid(
                "Rust output via diameter and drill must be positive with diameter >= drill",
            ));
        }
        let Some(&s_idx) = board_layer_idx.get(&v.start_layer) else {
            return Err(FormatError::invalid(
                "Rust output via references unknown copper layer",
            ));
        };
        let Some(&e_idx) = board_layer_idx.get(&v.end_layer) else {
            return Err(FormatError::invalid(
                "Rust output via references unknown copper layer",
            ));
        };
        if s_idx >= e_idx {
            return Err(FormatError::invalid(
                "Rust output via start_layer must be strictly above end_layer",
            ));
        }
        let kind_tok = match v.kind {
            ViaKind::Through => "",
            ViaKind::BlindBuried => "blind ",
            ViaKind::Micro => "micro ",
        };
        let orig_at = [v.at[0] - shift[0], v.at[1] - shift[1]];
        if orig_at.iter().any(|c| c.abs() > 1_000_000_000) {
            return Err(FormatError::invalid(
                "Rust output via coordinates exceed supported native range",
            ));
        }
        let net_expr = format_net_expr(v.net)?;
        let locked_str = if v.locked { " (locked yes)" } else { "" };
        insertions.push_str(&format!(
            "\t(via {kind_tok}(at {} {}) (size {}) (drill {}) (layers {} {}) (net {net_expr}){locked_str} (uuid \"{}\"))\n",
            format_nm_as_mm(orig_at[0]),
            format_nm_as_mm(orig_at[1]),
            format_nm_as_mm(v.diameter_nm),
            format_nm_as_mm(v.drill_nm),
            escape_sexpr_str(&v.start_layer),
            escape_sexpr_str(&v.end_layer),
            v.id,
        ));
    }

    // Verify added copper sizes against resolved EffectiveRules + DpCoupledNet semantics.
    verify_added_copper_sizes(
        &req_input,
        &eff_rules,
        &plan.added_tracks,
        &plan.added_vias,
        &plan.diff_pairs,
    )?;

    let insert_pos = root
        .span
        .end
        .checked_sub(1)
        .ok_or_else(|| FormatError::invalid("malformed (kicad_pcb ...) closing span"))?;
    let mut out = Vec::with_capacity(source_bytes.len() + insertions.len() + 2);
    out.extend_from_slice(&source_bytes[..insert_pos]);
    if !source_bytes[..insert_pos].ends_with(b"\n") {
        out.push(b'\n');
    }
    out.extend_from_slice(insertions.as_bytes());
    out.extend_from_slice(&source_bytes[insert_pos..]);

    let _ = Track {
        id: String::new(),
        net: 0,
        start: [0, 0],
        end: [0, 0],
        width_nm: 0,
        locked: false,
        layer: String::new(),
    };
    let _ = Via {
        id: String::new(),
        net: 0,
        at: [0, 0],
        diameter_nm: 0,
        drill_nm: 0,
        start_layer: String::new(),
        end_layer: String::new(),
        kind: ViaKind::Through,
        locked: false,
    };

    Ok(AppliedBoard {
        bytes: out,
        centering_shift: shift,
    })
}
#[derive(Clone, Debug)]
pub struct DruProbe {
    pub board_bytes: Vec<u8>,
    pub dru_bytes: Vec<u8>,
    pub marker: String,
    pub probe_track_uuid: String,
    pub unused_net_code: u32,
}

/// Pure-Rust generator for the `.kicad_dru` rule-loading probe `.kicad_pcb`,
/// selecting an unused positive net code verified against all board nets.
pub fn generate_dru_probe(
    candidate_bytes: &[u8],
    dru_bytes: &[u8],
    probe_salt: &str,
) -> Result<DruProbe, FormatError> {
    let text = std::str::from_utf8(candidate_bytes)
        .map_err(|e| FormatError::invalid(format!("board is not valid UTF-8: {e}")))?;
    let root = parse_single_root(text, false)?;
    if root.head() != Some("kicad_pcb") {
        return Err(FormatError::invalid("expected (kicad_pcb ...) root"));
    }
    let snap = parse_board_copper_snapshot(candidate_bytes)?;
    let mut used_codes: BTreeSet<u32> = snap.nets.iter().map(|n| n.id).collect();
    let mut used_names: HashSet<String> = snap.nets.iter().map(|n| n.name.clone()).collect();
    let (legacy_nets, by_code, _) = collect_board_net_table(&root);
    for (c, nm) in by_code {
        used_codes.insert(c);
        used_names.insert(nm);
    }

    let mut unused_net_code = 1u32;
    while used_codes.contains(&unused_net_code) {
        unused_net_code = unused_net_code.checked_add(1).ok_or_else(|| {
            FormatError::native_validation("no unused positive net code available for DRU probe")
        })?;
    }

    let used_ids = collect_board_used_ids(&root);
    let mut attempt = 0u32;
    let (marker, probe_track_uuid) = loop {
        let h = sha256_hex(format!("dru-probe/{probe_salt}/{attempt}").as_bytes());
        let cand_marker = format!("kicad_route_rule_check_{}", &h[..32]);
        let cand_uid = uuid_v5(&UUID_NAMESPACE_URL, cand_marker.as_bytes());
        if !used_names.contains(&cand_marker) && !used_ids.contains(&cand_uid) {
            break (cand_marker, cand_uid);
        }
        attempt += 1;
    };

    let insert_pos = root
        .span
        .end
        .checked_sub(1)
        .ok_or_else(|| FormatError::invalid("malformed (kicad_pcb ...) closing span"))?;
    let mut insertion = String::new();
    if legacy_nets {
        insertion.push_str(&format!(
            "\t(net {unused_net_code} {})\n",
            escape_sexpr_str(&marker)
        ));
        insertion.push_str(&format!(
            "\t(segment (start 0 0) (end 1 0) (width 0.25) (layer \"F.Cu\") (net {unused_net_code}) (uuid \"{probe_track_uuid}\"))\n"
        ));
    } else {
        insertion.push_str(&format!(
            "\t(segment (start 0 0) (end 1 0) (width 0.25) (layer \"F.Cu\") (net {}) (uuid \"{probe_track_uuid}\"))\n",
            escape_sexpr_str(&marker)
        ));
    }

    let mut out_board = Vec::with_capacity(candidate_bytes.len() + insertion.len() + 2);
    out_board.extend_from_slice(&candidate_bytes[..insert_pos]);
    if !candidate_bytes[..insert_pos].ends_with(b"\n") {
        out_board.push(b'\n');
    }
    out_board.extend_from_slice(insertion.as_bytes());
    out_board.extend_from_slice(&candidate_bytes[insert_pos..]);

    let mut out_dru = dru_bytes.to_vec();
    let check_rule = format!(
        "\n(rule \"{marker}\" (condition \"A.NetName == '{marker}'\") (constraint disallow track))\n"
    );
    out_dru.extend_from_slice(check_rule.as_bytes());

    Ok(DruProbe {
        board_bytes: out_board,
        dru_bytes: out_dru,
        marker,
        probe_track_uuid,
        unused_net_code,
    })
}

#[derive(Clone, Debug)]
pub struct DrcReport {
    pub raw: serde_json::Value,
    pub violations: Vec<serde_json::Value>,
    pub unconnected_items: Vec<serde_json::Value>,
}

fn canonical_json_string(val: &serde_json::Value) -> String {
    fn sort_value(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::Array(arr) => {
                serde_json::Value::Array(arr.iter().map(sort_value).collect())
            }
            serde_json::Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let mut sorted = serde_json::Map::new();
                for k in keys {
                    sorted.insert(k.clone(), sort_value(&map[k]));
                }
                serde_json::Value::Object(sorted)
            }
            other => other.clone(),
        }
    }
    serde_json::to_string(&sort_value(val)).unwrap_or_default()
}

/// Pure-Rust parity with `tools/rust_engine_kicad.py::native_finding_key`.
pub fn native_finding_key(finding: &serde_json::Value) -> String {
    let mut normalized = finding.clone();
    if let Some(obj) = normalized.as_object_mut() {
        let ftype = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let sev = obj.get("severity").and_then(|v| v.as_str()).unwrap_or("");
        if matches!(ftype, "lib_footprint_issues" | "text_height") && sev == "warning" {
            if let Some(items) = obj.get_mut("items").and_then(|v| v.as_array_mut()) {
                if items.len() == 2 {
                    let first_uid_ok = items[0]
                        .get("uuid")
                        .and_then(|u| u.as_str())
                        .is_some_and(|s| s != NIL_UUID);
                    let marker_matches = items[1].get("uuid").and_then(|u| u.as_str())
                        == Some(NIL_UUID)
                        && items[1]
                            .get("description")
                            .and_then(|d| d.as_str())
                            .is_some_and(|s| s.starts_with("Rule Area on "));
                    if first_uid_ok && marker_matches {
                        if let Some(marker_obj) = items[1].as_object_mut() {
                            marker_obj.remove("pos");
                        }
                    }
                }
            }
        }
    }
    canonical_json_string(&normalized)
}

/// Parse and validate `kicad-cli pcb drc --format json` output bytes.
pub fn parse_drc_report(bytes: &[u8]) -> Result<DrcReport, FormatError> {
    let data: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| {
        FormatError::native_validation(format!("native DRC did not produce valid JSON: {e}"))
    })?;
    let obj = data
        .as_object()
        .ok_or_else(|| FormatError::native_validation("native DRC report must be a JSON object"))?;
    let violations = obj
        .get("violations")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            FormatError::native_validation("native DRC report has invalid violations field")
        })?
        .clone();
    let unconnected_items = obj
        .get("unconnected_items")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            FormatError::native_validation("native DRC report has invalid unconnected_items field")
        })?
        .clone();
    if obj.get("coordinate_units").and_then(|v| v.as_str()) != Some("mm") {
        return Err(FormatError::native_validation(format!(
            "native DRC report unexpected coordinate_units: {:?}",
            obj.get("coordinate_units")
        )));
    }
    for v in &violations {
        if v.get("type").and_then(|t| t.as_str()) == Some("rule_compile_error") {
            let desc = v
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("rule_compile_error");
            return Err(FormatError::native_validation(format!(
                "native DRC reported rule_compile_error: {desc}"
            )));
        }
    }
    if let Some(ignored) = obj.get("ignored_checks").and_then(|v| v.as_array()) {
        let bad: Vec<&str> = ignored
            .iter()
            .filter_map(|e| e.get("key").and_then(|k| k.as_str()))
            .filter(|k| CRITICAL_PHYSICAL_DRC_CHECKS.contains(k))
            .collect();
        if !bad.is_empty() {
            return Err(FormatError::native_validation(format!(
                "native DRC ignored required physical checks: {bad:?}"
            )));
        }
    }
    Ok(DrcReport {
        raw: data,
        violations,
        unconnected_items,
    })
}

/// Multiset violation diff: returns `(finding_key -> added_count)` for violations in
/// `after` whose multiset multiplicity exceeds `before`.
pub fn diff_violations(before: &DrcReport, after: &DrcReport) -> BTreeMap<String, usize> {
    let mut before_counts: BTreeMap<String, usize> = BTreeMap::new();
    for v in &before.violations {
        *before_counts.entry(native_finding_key(v)).or_insert(0) += 1;
    }
    let mut after_counts: BTreeMap<String, usize> = BTreeMap::new();
    for v in &after.violations {
        *after_counts.entry(native_finding_key(v)).or_insert(0) += 1;
    }
    let mut introduced = BTreeMap::new();
    for (key, a_cnt) in after_counts {
        let b_cnt = before_counts.get(&key).copied().unwrap_or(0);
        if a_cnt > b_cnt {
            introduced.insert(key, a_cnt - b_cnt);
        }
    }
    introduced
}

/// Verify that the `.kicad_dru` probe DRC report contains the deliberate `items_not_allowed`
/// violation naming `rule '{marker}'` and referencing `probe_track_uuid`.
pub fn verify_dru_probe_report(
    report: &DrcReport,
    marker: &str,
    probe_track_uuid: &str,
) -> Result<(), FormatError> {
    let rule_needle = format!("rule '{marker}'");
    let matched = report.violations.iter().any(|v| {
        let vtype = v.get("type").and_then(|t| t.as_str()) == Some("items_not_allowed");
        let sev = matches!(
            v.get("severity").and_then(|s| s.as_str()),
            Some("error" | "warning")
        );
        let desc = v
            .get("description")
            .and_then(|d| d.as_str())
            .is_some_and(|d| d.contains(&rule_needle));
        let item_hit = v
            .get("items")
            .and_then(|i| i.as_array())
            .is_some_and(|arr| {
                arr.iter()
                    .any(|it| it.get("uuid").and_then(|u| u.as_str()) == Some(probe_track_uuid))
            });
        vtype && sev && desc && item_hit
    });
    if !matched {
        return Err(FormatError::native_validation(
            "KiCad did not load the supplied custom design rules",
        ));
    }
    Ok(())
}

/// Extract endpoint UUID pairs from `DrcReport::unconnected_items`.
pub fn extract_unconnected_pairs(report: &DrcReport) -> Result<Vec<(String, String)>, FormatError> {
    let mut pairs = Vec::with_capacity(report.unconnected_items.len());
    for entry in &report.unconnected_items {
        let items = entry
            .get("items")
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                FormatError::native_validation("native open connection needs two endpoints")
            })?;
        if items.len() != 2 {
            return Err(FormatError::native_validation(
                "native open connection needs two endpoints",
            ));
        }
        let u0 = items[0]
            .get("uuid")
            .and_then(|u| u.as_str())
            .ok_or_else(|| {
                FormatError::native_validation("native open connection is missing an endpoint UUID")
            })?;
        let u1 = items[1]
            .get("uuid")
            .and_then(|u| u.as_str())
            .ok_or_else(|| {
                FormatError::native_validation("native open connection is missing an endpoint UUID")
            })?;
        pairs.push((u0.to_owned(), u1.to_owned()));
    }
    Ok(pairs)
}
