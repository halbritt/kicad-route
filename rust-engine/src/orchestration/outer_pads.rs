//! KiCad can expand an NPTH pad's F&B.Cu selector to *.Cu on a
//! two-layer stack. That changes which layers the pad uses if inner
//! layers are added later. Construct a proposal, never a final edit.
//! The caller must refill and save it in a fresh KiCad project and
//! reproduce the entire graded board byte for byte.

use super::{apply, export, FormatError, SavedBeforeDrc};
use crate::kicad_format::sexpr::{parse_single_root, SexprNode, Span};
use crate::model::canonical_uuid;
use std::collections::{BTreeMap, BTreeSet};

fn id<'a>(node: &'a SexprNode<'_>) -> Option<&'a str> {
    let mut fields = node
        .find_children("uuid")
        .chain(node.find_children("tstamp"));
    let [value] = fields.next()?.children() else {
        return None;
    };
    let name = value.as_str()?;
    (fields.next().is_none() && canonical_uuid(name)).then_some(name)
}

fn mechanical(pad: &SexprNode<'_>) -> bool {
    pad.children().get(1).and_then(SexprNode::as_str) == Some("np_thru_hole")
}

fn selector(node: &SexprNode<'_>, token: &str) -> Option<Span> {
    let layers = node.find_child("layers")?;
    layers
        .children()
        .iter()
        .find(|s| s.as_str() == Some(token))
        .map(|n| n.span)
}

// A save that migrates a numbered net table to named references still
// writes tracks in the old net order. On reopening, KiCad assigns numbers
// as it discovers the names. Stage that save for a second full grade
// before attempting the byte-identical outer pad check.
pub(super) fn migrating_route_order(source: &[u8], saved: &[u8]) -> bool {
    fn migration(source: &str, saved: &str) -> Option<bool> {
        if !source.contains("F&B.Cu") || !source.contains("np_thru_hole") {
            return None;
        }
        let root = parse_single_root(source, false).ok()?;
        if !root.find_children("net").any(|n| {
            matches!(n.children(), [number, _] if number.as_str().is_some_and(|x| x.parse::<u32>().is_ok()))
        }) || !root.find_children("footprint").any(|fp| {
            fp.find_children("pad").any(|p| mechanical(p) && selector(p, "F&B.Cu").is_some())
        }) {
            return None;
        }
        drop(root);
        let current = parse_single_root(saved, false).ok()?;
        Some(
            current.find_child("net").is_none()
                && (current.find_child("segment").is_some() || current.find_child("via").is_some()),
        )
    }
    std::str::from_utf8(source)
        .ok()
        .zip(std::str::from_utf8(saved).ok())
        .and_then(|(source, saved)| migration(source, saved))
        .unwrap_or(false)
}

// Keep the bytes of each complete route object, including its UUID.
// KiCad interleaves segments and vias by net. Only adjacent route
// records can trade places. All separating bytes, fill polygons and
// other objects must match in their original positions.
pub(super) fn same_route_records(first: &[u8], second: &[u8]) -> bool {
    #[derive(PartialEq)]
    struct Records<'a> {
        fixed: Vec<&'a [u8]>,
        routes: BTreeMap<String, (usize, &'a [u8])>,
    }
    fn records(data: &[u8]) -> Option<Records<'_>> {
        let root = parse_single_root(std::str::from_utf8(data).ok()?, false).ok()?;
        if root.head() != Some("kicad_pcb") {
            return None;
        }
        let mut out = Records {
            fixed: Vec::new(),
            routes: BTreeMap::new(),
        };
        let mut last = 0;
        let mut block = 0;
        for (i, node) in root.children().iter().enumerate() {
            if !matches!(node.head(), Some("segment" | "via")) {
                block = i + 1;
                continue;
            }
            let span = node.span;
            out.fixed.push(&data[last..span.start]);
            if out
                .routes
                .insert(id(node)?.to_owned(), (block, &data[span.start..span.end]))
                .is_some()
            {
                return None;
            }
            last = span.end;
        }
        out.fixed.push(&data[last..]);
        (!out.routes.is_empty()).then_some(out)
    }
    first.len() == second.len()
        && records(first)
            .zip(records(second))
            .is_some_and(|(a, b)| a == b)
}

// A save following a net table migration can also omit redundant
// vertices of a filled contour. Treat that observation as provisional.
// It needs one *more* full grade, this time with zero byte differences,
// before the independent outer-layer pad check.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Regrade {
    NetOrder,
    StableFill,
}

