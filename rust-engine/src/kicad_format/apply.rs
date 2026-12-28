//! Surgical S-expression `.kicad_pcb` edit writer, `.kicad_dru` probe generator,
//! and `kicad-cli pcb drc --format json` parser & multiset violation differ.

use super::{
    export::{
        check_pcb_text_variables, copper_snapshot_from_root, node_layer_name, parse_at_node,
        parse_xy_pair, transform_pt, verify_added_copper_sizes, SourceRefill,
    },
    format_nm_as_mm,
    sexpr::{parse_single_root, SexprNode},
    sidecars::check_json_object_no_dup_keys,
    uuid_v5, FormatError, ENGINE_MAX_NM, UUID_NAMESPACE_URL,
};
use crate::{
    model::{
        canonical_uuid, Input, Output, Point, RoutingOptions, Status, ViaKind, RESULT_VERSION,
    },
    rules::resolve_effective_rules,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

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
    let mut nets = vec![crate::model::Net {
        id: 0,
        name: String::new(),
    }];
    nets.extend(
        names
            .iter()
            .filter(|(&id, _)| id != 0)
            .map(|(&id, name)| crate::model::Net {
                id,
                name: name.clone(),
            }),
    );
    let probe = Input {
        version: crate::model::INPUT_VERSION,
        source_id: "0".repeat(64),
        layer: "F.Cu".to_owned(),
        layers: vec!["F.Cu".to_owned()],
        bounds: crate::model::Bounds {
            min: [0, 0],
            max: [1_000_000, 1_000_000],
        },
        rules: crate::model::Rules::omitted_sentinel(),
        nets,
        pads: Vec::new(),
        tracks: Vec::new(),
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 1,
        limits: crate::model::Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: None,
        project_rules: None,
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: Some(opts.clone()),
    };
    let work = crate::budget::WorkBudget::new(probe.limits);
    crate::net_scope::active_nets(&probe, &work).map_err(|f| {
        if f.status == Status::Unsupported {
            FormatError::unsupported(f.reason)
        } else {
            FormatError::invalid(f.reason)
        }
    })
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

struct RawBounds {
    min: [i64; 2],
    max: [i64; 2],
    exact: bool,
}

fn include_pt(min_pt: &mut [i64; 2], max_pt: &mut [i64; 2], any: &mut bool, p: Point) {
    *any = true;
    for k in 0..2 {
        min_pt[k] = min_pt[k].min(p[k]);
        max_pt[k] = max_pt[k].max(p[k]);
    }
}

fn include_arc_bounds(
    min_pt: &mut [i64; 2],
    max_pt: &mut [i64; 2],
    any: &mut bool,
    start: Point,
    mid: Point,
    end: Point,
) {
    include_pt(min_pt, max_pt, any, start);
    include_pt(min_pt, max_pt, any, mid);
    include_pt(min_pt, max_pt, any, end);

    let (sx, sy) = (start[0] as f64, start[1] as f64);
    let (mx, my) = (mid[0] as f64, mid[1] as f64);
    let (ex, ey) = (end[0] as f64, end[1] as f64);
    let d = 2.0 * (sx * (my - ey) + mx * (ey - sy) + ex * (sy - my));
    if d.abs() < 1e-6 {
        return;
    }
    let s2 = sx * sx + sy * sy;
    let m2 = mx * mx + my * my;
    let e2 = ex * ex + ey * ey;
    let cx = (s2 * (my - ey) + m2 * (ey - sy) + e2 * (sy - my)) / d;
    let cy = (s2 * (ex - mx) + m2 * (sx - ex) + e2 * (mx - sx)) / d;
    let r = (sx - cx).hypot(sy - cy);
    let a_start = (sy - cy).atan2(sx - cx);
    let tau = std::f64::consts::TAU;
    let norm = |a: f64| -> f64 { (a - a_start).rem_euclid(tau) };
    let dm = norm((my - cy).atan2(mx - cx));
    let de = norm((ey - cy).atan2(ex - cx));
    let ccw = dm <= de;
    for (ang, pt) in [
        (0.0, [(cx + r).round() as i64, cy.round() as i64]),
        (
            std::f64::consts::FRAC_PI_2,
            [cx.round() as i64, (cy + r).round() as i64],
        ),
        (
            std::f64::consts::PI,
            [(cx - r).round() as i64, cy.round() as i64],
        ),
        (
            3.0 * std::f64::consts::FRAC_PI_2,
            [cx.round() as i64, (cy - r).round() as i64],
        ),
    ] {
        let da = norm(ang);
        let on_arc = if ccw { da <= de } else { da >= de || da == 0.0 };
        if on_arc {
            include_pt(min_pt, max_pt, any, pt);
        }
    }
}

fn include_edge_graphic_bounds(
    node: &SexprNode<'_>,
    tag: &str,
    fp_xform: Option<(Point, i64)>,
    min_pt: &mut [i64; 2],
    max_pt: &mut [i64; 2],
    any: &mut bool,
    exact: &mut bool,
) -> Result<(), FormatError> {
    let xform = |p: Point| -> Point {
        match fp_xform {
            Some((orig, mdeg)) => transform_pt(p, orig, mdeg),
            None => p,
        }
    };
    let rot_exact = fp_xform.is_none_or(|(_, mdeg)| mdeg.rem_euclid(90_000) == 0);
    match tag {
        "gr_line" | "fp_line" => {
            if let (Some(s), Some(e)) = (node.find_child("start"), node.find_child("end")) {
                include_pt(min_pt, max_pt, any, xform(parse_xy_pair(s)?));
                include_pt(min_pt, max_pt, any, xform(parse_xy_pair(e)?));
                *exact &= rot_exact;
            }
        }
        "gr_rect" | "fp_rect" => {
            if let (Some(s), Some(e)) = (node.find_child("start"), node.find_child("end")) {
                let sp = parse_xy_pair(s)?;
                let ep = parse_xy_pair(e)?;
                for corner in [sp, [ep[0], sp[1]], ep, [sp[0], ep[1]]] {
                    include_pt(min_pt, max_pt, any, xform(corner));
                }
                *exact &= rot_exact;
            }
        }
        "gr_poly" | "fp_poly" => {
            if let Some(pts) = node.find_child("pts") {
                for xy in pts.find_children("xy") {
                    include_pt(min_pt, max_pt, any, xform(parse_xy_pair(xy)?));
                }
                *exact &= rot_exact;
            }
        }
        "gr_circle" | "fp_circle" => {
            if let (Some(c), Some(e)) = (node.find_child("center"), node.find_child("end")) {
                let cp = xform(parse_xy_pair(c)?);
                let ep = xform(parse_xy_pair(e)?);
                let r = (((ep[0] - cp[0]) as f64).hypot((ep[1] - cp[1]) as f64)).round() as i64;
                include_pt(min_pt, max_pt, any, [cp[0] - r, cp[1] - r]);
                include_pt(min_pt, max_pt, any, [cp[0] + r, cp[1] + r]);
                *exact = false;
            }
        }
        "gr_arc" | "fp_arc" => {
            if let (Some(s), Some(m), Some(e)) = (
                node.find_child("start"),
                node.find_child("mid"),
                node.find_child("end"),
            ) {
                let sp = xform(parse_xy_pair(s)?);
                let mp = xform(parse_xy_pair(m)?);
                let ep = xform(parse_xy_pair(e)?);
                include_arc_bounds(min_pt, max_pt, any, sp, mp, ep);
                *exact = false;
            }
        }
        "gr_bezier" | "gr_curve" | "fp_bezier" | "fp_curve" => {
            if let Some(pts) = node.find_child("pts") {
                for xy in pts.find_children("xy") {
                    include_pt(min_pt, max_pt, any, xform(parse_xy_pair(xy)?));
                }
                *exact = false;
            }
        }
        _ => {}
    }
    Ok(())
}

fn extract_board_raw_bounds(root: &SexprNode<'_>) -> Result<Option<RawBounds>, FormatError> {
    let mut min_pt = [i64::MAX, i64::MAX];
    let mut max_pt = [i64::MIN, i64::MIN];
    let mut any = false;
    let mut exact = true;

    for child in root.children() {
        let tag = child.head().unwrap_or("");
        match tag {
            "footprint" | "module" => {
                let (fp_at, fp_mdeg) = child
                    .find_child("at")
                    .map(parse_at_node)
                    .transpose()?
                    .unwrap_or(([0, 0], 0));
                for fp_child in child.children() {
                    let ft = fp_child.head().unwrap_or("");
                    if matches!(
                        ft,
                        "fp_line"
                            | "fp_rect"
                            | "fp_poly"
                            | "fp_circle"
                            | "fp_arc"
                            | "fp_bezier"
                            | "fp_curve"
                    ) && node_layer_name(fp_child) == Some("Edge.Cuts")
                    {
                        include_edge_graphic_bounds(
                            fp_child,
                            ft,
                            Some((fp_at, fp_mdeg)),
                            &mut min_pt,
                            &mut max_pt,
                            &mut any,
                            &mut exact,
                        )?;
                    }
                }
            }
            _ if node_layer_name(child) == Some("Edge.Cuts") => {
                include_edge_graphic_bounds(
                    child,
                    tag,
                    None,
                    &mut min_pt,
                    &mut max_pt,
                    &mut any,
                    &mut exact,
                )?;
            }
            _ => {}
        }
    }
    if !any {
        Ok(None)
    } else {
        Ok(Some(RawBounds {
            min: min_pt,
            max: max_pt,
            exact,
        }))
    }
}

fn recover_copper_shift(
    snap: &super::export::CopperSnapshot,
    req_input: &Input,
) -> Result<Option<([i64; 2], bool)>, FormatError> {
    let mut exact_shift: Option<[i64; 2]> = None;

    let snap_tracks: HashMap<&str, (Point, Point)> = snap
        .tracks
        .iter()
        .map(|t| (t.id.as_str(), (t.start, t.end)))
        .collect();
    for rt in &req_input.tracks {
        if let Some(&(os, oe)) = snap_tracks.get(rt.id.as_str()) {
            let ds = [rt.start[0] - os[0], rt.start[1] - os[1]];
            let de = [rt.end[0] - oe[0], rt.end[1] - oe[1]];
            if ds != de {
                return Err(FormatError::invalid(
                    "Rust plan request track coordinates do not match source board",
                ));
            }
            if let Some(prev) = exact_shift {
                if prev != ds {
                    return Err(FormatError::invalid(
                        "Rust plan request track coordinates do not match source board",
                    ));
                }
            } else {
                exact_shift = Some(ds);
            }
        }
    }

    let snap_vias: HashMap<&str, Point> = snap.vias.iter().map(|v| (v.id.as_str(), v.at)).collect();
    for rv in &req_input.vias {
        if let Some(&oat) = snap_vias.get(rv.id.as_str()) {
            let dv = [rv.at[0] - oat[0], rv.at[1] - oat[1]];
            if let Some(prev) = exact_shift {
                if prev != dv {
                    return Err(FormatError::invalid(
                        "Rust plan request via coordinates do not match source board",
                    ));
                }
            } else {
                exact_shift = Some(dv);
            }
        }
    }

    let snap_pads: HashMap<&str, Point> = snap.pads.iter().map(|p| (p.id.as_str(), p.at)).collect();
    let mut pad_shift: Option<[i64; 2]> = None;
    let mut pads_all_identical = true;
    for rp in &req_input.pads {
        if let Some(&oat) = snap_pads.get(rp.id.as_str()) {
            let dp = [rp.at[0] - oat[0], rp.at[1] - oat[1]];
            if let Some(es) = exact_shift {
                if (dp[0] - es[0]).abs() > 5 || (dp[1] - es[1]).abs() > 5 {
                    return Err(FormatError::invalid(
                        "Rust plan request pad coordinates do not match source board",
                    ));
                }
            } else if let Some(ps) = pad_shift {
                if (dp[0] - ps[0]).abs() > 5 || (dp[1] - ps[1]).abs() > 5 {
                    return Err(FormatError::invalid(
                        "Rust plan request pad coordinates do not match source board",
                    ));
                }
                if dp != ps {
                    pads_all_identical = false;
                }
            } else {
                pad_shift = Some(dp);
            }
        }
    }

    if let Some(es) = exact_shift {
        Ok(Some((es, true)))
    } else if let Some(ps) = pad_shift {
        Ok(Some((ps, pads_all_identical)))
    } else {
        Ok(None)
    }
}

pub(super) fn compute_centering_shift(
    root: &SexprNode<'_>,
    snap: &super::export::CopperSnapshot,
    req_input: &Input,
) -> Result<[i64; 2], FormatError> {
    let raw_bounds = extract_board_raw_bounds(root)?;
    let copper_shift = recover_copper_shift(snap, req_input)?;

    match (raw_bounds, copper_shift) {
        (Some(rb), cs_opt) if rb.exact => {
            let mut shift = [0i64; 2];
            for k in 0..2 {
                let s_min = req_input.bounds.min[k] - rb.min[k];
                let s_max = req_input.bounds.max[k] - rb.max[k];
                if s_min != s_max {
                    return Err(FormatError::invalid(
                        "Rust plan request bounds do not match source board bounds",
                    ));
                }
                if let Some((cs, exact_c)) = cs_opt {
                    let tol = if exact_c { 0 } else { 5 };
                    if (cs[k] - s_min).abs() > tol {
                        return Err(FormatError::invalid(
                            "Rust plan request bounds do not match source board bounds",
                        ));
                    }
                }
                shift[k] = s_min;
            }
            Ok(shift)
        }
        (Some(rb), Some((cs, _))) => {
            for k in 0..2 {
                if (rb.min[k] + cs[k] - req_input.bounds.min[k]).abs() > 100_000
                    || (rb.max[k] + cs[k] - req_input.bounds.max[k]).abs() > 100_000
                {
                    return Err(FormatError::invalid(
                        "Rust plan request bounds do not match source board bounds",
                    ));
                }
            }
            Ok(cs)
        }
        (Some(rb), None) => {
            let mut shift = [0i64; 2];
            for k in 0..2 {
                let s_min = req_input.bounds.min[k] - rb.min[k];
                let s_max = req_input.bounds.max[k] - rb.max[k];
                if (s_min - s_max).abs() > 100_000 {
                    return Err(FormatError::invalid(
                        "Rust plan request bounds do not match source board bounds",
                    ));
                }
                shift[k] = if s_min.abs() <= 100_000 && s_max.abs() <= 100_000 {
                    0
                } else {
                    (s_min + s_max) / 2
                };
            }
            Ok(shift)
        }
        (None, Some((cs, _))) => Ok(cs),
        (None, None) => Err(FormatError::unsupported(
            "source board is missing Edge.Cuts bounds",
        )),
    }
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
    CopperWriter::new(source_bytes, expected_request_bytes).apply(plan)
}

// One writer is bound to the immutable source and request of one operation.
// Initial and alternative plans may share preparation, but each gets a new
// set of item IDs, full edit validation and its own board bytes.
pub(crate) struct CopperWriter<'a> {
    source_bytes: &'a [u8],
    request_bytes: &'a [u8],
    source_digest: String,
    req_digest: String,
    input: OnceLock<Result<Input, FormatError>>,
    layout: OnceLock<Result<SourceLayout, FormatError>>,
}

