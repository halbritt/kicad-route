//! A validated board without custom rules has layer-independent dimensions.
//! Keep the frequently used numbers together in net-code order. Preserve
//! the map for sparse codes, custom rule evaluation and the wire format.
use super::*;

#[derive(Clone, Copy)]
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
}

impl std::ops::Deref for PreparedRules {
    type Target = EffectiveRules;

    fn deref(&self) -> &Self::Target {
        &self.rules
    }
}

impl PreparedRules {
    pub(crate) fn new(rules: EffectiveRules) -> Self {
        let mut dense = Vec::new();
        if rules.dru_rules.is_empty() {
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
            dense = vec![dimensions(rules.net(0)); last.min(count) + 1];
            for (&id, n) in &rules.net_rules {
                let Some(slot) = dense.get_mut(id as usize) else {
                    break;
                };
                *slot = dimensions(n);
            }
        }
        Self { rules, dense }
    }

    #[inline]
    pub fn track_width_for(&self, net: u32, layer: &str) -> Result<i64, Failure> {
        if let Some(n) = self.dense.get(net as usize) {
            return Ok(n.width);
        }
        self.rules.track_width_for(net, layer)
    }

    #[inline]
    pub fn edge_clearance_for(&self, net: u32, kind: DruItemKind, layers: &[String]) -> i64 {
        if let Some(n) = self.dense.get(net as usize) {
            return n.edge;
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
            return na.clearance.max(nb.clearance).max(local.unwrap_or(0));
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
            return na.hole.max(nb.hole);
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
            return na.hole_to_hole.max(nb.hole_to_hole);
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
}
