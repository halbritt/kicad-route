//! Loading a missing font can substitute a different outline before either
//! native check sees it. Compare the stored source to the actual publication.
use crate::kicad_format::{
    parse_mm_to_nm,
    sexpr::{parse_single_root, SexprKind, SexprNode},
};
use crate::model::canonical_uuid;
use std::collections::BTreeMap;

// Ignore file offsets, indentation, and equivalent decimal spellings. Keep
// quoted labels exact, and never round a sub-nanometre coordinate to match.
fn equivalent(a: &SexprNode<'_>, b: &SexprNode<'_>) -> bool {
    match (&a.kind, &b.kind) {
        (SexprKind::Str(x), SexprKind::Str(y)) => x == y,
        (SexprKind::Atom(x), SexprKind::Atom(y)) => {
            x == y
                || matches!((parse_mm_to_nm(x, true), parse_mm_to_nm(y, true)),
                (Ok(left), Ok(right)) if left == right)
        }
        (SexprKind::List(x), SexprKind::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(l, r)| equivalent(l, r))
        }
        _ => false,
    }
}

struct Lettering<'a> {
    layer: &'a SexprNode<'a>,
    outline: &'a SexprNode<'a>,
}

fn collect<'a>(
    item: &'a SexprNode<'a>,
    records: &mut BTreeMap<&'a str, Lettering<'a>>,
) -> Result<(), String> {
    for child in item.children() {
        if child.head() == Some("render_cache") {
            let mut ids = item
                .find_children("uuid")
                .chain(item.find_children("tstamp"));
            let mut layers = item.find_children("layer");
            let (Some(id), Some(layer)) = (ids.next(), layers.next()) else {
                return Err("stored lettering lacks an identity or layer".into());
            };
            let id = match id.children() {
                [v] => v.as_str().filter(|s| canonical_uuid(s)),
                _ => None,
            }
            .ok_or("invalid stored lettering identity")?;
            if ids.next().is_some()
                || layers.next().is_some()
                || records
                    .insert(
                        id,
                        Lettering {
                            layer,
                            outline: child,
                        },
                    )
                    .is_some()
            {
                return Err(format!("ambiguous stored lettering for {id}"));
            }
        } else if child.as_list().is_some() {
            collect(child, records)?;
        }
    }
    Ok(())
}

pub(super) fn verify(source: &[u8], saved: &[u8]) -> Result<(), String> {
    let source = std::str::from_utf8(source).map_err(|_| "invalid source lettering encoding")?;
    if !source.contains("render_cache") {
        return Ok(());
    }
    let before = parse_single_root(source, false).map_err(|_| "cannot read source lettering")?;
    let mut original = BTreeMap::new();
    collect(&before, &mut original)?;
    if original.is_empty() {
        return Ok(());
    }
    let saved = std::str::from_utf8(saved).map_err(|_| "invalid saved lettering encoding")?;
    let after = parse_single_root(saved, false).map_err(|_| "cannot read saved lettering")?;
    let mut current = BTreeMap::new();
    collect(&after, &mut current)?;
    for (id, old) in original {
        let Some(new) = current.get(id) else {
            return Err(format!("saved board lost stored lettering for {id}"));
        };
        if !equivalent(old.layer, new.layer) || !equivalent(old.outline, new.outline) {
            return Err(format!("saved board changed stored lettering for {id}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "11111111-1111-1111-1111-111111111111";
    const B: &str = "22222222-2222-2222-2222-222222222222";
    fn text(id: &str, x: &str) -> String {
        format!(
            r#"(gr_text "1" (layer "B.Mask") (uuid "{id}")
            (render_cache "1" 0 (polygon (pts (xy 0 0) (xy {x} 0) (xy 1 1)))))"#
        )
    }
    fn board(items: &str) -> Vec<u8> {
        format!("(kicad_pcb {items})").into_bytes()
    }

    #[test]
    fn compares_outlines_by_identity_across_footprints_and_reordering() {
        let before = board(&format!("{} (footprint {})", text(A, "5"), text(B, "3")));
        let after = board(&format!(
            "(footprint {}) {}",
            text(B, "3.0"),
            text(A, "5.000000").replace("uuid", "tstamp")
        ));
        verify(&before, &after).unwrap();
        let swapped = board(&format!("{} (footprint {})", text(A, "3"), text(B, "5")));
        assert!(verify(&before, &swapped).unwrap_err().contains(A));
    }

    #[test]
    fn changed_glyph_layer_or_disappearing_cache_fails() {
        let original = text(A, "1");
        let source = board(&original);
        for other in [
            text(A, "1.000001"),
            text(A, "1.0000001"),
            original.replace("B.Mask", "F.Mask"),
            original.replace("\"1\"", "\"1.0\""),
            original.replace("render_cache", "unused"),
            original.replace(A, B),
        ] {
            assert!(verify(&source, &board(&other)).is_err(), "{other}");
        }
    }

    #[test]
    fn duplicate_or_missing_identity_does_not_prove_preservation() {
        let item = text(A, "1");
        for invalid in [
            item.repeat(2),
            item.replace("(uuid", "(layer \"B.Mask\") (uuid"),
            item.replace("(uuid", &format!("(tstamp \"{A}\") (uuid")),
            item.replace("(render_cache", "(render_cache) (render_cache"),
            item.replace("uuid", "unknown"),
            item.replace(A, "bad"),
        ] {
            assert!(verify(&board(&invalid), &board(&item)).is_err());
            assert!(verify(&board(&item), &board(&invalid)).is_err());
        }
        verify(br#"(kicad_pcb (gr_text "render_cache"))"#, b"(kicad_pcb)").unwrap();
    }
}