struct SourceLayout {
    refill: SourceRefill,
    req_input: Input,
    eff_rules: crate::rules::EffectiveRules,
    req_net_names: BTreeMap<u32, String>,
    selected: Option<BTreeSet<u32>>,
    board_layer_idx: HashMap<String, usize>,
    layer_count: usize,
    used_ids: HashSet<String>,
    legacy_nets: bool,
    board_net_by_name: HashMap<String, u32>,
    shift: Point,
    insert_pos: usize,
}

impl<'a> CopperWriter<'a> {
    pub(crate) fn new(source_bytes: &'a [u8], request_bytes: &'a [u8]) -> Self {
        Self {
            source_bytes,
            request_bytes,
            source_digest: sha256_hex(source_bytes),
            req_digest: sha256_hex(request_bytes),
            input: OnceLock::new(),
            layout: OnceLock::new(),
        }
    }

    pub(crate) fn request(&self) -> Result<&Input, FormatError> {
        self.input
            .get_or_init(|| {
                check_json_object_no_dup_keys(self.request_bytes)?;
                serde_json::from_slice(self.request_bytes).map_err(|e| {
                    FormatError::invalid(format!("expected request is invalid Input: {e}"))
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn prepare(&self) -> Result<SourceLayout, FormatError> {
        let source_bytes = self.source_bytes;
        let mut req_input = self.request()?.clone();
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
        check_pcb_text_variables(&root, None)?;

        let snap = copper_snapshot_from_root(&root)?;
        let shift = compute_centering_shift(&root, &snap, &req_input)?;

        let eff_rules =
            resolve_effective_rules(&mut req_input).map_err(|f| FormatError::invalid(f.reason))?;
        if req_input.components.iter().any(|c| c.net_tie.is_some()) {
            req_input
                .validate()
                .map_err(|f| FormatError::invalid(f.reason))?;
        }
        super::export::ties::check_input(&req_input, &snap, shift)?;
        let mut req_net_names: BTreeMap<u32, String> = BTreeMap::new();
        for n in &req_input.nets {
            if n.id > 0 {
                req_net_names.insert(n.id, n.name.clone());
            }
        }
        let selected = selected_net_codes(&req_net_names, req_input.routing_options.as_ref())?;

        let mut board_layer_idx: HashMap<String, usize> = HashMap::new();
        for (idx, l) in snap.layers.iter().enumerate() {
            board_layer_idx.insert(l.clone(), idx);
        }
        let used_ids = collect_board_used_ids(&root);
        let (legacy_nets, _, board_net_by_name) = collect_board_net_table(&root);

        let insert_pos = root
            .span
            .end
            .checked_sub(1)
            .ok_or_else(|| FormatError::invalid("malformed (kicad_pcb ...) closing span"))?;

        Ok(SourceLayout {
            refill: SourceRefill::from_root(&root),
            req_input,
            eff_rules,
            req_net_names,
            selected,
            board_layer_idx,
            layer_count: snap.layers.len(),
            used_ids,
            legacy_nets,
            board_net_by_name,
            shift,
            insert_pos,
        })
    }

    fn layout(&self) -> Result<&SourceLayout, FormatError> {
        self.layout
            .get_or_init(|| self.prepare())
            .as_ref()
            .map_err(Clone::clone)
    }

    pub(crate) fn source_refill(&self) -> Result<SourceRefill, FormatError> {
        Ok(self.layout()?.refill)
    }

    /// Reuse the coordinate frame of a board already written by this operation.
    pub(crate) fn applied_shift(&self) -> Option<Point> {
        self.layout.get()?.as_ref().ok().map(|layout| layout.shift)
    }

    pub(crate) fn apply(&self, plan: &Output) -> Result<AppliedBoard, FormatError> {
        if plan.version != RESULT_VERSION || plan.status != Status::Complete {
            return Err(FormatError::invalid(
                "only a complete version3 Rust result can be written",
            ));
        }
        self.draft(plan)
    }

    pub(crate) fn draft(&self, plan: &Output) -> Result<AppliedBoard, FormatError> {
        if plan.version != RESULT_VERSION
            || !matches!(plan.status, Status::Complete | Status::BudgetExhausted)
        {
            return Err(FormatError::invalid(
                "unexpected copper draft version or status",
            ));
        }
        if plan.request_sha256.as_deref() != Some(self.req_digest.as_str()) {
            return Err(FormatError::invalid(
                "Rust plan request_sha256 does not match the expected request",
            ));
        }
        if plan.source_id != self.source_digest {
            return Err(FormatError::invalid(
                "Rust plan does not match the input board",
            ));
        }
        if !plan.removed_track_ids.is_empty() {
            return Err(FormatError::unsupported(
                "this slice cannot remove input copper",
            ));
        }

        write_copper(self.source_bytes, self.layout()?, plan)
    }
}

fn write_copper(
    source_bytes: &[u8],
    layout: &SourceLayout,
    plan: &Output,
) -> Result<AppliedBoard, FormatError> {
    let SourceLayout {
        req_input,
        eff_rules,
        req_net_names,
        selected,
        board_layer_idx,
        board_net_by_name,
        ..
    } = layout;
    let (shift, legacy_nets, insert_pos) = (layout.shift, layout.legacy_nets, layout.insert_pos);
    let mut used_ids = HashSet::new();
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
        if !canonical_uuid(&t.id)
            || layout.used_ids.contains(&t.id)
            || !used_ids.insert(t.id.as_str())
        {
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
        if !canonical_uuid(&v.id)
            || layout.used_ids.contains(&v.id)
            || !used_ids.insert(v.id.as_str())
        {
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
            ViaKind::BlindBuried => {
                if s_idx == 0 || e_idx + 1 == layout.layer_count {
                    "blind "
                } else {
                    "buried "
                }
            }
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
        req_input,
        eff_rules,
        &plan.added_tracks,
        &plan.added_vias,
        &plan.diff_pairs,
    )?;

    let mut out = Vec::with_capacity(source_bytes.len() + insertions.len() + 2);
    out.extend_from_slice(&source_bytes[..insert_pos]);
    if !source_bytes[..insert_pos].ends_with(b"\n") {
        out.push(b'\n');
    }
    out.extend_from_slice(insertions.as_bytes());
    out.extend_from_slice(&source_bytes[insert_pos..]);

    Ok(AppliedBoard {
        bytes: out,
        centering_shift: shift,
    })
}

#[cfg(test)]
mod writer_tests {
    use super::*;
    use crate::kicad_format::export::{export_snapshot_from_bytes, ExportOptions};
    use crate::model::Track;

    #[test]
    fn preparing_one_source_keeps_alternatives_independent_and_validated() {
        let board = br#"(kicad_pcb (version 20260206) (generator "pcbnew")
          (general (thickness 1.6))
          (layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
          (setup (pad_to_mask_clearance 0.05))
          (gr_line (start 0 0) (end 40 0) (stroke (width 0.1) (type solid))
            (layer "Edge.Cuts") (uuid "50000000-0000-4000-8000-000000000001"))
          (gr_line (start 40 0) (end 40 30) (stroke (width 0.1) (type solid))
            (layer "Edge.Cuts") (uuid "50000000-0000-4000-8000-000000000002"))
          (gr_line (start 40 30) (end 0 30) (stroke (width 0.1) (type solid))
            (layer "Edge.Cuts") (uuid "50000000-0000-4000-8000-000000000003"))
          (gr_line (start 0 30) (end 0 0) (stroke (width 0.1) (type solid))
            (layer "Edge.Cuts") (uuid "50000000-0000-4000-8000-000000000004"))
          (footprint "R1" (layer "F.Cu") (at 10 10) (uuid "50000000-0000-4000-8000-000000000010")
            (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask")
              (net "SIG") (uuid "50000000-0000-4000-8000-000000000011"))))"#;
        let input = export_snapshot_from_bytes(board, None, None, ExportOptions::default())
            .unwrap()
            .input;
        let bytes = serde_json::to_vec(&input).unwrap();
        let writer = CopperWriter::new(board, &bytes);
        let mut plan = Output {
            version: RESULT_VERSION,
            status: Status::Complete,
            source_id: input.source_id.clone(),
            request_sha256: Some(sha256_hex(&bytes)),
            diff_pairs: vec![],
            bus_groups: vec![],
            removed_track_ids: vec![],
            added_vias: vec![],
            expanded_states: 0,
            work_used: 0,
            reason: None,
            added_tracks: vec![Track {
                id: "50000000-0000-4000-8000-000000000101".into(),
                net: input.nets.iter().find(|n| n.name == "SIG").unwrap().id,
                start: [10_000_000, 10_000_000],
                end: [15_000_000, 10_000_000],
                width_nm: 250_000,
                layer: "F.Cu".into(),
                locked: false,
            }],
        };
        let reference = writer.apply(&plan).unwrap().bytes;
        assert!(!writer.source_refill().unwrap().needed());
        // Teardrop settings belong to the source, even if the same request
        // is reused. A different writer must read its own board.
        let legacy = std::str::from_utf8(board)
            .unwrap()
            .replace("(general", "(general (legacy_teardrops yes)");
        let other_board = CopperWriter::new(legacy.as_bytes(), &bytes);
        let refill = other_board.source_refill().unwrap();
        assert!(refill.teardrops && !refill.copper_zones);
        assert!(!writer.source_refill().unwrap().needed());
        let mut other = plan.clone();
        other.added_tracks[0].end[0] += 1024;
        std::thread::scope(|s| {
            let first = s.spawn(|| writer.apply(&plan).unwrap().bytes);
            assert_ne!(reference, writer.apply(&other).unwrap().bytes);
            assert_eq!(reference, first.join().unwrap());
        });
        other.added_tracks.push(other.added_tracks[0].clone());
        assert!(writer.apply(&other).is_err());
        other.added_tracks.pop();
        other.added_tracks[0].id = "50000000-0000-4000-8000-000000000011".into();
        assert!(writer.apply(&other).is_err());
        plan.status = Status::BudgetExhausted;
        assert!(writer.apply(&plan).is_err());
        assert_eq!(reference, writer.draft(&plan).unwrap().bytes);
        plan.request_sha256 = None;
        assert!(writer.draft(&plan).is_err());
    }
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
    let snap = copper_snapshot_from_root(&root)?;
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
            let formatted = bad
                .iter()
                .map(|k| format!("'{k}'"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(FormatError::native_validation(format!(
                "native DRC ignored required physical checks: [{formatted}]"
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
