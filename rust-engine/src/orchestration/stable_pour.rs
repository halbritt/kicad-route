//! A sufficient condition for the stock pour comparison on two KiCad saves.
//! The independent refill, DRC, preservation and open checks still run.
use crate::kicad_format::{
    export::is_teardrop_zone,
    sexpr::{parse_single_root, SexprNode, Span},
};
use crate::model::{canonical_uuid, Output};
use std::collections::BTreeSet;

// Bound extra parsing independently of the normal bridge limits.
const MAX_BYTES: usize = 2 * 1024 * 1024;

pub(super) struct Reference {
    items: Vec<Span>,
    layers: BTreeSet<String>,
}

fn board(bytes: &[u8]) -> Option<SexprNode<'_>> {
    if bytes.len() > MAX_BYTES {
        return None;
    }
    let root = parse_single_root(std::str::from_utf8(bytes).ok()?, false).ok()?;
    (root.head() == Some("kicad_pcb")).then_some(root)
}

fn field<'a>(node: &'a SexprNode<'_>, key: &'static str) -> Option<&'a str> {
    let mut fields = node.find_children(key);
    let [v] = fields.next()?.children() else {
        return None;
    };
    if fields.next().is_some() {
        return None;
    }
    v.as_str()
}

// Removed annuli can depend on connectivity even with the same saved pad
// parameters. Stay on the full geometry path for those and custom stacks.
fn fixed_layers(item: &SexprNode<'_>) -> bool {
    item.find_child("padstack").is_none()
        && item.find_child("zone_layer_connections").is_none()
        && ["remove_unused_layers", "keep_end_layers"]
            .iter()
            .all(|key| item.find_child(key).is_none() || field(item, key) == Some("no"))
}

fn addition(item: &SexprNode<'_>) -> bool {
    let allowed = match item.head() {
        Some("segment") => ["start", "end", "width", "layer", "net", "uuid"],
        Some("via") => ["at", "size", "drill", "layers", "net", "uuid"],
        _ => return false,
    };
    item.children().len() == allowed.len()
        && allowed.iter().all(|key| item.find_child(key).is_some())
        && field(item, "uuid").is_some_and(canonical_uuid)
        && field(item, "net").is_some_and(|name| !name.is_empty())
}

impl Reference {
    pub(super) fn from_save(bytes: &[u8], version: Option<&str>) -> Option<Self> {
        if version != Some("10.0.9") {
            return None;
        }
        let root = board(bytes)?;
        if field(&root, "version")? != "20260206"
            || field(&root, "generator")? != "pcbnew"
            || field(&root, "generator_version")? != "10.0"
        {
            return None;
        }
        let mut nets = BTreeSet::new();
        let mut layers = BTreeSet::new();
        for node in root.children() {
            match node.head()? {
                "footprint" => {
                    if node.find_child("zone").is_some()
                        || !node.find_children("pad").all(fixed_layers)
                    {
                        return None;
                    }
                }
                "module" => return None,
                "via" if !fixed_layers(node) => return None,
                "zone" => {
                    if is_teardrop_zone(node) || node.find_child("fill_segments").is_some() {
                        return None;
                    }
                    if node.find_child("keepout").is_some() {
                        if node.find_child("filled_polygon").is_some() {
                            return None;
                        }
                        continue;
                    }
                    // The comparison chooses the largest connected fill
                    // per net. Even unchanged islands can exchange rank
                    // when new tracks join two of the smaller islands.
                    let net = field(node, "net")?;
                    let layer = field(node, "layer")?;
                    let mut fills = node.find_children("filled_polygon");
                    let polygon = fills.next()?;
                    // The stock comparison joins net and layer with '@'
                    // in polygon keys. Require unambiguous net prefixes.
                    if net.is_empty()
                        || net.contains('@')
                        || !nets.insert(net)
                        || !matches!(layer, "F.Cu" | "B.Cu")
                        || node.find_child("layers").is_some()
                        || fills.next().is_some()
                        || field(polygon, "layer")? != layer
                        || polygon.find_child("pts")?.children().len() < 3
                    {
                        return None;
                    }
                    layers.insert(layer.to_owned());
                }
                _ => {}
            }
        }
        if layers.is_empty() {
            return None;
        }
        Some(Self {
            items: root.children().iter().map(|item| item.span).collect(),
            layers,
        })
    }

    // Scheduling only. A route on a poured layer often changes its fill.
    // Avoid delaying the general comparison in that case.
    pub(super) fn likely_unchanged(&self, plan: &Output) -> bool {
        plan.removed_track_ids.is_empty()
            && plan
                .added_tracks
                .iter()
                .all(|t| !self.layers.contains(&t.layer))
    }

