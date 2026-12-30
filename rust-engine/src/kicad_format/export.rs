//! Pure-Rust KiCad `.kicad_pcb` parser & `model::Input` exporter with exact `i128` geometry.

use super::{
    parse_decimal_scaled_i128, parse_mm_to_nm, parse_mm_to_nm_i128, parse_uuid_bytes,
    sexpr::{parse_single_root, read_bounded_regular, visit_tokens, SexprNode, TokenKind},
    sidecars::resolve_sidecars,
    uuid_v5, FallbackReason, FormatError, ENGINE_MAX_NM, MAX_DOCUMENT_BYTES, UUID_NAMESPACE_OID,
    UUID_NAMESPACE_URL,
};
use crate::{
    components::Copper,
    geometry,
    model::{
        BoardOutline, Bounds, ComponentInfo, CopperGraphic, DrillShape, GraphicShape, Hole, Input,
        Limits, MaskAperture, Net, OutlineCurve, OutlinePolygon, Output, Pad, PadZoneConnection,
        Point, RuleArea, Rules, Shape, StackupKind, StackupLayer, Track, Via, ViaKind, Zone,
        ZoneConnection, ZoneFillMode, ZoneIslandRemoval, ZoneLayerFill, INPUT_VERSION,
    },
    rules::{parse_kicad_pro, BoardDesignSettings, DruItemKind, EffectiveRules, NetClassDef},
};
use sha2::{Digest, Sha256};
mod fractured;
mod rounded;
mod strokes;
pub(super) mod ties;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
};

#[derive(Clone, Copy, Debug, Default)]
pub struct ExportOptions {
    pub max_expansions: u64,
    /// When true (e.g. caller already ran `kicad-cli pcb drc --refill-zones --save-board`),
    /// copper zones with `(fill yes)` and no `(filled_polygon ...)` are accepted as empty fills
    /// rather than triggering `FallbackReason::MissingZoneFills`.
    pub zones_refilled: bool,
}

#[derive(Clone, Debug)]
pub struct ExportResult {
    pub input: Input,
    /// Shift added to raw KiCad board coordinates so everything fits within `[-ENGINE_MAX_NM, ENGINE_MAX_NM]`.
    pub centering_shift: [i64; 2],
    pub has_copper_zones: bool,
    pub has_teardrops: bool,
}

#[derive(Clone, Debug)]
pub struct RefilledCopperData {
    pub zones: BTreeMap<String, Vec<ZoneLayerFill>>,
    pub teardrops: Vec<CopperGraphic>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn check_decimal_scalar(
    raw: &str,
    min_nm: i128,
    max_nm: i128,
    strict_gt_min: bool,
    require_exact_nm: bool,
    message: &str,
) -> Result<i64, FormatError> {
    let nm = parse_mm_to_nm_i128(raw, require_exact_nm).map_err(|e| match e {
        FormatError::Invalid(m) if m.contains("exact integer nanometres") => {
            FormatError::invalid(m)
        }
        _ => FormatError::invalid(message),
    })?;
    let too_small = if strict_gt_min {
        nm <= min_nm
    } else {
        nm < min_nm
    };
    if too_small || nm > max_nm {
        return Err(FormatError::invalid(message));
    }
    i64::try_from(nm).map_err(|_| FormatError::invalid(message))
}

/// Pure-Rust parity with `tools/rust_engine_kicad.py::validate_native_pad_scalars`.
pub fn validate_native_pad_scalars(body: &[u8]) -> Result<(), FormatError> {
    let text = std::str::from_utf8(body)
        .map_err(|e| FormatError::invalid(format!("native board is not valid UTF-8: {e}")))?;
    use std::borrow::Cow;
    struct Frame<'a> {
        head: Option<Cow<'a, str>>,
        values: Vec<Cow<'a, str>>,
        in_pad_descendant: bool,
        in_pad_direct: bool,
        saw_size: bool,
        in_drill_direct: bool,
    }
    let mut stack: Vec<Frame<'_>> = Vec::new();
    visit_tokens(text, false, |tok| {
        let value = match tok.kind {
            TokenKind::LParen => {
                let (in_pad_desc, in_pad_dir, in_drill_dir) = if let Some(top) = stack.last() {
                    let h = top.head.as_deref();
                    (
                        h == Some("pad") || top.in_pad_descendant,
                        h == Some("pad"),
                        h == Some("drill"),
                    )
                } else {
                    (false, false, false)
                };
                stack.push(Frame {
                    head: None,
                    values: Vec::new(),
                    in_pad_descendant: in_pad_desc,
                    in_pad_direct: in_pad_dir,
                    saw_size: false,
                    in_drill_direct: in_drill_dir,
                });
                return Ok(());
            }
            TokenKind::RParen => {
                let frame = stack
                    .pop()
                    .ok_or_else(|| FormatError::invalid("unbalanced native board expression"))?;
                let head = frame.head.as_deref().unwrap_or("");
                if frame.in_pad_descendant && head == "drill" {
                    let pad_attrib = stack
                        .iter()
                        .rev()
                        .find(|f| f.head.as_deref() == Some("pad"))
                        .and_then(|f| f.values.get(1).map(AsRef::as_ref));
                    let drill_vals = if frame.values.first().map(AsRef::as_ref) == Some("oval") {
                        &frame.values[1..]
                    } else {
                        &frame.values[..]
                    };
                    if drill_vals.is_empty() {
                        if pad_attrib == Some("smd") && frame.saw_size {
                            return Ok(());
                        }
                        if !matches!(pad_attrib, Some("thru_hole" | "np_thru_hole")) {
                            return Err(FormatError::unsupported(
                                "drilled pads are not represented",
                            ));
                        }
                        return Err(FormatError::invalid(
                            "pad drill dimensions must be declared explicitly",
                        ));
                    }
                    if !matches!(pad_attrib, Some("thru_hole" | "np_thru_hole")) {
                        return Err(FormatError::unsupported("drilled pads are not represented"));
                    }
                    if !(1..=2).contains(&drill_vals.len()) {
                        return Err(FormatError::invalid(
                            "pad drill dimensions must be declared explicitly",
                        ));
                    }
                    for v in drill_vals {
                        check_decimal_scalar(
                            v,
                            0,
                            200_000_000,
                            true,
                            true,
                            "pad drill dimensions must be finite positive scalars <= 200 mm",
                        )?;
                    }
                    return Ok(());
                }
                if frame.in_pad_descendant && frame.in_drill_direct && head == "offset" {
                    if frame.values.len() != 2 {
                        return Err(FormatError::invalid(
                            "drill offset requires two coordinates",
                        ));
                    }
                    for v in &frame.values {
                        check_decimal_scalar(
                            v,
                            -200_000_000,
                            200_000_000,
                            false,
                            true,
                            "drill offset must be finite scalars within +/-200 mm",
                        )?;
                    }
                    if let Some(parent) = stack.last_mut() {
                        if parent.head.as_deref() == Some("drill") {
                            parent.saw_size = true;
                        }
                    }
                    return Ok(());
                }
                if frame.in_pad_descendant && head == "padstack" {
                    return Err(FormatError::unsupported(
                        "custom pad stacks are not represented",
                    ));
                }
                if frame.in_pad_descendant && matches!(head, "chamfer" | "chamfer_ratio") {
                    // KiCad tests a polygon built using the board's maximum
                    // approximation error. Ask for the actual effective
                    // contour before treating this as a rounded rectangle.
                    if frame.in_pad_direct
                        && stack.last().is_some_and(|pad| {
                            matches!(
                                pad.values.get(1).map(AsRef::as_ref),
                                Some("smd" | "connect")
                            ) && pad.values.get(2).map(AsRef::as_ref) == Some("roundrect")
                        })
                    {
                        return Err(FormatError::fallback(
                            FallbackReason::UnsupportedNativeFeature,
                            "chamfered pad requires KiCad's effective polygon",
                        ));
                    }
                    return Err(FormatError::unsupported(
                        "chamfered pads are not represented",
                    ));
                }
                if head == "pad" && !frame.saw_size {
                    return Err(FormatError::invalid(
                        "pad dimensions must be declared explicitly",
                    ));
                }
                if !frame.in_pad_direct || !matches!(head, "size" | "roundrect_rratio") {
                    return Ok(());
                }
                if head == "size" {
                    if frame.values.len() != 2 {
                        return Err(FormatError::invalid(
                            "pad dimensions must be positive and at most 200 mm",
                        ));
                    }
                    for v in &frame.values {
                        check_decimal_scalar(
                            v,
                            0,
                            200_000_000,
                            true,
                            true,
                            "pad dimensions must be positive and at most 200 mm",
                        )?;
                    }
                    if let Some(parent) = stack.last_mut() {
                        parent.saw_size = true;
                    }
                } else {
                    // roundrect_rratio: 0..=0.5 (scale by 1e9 so exact decimal comparison works)
                    if frame.values.len() != 1 {
                        return Err(FormatError::invalid(
                            "rounded pad radius ratio must be between zero and one half",
                        ));
                    }
                    let scaled = parse_decimal_scaled_i128(&frame.values[0], 9).map_err(|_| {
                        FormatError::invalid("pad dimensions/radius must be finite numeric scalars")
                    })?;
                    if !(0..=500_000_000).contains(&scaled) {
                        return Err(FormatError::invalid(
                            "rounded pad radius ratio must be between zero and one half",
                        ));
                    }
                }
                return Ok(());
            }
            TokenKind::Atom(s) => Cow::Borrowed(s),
            TokenKind::Str(s) => s,
        };
        if let Some(top) = stack.last_mut() {
            if top.head.is_none() {
                top.head = Some(value);
            } else if top.head.as_deref() == Some("pad")
                || (top.in_pad_direct
                    && matches!(
                        top.head.as_deref(),
                        Some("size" | "roundrect_rratio" | "drill")
                    ))
                || (top.in_drill_direct && top.head.as_deref() == Some("offset"))
            {
                top.values.push(value);
            }
        }
        Ok(())
    })?;
    if !stack.is_empty() {
        return Err(FormatError::invalid("unbalanced native board expression"));
    }
    Ok(())
}

fn is_copper_layer_name(name: &str) -> bool {
    name == "F.Cu"
        || name == "B.Cu"
        || name
            .strip_prefix("In")
            .and_then(|s| s.strip_suffix(".Cu"))
            .and_then(|n| n.parse::<u32>().ok())
            .is_some_and(|n| (1..=30).contains(&n))
}

fn cu_layer_order(name: &str) -> Option<u32> {
    if name == "F.Cu" {
        Some(0)
    } else if name == "B.Cu" {
        Some(31)
    } else {
        name.strip_prefix("In")
            .and_then(|s| s.strip_suffix(".Cu"))
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|&n| (1..=30).contains(&n))
    }
}

fn is_mask_layer_name(name: &str) -> bool {
    matches!(name, "F.Mask" | "B.Mask")
}

pub(crate) fn parse_uuid_node(node: &SexprNode<'_>) -> Option<String> {
    if let Some(u) = node.find_child("uuid") {
        let s = u.children().first()?.as_str()?;
        let lower = s.to_ascii_lowercase();
        if parse_uuid_bytes(&lower).is_some() || lower == "00000000-0000-0000-0000-000000000000" {
            return Some(lower);
        }
    }
    if let Some(t) = node.find_child("tstamp") {
        let s = t.children().first()?.as_str()?.to_ascii_lowercase();
        if parse_uuid_bytes(&s).is_some() || s == "00000000-0000-0000-0000-000000000000" {
            return Some(s);
        }
        let hex: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
        if !hex.is_empty() && hex.len() <= 12 {
            return Some(format!("00000000-0000-0000-0000-{hex:0>12}"));
        }
    }
    None
}

pub(crate) fn parse_at_node(node: &SexprNode<'_>) -> Result<(Point, i64), FormatError> {
    let ch = node.children();
    if ch.len() < 2 {
        return Err(FormatError::invalid("(at ...) requires x and y"));
    }
    let x = parse_mm_to_nm(ch[0].as_str().unwrap_or(""), false)?;
    let y = parse_mm_to_nm(ch[1].as_str().unwrap_or(""), false)?;
    let mdeg = if let Some(ang) = ch.get(2).and_then(|n| n.as_str()) {
        let v = parse_decimal_scaled_i128(ang, 3)?;
        i64::try_from(v).map_err(|_| FormatError::invalid("angle out of range"))?
    } else {
        0
    };
    Ok(([x, y], mdeg))
}

pub(crate) fn parse_xy_pair(node: &SexprNode<'_>) -> Result<Point, FormatError> {
    let ch = node.children();
    if ch.len() < 2 {
        return Err(FormatError::invalid("coordinate pair requires x and y"));
    }
    let x = parse_mm_to_nm(ch[0].as_str().unwrap_or(""), false)?;
    let y = parse_mm_to_nm(ch[1].as_str().unwrap_or(""), false)?;
    Ok([x, y])
}

fn parse_yes_no_flag(node: &SexprNode<'_>) -> Option<bool> {
    let ch = node.children();
    match ch.first().and_then(|n| n.as_str()) {
        Some("yes") => Some(true),
        Some("no") => Some(false),
        _ => None,
    }
}

fn is_locked_node(node: &SexprNode<'_>) -> bool {
    if let Some(l) = node.find_child("locked") {
        return parse_yes_no_flag(l).unwrap_or(true);
    }
    node.children().iter().any(|c| c.is_atom("locked"))
}

fn transform_pt_i128(local_x: i128, local_y: i128, origin: Point, mdeg: i64) -> Point {
    let norm = mdeg.rem_euclid(360_000);
    let (rx, ry) = match norm {
        0 => (local_x, local_y),
        90_000 => (local_y, -local_x),
        180_000 => (-local_x, -local_y),
        270_000 => (-local_y, local_x),
        _ => {
            let rad = (norm as f64) * std::f64::consts::PI / 180_000.0;
            let (s, c) = rad.sin_cos();
            let xf = (local_x as f64) * c + (local_y as f64) * s;
            let yf = -(local_x as f64) * s + (local_y as f64) * c;
            (xf.round() as i128, yf.round() as i128)
        }
    };
    [
        (i128::from(origin[0]) + rx) as i64,
        (i128::from(origin[1]) + ry) as i64,
    ]
}

pub(crate) fn transform_pt(local: Point, origin: Point, mdeg: i64) -> Point {
    transform_pt_i128(i128::from(local[0]), i128::from(local[1]), origin, mdeg)
}

fn cross_i128(a: Point, b: Point, c: Point) -> i128 {
    i128::from(b[0] - a[0]) * i128::from(c[1] - b[1])
        - i128::from(b[1] - a[1]) * i128::from(c[0] - b[0])
}

fn dot_i128(a: Point, b: Point, c: Point) -> i128 {
    i128::from(b[0] - a[0]) * i128::from(c[0] - b[0])
        + i128::from(b[1] - a[1]) * i128::from(c[1] - b[1])
}

fn simplify_ring(pts: &[Point]) -> Vec<Point> {
    let mut dedup: Vec<Point> = Vec::with_capacity(pts.len());
    for &pt in pts {
        if dedup.last() != Some(&pt) {
            dedup.push(pt);
        }
    }
    if dedup.len() > 1 && dedup.first() == dedup.last() {
        dedup.pop();
    }
    dedup
}

fn is_collinear_ring(pts: &[Point], check_area: bool) -> bool {
    let n = pts.len();
    if n < 3 {
        return true;
    }
    let (a, b) = (pts[0], pts[1]);
    if (2..n).all(|i| cross_i128(a, b, pts[i]) == 0) {
        return true;
    }
    if !check_area {
        return false;
    }
    let mut area2: i128 = 0;
    for i in 0..n {
        let j = (i + 1) % n;
        area2 += i128::from(pts[i][0]) * i128::from(pts[j][1])
            - i128::from(pts[j][0]) * i128::from(pts[i][1]);
    }
    area2 == 0
}

fn orient_ccw_convex(raw_pts: &[Point]) -> (Vec<Point>, bool) {
    let mut pts = simplify_ring(raw_pts);
    if pts.len() < 3 {
        return (pts, false);
    }
    let mut area2: i128 = 0;
    for i in 0..pts.len() {
        let j = (i + 1) % pts.len();
        area2 += i128::from(pts[i][0]) * i128::from(pts[j][1])
            - i128::from(pts[j][0]) * i128::from(pts[i][1]);
    }
    if area2 == 0 {
        return (pts, false);
    }
    if area2 < 0 {
        pts.reverse();
    }
    let mut cleaned = Vec::with_capacity(pts.len());
    let n = pts.len();
    for i in 0..n {
        let a = pts[(i + n - 1) % n];
        let b = pts[i];
        let c = pts[(i + 1) % n];
        if cross_i128(a, b, c) == 0 && dot_i128(a, b, c) >= 0 {
            continue;
        }
        cleaned.push(b);
    }
    if cleaned.len() < 3 {
        return (cleaned, false);
    }
    let m = cleaned.len();
    for i in 0..m {
        if cross_i128(cleaned[i], cleaned[(i + 1) % m], cleaned[(i + 2) % m]) <= 0 {
            return (cleaned, false);
        }
    }
    (cleaned, true)
}

fn check_arc_points(start: Point, mid: Point, end: Point, label: &str) -> Result<(), FormatError> {
    if start == mid
        || mid == end
        || start == end
        || (cross_i128(start, mid, end) == 0 && dot_i128(start, mid, end) <= 0)
    {
        return Err(FormatError::unsupported(format!(
            "degenerate {label} is not represented"
        )));
    }
    Ok(())
}

fn node_is_hidden_text(node: &SexprNode<'_>) -> bool {
    if let Some(h) = node.find_child("hide") {
        return parse_yes_no_flag(h).unwrap_or(true);
    }
    if node.children().iter().any(|c| c.is_atom("hide")) {
        return true;
    }
    if let Some(effects) = node.find_child("effects") {
        if let Some(h) = effects.find_child("hide") {
            return parse_yes_no_flag(h).unwrap_or(true);
        }
        if effects.children().iter().any(|c| c.is_atom("hide")) {
            return true;
        }
    }
    false
}

pub(crate) fn node_layer_name<'a>(node: &'a SexprNode<'a>) -> Option<&'a str> {
    if let Some(l) = node
        .find_child("layer")
        .and_then(|n| n.children().first()?.as_str())
    {
        return Some(l);
    }
    node.find_child("layers")?.children().first()?.as_str()
}

fn node_has_mask_layer(node: &SexprNode<'_>) -> bool {
    if let Some(l) = node
        .find_child("layer")
        .and_then(|n| n.children().first())
        .and_then(|n| n.as_str())
    {
        if is_mask_layer_name(l) {
            return true;
        }
    }
    if let Some(ls) = node.find_child("layers") {
        for c in ls.children() {
            if let Some(s) = c.as_str() {
                if is_mask_layer_name(s) || s == "*.Mask" {
                    return true;
                }
            }
        }
    }
    false
}

fn footprint_allows_soldermask_bridges(fp: &SexprNode<'_>) -> bool {
    if let Some(attr) = fp.find_child("attr") {
        if attr
            .children()
            .iter()
            .any(|c| c.as_str() == Some("allow_soldermask_bridges"))
        {
            return true;
        }
    }
    if let Some(n) = fp.find_child("allow_soldermask_bridges") {
        if parse_yes_no_flag(n) == Some(true) {
            return true;
        }
    }
    false
}

fn node_text_value<'a>(node: &'a SexprNode<'a>, tag: &str) -> Option<&'a str> {
    match tag {
        "fp_text" | "property" => node.children().get(1).and_then(|c| c.as_str()),
        "gr_text" | "gr_text_box" | "fp_text_box" => node
            .children()
            .iter()
            .find(|c| !c.is_atom("locked"))
            .and_then(|c| c.as_str()),
        _ => None,
    }
}

fn text_variable_excerpt(text: &str) -> &str {
    let Some(start) = text.find("${") else {
        return text;
    };
    let search_end = (start + 128).min(text.len());
    let mut end_idx = search_end;
    while !text.is_char_boundary(end_idx) && end_idx > start {
        end_idx -= 1;
    }
    if let Some(rel_close) = text[start + 2..end_idx].find('}') {
        &text[start..start + 2 + rel_close + 1]
    } else {
        &text[start..end_idx]
    }
}

fn extract_text_var_names(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find("${") {
        let after = &rest[pos + 2..];
        if let Some(close) = after.find('}') {
            out.push(&after[..close]);
            rest = &after[close + 1..];
        } else {
            break;
        }
    }
    out
}

fn text_depends_on_filepath(
    text: &str,
    fp_props: Option<&BTreeMap<String, String>>,
    pro_vars: Option<&BTreeMap<String, String>>,
    visited: &mut HashSet<String>,
    depth: usize,
) -> bool {
    if depth > 32 || !text.contains("${") {
        return false;
    }
    for var in extract_text_var_names(text) {
        if var == "FILEPATH" {
            return true;
        }
        let lookup = if let Some(props) = fp_props {
            match var {
                "REFERENCE" => props.get("Reference"),
                "VALUE" => props.get("Value"),
                other => props.get(other),
            }
        } else {
            None
        }
        .or_else(|| pro_vars.and_then(|m| m.get(var)));
        if let Some(val) = lookup {
            if !visited.contains(var) {
                visited.insert(var.to_owned());
                let dep = text_depends_on_filepath(val, fp_props, pro_vars, visited, depth + 1);
                visited.remove(var);
                if dep {
                    return true;
                }
            }
        }
    }
    false
}

fn check_single_text_node(
    node: &SexprNode<'_>,
    tag: &str,
    layer: &str,
    has_variants: bool,
    fp_props: Option<&BTreeMap<String, String>>,
    pro_vars: Option<&BTreeMap<String, String>>,
) -> Result<(), FormatError> {
    let Some(text) = node_text_value(node, tag) else {
        return Ok(());
    };
    if !text.contains("${") {
        return Ok(());
    }
    let id =
        parse_uuid_node(node).unwrap_or_else(|| "00000000-0000-0000-0000-000000000000".to_owned());
    if is_copper_layer_name(layer) || is_mask_layer_name(layer) {
        let is_pcb_text = matches!(tag, "gr_text" | "fp_text");
        let allowed = if is_pcb_text {
            if text == "${LAYER}" && !layer.contains("${") {
                true
            } else if let Some(props) = fp_props.filter(|_| !has_variants) {
                (text == "${REFERENCE}"
                    && props.get("Reference").is_some_and(|v| !v.contains("${")))
                    || (text == "${VALUE}" && props.get("Value").is_some_and(|v| !v.contains("${")))
            } else {
                false
            }
        } else {
            false
        };
        if !allowed {
            let excerpt = text_variable_excerpt(text);
            return Err(FormatError::unsupported(format!(
                "text {id} on {layer} uses unsupported KiCad text variable '{excerpt}' whose shape can depend on the project or filename"
            )));
        }
    } else {
        let mut visited = HashSet::new();
        if text_depends_on_filepath(text, fp_props, pro_vars, &mut visited, 0) {
            return Err(FormatError::unsupported(format!(
                "text {id} on {layer} depends on the absolute PCB path"
            )));
        }
    }
    Ok(())
}

// KiCad resolves the board title block before project variables and
// cached properties. Unset fields render as the empty string. The native
// exporter still has to render the exact glyphs, including mirroring.
fn fixed_title_fields<'a>(root: &'a SexprNode<'_>) -> BTreeMap<&'static str, &'a str> {
    const FIELDS: [&str; 13] = [
        "${TITLE}",
        "${REVISION}",
        "${COMPANY}",
        "${ISSUE_DATE}",
        "${COMMENT1}",
        "${COMMENT2}",
        "${COMMENT3}",
        "${COMMENT4}",
        "${COMMENT5}",
        "${COMMENT6}",
        "${COMMENT7}",
        "${COMMENT8}",
        "${COMMENT9}",
    ];
    let mut fixed = BTreeMap::from(FIELDS.map(|key| (key, "")));
    let mut titles = root.find_children("title_block");
    let Some(title) = titles.next() else {
        return fixed;
    };
    if titles.next().is_some() {
        return BTreeMap::new();
    }
    let mut seen = [false; FIELDS.len()];
    for field in title.children() {
        let args = field.children();
        let key = match field.head() {
            Some("title") => 0,
            Some("rev") => 1,
            Some("company") => 2,
            Some("date") => 3,
            Some("comment") if args.len() == 2 => {
                let Some([n @ b'1'..=b'9']) = args[0].as_str().map(str::as_bytes) else {
                    return BTreeMap::new();
                };
                4 + usize::from(*n - b'1')
            }
            _ => return BTreeMap::new(),
        };
        if (key < 4 && args.len() != 1) || seen[key] {
            return BTreeMap::new();
        }
        seen[key] = true;
        let Some(value) = args.last().and_then(SexprNode::as_str) else {
            return BTreeMap::new();
        };
        if value == "CURRENT_DATE" || value.contains("${") || value.contains("@{") {
            fixed.remove(FIELDS[key]);
        } else {
            fixed.insert(FIELDS[key], value);
        }
    }
    fixed
}

