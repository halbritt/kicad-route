//! KiCad converts legacy footprint text into properties when saving a
//! refilled board. Give newly created hidden fields stable identities
//! before the final native check. Never remap a source or referenced ID.
use crate::kicad_format::{
    sexpr::{parse_single_root, SexprNode},
    uuid_v5, UUID_NAMESPACE_URL,
};
use crate::model::canonical_uuid;
use std::collections::{BTreeMap, BTreeSet};

fn field<'a>(n: &'a SexprNode<'_>, name: &'static str) -> Option<&'a str> {
    let mut fields = n.find_children(name);
    let [value] = fields.next()?.children() else {
        return None;
    };
    if fields.next().is_some() {
        return None;
    }
    value.as_str()
}

// Match UUIDs anywhere in the source and saved board, including group
// members. Referenced or duplicated IDs are ineligible for replacement.
fn mentions(a: &str, b: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for text in [a, b] {
        for value in text.split(|c: char| !c.is_ascii_hexdigit() && c != '-') {
            if value.len() == 36 {
                *counts.entry(value.to_ascii_lowercase()).or_default() += 1;
            }
        }
    }
    counts
}

pub(super) fn stable_fields(source: &[u8], saved: &[u8]) -> Option<Vec<u8>> {
    let original = std::str::from_utf8(source).ok()?;
    if !original.contains("(fp_text") || !original.contains("(tstamp") {
        return None;
    }
    let root = parse_single_root(original, false).ok()?;
    let legacy: BTreeSet<_> = root
        .find_children("footprint")
        .filter(|fp| fp.find_child("fp_text").is_some())
        .filter_map(|fp| field(fp, "tstamp"))
        .filter(|id| canonical_uuid(id))
        .map(str::to_owned)
        .collect();
    drop(root);
    if legacy.is_empty() {
        return None;
    }
    let text = std::str::from_utf8(saved).ok()?;
    let updated = parse_single_root(text, false).ok()?;
    let mut ids = mentions(original, text);
    let mut result = None;
    for fp in updated.find_children("footprint") {
        let Some(owner) = field(fp, "uuid").filter(|id| legacy.contains(*id)) else {
            continue;
        };
        for property in fp.find_children("property") {
            if field(property, "hide") != Some("yes") {
                continue;
            }
            let name = property.children().first()?.as_str()?;
            if matches!(name, "" | "Reference" | "Value") {
                continue;
            }
            let Some(old) = field(property, "uuid").filter(|id| canonical_uuid(id)) else {
                continue;
            };
            if ids.get(old) != Some(&1) {
                continue;
            }
            let key = format!("kicad-route/legacy-property/{owner}/{name}");
            let new = uuid_v5(&UUID_NAMESPACE_URL, key.as_bytes());
            if ids.insert(new.clone(), 1).is_some() {
                return None;
            }
            let span = property.find_child("uuid")?.children()[0].span;
            let token = text.get(span.start..span.end)?;
            let start = span.start + token.find(old)?;
            let bytes = result.get_or_insert_with(|| saved.to_vec());
            bytes[start..start + old.len()].copy_from_slice(new.as_bytes());
        }
    }
    result
}

// The writer has already resolved centering, layers, sizes and locks in
// the original draft. Compare those exact fields, even if a converted
// segment or via still has its planned identifier. The new format uses
// net names and explicitly disables legacy via treatments.
fn same_addition(
    draft: &str,
    planned: &SexprNode<'_>,
    converted: &str,
    actual: &SexprNode<'_>,
    net: &str,
) -> bool {
    if field(actual, "net") != Some(net) {
        return false;
    }
    let mut fields = planned
        .children()
        .iter()
        .filter(|f| f.head() != Some("net"));
    let mut treatments = if actual.head() == Some("via") {
        &["capping", "covering", "plugging", "filling"][..]
    } else {
        &[][..]
    };
    for f in actual.children() {
        if f.head() == Some("net") {
            // A number in quotes is a name. An unquoted number can
            // select a different net by its legacy code.
            if !matches!(
                f.children()[0].kind,
                crate::kicad_format::sexpr::SexprKind::Str(_)
            ) {
                return false;
            }
            continue;
        }
        if !treatments.is_empty() && f.head() == treatments.first().copied() {
            let disabled = match treatments[0] {
                "covering" | "plugging" => {
                    f.children().len() == 2
                        && field(f, "front") == Some("no")
                        && field(f, "back") == Some("no")
                }
                _ => field(actual, treatments[0]) == Some("no"),
            };
            if !disabled {
                return false;
            }
            treatments = &treatments[1..];
            continue;
        }
        let Some(old) = fields.next() else {
            return false;
        };
        if draft[old.span.start..old.span.end] != converted[f.span.start..f.span.end] {
            return false;
        }
    }
    fields.next().is_none() && treatments.is_empty()
}

