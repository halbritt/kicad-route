//! Keep room for the pour at plane pads and generated plane connections.
//! A legal signal shortcut can strand a connection on the next refill.
use crate::{
    corners, geometry,
    model::{Failure, Point, Status, Track, Via},
    spatial::{CopperAabb, StaticSpatialIndex, SweptAabb},
    Engine, TransactionError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::ControlFlow,
};

struct Contact {
    lo: Point,
    hi: Point,
    clearance: i64,
}

impl Contact {
    fn near(&self, t: &Track) -> bool {
        geometry::segment_near_rect(
            t.start,
            t.end,
            self.lo,
            self.hi,
            2 * i128::from(self.clearance) + i128::from(t.width_nm),
            true,
        )
    }
}

#[derive(Default)]
struct Landings {
    contacts: BTreeMap<String, Vec<Contact>>,
    short: BTreeMap<u32, usize>,
    index: BTreeMap<String, (i64, StaticSpatialIndex<usize>)>,
}

fn short(t: &Track) -> bool {
    let dx = t.start[0].abs_diff(t.end[0]);
    let dy = t.start[1].abs_diff(t.end[1]);
    dx * dx + dy * dy < (t.width_nm as u64).pow(2)
}

impl Landings {
    fn load(e: &Engine, n: usize) -> Result<Self, Failure> {
        let mut guard = Self::default();
        let mut space = BTreeMap::new();
        let nz = e.input.zones.len();
        let cost = u64::from((n + nz).max(1).ilog2()) + 2;
        e.work
            .search_storage(9 * n + 3 * nz + 2 * e.input.pads.len())?;
        for z in &e.input.zones {
            let gap = z
                .local_clearance_nm
                .max(e.effective_rules.net(z.net).clearance_nm)
                + z.min_thickness_nm;
            for l in &z.layers {
                e.work.charge(cost)?;
                let entry = space.entry((z.net, l.as_str())).or_insert((0, 0));
                entry.0 = gap.max(entry.0);
                entry.1 = z.thermal_gap_nm.max(entry.1);
            }
        }
        // A pad thermal needs room for the relief gap as well as the
        // copper that joins its spokes back into the plane. Preserve its
        // whole envelope, including changes near a corner of a rotated pad.
        for pad in &e.input.pads {
            for l in e.pad_layers(pad) {
                e.work.charge(cost)?;
                let Some(&(gap, thermal)) = space.get(&(pad.net, l.as_str())) else {
                    continue;
                };
                for shape in pad.shape.parts() {
                    e.work.charge(1)?;
                    if let crate::model::Shape::ConvexPolygon { vertices, .. } = shape {
                        e.work.charge_each(vertices.len() as u64)?;
                    }
                }
                let (lo, hi) = pad.copper_bounds();
                guard.contacts.entry(l.clone()).or_default().push(Contact {
                    lo,
                    hi,
                    clearance: gap + pad.thermal_gap_nm.unwrap_or(thermal),
                });
            }
        }
        for t in e.copper.generated() {
            e.work.charge(2 * cost)?;
            if short(t) {
                *guard.short.entry(t.net).or_default() += 1;
            }
            if let Some(&(gap, _)) = space.get(&(t.net, t.layer.as_str())) {
                guard
                    .contacts
                    .entry(t.layer.clone())
                    .or_default()
                    .extend([t.start, t.end].map(|p| Contact {
                        lo: p,
                        hi: p,
                        clearance: gap,
                    }));
            }
        }
        Ok(guard)
    }

    // Repeated queries on candidate shoulders can inspect the same
    // contacts hundreds of times. Index the original envelopes only for
    // the optional pass, once all ordinary landing checks have finished.
    fn index(&mut self, e: &Engine) -> Result<(), Failure> {
        let mut total = 0usize;
        for (layer, contacts) in &self.contacts {
            let n = contacts.len() as u64;
            total = total.saturating_add(contacts.len());
            e.work.search_storage(total.saturating_mul(5))?;
            e.work.charge_each(n * (3 + u64::from(n.max(1).ilog2())))?;
            let mut gap = 0;
            let mut items = Vec::with_capacity(contacts.len());
            for (i, c) in contacts.iter().enumerate() {
                gap = gap.max(c.clearance);
                let id = u32::try_from(i).map_err(|_| {
                    e.work
                        .failure(Status::AdmissionExceeded, "too many plane contacts")
                })?;
                items.push((id, 0, CopperAabb::from_bounds((c.lo, c.hi)), i));
            }
            self.index
                .insert(layer.clone(), (gap, StaticSpatialIndex::new(items)));
        }
        Ok(())
    }