// Retain only fields proven independent of the project. A renderer can
// use an empty value without loading a font, but must preserve the token.
pub(crate) fn check_pcb_text_variables<'a>(
    root: &'a SexprNode<'_>,
    pro_vars: Option<&BTreeMap<String, String>>,
) -> Result<BTreeMap<&'static str, &'a str>, FormatError> {
    let has_variants = root
        .find_child("variants")
        .is_some_and(|v| v.find_child("variant").is_some())
        || root
            .find_children("footprint")
            .chain(root.find_children("module"))
            .any(|fp| fp.find_child("variant").is_some());

    let titles = std::cell::OnceCell::new();
    for child in root.children() {
        let tag = child.head().unwrap_or("");
        match tag {
            "gr_text" | "gr_text_box" => {
                if let Some(layer) = node_layer_name(child) {
                    if tag == "gr_text"
                        && !has_variants
                        && (is_copper_layer_name(layer) || is_mask_layer_name(layer))
                        && node_text_value(child, tag).is_some_and(|text| {
                            text.starts_with("${")
                                && titles
                                    .get_or_init(|| fixed_title_fields(root))
                                    .contains_key(text)
                        })
                    {
                        continue;
                    }
                    check_single_text_node(child, tag, layer, has_variants, None, pro_vars)?;
                }
            }
            "footprint" | "module" => {
                let mut fp_props: BTreeMap<String, String> = BTreeMap::new();
                for fp_child in child.children() {
                    match fp_child.head().unwrap_or("") {
                        "property" => {
                            let ch = fp_child.children();
                            if ch.len() >= 2 {
                                if let (Some(k), Some(v)) = (ch[0].as_str(), ch[1].as_str()) {
                                    fp_props.insert(k.to_owned(), v.to_owned());
                                }
                            }
                        }
                        "fp_text" => {
                            let ch = fp_child.children();
                            if ch.len() >= 2 {
                                if let (Some(kind), Some(v)) = (ch[0].as_str(), ch[1].as_str()) {
                                    match kind {
                                        "reference" => {
                                            fp_props
                                                .entry("Reference".to_owned())
                                                .or_insert_with(|| v.to_owned());
                                        }
                                        "value" => {
                                            fp_props
                                                .entry("Value".to_owned())
                                                .or_insert_with(|| v.to_owned());
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                for fp_child in child.children() {
                    let ft = fp_child.head().unwrap_or("");
                    match ft {
                        "property" => {
                            if !node_is_hidden_text(fp_child) {
                                if let Some(layer) = node_layer_name(fp_child) {
                                    check_single_text_node(
                                        fp_child,
                                        ft,
                                        layer,
                                        has_variants,
                                        Some(&fp_props),
                                        pro_vars,
                                    )?;
                                }
                            }
                        }
                        "fp_text" | "fp_text_box" => {
                            if let Some(layer) = node_layer_name(fp_child) {
                                check_single_text_node(
                                    fp_child,
                                    ft,
                                    layer,
                                    has_variants,
                                    Some(&fp_props),
                                    pro_vars,
                                )?;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Ok(titles.into_inner().unwrap_or_default())
}

// Limit local-to-board transforms to exact quarter turns and nanometers.
fn orthogonal_placement(fp: &SexprNode<'_>) -> Option<(Point, i64)> {
    if fp.find_children("at").count() != 1 {
        return None;
    }
    let at = fp.find_child("at")?.children();
    let angle = match at {
        [_, _] => 0,
        [_, _, a] => match a.as_str()? {
            "0" => 0,
            "90" | "-270" => 90_000,
            "180" | "-180" => 180_000,
            "270" | "-90" => 270_000,
            _ => return None,
        },
        _ => return None,
    };
    let origin = [
        parse_mm_to_nm(at[0].as_str()?, true).ok()?,
        parse_mm_to_nm(at[1].as_str()?, true).ok()?,
    ];
    if origin.iter().any(|n| n.unsigned_abs() > 500_000_000) {
        return None;
    }
    Some((origin, angle))
}

fn has_edge_arcs(root: &SexprNode<'_>) -> bool {
    root.find_children("gr_arc")
        .any(|n| node_layer_name(n) == Some("Edge.Cuts"))
}

/// Pre-check a `.kicad_pcb` AST for C++-only features that require `pcbnew` fallback under
/// `--bridge-mode auto` (or `Unsupported` under `--bridge-mode rust`).
pub fn precheck_board(root: &SexprNode<'_>, options: ExportOptions) -> Result<(), FormatError> {
    check_drawings(root, options).map(drop)
}

fn check_drawings(
    root: &SexprNode<'_>,
    options: ExportOptions,
) -> Result<Option<rounded::WindowFrame>, FormatError> {
    let mut windows = Vec::new();
    if root.head() != Some("kicad_pcb") {
        return Err(FormatError::invalid("expected (kicad_pcb ...) root"));
    }
    let titles = check_pcb_text_variables(root, None)?;

    let mut checked_outline = false;
    let mut remaining_strokes = strokes::MAX_STROKES;
    let board_labels = strokes::supported_version(root, false);
    let footprint_labels = strokes::supported_version(root, true);
    for child in root.children() {
        let tag = child.head().unwrap_or("");
        match tag {
            "module" => {
                return Err(FormatError::fallback(
                    FallbackReason::LegacyModuleFormat,
                    "legacy (module ...) format requires Python/pcbnew export",
                ));
            }
            "gr_text" => {
                if let Some(layer) = node_layer_name(child) {
                    if !node_is_hidden_text(child)
                        && (is_copper_layer_name(layer) || is_mask_layer_name(layer))
                    {
                        if child.find_child("knockout").and_then(parse_yes_no_flag) == Some(true)
                            || child.children().iter().any(|c| c.is_atom("knockout"))
                        {
                            return Err(FormatError::unsupported(
                                "knockout text graphics are not represented",
                            ));
                        }
                        if board_labels {
                            if let Some(remaining) = strokes::Label::parse_board(child, &titles)
                                .and_then(|label| remaining_strokes.checked_sub(label.count))
                            {
                                remaining_strokes = remaining;
                                continue;
                            }
                        }
                        return Err(FormatError::fallback(
                            FallbackReason::CopperOrMaskText,
                            format!("visible {tag} on {layer} uses KiCad stroke font glyphs"),
                        ));
                    }
                    if layer == "Edge.Cuts" {
                        return Err(FormatError::fallback(
                            FallbackReason::ComplexEdgeCutsOutline,
                            "text on Edge.Cuts requires Python/pcbnew export",
                        ));
                    }
                }
            }
            "gr_text_box" => {
                if let Some(layer) = node_layer_name(child) {
                    if is_copper_layer_name(layer) || is_mask_layer_name(layer) {
                        return Err(FormatError::unsupported(
                            "board text box graphics are not represented",
                        ));
                    }
                    if layer == "Edge.Cuts" {
                        return Err(FormatError::fallback(
                            FallbackReason::ComplexEdgeCutsOutline,
                            "text on Edge.Cuts requires Python/pcbnew export",
                        ));
                    }
                }
            }
            "gr_rect" | "gr_circle" | "gr_arc"
                if !checked_outline && node_layer_name(child) == Some("Edge.Cuts") =>
            {
                // A circle may precede the arcs of the outer boundary.
                if tag == "gr_arc" || has_edge_arcs(root) {
                    rounded::parse(root)?;
                } else {
                    rounded::primitives(root)?;
                }
                checked_outline = true;
            }
            "gr_poly" if node_layer_name(child) == Some("Edge.Cuts") => {
                polygon_primitive(root, child)?;
            }
            "gr_bezier" | "gr_curve" if node_layer_name(child) == Some("Edge.Cuts") => {
                return Err(FormatError::fallback(
                    FallbackReason::ComplexEdgeCutsOutline,
                    format!("{tag} on Edge.Cuts requires Python/pcbnew export"),
                ));
            }
            "footprint" => {
                let allow_bridges = footprint_allows_soldermask_bridges(child);
                for fp_child in child.children() {
                    let ft = fp_child.head().unwrap_or("");
                    match ft {
                        "property" => {
                            if let Some(layer) = node_layer_name(fp_child) {
                                if is_copper_layer_name(layer) {
                                    return Err(FormatError::unsupported(
                                        "footprint copper fields are not represented",
                                    ));
                                }
                                if is_mask_layer_name(layer)
                                    && !node_is_hidden_text(fp_child)
                                    && !allow_bridges
                                {
                                    return Err(FormatError::unsupported(
                                        "footprint solder-mask fields are not represented",
                                    ));
                                }
                                if layer == "Edge.Cuts" {
                                    return Err(FormatError::fallback(
                                        FallbackReason::FootprintEdgeCuts,
                                        "footprint text on Edge.Cuts requires Python/pcbnew export",
                                    ));
                                }
                            }
                        }
                        "fp_text" => {
                            if let Some(layer) = node_layer_name(fp_child) {
                                if !node_is_hidden_text(fp_child)
                                    && (is_copper_layer_name(layer)
                                        || (is_mask_layer_name(layer) && !allow_bridges))
                                {
                                    if fp_child.find_child("knockout").and_then(parse_yes_no_flag)
                                        == Some(true)
                                        || fp_child.children().iter().any(|c| c.is_atom("knockout"))
                                    {
                                        return Err(FormatError::unsupported(
                                            "knockout text graphics are not represented",
                                        ));
                                    }
                                    if footprint_labels {
                                        if let Some(remaining) = strokes::Label::parse(fp_child)
                                            .and_then(|label| label.on_footprint(child))
                                            .and_then(|label| {
                                                remaining_strokes.checked_sub(label.count)
                                            })
                                        {
                                            remaining_strokes = remaining;
                                            continue;
                                        }
                                    }
                                    return Err(FormatError::fallback(
                                        FallbackReason::CopperOrMaskText,
                                        format!(
                                            "visible footprint {ft} on {layer} requires Python/pcbnew export"
                                        ),
                                    ));
                                }
                                if layer == "Edge.Cuts" {
                                    return Err(FormatError::fallback(
                                        FallbackReason::FootprintEdgeCuts,
                                        "footprint text on Edge.Cuts requires Python/pcbnew export",
                                    ));
                                }
                            }
                        }
                        "fp_text_box" => {
                            if let Some(layer) = node_layer_name(fp_child) {
                                if is_copper_layer_name(layer)
                                    || (is_mask_layer_name(layer) && !allow_bridges)
                                {
                                    return Err(FormatError::unsupported(
                                        "footprint text box graphics are not represented",
                                    ));
                                }
                                if layer == "Edge.Cuts" {
                                    return Err(FormatError::fallback(
                                        FallbackReason::FootprintEdgeCuts,
                                        "footprint text on Edge.Cuts requires Python/pcbnew export",
                                    ));
                                }
                            }
                        }
                        "fp_rect" if node_layer_name(fp_child) == Some("Edge.Cuts") => {
                            rounded::add_window(child, fp_child, &mut windows)?;
                        }
                        "fp_line" | "fp_arc" | "fp_circle" | "fp_poly" | "fp_bezier"
                        | "fp_curve" => {
                            if node_layer_name(fp_child) == Some("Edge.Cuts") {
                                return Err(FormatError::fallback(
                                    FallbackReason::FootprintEdgeCuts,
                                    format!(
                                        "footprint {ft} on Edge.Cuts requires Python/pcbnew export"
                                    ),
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            }
            "zone" => {
                let is_rule_area = child.find_child("keepout").is_some();
                let is_teardrop = is_teardrop_zone(child);
                if !is_rule_area && !is_teardrop && !options.zones_refilled {
                    if child.find_child("filled_polygon").is_none() {
                        return Err(FormatError::fallback(
                            FallbackReason::MissingZoneFills,
                            "copper zone is missing (filled_polygon ...) without prior refill",
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    if windows.is_empty() {
        Ok(None)
    } else {
        rounded::window_frame(root, windows).map(Some)
    }
}

struct LayerInfo {
    cu_layers: Vec<String>,
    cu_set: HashSet<String>,
    has_f_mask: bool,
    has_b_mask: bool,
    aliases: BTreeMap<String, String>,
}

fn parse_layers(root: &SexprNode<'_>) -> Result<LayerInfo, FormatError> {
    let layers_node = root
        .find_child("layers")
        .ok_or_else(|| FormatError::unsupported("board is missing (layers ...)"))?;
    let mut cu_entries: Vec<(u32, String)> = Vec::new();
    let mut cu_set = HashSet::new();
    let mut has_f_mask = false;
    let mut has_b_mask = false;
    let mut aliases = BTreeMap::new();

    for item in layers_node.children() {
        let Some(list) = item.as_list() else {
            continue;
        };
        if list.len() < 3 {
            continue;
        }
        let Some(canon) = list[1].as_str() else {
            continue;
        };
        let layer_type = list[2].as_str().unwrap_or("");
        let display = list.get(3).and_then(|n| n.as_str());
        if layer_type == "signal"
            || layer_type == "power"
            || layer_type == "mixed"
            || layer_type == "jumper"
            || is_copper_layer_name(canon)
        {
            if let Some(order) = cu_layer_order(canon) {
                if cu_set.insert(canon.to_owned()) {
                    cu_entries.push((order, canon.to_owned()));
                }
                if let Some(disp) = display {
                    if disp != canon && !disp.is_empty() {
                        aliases.insert(canon.to_owned(), disp.to_owned());
                    }
                }
            } else {
                return Err(FormatError::unsupported(format!(
                    "unsupported inner copper layer in stackup: {canon}"
                )));
            }
        } else if canon == "F.Mask" || canon == "B.Mask" {
            if canon == "F.Mask" {
                has_f_mask = true;
            } else {
                has_b_mask = true;
            }
            if let Some(disp) = display {
                if disp != canon && !disp.is_empty() {
                    aliases.insert(canon.to_owned(), disp.to_owned());
                }
            }
        }
    }

    cu_entries.sort_by_key(|(ord, _)| *ord);
    let cu_layers: Vec<String> = cu_entries.into_iter().map(|(_, name)| name).collect();
    if !(2..=32).contains(&cu_layers.len()) {
        return Err(FormatError::unsupported(
            "board copper stackup must have 2 to 32 layers",
        ));
    }
    if cu_layers.first().map(String::as_str) != Some("F.Cu")
        || cu_layers.last().map(String::as_str) != Some("B.Cu")
    {
        return Err(FormatError::unsupported(
            "board copper stackup must start at F.Cu and end at B.Cu",
        ));
    }
    Ok(LayerInfo {
        cu_layers,
        cu_set,
        has_f_mask,
        has_b_mask,
        aliases,
    })
}

pub fn parse_stackup_from_bytes(board_bytes: &[u8]) -> Result<Vec<StackupLayer>, FormatError> {
    let text = std::str::from_utf8(board_bytes)
        .map_err(|e| FormatError::invalid(format!("board is not valid UTF-8: {e}")))?;
    let root = parse_single_root(text, false)?;
    parse_stackup(&root)
}

// KiCad emits one layer with a bare addsublayer between successive
// dielectric sheets. Indexed fields in a sheet never carry over.
fn dielectric_stackup_layer(
    name: &str,
    fields: &[SexprNode<'_>],
) -> Result<StackupLayer, FormatError> {
    fn one<'a>(fields: &'a [SexprNode<'_>], key: &str) -> Option<&'a str> {
        let mut values = fields.iter().filter(|n| n.head() == Some(key));
        let args = values.next()?.children();
        if values.next().is_some() {
            return None;
        }
        match args {
            [value] => value.as_str(),
            [value, flag] if key == "thickness" && flag.is_atom("locked") => value.as_str(),
            _ => None,
        }
    }

    let kind = match one(fields, "type") {
        Some(t) if t.eq_ignore_ascii_case("core") => StackupKind::Core,
        Some(t) if t.eq_ignore_ascii_case("prepreg") => StackupKind::Prepreg,
        _ => {
            return Err(FormatError::unsupported(
                "multiple stackup sheets require a core or prepreg layer",
            ))
        }
    };
    let mut thickness_nm = 0_i64;
    let mut materials = Vec::new();
    let mut rated = Vec::new();
    let mut complete = true;
    for sheet in fields.split(|n| n.is_atom("addsublayer")) {
        let thickness = one(sheet, "thickness")
            .and_then(|s| s.parse::<f64>().ok())
            .map(|v| (v * 1_000_000.0).round())
            .filter(|&v| (1.0..=(2 * crate::model::MAX_NM) as f64).contains(&v))
            .ok_or_else(|| {
                FormatError::unsupported("each dielectric sheet requires one positive thickness")
            })? as i64;
        thickness_nm += thickness;
        if thickness_nm > 2 * crate::model::MAX_NM {
            return Err(FormatError::unsupported(
                "combined dielectric sheet thickness exceeds the engine limit",
            ));
        }
        if let Some(m) = one(sheet, "material").filter(|v| !v.is_empty()) {
            materials.push(m);
        }
        match one(sheet, "epsilon_r").and_then(|s| s.parse::<f64>().ok()) {
            Some(er) if er.is_finite() && er > 1.0 => rated.push((thickness, er)),
            Some(1.0) => {}
            _ => complete = false,
        }
    }
    // As in the project's series dielectric model, KiCad's 1.0 default
    // has no weight alongside rated sheets. Never infer a missing value.
    let epsilon_r = if !complete {
        None
    } else if let Some(&(_, first)) = rated.first() {
        if rated.iter().all(|&(_, er)| er == first) {
            Some(first)
        } else {
            let height = rated.iter().map(|&(t, _)| t).sum::<i64>();
            let scale = rated.iter().map(|&(t, er)| t as f64 / er).sum::<f64>();
            let er = height as f64 / scale;
            er.is_finite().then_some(er)
        }
    } else {
        Some(1.0)
    };
    let material = materials.first().map(|&first| {
        if materials.iter().all(|&v| v == first) {
            first.to_owned()
        } else {
            materials.join(" + ")
        }
    });
    Ok(StackupLayer {
        name: name.to_owned(),
        kind,
        thickness_nm,
        epsilon_r,
        material,
    })
}

fn parse_stackup(root: &SexprNode<'_>) -> Result<Vec<StackupLayer>, FormatError> {
    let Some(setup) = root.find_child("setup") else {
        return Ok(Vec::new());
    };
    let Some(stackup) = setup.find_child("stackup") else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for child in stackup.find_children("layer") {
        let Some(name) = child.children().first().and_then(|n| n.as_str()) else {
            continue;
        };
        let fields = &child.children()[1..];
        if fields.iter().any(|n| n.is_atom("addsublayer")) {
            out.push(dielectric_stackup_layer(name, fields)?);
            continue;
        }
        let mut kind = StackupKind::Other;
        let mut thickness_nm = 0i64;
        let mut epsilon_r = None;
        let mut material = None;
        for sub in fields {
            let Some(tag) = sub.head() else {
                continue;
            };
            let Some(val) = sub.children().first().and_then(|n| n.as_str()) else {
                continue;
            };
            match tag {
                "type" => {
                    let low = val.to_ascii_lowercase();
                    kind = if low == "copper" {
                        StackupKind::Copper
                    } else if low == "core" {
                        StackupKind::Core
                    } else if low == "prepreg" {
                        StackupKind::Prepreg
                    } else if low.contains("mask") {
                        StackupKind::SolderMask
                    } else {
                        StackupKind::Other
                    };
                }
                "thickness" => {
                    if let Ok(nm) = parse_mm_to_nm(val, false) {
                        if nm >= 0 {
                            thickness_nm = nm;
                        }
                    }
                }
                "epsilon_r" => {
                    if let Ok(er) = val.parse::<f64>() {
                        if er.is_finite() && er > 0.0 {
                            epsilon_r = Some(er);
                        }
                    }
                }
                "material" => {
                    material = Some(val.to_owned());
                }
                _ => {}
            }
        }
        out.push(StackupLayer {
            name: name.to_owned(),
            kind,
            thickness_nm,
            epsilon_r,
            material,
        });
    }
    Ok(out)
}

fn try_rectangular_edge_cuts(edges: &[(Point, Point)]) -> Option<Bounds> {
    if edges.len() != 4 {
        return None;
    }
    let mut edge_set: BTreeSet<(Point, Point)> = BTreeSet::new();
    let mut xs: BTreeSet<i64> = BTreeSet::new();
    let mut ys: BTreeSet<i64> = BTreeSet::new();
    for &(a, b) in edges {
        if a == b {
            return None;
        }
        let norm = if a <= b { (a, b) } else { (b, a) };
        edge_set.insert(norm);
        xs.insert(a[0]);
        xs.insert(b[0]);
        ys.insert(a[1]);
        ys.insert(b[1]);
    }
    if edge_set.len() != 4 || xs.len() != 2 || ys.len() != 2 {
        return None;
    }
    let x0 = *xs.iter().next()?;
    let x1 = *xs.iter().nth(1)?;
    let y0 = *ys.iter().next()?;
    let y1 = *ys.iter().nth(1)?;
    let corners = [[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
    let mut expected = BTreeSet::new();
    for i in 0..4 {
        let a = corners[i];
        let b = corners[(i + 1) % 4];
        expected.insert(if a <= b { (a, b) } else { (b, a) });
    }
    if edge_set == expected {
        Some(Bounds {
            min: [x0, y0],
            max: [x1, y1],
        })
    } else {
        None
    }
}

fn check_unfilled_primitive(
    shape: &SexprNode<'_>,
    geometry: &[&str],
    fallback: fn() -> FormatError,
) -> Result<(), FormatError> {
    let mut seen = BTreeSet::new();
    for field in shape.children() {
        let tag = field.head().ok_or_else(fallback)?;
        if (!geometry.contains(&tag)
            && !matches!(
                tag,
                "layer" | "stroke" | "width" | "fill" | "uuid" | "tstamp" | "locked"
            ))
            || !seen.insert(tag)
        {
            return Err(fallback());
        }
    }
    match (shape.head(), shape.find_child("fill").map(|f| f.children())) {
        (Some("gr_line"), None) => {}
        (Some("gr_line"), _) => return Err(fallback()),
        (_, Some([v])) if matches!(v.as_str(), Some("no" | "none")) => {}
        _ => return Err(fallback()),
    }
    Ok(())
}

// KiCad parses decimal millimeters as doubles before converting to
// nanometers. Sub-nanometer inputs can round differently in decimal.
fn primitive_point(
    node: &SexprNode<'_>,
    fallback: fn() -> FormatError,
) -> Result<Point, FormatError> {
    let [x, y] = node.children() else {
        return Err(fallback());
    };
    let coord = |v: &SexprNode<'_>| {
        let nm = parse_mm_to_nm(v.as_str().ok_or_else(fallback)?, true).map_err(|_| fallback())?;
        if nm.unsigned_abs() > (i32::MAX / 2) as u64 {
            return Err(fallback());
        }
        Ok(nm)
    };
    Ok([coord(x)?, coord(y)?])
}

fn primitive_points(
    shape: &SexprNode<'_>,
    first: &str,
    fallback: fn() -> FormatError,
) -> Result<(Point, Point), FormatError> {
    check_unfilled_primitive(shape, &[first, "end"], fallback)?;
    let point = |tag| primitive_point(shape.find_child(tag).ok_or_else(fallback)?, fallback);
    Ok((point(first)?, point("end")?))
}

const OUTLINE_GAP_NM: i64 = 16;

fn stable_outline_ring(ring: &[Point]) -> bool {
    // Keep the squared distance products within the router's coordinate
    // range, even before centering an outline far from the origin.
    let Some(&origin) = ring.first() else {
        return false;
    };
    if ring
        .iter()
        .any(|p| (0..2).any(|k| p[k].abs_diff(origin[k]) > 2 * ENGINE_MAX_NM as u64))
    {
        return false;
    }
    // KiCad 10 can split outlines along approximately collinear edges with
    // overlapping boxes. It tests both ends of the shorter edge against
    // the longer line at 10 nm (rounded squared distance). On the longer
    // edge's dominant axis the closest gap is at most sqrt(2) * 11 nm.
    // Round outward and let KiCad resolve such pairs, including thin strips.
    geometry::is_simple_ring_by(ring, |a, b, c, d| {
        geometry::segments_near(a, b, c, d, 2 * i128::from(OUTLINE_GAP_NM), true)
    })
}

fn polygon_primitive(
    root: &SexprNode<'_>,
    shape: &SexprNode<'_>,
) -> Result<(Bounds, BoardOutline), FormatError> {
    let fallback = || {
        FormatError::fallback(
            FallbackReason::ComplexEdgeCutsOutline,
            "complex or mixed Edge.Cuts polygon requires Python/pcbnew export",
        )
    };
    if root
        .children()
        .iter()
        .filter(|n| node_layer_name(n) == Some("Edge.Cuts"))
        .count()
        != 1
    {
        return Err(fallback());
    }
    check_unfilled_primitive(shape, &["pts"], fallback)?;
    let nodes = shape.find_child("pts").ok_or_else(fallback)?.children();
    // Bound the quadratic simplicity check, as for curved outlines.
    if !(3..=512).contains(&nodes.len()) {
        return Err(fallback());
    }
    let mut ring = Vec::with_capacity(nodes.len());
    let mut min = [i64::MAX; 2];
    let mut max = [i64::MIN; 2];
    for xy in nodes {
        if xy.head() != Some("xy") {
            return Err(fallback());
        }
        let pt = primitive_point(xy, fallback)?;
        for i in 0..2 {
            min[i] = min[i].min(pt[i]);
            max[i] = max[i].max(pt[i]);
        }
        ring.push(pt);
    }
    let outer = filled_polygon(ring);
    let n = outer.len();
    for i in 0..n {
        let (a, b, c) = (outer[i], outer[(i + 1) % n], outer[(i + 2) % n]);
        // Clipper can remove short edges and redundant collinear vertices.
        if (a[0].abs_diff(b[0]) < 2 && a[1].abs_diff(b[1]) < 2) || cross_i128(a, b, c) == 0 {
            return Err(fallback());
        }
    }
    if !stable_outline_ring(&outer) {
        return Err(fallback());
    }
    Ok((
        Bounds { min, max },
        BoardOutline {
            curves: Vec::new(),
            polygons: vec![OutlinePolygon {
                outer,
                holes: vec![],
            }],
        },
    ))
}

fn parse_board_bounds_and_outline(
    root: &SexprNode<'_>,
    max_error: Option<i64>,
) -> Result<(Bounds, Option<BoardOutline>), FormatError> {
    if let Some(poly) = root
        .find_children("gr_poly")
        .find(|n| node_layer_name(n) == Some("Edge.Cuts"))
    {
        let (bounds, outline) = polygon_primitive(root, poly)?;
        return Ok((bounds, Some(outline)));
    }
    if has_edge_arcs(root) {
        return rounded::parse(root)?.outline(max_error);
    }
    if root.children().iter().any(|n| {
        matches!(n.head(), Some("gr_rect" | "gr_circle")) && node_layer_name(n) == Some("Edge.Cuts")
    }) {
        return rounded::primitives(root)?.outline(max_error);
    }
    let mut edges: Vec<(Point, Point)> = Vec::new();
    for gr in root.find_children("gr_line") {
        if node_layer_name(gr) != Some("Edge.Cuts") {
            continue;
        }
        let s_node = gr
            .find_child("start")
            .ok_or_else(|| FormatError::invalid("gr_line missing start"))?;
        let e_node = gr
            .find_child("end")
            .ok_or_else(|| FormatError::invalid("gr_line missing end"))?;
        let a = parse_xy_pair(s_node)?;
        let b = parse_xy_pair(e_node)?;
        if a != b {
            edges.push((a, b));
        }
    }
    if edges.is_empty() {
        return Err(FormatError::unsupported(
            "board outline is missing, open, or invalid",
        ));
    }
    if let Some(rect) = try_rectangular_edge_cuts(&edges) {
        return Ok((rect, None));
    }

    // Chain gr_line endpoints into closed simple rings.
    let mut adj: BTreeMap<Point, Vec<usize>> = BTreeMap::new();
    for (idx, &(a, b)) in edges.iter().enumerate() {
        adj.entry(a).or_default().push(idx);
        adj.entry(b).or_default().push(idx);
    }
    if adj.values().any(|v| v.len() != 2) {
        return Err(FormatError::fallback(
            FallbackReason::ComplexEdgeCutsOutline,
            "Edge.Cuts outline has open or branched vertices",
        ));
    }

    let mut used = vec![false; edges.len()];
    let mut rings: Vec<Vec<Point>> = Vec::new();
    for start_edge in 0..edges.len() {
        if used[start_edge] {
            continue;
        }
        let mut ring = Vec::new();
        let start_pt = edges[start_edge].0;
        let mut cur_edge = start_edge;
        let mut cur_pt = start_pt;
        loop {
            used[cur_edge] = true;
            ring.push(cur_pt);
            let (a, b) = edges[cur_edge];
            let next_pt = if cur_pt == a { b } else { a };
            if next_pt == start_pt {
                break;
            }
            let inc = &adj[&next_pt];
            let next_edge = if inc[0] == cur_edge { inc[1] } else { inc[0] };
            if used[next_edge] {
                return Err(FormatError::fallback(
                    FallbackReason::ComplexEdgeCutsOutline,
                    "Edge.Cuts outline contains self-touching cycles",
                ));
            }
            cur_edge = next_edge;
            cur_pt = next_pt;
        }
        let simplified = simplify_ring(&ring);
        if simplified.len() < 3
            || is_collinear_ring(&simplified, true)
            || !stable_outline_ring(&simplified)
        {
            return Err(FormatError::fallback(
                FallbackReason::ComplexEdgeCutsOutline,
                "Edge.Cuts outline is degenerate, self-intersecting or may split in KiCad",
            ));
        }
        rings.push(simplified);
    }

    // Check pairwise non-crossing and classify outer polygons vs holes by nesting depth.
    for i in 0..rings.len() {
        for j in (i + 1)..rings.len() {
            if geometry::rings_cross(&rings[i], &rings[j]) {
                return Err(FormatError::fallback(
                    FallbackReason::ComplexEdgeCutsOutline,
                    "Edge.Cuts outline rings cross",
                ));
            }
        }
    }
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    for ring in &rings {
        for &[x, y] in ring {
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
    }

    let mut parent: Vec<Option<usize>> = vec![None; rings.len()];
    let mut depth: Vec<usize> = vec![0; rings.len()];
    for i in 0..rings.len() {
        let mut containers = Vec::new();
        for j in 0..rings.len() {
            if i != j && geometry::point_in_simple_polygon(rings[i][0], &rings[j]) {
                containers.push(j);
            }
        }
        depth[i] = containers.len();
        if !containers.is_empty() {
            // Pick the tightest container (smallest |area|).
            let best = containers.into_iter().min_by_key(|&j| {
                let r = &rings[j];
                let mut a2: i128 = 0;
                for k in 0..r.len() {
                    let nk = (k + 1) % r.len();
                    a2 += i128::from(r[k][0]) * i128::from(r[nk][1])
                        - i128::from(r[nk][0]) * i128::from(r[k][1]);
                }
                a2.abs()
            });
            parent[i] = best;
        }
    }

    let mut outer_idx_map: HashMap<usize, usize> = HashMap::new();
    let mut polygons: Vec<OutlinePolygon> = Vec::new();
    for (i, ring) in rings.iter().enumerate() {
        if depth[i] % 2 == 0 {
            outer_idx_map.insert(i, polygons.len());
            polygons.push(OutlinePolygon {
                outer: filled_polygon(ring.clone()),
                holes: Vec::new(),
            });
        }
    }
    for (i, ring) in rings.iter().enumerate() {
        if depth[i] % 2 == 1 {
            let p_idx = parent[i]
                .and_then(|p| outer_idx_map.get(&p).copied())
                .ok_or_else(|| {
                    FormatError::fallback(
                        FallbackReason::ComplexEdgeCutsOutline,
                        "Edge.Cuts nested island outline requires Python/pcbnew export",
                    )
                })?;
            polygons[p_idx].holes.push(ring.clone());
        }
    }
    if polygons.is_empty() {
        return Err(FormatError::unsupported(
            "board outline is missing, open, or invalid",
        ));
    }
    Ok((
        Bounds {
            min: [min_x, min_y],
            max: [max_x, max_y],
        },
        Some(BoardOutline {
            polygons,
            curves: Vec::new(),
        }),
    ))
}

// KiCad assigns consecutive positive net IDs in declaration order.
// A legacy file can use different numbers for those same nets.
struct NetTable {
    file_codes: Option<HashMap<u32, u32>>,
    by_code: BTreeMap<u32, String>,
    by_name: HashMap<String, u32>,
    next_code: u32,
}

impl NetTable {
    fn new(root: &SexprNode<'_>) -> Result<Self, FormatError> {
        let mut by_code = BTreeMap::from([(0, String::new())]);
        let mut by_name = HashMap::new();
        let mut file_codes = None;
        let mut next_code = 1u32;

        for net_node in root.find_children("net") {
            let [number, name] = net_node.children() else {
                return Err(FormatError::invalid("invalid net declaration"));
            };
            let file_code = number
                .as_str()
                .and_then(|s| s.parse::<u32>().ok())
                .ok_or_else(|| FormatError::invalid("invalid declared net code"))?;
            let name = name
                .as_str()
                .ok_or_else(|| FormatError::invalid("invalid declared net name"))?;
            let codes = file_codes.get_or_insert_with(HashMap::new);
            if file_code == 0 && name.is_empty() {
                continue;
            }
            if file_code == 0
                || name.is_empty()
                || codes.insert(file_code, next_code).is_some()
                || by_name.insert(name.to_owned(), next_code).is_some()
            {
                return Err(FormatError::invalid("ambiguous legacy net declaration"));
            }
            by_code.insert(next_code, name.to_owned());
            next_code = next_code
                .checked_add(1)
                .ok_or_else(|| FormatError::invalid("too many declared nets"))?;
        }

        Ok(Self {
            file_codes,
            by_code,
            by_name,
            next_code,
        })
    }

    fn declared_id(codes: &HashMap<u32, u32>, file_code: u32) -> Result<u32, FormatError> {
        if file_code == 0 {
            return Ok(0);
        }
        codes
            .get(&file_code)
            .copied()
            .ok_or_else(|| FormatError::invalid(format!("undeclared legacy net code {file_code}")))
    }

    fn resolve_net_node(&mut self, parent: &SexprNode<'_>) -> Result<u32, FormatError> {
        let Some(net_node) = parent.find_child("net") else {
            return Ok(0);
        };
        let ch = net_node.children();
        if ch.is_empty() {
            return Ok(0);
        }
        if ch.len() == 1 {
            let tok = ch[0].as_str().unwrap_or("");
            // Only a bare number is a file code. A quoted number is a net name.
            if let Some(codes) = &self.file_codes {
                if ch[0].is_atom(tok) {
                    if let Ok(code) = tok.parse::<u32>() {
                        return Self::declared_id(codes, code);
                    }
                }
            }
            if tok.is_empty() {
                return Ok(0);
            }
            if let Some(&code) = self.by_name.get(tok) {
                return Ok(code);
            }
            let code = self.next_code;
            self.next_code += 1;
            self.by_code.insert(code, tok.to_owned());
            self.by_name.insert(tok.to_owned(), code);
            Ok(code)
        } else {
            let code_str = ch[0].as_str().unwrap_or("0");
            let code = code_str
                .parse::<u32>()
                .map_err(|_| FormatError::invalid(format!("invalid net code: {code_str:?}")))?;
            let name = ch[1].as_str().unwrap_or("");
            if let Some(codes) = &self.file_codes {
                let id = Self::declared_id(codes, code)?;
                if self.by_code[&id] != name {
                    return Err(FormatError::invalid(
                        "legacy pad net code and name disagree",
                    ));
                }
                return Ok(id);
            }
            if code == 0 {
                return Ok(0);
            }
            self.by_code.entry(code).or_insert_with(|| name.to_owned());
            if !name.is_empty() {
                self.by_name.entry(name.to_owned()).or_insert(code);
            }
            Ok(code)
        }
    }
}

fn expand_pad_layer_tokens<'a>(tokens: &[&'a str], cu_layers: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |name: String| {
        if seen.insert(name.clone()) {
            out.push(name);
        }
    };
    for &tok in tokens {
        match tok {
            "*.Cu" => {
                for l in cu_layers {
                    push(l.clone());
                }
            }
            "F&B.Cu" => {
                if cu_layers.iter().any(|l| l == "F.Cu") {
                    push("F.Cu".to_owned());
                }
                if cu_layers.iter().any(|l| l == "B.Cu") {
                    push("B.Cu".to_owned());
                }
            }
            "*.Mask" => {
                push("F.Mask".to_owned());
                push("B.Mask".to_owned());
            }
            "*.Paste" => {
                push("F.Paste".to_owned());
                push("B.Paste".to_owned());
            }
            "*.SilkS" | "*.Silkscreen" => {
                push("F.SilkS".to_owned());
                push("B.SilkS".to_owned());
            }
            "F.Silkscreen" => push("F.SilkS".to_owned()),
            "B.Silkscreen" => push("B.SilkS".to_owned()),
            other => push(other.to_owned()),
        }
    }
    out
}

fn parse_zone_connection_code(code: &str) -> Result<PadZoneConnection, FormatError> {
    match code {
        "0" => Ok(PadZoneConnection::None),
        "1" => Ok(PadZoneConnection::Thermal),
        "2" => Ok(PadZoneConnection::Solid),
        "3" => Ok(PadZoneConnection::ThtThermal),
        _ => Err(FormatError::unsupported(format!(
            "unsupported zone pad connection mode: {code}"
        ))),
    }
}

fn parse_pad_drill(
    pad_node: &SexprNode<'_>,
    pad_at: Point,
    pad_mdeg: i64,
) -> Result<(Option<DrillShape>, Point), FormatError> {
    let Some(drill_node) = pad_node.find_child("drill") else {
        return Ok((None, [0, 0]));
    };
    let mut offset = [0i64, 0i64];
    let mut oval = false;
    let mut dims: Vec<i64> = Vec::new();
    for ch in drill_node.children() {
        if ch.head() == Some("offset") {
            let oc = ch.children();
            if oc.len() != 2 {
                return Err(FormatError::invalid(
                    "drill offset requires two coordinates",
                ));
            }
            offset = [
                parse_mm_to_nm(oc[0].as_str().unwrap_or(""), true)?,
                parse_mm_to_nm(oc[1].as_str().unwrap_or(""), true)?,
            ];
            continue;
        }
        if let Some(s) = ch.as_str() {
            if s == "oval" {
                oval = true;
            } else {
                dims.push(parse_mm_to_nm(s, true)?);
            }
        }
    }
    if dims.is_empty() {
        // KiCad also writes the copper offset of undrilled SMD pads
        // inside (drill ...). Keep the anchor at the original position.
        return Ok((None, offset));
    }
    let dx = dims[0];
    let dy = dims.get(1).copied().unwrap_or(dx);
    if dx <= 0 || dy <= 0 {
        return Err(FormatError::invalid(
            "pad drill dimensions must be positive",
        ));
    }
    let shape = if !oval && dx == dy {
        DrillShape::Circle { diameter_nm: dx }
    } else if oval || dx != dy {
        if dx == dy {
            DrillShape::Circle { diameter_nm: dx }
        } else {
            let minor = dx.min(dy);
            let half_span = (dx.max(dy) - minor) / 2;
            let (p0, p1) = if dx >= dy {
                ([-half_span, 0], [half_span, 0])
            } else {
                ([0, -half_span], [0, half_span])
            };
            DrillShape::Capsule {
                start_nm: transform_pt(p0, pad_at, pad_mdeg),
                end_nm: transform_pt(p1, pad_at, pad_mdeg),
                width_nm: minor,
            }
        }
    } else {
        DrillShape::Circle { diameter_nm: dx }
    };
    Ok((Some(shape), offset))
}

fn build_rect_or_box_exact(
    center_2x: [i128; 2],
    half_size_2x: [i128; 2],
    radius_2x: i128,
    pad_at: Point,
    mdeg: i64,
) -> Result<Shape, FormatError> {
    let norm = mdeg.rem_euclid(180_000);
    let is_ortho = norm == 0 || norm == 90_000;
    if is_ortho {
        let (w2, h2) = if norm == 90_000 {
            (half_size_2x[1], half_size_2x[0])
        } else {
            (half_size_2x[0], half_size_2x[1])
        };
        if w2 == h2 && radius_2x == w2 && radius_2x % 2 == 0 {
            let r = (radius_2x / 2) as i64;
            if center_2x == [i128::from(pad_at[0]) * 2, i128::from(pad_at[1]) * 2] {
                return Ok(Shape::Circle { radius_nm: r });
            }
        }
        if center_2x == [i128::from(pad_at[0]) * 2, i128::from(pad_at[1]) * 2]
            && w2 % 2 == 0
            && h2 % 2 == 0
            && radius_2x % 2 == 0
        {
            let half = [(w2 / 2) as i64, (h2 / 2) as i64];
            if radius_2x == 0 {
                return Ok(Shape::Rect { half_size_nm: half });
            }
            return Ok(Shape::RoundRect {
                half_size_nm: half,
                radius_nm: (radius_2x / 2) as i64,
            });
        }
        return Ok(Shape::BoxExact {
            center_2x: [center_2x[0] as i64, center_2x[1] as i64],
            half_size_2x: [w2 as i64, h2 as i64],
            radius_2x: radius_2x as i64,
        });
    }

    // Non-orthogonal rotation: build inset corners around center_2x/2 rotated by mdeg.
    let cx = center_2x[0] as f64 / 2.0;
    let cy = center_2x[1] as f64 / 2.0;
    let ihx = (half_size_2x[0] - radius_2x) as f64 / 2.0;
    let ihy = (half_size_2x[1] - radius_2x) as f64 / 2.0;
    let r = (radius_2x / 2) as i64;
    if ihx == 0.0 && ihy == 0.0 {
        if r <= 0 {
            return Err(FormatError::unsupported(
                "degenerate zero-radius pad polygon",
            ));
        }
        let c = [cx.round() as i64, cy.round() as i64];
        if c == pad_at {
            return Ok(Shape::Circle { radius_nm: r });
        }
        return Ok(Shape::BoxExact {
            center_2x: [2 * c[0], 2 * c[1]],
            half_size_2x: [2 * r, 2 * r],
            radius_2x: 2 * r,
        });
    }
    let rad = (mdeg.rem_euclid(360_000) as f64) * std::f64::consts::PI / 180_000.0;
    let (s, c) = rad.sin_cos();
    let rot = |lx: f64, ly: f64| -> Point {
        [
            (cx + lx * c + ly * s).round() as i64,
            (cy - lx * s + ly * c).round() as i64,
        ]
    };
    let raw_pts = [
        rot(-ihx, -ihy),
        rot(ihx, -ihy),
        rot(ihx, ihy),
        rot(-ihx, ihy),
    ];
    let pts = simplify_ring(&raw_pts);
    if pts.len() == 1 {
        if r <= 0 {
            return Err(FormatError::unsupported(
                "degenerate zero-radius pad polygon",
            ));
        }
        if pts[0] == pad_at {
            return Ok(Shape::Circle { radius_nm: r });
        }
        return Ok(Shape::BoxExact {
            center_2x: [2 * pts[0][0], 2 * pts[0][1]],
            half_size_2x: [2 * r, 2 * r],
            radius_2x: 2 * r,
        });
    }
    if pts.len() == 2 {
        if r <= 0 {
            return Err(FormatError::unsupported(
                "degenerate zero-width pad segment",
            ));
        }
        return Ok(Shape::Capsule {
            start_nm: pts[0],
            end_nm: pts[1],
            width_nm: 2 * r,
        });
    }
    let (oriented, ok) = orient_ccw_convex(&pts);
    if ok {
        return Ok(Shape::ConvexPolygon {
            vertices: oriented,
            radius_nm: r,
        });
    }
    if r > 0 && pts.len() >= 3 {
        let mut best = (pts[0], pts[1]);
        let mut best_d2: i128 = -1;
        for i in 0..pts.len() {
            for j in (i + 1)..pts.len() {
                let dx = i128::from(pts[i][0] - pts[j][0]);
                let dy = i128::from(pts[i][1] - pts[j][1]);
                let d2 = dx * dx + dy * dy;
                if d2 > best_d2 {
                    best_d2 = d2;
                    best = (pts[i], pts[j]);
                }
            }
        }
        return Ok(Shape::Capsule {
            start_nm: best.0,
            end_nm: best.1,
            width_nm: 2 * r,
        });
    }
    Err(FormatError::unsupported(
        "non-convex pad polygon is not supported",
    ))
}

fn parse_pad_shape_node(
    pad_node: &SexprNode<'_>,
    attrib: &str,
    pad_kind: &str,
    size: Point,
    offset: Point,
    pad_at: Point,
    pad_mdeg: i64,
    cu_layers: &[String],
    has_zones_on_layer: bool,
    fp_ref: &str,
    pad_num: &str,
) -> Result<Shape, FormatError> {
    let shift_center_2x = || -> [i128; 2] {
        let shifted = if offset == [0, 0] {
            pad_at
        } else {
            transform_pt(offset, pad_at, pad_mdeg)
        };
        [i128::from(shifted[0]) * 2, i128::from(shifted[1]) * 2]
    };

    match pad_kind {
        "custom" => {
            let label = format!("custom pad {fp_ref}.{pad_num}");
            if attrib == "thru_hole" {
                return Err(FormatError::fallback(
                    FallbackReason::UnsupportedNativeFeature,
                    format!("{label}: plated custom pads require KiCad's effective copper on every layer"),
                ));
            }
            if !matches!(attrib, "smd" | "connect") {
                return Err(FormatError::unsupported(format!(
                    "{label}: only single-sided surface custom pads are represented"
                )));
            }
            if cu_layers.len() != 1 {
                return Err(FormatError::unsupported(format!(
                    "{label}: only single-sided surface custom pads are represented"
                )));
            }
            let raw_layers: Vec<&str> = pad_node
                .find_child("layers")
                .map(|n| n.children().iter().filter_map(|c| c.as_str()).collect())
                .unwrap_or_default();
            let expanded = expand_pad_layer_tokens(&raw_layers, cu_layers);
            let req_mask = if cu_layers[0] == "F.Cu" {
                "F.Mask"
            } else {
                "B.Mask"
            };
            if !expanded.iter().any(|l| l == req_mask) {
                return Err(FormatError::unsupported(format!(
                    "{label}: a solder-mask opening on the copper face is required"
                )));
            }
            let mut anchor_circle = false;
            let mut clearance_outline = false;
            if let Some(opts) = pad_node.find_child("options") {
                if let Some(a) = opts.find_child("anchor") {
                    match a.children().first().and_then(|c| c.as_str()) {
                        Some("circle") => anchor_circle = true,
                        Some("rect") | None => {}
                        Some(other) => {
                            return Err(FormatError::unsupported(format!(
                                "{label}: unsupported custom pad anchor {other}"
                            )));
                        }
                    }
                }
                if let Some(cl) = opts.find_child("clearance") {
                    if cl.children().first().and_then(|c| c.as_str()) == Some("outline") {
                        clearance_outline = true;
                    }
                }
            }
            if !clearance_outline && has_zones_on_layer {
                return Err(FormatError::unsupported(format!(
                    "{label}: convex-hull zone clearance for compound copper is not represented"
                )));
            }
            let c2 = shift_center_2x();
            let anchor_shape = if anchor_circle {
                if size[0] != size[1] {
                    return Err(FormatError::unsupported(
                        "circular pad anchor requires equal dimensions",
                    ));
                }
                if offset == [0, 0] && size[0] % 2 == 0 {
                    Shape::Circle {
                        radius_nm: size[0] / 2,
                    }
                } else {
                    Shape::BoxExact {
                        center_2x: [c2[0] as i64, c2[1] as i64],
                        half_size_2x: [size[0], size[1]],
                        radius_2x: size[0],
                    }
                }
            } else {
                let norm = pad_mdeg.rem_euclid(180_000);
                if norm == 0 || norm == 90_000 {
                    let (w, h) = if norm == 90_000 {
                        (size[1], size[0])
                    } else {
                        (size[0], size[1])
                    };
                    Shape::BoxExact {
                        center_2x: [c2[0] as i64, c2[1] as i64],
                        half_size_2x: [w, h],
                        radius_2x: 0,
                    }
                } else {
                    build_rect_or_box_exact(
                        c2,
                        [i128::from(size[0]), i128::from(size[1])],
                        0,
                        pad_at,
                        pad_mdeg,
                    )?
                }
            };
            let mut shapes = vec![anchor_shape.clone()];
            let mut prim_polys: Vec<Option<Vec<Point>>> = vec![None];
            if let Some(prims) = pad_node.find_child("primitives") {
                for prim in prims.children() {
                    let pt = prim.head().unwrap_or("");
                    if shapes.len() >= 16 {
                        return Err(FormatError::unsupported(format!(
                            "{label}: a union of more than 16 copper shapes is not represented"
                        )));
                    }
                    match pt {
                        "gr_circle" => {
                            let center_local = prim
                                .find_child("center")
                                .ok_or_else(|| FormatError::invalid("gr_circle missing center"))
                                .and_then(parse_xy_pair)?;
                            let end_local = prim
                                .find_child("end")
                                .ok_or_else(|| FormatError::invalid("gr_circle missing end"))
                                .and_then(parse_xy_pair)?;
                            let dx = i128::from(end_local[0] - center_local[0]);
                            let dy = i128::from(end_local[1] - center_local[1]);
                            let r = ((dx * dx + dy * dy) as f64).sqrt().round() as i64;
                            let c_world = transform_pt(center_local, pad_at, pad_mdeg);
                            let sh = if c_world == pad_at {
                                Shape::Circle { radius_nm: r }
                            } else {
                                Shape::BoxExact {
                                    center_2x: [2 * c_world[0], 2 * c_world[1]],
                                    half_size_2x: [2 * r, 2 * r],
                                    radius_2x: 2 * r,
                                }
                            };
                            shapes.push(sh);
                            prim_polys.push(None);
                        }
                        "gr_line" => {
                            let a_loc = prim
                                .find_child("start")
                                .ok_or_else(|| FormatError::invalid("gr_line missing start"))
                                .and_then(parse_xy_pair)?;
                            let b_loc = prim
                                .find_child("end")
                                .ok_or_else(|| FormatError::invalid("gr_line missing end"))
                                .and_then(parse_xy_pair)?;
                            let w_str = prim
                                .find_child("width")
                                .and_then(|n| n.children().first())
                                .and_then(|n| n.as_str())
                                .ok_or_else(|| FormatError::invalid("gr_line missing width"))?;
                            let w = parse_mm_to_nm(w_str, false)?;
                            if w <= 0 || w % 2 != 0 {
                                return Err(FormatError::unsupported(format!(
                                    "{label}: custom copper line needs a positive even width in nanometres"
                                )));
                            }
                            let a = transform_pt(a_loc, pad_at, pad_mdeg);
                            let b = transform_pt(b_loc, pad_at, pad_mdeg);
                            let sh = if a == b && a == pad_at {
                                Shape::Circle { radius_nm: w / 2 }
                            } else {
                                Shape::Capsule {
                                    start_nm: a,
                                    end_nm: b,
                                    width_nm: w,
                                }
                            };
                            shapes.push(sh);
                            prim_polys.push(None);
                        }
                        "gr_rect" => {
                            let a_loc = prim
                                .find_child("start")
                                .ok_or_else(|| FormatError::invalid("gr_rect missing start"))
                                .and_then(parse_xy_pair)?;
                            let b_loc = prim
                                .find_child("end")
                                .ok_or_else(|| FormatError::invalid("gr_rect missing end"))
                                .and_then(parse_xy_pair)?;
                            let raw_corners = [
                                transform_pt(a_loc, pad_at, pad_mdeg),
                                transform_pt([b_loc[0], a_loc[1]], pad_at, pad_mdeg),
                                transform_pt(b_loc, pad_at, pad_mdeg),
                                transform_pt([a_loc[0], b_loc[1]], pad_at, pad_mdeg),
                            ];
                            let (verts, ok) = orient_ccw_convex(&raw_corners);
                            if !ok {
                                return Err(FormatError::unsupported(format!(
                                    "{label}: degenerate custom rect primitive"
                                )));
                            }
                            let sh = if pad_mdeg.rem_euclid(90_000) == 0 {
                                let lx = i128::from(a_loc[0]) + i128::from(b_loc[0]);
                                let ly = i128::from(a_loc[1]) + i128::from(b_loc[1]);
                                let wx = i128::from((b_loc[0] - a_loc[0]).abs());
                                let hy = i128::from((b_loc[1] - a_loc[1]).abs());
                                let norm = pad_mdeg.rem_euclid(360_000);
                                let (c2x, c2y) = match norm {
                                    0 => (
                                        i128::from(pad_at[0]) * 2 + lx,
                                        i128::from(pad_at[1]) * 2 + ly,
                                    ),
                                    90_000 => (
                                        i128::from(pad_at[0]) * 2 + ly,
                                        i128::from(pad_at[1]) * 2 - lx,
                                    ),
                                    180_000 => (
                                        i128::from(pad_at[0]) * 2 - lx,
                                        i128::from(pad_at[1]) * 2 - ly,
                                    ),
                                    _ => (
                                        i128::from(pad_at[0]) * 2 - ly,
                                        i128::from(pad_at[1]) * 2 + lx,
                                    ),
                                };
                                let (sx, sy) = if norm == 90_000 || norm == 270_000 {
                                    (hy, wx)
                                } else {
                                    (wx, hy)
                                };
                                Shape::BoxExact {
                                    center_2x: [c2x as i64, c2y as i64],
                                    half_size_2x: [sx as i64, sy as i64],
                                    radius_2x: 0,
                                }
                            } else {
                                Shape::ConvexPolygon {
                                    vertices: verts.clone(),
                                    radius_nm: 0,
                                }
                            };
                            shapes.push(sh);
                            prim_polys.push(Some(verts));
                        }
                        "gr_poly" => {
                            let pts_node = prim
                                .find_child("pts")
                                .ok_or_else(|| FormatError::invalid("gr_poly missing pts"))?;
                            let mut world_pts = Vec::new();
                            for xy in pts_node.find_children("xy") {
                                let lp = parse_xy_pair(xy)?;
                                world_pts.push(transform_pt(lp, pad_at, pad_mdeg));
                            }
                            let (verts, ok) = orient_ccw_convex(&world_pts);
                            let unique_len = verts.iter().collect::<BTreeSet<_>>().len();
                            if !ok || unique_len != verts.len() || verts.len() > 64 {
                                return Err(FormatError::unsupported(format!(
                                    "{label}: non-convex, degenerate, or oversized native copper polygon is not represented"
                                )));
                            }
                            let sh = Shape::ConvexPolygon {
                                vertices: verts.clone(),
                                radius_nm: 0,
                            };
                            shapes.push(sh);
                            prim_polys.push(Some(verts));
                        }
                        other => {
                            return Err(FormatError::unsupported(format!(
                                "{label}: native {other} primitive is not represented"
                            )));
                        }
                    }
                }
            }
            if shapes.len() == 1 {
                return Ok(shapes.pop().unwrap());
            }
            if shapes.len() == 2 {
                if let Some(verts) = prim_polys[1].as_ref() {
                    let contains = if anchor_circle {
                        let r = size[0] / 2;
                        let center = if offset == [0, 0] {
                            pad_at
                        } else {
                            transform_pt(offset, pad_at, pad_mdeg)
                        };
                        (0..verts.len()).all(|i| {
                            let a = verts[i];
                            let b = verts[(i + 1) % verts.len()];
                            let cr = cross_i128(a, b, center);
                            let l2 =
                                i128::from(b[0] - a[0]).pow(2) + i128::from(b[1] - a[1]).pow(2);
                            cr >= 0 && cr * cr >= i128::from(r) * i128::from(r) * l2
                        })
                    } else {
                        let hx = size[0] as f64 / 2.0;
                        let hy = size[1] as f64 / 2.0;
                        let rad = (pad_mdeg.rem_euclid(360_000) as f64) * std::f64::consts::PI
                            / 180_000.0;
                        let (s, c) = rad.sin_cos();
                        let ctr = if offset == [0, 0] {
                            pad_at
                        } else {
                            transform_pt(offset, pad_at, pad_mdeg)
                        };
                        let corners =
                            [(-hx, -hy), (hx, -hy), (hx, hy), (-hx, hy)].map(|(lx, ly)| {
                                [
                                    (ctr[0] as f64 + lx * c + ly * s).round() as i64,
                                    (ctr[1] as f64 - lx * s + ly * c).round() as i64,
                                ]
                            });
                        (0..verts.len()).all(|i| {
                            let a = verts[i];
                            let b = verts[(i + 1) % verts.len()];
                            corners.iter().all(|&pt| cross_i128(a, b, pt) >= 0)
                        })
                    };
                    if contains {
                        return Ok(Shape::ConvexPolygon {
                            vertices: verts.clone(),
                            radius_nm: 0,
                        });
                    }
                }
            }
            let pad_probe = Pad {
                id: "00000000-0000-0000-0000-000000000001".to_owned(),
                net: 1,
                at: pad_at,
                shape: Shape::Union {
                    shapes: shapes.clone(),
                },
                drill: None,
                layers: cu_layers.to_vec(),
                local_clearance_nm: None,
                zone_connection: PadZoneConnection::Inherited,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: pad_mdeg,
                footprint_ref: None,
                pad_number: None,
                fromto_id: None,
            };
            let work = crate::budget::WorkBudget::new(Limits::default());
            if !geometry::union_is_connected(&pad_probe, &work)
                .map_err(|f| FormatError::unsupported(f.reason))?
            {
                // An edge shared by two pieces can form one valid KiCad
                // outline without satisfying our positive overlap rule.
                // Let pcbnew distinguish that case from a split padstack.
                return Err(FormatError::fallback(
                    FallbackReason::UnsupportedNativeFeature,
                    format!(
                        "{label}: compound pad primitives need at least 1 nm of positive overlap"
                    ),
                ));
            }
            Ok(Shape::Union { shapes })
        }
        "chamfered_rect" => Err(FormatError::unsupported(
            "chamfered pads are not represented",
        )),
        "circle" => {
            if size[0] != size[1] {
                return Err(FormatError::unsupported(
                    "circular pads require equal dimensions",
                ));
            }
            let c2 = shift_center_2x();
            if offset == [0, 0] && size[0] % 2 == 0 {
                Ok(Shape::Circle {
                    radius_nm: size[0] / 2,
                })
            } else {
                Ok(Shape::BoxExact {
                    center_2x: [c2[0] as i64, c2[1] as i64],
                    half_size_2x: [size[0], size[0]],
                    radius_2x: size[0],
                })
            }
        }
        "rect" => build_rect_or_box_exact(
            shift_center_2x(),
            [i128::from(size[0]), i128::from(size[1])],
            0,
            pad_at,
            pad_mdeg,
        ),
        "roundrect" => {
            if pad_node.find_child("chamfer").is_some()
                || pad_node.find_child("chamfer_ratio").is_some()
            {
                return Err(FormatError::unsupported(
                    "chamfered pads are not represented",
                ));
            }
            let rratio_str = pad_node
                .find_child("roundrect_rratio")
                .and_then(|n| n.children().first())
                .and_then(|n| n.as_str())
                .unwrap_or("0.25");
            let rratio_scaled = parse_decimal_scaled_i128(rratio_str, 9)?;
            if !(0..=500_000_000).contains(&rratio_scaled) {
                return Err(FormatError::invalid(
                    "rounded pad radius ratio must be finite and between zero and one half",
                ));
            }
            let min_dim = i128::from(size[0].min(size[1]));
            let radius = (min_dim * rratio_scaled + 500_000_000) / 1_000_000_000;
            build_rect_or_box_exact(
                shift_center_2x(),
                [i128::from(size[0]), i128::from(size[1])],
                2 * radius,
                pad_at,
                pad_mdeg,
            )
        }
        "oval" => {
            let norm = pad_mdeg.rem_euclid(180_000);
            if offset == [0, 0]
                && (norm == 0 || norm == 90_000)
                && size[0] % 2 == 0
                && size[1] % 2 == 0
            {
                let mut half = [size[0] / 2, size[1] / 2];
                if norm == 90_000 {
                    half.reverse();
                }
                let radius = half[0].min(half[1]);
                return Ok(Shape::RoundRect {
                    half_size_nm: half,
                    radius_nm: radius,
                });
            }
            if size[0] == size[1] {
                let c2 = shift_center_2x();
                if offset == [0, 0] && size[0] % 2 == 0 {
                    return Ok(Shape::Circle {
                        radius_nm: size[0] / 2,
                    });
                }
                return Ok(Shape::BoxExact {
                    center_2x: [c2[0] as i64, c2[1] as i64],
                    half_size_2x: [size[0], size[0]],
                    radius_2x: size[0],
                });
            }
            let minor = size[0].min(size[1]);
            let major = size[0].max(size[1]);
            let half_span = i128::from(major - minor); // 2x of (major - minor)/2
            let (lx, ly) = if size[0] >= size[1] {
                (half_span, 0i128)
            } else {
                (0i128, half_span)
            };
            // Offset + half_span in 2x coordinates, then divide by 2 rounded.
            let ox2 = i128::from(offset[0]) * 2;
            let oy2 = i128::from(offset[1]) * 2;
            let rot_2x = |x2: i128, y2: i128| -> Point {
                let rad = (pad_mdeg.rem_euclid(360_000) as f64) * std::f64::consts::PI / 180_000.0;
                let (rx, ry) = match pad_mdeg.rem_euclid(360_000) {
                    0 => (x2 as f64 / 2.0, y2 as f64 / 2.0),
                    90_000 => (y2 as f64 / 2.0, -(x2 as f64) / 2.0),
                    180_000 => (-(x2 as f64) / 2.0, -(y2 as f64) / 2.0),
                    270_000 => (-(y2 as f64) / 2.0, x2 as f64 / 2.0),
                    _ => {
                        let (s, c) = rad.sin_cos();
                        (
                            ((x2 as f64) * c + (y2 as f64) * s) / 2.0,
                            (-(x2 as f64) * s + (y2 as f64) * c) / 2.0,
                        )
                    }
                };
                [pad_at[0] + rx.round() as i64, pad_at[1] + ry.round() as i64]
            };
            let a = rot_2x(ox2 - lx, oy2 - ly);
            let b = rot_2x(ox2 + lx, oy2 + ly);
            Ok(Shape::Capsule {
                start_nm: a,
                end_nm: b,
                width_nm: minor,
            })
        }
        "trapezoid" => {
            let (dx, dy) = if let Some(rd) = pad_node.find_child("rect_delta") {
                let pt = parse_xy_pair(rd)?;
                (i128::from(pt[0]), i128::from(pt[1]))
            } else {
                (0, 0)
            };
            let ox2 = i128::from(offset[0]) * 2;
            let oy2 = i128::from(offset[1]) * 2;
            let sx = i128::from(size[0]);
            let sy = i128::from(size[1]);
            let raw_2x = [
                (ox2 - sx + dy, oy2 - sy - dx),
                (ox2 + sx - dy, oy2 - sy + dx),
                (ox2 + sx + dy, oy2 + sy - dx),
                (ox2 - sx - dy, oy2 + sy + dx),
            ];
            let rot_pt = |x2: i128, y2: i128| -> Point {
                let rad = (pad_mdeg.rem_euclid(360_000) as f64) * std::f64::consts::PI / 180_000.0;
                let (s, c) = rad.sin_cos();
                let rx = ((x2 as f64) * c + (y2 as f64) * s) / 2.0;
                let ry = (-(x2 as f64) * s + (y2 as f64) * c) / 2.0;
                [pad_at[0] + rx.round() as i64, pad_at[1] + ry.round() as i64]
            };
            let world_pts: Vec<Point> = raw_2x.iter().map(|&(x2, y2)| rot_pt(x2, y2)).collect();
            let (verts, ok) = orient_ccw_convex(&world_pts);
            if !ok {
                return Err(FormatError::unsupported(
                    "non-convex trapezoid pad polygon is not supported",
                ));
            }
            Ok(Shape::ConvexPolygon {
                vertices: verts,
                radius_nm: 0,
            })
        }
        _ => Err(FormatError::unsupported(
            "only circular, rectangular, oval, rounded-rectangle and trapezoid pads are supported",
        )),
    }
}
fn parse_graphic_width(node: &SexprNode<'_>) -> Result<i64, FormatError> {
    if let Some(stroke) = node.find_child("stroke") {
        if let Some(w) = stroke
            .find_child("width")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
        {
            return parse_mm_to_nm(w, false);
        }
    }
    if let Some(w) = node
        .find_child("width")
        .and_then(|n| n.children().first())
        .and_then(|n| n.as_str())
    {
        return parse_mm_to_nm(w, false);
    }
    Ok(0)
}

fn parse_graphic_filled(node: &SexprNode<'_>) -> Result<bool, FormatError> {
    let Some(fill) = node.find_child("fill") else {
        return Ok(false);
    };
    let val = fill
        .children()
        .first()
        .and_then(|n| n.as_str())
        .unwrap_or("");
    match val {
        "yes" | "solid" => Ok(true),
        "no" | "none" | "" => Ok(false),
        "hatch" => Err(FormatError::unsupported(
            "hatched fill graphics are not represented",
        )),
        _ => Ok(false),
    }
}

fn parse_graphic_shape(
    node: &SexprNode<'_>,
    fp_origin: Option<(Point, i64)>,
    context_label: &str,
) -> Result<Vec<(String, GraphicShape)>, FormatError> {
    let tag = node.head().unwrap_or("");
    if node.find_child("solder_mask_margin").is_some() {
        return Err(FormatError::unsupported(format!(
            "{context_label} solder-mask margins are not represented"
        )));
    }
    let xform = |pt: Point| -> Point {
        if let Some((orig, mdeg)) = fp_origin {
            transform_pt(pt, orig, mdeg)
        } else {
            pt
        }
    };
    let base_id = parse_uuid_node(node).unwrap_or_else(|| {
        uuid_v5(
            &UUID_NAMESPACE_URL,
            format!(
                "kicad-route/graphic/{context_label}/{tag}/{}",
                node.span.start
            )
            .as_bytes(),
        )
    });
    let width_nm = parse_graphic_width(node)?;
    if width_nm < 0 {
        return Err(FormatError::unsupported(format!(
            "{context_label} negative-width graphic is not represented"
        )));
    }
    let filled = parse_graphic_filled(node)?;

    match tag {
        "gr_line" | "fp_line" => {
            let a = xform(parse_xy_pair(
                node.find_child("start")
                    .ok_or_else(|| FormatError::invalid("line missing start"))?,
            )?);
            let b = xform(parse_xy_pair(
                node.find_child("end")
                    .ok_or_else(|| FormatError::invalid("line missing end"))?,
            )?);
            if a == b {
                return Ok(Vec::new());
            }
            Ok(vec![(
                base_id,
                GraphicShape::Segment {
                    start: a,
                    end: b,
                    width_nm,
                },
            )])
        }
        "gr_arc" | "fp_arc" => {
            let start = xform(parse_xy_pair(
                node.find_child("start")
                    .ok_or_else(|| FormatError::invalid("arc missing start"))?,
            )?);
            let mid = xform(parse_xy_pair(
                node.find_child("mid")
                    .ok_or_else(|| FormatError::invalid("arc missing mid"))?,
            )?);
            let end = xform(parse_xy_pair(
                node.find_child("end")
                    .ok_or_else(|| FormatError::invalid("arc missing end"))?,
            )?);
            check_arc_points(start, mid, end, "arc graphic")?;
            Ok(vec![(
                base_id,
                GraphicShape::Arc {
                    start,
                    mid,
                    end,
                    width_nm,
                },
            )])
        }
        "gr_circle" | "fp_circle" => {
            let center = xform(parse_xy_pair(
                node.find_child("center")
                    .ok_or_else(|| FormatError::invalid("circle missing center"))?,
            )?);
            let end = xform(parse_xy_pair(
                node.find_child("end")
                    .ok_or_else(|| FormatError::invalid("circle missing end"))?,
            )?);
            let dx = i128::from(end[0] - center[0]);
            let dy = i128::from(end[1] - center[1]);
            let radius_nm = ((dx * dx + dy * dy) as f64).sqrt().round() as i64;
            if radius_nm <= 0 || center == end {
                return Err(FormatError::unsupported(
                    "degenerate circle graphic is not represented",
                ));
            }
            Ok(vec![(
                base_id,
                GraphicShape::Circle {
                    center,
                    radius_nm,
                    width_nm,
                    filled,
                },
            )])
        }
        "gr_rect" | "fp_rect" => {
            let a = parse_xy_pair(
                node.find_child("start")
                    .ok_or_else(|| FormatError::invalid("rect missing start"))?,
            )?;
            let b = parse_xy_pair(
                node.find_child("end")
                    .ok_or_else(|| FormatError::invalid("rect missing end"))?,
            )?;
            let mut corners =
                simplify_ring(&[xform(a), xform([b[0], a[1]]), xform(b), xform([a[0], b[1]])]);
            if corners.len() < 3 || is_collinear_ring(&corners, true) {
                return Err(FormatError::unsupported(
                    "degenerate rectangle graphic is not represented",
                ));
            }
            orient_outer_ring(&mut corners);
            // Board rectangles are normalized by KiCad on load. Footprint
            // drawings use their own transformed frame.
            if fp_origin.is_none() {
                let first = (0..corners.len())
                    .min_by_key(|&i| (corners[i][1], corners[i][0]))
                    .unwrap();
                corners.rotate_left(first);
            } else {
                corners = start_at_lower_right(corners);
            }
            Ok(vec![(
                base_id,
                GraphicShape::Polygon {
                    outer: corners,
                    holes: Vec::new(),
                    width_nm,
                    filled,
                },
            )])
        }
        "gr_poly" | "fp_poly" => {
            let pts_node = node
                .find_child("pts")
                .ok_or_else(|| FormatError::invalid("polygon graphic missing pts"))?;
            if pts_node.find_child("arc").is_some() {
                return Err(FormatError::unsupported(format!(
                    "{context_label} curved arc polygon graphics are not represented"
                )));
            }
            let mut pts = Vec::new();
            for xy in pts_node.find_children("xy") {
                pts.push(xform(parse_xy_pair(xy)?));
            }
            let outer = simplify_ring(&pts);
            if outer.len() < 3 || is_collinear_ring(&outer, filled) {
                return Err(FormatError::unsupported(
                    "degenerate polygon graphic is not represented",
                ));
            }
            let (outer, holes) = if filled {
                fractured::graphic_rings(outer)?
            } else {
                (outer, Vec::new())
            };
            Ok(vec![(
                base_id,
                GraphicShape::Polygon {
                    outer,
                    holes,
                    width_nm,
                    filled,
                },
            )])
        }
        "gr_curve" | "gr_bezier" | "fp_curve" | "fp_bezier" => Err(FormatError::unsupported(
            format!("{context_label} Bezier curves are not represented"),
        )),
        _ => Err(FormatError::unsupported("unsupported native graphic shape")),
    }
}

fn ring_area2(points: &[Point]) -> i128 {
    points
        .iter()
        .zip(points.iter().cycle().skip(1))
        .map(|(a, b)| i128::from(a[0]) * i128::from(b[1]) - i128::from(b[0]) * i128::from(a[1]))
        .sum()
}

fn orient_outer_ring(points: &mut [Point]) {
    if ring_area2(points) < 0 {
        points.reverse();
    }
}

fn filled_polygon(mut points: Vec<Point>) -> Vec<Point> {
    orient_outer_ring(&mut points);
    // The final scan line closes the leftmost horizontal span last.
    // If there is no span, the last point is the rightmost peak.
    let n = points.len();
    if let Some((peak, point)) = points
        .iter()
        .enumerate()
        .min_by_key(|(_, p)| (p[1], std::cmp::Reverse(p[0])))
    {
        let last = (0..n)
            .filter(|&i| {
                points[i][1] == point[1]
                    && points[(i + n - 1) % n][1] == point[1]
                    && points[(i + 1) % n][1] != point[1]
            })
            .min_by_key(|&i| points[i][0])
            .unwrap_or(peak);
        points.rotate_left((last + 1) % n);
    }
    points
}

fn start_at_lower_right(mut points: Vec<Point>) -> Vec<Point> {
    if let Some((index, _)) = points.iter().enumerate().max_by_key(|(_, p)| (p[1], p[0])) {
        points.rotate_left(index);
    }
    points
}
fn parse_pts_ring(pts_node: &SexprNode<'_>, label: &str) -> Result<Vec<Point>, FormatError> {
    if pts_node.find_child("arc").is_some() {
        return Err(FormatError::unsupported(format!(
            "{label} curved arc outlines are not represented"
        )));
    }
    let mut pts = Vec::new();
    for xy in pts_node.find_children("xy") {
        pts.push(parse_xy_pair(xy)?);
    }
    let ring = simplify_ring(&pts);
    if ring.len() < 3 || is_collinear_ring(&ring, true) {
        return Err(FormatError::unsupported(format!(
            "{label} outline polygon is degenerate"
        )));
    }
    Ok(ring)
}

fn expand_zone_layers(
    node: &SexprNode<'_>,
    cu_layers: &[String],
    cu_set: &HashSet<String>,
) -> Result<Vec<String>, FormatError> {
    let mut raw: Vec<&str> = Vec::new();
    if let Some(l) = node.find_child("layer") {
        if let Some(s) = l.children().first().and_then(|c| c.as_str()) {
            raw.push(s);
        }
    }
    if let Some(ls) = node.find_child("layers") {
        for c in ls.children() {
            if let Some(s) = c.as_str() {
                raw.push(s);
            }
        }
    }
    let mut expanded_set = HashSet::new();
    for tok in raw {
        match tok {
            "*.Cu" => {
                for l in cu_layers {
                    expanded_set.insert(l.clone());
                }
            }
            "F&B.Cu" => {
                for l in ["F.Cu", "B.Cu"] {
                    if cu_set.contains(l) {
                        expanded_set.insert(l.to_owned());
                    }
                }
            }
            other => {
                if is_copper_layer_name(other) {
                    if !cu_set.contains(other) {
                        return Err(FormatError::unsupported(
                            "zone or rule area references a disabled copper layer",
                        ));
                    }
                    expanded_set.insert(other.to_owned());
                }
            }
        }
    }
    let zlayers: Vec<String> = cu_layers
        .iter()
        .filter(|l| expanded_set.contains(*l))
        .cloned()
        .collect();
    Ok(zlayers)
}

fn parse_via_node(
    node: &SexprNode<'_>,
    cu_layers: &[String],
    board_tent_front: bool,
    board_tent_back: bool,
) -> Result<Via, FormatError> {
    let mut kind = ViaKind::Through;
    for ch in node.children() {
        if let Some(s) = ch.as_str() {
            match s {
                "blind" | "buried" => kind = ViaKind::BlindBuried,
                "micro" => kind = ViaKind::Micro,
                _ => {}
            }
        }
    }
    if node.find_child("solder_mask_margin").is_some() {
        return Err(FormatError::unsupported(
            "via solder-mask margins are not represented",
        ));
    }
    if let Some(tent) = node.find_child("tenting") {
        if tent.find_child("front").and_then(parse_yes_no_flag) == Some(false)
            || tent.find_child("back").and_then(parse_yes_no_flag) == Some(false)
        {
            return Err(FormatError::unsupported(
                "untented vias are not represented",
            ));
        }
    }
    let (at, _) = node
        .find_child("at")
        .ok_or_else(|| FormatError::invalid("via missing at"))
        .and_then(parse_at_node)?;
    let diam_str = node
        .find_child("size")
        .and_then(|n| n.children().first())
        .and_then(|n| n.as_str())
        .ok_or_else(|| FormatError::invalid("via missing size"))?;
    let drill_str = node
        .find_child("drill")
        .and_then(|n| n.children().first())
        .and_then(|n| n.as_str())
        .ok_or_else(|| FormatError::invalid("via missing drill"))?;
    let diameter_nm = parse_mm_to_nm(diam_str, false)?;
    let drill_nm = parse_mm_to_nm(drill_str, false)?;
    if diameter_nm <= 0 || drill_nm <= 0 || diameter_nm < drill_nm {
        return Err(FormatError::invalid(
            "via diameter and drill must be positive with diameter >= drill",
        ));
    }
    let layers_node = node
        .find_child("layers")
        .ok_or_else(|| FormatError::invalid("via missing layers"))?;
    let l_strs: Vec<&str> = layers_node
        .children()
        .iter()
        .filter_map(|c| c.as_str())
        .collect();
    if l_strs.len() != 2 {
        return Err(FormatError::invalid("via layers must name two layers"));
    }
    let i0 = cu_layers
        .iter()
        .position(|l| l == l_strs[0])
        .ok_or_else(|| FormatError::unsupported("via references a disabled copper layer"))?;
    let i1 = cu_layers
        .iter()
        .position(|l| l == l_strs[1])
        .ok_or_else(|| FormatError::unsupported("via references a disabled copper layer"))?;
    let (lo, hi) = (i0.min(i1), i0.max(i1));
    let span = &cu_layers[lo..=hi];
    if (span.iter().any(|l| l == "F.Cu") && !board_tent_front)
        || (span.iter().any(|l| l == "B.Cu") && !board_tent_back)
    {
        return Err(FormatError::unsupported(
            "untented vias are not represented",
        ));
    }
    let id = parse_uuid_node(node).ok_or_else(|| FormatError::invalid("via missing uuid"))?;
    let locked = is_locked_node(node);
    Ok(Via {
        id,
        net: 0, // filled by caller via NetTable
        at,
        diameter_nm,
        drill_nm,
        start_layer: cu_layers[lo].clone(),
        end_layer: cu_layers[hi].clone(),
        kind,
        locked,
    })
}

fn visit_shape(shape: &mut Shape, f1: &mut dyn FnMut(&mut Point), f2: &mut dyn FnMut(&mut Point)) {
    match shape {
        Shape::Union { shapes } => {
            for s in shapes {
                visit_shape(s, f1, f2);
            }
        }
        Shape::BoxExact { center_2x, .. } => f2(center_2x),
        Shape::Capsule {
            start_nm, end_nm, ..
        } => {
            f1(start_nm);
            f1(end_nm);
        }
        Shape::ConvexPolygon { vertices, .. } => {
            for pt in vertices {
                f1(pt);
            }
        }
        Shape::Circle { .. } | Shape::Rect { .. } | Shape::RoundRect { .. } => {}
    }
}
fn visit_graphic(shape: &mut GraphicShape, f1: &mut dyn FnMut(&mut Point)) {
    match shape {
        GraphicShape::Segment { start, end, .. } => {
            f1(start);
            f1(end);
        }
        GraphicShape::Arc {
            start, mid, end, ..
        } => {
            f1(start);
            f1(mid);
            f1(end);
        }
        GraphicShape::Circle { center, .. } => f1(center),
        GraphicShape::Polygon { outer, holes, .. } => {
            for pt in outer {
                f1(pt);
            }
            for h in holes {
                for pt in h {
                    f1(pt);
                }
            }
        }
    }
}

fn center_exported_coordinates_if_needed(input: &mut Input) -> Result<[i64; 2], FormatError> {
    struct Bounds2x {
        min_2x: [i128; 2],
        max_2x: [i128; 2],
        any: bool,
    }
    impl Bounds2x {
        fn accum_1x(&mut self, p: Point) {
            self.any = true;
            for k in 0..2 {
                let v2 = i128::from(p[k]) * 2;
                self.min_2x[k] = self.min_2x[k].min(v2);
                self.max_2x[k] = self.max_2x[k].max(v2);
            }
        }
        fn accum_2x(&mut self, p2: Point) {
            self.any = true;
            for k in 0..2 {
                let v2 = i128::from(p2[k]);
                self.min_2x[k] = self.min_2x[k].min(v2);
                self.max_2x[k] = self.max_2x[k].max(v2);
            }
        }
        fn accum_shape(&mut self, sh: &Shape) {
            match sh {
                Shape::Union { shapes } => {
                    for s in shapes {
                        self.accum_shape(s);
                    }
                }
                Shape::BoxExact { center_2x, .. } => self.accum_2x(*center_2x),
                Shape::Capsule {
                    start_nm, end_nm, ..
                } => {
                    self.accum_1x(*start_nm);
                    self.accum_1x(*end_nm);
                }
                Shape::ConvexPolygon { vertices, .. } => {
                    for &pt in vertices {
                        self.accum_1x(pt);
                    }
                }
                _ => {}
            }
        }
        fn accum_graphic(&mut self, sh: &GraphicShape) {
            match sh {
                GraphicShape::Segment { start, end, .. } => {
                    self.accum_1x(*start);
                    self.accum_1x(*end);
                }
                GraphicShape::Arc {
                    start, mid, end, ..
                } => {
                    self.accum_1x(*start);
                    self.accum_1x(*mid);
                    self.accum_1x(*end);
                }
                GraphicShape::Circle { center, .. } => self.accum_1x(*center),
                GraphicShape::Polygon { outer, holes, .. } => {
                    for &pt in outer {
                        self.accum_1x(pt);
                    }
                    for h in holes {
                        for &pt in h {
                            self.accum_1x(pt);
                        }
                    }
                }
            }
        }
    }
    let mut b2 = Bounds2x {
        min_2x: [i128::MAX, i128::MAX],
        max_2x: [i128::MIN, i128::MIN],
        any: false,
    };

    fn visit_drill(drill: &mut DrillShape, f1: &mut dyn FnMut(&mut Point)) {
        if let DrillShape::Capsule {
            start_nm, end_nm, ..
        } = drill
        {
            f1(start_nm);
            f1(end_nm);
        }
    }
    b2.accum_1x(input.bounds.min);
    b2.accum_1x(input.bounds.max);
    if let Some(outline) = &input.board_outline {
        for &curve in &outline.curves {
            match curve {
                OutlineCurve::Arc { start, mid, end } => {
                    b2.accum_1x(start);
                    b2.accum_1x(mid);
                    b2.accum_1x(end);
                }
                OutlineCurve::Circle { center, .. } => b2.accum_1x(center),
            }
        }
        for poly in &outline.polygons {
            for &p in &poly.outer {
                b2.accum_1x(p);
            }
            for h in &poly.holes {
                for &p in h {
                    b2.accum_1x(p);
                }
            }
        }
    }
    for h in &input.holes {
        b2.accum_1x(h.at);
        if let DrillShape::Capsule {
            start_nm, end_nm, ..
        } = h.shape
        {
            b2.accum_1x(start_nm);
            b2.accum_1x(end_nm);
        }
    }
    for p in &input.pads {
        b2.accum_1x(p.at);
        b2.accum_shape(&p.shape);
        if let Some(DrillShape::Capsule {
            start_nm, end_nm, ..
        }) = p.drill
        {
            b2.accum_1x(start_nm);
            b2.accum_1x(end_nm);
        }
    }
    for t in &input.tracks {
        b2.accum_1x(t.start);
        b2.accum_1x(t.end);
    }
    for v in &input.vias {
        b2.accum_1x(v.at);
    }
    for ra in &input.rule_areas {
        for &p in &ra.outer {
            b2.accum_1x(p);
        }
        for h in &ra.holes {
            for &p in h {
                b2.accum_1x(p);
            }
        }
        for ep in &ra.extra_polygons {
            for &p in &ep.outer {
                b2.accum_1x(p);
            }
            for h in &ep.holes {
                for &p in h {
                    b2.accum_1x(p);
                }
            }
        }
    }
    for z in &input.zones {
        for &p in &z.outer {
            b2.accum_1x(p);
        }
        for h in &z.holes {
            for &p in h {
                b2.accum_1x(p);
            }
        }
        for ep in &z.extra_polygons {
            for &p in &ep.outer {
                b2.accum_1x(p);
            }
            for h in &ep.holes {
                for &p in h {
                    b2.accum_1x(p);
                }
            }
        }
        for lf in &z.layer_fills {
            for poly in &lf.polygons {
                for &p in &poly.outer {
                    b2.accum_1x(p);
                }
                for h in &poly.holes {
                    for &p in h {
                        b2.accum_1x(p);
                    }
                }
            }
        }
    }
    for g in &input.graphics {
        b2.accum_graphic(&g.shape);
    }
    for ma in &input.mask_apertures {
        b2.accum_graphic(&ma.shape);
    }

    if !b2.any {
        return Ok([0, 0]);
    }
    let min_2x = b2.min_2x;
    let max_2x = b2.max_2x;
    let limit_2x = 2 * i128::from(ENGINE_MAX_NM);
    let mut shift = [0i64; 2];
    for k in 0..2 {
        let lo = min_2x[k];
        let hi = max_2x[k];
        if lo >= -limit_2x && hi <= limit_2x {
            shift[k] = 0;
        } else {
            let s_lo = (-limit_2x - lo).div_euclid(2)
                + if (-limit_2x - lo).rem_euclid(2) != 0 {
                    1
                } else {
                    0
                };
            let s_hi = (limit_2x - hi).div_euclid(2);
            if s_lo > s_hi {
                return Err(FormatError::unsupported(format!(
                    "board coordinates span more than {} nm on axis {k}",
                    2 * ENGINE_MAX_NM
                )));
            }
            shift[k] = (s_lo + s_hi).div_euclid(2) as i64;
        }
    }
    if shift == [0, 0] {
        return Ok(shift);
    }

    let mut shift_1x = |p: &mut Point| {
        p[0] += shift[0];
        p[1] += shift[1];
    };
    let mut shift_2x = |p2: &mut Point| {
        p2[0] += 2 * shift[0];
        p2[1] += 2 * shift[1];
    };

    shift_1x(&mut input.bounds.min);
    shift_1x(&mut input.bounds.max);
    if let Some(outline) = &mut input.board_outline {
        for curve in &mut outline.curves {
            match curve {
                OutlineCurve::Arc { start, mid, end } => {
                    shift_1x(start);
                    shift_1x(mid);
                    shift_1x(end);
                }
                OutlineCurve::Circle { center, .. } => shift_1x(center),
            }
        }
        for poly in &mut outline.polygons {
            for p in &mut poly.outer {
                shift_1x(p);
            }
            for h in &mut poly.holes {
                for p in h {
                    shift_1x(p);
                }
            }
        }
    }
    for h in &mut input.holes {
        shift_1x(&mut h.at);
        visit_drill(&mut h.shape, &mut shift_1x);
    }
    for p in &mut input.pads {
        shift_1x(&mut p.at);
        visit_shape(&mut p.shape, &mut shift_1x, &mut shift_2x);
        if let Some(d) = &mut p.drill {
            visit_drill(d, &mut shift_1x);
        }
    }
    for t in &mut input.tracks {
        shift_1x(&mut t.start);
        shift_1x(&mut t.end);
    }
    for v in &mut input.vias {
        shift_1x(&mut v.at);
    }
    for ra in &mut input.rule_areas {
        for p in &mut ra.outer {
            shift_1x(p);
        }
        for h in &mut ra.holes {
            for p in h {
                shift_1x(p);
            }
        }
        for ep in &mut ra.extra_polygons {
            for p in &mut ep.outer {
                shift_1x(p);
            }
            for h in &mut ep.holes {
                for p in h {
                    shift_1x(p);
                }
            }
        }
    }
    for z in &mut input.zones {
        for p in &mut z.outer {
            shift_1x(p);
        }
        for h in &mut z.holes {
            for p in h {
                shift_1x(p);
            }
        }
        for ep in &mut z.extra_polygons {
            for p in &mut ep.outer {
                shift_1x(p);
            }
            for h in &mut ep.holes {
                for p in h {
                    shift_1x(p);
                }
            }
        }
        for lf in &mut z.layer_fills {
            for poly in &mut lf.polygons {
                for p in &mut poly.outer {
                    shift_1x(p);
                }
                for h in &mut poly.holes {
                    for p in h {
                        shift_1x(p);
                    }
                }
            }
        }
    }
    for g in &mut input.graphics {
        visit_graphic(&mut g.shape, &mut shift_1x);
    }
    for ma in &mut input.mask_apertures {
        visit_graphic(&mut ma.shape, &mut shift_1x);
    }
    Ok(shift)
}
#[derive(Clone, Copy, Default)]
struct SetupMaskPresence {
    has_expansion: bool,
    has_min_width: bool,
    has_to_copper_clearance: bool,
}

fn parse_setup_settings(
    root: &SexprNode<'_>,
    layers: &LayerInfo,
) -> Result<(BoardDesignSettings, bool, bool, bool, SetupMaskPresence), FormatError> {
    let mut bds = BoardDesignSettings {
        min_track_width_nm: 200_000,
        min_clearance_nm: 0,
        min_edge_clearance_nm: 500_000,
        min_via_diameter_nm: 500_000,
        min_via_annular_width_nm: 100_000,
        min_through_hole_diameter_nm: 300_000,
        min_hole_clearance_nm: 250_000,
        min_hole_to_hole_nm: 250_000,
        min_microvia_diameter_nm: 200_000,
        min_microvia_drill_nm: 100_000,
        default_clearance_nm: 200_000,
        default_track_width_nm: 200_000,
        default_via_diameter_nm: 600_000,
        default_via_drill_nm: 300_000,
        default_microvia_diameter_nm: 300_000,
        default_microvia_drill_nm: 100_000,
        use_height_for_length_calcs: Some(true),
        board_thickness_nm: Some(1_600_000),
        outer_solder_mask_thickness_nm: Some(
            (if layers.has_f_mask { 10_000 } else { 0 })
                + (if layers.has_b_mask { 10_000 } else { 0 }),
        ),
        min_resolved_spokes: Some(2),
        max_error_nm: Some(5_000),
        layer_aliases: layers.aliases.clone(),
        ..Default::default()
    };

    let mut _legacy_teardrops = false;
    if let Some(general) = root.find_child("general") {
        if let Some(t) = general
            .find_child("thickness")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
        {
            bds.board_thickness_nm = Some(parse_mm_to_nm(t, false)?.max(0));
        }
        if let Some(lt) = general.find_child("legacy_teardrops") {
            _legacy_teardrops = parse_yes_no_flag(lt).unwrap_or(false);
        }
    }

    let mut tent_front = true;
    let mut tent_back = true;
    let mut allow_bridges_in_fp = false;
    let mut setup_mask = SetupMaskPresence::default();

    if let Some(setup) = root.find_child("setup") {
        if let Some(v) = setup
            .find_child("pad_to_mask_clearance")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
        {
            setup_mask.has_expansion = true;
            let nm = parse_mm_to_nm(v, false)?;
            if nm < 0 {
                return Err(FormatError::unsupported(
                    "negative solder-mask rules are not represented",
                ));
            }
            bds.solder_mask_expansion_nm = nm;
        }
        if let Some(v) = setup
            .find_child("solder_mask_min_width")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
        {
            setup_mask.has_min_width = true;
            let nm = parse_mm_to_nm(v, false)?;
            if nm < 0 {
                return Err(FormatError::unsupported(
                    "negative solder-mask rules are not represented",
                ));
            }
            bds.solder_mask_min_width_nm = nm;
        }
        if let Some(v) = setup
            .find_child("solder_mask_to_copper_clearance")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
        {
            setup_mask.has_to_copper_clearance = true;
            let nm = parse_mm_to_nm(v, false)?;
            if nm < 0 {
                return Err(FormatError::unsupported(
                    "negative solder-mask rules are not represented",
                ));
            }
            bds.solder_mask_to_copper_clearance_nm = nm;
        }
        if let Some(v) = setup
            .find_child("allow_soldermask_bridges_in_footprints")
            .and_then(parse_yes_no_flag)
        {
            allow_bridges_in_fp = v;
        }
        if let Some(tent) = setup.find_child("tenting") {
            if let Some(f) = tent.find_child("front").and_then(parse_yes_no_flag) {
                tent_front = f;
            }
            if let Some(b) = tent.find_child("back").and_then(parse_yes_no_flag) {
                tent_back = b;
            }
        }
        if let Some(c) = setup.find_child("capping").and_then(parse_yes_no_flag) {
            bds.cap_vias = c;
        }
        if let Some(f) = setup.find_child("filling").and_then(parse_yes_no_flag) {
            bds.fill_vias = f;
        }
        if let Some(v) = setup
            .find_child("max_error")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
        {
            bds.max_error_nm = Some(parse_mm_to_nm(v, false)?.max(0));
        }
    }

    if layers.cu_layers.len() >= 2 && (!tent_front || !tent_back) {
        return Err(FormatError::unsupported(
            "untented vias are not represented",
        ));
    }

    Ok((bds, tent_front, tent_back, allow_bridges_in_fp, setup_mask))
}

fn default_kicad_netclass() -> NetClassDef {
    NetClassDef {
        name: "Default".to_owned(),
        priority: i64::from(i32::MAX),
        clearance_nm: 200_000,
        track_width_nm: 200_000,
        via_diameter_nm: 600_000,
        via_drill_nm: 300_000,
        microvia_diameter_nm: 300_000,
        microvia_drill_nm: 100_000,
        diff_pair_width_nm: 200_000,
        diff_pair_gap_nm: 250_000,
        diff_pair_via_gap_nm: 250_000,
        has_wire_width: Some(true),
        has_bus_width: Some(true),
        tuning_profile: None,
    }
}

#[derive(Default)]
struct ProjectMetadata {
    text_vars: BTreeMap<String, String>,
    explicit_patterns: bool,
}

fn apply_pro_to_bds(
    bds: &mut BoardDesignSettings,
    pro_bytes: Option<&[u8]>,
    setup_mask: SetupMaskPresence,
) -> Result<ProjectMetadata, FormatError> {
    let Some(bytes) = pro_bytes else {
        bds.netclasses = vec![default_kicad_netclass()];
        return Ok(ProjectMetadata::default());
    };
    let pro = parse_kicad_pro(bytes).map_err(|f| {
        if f.status == crate::model::Status::Unsupported {
            FormatError::unsupported(f.reason)
        } else {
            FormatError::invalid(f.reason)
        }
    })?;
    let json_doc: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|e| FormatError::invalid(format!("malformed .kicad_pro JSON: {e}")))?;
    let mut text_vars = BTreeMap::new();
    if let Some(tv_obj) = json_doc.get("text_variables").and_then(|v| v.as_object()) {
        for (k, v) in tv_obj {
            if let Some(s) = v.as_str() {
                text_vars.insert(k.clone(), s.to_owned());
            }
        }
    }
    if let Some(rules_obj) = json_doc
        .get("board")
        .and_then(|b| b.get("design_settings"))
        .and_then(|ds| ds.get("rules"))
        .and_then(|r| r.as_object())
    {
        let non_null = |key: &str| rules_obj.get(key).is_some_and(|v| !v.is_null());
        if non_null("min_track_width") {
            bds.min_track_width_nm = pro.minimums.min_track_width_nm;
        }
        if non_null("min_clearance") {
            bds.min_clearance_nm = pro.minimums.min_clearance_nm;
        }
        if non_null("min_copper_edge_clearance") {
            bds.min_edge_clearance_nm = pro.minimums.min_edge_clearance_nm;
        }
        if non_null("min_via_diameter") {
            bds.min_via_diameter_nm = pro.minimums.min_via_diameter_nm;
        }
        if non_null("min_via_annular_width") {
            bds.min_via_annular_width_nm = pro.minimums.min_via_annular_width_nm;
        }
        if non_null("min_through_hole_diameter") {
            bds.min_through_hole_diameter_nm = pro.minimums.min_through_hole_diameter_nm;
        }
        if non_null("min_hole_clearance") {
            bds.min_hole_clearance_nm = pro.minimums.min_hole_clearance_nm;
        }
        if non_null("min_hole_to_hole") {
            bds.min_hole_to_hole_nm = pro.minimums.min_hole_to_hole_nm;
        }
        if non_null("min_microvia_diameter") {
            bds.min_microvia_diameter_nm = pro.minimums.min_microvia_diameter_nm;
        }
        if non_null("min_microvia_drill") {
            bds.min_microvia_drill_nm = pro.minimums.min_microvia_drill_nm;
        }
        if !setup_mask.has_expansion && non_null("solder_mask_expansion") {
            if pro.minimums.solder_mask_expansion_nm < 0 {
                return Err(FormatError::unsupported(
                    "negative solder-mask rules are not represented",
                ));
            }
            bds.solder_mask_expansion_nm = pro.minimums.solder_mask_expansion_nm;
        }
        if !setup_mask.has_min_width && non_null("solder_mask_min_width") {
            if pro.minimums.solder_mask_min_width_nm < 0 {
                return Err(FormatError::unsupported(
                    "negative solder-mask rules are not represented",
                ));
            }
            bds.solder_mask_min_width_nm = pro.minimums.solder_mask_min_width_nm;
        }
        if !setup_mask.has_to_copper_clearance && non_null("solder_mask_to_copper_clearance") {
            if pro.minimums.solder_mask_to_copper_clearance_nm < 0 {
                return Err(FormatError::unsupported(
                    "negative solder-mask rules are not represented",
                ));
            }
            bds.solder_mask_to_copper_clearance_nm =
                pro.minimums.solder_mask_to_copper_clearance_nm;
        }
        if let Some(v) = pro.minimums.min_resolved_spokes {
            bds.min_resolved_spokes = Some(v);
        }
        if let Some(v) = pro.use_height_for_length_calcs {
            bds.use_height_for_length_calcs = Some(v);
        }
        if let Some(me) = rules_obj.get("max_error").and_then(|v| v.as_f64()) {
            if me.is_finite() && me >= 0.0 {
                bds.max_error_nm = Some((me * 1_000_000.0).round() as i64);
            }
        }
    }

    if pro.classes.is_empty() {
        bds.netclasses = vec![default_kicad_netclass()];
    } else {
        bds.netclasses = pro.classes.clone();
        if !bds.netclasses.iter().any(|c| c.name == "Default") {
            bds.netclasses.insert(0, default_kicad_netclass());
        }
    }
    if let Some(def) = bds.netclasses.iter().find(|c| c.name == "Default") {
        bds.default_clearance_nm = def.clearance_nm.max(0);
        bds.default_track_width_nm = def.track_width_nm.max(0);
        bds.default_via_diameter_nm = def.via_diameter_nm.max(0);
        bds.default_via_drill_nm = def.via_drill_nm.max(0);
        bds.default_microvia_diameter_nm = def.microvia_diameter_nm.max(0);
        bds.default_microvia_drill_nm = def.microvia_drill_nm.max(0);
    }
    if pro.version.is_none() {
        if bds.default_track_width_nm <= 0
            || bds.default_via_drill_nm <= 0
            || bds.default_via_diameter_nm <= bds.default_via_drill_nm
        {
            return Err(FormatError::unsupported(
                "unversioned .kicad_pro requires resolved native Default netclass track width, clearance, and via dimensions",
            ));
        }
    }
    // A legacy class can carry a list of nets. The resolver translates
    // these to patterns internally, but pcbnew only exports implicit
    // Default labels for an explicit project pattern list.
    let explicit_patterns = json_doc
        .pointer("/net_settings/netclass_patterns")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty());
    Ok(ProjectMetadata {
        text_vars,
        explicit_patterns,
    })
}

fn extract_npth_mask_apertures(
    pad_id: &str,
    pad_at: Point,
    pad_mdeg: i64,
    pad_kind: &str,
    size: Point,
    drill_size: Point,
    offset: Point,
    expanded_layers: &[String],
    eff_mask_exp: i64,
    board_mask_to_cu: i64,
) -> Result<Vec<MaskAperture>, FormatError> {
    let mask_layers: Vec<&str> = ["F.Mask", "B.Mask"]
        .into_iter()
        .filter(|m| expanded_layers.iter().any(|l| l == m))
        .collect();
    if mask_layers.is_empty() {
        return Ok(Vec::new());
    }
    if size == drill_size && eff_mask_exp <= 0 && board_mask_to_cu == 0 {
        return Ok(Vec::new());
    }
    if offset != [0, 0] || pad_mdeg.rem_euclid(90_000) != 0 {
        return Err(FormatError::unsupported(
            "NPTH solder-mask apertures with offset or non-orthogonal rotation are not represented",
        ));
    }
    if !matches!(pad_kind, "circle" | "rect" | "oval") {
        return Err(FormatError::unsupported(
            "NPTH solder-mask apertures with non-trivial shape are not represented",
        ));
    }
    if pad_kind == "circle" && (size[0] != size[1] || size[0] % 2 != 0) {
        return Err(FormatError::unsupported(
            "NPTH solder-mask apertures with non-trivial shape are not represented",
        ));
    }
    if matches!(pad_kind, "rect" | "oval") && (size[0] % 2 != 0 || size[1] % 2 != 0) {
        return Err(FormatError::unsupported(
            "NPTH solder-mask apertures with non-trivial shape are not represented",
        ));
    }
    let base_bytes = parse_uuid_bytes(pad_id)
        .ok_or_else(|| FormatError::invalid(format!("invalid pad uuid: {pad_id}")))?;
    let mut out = Vec::with_capacity(mask_layers.len());
    let [cx, cy] = pad_at;
    let rot180 = pad_mdeg.rem_euclid(180_000) != 0;
    for lname in mask_layers {
        let shape = if pad_kind == "circle" {
            GraphicShape::Circle {
                center: [cx, cy],
                radius_nm: size[0] / 2,
                width_nm: 0,
                filled: true,
            }
        } else if pad_kind == "oval" {
            let (sx, sy) = if rot180 {
                (size[1], size[0])
            } else {
                (size[0], size[1])
            };
            let width = sx.min(sy);
            let dx = (sx - width) / 2;
            let dy = (sy - width) / 2;
            if dx == 0 && dy == 0 {
                GraphicShape::Circle {
                    center: [cx, cy],
                    radius_nm: width / 2,
                    width_nm: 0,
                    filled: true,
                }
            } else {
                GraphicShape::Segment {
                    start: [cx - dx, cy - dy],
                    end: [cx + dx, cy + dy],
                    width_nm: width,
                }
            }
        } else {
            let (hx, hy) = if rot180 {
                (size[1] / 2, size[0] / 2)
            } else {
                (size[0] / 2, size[1] / 2)
            };
            GraphicShape::Polygon {
                outer: vec![
                    [cx - hx, cy - hy],
                    [cx + hx, cy - hy],
                    [cx + hx, cy + hy],
                    [cx - hx, cy + hy],
                ],
                holes: Vec::new(),
                width_nm: 0,
                filled: true,
            }
        };
        out.push(MaskAperture {
            id: uuid_v5(&base_bytes, lname.as_bytes()),
            net: None,
            group_id: None,
            layer: lname.to_owned(),
            shape,
            expansion_nm: eff_mask_exp.max(0),
        });
    }
    Ok(out)
}

fn footprint_ref_des(fp: &SexprNode<'_>) -> String {
    for prop in fp.find_children("property") {
        if prop.children().first().and_then(|c| c.as_str()) == Some("Reference") {
            return prop
                .children()
                .get(1)
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .to_owned();
        }
    }
    for ft in fp.find_children("fp_text") {
        if ft.children().first().and_then(|c| c.as_str()) == Some("reference") {
            return ft
                .children()
                .get(1)
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .to_owned();
        }
    }
    String::new()
}

pub(crate) fn is_teardrop_zone(zone: &SexprNode<'_>) -> bool {
    zone.find_child("teardrop").is_some()
        || zone.find_children("attr").any(|a| {
            a.find_child("teardrop").is_some()
                || a.children().iter().any(|c| c.as_str() == Some("teardrop"))
        })
}

/// Native validation needs the original board settings, including teardrop
/// markers that may be absent from the routing request or a saved refill.
#[derive(Clone, Copy)]
pub(crate) struct SourceRefill {
    pub copper_zones: bool,
    pub teardrops: bool,
}

impl SourceRefill {
    pub(crate) fn from_root(root: &SexprNode<'_>) -> Self {
        let enabled = |item: &SexprNode<'_>| {
            item.find_child("teardrops").is_some_and(|t| {
                parse_yes_no_flag(t.find_child("enabled").unwrap_or(t)) == Some(true)
            })
        };
        let teardrops = root
            .find_child("general")
            .and_then(|g| g.find_child("legacy_teardrops"))
            .and_then(parse_yes_no_flag)
            == Some(true)
            || root.find_children("zone").any(is_teardrop_zone)
            || root.find_children("footprint").any(|fp| {
                fp.find_children("pad").any(enabled)
                    || fp.find_children("zone").any(is_teardrop_zone)
            })
            || root.find_children("via").any(enabled);
        Self {
            copper_zones: has_copper_zones(root),
            teardrops,
        }
    }

    pub(crate) fn needed(self) -> bool {
        self.copper_zones || self.teardrops
    }
}

pub fn detect_board_has_copper_zones(board_bytes: &[u8]) -> Result<bool, FormatError> {
    let text = std::str::from_utf8(board_bytes)
        .map_err(|e| FormatError::invalid(format!("board is not valid UTF-8: {e}")))?;
    let root = parse_single_root(text, false)?;
    Ok(has_copper_zones(&root))
}

pub(crate) fn has_copper_zones(root: &SexprNode<'_>) -> bool {
    root.find_children("zone")
        .any(|z| z.find_child("keepout").is_none() && !is_teardrop_zone(z))
}

/// Called only after a successful pcbnew export. The export fallback may
/// have been triggered by an unrelated feature before we reached the pads.
pub(crate) fn native_pad_reader(body: &[u8]) -> Option<&'static str> {
    let text = std::str::from_utf8(body).ok()?;
    if !text.contains("chamfer") && !text.contains("custom") {
        return None;
    }
    let root = parse_single_root(text, false).ok()?;
    for fp in root
        .children()
        .iter()
        .filter(|fp| matches!(fp.head(), Some("footprint" | "module")))
    {
        for pad in fp.find_children("pad") {
            if pad.find_child("chamfer").is_some() || pad.find_child("chamfer_ratio").is_some() {
                return Some("chamfered_pad");
            }
            let fields = pad.children();
            if fields.get(1).and_then(|a| a.as_str()) == Some("thru_hole")
                && fields.get(2).and_then(|a| a.as_str()) == Some("custom")
            {
                return Some("plated_custom_pad");
            }
        }
    }
    None
}

fn extract_footprint_jumper_groups(fp: &SexprNode<'_>, fp_pads: &[Pad]) -> Vec<(u32, Vec<String>)> {
    let dup_jumpers = fp
        .find_child("duplicate_pad_numbers_are_jumpers")
        .and_then(parse_yes_no_flag)
        .unwrap_or(false);
    let mut custom_groups: Vec<Vec<String>> = Vec::new();
    for jnode in fp.find_children("jumper_pad_groups") {
        for g in jnode.children() {
            if let Some(items) = g.as_list() {
                let group: Vec<String> = items
                    .iter()
                    .filter_map(|c| c.as_str().map(str::to_owned))
                    .collect();
                if !group.is_empty() {
                    custom_groups.push(group);
                }
            }
        }
    }
    let mut out: Vec<(u32, Vec<String>)> = Vec::new();
    if dup_jumpers || !custom_groups.is_empty() {
        let mut by_num: BTreeMap<&str, Vec<&Pad>> = BTreeMap::new();
        for p in fp_pads {
            if p.net != 0 {
                if let Some(num) = p.pad_number.as_deref() {
                    by_num.entry(num).or_default().push(p);
                }
            }
        }
        let mut number_groups: Vec<Vec<String>> = Vec::new();
        if dup_jumpers {
            for &num in by_num.keys() {
                number_groups.push(vec![num.to_owned()]);
            }
        }
        number_groups.extend(custom_groups);
        for nums in number_groups {
            let mut by_net: BTreeMap<u32, Vec<String>> = BTreeMap::new();
            for num in nums {
                if let Some(list) = by_num.get(num.as_str()) {
                    for p in list {
                        by_net.entry(p.net).or_default().push(p.id.clone());
                    }
                }
            }
            for (net_id, mut members) in by_net {
                if members.len() > 1 {
                    members.sort();
                    members.dedup();
                    if members.len() > 1 {
                        out.push((net_id, members));
                    }
                }
            }
        }
    }
    out
}

fn parse_rule_area_zone(
    z: &SexprNode<'_>,
    layers: &LayerInfo,
    anonymous_ra_counts: &mut HashMap<String, usize>,
) -> Result<Option<RuleArea>, FormatError> {
    let zlayers = expand_zone_layers(z, &layers.cu_layers, &layers.cu_set)?;
    if zlayers.is_empty() {
        return Ok(None);
    }
    let poly_nodes: Vec<&SexprNode<'_>> = z.find_children("polygon").collect();
    if poly_nodes.is_empty() {
        return Err(FormatError::unsupported(
            "rule area must have at least one outline polygon",
        ));
    }
    let mut polys = Vec::with_capacity(poly_nodes.len());
    for pn in poly_nodes {
        let pts_node = pn
            .find_child("pts")
            .ok_or_else(|| FormatError::invalid("zone polygon missing pts"))?;
        let outer = parse_pts_ring(pts_node, "rule area")?;
        polys.push(OutlinePolygon {
            outer,
            holes: Vec::new(),
        });
    }
    let zname = z
        .find_child("name")
        .and_then(|n| n.children().first())
        .and_then(|n| n.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let id =
        parse_uuid_node(z).unwrap_or_else(|| "00000000-0000-0000-0000-000000000000".to_owned());
    if let Some(pl) = z.find_child("placement") {
        if pl.find_child("enabled").and_then(parse_yes_no_flag) == Some(true) {
            return Err(FormatError::unsupported(
                "placement rule areas are not represented",
            ));
        }
    }
    let ko = z.find_child("keepout").unwrap();
    let not_allowed = |field: &str| {
        ko.find_child(field)
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
            == Some("not_allowed")
    };
    let mut ra = RuleArea {
        id,
        name: zname,
        layers: zlayers,
        outer: polys[0].outer.clone(),
        holes: polys[0].holes.clone(),
        extra_polygons: if polys.len() > 1 {
            polys[1..].to_vec()
        } else {
            Vec::new()
        },
        no_tracks: not_allowed("tracks"),
        no_vias: not_allowed("vias"),
        no_pads: not_allowed("pads"),
        no_footprints: not_allowed("footprints"),
        no_zone_fills: not_allowed("copperpour"),
    };
    if ra.id == "00000000-0000-0000-0000-000000000000" {
        let shape_key = serde_json::to_value(&ra)
            .map_err(|e| FormatError::invalid(e.to_string()))?
            .to_string();
        let occ = anonymous_ra_counts.entry(shape_key.clone()).or_insert(0);
        let occ_idx = *occ;
        *occ += 1;
        ra.id = uuid_v5(
            &UUID_NAMESPACE_URL,
            format!("kicad-route/rule-area/{occ_idx}/{shape_key}").as_bytes(),
        );
    }
    Ok(Some(ra))
}

fn populate_netclass_assignments(
    bds: &mut BoardDesignSettings,
    pro_bytes: Option<&[u8]>,
    nets: &[Net],
    layers: &[String],
    bounds: Bounds,
    explicit_patterns: bool,
) -> Result<(), FormatError> {
    let Some(bytes) = pro_bytes else {
        return Ok(());
    };
    let pro_text = std::str::from_utf8(bytes)
        .map_err(|e| FormatError::invalid(format!(".kicad_pro UTF-8 error: {e}")))?;
    let mut probe_input = Input {
        version: INPUT_VERSION,
        source_id: "0".repeat(64),
        layer: "F.Cu".to_owned(),
        layers: layers.to_vec(),
        bounds,
        rules: Rules::omitted_sentinel(),
        nets: nets.to_vec(),
        pads: Vec::new(),
        tracks: Vec::new(),
        vias: Vec::new(),
        rule_areas: Vec::new(),
        max_expansions: 100_000,
        limits: Limits::default(),
        holes: Vec::new(),
        board_outline: None,
        graphics: Vec::new(),
        mask_apertures: Vec::new(),
        board_design_settings: Some(bds.clone()),
        project_rules: Some(pro_text.to_owned()),
        custom_rules: None,
        effective_rules: None,
        zones: Vec::new(),
        components: Vec::new(),
        stackup: Vec::new(),
        routing_options: None,
    };
    let eff = crate::rules::resolve_effective_rules(&mut probe_input).map_err(|f| {
        if f.status == crate::model::Status::Unsupported {
            FormatError::unsupported(f.reason)
        } else {
            FormatError::invalid(f.reason)
        }
    })?;
    let mut nc_assign: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for n in nets {
        if n.id == 0 {
            continue;
        }
        // KiCad includes Default in compound names when it supplies missing fields.
        // The bridge emits constituents in lexical order, independently of priority.
        let mut members = eff.net(n.id).class_members.clone();
        if members.is_empty()
            || (!explicit_patterns && members.len() == 1 && members[0] == "Default")
        {
            continue;
        }
        members.sort_unstable();
        nc_assign.insert(n.name.clone(), members);
    }
    if !nc_assign.is_empty() {
        bds.netclass_assignments = nc_assign;
    }
    Ok(())
}

pub fn export_snapshot(
    path: &Path,
    project_path: Option<&Path>,
    options: ExportOptions,
) -> Result<ExportResult, FormatError> {
    let (pro_bytes, dru_bytes) = resolve_sidecars(path, project_path)?;
    let source_bytes = read_bounded_regular(path, MAX_DOCUMENT_BYTES, "source board")?;
    export_snapshot_from_bytes(
        &source_bytes,
        pro_bytes.as_deref(),
        dru_bytes.as_deref(),
        options,
    )
}

pub fn export_snapshot_from_bytes(
    source_bytes: &[u8],
    pro_bytes: Option<&[u8]>,
    dru_bytes: Option<&[u8]>,
    options: ExportOptions,
) -> Result<ExportResult, FormatError> {
    export_with_original(source_bytes, pro_bytes, dru_bytes, options, None)
}

/// The native caller already parsed the input before deciding whether to run
/// KiCad. Retain that tree for the original stackup and net identities even
/// when a saved refill is the source of the copper geometry.
pub(crate) fn export_with_original(
    source_bytes: &[u8],
    pro_bytes: Option<&[u8]>,
    dru_bytes: Option<&[u8]>,
    options: ExportOptions,
    original: Option<&SexprNode<'_>>,
) -> Result<ExportResult, FormatError> {
    if let Some(pro) = pro_bytes {
        super::sidecars::check_pro_framing(pro)?;
    }
    if let Some(dru) = dru_bytes {
        super::sidecars::check_dru_framing(dru)?;
    }
    validate_native_pad_scalars(source_bytes)?;
    let parsed;
    let root = if let Some(source) = original.filter(|_| !options.zones_refilled) {
        source
    } else {
        let text = std::str::from_utf8(source_bytes)
            .map_err(|e| FormatError::invalid(format!("native board is not valid UTF-8: {e}")))?;
        parsed = parse_single_root(text, false)?;
        &parsed
    };
    let windows = check_drawings(root, options)?;

    let layers = parse_layers(root)?;
    let stackup = parse_stackup(original.unwrap_or(root))?;
    let (mut bds, tent_front, tent_back, _allow_bridges_in_fp, setup_mask) =
        parse_setup_settings(root, &layers)?;
    let metadata = apply_pro_to_bds(&mut bds, pro_bytes, setup_mask)?;
    let titles = check_pcb_text_variables(root, Some(&metadata.text_vars))?;

    let has_windows = windows.is_some();
    let (bounds, board_outline) = if let Some(frame) = windows {
        frame.outline(bds.max_error_nm)?
    } else {
        parse_board_bounds_and_outline(root, bds.max_error_nm)?
    };
    let mut net_table = NetTable::new(root)?;
    // Keep the IDs that KiCad assigned on reading the original board.
    // After a KiCad 10 refill, the saved references are names. Retain
    // the name-to-ID mapping and discard the old file codes.
    if let Some(source) = original.filter(|s| {
        options.zones_refilled
            && net_table.file_codes.is_none()
            && (has_windows
                || s.find_children("gr_rect")
                    .chain(s.find_children("gr_arc"))
                    .chain(s.find_children("gr_circle"))
                    .any(|n| node_layer_name(n) == Some("Edge.Cuts"))
                || s.find_children("gr_text").any(|n| {
                    !node_is_hidden_text(n)
                        && node_layer_name(n)
                            .is_some_and(|l| is_copper_layer_name(l) || is_mask_layer_name(l))
                }))
    }) {
        net_table = NetTable::new(source)?;
        net_table.file_codes = None;
    }

    // KiCad treats an explicit zero as inheritance in pre-9 files.
    // Use the tree providing the pads, which may already have been
    // converted to the new file format by the native refill.
    let zero_inherits = root
        .find_child("version")
        .and_then(|n| n.children().first())
        .and_then(|n| n.as_str())
        .and_then(|s| s.parse::<u32>().ok())
        .is_some_and(|version| version <= 20240201);

    // Detect copper zones up front (needed for custom pad convex-hull check & pad thermal fields).
    let mut has_copper_zones = false;
    let mut has_teardrops = root
        .find_child("general")
        .and_then(|g| g.find_child("legacy_teardrops"))
        .and_then(parse_yes_no_flag)
        .unwrap_or(false);
    let mut zone_layers_present: HashSet<String> = HashSet::new();

    for z in root.find_children("zone") {
        let is_ra = z.find_child("keepout").is_some();
        let is_td = is_teardrop_zone(z);
        if is_td {
            return Err(FormatError::unsupported(
                "teardrop zones are not represented",
            ));
        }
        if !is_ra {
            has_copper_zones = true;
            for zl in expand_zone_layers(z, &layers.cu_layers, &layers.cu_set)? {
                zone_layers_present.insert(zl);
            }
        }
    }

    let mut pads = Vec::new();
    let mut holes = Vec::new();
    let mut components = Vec::new();
    let mut tracks = Vec::new();
    let mut vias = Vec::new();
    let mut graphics = Vec::new();
    let mut mask_apertures = Vec::new();
    let mut rule_areas = Vec::new();
    let mut zones = Vec::new();

    let mut pad_mask_expansions: BTreeMap<String, i64> = BTreeMap::new();
    let mut pad_to_die_length_nm: BTreeMap<String, i64> = BTreeMap::new();
    let mut anonymous_ra_counts: HashMap<String, usize> = HashMap::new();

    // Footprints
    for fp in root
        .find_children("footprint")
        .chain(root.find_children("module"))
    {
        for fp_zone in fp.find_children("zone") {
            if fp_zone.find_child("keepout").is_none() {
                return Err(FormatError::unsupported(
                    "footprint copper zones are not represented",
                ));
            }
            if let Some(ra) = parse_rule_area_zone(fp_zone, &layers, &mut anonymous_ra_counts)? {
                rule_areas.push(ra);
            }
        }
        let fp_clr = fp
            .find_child("clearance")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
            .map(|s| parse_mm_to_nm(s, false))
            .transpose()?;
        let fp_mask_margin = fp
            .find_child("solder_mask_margin")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
            .map(|s| parse_mm_to_nm(s, false))
            .transpose()?;
        let fp_zc = fp
            .find_child("zone_connect")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
            .map(parse_zone_connection_code)
            .transpose()?
            .unwrap_or(PadZoneConnection::Inherited);

        let (fp_at, fp_mdeg) = fp
            .find_child("at")
            .map(parse_at_node)
            .transpose()?
            .unwrap_or(([0, 0], 0));
        let fp_ref = footprint_ref_des(fp);
        let allow_bridges = footprint_allows_soldermask_bridges(fp);

        // Check fields (property) on copper or mask layers.
        for prop in fp.find_children("property") {
            if let Some(layer) = node_layer_name(prop) {
                if is_copper_layer_name(layer) {
                    return Err(FormatError::unsupported(
                        "footprint copper fields are not represented",
                    ));
                }
                if is_mask_layer_name(layer) && !node_is_hidden_text(prop) && !allow_bridges {
                    return Err(FormatError::unsupported(
                        "footprint solder-mask fields are not represented",
                    ));
                }
            }
        }

        let mut dnp = false;
        let mut exclude_from_bom = false;
        let mut exclude_from_pos = false;
        if let Some(attr) = fp.find_child("attr") {
            for ch in attr.children() {
                match ch.as_str() {
                    Some("dnp") => dnp = true,
                    Some("exclude_from_bom") => exclude_from_bom = true,
                    Some("exclude_from_pos_files") => exclude_from_pos = true,
                    _ => {}
                }
            }
        }
        if fp.find_child("dnp").and_then(parse_yes_no_flag) == Some(true) {
            dnp = true;
        }

        let start_pad = pads.len();
        let mut fp_pad_nums: Vec<String> = Vec::new();
        let mut fp_net_ids: BTreeSet<u32> = BTreeSet::new();
        let mut fp_non_zero_nets: BTreeSet<u32> = BTreeSet::new();

        // First collect pad nets for fp_mask_net (matching rust_engine_kicad.py line 2348).
        for pad_node in fp.find_children("pad") {
            let p_net = net_table.resolve_net_node(pad_node)?;
            if p_net != 0 {
                fp_non_zero_nets.insert(p_net);
            }
        }
        let fp_mask_net = if fp_non_zero_nets.len() == 1 {
            fp_non_zero_nets.iter().next().copied()
        } else {
            None
        };

        for pad_node in fp.find_children("pad") {
            let ch = pad_node.children();
            if ch.len() < 3 {
                return Err(FormatError::invalid("malformed (pad ...) entry"));
            }
            let pad_num = ch[0].as_str().unwrap_or("").to_owned();
            let attrib = ch[1].as_str().unwrap_or("");
            let pad_kind = ch[2].as_str().unwrap_or("");

            if pad_node
                .find_child("teardrops")
                .and_then(|t| t.find_child("enabled"))
                .and_then(parse_yes_no_flag)
                == Some(true)
            {
                has_teardrops = true;
            }

            let pad_id = parse_uuid_node(pad_node)
                .ok_or_else(|| FormatError::invalid("pad missing uuid"))?;
            let pad_net = net_table.resolve_net_node(pad_node)?;
            let (local_at, pad_mdeg) = pad_node
                .find_child("at")
                .ok_or_else(|| FormatError::invalid("pad missing at"))
                .and_then(parse_at_node)?;
            let pad_at = transform_pt(local_at, fp_at, fp_mdeg);

            let size_node = pad_node.find_child("size").ok_or_else(|| {
                FormatError::invalid("pad dimensions must be declared explicitly")
            })?;
            let size = parse_xy_pair(size_node)?;
            if size[0] <= 0 || size[1] <= 0 {
                return Err(FormatError::invalid("pad dimensions must be positive"));
            }

            let raw_layers: Vec<&str> = pad_node
                .find_child("layers")
                .map(|n| n.children().iter().filter_map(|c| c.as_str()).collect())
                .unwrap_or_default();
            let expanded_layers = expand_pad_layer_tokens(&raw_layers, &layers.cu_layers);

            let raw_copper: Vec<String> = expanded_layers
                .iter()
                .filter(|l| is_copper_layer_name(l))
                .cloned()
                .collect();
            let pad_cu_layers: Vec<String> = match attrib {
                "thru_hole" => {
                    let filtered: Vec<String> = layers
                        .cu_layers
                        .iter()
                        .filter(|l| raw_copper.contains(l))
                        .cloned()
                        .collect();
                    if filtered.is_empty() {
                        return Err(FormatError::unsupported(
                            "through-hole pads must include at least one copper layer",
                        ));
                    }
                    filtered
                }
                "np_thru_hole" => {
                    // KiCad footprint files commonly write `(layers "*.Cu" "*.Mask")` on
                    // `np_thru_hole` mounting holes while pcbnew ignores copper layers on NPTH.
                    if pad_net != 0 {
                        return Err(FormatError::unsupported(
                            "NPTH mounting holes cannot carry copper layers or a net",
                        ));
                    }
                    Vec::new()
                }
                "smd" | "connect" => {
                    if raw_copper.iter().any(|l| !layers.cu_set.contains(l)) {
                        return Err(FormatError::unsupported(
                            "pad references a disabled copper layer",
                        ));
                    }
                    if raw_copper.is_empty() && pad_num.is_empty() && pad_net == 0 {
                        let non_paste = expanded_layers
                            .iter()
                            .any(|l| l != "F.Paste" && l != "B.Paste");
                        if !expanded_layers.is_empty() && !non_paste {
                            continue; // standalone paste stencil aperture
                        }
                    }
                    if raw_copper.len() != 1 {
                        return Err(FormatError::unsupported(
                            "SMD pads must sit on exactly one copper layer",
                        ));
                    }
                    raw_copper
                }
                _ => {
                    return Err(FormatError::unsupported(
                        "only SMD, PTH and NPTH pads are supported",
                    ));
                }
            };

            let has_f_mask = expanded_layers.iter().any(|l| l == "F.Mask");
            let has_b_mask = expanded_layers.iter().any(|l| l == "B.Mask");
            if matches!(attrib, "smd" | "connect") {
                if (has_f_mask && pad_cu_layers[0] != "F.Cu")
                    || (has_b_mask && pad_cu_layers[0] != "B.Cu")
                {
                    return Err(FormatError::unsupported(
                        "SMD pad solder-mask layer must match its copper layer",
                    ));
                }
            } else if attrib == "thru_hole" {
                if (has_f_mask && !pad_cu_layers.iter().any(|l| l == "F.Cu"))
                    || (has_b_mask && !pad_cu_layers.iter().any(|l| l == "B.Cu"))
                {
                    return Err(FormatError::unsupported(
                        "PTH pad solder-mask layer must match its copper layers",
                    ));
                }
            }

            let (drill_shape, drill_offset) = parse_pad_drill(pad_node, pad_at, pad_mdeg)?;
            if matches!(attrib, "smd" | "connect") && drill_shape.is_some() {
                return Err(FormatError::unsupported("drilled pads are not represented"));
            }
            if matches!(attrib, "thru_hole" | "np_thru_hole") && drill_shape.is_none() {
                return Err(FormatError::invalid(
                    "pad drill dimensions must be positive",
                ));
            }

            let pad_clr = pad_node
                .find_child("clearance")
                .and_then(|n| n.children().first())
                .and_then(|n| n.as_str())
                .map(|s| parse_mm_to_nm(s, false))
                .transpose()?;

            let pad_mask_margin = pad_node
                .find_child("solder_mask_margin")
                .and_then(|n| n.children().first())
                .and_then(|n| n.as_str())
                .map(|s| parse_mm_to_nm(s, false))
                .transpose()?;
            let eff_mask_exp = pad_mask_margin
                .or(fp_mask_margin)
                .unwrap_or(bds.solder_mask_expansion_nm);

            if attrib == "np_thru_hole" {
                let raw_drill_size = {
                    let dn = pad_node.find_child("drill").unwrap();
                    let mut dims = Vec::new();
                    for c in dn.children() {
                        if c.head() == Some("offset") || c.as_str() == Some("oval") {
                            continue;
                        }
                        if let Some(s) = c.as_str() {
                            dims.push(parse_mm_to_nm(s, true)?);
                        }
                    }
                    [dims[0], dims.get(1).copied().unwrap_or(dims[0])]
                };
                if !allow_bridges {
                    mask_apertures.extend(extract_npth_mask_apertures(
                        &pad_id,
                        pad_at,
                        pad_mdeg,
                        pad_kind,
                        size,
                        raw_drill_size,
                        drill_offset,
                        &expanded_layers,
                        eff_mask_exp,
                        bds.solder_mask_to_copper_clearance_nm,
                    )?);
                }
                holes.push(Hole {
                    id: pad_id,
                    net: 0,
                    at: pad_at,
                    shape: drill_shape.unwrap(),
                });
                continue;
            }

            let has_zones_on_pad_layer = pad_cu_layers
                .iter()
                .any(|l| zone_layers_present.contains(l));
            let shape = parse_pad_shape_node(
                pad_node,
                attrib,
                pad_kind,
                size,
                drill_offset,
                pad_at,
                pad_mdeg,
                &pad_cu_layers,
                has_zones_on_pad_layer,
                &fp_ref,
                &pad_num,
            )?;

            if pad_mask_margin.is_some() || fp_mask_margin.is_some() {
                if has_f_mask || has_b_mask {
                    pad_mask_expansions.insert(pad_id.clone(), eff_mask_exp);
                }
            }

            // Local clearances can only raise the search floor. On a
            // negative pad setting retain any positive footprint floor.
            // Keep the setting and any native padstack warning on the board.
            let eff_clr = pad_clr
                .filter(|&c| c > 0 || (c == 0 && !zero_inherits))
                .or(fp_clr)
                .filter(|&c| c > 0);
            let mut zone_connection = PadZoneConnection::Inherited;
            let mut thermal_gap_nm = None;
            let mut thermal_spoke_width_nm = None;
            let mut thermal_spoke_angle_mdeg = None;
            let mut orientation_mdeg = 0i64;

            if has_copper_zones {
                let zc = pad_node
                    .find_child("zone_connect")
                    .and_then(|n| n.children().first())
                    .and_then(|n| n.as_str())
                    .map(parse_zone_connection_code)
                    .transpose()?
                    .unwrap_or(fp_zc);
                zone_connection = zc;
                if let Some(tg) = pad_node
                    .find_child("thermal_gap")
                    .and_then(|n| n.children().first())
                    .and_then(|n| n.as_str())
                {
                    thermal_gap_nm = Some(parse_mm_to_nm(tg, false)?);
                }
                if let Some(ts) = pad_node
                    .find_child("thermal_bridge_width")
                    .and_then(|n| n.children().first())
                    .and_then(|n| n.as_str())
                {
                    thermal_spoke_width_nm = Some(parse_mm_to_nm(ts, false)?);
                }
                if let Some(ta) = pad_node
                    .find_child("thermal_bridge_angle")
                    .and_then(|n| n.children().first())
                    .and_then(|n| n.as_str())
                {
                    thermal_spoke_angle_mdeg = Some(parse_decimal_scaled_i128(ta, 3)? as i64);
                } else {
                    let custom_anchor_circle = pad_kind == "custom"
                        && pad_node
                            .find_child("options")
                            .and_then(|o| o.find_child("anchor"))
                            .and_then(|a| a.children().first())
                            .and_then(|c| c.as_str())
                            == Some("circle");
                    thermal_spoke_angle_mdeg =
                        Some(if pad_kind == "circle" || custom_anchor_circle {
                            45_000
                        } else {
                            90_000
                        });
                }
                orientation_mdeg = pad_mdeg;
            }

            if let Some(dl) = pad_node
                .find_child("die_length")
                .and_then(|n| n.children().first())
                .and_then(|n| n.as_str())
            {
                let dnm = parse_mm_to_nm(dl, false)?;
                if dnm != 0 {
                    pad_to_die_length_nm.insert(pad_id.clone(), dnm);
                }
            }

            if !pad_num.is_empty() {
                fp_pad_nums.push(pad_num.clone());
            }
            if pad_net != 0 {
                fp_net_ids.insert(pad_net);
            }
            let fromto_id = if !fp_ref.is_empty() && !pad_num.is_empty() {
                Some(format!("{fp_ref}-{pad_num}"))
            } else {
                None
            };
            let mut emit_layers =
                if pad_cu_layers.as_slice() == ["F.Cu"] && layers.cu_layers.len() <= 2 {
                    Vec::new()
                } else {
                    pad_cu_layers
                };
            // LSET::Seq iterates copper layer IDs, which put both outer
            // faces before inner layers. Pad layer membership is independent of stack order.
            emit_layers.sort_by_key(|layer| match layer.as_str() {
                "F.Cu" => 0,
                "B.Cu" => 1,
                _ => 2,
            });
            pads.push(Pad {
                id: pad_id,
                net: pad_net,
                at: pad_at,
                shape,
                drill: drill_shape,
                layers: emit_layers,
                local_clearance_nm: eff_clr,
                zone_connection,
                thermal_gap_nm,
                thermal_spoke_width_nm,
                thermal_spoke_angle_mdeg,
                orientation_mdeg,
                footprint_ref: (!fp_ref.is_empty()).then(|| fp_ref.clone()),
                pad_number: (!pad_num.is_empty()).then_some(pad_num),
                fromto_id,
            });
        }

        // Jumper pad groups
        let mut jumper_pad_groups: Vec<Vec<String>> =
            extract_footprint_jumper_groups(fp, &pads[start_pad..])
                .into_iter()
                .map(|(_, members)| members)
                .collect();
        jumper_pad_groups.sort();
        let start_graphic = graphics.len();
        // Footprint graphics (fp_line, fp_arc, fp_circle, fp_rect, fp_poly + non-shape checks)
        for fp_g in fp.children() {
            let tag = fp_g.head().unwrap_or("");
            if tag == "fp_text" {
                if node_is_hidden_text(fp_g) {
                    continue;
                }
                let Some(layer) = node_layer_name(fp_g) else {
                    continue;
                };
                if is_copper_layer_name(layer) && !layers.cu_set.contains(layer) {
                    return Err(FormatError::fallback(
                        FallbackReason::CopperOrMaskText,
                        "footprint copper on disabled layer is not represented",
                    ));
                }
                if layers.cu_set.contains(layer) || (is_mask_layer_name(layer) && !allow_bridges) {
                    strokes::Label::parse(fp_g)
                        .and_then(|label| label.on_footprint(fp))
                        .and_then(|label| {
                            label.append(&mut graphics, &mut mask_apertures, fp_mask_net)
                        })
                        .ok_or_else(|| {
                            FormatError::fallback(
                                FallbackReason::CopperOrMaskText,
                                "unsupported footprint label",
                            )
                        })?;
                }
                continue;
            }
            if !matches!(
                tag,
                "fp_line"
                    | "fp_arc"
                    | "fp_circle"
                    | "fp_rect"
                    | "fp_poly"
                    | "fp_curve"
                    | "fp_bezier"
                    | "fp_text_box"
                    | "dimension"
                    | "image"
                    | "table"
                    | "barcode"
            ) {
                continue;
            }
            let Some(layer) = node_layer_name(fp_g) else {
                continue;
            };
            if layer == "Margin" {
                return Err(FormatError::unsupported(
                    "footprint Margin geometry is not represented",
                ));
            }
            if matches!(tag, "dimension" | "image" | "table" | "barcode") {
                if layers.cu_set.contains(layer) {
                    return Err(FormatError::unsupported(
                        "footprint copper non-shape graphics are not represented",
                    ));
                } else if is_copper_layer_name(layer) {
                    return Err(FormatError::unsupported(
                        "footprint copper on disabled layer is not represented",
                    ));
                } else if is_mask_layer_name(layer) && !allow_bridges {
                    return Err(FormatError::unsupported(
                        "footprint solder-mask non-shape graphics are not represented",
                    ));
                }
                continue;
            }
            if tag == "fp_text_box" {
                if layers.cu_set.contains(layer) {
                    return Err(FormatError::unsupported(
                        "footprint copper text box graphics are not represented",
                    ));
                } else if is_copper_layer_name(layer) {
                    return Err(FormatError::unsupported(
                        "footprint copper on disabled layer is not represented",
                    ));
                } else if is_mask_layer_name(layer) && !allow_bridges {
                    return Err(FormatError::unsupported(
                        "footprint solder-mask text box graphics are not represented",
                    ));
                }
                continue;
            }
            if layers.cu_set.contains(layer) {
                if fp_g.find_child("solder_mask_opening").is_some() || node_has_mask_layer(fp_g) {
                    return Err(FormatError::unsupported(
                        "footprint copper solder-mask openings are not represented",
                    ));
                }
                let net = net_table.resolve_net_node(fp_g)?;
                for (id, shape) in
                    parse_graphic_shape(fp_g, Some((fp_at, fp_mdeg)), "footprint copper")?
                {
                    graphics.push(CopperGraphic {
                        id,
                        net,
                        layer: layer.to_owned(),
                        shape,
                    });
                }
            } else if is_copper_layer_name(layer) {
                return Err(FormatError::unsupported(
                    "footprint copper on disabled layer is not represented",
                ));
            } else if is_mask_layer_name(layer) && !allow_bridges {
                let extracted =
                    parse_graphic_shape(fp_g, Some((fp_at, fp_mdeg)), "footprint solder-mask")?;
                let exp_nm = bds.solder_mask_expansion_nm.max(0);
                let base_id = parse_uuid_node(fp_g).unwrap_or_else(|| {
                    extracted
                        .first()
                        .map(|(id, _)| id.clone())
                        .unwrap_or_default()
                });
                let multi = extracted.len() > 1;
                for (id, shape) in extracted {
                    mask_apertures.push(MaskAperture {
                        id,
                        net: fp_mask_net,
                        group_id: multi.then(|| base_id.clone()),
                        layer: layer.to_owned(),
                        shape,
                        expansion_nm: exp_nm,
                    });
                }
            }
        }
        let net_tie = ties::read(fp, &fp_ref, &pads[start_pad..], &graphics[start_graphic..])?;
        if !fp_ref.is_empty() || !jumper_pad_groups.is_empty() {
            components.push(ComponentInfo {
                ref_des: fp_ref,
                net_tie,
                jumper_pad_groups,
                dnp,
                exclude_from_bom,
                exclude_from_pos,
                pad_numbers: fp_pad_nums,
                net_ids: fp_net_ids.into_iter().collect(),
            });
        }
    }

    // Tracks (segment, arc, via)
    for seg in root.find_children("segment") {
        let Some(layer) = node_layer_name(seg) else {
            return Err(FormatError::invalid("segment missing layer"));
        };
        if !layers.cu_set.contains(layer) {
            return Err(FormatError::unsupported(
                "track or via references unsupported type or disabled layer",
            ));
        }
        let net = net_table.resolve_net_node(seg)?;
        let start = parse_xy_pair(
            seg.find_child("start")
                .ok_or_else(|| FormatError::invalid("segment missing start"))?,
        )?;
        let end = parse_xy_pair(
            seg.find_child("end")
                .ok_or_else(|| FormatError::invalid("segment missing end"))?,
        )?;
        let w_str = seg
            .find_child("width")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
            .ok_or_else(|| FormatError::invalid("segment missing width"))?;
        let width_nm = parse_mm_to_nm(w_str, false)?;
        let id =
            parse_uuid_node(seg).ok_or_else(|| FormatError::invalid("segment missing uuid"))?;
        tracks.push(Track {
            id,
            net,
            start,
            end,
            width_nm,
            locked: is_locked_node(seg),
            layer: layer.to_owned(),
        });
    }

    for arc in root.find_children("arc") {
        let Some(layer) = node_layer_name(arc) else {
            return Err(FormatError::invalid("arc missing layer"));
        };
        if !layers.cu_set.contains(layer) {
            return Err(FormatError::unsupported(
                "track or via references unsupported type or disabled layer",
            ));
        }
        let net = net_table.resolve_net_node(arc)?;
        let start = parse_xy_pair(
            arc.find_child("start")
                .ok_or_else(|| FormatError::invalid("arc missing start"))?,
        )?;
        let mid = parse_xy_pair(
            arc.find_child("mid")
                .ok_or_else(|| FormatError::invalid("arc missing mid"))?,
        )?;
        let end = parse_xy_pair(
            arc.find_child("end")
                .ok_or_else(|| FormatError::invalid("arc missing end"))?,
        )?;
        check_arc_points(start, mid, end, "copper arc")?;
        let w_str = arc
            .find_child("width")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
            .ok_or_else(|| FormatError::invalid("arc missing width"))?;
        let width_nm = parse_mm_to_nm(w_str, false)?;
        let id = parse_uuid_node(arc).ok_or_else(|| FormatError::invalid("arc missing uuid"))?;
        graphics.push(CopperGraphic {
            id,
            net,
            layer: layer.to_owned(),
            shape: GraphicShape::Arc {
                start,
                mid,
                end,
                width_nm,
            },
        });
    }

    for via_node in root.find_children("via") {
        if via_node
            .find_child("teardrops")
            .and_then(|t| t.find_child("enabled"))
            .and_then(parse_yes_no_flag)
            == Some(true)
        {
            has_teardrops = true;
        }
        let net = net_table.resolve_net_node(via_node)?;
        let mut via = parse_via_node(via_node, &layers.cu_layers, tent_front, tent_back)?;
        via.net = net;
        vias.push(via);
    }

    // Zones & Rule Areas
    for z in root.find_children("zone") {
        let is_ra = z.find_child("keepout").is_some();
        if is_ra {
            if let Some(ra) = parse_rule_area_zone(z, &layers, &mut anonymous_ra_counts)? {
                rule_areas.push(ra);
            }
            continue;
        }
        let zlayers = expand_zone_layers(z, &layers.cu_layers, &layers.cu_set)?;
        if zlayers.is_empty() {
            continue;
        }
        let poly_nodes: Vec<&SexprNode<'_>> = z.find_children("polygon").collect();
        if poly_nodes.is_empty() {
            return Err(FormatError::unsupported(
                "copper zone must have at least one outline polygon",
            ));
        }
        let mut polys = Vec::with_capacity(poly_nodes.len());
        for pn in poly_nodes {
            let pts_node = pn
                .find_child("pts")
                .ok_or_else(|| FormatError::invalid("zone polygon missing pts"))?;
            let outer = parse_pts_ring(pts_node, "copper zone")?;
            polys.push(OutlinePolygon {
                outer,
                holes: Vec::new(),
            });
        }
        let zname = z
            .find_child("name")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut id =
            parse_uuid_node(z).unwrap_or_else(|| "00000000-0000-0000-0000-000000000000".to_owned());
        {
            let net = net_table.resolve_net_node(z)?;
            let priority = z
                .find_child("priority")
                .and_then(|n| n.children().first())
                .and_then(|n| n.as_str())
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let min_thickness_nm = z
                .find_child("min_thickness")
                .and_then(|n| n.children().first())
                .and_then(|n| n.as_str())
                .map(|s| parse_mm_to_nm(s, false))
                .transpose()?
                .unwrap_or(0)
                .max(0);
            let mut connection = ZoneConnection::Thermal;
            let mut local_clearance_nm = 0i64;
            if let Some(cp) = z.find_child("connect_pads") {
                for sub in cp.children() {
                    if sub.head() == Some("clearance") {
                        if let Some(s) = sub.children().first().and_then(|c| c.as_str()) {
                            local_clearance_nm = parse_mm_to_nm(s, false)?.max(0);
                        }
                    } else if let Some(s) = sub.as_str() {
                        connection = match s {
                            "yes" => ZoneConnection::Solid,
                            "no" => ZoneConnection::None,
                            "thru_hole_only" => ZoneConnection::ThtThermal,
                            _ => ZoneConnection::Thermal,
                        };
                    }
                }
            }
            let mut filled = false;
            let mut thermal_gap_nm = 0i64;
            let mut thermal_spoke_width_nm = 0i64;
            let mut island_removal = ZoneIslandRemoval::Always;
            let mut island_area_min_nm2 = 10_000_000_000_000i64;
            if let Some(fill) = z.find_child("fill") {
                if fill
                    .find_child("mode")
                    .and_then(|n| n.children().first())
                    .and_then(|n| n.as_str())
                    == Some("hatch")
                {
                    return Err(FormatError::unsupported(
                        "hatched copper zones are not represented",
                    ));
                }
                if let Some(flag) = parse_yes_no_flag(fill) {
                    filled = flag;
                }
                if let Some(tg) = fill
                    .find_child("thermal_gap")
                    .and_then(|n| n.children().first())
                    .and_then(|n| n.as_str())
                {
                    thermal_gap_nm = parse_mm_to_nm(tg, false)?.max(0);
                }
                if let Some(tb) = fill
                    .find_child("thermal_bridge_width")
                    .and_then(|n| n.children().first())
                    .and_then(|n| n.as_str())
                {
                    thermal_spoke_width_nm = parse_mm_to_nm(tb, false)?.max(0);
                }
                if let Some(irm) = fill
                    .find_child("island_removal_mode")
                    .and_then(|n| n.children().first())
                    .and_then(|n| n.as_str())
                {
                    island_removal = match irm {
                        "0" => ZoneIslandRemoval::Always,
                        "1" => ZoneIslandRemoval::Never,
                        "2" => ZoneIslandRemoval::AreaLimit,
                        _ => {
                            return Err(FormatError::unsupported(format!(
                                "unsupported zone island removal mode: {irm}"
                            )));
                        }
                    };
                }
                if let Some(iam) = fill
                    .find_child("island_area_min")
                    .and_then(|n| n.children().first())
                    .and_then(|n| n.as_str())
                {
                    // island_area_min in mm^2 -> nm^2 (1e12).
                    let nm2 = parse_decimal_scaled_i128(iam, 12)?;
                    island_area_min_nm2 = i64::try_from(nm2.max(0)).unwrap_or(i64::MAX);
                }
            }

            let mut fills_by_layer: HashMap<String, Vec<OutlinePolygon>> = HashMap::new();
            for fp_node in z.find_children("filled_polygon") {
                let Some(flayer) = node_layer_name(fp_node) else {
                    continue;
                };
                if !layers.cu_set.contains(flayer) {
                    continue;
                }
                let Some(pts_node) = fp_node.find_child("pts") else {
                    continue;
                };
                let mut pts = Vec::new();
                for xy in pts_node.find_children("xy") {
                    pts.push(parse_xy_pair(xy)?);
                }
                let ring = simplify_ring(&pts);
                if ring.len() >= 3
                    && !is_collinear_ring(&ring, true)
                    && geometry::is_valid_closed_ring(&ring)
                {
                    fills_by_layer
                        .entry(flayer.to_owned())
                        .or_default()
                        .push(OutlinePolygon {
                            outer: ring,
                            holes: Vec::new(),
                        });
                }
            }
            let mut layer_fills = Vec::new();
            if filled {
                for l in &zlayers {
                    if let Some(fpolys) = fills_by_layer.remove(l) {
                        if !fpolys.is_empty() {
                            layer_fills.push(ZoneLayerFill {
                                layer: l.clone(),
                                polygons: fpolys,
                            });
                        }
                    }
                }
            }
            if id == "00000000-0000-0000-0000-000000000000" {
                id = uuid_v5(
                    &UUID_NAMESPACE_URL,
                    format!("kicad-route/zone/{}", zones.len()).as_bytes(),
                );
            }
            zones.push(Zone {
                id,
                name: zname,
                net,
                layers: zlayers,
                outer: polys[0].outer.clone(),
                holes: polys[0].holes.clone(),
                extra_polygons: if polys.len() > 1 {
                    polys[1..].to_vec()
                } else {
                    Vec::new()
                },
                priority,
                local_clearance_nm,
                min_thickness_nm,
                connection,
                thermal_gap_nm,
                thermal_spoke_width_nm,
                island_removal,
                island_area_min_nm2,
                fill_mode: ZoneFillMode::Polygon,
                filled,
                refillable: true,
                locked: is_locked_node(z),
                layer_fills,
            });
        }
    }

    // Board graphics (gr_line, gr_arc, gr_circle, gr_rect, gr_poly + non-shape checks)
    for gr in root.children() {
        let tag = gr.head().unwrap_or("");
        if tag == "gr_text" && !node_is_hidden_text(gr) {
            if let Some(layer) =
                node_layer_name(gr).filter(|l| is_copper_layer_name(l) || is_mask_layer_name(l))
            {
                if is_copper_layer_name(layer) && !layers.cu_set.contains(layer) {
                    return Err(FormatError::unsupported(
                        "board copper on disabled layer is not represented",
                    ));
                }
                strokes::Label::parse_board(gr, &titles)
                    .and_then(|label| label.append(&mut graphics, &mut mask_apertures, None))
                    .ok_or_else(|| {
                        FormatError::fallback(
                            FallbackReason::CopperOrMaskText,
                            "unsupported board label",
                        )
                    })?;
            }
            continue;
        }
        if !matches!(
            tag,
            "gr_line"
                | "gr_arc"
                | "gr_circle"
                | "gr_rect"
                | "gr_poly"
                | "gr_curve"
                | "gr_bezier"
                | "gr_text_box"
                | "dimension"
                | "image"
                | "table"
                | "barcode"
        ) {
            continue;
        }
        let Some(layer) = node_layer_name(gr) else {
            continue;
        };
        if layer == "Margin" {
            return Err(FormatError::unsupported(
                "board Margin geometry is not represented",
            ));
        }
        if matches!(tag, "dimension" | "image" | "table" | "barcode") {
            if layers.cu_set.contains(layer) {
                return Err(FormatError::unsupported(
                    "board copper non-shape graphics are not represented",
                ));
            } else if is_copper_layer_name(layer) {
                return Err(FormatError::unsupported(
                    "board copper on disabled layer is not represented",
                ));
            } else if is_mask_layer_name(layer) {
                return Err(FormatError::unsupported(
                    "board solder-mask non-shape graphics are not represented",
                ));
            }
            continue;
        }
        if tag == "gr_text_box" {
            if layers.cu_set.contains(layer) {
                return Err(FormatError::unsupported(
                    "board copper text box graphics are not represented",
                ));
            } else if is_copper_layer_name(layer) {
                return Err(FormatError::unsupported(
                    "board copper on disabled layer is not represented",
                ));
            } else if is_mask_layer_name(layer) {
                return Err(FormatError::unsupported(
                    "board solder-mask text box graphics are not represented",
                ));
            }
            continue;
        }
        if layers.cu_set.contains(layer) {
            if gr.find_child("solder_mask_opening").is_some() || node_has_mask_layer(gr) {
                return Err(FormatError::unsupported(
                    "board copper solder-mask openings are not represented",
                ));
            }
            let net = net_table.resolve_net_node(gr)?;
            for (id, shape) in parse_graphic_shape(gr, None, "board copper")? {
                graphics.push(CopperGraphic {
                    id,
                    net,
                    layer: layer.to_owned(),
                    shape,
                });
            }
        } else if is_copper_layer_name(layer) {
            return Err(FormatError::unsupported(
                "board copper on disabled layer is not represented",
            ));
        } else if is_mask_layer_name(layer) {
            let exp_nm = bds.solder_mask_expansion_nm.max(0);
            let extracted = parse_graphic_shape(gr, None, "board solder-mask")?;
            let base_id = parse_uuid_node(gr).unwrap_or_else(|| {
                extracted
                    .first()
                    .map(|(id, _)| id.clone())
                    .unwrap_or_default()
            });
            let multi = extracted.len() > 1;
            for (id, shape) in extracted {
                mask_apertures.push(MaskAperture {
                    id,
                    net: None,
                    group_id: multi.then(|| base_id.clone()),
                    layer: layer.to_owned(),
                    shape,
                    expansion_nm: exp_nm,
                });
            }
        }
    }

    // Canonical deterministic sorts matching tools/rust_engine_kicad.py
    pads.sort_by(|a, b| (a.net, a.at, &a.id).cmp(&(b.net, b.at, &b.id)));
    holes.sort_by(|a, b| (a.at, &a.id).cmp(&(b.at, &b.id)));
    components.sort_by(|a, b| (&a.ref_des, &a.pad_numbers).cmp(&(&b.ref_des, &b.pad_numbers)));
    tracks.sort_by(|a, b| {
        (&a.layer, a.net, a.start, a.end, a.width_nm, a.locked, &a.id)
            .cmp(&(&b.layer, b.net, b.start, b.end, b.width_nm, b.locked, &b.id))
    });
    vias.sort_by(|a, b| (a.net, a.at, &a.id).cmp(&(b.net, b.at, &b.id)));
    rule_areas.sort_by(|a, b| a.id.cmp(&b.id));
    zones.sort_by(|a, b| (-a.priority, a.net, &a.id).cmp(&(-b.priority, b.net, &b.id)));
    graphics.sort_by(|a, b| (&a.layer, a.net, &a.id).cmp(&(&b.layer, b.net, &b.id)));
    mask_apertures.sort_by(|a, b| (&a.layer, &a.id).cmp(&(&b.layer, &b.id)));

    let mut nets: Vec<Net> = net_table
        .by_code
        .into_iter()
        .map(|(id, name)| Net { id, name })
        .collect();
    nets.sort_by(|a, b| (a.id, &a.name).cmp(&(b.id, &b.name)));

    if !pad_mask_expansions.is_empty() {
        bds.pad_mask_expansion_nm = pad_mask_expansions;
    }
    if !pad_to_die_length_nm.is_empty() {
        bds.pad_to_die_length_nm = pad_to_die_length_nm;
    }
    populate_netclass_assignments(
        &mut bds,
        pro_bytes,
        &nets,
        &layers.cu_layers,
        bounds,
        metadata.explicit_patterns,
    )?;

    let project_rules = pro_bytes
        .map(|b| {
            std::str::from_utf8(b)
                .map(str::to_owned)
                .map_err(|e| FormatError::invalid(format!(".kicad_pro UTF-8 error: {e}")))
        })
        .transpose()?;
    let custom_rules = dru_bytes
        .map(|b| {
            std::str::from_utf8(b)
                .map(str::to_owned)
                .map_err(|e| FormatError::invalid(format!(".kicad_dru UTF-8 error: {e}")))
        })
        .transpose()?;

    let mut input = Input {
        version: INPUT_VERSION,
        source_id: sha256_hex(source_bytes),
        layer: "F.Cu".to_owned(),
        layers: layers.cu_layers,
        bounds,
        rules: Rules::omitted_sentinel(),
        nets,
        pads,
        tracks,
        vias,
        rule_areas,
        max_expansions: if options.max_expansions == 0 {
            100_000
        } else {
            options.max_expansions
        },
        limits: Limits::default(),
        holes,
        board_outline,
        graphics,
        mask_apertures,
        board_design_settings: Some(bds),
        project_rules,
        custom_rules,
        effective_rules: None,
        zones,
        components,
        stackup,
        routing_options: None,
    };

    let centering_shift = center_exported_coordinates_if_needed(&mut input)?;
    Ok(ExportResult {
        input,
        centering_shift,
        has_copper_zones,
        has_teardrops,
    })
}
/// Extract only copper connectivity items (`cu_layers`, `nets`, `pads`, `tracks`, `vias`,
/// `graphics`, `zones` with `filled_polygon`s) from a `.kicad_pcb` without running
/// export-only prechecks (so `--nets` connectivity and refill verification work even when
/// `export` fell back to Python for copper text or curved `Edge.Cuts`).
pub struct CopperSnapshot {
    net_ties: BTreeMap<String, crate::model::NetTie>,
    pub layers: Vec<String>,
    pub nets: Vec<Net>,
    pub pads: Vec<Pad>,
    pub tracks: Vec<Track>,
    pub vias: Vec<Via>,
    pub graphics: Vec<CopperGraphic>,
    pub zones: Vec<Zone>,
    pub teardrop_zones: Vec<(u32, String, Vec<ZoneLayerFill>)>,
    pub jumper_pad_id_groups: Vec<(u32, Vec<String>)>,
}

pub fn parse_board_copper_snapshot(board_bytes: &[u8]) -> Result<CopperSnapshot, FormatError> {
    let text = std::str::from_utf8(board_bytes)
        .map_err(|e| FormatError::invalid(format!("board is not valid UTF-8: {e}")))?;
    let root = parse_single_root(text, false)?;
    copper_snapshot_from_root(&root)
}

pub(super) fn copper_snapshot_from_root(
    root: &SexprNode<'_>,
) -> Result<CopperSnapshot, FormatError> {
    let layers = parse_layers(root)?;
    let mut net_table = NetTable::new(root)?;

    let mut pads = Vec::new();
    let mut tracks = Vec::new();
    let mut vias = Vec::new();
    let mut graphics = Vec::new();
    let mut zones = Vec::new();
    let mut teardrop_zones = Vec::new();
    let mut jumper_pad_id_groups = Vec::new();
    let mut net_ties = BTreeMap::new();

    for fp in root
        .find_children("footprint")
        .chain(root.find_children("module"))
    {
        let (fp_at, fp_mdeg) = fp
            .find_child("at")
            .map(parse_at_node)
            .transpose()?
            .unwrap_or(([0, 0], 0));
        let fp_ref = footprint_ref_des(fp);
        let start_pad = pads.len();
        for pad_node in fp.find_children("pad") {
            let ch = pad_node.children();
            if ch.len() < 3 {
                continue;
            }
            let pad_num = ch[0].as_str().unwrap_or("");
            let attrib = ch[1].as_str().unwrap_or("");
            let pad_kind = ch[2].as_str().unwrap_or("");
            if attrib == "np_thru_hole" {
                continue;
            }
            let pad_net = net_table.resolve_net_node(pad_node)?;
            let raw_layers: Vec<&str> = pad_node
                .find_child("layers")
                .map(|n| n.children().iter().filter_map(|c| c.as_str()).collect())
                .unwrap_or_default();
            let expanded_layers = expand_pad_layer_tokens(&raw_layers, &layers.cu_layers);
            let pad_cu_layers: Vec<String> = layers
                .cu_layers
                .iter()
                .filter(|l| expanded_layers.contains(l))
                .cloned()
                .collect();
            if pad_cu_layers.is_empty() {
                continue;
            }
            let Some(pad_id) = parse_uuid_node(pad_node) else {
                continue;
            };
            let (local_at, pad_mdeg) = pad_node
                .find_child("at")
                .map(parse_at_node)
                .transpose()?
                .unwrap_or(([0, 0], 0));
            let pad_at = transform_pt(local_at, fp_at, fp_mdeg);
            let Some(size_node) = pad_node.find_child("size") else {
                continue;
            };
            let size = parse_xy_pair(size_node)?;
            let (drill, drill_offset) = parse_pad_drill(pad_node, pad_at, pad_mdeg)?;
            let shape = parse_pad_shape_node(
                pad_node,
                attrib,
                pad_kind,
                size,
                drill_offset,
                pad_at,
                pad_mdeg,
                &pad_cu_layers,
                false,
                &fp_ref,
                pad_num,
            )?;
            let zc = pad_node
                .find_child("zone_connect")
                .and_then(|n| n.children().first())
                .and_then(|n| n.as_str())
                .and_then(|s| parse_zone_connection_code(s).ok())
                .unwrap_or(PadZoneConnection::Inherited);
            pads.push(Pad {
                id: pad_id,
                net: pad_net,
                at: pad_at,
                shape,
                drill,
                layers: pad_cu_layers,
                local_clearance_nm: None,
                zone_connection: zc,
                thermal_gap_nm: None,
                thermal_spoke_width_nm: None,
                thermal_spoke_angle_mdeg: None,
                orientation_mdeg: pad_mdeg,
                footprint_ref: (!fp_ref.is_empty()).then(|| fp_ref.clone()),
                pad_number: (!pad_num.is_empty()).then(|| pad_num.to_owned()),
                fromto_id: None,
            });
        }
        jumper_pad_id_groups.extend(extract_footprint_jumper_groups(fp, &pads[start_pad..]));
        let start_graphic = graphics.len();
        for fp_g in fp.children() {
            let tag = fp_g.head().unwrap_or("");
            if !matches!(
                tag,
                "fp_line" | "fp_arc" | "fp_circle" | "fp_rect" | "fp_poly"
            ) {
                continue;
            }
            let Some(layer) = node_layer_name(fp_g) else {
                continue;
            };
            if layers.cu_set.contains(layer) {
                let net = net_table.resolve_net_node(fp_g)?;
                for (id, shape) in
                    parse_graphic_shape(fp_g, Some((fp_at, fp_mdeg)), "footprint copper")?
                {
                    graphics.push(CopperGraphic {
                        id,
                        net,
                        layer: layer.to_owned(),
                        shape,
                    });
                }
            }
        }
        if let Some(tie) = ties::read(fp, &fp_ref, &pads[start_pad..], &graphics[start_graphic..])?
        {
            if net_ties.insert(fp_ref, tie).is_some() {
                return Err(FormatError::unsupported("ambiguous net tie reference"));
            }
        }
    }

    for seg in root.find_children("segment") {
        let Some(layer) = node_layer_name(seg) else {
            continue;
        };
        if !layers.cu_set.contains(layer) {
            continue;
        }
        let net = net_table.resolve_net_node(seg)?;
        let start = parse_xy_pair(
            seg.find_child("start")
                .ok_or_else(|| FormatError::invalid("segment missing start"))?,
        )?;
        let end = parse_xy_pair(
            seg.find_child("end")
                .ok_or_else(|| FormatError::invalid("segment missing end"))?,
        )?;
        let w_str = seg
            .find_child("width")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
            .ok_or_else(|| FormatError::invalid("segment missing width"))?;
        let width_nm = parse_mm_to_nm(w_str, false)?;
        let id =
            parse_uuid_node(seg).ok_or_else(|| FormatError::invalid("segment missing uuid"))?;
        tracks.push(Track {
            id,
            net,
            start,
            end,
            width_nm,
            locked: is_locked_node(seg),
            layer: layer.to_owned(),
        });
    }

    for arc in root.find_children("arc") {
        let Some(layer) = node_layer_name(arc) else {
            continue;
        };
        if !layers.cu_set.contains(layer) {
            continue;
        }
        let net = net_table.resolve_net_node(arc)?;
        let start = parse_xy_pair(
            arc.find_child("start")
                .ok_or_else(|| FormatError::invalid("arc missing start"))?,
        )?;
        let mid = parse_xy_pair(
            arc.find_child("mid")
                .ok_or_else(|| FormatError::invalid("arc missing mid"))?,
        )?;
        let end = parse_xy_pair(
            arc.find_child("end")
                .ok_or_else(|| FormatError::invalid("arc missing end"))?,
        )?;
        let w_str = arc
            .find_child("width")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
            .ok_or_else(|| FormatError::invalid("arc missing width"))?;
        let width_nm = parse_mm_to_nm(w_str, false)?;
        let id = parse_uuid_node(arc).ok_or_else(|| FormatError::invalid("arc missing uuid"))?;
        graphics.push(CopperGraphic {
            id,
            net,
            layer: layer.to_owned(),
            shape: GraphicShape::Arc {
                start,
                mid,
                end,
                width_nm,
            },
        });
    }

    for via_node in root.find_children("via") {
        let net = net_table.resolve_net_node(via_node)?;
        let mut via = parse_via_node(via_node, &layers.cu_layers, true, true)?;
        via.net = net;
        vias.push(via);
    }

    for z in root.find_children("zone") {
        if z.find_child("keepout").is_some() {
            continue;
        }
        let zlayers = expand_zone_layers(z, &layers.cu_layers, &layers.cu_set)?;
        if zlayers.is_empty() {
            continue;
        }
        let net = net_table.resolve_net_node(z)?;
        let mut fills_by_layer: HashMap<String, Vec<OutlinePolygon>> = HashMap::new();
        for fp_node in z.find_children("filled_polygon") {
            let Some(flayer) = node_layer_name(fp_node) else {
                continue;
            };
            if !layers.cu_set.contains(flayer) {
                continue;
            }
            let Some(pts_node) = fp_node.find_child("pts") else {
                continue;
            };
            let mut pts = Vec::new();
            for xy in pts_node.find_children("xy") {
                pts.push(parse_xy_pair(xy)?);
            }
            let ring = simplify_ring(&pts);
            if ring.len() >= 3
                && !is_collinear_ring(&ring, true)
                && geometry::is_valid_closed_ring(&ring)
            {
                fills_by_layer
                    .entry(flayer.to_owned())
                    .or_default()
                    .push(OutlinePolygon {
                        outer: ring,
                        holes: Vec::new(),
                    });
            }
        }
        let mut layer_fills = Vec::new();
        for l in &zlayers {
            if let Some(fpolys) = fills_by_layer.remove(l) {
                if !fpolys.is_empty() {
                    layer_fills.push(ZoneLayerFill {
                        layer: l.clone(),
                        polygons: fpolys,
                    });
                }
            }
        }
        if is_teardrop_zone(z) {
            let net_name = net_table.by_code.get(&net).cloned().unwrap_or_default();
            teardrop_zones.push((net, net_name, layer_fills));
            continue;
        }
        let id =
            parse_uuid_node(z).unwrap_or_else(|| "00000000-0000-0000-0000-000000000000".to_owned());
        let outer = z
            .find_child("polygon")
            .and_then(|p| p.find_child("pts"))
            .map(|pts| parse_pts_ring(pts, "zone"))
            .transpose()?
            .unwrap_or_else(|| vec![[0, 0], [1, 0], [0, 1]]);
        let mut connection = ZoneConnection::Thermal;
        if let Some(cp) = z.find_child("connect_pads") {
            for sub in cp.children() {
                if let Some(s) = sub.as_str() {
                    connection = match s {
                        "yes" => ZoneConnection::Solid,
                        "no" => ZoneConnection::None,
                        "thru_hole_only" => ZoneConnection::ThtThermal,
                        _ => ZoneConnection::Thermal,
                    };
                }
            }
        }
        zones.push(Zone {
            id,
            name: None,
            net,
            layers: zlayers,
            outer,
            holes: Vec::new(),
            extra_polygons: Vec::new(),
            priority: 0,
            local_clearance_nm: 0,
            min_thickness_nm: 0,
            connection,
            thermal_gap_nm: 0,
            thermal_spoke_width_nm: 0,
            island_removal: ZoneIslandRemoval::Always,
            island_area_min_nm2: 10_000_000_000_000,
            fill_mode: ZoneFillMode::Polygon,
            filled: !layer_fills.is_empty(),
            refillable: true,
            locked: false,
            layer_fills,
        });
    }

    for gr in root.children() {
        let tag = gr.head().unwrap_or("");
        if !matches!(
            tag,
            "gr_line" | "gr_arc" | "gr_circle" | "gr_rect" | "gr_poly"
        ) {
            continue;
        }
        let Some(layer) = node_layer_name(gr) else {
            continue;
        };
        if layers.cu_set.contains(layer) {
            let net = net_table.resolve_net_node(gr)?;
            for (id, shape) in parse_graphic_shape(gr, None, "board copper")? {
                graphics.push(CopperGraphic {
                    id,
                    net,
                    layer: layer.to_owned(),
                    shape,
                });
            }
        }
    }

    let mut nets: Vec<Net> = net_table
        .by_code
        .into_iter()
        .map(|(id, name)| Net { id, name })
        .collect();
    nets.sort_by(|a, b| (a.id, &a.name).cmp(&(b.id, &b.name)));

    Ok(CopperSnapshot {
        net_ties,
        layers: layers.cu_layers,
        nets,
        pads,
        tracks,
        vias,
        graphics,
        zones,
        teardrop_zones,
        jumper_pad_id_groups,
    })
}

/// Detect refill-generated teardrop zones on nets outside `selected_net_names`.
pub fn detect_unselected_refill_teardrops(
    saved_board_bytes: &[u8],
    selected_net_names: &BTreeSet<String>,
) -> Result<Vec<String>, FormatError> {
    let snap = parse_board_copper_snapshot(saved_board_bytes)?;
    let mut outside = BTreeSet::new();
    for (_net_id, net_name, _fills) in snap.teardrop_zones {
        if !net_name.is_empty() && !selected_net_names.contains(&net_name) {
            outside.insert(net_name);
        }
    }
    Ok(outside.into_iter().collect())
}

/// Extract measured zone fills and deterministic refill teardrops shifted by `shift`
/// (from native board coordinates into the request's centered coordinate frame).
pub fn extract_refilled_copper(
    saved_board_bytes: &[u8],
    shift: [i64; 2],
) -> Result<RefilledCopperData, FormatError> {
    Ok(refilled_copper(
        parse_board_copper_snapshot(saved_board_bytes)?,
        shift,
    ))
}

/// A refill used as routing input must describe this exact draft. Regenerated
/// teardrops have no stable UUID, so restore their net IDs by name before
/// ordering and assigning synthetic IDs in the request's coordinate frame.
pub fn extract_route_refill(
    saved_board_bytes: &[u8],
    shift: [i64; 2],
    input: &Input,
    plan: &Output,
) -> Result<RefilledCopperData, FormatError> {
    let mut saved = checked_route_snapshot(saved_board_bytes, input, plan)?;
    ties::check_input(input, &saved, shift)?;
    if !saved.teardrop_zones.is_empty() {
        let codes: HashMap<_, _> = input.nets.iter().map(|n| (&n.name, n.id)).collect();
        for (net, name, _) in &mut saved.teardrop_zones {
            *net = *codes.get(name).ok_or_else(|| {
                FormatError::native_validation(format!("unexpected refill teardrop net {name:?}"))
            })?;
        }
    }
    Ok(refilled_copper(saved, shift))
}

fn refilled_copper(snap: CopperSnapshot, shift: [i64; 2]) -> RefilledCopperData {
    let shift_ring = |ring: &mut [Point]| {
        for p in ring {
            p[0] += shift[0];
            p[1] += shift[1];
        }
    };
    let mut zones: BTreeMap<String, Vec<ZoneLayerFill>> = BTreeMap::new();
    for mut z in snap.zones {
        for lf in &mut z.layer_fills {
            for poly in &mut lf.polygons {
                shift_ring(&mut poly.outer);
                for h in &mut poly.holes {
                    shift_ring(h);
                }
            }
        }
        zones.insert(z.id, z.layer_fills);
    }
    let mut teardrops: Vec<CopperGraphic> = Vec::new();
    for (net, _name, mut fills) in snap.teardrop_zones {
        for lf in &mut fills {
            for poly in &mut lf.polygons {
                shift_ring(&mut poly.outer);
                for h in &mut poly.holes {
                    shift_ring(h);
                }
                teardrops.push(CopperGraphic {
                    id: String::new(),
                    net,
                    layer: lf.layer.clone(),
                    shape: GraphicShape::Polygon {
                        outer: poly.outer.clone(),
                        holes: poly.holes.clone(),
                        width_nm: 0,
                        filled: true,
                    },
                });
            }
        }
    }
    teardrops.sort_by(|a, b| {
        let (ao, ah) = match &a.shape {
            GraphicShape::Polygon { outer, holes, .. } => (outer.as_slice(), holes.as_slice()),
            _ => (&[][..], &[][..]),
        };
        let (bo, bh) = match &b.shape {
            GraphicShape::Polygon { outer, holes, .. } => (outer.as_slice(), holes.as_slice()),
            _ => (&[][..], &[][..]),
        };
        (a.net, &a.layer, ao, ah).cmp(&(b.net, &b.layer, bo, bh))
    });
    for (index, item) in teardrops.iter_mut().enumerate() {
        item.id = uuid_v5(
            &UUID_NAMESPACE_OID,
            format!("kicad-route/refill-teardrop/{index}").as_bytes(),
        );
    }
    RefilledCopperData { zones, teardrops }
}

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
        }
    }
    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }
    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            if ra < rb {
                self.parent[rb] = ra;
            } else {
                self.parent[ra] = rb;
            }
        }
    }
}

fn copper_components_by_uuid(
    snap: &CopperSnapshot,
) -> (HashMap<String, String>, HashMap<String, (String, usize)>) {
    let net_name_map: HashMap<u32, String> =
        snap.nets.iter().map(|n| (n.id, n.name.clone())).collect();
    let mut item_nets: HashMap<String, String> = HashMap::new();
    let mut per_net_items: HashMap<u32, Vec<(String, Copper<'_>, (Point, Point))>> = HashMap::new();

    let mut per_net_pad_idx: HashMap<u32, HashMap<String, usize>> = HashMap::new();

    for p in &snap.pads {
        if p.net == 0 {
            continue;
        }
        let nname = net_name_map.get(&p.net).cloned().unwrap_or_default();
        item_nets.insert(p.id.clone(), nname);
        let c = Copper::Pad(p);
        let list = per_net_items.entry(p.net).or_default();
        let idx = list.len();
        list.push((p.id.clone(), c, c.copper_bounds()));
        per_net_pad_idx
            .entry(p.net)
            .or_default()
            .insert(p.id.clone(), idx);
    }
    for t in &snap.tracks {
        if t.net == 0 {
            continue;
        }
        let nname = net_name_map.get(&t.net).cloned().unwrap_or_default();
        item_nets.insert(t.id.clone(), nname);
        let c = Copper::Track(t);
        per_net_items
            .entry(t.net)
            .or_default()
            .push((t.id.clone(), c, c.copper_bounds()));
    }
    for v in &snap.vias {
        if v.net == 0 {
            continue;
        }
        let nname = net_name_map.get(&v.net).cloned().unwrap_or_default();
        item_nets.insert(v.id.clone(), nname);
        let c = Copper::Via(v);
        per_net_items
            .entry(v.net)
            .or_default()
            .push((v.id.clone(), c, c.copper_bounds()));
    }
    for g in &snap.graphics {
        if g.net == 0 {
            continue;
        }
        let nname = net_name_map.get(&g.net).cloned().unwrap_or_default();
        item_nets.insert(g.id.clone(), nname);
        let c = Copper::Graphic(g);
        per_net_items
            .entry(g.net)
            .or_default()
            .push((g.id.clone(), c, c.copper_bounds()));
    }
    for z in &snap.zones {
        if z.net == 0 {
            continue;
        }
        let nname = net_name_map.get(&z.net).cloned().unwrap_or_default();
        item_nets.insert(z.id.clone(), nname);
        for lf in &z.layer_fills {
            if let Some(l_idx) = snap.layers.iter().position(|l| l == &lf.layer) {
                for poly in &lf.polygons {
                    let c = Copper::ZoneFill {
                        layer_idx: l_idx,
                        zone: z,
                        poly,
                    };
                    per_net_items.entry(z.net).or_default().push((
                        String::new(),
                        c,
                        c.copper_bounds(),
                    ));
                }
            }
        }
    }

    let mut components: HashMap<String, (String, usize)> = HashMap::new();
    let mut comp_offset = 0usize;
    for (net_id, items) in per_net_items {
        let nname = net_name_map.get(&net_id).cloned().unwrap_or_default();
        let mut uf = UnionFind::new(items.len());
        if let Some(pad_idx_map) = per_net_pad_idx.get(&net_id) {
            for (g_net, members) in &snap.jumper_pad_id_groups {
                if *g_net != net_id {
                    continue;
                }
                let mut first: Option<usize> = None;
                for pid in members {
                    if let Some(&idx) = pad_idx_map.get(pid) {
                        if let Some(root_idx) = first {
                            uf.union(root_idx, idx);
                        } else {
                            first = Some(idx);
                        }
                    }
                }
            }
        }
        for i in 0..items.len() {
            let (_, ci, (alo, ahi)) = items[i];
            for j in (i + 1)..items.len() {
                if uf.find(i) == uf.find(j) {
                    continue;
                }
                let (_, cj, (blo, bhi)) = items[j];
                if alo[0] <= bhi[0]
                    && blo[0] <= ahi[0]
                    && alo[1] <= bhi[1]
                    && blo[1] <= ahi[1]
                    && ci.touches(cj, &snap.layers, |_, _| true)
                {
                    uf.union(i, j);
                }
            }
        }
        for (i, (uid, _, _)) in items.iter().enumerate() {
            if !uid.is_empty() {
                components.insert(uid.clone(), (nname.clone(), comp_offset + uf.find(i)));
            }
        }
        comp_offset += items.len();
    }
    (item_nets, components)
}

/// Check the exact plan against the bytes we will publish. KiCad can assign an
/// entire connected component to another net during refill without a DRC error.
/// Net codes are local to a load, so compare the names on each UUID.
fn checked_route_snapshot(
    saved_board_bytes: &[u8],
    input: &Input,
    plan: &Output,
) -> Result<CopperSnapshot, FormatError> {
    let saved = parse_board_copper_snapshot(saved_board_bytes)?;
    let requested_names: HashMap<_, _> = input.nets.iter().map(|n| (n.id, &n.name)).collect();
    let saved_names: HashMap<_, _> = saved.nets.iter().map(|n| (n.id, &n.name)).collect();
    // Curved traces are exported as arcs. Other graphics may be synthetic
    // obstacles, e.g. individual strokes of one copper text object.
    let arc = |g: &&CopperGraphic| matches!(g.shape, GraphicShape::Arc { .. });
    let mut expected = HashMap::new();
    for (id, net) in input
        .tracks
        .iter()
        .chain(&plan.added_tracks)
        .map(|t| (&t.id, t.net))
        .chain(
            input
                .vias
                .iter()
                .chain(&plan.added_vias)
                .map(|v| (&v.id, v.net)),
        )
        .chain(input.graphics.iter().filter(arc).map(|g| (&g.id, g.net)))
    {
        let name = requested_names.get(&net).ok_or_else(|| {
            FormatError::native_validation(format!("unknown requested net for copper {id}"))
        })?;
        if expected.insert(id, *name).is_some() {
            return Err(FormatError::native_validation(format!(
                "duplicate copper {id}"
            )));
        }
    }
    for (id, net) in saved
        .tracks
        .iter()
        .map(|t| (&t.id, t.net))
        .chain(saved.vias.iter().map(|v| (&v.id, v.net)))
        .chain(saved.graphics.iter().filter(arc).map(|g| (&g.id, g.net)))
    {
        let intended = expected.remove(id).ok_or_else(|| {
            FormatError::native_validation(format!("unexpected or duplicate saved copper {id}"))
        })?;
        let actual = saved_names.get(&net).ok_or_else(|| {
            FormatError::native_validation(format!("unknown saved net for copper {id}"))
        })?;
        if *actual != intended {
            return Err(FormatError::native_validation(format!(
                "saved copper {id} changed net from {intended:?} to {actual:?}"
            )));
        }
    }
    if let Some(id) = expected.keys().min() {
        return Err(FormatError::native_validation(format!(
            "saved board is missing copper {id}"
        )));
    }
    Ok(saved)
}

/// Validate the copper assignments and connectivity of a publication candidate.
pub fn verify_saved_route(
    before_board_bytes: &[u8],
    saved_board_bytes: &[u8],
    before_opens_by_uuid: &[(String, String)],
    after_opens_by_uuid: &[(String, String)],
    selected_names: Option<&BTreeSet<String>>,
    input: &Input,
    plan: &Output,
) -> Result<(), FormatError> {
    let saved = checked_route_snapshot(saved_board_bytes, input, plan)?;
    ties::check_saved(before_board_bytes, &saved, Some(input))?;
    verify_snapshot_connectivity(
        before_board_bytes,
        &saved,
        before_opens_by_uuid,
        after_opens_by_uuid,
        selected_names,
    )
}

/// Pure-Rust parity with `tools/rust_engine_kicad.py::_verify_saved_connectivity`.
/// Checks that full-board runs have zero open connections, and `--nets` partial runs
/// preserve every previously connected unselected component while connecting all selected nets.
pub fn verify_saved_connectivity(
    before_board_bytes: &[u8],
    saved_board_bytes: &[u8],
    before_opens_by_uuid: &[(String, String)],
    after_opens_by_uuid: &[(String, String)],
    selected_names: Option<&BTreeSet<String>>,
) -> Result<(), FormatError> {
    let after_snap = parse_board_copper_snapshot(saved_board_bytes)?;
    ties::check_saved(before_board_bytes, &after_snap, None)?;
    verify_snapshot_connectivity(
        before_board_bytes,
        &after_snap,
        before_opens_by_uuid,
        after_opens_by_uuid,
        selected_names,
    )
}

fn verify_snapshot_connectivity(
    before_board_bytes: &[u8],
    after_snap: &CopperSnapshot,
    before_opens_by_uuid: &[(String, String)],
    after_opens_by_uuid: &[(String, String)],
    selected_names: Option<&BTreeSet<String>>,
) -> Result<(), FormatError> {
    let (new_nets, new_groups) = copper_components_by_uuid(after_snap);

    let count_opens = |pairs: &[(String, String)],
                       nets_map: &HashMap<String, String>|
     -> Result<BTreeMap<String, usize>, FormatError> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for (u0, u1) in pairs {
            let n0 = nets_map.get(u0);
            let n1 = nets_map.get(u1);
            match (n0, n1) {
                (Some(a), Some(b)) if !a.is_empty() && a == b => {
                    *counts.entry(a.clone()).or_insert(0) += 1;
                }
                _ => {
                    return Err(FormatError::native_validation(
                        "cannot identify the native net of an open connection",
                    ));
                }
            }
        }
        Ok(counts)
    };

    let Some(selected) = selected_names else {
        if !after_opens_by_uuid.is_empty() {
            return Err(FormatError::native_validation(format!(
                "native connectivity still has {} open connections",
                after_opens_by_uuid.len()
            )));
        }
        // Also verify pad connectivity per net in our copper union-find.
        let mut pad_group: HashMap<u32, usize> = HashMap::new();
        for p in &after_snap.pads {
            if p.net == 0 {
                continue;
            }
            if let Some((_, g)) = new_groups.get(&p.id) {
                if let Some(&prev) = pad_group.get(&p.net) {
                    if prev != *g {
                        let net_label = after_snap
                            .nets
                            .iter()
                            .find(|n| n.id == p.net)
                            .map_or("", |n| n.name.as_str());
                        return Err(FormatError::native_validation(format!(
                            "native connectivity still has open connections on net {net_label:?}"
                        )));
                    }
                } else {
                    pad_group.insert(p.net, *g);
                }
            }
        }
        return Ok(());
    };

    let before_snap = parse_board_copper_snapshot(before_board_bytes)?;
    let (old_nets, old_groups) = copper_components_by_uuid(&before_snap);
    let before_opens = count_opens(before_opens_by_uuid, &old_nets)?;
    let after_opens = count_opens(after_opens_by_uuid, &new_nets)?;

    let saved_names: BTreeSet<String> = after_snap
        .nets
        .iter()
        .filter(|n| n.id > 0)
        .map(|n| n.name.clone())
        .collect();
    if !selected.is_subset(&saved_names) {
        return Err(FormatError::native_validation(
            "saved board is missing selected nets",
        ));
    }

    for (name, &after_cnt) in &after_opens {
        let before_cnt = before_opens.get(name).copied().unwrap_or(0);
        if after_cnt > before_cnt && !selected.contains(name) {
            return Err(FormatError::native_validation(format!(
                "native DRC reports new open connections on excluded net {name}"
            )));
        }
    }

    // Group old items by (net_name, old_component_id), then verify all items in each old
    // unselected component still map to a single component in `new_groups`.
    let mut old_buckets: HashMap<(String, usize), Vec<String>> = HashMap::new();
    for (uid, (net, comp)) in &old_groups {
        if !selected.contains(net) {
            old_buckets
                .entry((net.clone(), *comp))
                .or_default()
                .push(uid.clone());
        }
    }
    for ((net, _), uids) in old_buckets {
        let mut target_comp: Option<usize> = None;
        for uid in uids {
            let Some((new_net, nc)) = new_groups.get(&uid) else {
                return Err(FormatError::native_validation(format!(
                    "native connectivity lost an original connection on {net}"
                )));
            };
            if new_net != &net {
                return Err(FormatError::native_validation(format!(
                    "native connectivity lost an original connection on {net}"
                )));
            }
            if let Some(prev) = target_comp {
                if prev != *nc {
                    return Err(FormatError::native_validation(format!(
                        "native connectivity lost an original connection on {net}"
                    )));
                }
            } else {
                target_comp = Some(*nc);
            }
        }
    }

    for name in selected {
        if after_opens.get(name).copied().unwrap_or(0) > 0 {
            return Err(FormatError::native_validation(
                "native DRC still reports open connections on selected nets",
            ));
        }
    }
    let mut sel_groups: HashMap<String, usize> = HashMap::new();
    for p in &after_snap.pads {
        if p.net == 0 {
            continue;
        }
        let Some((net_name, grp)) = new_groups.get(&p.id) else {
            continue;
        };
        if selected.contains(net_name) {
            if let Some(&prev) = sel_groups.get(net_name) {
                if prev != *grp {
                    return Err(FormatError::native_validation(
                        "native connectivity still has open connections on selected nets",
                    ));
                }
            } else {
                sel_groups.insert(net_name.clone(), *grp);
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairConv {
    UnderscorePN,
    PlusMinus,
    BarePN,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairRole {
    Pos,
    Neg,
}

fn classify_pair_name(name: &str) -> Option<(String, PairConv, PairRole)> {
    let (prefix, leaf) = match name.rfind('/') {
        Some(idx) => (&name[..=idx], &name[idx + 1..]),
        None => ("", name),
    };
    if leaf.starts_with("Net-(") || name.starts_with("Net-(") {
        return None;
    }
    for (suffix, conv, role) in [
        ("_P", PairConv::UnderscorePN, PairRole::Pos),
        ("_N", PairConv::UnderscorePN, PairRole::Neg),
        ("+", PairConv::PlusMinus, PairRole::Pos),
        ("-", PairConv::PlusMinus, PairRole::Neg),
        ("P", PairConv::BarePN, PairRole::Pos),
        ("N", PairConv::BarePN, PairRole::Neg),
    ] {
        if let Some(stem) = leaf.strip_suffix(suffix) {
            if !stem.is_empty() {
                return Some((format!("{prefix}{stem}"), conv, role));
            }
        }
    }
    None
}

/// Resolve differential-pair coupled nets matching KiCad `DpCoupledNet` suffix semantics
/// (`_P`/`_N`, `+`/`-`, `P`/`N`), returning a symmetric partner map (`net <-> partner`).
pub fn resolve_dp_coupled_nets(
    nets: &[Net],
    explicit_pairs: &[[String; 2]],
    diff_pairs_auto: bool,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for pair in explicit_pairs {
        out.insert(pair[0].clone(), pair[1].clone());
        out.insert(pair[1].clone(), pair[0].clone());
    }
    if !diff_pairs_auto {
        return out;
    }
    let mut groups: BTreeMap<(String, u8), (Option<&str>, Option<&str>)> = BTreeMap::new();
    for n in nets {
        if n.id == 0 {
            continue;
        }
        if let Some((stem, conv, role)) = classify_pair_name(&n.name) {
            let ck = match conv {
                PairConv::UnderscorePN => 0u8,
                PairConv::PlusMinus => 1u8,
                PairConv::BarePN => 2u8,
            };
            let entry = groups.entry((stem, ck)).or_insert((None, None));
            match role {
                PairRole::Pos => entry.0 = Some(&n.name),
                PairRole::Neg => entry.1 = Some(&n.name),
            }
        }
    }
    for (_, (p, n)) in groups {
        if let (Some(pn), Some(nn)) = (p, n) {
            out.insert(pn.to_owned(), nn.to_owned());
            out.insert(nn.to_owned(), pn.to_owned());
        }
    }
    out
}

/// Verify added track widths and via diameters/drills against resolved `EffectiveRules`
/// and `DpCoupledNet` semantics.
pub fn verify_added_copper_sizes(
    input: &Input,
    eff_rules: &EffectiveRules,
    added_tracks: &[Track],
    added_vias: &[Via],
    routed_pairs: &[crate::model::RoutedPair],
) -> Result<(), FormatError> {
    let opts = input.routing_options.as_ref();
    let explicit_pairs: &[[String; 2]] = opts.map_or(&[], |o| o.explicit_pairs.as_slice());
    let diff_auto =
        opts.is_some_and(|o| o.diff_pairs_mode == Some(crate::model::DiffPairsMode::Auto));
    let coupled = resolve_dp_coupled_nets(&input.nets, explicit_pairs, diff_auto);
    let mut pair_nets = BTreeSet::new();
    for p in routed_pairs {
        if explicit_pairs
            .iter()
            .any(|e| e[0] == p.pos_name && e[1] == p.neg_name)
            || (diff_auto && coupled.get(&p.pos_name) == Some(&p.neg_name))
        {
            pair_nets.insert(p.pos_net);
            pair_nets.insert(p.neg_net);
        }
    }
    let stack = input.active_layers();
    for t in added_tracks {
        let nr = eff_rules.net(t.net);
        let floor = if pair_nets.contains(&t.net) && nr.diff_pair_width_nm > 0 {
            nr.diff_pair_width_nm
                .max(eff_rules.minimums.min_track_width_nm)
        } else {
            eff_rules
                .track_width_for(t.net, &t.layer)
                .map_err(|f| FormatError::native_validation(f.reason))?
        };
        if floor <= 0 {
            return Err(FormatError::unsupported(format!(
                "KiCad supplied no positive track width for net {}",
                t.net
            )));
        }
        if t.width_nm < floor {
            return Err(FormatError::native_validation(format!(
                "track {} width {} nm below netclass floor {} nm",
                t.id, t.width_nm, floor
            )));
        }
    }
    for v in added_vias {
        let s_idx = stack.iter().position(|l| l == &v.start_layer);
        let e_idx = stack.iter().position(|l| l == &v.end_layer);
        let span: &[String] = match (s_idx, e_idx) {
            (Some(s), Some(e)) if s < e => &stack[s..=e],
            _ => {
                return Err(FormatError::invalid(format!(
                    "via {} has invalid layer span {}..{}",
                    v.id, v.start_layer, v.end_layer
                )));
            }
        };
        let (req_diam, req_drill) = eff_rules
            .via_dims_for(v.net, v.kind == ViaKind::Micro, span)
            .map_err(|f| FormatError::native_validation(f.reason))?;
        let _ = DruItemKind::Via;
        if req_diam <= 0 || req_drill <= 0 {
            return Err(FormatError::unsupported(format!(
                "KiCad supplied no positive via dimensions for net {}",
                v.net
            )));
        }
        if v.diameter_nm < req_diam {
            return Err(FormatError::native_validation(format!(
                "via {} diameter {} nm below netclass floor {} nm",
                v.id, v.diameter_nm, req_diam
            )));
        }
        if v.drill_nm < req_drill {
            return Err(FormatError::native_validation(format!(
                "via {} drill {} nm below netclass floor {} nm",
                v.id, v.drill_nm, req_drill
            )));
        }
    }
    Ok(())
}

/// Match explicit island flags to the checked, centered KiCad polygons.
/// One DRC location can represent several islands. Never choose by location.
pub(crate) fn isolated_fills(
    bytes: &[u8],
    shift: Point,
    fills: &BTreeMap<String, Vec<ZoneLayerFill>>,
    expected: &BTreeMap<String, usize>,
) -> Option<std::collections::BTreeSet<(String, String, usize)>> {
    let root = parse_single_root(std::str::from_utf8(bytes).ok()?, false).ok()?;
    let mut result = std::collections::BTreeSet::new();
    let mut counts = BTreeMap::<String, usize>::new();
    // Index by borrowed coordinates. Scanning a whole layer for each
    // marker can otherwise be quadratic in the number of disconnected fills.
    let mut index = BTreeMap::new();
    for id in expected.keys() {
        for layer in fills.get(id)? {
            let mut rings = BTreeMap::new();
            for (i, p) in layer.polygons.iter().enumerate() {
                if p.holes.is_empty() {
                    rings
                        .entry(p.outer.as_slice())
                        .and_modify(|slot| *slot = None)
                        .or_insert(Some(i));
                }
            }
            if index
                .insert((id.as_str(), layer.layer.as_str()), rings)
                .is_some()
            {
                return None;
            }
        }
    }
    for z in root.find_children("zone") {
        for f in z.find_children("filled_polygon") {
            let mut markers = f.find_children("island");
            let Some(marker) = markers.next() else {
                continue;
            };
            if markers.next().is_some() || marker.children().len() != 1 {
                return None;
            }
            match marker.children().first()?.as_str()? {
                "yes" => {}
                "no" => continue,
                _ => return None,
            }
            let id = parse_uuid_node(z)?;
            let layer = node_layer_name(f)?;
            let rings = index.get(&(id.as_str(), layer))?;
            let mut points = Vec::new();
            for xy in f.find_child("pts")?.find_children("xy") {
                let mut p = parse_xy_pair(xy).ok()?;
                for i in 0..2 {
                    p[i] = p[i].checked_add(shift[i])?;
                }
                points.push(p);
            }
            let ring = simplify_ring(&points);
            let i = (*rings.get(ring.as_slice())?)?;
            if !result.insert((id.clone(), layer.to_owned(), i)) {
                return None;
            }
            let n = counts.entry(id.clone()).or_default();
            *n += 1;
            if *n > *expected.get(&id)? {
                return None;
            }
        }
    }
    (!result.is_empty() && &counts == expected).then_some(result)
}