impl Regrade {
    pub(super) fn detail(self) -> &'static str {
        match self {
            Self::NetOrder => "regraded native net order migration with exact route records",
            Self::StableFill => "confirmed byte-stable refill after collinear vertex removal",
        }
    }

    pub(super) fn check(self, first: &[u8], second: &[u8]) -> Result<Option<Self>, &'static str> {
        match self {
            Self::NetOrder if same_route_records(first, second) => Ok(None),
            Self::NetOrder if trimmed_fill(first, second) == Some(true) => {
                Ok(Some(Self::StableFill))
            }
            Self::NetOrder => {
                Err("native net order migration changed the board beyond route ordering")
            }
            Self::StableFill if first == second => Ok(None),
            Self::StableFill => Err("native fill changed again after collinear vertex removal"),
        }
    }
}

fn trimmed_fill(first: &[u8], second: &[u8]) -> Option<bool> {
    fn spans(bytes: &[u8]) -> Option<Vec<Span>> {
        let root = parse_single_root(std::str::from_utf8(bytes).ok()?, false).ok()?;
        let mut spans = Vec::new();
        for zone in root.find_children("zone") {
            for fill in zone.find_children("filled_polygon") {
                let mut lists = fill.find_children("pts");
                spans.push(lists.next()?.span);
                if lists.next().is_some() {
                    return None;
                }
            }
        }
        Some(spans)
    }

    let before = spans(first)?;
    let after = spans(second)?;
    if before.len() != after.len() {
        return None;
    }
    // This temporary copy is only for the byte and ordering comparison.
    // The next native call always receives KiCad's own untouched save.
    let mut comparable = Vec::new();
    let mut start = 0;
    for (a, b) in before.into_iter().zip(after) {
        let old = &first[a.start..a.end];
        let new = &second[b.start..b.end];
        if old == new {
            continue;
        }
        if !removed_only_interior_points(old, new)? {
            return None;
        }
        comparable.extend_from_slice(&first[start..a.start]);
        comparable.extend_from_slice(new);
        start = a.end;
    }
    if start == 0 {
        return None;
    }
    comparable.extend_from_slice(&first[start..]);
    Some(same_route_records(&comparable, second))
}

fn removed_only_interior_points(old: &[u8], new: &[u8]) -> Option<bool> {
    // Restrict this proof to KiCad's plain, integral-nanometre xy records.
    // Bounds on both coordinates leave room in i128 for the products.
    fn coord(s: &str) -> Option<i128> {
        let magnitude = s.strip_prefix('-').unwrap_or(s);
        let digits = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
        let ok = match magnitude.split_once('.') {
            Some((a, b)) => digits(a) && digits(b) && b.len() <= 6,
            None => digits(magnitude),
        };
        if !ok || magnitude.len() > 11 {
            return None;
        }
        let nm = crate::kicad_format::parse_mm_to_nm(s, true).ok()?;
        Some(i128::from(i32::try_from(nm).ok()?))
    }

    fn points(list: &[u8]) -> Option<Vec<(&str, i128, i128)>> {
        let mut rest = std::str::from_utf8(list)
            .ok()?
            .strip_prefix("(pts")?
            .strip_suffix(')')?;
        let mut points = Vec::new();
        while !rest.is_empty() {
            let next = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
            if next.is_empty() {
                break;
            }
            if rest.len() == next.len() {
                return None;
            }
            let (record, tail) = next.strip_prefix("(xy ")?.split_once(')')?;
            let (x, y) = record.split_once(' ')?;
            points.push((record, coord(x)?, coord(y)?));
            rest = tail;
        }
        (points.len() >= 3).then_some(points)
    }

    let first = points(old)?;
    let second = points(new)?;
    if first.len() <= second.len() || first.first() != second.first() {
        return None;
    }
    let mut i = 1;
    for expected in &second[1..] {
        if first.get(i)? != expected {
            // Accept a single skipped vertex only between two retained
            // neighbours, never across a seam, cusp or repeated point.
            if first.get(i + 1)? != expected {
                return None;
            }
            let (_, ax, ay) = first[i - 1];
            let (_, bx, by) = first[i];
            let (_, cx, cy) = first[i + 1];
            let (u, v) = (bx - ax, by - ay);
            let (s, t) = (cx - bx, cy - by);
            if u * t != v * s || u * s + v * t <= 0 {
                return None;
            }
            i += 1;
        }
        i += 1;
    }
    Some(i == first.len())
}

