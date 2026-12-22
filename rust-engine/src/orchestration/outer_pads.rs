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