    // Preserve the local zone clearance and room for one minimum strip
    // of fill. Use doubled distances for odd signal widths. The observed
    // fills remain the authority for every connection.
    fn near(&self, e: &Engine, t: &Track) -> Result<bool, Failure> {
        let Some(contacts) = self.contacts.get(&t.layer) else {
            return Ok(false);
        };
        if let Some((gap, index)) = self.index.get(&t.layer) {
            let query = SweptAabb::swept(t.start, t.end, t.width_nm, *gap);
            return Ok(index
                .visit_matching(query, None, &e.work, |_, &i| {
                    e.work.charge_each(1)?;
                    Ok(if contacts[i].near(t) {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    })
                })?
                .is_break());
        }
        e.work.charge_each(contacts.len() as u64)?;
        Ok(contacts.iter().any(|c| c.near(t)))
    }

    fn affected(
        &self,
        e: &Engine,
        original: &BTreeMap<String, &Track>,
    ) -> Result<BTreeSet<u32>, Failure> {
        let mut blocked = BTreeSet::new();
        let mut pieces = BTreeMap::<u32, usize>::new();
        let cost = u64::from(original.len().max(1).ilog2()) + 2;
        for t in e.copper.generated() {
            e.work.charge(4 * cost)?;
            if blocked.contains(&t.net) {
                continue;
            }
            if short(t) {
                let count = pieces.entry(t.net).or_default();
                *count += 1;
                if *count > self.short.get(&t.net).copied().unwrap_or(0) {
                    blocked.insert(t.net);
                    continue;
                }
            }
            if !original.contains_key(&t.id) && self.near(e, t)? {
                blocked.insert(t.net);
            }
        }
        Ok(blocked)
    }
}