pub(super) fn propose(source: &[u8], saved: &[u8]) -> Result<Option<Vec<u8>>, &'static str> {
    let original = std::str::from_utf8(source).map_err(|_| "invalid source encoding")?;
    if !original.contains("F&B.Cu") || !original.contains("np_thru_hole") {
        return Ok(None);
    }
    let root =
        parse_single_root(original, false).map_err(|_| "cannot inspect source pad layers")?;
    let mut pads = BTreeMap::new();
    for fp in root.find_children("footprint") {
        let owner = id(fp);
        for pad in fp
            .find_children("pad")
            .filter(|p| mechanical(p) && selector(p, "F&B.Cu").is_some())
        {
            let owner = owner.ok_or("missing footprint identity for outer-layer pad")?;
            let key = id(pad).ok_or("missing outer-layer pad identity")?;
            if pads
                .insert(key.to_owned(), Some(owner.to_owned()))
                .is_some()
            {
                return Err("duplicate outer-layer pad identity");
            }
        }
    }
    if pads.is_empty() {
        return Ok(None);
    }
    let settings: BTreeSet<_> = root
        .find_child("setup")
        .into_iter()
        .flat_map(|n| n.children())
        .filter_map(SexprNode::head)
        .map(str::to_owned)
        .collect();
    drop(root);
    let text = std::str::from_utf8(saved).map_err(|_| "invalid KiCad save encoding")?;
    let canonical =
        parse_single_root(text, false).map_err(|_| "cannot inspect refilled pad layers")?;
    let mut edits = Vec::new();
    for fp in canonical.find_children("footprint") {
        let parent = id(fp);
        for pad in fp.find_children("pad") {
            let Some(owner) = id(pad).and_then(|key| pads.get_mut(key)) else {
                continue;
            };
            let owner = owner.take().ok_or("duplicate refilled outer-layer pad")?;
            if !mechanical(pad) || parent != Some(owner.as_str()) {
                return Err("outer-layer pad type or owner changed");
            }
            if selector(pad, "F&B.Cu").is_some() {
                continue;
            }
            let layer = selector(pad, "*.Cu").ok_or("outer-layer pad has unexpected layers")?;
            edits.push((layer, "\"F&B.Cu\""));
        }
    }
    if pads.values().any(Option::is_some) {
        return Err("missing outer-layer pad after refill");
    }
    if edits.is_empty() {
        return Ok(None);
    }
    // A format upgrade can also materialize previously implicit setup
    // defaults. Keep explicit settings, the stack and KiCad's plot layer
    // mapping. The native round trip must reproduce all defaults.
    if !settings.is_empty() {
        for node in canonical
            .find_child("setup")
            .into_iter()
            .flat_map(|n| n.children())
        {
            if let Some(
                key @ ("allow_soldermask_bridges_in_footprints"
                | "tenting"
                | "covering"
                | "plugging"
                | "capping"
                | "filling"),
            ) = node.head()
            {
                if !settings.contains(key) {
                    edits.push((node.span, ""));
                }
            }
        }
    }
    drop(canonical);
    edits.sort_unstable_by_key(|(span, _)| span.start);
    let mut out = Vec::with_capacity(saved.len());
    let mut last = 0;
    for (span, replacement) in edits {
        out.extend_from_slice(&saved[last..span.start]);
        out.extend_from_slice(replacement.as_bytes());
        last = span.end;
    }
    out.extend_from_slice(&saved[last..]);
    Ok(Some(out))
}

