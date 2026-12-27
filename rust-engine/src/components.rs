//! Connected components of supported copper. Imported junctions keep native
//! contact semantics. New tracks must reach the copper body they join.
//! Nodes borrow the authoritative board state.
use crate::{
    budget::WorkBudget,
    geometry,
    model::{
        CopperGraphic, Failure, GraphicShape, Input, OutlinePolygon, Pad, Point, Status, Track,
        Via, Zone,
    },
    zones::{resolve_pad_zone_connection, ResolvedPadZoneConnection},
};

use std::collections::BTreeMap;

mod contacts;
mod shared;
pub(crate) mod sweep;
use contacts::{Contacts, Properties};
pub(crate) use shared::Partitions;

pub(crate) fn layer_bit(stackup: &[String], layer: &str) -> u32 {
    stackup
        .iter()
        .position(|l| l == layer)
        .map_or(0, |idx| 1u32 << idx)
}

pub(crate) fn span_mask(start_idx: usize, end_idx: usize) -> u32 {
    let mut m = 0u32;
    for i in start_idx..=end_idx {
        if i < 32 {
            m |= 1u32 << i;
        }
    }
    m
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum PadContact {
    ClippedApproach,
    Landing,
}

#[derive(Clone, Copy)]
pub(crate) enum Copper<'a> {
    Pad(&'a Pad),
    Track(&'a Track),
    Graphic(&'a CopperGraphic),
    Via(&'a Via),
    ZoneFill {
        layer_idx: usize,
        zone: &'a Zone,
        poly: &'a OutlinePolygon,
    },
}
impl<'a> Copper<'a> {
    pub(crate) fn refillable_surface(self) -> Option<(usize, &'a str)> {
        match self {
            Self::ZoneFill {
                layer_idx, zone, ..
            } if zone.refillable => Some((layer_idx, zone.id.as_str())),
            _ => None,
        }
    }

    pub(crate) fn copper_bounds(self) -> (Point, Point) {
        match self {
            Self::Pad(p) => p.copper_bounds(),
            Self::Track(t) => t.copper_bounds(),
            Self::Graphic(g) => g.copper_bounds(),
            Self::Via(v) => {
                let r = (v.diameter_nm + 1) / 2;
                ([v.at[0] - r, v.at[1] - r], [v.at[0] + r, v.at[1] + r])
            }
            Self::ZoneFill { poly, .. } => {
                let mut lo = [i64::MAX, i64::MAX];
                let mut hi = [i64::MIN, i64::MIN];
                for p in &poly.outer {
                    lo[0] = lo[0].min(p[0]);
                    lo[1] = lo[1].min(p[1]);
                    hi[0] = hi[0].max(p[0]);
                    hi[1] = hi[1].max(p[1]);
                }
                (lo, hi)
            }
        }
    }

    pub(crate) fn layer_mask(self, stackup: &[String]) -> u32 {
        match self {
            Self::Pad(p) => {
                if p.layers.is_empty() {
                    layer_bit(stackup, "F.Cu")
                } else {
                    p.layers.iter().fold(0u32, |m, l| m | layer_bit(stackup, l))
                }
            }
            Self::Track(t) => layer_bit(stackup, &t.layer),
            Self::Graphic(g) => layer_bit(stackup, &g.layer),
            Self::Via(v) => {
                let Some(s) = stackup.iter().position(|l| l == &v.start_layer) else {
                    return 0;
                };
                let Some(e) = stackup.iter().position(|l| l == &v.end_layer) else {
                    return 0;
                };
                if s <= e {
                    span_mask(s, e)
                } else {
                    0
                }
            }
            Self::ZoneFill { layer_idx, .. } => {
                if layer_idx < 32 {
                    1u32 << layer_idx
                } else {
                    0
                }
            }
        }
    }

    pub(crate) fn primitive_count(self) -> u64 {
        match self {
            Self::Pad(p) => p.shape.parts().len() as u64,
            _ => 1,
        }
    }

    pub(crate) fn touches(
        self,
        other: Self,
        stackup: &[String],
        both_from_input: impl Fn(&str, &str) -> bool,
    ) -> bool {
        if (self.layer_mask(stackup) & other.layer_mask(stackup)) == 0 {
            return false;
        }
        self.touches_on_shared_layer(other, both_from_input, None)
    }

    fn fill_contacts(
        self,
        props: &Properties,
        available: usize,
    ) -> Option<geometry::FillContacts<'a>> {
        let Self::ZoneFill { poly, .. } = self else {
            return None;
        };
        Some(geometry::FillContacts::new(poly, props.bounds, available))
    }

    fn touches_on_shared_layer(
        self,
        other: Self,
        both_from_input: impl Fn(&str, &str) -> bool,
        row: Option<&mut geometry::FillContacts<'_>>,
    ) -> bool {
        match (self, other) {
            (Self::Pad(a), Self::Pad(b)) => geometry::pads_touch(a, b),
            (Self::Track(t), Self::Pad(p)) | (Self::Pad(p), Self::Track(t)) => {
                if both_from_input(&t.id, &p.id) {
                    geometry::track_connects_pad(t, p)
                } else {
                    geometry::track_lands_on_pad(t, p)
                }
            }
            (Self::Track(a), Self::Track(b)) => {
                geometry::tracks_land_together(a, b)
                    || (geometry::tracks_connect(a, b) && both_from_input(&a.id, &b.id))
            }
            (Self::Graphic(g), Self::Track(t)) | (Self::Track(t), Self::Graphic(g)) => {
                if !both_from_input(&t.id, &g.id) {
                    geometry::track_lands_on_graphic(t, g)
                } else {
                    geometry::track_connects_graphic(t, g)
                }
            }
            (Self::Graphic(g), Self::Pad(p)) | (Self::Pad(p), Self::Graphic(g)) => {
                geometry::graphic_connects_pad(g, p)
            }
            (Self::Graphic(a), Self::Graphic(b)) => geometry::graphics_connect(a, b),
            (Self::Via(v), Self::Pad(p)) | (Self::Pad(p), Self::Via(v)) => {
                if both_from_input(&v.id, &p.id) {
                    geometry::via_connects_pad(v, p)
                } else {
                    geometry::via_lands_on_pad(v, p)
                }
            }
            (Self::Via(v), Self::Track(t)) | (Self::Track(t), Self::Via(v)) => {
                geometry::via_anchored_on_track(v, t)
                    || (geometry::track_connects_via(t, v) && both_from_input(&t.id, &v.id))
            }
            (Self::Via(v), Self::Graphic(g)) | (Self::Graphic(g), Self::Via(v)) => {
                if both_from_input(&v.id, &g.id) {
                    geometry::via_connects_graphic(v, g)
                } else {
                    geometry::via_lands_on_graphic(v, g)
                }
            }
            (Self::Via(a), Self::Via(b)) => {
                if both_from_input(&a.id, &b.id) {
                    geometry::vias_connect(a, b)
                } else {
                    geometry::vias_land_together(a, b)
                }
            }
            (Self::ZoneFill { zone, poly, .. }, Self::Pad(p))
            | (Self::Pad(p), Self::ZoneFill { zone, poly, .. }) => {
                resolve_pad_zone_connection(p, zone) != ResolvedPadZoneConnection::None
                    && row.map_or_else(
                        || geometry::zone_fill_connects_pad(&poly.outer, &poly.holes, p),
                        |fill| fill.connects_pad(p),
                    )
            }
            (Self::ZoneFill { poly, zone, .. }, Self::Track(t))
            | (Self::Track(t), Self::ZoneFill { poly, zone, .. }) => {
                if both_from_input(&t.id, &zone.id) {
                    row.map_or_else(
                        || geometry::track_connects_filled_polygon(t, &poly.outer, &poly.holes),
                        |fill| fill.connects_track(t),
                    )
                } else {
                    geometry::track_lands_on_filled_polygon(t, &poly.outer, &poly.holes)
                }
            }
            (Self::ZoneFill { poly, zone, .. }, Self::Via(v))
            | (Self::Via(v), Self::ZoneFill { poly, zone, .. }) => {
                if both_from_input(&v.id, &zone.id) {
                    row.map_or_else(
                        || geometry::via_connects_filled_polygon(v, &poly.outer, &poly.holes),
                        |fill| fill.connects_via(v),
                    )
                } else {
                    geometry::via_lands_on_filled_polygon(v, &poly.outer, &poly.holes)
                }
            }
            (Self::ZoneFill { poly, .. }, Self::Graphic(g))
            | (Self::Graphic(g), Self::ZoneFill { poly, .. }) => {
                geometry::graphic_connects_filled_polygon(g, &poly.outer, &poly.holes)
            }
            (Self::ZoneFill { poly: pa, .. }, Self::ZoneFill { poly: pb, .. }) => {
                geometry::filled_polygons_overlap(&pa.outer, &pa.holes, &pb.outer, &pb.holes)
            }
        }
    }

    /// KiCad clearance exceptions for a same-net pad or existing via use
    /// native land contact, including copper touching incidentally.
    pub(crate) fn native_contact(
        self,
        other: Self,
        stackup: &[String],
        work: &WorkBudget,
    ) -> Result<bool, Failure> {
        work.charge(self.primitive_count() * other.primitive_count())?;
        Ok(self.touches(other, stackup, |_, _| true))
    }

    pub(crate) fn touches_route(
        self,
        route: &Track,
        stackup: &[String],
        work: &WorkBudget,
    ) -> Result<bool, Failure> {
        self.route_contact(route, stackup, work, PadContact::Landing)
    }

    pub(crate) fn route_contact(
        self,
        route: &Track,
        stackup: &[String],
        work: &WorkBudget,
        pad_contact: PadContact,
    ) -> Result<bool, Failure> {
        work.charge(self.primitive_count())?;
        // A track asks about one layer. On a plated pad, computing
        // the whole padstack mask would resolve every layer by name.
        if let Self::Pad(pad) = self {
            if !pad.layers.is_empty() {
                if !pad.layers.contains(&route.layer) || !stackup.contains(&route.layer) {
                    return Ok(false);
                }
                return Ok(self.route_contact_on_layer(route, pad_contact));
            }
        }
        if self.layer_mask(stackup) & layer_bit(stackup, &route.layer) == 0 {
            return Ok(false);
        }
        Ok(self.route_contact_on_layer(route, pad_contact))
    }

    pub(crate) fn route_contact_on_layer(self, route: &Track, pad_contact: PadContact) -> bool {
        match self {
            Self::Pad(p) if pad_contact == PadContact::ClippedApproach => {
                geometry::track_connects_pad(route, p)
            }
            Self::Pad(p) => geometry::track_lands_on_pad(route, p),
            Self::Track(t) => geometry::tracks_land_together(route, t),
            Self::Graphic(g) => geometry::track_lands_on_graphic(route, g),
            Self::Via(v) => geometry::track_lands_on_via(route, v),
            Self::ZoneFill { poly, .. } => {
                geometry::track_lands_on_filled_polygon(route, &poly.outer, &poly.holes)
            }
        }
    }

    pub(crate) fn touches_via(
        self,
        via: &Via,
        stackup: &[String],
        work: &WorkBudget,
    ) -> Result<bool, Failure> {
        work.charge(self.primitive_count())?;
        if (self.layer_mask(stackup) & Copper::Via(via).layer_mask(stackup)) == 0 {
            return Ok(false);
        }
        Ok(self.via_contact(via))
    }

    // Caller has charged the primitives and checked for a shared layer.
    pub(crate) fn via_contact(self, via: &Via) -> bool {
        match self {
            Self::Pad(p) => geometry::via_lands_on_pad(via, p),
            Self::Track(t) => geometry::via_anchored_on_track(via, t),
            Self::Graphic(g) => geometry::via_lands_on_graphic(via, g),
            Self::Via(v) => geometry::vias_land_together(via, v),
            Self::ZoneFill { poly, .. } => {
                geometry::via_lands_on_filled_polygon(via, &poly.outer, &poly.holes)
            }
        }
    }
    /// First integer endpoint in the convex contact interval along an edge.
    /// A prefix capsule touches iff the edge has entered that interval, so the
    /// exact swept-contact predicate is monotone in prefix length. Bisection
    /// locates its first integer length; the final cap check rejects an interval
    /// lying entirely between integer endpoints. No square roots or tolerance.
    pub(crate) fn attachment(
        self,
        a: Point,
        b: Point,
        net: u32,
        width: i64,
        layer: &str,
        stackup: &[String],
        work: &WorkBudget,
        pad_contact: PadContact,
    ) -> Result<Option<Point>, Failure> {
        if (self.layer_mask(stackup) & layer_bit(stackup, layer)) == 0 {
            return Ok(None);
        }
        let k = if a[0] != b[0] { 0 } else { 1 };
        let length = (b[k] - a[k]).abs();
        if length == 0 {
            return Ok(None);
        }
        let point = |distance| {
            let mut p = a;
            p[k] += distance * (b[k] - a[k]).signum();
            p
        };
        // Layer membership is fixed for all prefix and cap probes.
        let parts = self.primitive_count();
        let contact = |start, end| -> Result<bool, Failure> {
            work.charge(parts)?;
            let probe = Track {
                id: String::new(),
                net,
                start,
                end,
                width_nm: width,
                locked: false,
                layer: String::new(),
            };
            Ok(self.route_contact_on_layer(&probe, pad_contact))
        };
        if !contact(a, b)? {
            return Ok(None);
        }
        let mut lo = 1;
        let mut hi = length;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if contact(a, point(mid))? {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        let p = point(lo);
        Ok(contact(p, p)?.then_some(p))
    }
    pub(crate) fn anchors(self, bounds_min: Point, grid_nm: i64) -> Vec<Point> {
        let grid_box_around = |c: Point, extra: Option<Point>| {
            let mut pts = vec![c];
            if let Some(alt) = extra {
                if alt != c {
                    pts.push(alt);
                }
            }
            let gx_lo = bounds_min[0] + (c[0] - bounds_min[0]).div_euclid(grid_nm) * grid_nm;
            let gx_hi = if gx_lo == c[0] {
                gx_lo
            } else {
                gx_lo + grid_nm
            };
            let gy_lo = bounds_min[1] + (c[1] - bounds_min[1]).div_euclid(grid_nm) * grid_nm;
            let gy_hi = if gy_lo == c[1] {
                gy_lo
            } else {
                gy_lo + grid_nm
            };
            for gx in [gx_lo, gx_hi] {
                for gy in [gy_lo, gy_hi] {
                    let pt = [gx, gy];
                    if !pts.contains(&pt) {
                        pts.push(pt);
                    }
                }
            }
            pts
        };
        match self {
            Self::Pad(p) => grid_box_around(p.copper_center(), Some(p.at)),
            Self::Via(v) => grid_box_around(v.at, None),
            Self::Track(t) => {
                let mut points = vec![t.start, t.end];
                if let Some(axis) = (0..2).find(|&k| t.start[1 - k] == t.end[1 - k]) {
                    let delta = t.end[axis] - t.start[axis];
                    let steps = delta.abs() / grid_nm;
                    if steps >= 4 {
                        // Stay on the start's search lattice and on the copper centerline.
                        let at_step = |step| {
                            let mut point = t.start;
                            point[axis] += delta.signum() * step * grid_nm;
                            point
                        };
                        points.push(at_step(steps / 2));
                        if steps >= 8 {
                            let quarter = steps / 4;
                            points.push(at_step(quarter));
                            points.push(at_step(steps - quarter));
                        }
                    }
                }
                points
            }
            Self::Graphic(g) => match &g.shape {
                GraphicShape::Segment { start, end, .. } => vec![*start, *end],
                GraphicShape::Arc {
                    start, mid, end, ..
                } => vec![*start, *mid, *end],
                GraphicShape::Circle {
                    center,
                    radius_nm,
                    filled,
                    ..
                } => {
                    if *filled {
                        vec![*center]
                    } else {
                        vec![
                            [center[0] + radius_nm, center[1]],
                            [center[0] - radius_nm, center[1]],
                            [center[0], center[1] + radius_nm],
                            [center[0], center[1] - radius_nm],
                        ]
                    }
                }
                GraphicShape::Polygon { outer, .. } => outer.first().copied().into_iter().collect(),
            },
            Self::ZoneFill { poly, .. } => {
                let mut pts = Vec::new();
                let n = poly.outer.len();
                if n > 0 {
                    for idx in [0, n / 4, n / 2, (3 * n) / 4] {
                        for pt in grid_box_around(poly.outer[idx], None) {
                            if !pts.contains(&pt) {
                                pts.push(pt);
                            }
                        }
                    }
                }
                pts
            }
        }
    }
}

pub(crate) struct Indexes {
    pub(crate) jumper_groups: BTreeMap<String, usize>,
    pub(crate) net_ties: crate::net_tie::Index,
}

/// Index the native footprint connections once. They affect electrical
/// components only, never copper geometry or physical landing predicates.
pub(crate) fn jumper_groups(
    input: &Input,
    work: &WorkBudget,
) -> Result<BTreeMap<String, usize>, Failure> {
    let mut groups = BTreeMap::new();
    if input
        .components
        .iter()
        .all(|c| c.jumper_pad_groups.is_empty())
    {
        return Ok(groups);
    }
    work.charge(input.pads.len() as u64)?;
    let pads: BTreeMap<_, _> = input.pads.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut links: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for c in &input.components {
        work.charge(1)?;
        for members in &c.jumper_pad_groups {
            work.charge(1 + members.len() as u64)?;
            if members.len() < 2 {
                return Err(Failure::new(
                    Status::Invalid,
                    "a jumper pad group needs at least two pads",
                ));
            }
            let anchor = members[0].as_str();
            let mut net = None;
            for id in members {
                let pad = pads.get(id.as_str()).ok_or_else(|| {
                    Failure::new(Status::Invalid, "unknown pad in jumper pad group")
                })?;
                if pad.footprint_ref.as_deref().unwrap_or("") != c.ref_des
                    || pad.net == 0
                    || net.is_some_and(|n| n != pad.net)
                {
                    return Err(Failure::new(
                        Status::Invalid,
                        "jumper pads must belong to the same footprint and net",
                    ));
                }
                net = Some(pad.net);
                if id != anchor {
                    links.entry(anchor).or_default().push(id);
                    links.entry(id).or_default().push(anchor);
                }
            }
        }
    }
    // KiCad permits overlapping custom groups; one physical pad can join them.
    while let Some((&root, _)) = links.first_key_value() {
        let group = groups.len();
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            work.charge(1)?;
            if let Some(neighbors) = links.remove(id) {
                groups.insert(id.to_owned(), group);
                pending.extend(neighbors);
            }
        }
    }
    Ok(groups)
}

pub(crate) fn partition<'a>(
    items: Vec<Copper<'a>>,
    stackup: &[String],
    work: &WorkBudget,
    jumper_groups: &BTreeMap<String, usize>,
    both_from_input: impl Fn(&str, &str) -> bool,
) -> Result<Vec<Vec<Copper<'a>>>, Failure> {
    let mut groups = Vec::new();
    walk(
        &items,
        stackup,
        work,
        jumper_groups,
        both_from_input,
        |i, start| {
            if start {
                groups.push(Vec::new());
            }
            groups.last_mut().unwrap().push(items[i]);
        },
    )?;
    Ok(groups)
}

fn walk(
    items: &[Copper<'_>],
    stackup: &[String],
    work: &WorkBudget,
    jumper_groups: &BTreeMap<String, usize>,
    both_from_input: impl Fn(&str, &str) -> bool,
    mut emit: impl FnMut(usize, bool),
) -> Result<(), Failure> {
    work.charge(items.len() as u64)?;
    let group_ids: Vec<_> = if jumper_groups.is_empty() {
        Vec::new()
    } else {
        work.charge(items.len() as u64)?;
        items
            .iter()
            .map(|item| match item {
                Copper::Pad(p) => jumper_groups.get(&p.id).copied(),
                _ => None,
            })
            .collect()
    };
    // Resolve the same stackup and conservative outward envelopes once per
    // item, including rounded pads and arcs. Keep the visitation order and
    // the exact logical pair charges, even for disjoint boxes. Jumper links
    // are electrical connections independent of geometry and layer.
    let properties: Vec<_> = items
        .iter()
        .map(|item| Properties {
            layers: item.layer_mask(stackup),
            bounds: crate::spatial::CopperAabb::from_bounds(item.copper_bounds()),
            parts: item.primitive_count(),
        })
        .collect();
    let contacts = Contacts::build(&properties, work, group_ids.is_empty());
    let available = work.limits().max_search_entries - contacts.stored_entries();
    let mut seen = vec![false; items.len()];
    let mut pending = Vec::new();
    let mut remaining: u64 = properties.iter().map(|v| v.parts).sum();
    let unit_cost = properties.iter().all(|v| v.parts == 1);
    for root in 0..items.len() {
        work.charge(1)?;
        if seen[root] {
            continue;
        }
        seen[root] = true;
        remaining -= properties[root].parts;
        pending.push(root);
        while let Some(i) = pending.pop() {
            work.charge(1)?;
            emit(i, i == root);
            let a = &properties[i];
            // Each row inspects every item, and compares primitives only
            // for unseen items. Discovering j never marks a later column.
            // For compound pads, replay each charge at a budget boundary.
            let cost = items.len() as u64 + a.parts * remaining;
            let paid = if unit_cost {
                work.charge_each(cost)?;
                true
            } else {
                work.try_replay(cost)
            };
            if paid && remaining == 0 {
                continue;
            }
            let mut row = items[i].fill_contacts(a, available);
            contacts.visit(i, paid, |j| {
                if !paid {
                    work.charge(1)?;
                }
                if seen[j] {
                    return Ok(());
                }
                let b = &properties[j];
                if !paid {
                    work.charge(a.parts * b.parts)?;
                }
                let linked =
                    !group_ids.is_empty() && group_ids[i].is_some() && group_ids[i] == group_ids[j];
                if linked
                    || (a.layers & b.layers != 0
                        && a.bounds.overlaps(b.bounds)
                        && items[i].touches_on_shared_layer(
                            items[j],
                            &both_from_input,
                            row.as_mut(),
                        ))
                {
                    seen[j] = true;
                    remaining -= b.parts;
                    pending.push(j);
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}