pub(super) fn tighten(
    e: &mut Engine,
    fixed: BTreeSet<u32>,
    original: &BTreeMap<String, &Track>,
    vias: &[Via],
) -> Result<Vec<Via>, Failure> {
    let cost = 2 + u64::from(vias.len().max(1).ilog2());
    e.work.search_storage(
        10 * original.len() + 3 * vias.len() + 3 * e.input.zones.len() + 2 * e.input.pads.len(),
    )?;
    e.work.charge_each(vias.len() as u64 * cost)?;
    let ids: BTreeMap<_, _> = e
        .copper
        .generated_vias()
        .zip(vias)
        .map(|(v, old)| (v.id.clone(), old))
        .collect();
    let mut guard = Landings::load(e, original.len())?;
    let mut retry = BTreeSet::new();
    // Roll back the whole pass so that dependent shortcuts cannot be
    // retained alongside copper that would have blocked them. Try once
    // more with affected nets fixed and charge both attempts.
    for _ in 0..2 {
        let result = e.transaction(|tx| {
            let e = &mut *tx.engine;
            e.work.charge_each((fixed.len() + retry.len()) as u64)?;
            let mut held = fixed.clone();
            held.extend(retry.iter().copied());
            corners::trim_on_layers(e, held)?;
            let blocked = guard.affected(e, original)?;
            if !blocked.is_empty() {
                e.work.charge_each(
                    blocked.len() as u64 * (u64::from(original.len().max(1).ilog2()) + 2),
                )?;
                retry = blocked;
                return Err(Failure::new(
                    Status::Unroutable,
                    "shorter joins crowded a landing or added short segments",
                ));
            }
            Ok(())
        });
        match result {
            Ok(()) => break,
            Err(TransactionError::Operation(f)) if f.status == Status::Unroutable => continue,
            Err(other) => return Err(other.into()),
        }
    }
    // Reconsider individual jogs even on a net whose full elbow was
    // rejected above. Keep all original pair and signal protections.
    // Leave room to restore the accepted track and via identities.
    let reserve = original.len() as u64 * (2 + u64::from(original.len().max(1).ilog2()))
        + vias.len() as u64 * cost;
    let allowance = (e.work.remaining() / 5).min(e.work.remaining().saturating_sub(reserve));
    let result = corners::limited(e, allowance, |e| {
        guard.index(e)?;
        if corners::jogs_on_layers(e, fixed, &|engine, t| guard.near(engine, t))?
            && !guard.affected(e, original)?.is_empty()
        {
            return Err(Failure::new(
                Status::Unroutable,
                "jog crowded a landing or added short segments",
            ));
        }
        Ok(())
    });
    match result {
        // Insufficient scratch space or a rejected replacement leaves
        // the preceding landing pass intact. Propagate control failures.
        Err(err) if matches!(err.status, Status::Unroutable | Status::AdmissionExceeded) => (),
        other => other?,
    }
    // Only removals are allowed. Restore the exact identities and
    // properties of every retained via from the validated plan.
    let mut kept = Vec::with_capacity(vias.len());
    for v in e.copper.generated_vias() {
        e.work.charge(cost)?;
        let Some(&old) = ids.get(&v.id) else {
            return Err(Failure::new(Status::Unroutable, "new via on shortcut"));
        };
        let mut saved = v.clone();
        saved.id.clone_from(&old.id);
        if &saved != old {
            return Err(Failure::new(Status::Unroutable, "retained via changed"));
        }
        kept.push(saved);
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::super::tests::board;
    use super::*;

    #[test]
    fn preserve_both_ends_and_half_a_unit_of_signal_width_on_the_occupied_layer() {
        let (mut q, plan) = board();
        q.zones[0].local_clearance_nm = 2;
        q.zones[0].min_thickness_nm = 1;
        let mut e = Engine::new(q).unwrap();
        let mut t = plan.added_tracks[0].clone();
        t.layer = "In1.Cu".into();
        t.net = 2;
        t.start = [15, 20];
        t.end = [80, 20];
        e.operation(|tx| {
            let e = &mut *tx.engine;
            e.copper.insert(t.clone(), &e.work)?;
            let guard = Landings::load(e, 1)?;
            t.net = 1;
            t.width_nm = 3;
            for x in [15, 80] {
                t.start = [x - 5, 24];
                t.end = [x + 5, 24];
                assert!(guard.near(e, &t)?);
                t.start[1] = 25;
                t.end[1] = 25;
                assert!(!guard.near(e, &t)?);
            }
            t.start = [10, 24];
            t.end = [20, 24];
            t.layer = "In2.Cu".into();
            assert!(!guard.near(e, &t)?);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn reserve_the_pad_specific_thermal_gap_on_its_face() {
        let (mut q, plan) = board();
        let z = &mut q.zones[0];
        z.layers[0] = "F.Cu".into();
        z.layer_fills[0].layer = "F.Cu".into();
        z.local_clearance_nm = 2;
        z.thermal_gap_nm = 2;
        z.min_thickness_nm = 1;
        q.pads[0].net = z.net;
        q.pads[0].thermal_gap_nm = Some(5);
        let e = Engine::new(q).unwrap();
        let guard = Landings::load(&e, 0).unwrap();
        let mut t = plan.added_tracks[0].clone();
        // Center at y=10, pad radius 2, clearance 2, web 1,
        // relief gap 5 and trace half width 1.
        t.start = [5, 21];
        t.end = [22, 21];
        assert!(guard.near(&e, &t).unwrap());
        t.start[1] = 22;
        t.end[1] = 22;
        assert!(!guard.near(&e, &t).unwrap());
        t.layer = "B.Cu".into();
        t.start[1] = 12;
        t.end[1] = 12;
        assert!(!guard.near(&e, &t).unwrap());
    }

    #[test]
    fn a_short_segment_allowance_stays_with_its_own_net() {
        let (q, plan) = board();
        let mut e = Engine::new(q).unwrap();
        let mut t = plan.added_tracks[0].clone();
        t.start = [15, 20];
        t.end = [16, 20];
        t.width_nm = 2;
        assert!(short(&t));
        e.operation(|tx| {
            let e = &mut *tx.engine;
            e.copper.insert(t.clone(), &e.work)?;
            let guard = Landings::load(e, 1)?;
            assert!(guard.affected(e, &BTreeMap::new())?.is_empty());
            t.net = 2;
            e.copper.insert(t.clone(), &e.work)?;
            assert_eq!(guard.affected(e, &BTreeMap::new())?, BTreeSet::from([2]));
            t.end = [17, 20];
            assert!(!short(&t));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn indexed_landings_match_linear_checks_at_different_gaps_and_widths() {
        let (q, plan) = board();
        let e = Engine::new(q).unwrap();
        let mut guard = Landings::default();
        for layer in ["F.Cu", "B.Cu"] {
            let contacts = guard.contacts.entry(layer.into()).or_default();
            for i in 0..64 {
                let x = i % 8 * 14;
                let y = i / 8 * 14 + if layer == "B.Cu" { 7 } else { 0 };
                contacts.push(Contact {
                    lo: [x, y],
                    hi: [x + i % 5, y + i % 3],
                    clearance: i % 6,
                });
            }
        }
        let mut t = plan.added_tracks[0].clone();
        let mut linear = Vec::new();
        for layer in ["F.Cu", "B.Cu", "In1.Cu"] {
            t.layer = layer.into();
            for width in [1, 2, 3, 6] {
                t.width_nm = width;
                for y in -10..=112 {
                    t.start = [11, y];
                    for end in [[25, y], [23, y + 12], [25, y - 14], [11, y + 9]] {
                        t.end = end;
                        linear.push((t.clone(), guard.near(&e, &t).unwrap()));
                    }
                }
            }
        }
        guard.index(&e).unwrap();
        for (track, expected) in linear {
            assert_eq!(guard.near(&e, &track).unwrap(), expected, "{track:?}");
        }
    }
}