/// KiCad chooses the representation of a legacy via, including explicit
/// manufacturing settings. Keep its conversion only when every source
/// form matches the independently saved reference. Check generated
/// copper against the original draft. Recompute cached fill polygons.
pub(super) fn same_design<'a>(
    reference: &[u8],
    candidate: &[u8],
    draft: &[u8],
    additions: impl DoubleEndedIterator<Item = (&'static str, &'a str, Option<&'a str>)>,
) -> bool {
    let Ok(a) = std::str::from_utf8(reference) else {
        return false;
    };
    let Ok(b) = std::str::from_utf8(candidate) else {
        return false;
    };
    let Ok(source) = parse_single_root(a, false) else {
        return false;
    };
    let Ok(updated) = parse_single_root(b, false) else {
        return false;
    };
    if source.head() != Some("kicad_pcb") || updated.head() != source.head() {
        return false;
    }
    let Ok(draft) = std::str::from_utf8(draft) else {
        return false;
    };
    let Ok(written) = parse_single_root(draft, false) else {
        return false;
    };
    // CopperWriter appends the plan in order after all original forms.
    let mut tail = written.children().iter().rev();
    let mut inserted = BTreeMap::new();
    for (kind, id, net) in additions.rev() {
        let (Some(node), Some(name)) = (tail.next(), net) else {
            return false;
        };
        if node.head() != Some(kind)
            || field(node, "uuid") != Some(id)
            || inserted.insert((kind, id), (node, name)).is_some()
        {
            return false;
        }
    }
    let mut remaining = source.children().iter();
    for node in updated.children() {
        if let Some(kind @ ("via" | "segment")) = node.head() {
            if let Some((old, net)) =
                field(node, "uuid").and_then(|id| inserted.remove(&(kind, id)))
            {
                if !same_addition(draft, old, b, node, net) {
                    return false;
                }
                continue;
            }
        }
        let Some(old) = remaining.next() else {
            return false;
        };
        if old.head() == Some("zone") && node.head() == Some("zone") {
            let unfilled = |c: &&SexprNode<'_>| c.head() != Some("filled_polygon");
            if !old
                .children()
                .iter()
                .filter(unfilled)
                .map(|c| &a[c.span.start..c.span.end])
                .eq(node
                    .children()
                    .iter()
                    .filter(unfilled)
                    .map(|c| &b[c.span.start..c.span.end]))
            {
                return false;
            }
        } else if a[old.span.start..old.span.end] != b[node.span.start..node.span.end] {
            return false;
        }
    }
    inserted.is_empty() && remaining.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP: &str = "10000000-0000-4000-8000-000000000001";
    const A: &str = "a0000000-0000-4000-8000-000000000002";
    const B: &str = "b0000000-0000-4000-8000-000000000003";

    fn source(extra: &str) -> String {
        format!(r#"(kicad_pcb (footprint "R" (tstamp {FP}) (fp_text reference "R1") {extra}))"#)
    }

    fn migrated(fields: &str) -> String {
        format!(r#"(kicad_pcb (footprint "R" (uuid "{FP}") {fields}))"#)
    }

    fn hidden(id: &str) -> String {
        format!(r#"(property "Description" "Ω" (hide yes) (uuid "{id}"))"#)
    }

    fn rewrite(original: &str, saved: &str) -> Option<String> {
        stable_fields(original.as_bytes(), saved.as_bytes()).map(|v| String::from_utf8(v).unwrap())
    }

    #[test]
    fn conversion_may_add_only_planned_copper_and_change_fill_cache() {
        let source = format!(
            r#"(kicad_pcb (version 7) (net "GND") (via (uuid "{FP}"))
            (zone (net "GND") (polygon (pts (xy 1 2))) (filled_polygon (layer "F.Cu"))))"#
        );
        let segment = format!(
            r#"(segment (start 0 1) (end 2 3) (width 0.25) (layer "F.Cu") (net 1) (uuid "{A}"))"#
        );
        let via = format!(
            r#"(via (at 2 3) (size 0.8) (drill 0.4) (layers "F.Cu" "B.Cu") (net 1) (uuid "{B}"))"#
        );
        let draft = format!("(kicad_pcb {segment} {via})");
        let defaults = "(capping no) (covering (front no) (back no)) (plugging (front no) (back no)) (filling no)";
        // KiCad can reorder copper and spell net codes as names.
        let tracks = format!("{via} {segment}")
            .replace("(net 1)", r#"(net "GND")"#)
            .replacen("(net ", &format!("{defaults} (net "), 1);
        let proposal = source
            .replace(
                "(net \"GND\") (via",
                &format!("(net \"GND\") {tracks} (via"),
            )
            .replace(" (filled_polygon (layer \"F.Cu\"))", "");
        let matches = |text: &str| {
            same_design(
                source.as_bytes(),
                text.as_bytes(),
                draft.as_bytes(),
                [("segment", A, Some("GND")), ("via", B, Some("GND"))].into_iter(),
            )
        };
        assert!(matches(&proposal));
        assert!(matches(&proposal.replace(
            "(xy 1 2)))",
            "(xy 1 2))) (filled_polygon (layer \"B.Cu\"))"
        )));
        for changed in [
            source.clone(),
            proposal.replace(&tracks, ""),
            proposal.replace("(segment ", "(via "),
            proposal.replace(&tracks, &format!("{tracks} {tracks}")),
            proposal.replace("(width 0.25)", "(width 0.2)"),
            proposal.replace("(at 2 3)", "(at 3 2)"),
            proposal.replace("(drill 0.4)", "(drill 0.3)"),
            proposal.replace("(end 2 3)", "(end 4 3)"),
            proposal.replace("(layer \"F.Cu\")", "(layer \"B.Cu\")"),
            proposal.replace("(layers \"F.Cu\"", "(layers \"In1.Cu\""),
            proposal.replace("(front no)", "(front yes)"),
            proposal.replace(defaults, ""),
            proposal.replace("(capping no)", "(capping yes)"),
            proposal.replacen("(net \"GND\") (uuid", "(net GND) (uuid", 1),
            proposal.replacen("(net \"GND\") (uuid", "(net \"VCC\") (uuid", 1),
            proposal.replacen(
                "(net \"GND\") (uuid",
                "(net \"GND\") (net \"VCC\") (uuid",
                1,
            ),
            proposal.replace("(size 0.8)", "(size 0.8) (locked yes)"),
            proposal.replace(FP, A),
            proposal.replace("1 2", "2 1"),
            proposal.replace("GND", "VCC"),
            proposal.replace("(version 7)", "(version 6)"),
            proposal.replace("(polygon", "(filled_polygon"),
            proposal.replace("kicad_pcb", "footprint"),
            proposal.replace("(zone", "(keepout"),
            proposal.replace(&format!(r#"(via (uuid "{FP}"))"#), ""),
            "(truncated".into(),
        ] {
            assert!(!matches(&changed), "{changed}");
        }
    }

    #[test]
    fn new_hidden_fields_converge_and_only_the_id_changes() {
        let old = source("");
        let a = migrated(&hidden(A));
        let b = migrated(&hidden(B));
        let key = format!("kicad-route/legacy-property/{FP}/Description");
        let id = uuid_v5(&UUID_NAMESPACE_URL, key.as_bytes());
        let expected = a.replace(A, &id);
        assert_eq!(rewrite(&old, &a).unwrap(), expected);
        assert_eq!(rewrite(&old, &b).unwrap(), expected);
        assert!(rewrite(&old, &expected).is_none());
    }

    #[test]
    fn source_and_group_references_are_preserved() {
        let one = migrated(&hidden(A));
        let old = source(&format!("(fp_text user x (tstamp {A}))"));
        assert!(rewrite(&old, &one).is_none());
        let group = format!("(group (members {}))", A.to_uppercase());
        let two = migrated(&format!(
            "{} {} {group}",
            hidden(A),
            hidden(B).replace("Description", "New")
        ));
        let result = rewrite(&source(""), &two).unwrap();
        assert!(result.contains(&hidden(A)) && result.contains(&group));
        assert!(!result.contains(B));
    }

    #[test]
    fn visible_builtin_and_unmatched_fields_are_untouched() {
        let hidden = migrated(&hidden(A));
        let old = source("");
        for saved in [
            hidden.replace("hide yes", "hide no"),
            hidden.replace("Description", "Reference"),
            hidden.replace("Description", "Value"),
            hidden.replace(FP, B),
        ] {
            assert!(rewrite(&old, &saved).is_none());
        }
        assert!(rewrite(&hidden, &migrated(&self::hidden(B))).is_none());
        assert!(rewrite(&old.replace("tstamp", "uuid"), &hidden).is_none());
    }

    #[test]
    fn collisions_and_ambiguous_fields_do_not_produce_partial_edits() {
        let pair = migrated(&format!("{} {}", hidden(A), hidden(B)));
        assert!(rewrite(&source(""), &pair).is_none());
        let malformed = migrated(&hidden(A).replace("(hide yes)", "(hide yes) (hide no)"));
        assert!(rewrite(&source(""), &malformed).is_none());
        let one = migrated(&hidden(A));
        let canonical = rewrite(&source(""), &one).unwrap();
        assert!(rewrite(&source(&canonical), &one).is_none());
        assert!(rewrite(&source(""), &one[1..]).is_none());
    }
}