    pub(super) fn preserved(&self, source: &[u8], candidate: &[u8], version: Option<&str>) -> bool {
        if version != Some("10.0.9") {
            return false;
        }
        let Some(root) = board(candidate) else {
            return false;
        };
        // Compare the actual saved records, including all existing runs,
        // footprints, stackup, zone options, outlines and filled vertices.
        // Only extra ordinary traces and vias may interrupt this sequence.
        // Pad reach, spoke rings, contact geometry and fill area are then
        // identical. Extra copper can add track spokes or join components,
        // but cannot separate a pad from its net's sole filled polygon.
        let mut original = self.items.iter().peekable();
        for item in root.children() {
            let data = &candidate[item.span.start..item.span.end];
            if original
                .peek()
                .is_some_and(|s| source.get(s.start..s.end) == Some(data))
            {
                original.next();
            } else if !addition(item) {
                return false;
            }
        }
        original.next().is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLI: Option<&str> = Some("10.0.9");
    const PLANE: &str = r#"(zone (net "VSS") (layer "B.Cu") (fill yes)
        (polygon (pts (xy 0 0)(xy 10 0)(xy 10 10)))
        (filled_polygon (layer "B.Cu") (pts (xy 1 1)(xy 9 1)(xy 9 9))))"#;
    const TRACE: &str = r#"(segment (start 2 1)(end 2 2)(width 0.2)(layer "F.Cu")
        (net "VSS")(uuid "00000000-0000-4000-8000-000000000001"))"#;
    const VIA: &str = r#"(via (at 2 2)(size 0.6)(drill 0.3)(layers "F.Cu" "B.Cu")
        (net "VSS")(uuid "00000000-0000-4000-8000-000000000002"))"#;

    fn saved(items: &str) -> String {
        format!(
            r#"(kicad_pcb (version 20260206) (generator "pcbnew")
            (generator_version "10.0")
            (footprint "header" (pad "1" thru_hole circle (remove_unused_layers no)))
            {items})"#
        )
    }

    #[test]
    fn extra_copper_can_only_join_the_single_island() {
        let second = PLANE.replace("VSS", "VDD").replace("B.Cu", "F.Cu");
        let original = saved(&format!("{TRACE}{PLANE}{second}"));
        let r = Reference::from_save(original.as_bytes(), CLI).unwrap();
        assert!(r.preserved(original.as_bytes(), original.as_bytes(), CLI));
        let added = saved(&format!("{TRACE}{VIA}{PLANE}{second}"));
        assert!(r.preserved(original.as_bytes(), added.as_bytes(), CLI));
        assert!(!r.preserved(original.as_bytes(), added.as_bytes(), None));
        for changed in [
            added.replace("xy 9 9", "xy 9 8"),
            added.replace("xy 10 0", "xy 8 0"),
            added.replace("start 2 1", "start 3 1"),
            added.replace("(remove_unused_layers no)", "(remove_unused_layers yes)"),
            added.replace(TRACE, ""),
            added.replace("(via ", "(via blind "),
            added.replace("header", "socket"),
            saved(TRACE),
            saved(&format!("{TRACE}{VIA}{PLANE}{second}(zone)")),
            "invalid".to_owned(),
        ] {
            assert!(
                !r.preserved(original.as_bytes(), changed.as_bytes(), CLI),
                "{changed}"
            );
        }
    }

    #[test]
    fn ambiguous_islands_and_connectivity_dependent_shapes_require_full_measurement() {
        let a = saved(PLANE);
        assert!(Reference::from_save(a.as_bytes(), None).is_none());
        assert!(
            Reference::from_save(format!("{a}{}", " ".repeat(MAX_BYTES)).as_bytes(), CLI).is_none()
        );
        assert!(Reference::from_save(a.as_bytes(), Some("11.0.0")).is_none());
        for source in [
            a.replace("20260206", "20241229"),
            a.replace("10.0", "9.0"),
            a.replace("no)", "yes)"),
            a.replace("VSS", "VSS@F.Cu/other"),
            a.replace("no)", "no)(keep_end_layers yes)"),
            a.replace("(layer \"B.Cu\")", "(layer \"In1.Cu\")"),
            a.replace("circle", "circle (padstack (mode custom))"),
            a.replace("circle", "circle (zone_layer_connections)"),
            a.replace("(pad ", "(zone)(pad "),
            a.replace("(fill yes)", "(attr teardrop)"),
            a.replace("(fill yes)", "(filled_polygon (layer \"B.Cu\"))"),
            a.replace("(filled_polygon", "(fill_segments"),
            a.replace("(layer \"B.Cu\")", "(layers \"F.Cu\" \"B.Cu\")"),
            saved(&format!("{PLANE}{PLANE}")),
            saved(&format!("{PLANE}(via (remove_unused_layers yes))")),
            saved(""),
            "(".into(),
        ] {
            assert!(
                Reference::from_save(source.as_bytes(), CLI).is_none(),
                "{source}"
            );
        }
    }
}
