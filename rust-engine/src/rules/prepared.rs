//! Store the validated net dimensions in net-code order. If no custom
//! rule can change a result, it is independent of layers and conditions.
//! Keep the original resolver for sparse net codes and all other queries.
use super::*;

#[derive(Clone, Copy, Default)]
struct Dimensions {
    width: i64,
    edge: i64,
    clearance: i64,
    hole: i64,
    hole_to_hole: i64,
}

pub(crate) struct PreparedRules {
    rules: EffectiveRules,
    dense: Vec<Dimensions>,
    floors: Dimensions,
    width_cap: i64,
}

impl std::ops::Deref for PreparedRules {
    type Target = EffectiveRules;

    fn deref(&self) -> &Self::Target {
        &self.rules
    }
}

impl PreparedRules {
    pub(crate) fn new(rules: EffectiveRules) -> Self {
        // Clearances and minimum widths combine by max. Width limits
        // combine by min. Include even mutually exclusive conditions in
        // these bounds. A tighter bound can only send us to the resolver.
        let mut floors = Dimensions::default();
        let mut width_cap = MAX_NM;
        for rule in &rules.dru_rules {
            if rule.severity == DruSeverity::Ignore {
                continue;
            }
            match rule.constraint {
                DruConstraint::Clearance { min_nm } => {
                    floors.clearance = floors.clearance.max(min_nm)
                }
                DruConstraint::HoleClearance { min_nm } => floors.hole = floors.hole.max(min_nm),
                DruConstraint::HoleToHole { min_nm } => {
                    floors.hole_to_hole = floors.hole_to_hole.max(min_nm)
                }
                DruConstraint::EdgeClearance { min_nm } => floors.edge = floors.edge.max(min_nm),
                DruConstraint::TrackWidth { min_nm, max_nm } => {
                    floors.width = floors.width.max(min_nm);
                    width_cap = width_cap.min(max_nm.unwrap_or(MAX_NM));
                }
                _ => {}
            }
        }
        let dimensions = |n: &NetResolvedRules| Dimensions {
            width: n.width_nm,
            edge: n.edge_clearance_nm,
            clearance: n.clearance_nm.max(rules.minimums.min_clearance_nm),
            hole: n.hole_clearance_nm,
            hole_to_hole: n.hole_to_hole_nm,
        };
        // Map gaps to the same net-zero fallback as EffectiveRules::net.
        // Do not reserve memory in proportion to an arbitrary input ID.
        let count = rules.net_rules.len().saturating_mul(2);
        let last = *rules.net_rules.keys().next_back().unwrap() as usize;
        let mut dense = vec![dimensions(rules.net(0)); last.min(count) + 1];
        for (&id, n) in &rules.net_rules {
            let Some(slot) = dense.get_mut(id as usize) else {
                break;
            };
            *slot = dimensions(n);
        }
        Self {
            rules,
            dense,
            floors,
            width_cap,
        }
    }

    #[inline]
    pub fn track_width_for(&self, net: u32, layer: &str) -> Result<i64, Failure> {
        if let Some(n) = self.dense.get(net as usize) {
            if (self.floors.width..=self.width_cap).contains(&n.width) {
                return Ok(n.width);
            }
        }
        self.rules.track_width_for(net, layer)
    }

    #[inline]
    pub fn edge_clearance_for(&self, net: u32, kind: DruItemKind, layers: &[String]) -> i64 {
        if let Some(n) = self.dense.get(net as usize) {
            if n.edge >= self.floors.edge {
                return n.edge;
            }
        }
        self.rules.edge_clearance_for(net, kind, layers)
    }

    #[inline]
    pub fn pair_clearance(
        &self,
        a: u32,
        ka: DruItemKind,
        b: u32,
        kb: DruItemKind,
        layer: &str,
        local: Option<i64>,
    ) -> i64 {
        self.pair_clearance_on_layer((a, ka, &[]), (b, kb, &[]), layer, local)
    }

    #[inline]
    pub fn pair_clearance_on_layer(
        &self,
        a: (u32, DruItemKind, &[String]),
        b: (u32, DruItemKind, &[String]),
        layer: &str,
        local: Option<i64>,
    ) -> i64 {
        if let (Some(na), Some(nb)) = (self.dense.get(a.0 as usize), self.dense.get(b.0 as usize)) {
            let base = na.clearance.max(nb.clearance).max(local.unwrap_or(0));
            if base >= self.floors.clearance {
                return base;
            }
        }
        self.rules.pair_clearance_on_layer(a, b, layer, local)
    }

    #[inline]
    pub fn pair_hole_clearance(
        &self,
        a: u32,
        ka: DruItemKind,
        la: &[String],
        b: u32,
        kb: DruItemKind,
        lb: &[String],
    ) -> i64 {
        if let (Some(na), Some(nb)) = (self.dense.get(a as usize), self.dense.get(b as usize)) {
            let base = na.hole.max(nb.hole);
            if base >= self.floors.hole {
                return base;
            }
        }
        self.rules.pair_hole_clearance(a, ka, la, b, kb, lb)
    }