pub(super) fn verify(
    proposal: &[u8],
    saved: &[u8],
    roundtrip: &[u8],
    before: &SavedBeforeDrc,
    report: &apply::DrcReport,
    selected: Option<&BTreeSet<String>>,
) -> Result<(), FormatError> {
    if roundtrip != saved {
        return Err(FormatError::native_validation(
            "outer-layer pad refill changed the graded board",
        ));
    }
    if !apply::diff_violations(&before.report, report).is_empty() {
        return Err(FormatError::native_validation(
            "outer-layer pad refill introduced DRC errors",
        ));
    }
    let allowed = if selected.is_some() {
        before.report.unconnected_items.len()
    } else {
        0
    };
    if report.unconnected_items.len() > allowed {
        return Err(FormatError::native_validation(
            "outer-layer pad refill left open connections",
        ));
    }
    let old = apply::extract_unconnected_pairs(&before.report)?;
    let now = apply::extract_unconnected_pairs(report)?;
    export::verify_saved_connectivity(&before.board_bytes, proposal, &old, &now, selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    const OWNER: &str = "a0000000-0000-4000-8000-000000000001";
    const ID: &str = "b0000000-0000-4000-8000-000000000002";

    #[test]
    fn a_trim_needs_one_stable_save_after_net_migration() {
        let a = format!("(segment (net A) (uuid {OWNER}))");
        let b = format!("(via (net B) (uuid {ID}))");
        let tag = "(filled_polygon (layer B.Cu)";
        let old = "(pts (xy 1 1) (xy 2 2) (xy 3 3) (xy 4 3) (xy 5 3) (xy 5 0))";
        let new = "(pts (xy 1 1)\n\t(xy 3 3) (xy 5 3) (xy 5 0))";
        let before = format!("(kicad_pcb {a} {b} (zone {tag} {old})))");
        let after = format!("(kicad_pcb {b} {a} (zone {tag} {new})))");
        let check = |x: &str, y: &str| Regrade::NetOrder.check(x.as_bytes(), y.as_bytes());
        assert!(matches!(
            check(&before, &after),
            Ok(Some(Regrade::StableFill))
        ));
        assert!(check(&after, &before).is_err());
        assert!(matches!(check(&before, &before), Ok(None)));
        let stable = |y: &str| Regrade::StableFill.check(after.as_bytes(), y.as_bytes());
        assert!(matches!(stable(&after), Ok(None)));
        assert!(stable(&before).is_err());
        let swapped = after.replace(&format!("{b} {a}"), &format!("{a} {b}"));
        assert!(matches!(check(&after, &swapped), Ok(None)));
        assert!(stable(&swapped).is_err());
        for altered in [
            after.replace("B.Cu", "F.Cu"),
            after.replace("net A", "net B"),
            after.replace("segment", "via"),
            after.replace(OWNER, ID),
            after.replace("zone ", "zone (net A) "),
            after.replace("xy 5 3", "xy 5 3.0"),
            after.replace("xy 1 1", "xy 0 0"),
            after.replace("xy 5 0", "xy 5 1"),
            after.replace("xy 3 3", "xy 3 3) (xy 3 3"),
            after.replace("xy 3 3", "xy 3 3) (foo"),
            after.replace("pts ", "pts (arc 1) "),
        ] {
            assert!(check(&before, &altered).is_err(), "{altered}");
        }
        for (from, to) in [
            ("filled_polygon", "polygon"),
            ("zone", "footprint"),
            (OWNER, ID),
        ] {
            assert!(check(&before.replace(from, to), &after.replace(from, to)).is_err());
        }
    }

    #[test]
    fn no_rounding_backtracking_or_endpoint_trimming() {
        let a = "(pts (xy -2 -2) (xy 0 0) (xy 2 2) (xy 5 -1))";
        let b = "(pts (xy -2 -2) (xy 2 2) (xy 5 -1))";
        let ok = |x: &str, y: &str| {
            removed_only_interior_points(x.as_bytes(), y.as_bytes()) == Some(true)
        };
        assert!(ok(a, b));
        assert!(ok(&a.replace("0 0", "-0.123456 -0.123456"), b));
        for entry in [
            "0 0.000001",
            "1.0000001 1",
            "0e1 0",
            "0 -0.0000001",
            "2 2",
            "-2 -2",
            "-3 -3",
            "3 3",
            "1 1) (xy 1.5 1.5",
            "0 0 0",
            "0 0) (arc 3 3",
            "\"0\" 0",
            "2148 2148",
            "0 0) ;ignore\n(xy 0 0",
        ] {
            assert!(!ok(&a.replace("0 0", entry), b), "{entry}");
        }
        assert!(!ok(a, &a.replace("(xy -2 -2) ", "")));
        assert!(!ok(a, &a.replace(" (xy 5 -1)", "")));
        assert!(!ok(a, &b.replace("(xy 5 -1)", "")));
        assert!(!ok(
            a,
            &b.replace("(xy 2 2) (xy 5 -1)", "(xy 5 -1) (xy 2 2)")
        ));
    }
    fn board(tag: &str, selector: &str, extra: &str) -> String {
        format!(
            r#"(kicad_pcb (setup (tenting (front no)) (pcbplotparams (layerselection 123)) {extra})
          (footprint "X" ({tag} "{OWNER}")
            (pad "" np_thru_hole circle (layers "{selector}" "*.Mask") ({tag} "{ID}"))
            (pad "1" thru_hole circle (layers "*.Cu" "*.Mask"))))"#
        )
    }
    #[test]
    fn matches_by_identity_and_retains_other_layer_tokens_and_explicit_settings() {
        let saved = board("uuid", "*.Cu", "(plugging (front no))");
        let expected = board("uuid", "F&B.Cu", "");
        for tag in ["uuid", "tstamp"] {
            let source = board(tag, "F&B.Cu", "");
            let bytes = propose(source.as_bytes(), saved.as_bytes())
                .unwrap()
                .unwrap();
            assert_eq!(bytes, expected.as_bytes());
            assert!(propose(source.as_bytes(), &bytes).unwrap().is_none());
        }
    }
    #[test]
    fn never_converts_all_layer_pads_or_mismatched_identities() {
        let all = board("uuid", "*.Cu", "");
        assert!(propose(all.as_bytes(), all.as_bytes()).unwrap().is_none());
        let source = board("tstamp", "F&B.Cu", "");
        for saved in [
            all.replace(OWNER, ID),
            all.replace(ID, OWNER),
            all.replace("np_thru_hole", "thru_hole"),
            all.replace("*.Cu", "B.Cu"),
        ] {
            assert!(propose(source.as_bytes(), saved.as_bytes()).is_err());
        }
    }

    #[test]
    fn only_a_numbered_net_migration_with_outer_holes_needs_a_regrade() {
        let before = board("uuid", "F&B.Cu", "").replace("(setup", "(net 1 \"G\") (setup");
        let after = board("uuid", "*.Cu", "").replace("(setup", "(segment (net \"G\")) (setup");
        let needs = |a: &str, b: &str| migrating_route_order(a.as_bytes(), b.as_bytes());
        assert!(needs(&before, &after));
        assert!(!needs(&before, &before));
        assert!(!needs(&before.replace("F&B.Cu", "*.Cu"), &after));
        assert!(!needs(&before.replace("net 1", "net"), &after));
        assert!(!needs(&before, &after.replace("segment", "gr_line")));
        assert!(!needs(
            &before,
            &after.replace("(setup", "(net 1 \"G\") (setup")
        ));
    }

    #[test]
    fn route_reordering_requires_all_record_and_other_bytes() {
        let a = format!("(segment (net \"A\") (start 1 2) (uuid \"{ID}\"))");
        let b = format!("(segment (net \"B\") (start 3 4) (uuid \"{OWNER}\"))");
        let v = "(via (at 1 2) (uuid \"c0000000-0000-4000-8000-000000000003\"))";
        let x = "(zone (filled_polygon (pts (xy 1 2))))";
        let prior = format!("(kicad_pcb {a} {v} {b} {x})");
        let next = format!("(kicad_pcb {b} {v} {a} {x})");
        let same = |a: &str, b: &str| same_route_records(a.as_bytes(), b.as_bytes());
        assert!(same(&prior, &prior));
        assert!(same(&prior, &next));
        assert!(same(&prior, &format!("(kicad_pcb {v} {a} {b} {x})")));
        assert!(!same(
            &format!("(kicad_pcb {a} {x} {v} {b})"),
            &format!("(kicad_pcb {b} {x} {v} {a})")
        ));
        assert!(same(
            &prior.replace("segment", "via"),
            &next.replace("segment", "via")
        ));
        for different in [
            next.replace("net \"A\"", "net \"B\""),
            next.replace("start 3 4", "start 4 3"),
            next.replace("xy 1 2", "xy 1 3"),
            next.replace("at 1 2", "at 1 3"),
            next.replace(OWNER, ID),
            next.replace(") (zone", ")\n(zone"),
            format!("(kicad_pcb {v} {a} {x} {b})"),
            format!("(kicad_pcb {a} {v} {x})"),
        ] {
            assert!(!same(&prior, &different));
        }
        let dup = prior.replace(ID, OWNER);
        assert!(!same(&dup, &dup));
        assert!(!same("(", "("));
    }

    #[test]
    fn a_different_refill_is_never_publication_evidence() {
        let before = SavedBeforeDrc {
            simple_pours: None,
            board_path: Default::default(),
            board_bytes: vec![],
            child: None,
            report: apply::DrcReport {
                raw: serde_json::Value::Null,
                violations: vec![],
                unconnected_items: vec![],
            },
        };
        let failure = verify(
            b"outer",
            b"accepted",
            b"other",
            &before,
            &before.report,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(failure,FormatError::NativeValidation(m) if m.contains("changed the graded board"))
        );
    }
}
