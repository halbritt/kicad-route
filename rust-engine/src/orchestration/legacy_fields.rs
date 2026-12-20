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