    #[inline]
    pub fn pair_hole_to_hole(
        &self,
        a: u32,
        ka: DruItemKind,
        la: &[String],
        b: u32,
        kb: DruItemKind,
        lb: &[String],
    ) -> i64 {
        if let (Some(na), Some(nb)) = (self.dense.get(a as usize), self.dense.get(b as usize)) {
            let base = na.hole_to_hole.max(nb.hole_to_hole);
            if base >= self.floors.hole_to_hole {
                return base;
            }
        }
        self.rules.pair_hole_to_hole(a, ka, la, b, kb, lb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_sparse_and_missing_nets_match_the_resolver() {
        use DruItemKind::{Pad, Track, Via};
        let rules: Rules = serde_json::from_str(
            r#"{"width_nm":4000,"clearance_nm":2000,"grid_nm":1000,"edge_clearance_nm":5000}"#,
        )
        .unwrap();
        let nets = [1, 3, u32::MAX].map(|id| Net {
            id,
            name: id.to_string(),
        });
        let mut original = EffectiveRules::from_uniform_rules(rules, &nets);
        original.minimums.min_clearance_nm = 2300;
        for (k, n) in original.net_rules.values_mut().enumerate() {
            let step = 200 * k as i64;
            n.width_nm += step;
            n.edge_clearance_nm += step;
            n.clearance_nm += step;
            n.hole_clearance_nm = step;
            n.hole_to_hole_nm = 50 + step;
        }
        let prepared = PreparedRules::new(original.clone());
        assert!(prepared.dense.len() <= original.net_rules.len() * 2 + 1);
        let layers = ["F.Cu".to_owned(), "B.Cu".to_owned()];
        let ids = [0, 1, 2, 3, 9, 998, u32::MAX];
        for a in ids {
            assert_eq!(
                prepared.track_width_for(a, "F.Cu").unwrap(),
                original.track_width_for(a, "F.Cu").unwrap()
            );
            assert_eq!(
                prepared.edge_clearance_for(a, Track, &layers),
                original.edge_clearance_for(a, Track, &layers)
            );
            for b in ids {
                for local in [None, Some(2500), Some(9500)] {
                    assert_eq!(
                        prepared.pair_clearance(a, Track, b, Pad, "B.Cu", local),
                        original.pair_clearance(a, Track, b, Pad, "B.Cu", local)
                    );
                }
                assert_eq!(
                    prepared.pair_hole_clearance(a, Pad, &layers, b, Via, &layers),
                    original.pair_hole_clearance(a, Pad, &layers, b, Via, &layers)
                );
                assert_eq!(
                    prepared.pair_hole_to_hole(a, Via, &layers, b, Via, &layers),
                    original.pair_hole_to_hole(a, Via, &layers, b, Via, &layers)
                );
            }
        }
    }

    #[test]
    fn custom_bounds_keep_dense_dimensions_and_respect_conditions() {
        use DruItemKind::{Pad, Track, Via};
        let rules: Rules = serde_json::from_str(
            r#"{"width_nm":4000,"clearance_nm":2000,"grid_nm":1000,"edge_clearance_nm":5000}"#,
        )
        .unwrap();
        let nets = [1, 3, u32::MAX].map(|id| Net {
            id,
            name: id.to_string(),
        });
        let mut original = EffectiveRules::from_uniform_rules(rules, &nets);
        original.minimums.min_clearance_nm = 2300;
        original.net_rules.get_mut(&3).unwrap().width_nm = 8000;
        original.dru_rules = parse_kicad_dru(
            br#"(version 1)
            (rule width (layer "F.Cu") (constraint track_width (min 0.006mm) (max 0.007mm)))
            (rule ignored (severity ignore) (constraint track_width (max 0.002mm)))
            (rule edge (condition "A.Type == 'Via'") (constraint edge_clearance (min 0.009mm)))
            (rule pair (condition "A.Type == 'Via' && A.existsOnLayer('B.Cu')")
                (constraint clearance (min 0.006mm)))
            (rule drill (layer "F.Cu") (constraint hole_clearance (min 0.008mm)))
            (rule spacing (layer "B.Cu") (constraint hole_to_hole (min 0.010mm)))"#,
        )
        .unwrap();
        let prepared = PreparedRules::new(original.clone());
        let layers = ["F.Cu".to_owned(), "B.Cu".to_owned()];
        for a in [0, 1, 2, 3, u32::MAX] {
            for layer in &layers {
                assert_eq!(
                    prepared.track_width_for(a, layer).map_err(|e| e.status),
                    original.track_width_for(a, layer).map_err(|e| e.status),
                );
                for kind in [Via, Track] {
                    let span = std::slice::from_ref(layer);
                    assert_eq!(
                        prepared.edge_clearance_for(a, kind, span),
                        original.edge_clearance_for(a, kind, span),
                    );
                    for b in [1, 3, u32::MAX] {
                        for local in [None, Some(6000), Some(9000)] {
                            for first in [&[][..], span, &layers[..]] {
                                let x = (a, kind, first);
                                let y = (b, Pad, span);
                                assert_eq!(
                                    prepared.pair_clearance_on_layer(x, y, layer, local),
                                    original.pair_clearance_on_layer(x, y, layer, local),
                                );
                            }
                        }
                        assert_eq!(
                            prepared.pair_hole_clearance(a, kind, span, b, Pad, &layers),
                            original.pair_hole_clearance(a, kind, span, b, Pad, &layers),
                        );
                        assert_eq!(
                            prepared.pair_hole_to_hole(a, Via, span, b, Via, &layers),
                            original.pair_hole_to_hole(a, Via, span, b, Via, &layers),
                        );
                    }
                }
            }
        }
        assert_eq!(prepared.track_width_for(1, "F.Cu").unwrap(), 6000);
        assert_eq!(
            prepared.track_width_for(3, "F.Cu").unwrap_err().status,
            Status::Unroutable
        );
        assert_eq!(prepared.track_width_for(3, "B.Cu").unwrap(), 8000);
        assert!(prepared.dense.get(3).is_some());
        assert!(prepared.dense.len() <= original.net_rules.len() * 2 + 1);
    }
}
