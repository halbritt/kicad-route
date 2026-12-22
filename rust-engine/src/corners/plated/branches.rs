//! Shorten a generated branch by moving its layer change into a plated hole.
//! Only degree-two chains can move. A junction may end the replacement.
use super::super::junctions::{dot, far};
use super::*;
use crate::model::{DrillShape, Track, Via, ViaKind};

pub(super) struct Branch {
    old: Vec<Track>,
    via: String,
}
impl Branch {
    pub(super) fn remove(self, e: &mut Engine, net: u32) -> Result<(), Failure> {
        if !e.copper.remove_one_via(net, &self.via, &e.work)? {
            return Err(Failure::new(Status::InternalError, "missing branch via"));
        }
        for t in self.old {
            if !e
                .copper
                .remove_one_track(net, &t.layer, t.start, t.end, &e.work)?
            {
                return Err(Failure::new(Status::InternalError, "missing branch track"));
            }
        }
        Ok(())
    }
}
type Plan = Result<Option<(Branch, Vec<PathEdge>)>, Failure>;
struct Net<'a> {
    e: &'a Engine,
    net: u32,
    pins: &'a [usize],
    tracks: Vec<&'a Track>,
    vias: Vec<&'a Via>,
    stop: u64,
}
impl Net<'_> {
    fn spend(&self, n: usize) -> Result<bool, Failure> {
        if n as u64 > self.stop.saturating_sub(self.e.work.used()) {
            return Ok(false);
        }
        self.e.work.charge_each(n as u64)?;
        Ok(true)
    }

    // Both layers must be present. Keep the whole trace cap inside a
    // circular hole with copper around its full circumference.
    fn plated(&self, p: Point, layers: u32, width: i64) -> Result<bool, Failure> {
        if !self.spend(self.pins.len())? {
            return Ok(false);
        }
        for &i in self.pins {
            let pad = &self.e.input.pads[i];
            let Some(DrillShape::Circle { diameter_nm: d }) = pad.drill else {
                continue;
            };
            if d < width || 2 * length(p, pad.at, true) > (d - width) as u64 {
                continue;
            }
            if let Some((center, span)) = pad.axial_extents_2x() {
                if center == pad.at.map(|v| v * 2)
                    && span[0].min(span[1]) > d
                    && Copper::Pad(pad).layer_mask(self.e.all_layers_slice()) & layers == layers
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
    // Retain every other contact, including taps in the interior of a segment.
    // The first end moves to another layer at the pin. At the far end an
    // existing bend must not become sharper.
    fn clear(&self, remove: &[usize], via: &Via, edges: &[PathEdge]) -> Result<bool, Failure> {
        if !self.spend((2 * remove.len() + edges.len() + 4).saturating_mul(self.tracks.len()))? {
            return Ok(false);
        }
        let template = self.tracks[*remove.last().unwrap()];
        let mut new = Vec::with_capacity(edges.len());
        for edge in edges {
            let &PathEdge::Track { start, end, .. } = edge else {
                return Ok(false);
            };
            new.push(Track {
                start,
                end,
                ..template.clone()
            });
        }
        let a = new[0].start;
        let b = new.last().unwrap().end;
        let old = || remove.iter().map(|&i| self.tracks[i]);
        for (i, &t) in self.tracks.iter().enumerate() {
            if remove.contains(&i) {
                continue;
            }
            if geometry::track_connects_via(t, via) {
                return Ok(false);
            }
            for q in old().chain(&new) {
                if q.layer != t.layer || !geometry::tracks_connect(t, q) {
                    continue;
                }
                let shared = |p| far(t, p).is_some() && far(q, p).is_some();
                if !shared(a) && !shared(b) {
                    return Ok(false);
                }
            }
            if t.layer == template.layer {
                if let Some(p) = far(t, a) {
                    if dot(p, a, new[0].end) > 0 {
                        return Ok(false);
                    }
                }
                if let Some(p) = far(t, b) {
                    let next = dot(p, b, new.last().unwrap().start);
                    if next > 0 || next.signum() > dot(p, b, far(template, b).unwrap()).signum() {
                        return Ok(false);
                    }
                }
            }
        }
        let others = self
            .pins
            .iter()
            .map(|&i| Copper::Pad(&self.e.input.pads[i]))
            .chain(
                self.vias
                    .iter()
                    .filter(|v| v.id != via.id)
                    .map(|v| Copper::Via(v)),
            );
        for other in others {
            if !self.spend(1)? {
                return Ok(false);
            }
            let contact = |obj| other.native_contact(obj, &self.e.layer_names, &self.e.work);
            if contact(Copper::Via(via))? {
                return Ok(false);
            }
            let mut before = false;
            let mut after = false;
            for t in old() {
                before |= contact(Copper::Track(t))?;
            }
            for t in &new {
                after |= contact(Copper::Track(t))?;
            }
            if before != after {
                return Ok(false);
            }
        }
        Ok(true)
    }
    // Follow one arm to its plated end. On the other arm try replacing
    // progressively longer prefixes, stopping before the next split.
    fn try_side(&self, v: &Via, from: usize, to: usize) -> Plan {
        let layer = self.e.layer_index(&self.tracks[to].layer).unwrap();
        let width = self.tracks[from].width_nm;
        if !self.e.layer_policy.track_allowed(self.net, layer)
            || self
                .e
                .effective_rules
                .track_width_for(self.net, self.e.layer_name(layer))?
                != width
        {
            return Ok(None);
        }
        let layers = (1u32 << layer)
            | Copper::Track(self.tracks[from]).layer_mask(self.e.all_layers_slice());
        let mut remove = Vec::new();
        let mut max_length = 0;
        let mut receiving = 0;
        let mut pin = None;
        for start in [from, to] {
            let mut idx = start;
            let mut p = v.at;
            loop {
                if !self.spend(self.tracks.len() + self.vias.len() + remove.len() + 1)? {
                    return Ok(None);
                }
                let t = self.tracks[idx];
                if t.locked || t.width_nm != width || remove.contains(&idx) {
                    return Ok(None);
                }
                remove.push(idx);
                p = far(t, p).unwrap();
                if p == v.at {
                    return Ok(None);
                }
                let d = length(t.start, t.end, false);
                max_length += d;
                if start == to {
                    receiving += d;
                }
                let plated = self.plated(p, layers, width)?;
                if start == from && plated {
                    pin = Some(p);
                    break;
                }
                let via = self.vias.iter().any(|other| other.at == p);
                if let Some(a) = pin {
                    if a == p {
                        return Ok(None);
                    }
                    // On an interlayer pour, limit extra trace area on the receiving
                    // layer to the nominal land area freed in excess of a track cap.
                    // Round π down to 3. This is an area budget only,
                    // connectivity through the pour still needs native refill.
                    let limit = if self.e.layer_count() > 2 && self.e.has_multilayer_refill {
                        let d = v.diameter_nm as u64;
                        let w = width as u64;
                        receiving + 3 * (d * d).saturating_sub(w * w) / (4 * w)
                    } else {
                        max_length
                    };
                    let l = Layer {
                        e: self.e,
                        net: self.net,
                        layer,
                        width,
                        tracks: remove.len(),
                        max_length: max_length.min(limit),
                        stop: self.stop,
                    };
                    if let Some(path) = l.shortest(a, p)? {
                        if self.clear(&remove, v, &path)? {
                            return Ok(Some((
                                Branch {
                                    old: remove.iter().map(|&k| self.tracks[k].clone()).collect(),
                                    via: v.id.clone(),
                                },
                                path,
                            )));
                        }
                    }
                }
                if via || plated {
                    return Ok(None);
                }
                let mut next = self
                    .tracks
                    .iter()
                    .enumerate()
                    .filter(|&(i, q)| i != idx && q.layer == t.layer && far(q, p).is_some());
                let Some((i, _)) = next.next() else {
                    return Ok(None);
                };
                if next.next().is_some() {
                    return Ok(None);
                }
                idx = i;
            }
        }
        Ok(None)
    }
    fn plan(&self) -> Plan {
        for v in &self.vias {
            if !self.spend(1 + self.tracks.len())? {
                break;
            }
            if v.locked || v.kind != ViaKind::Through {
                continue;
            }
            let mut hits = self
                .tracks
                .iter()
                .enumerate()
                .filter(|(_, t)| far(t, v.at).is_some());
            let (Some((a, aa)), Some((b, bb)), None) = (hits.next(), hits.next(), hits.next())
            else {
                continue;
            };
            if aa.layer == bb.layer || aa.width_nm != bb.width_nm {
                continue;
            }
            for (i, j) in [(a, b), (b, a)] {
                if let Some(edit) = self.try_side(v, i, j)? {
                    return Ok(Some(edit));
                }
            }
        }
        Ok(None)
    }
}

pub(super) fn propose(e: &Engine, net: u32, pins: &[usize], stop: u64) -> Plan {
    if e.hole_spatial.is_empty() || stop.saturating_sub(e.work.used()) < pins.len() as u64 {
        return Ok(None);
    }
    e.work.charge_each(pins.len() as u64)?;
    if !pins.iter().any(|&i| e.input.pads[i].drill.is_some()) {
        return Ok(None);
    }
    let view = Net {
        e,
        net,
        pins,
        tracks: e.copper.net_generated_tracks(net),
        vias: e.copper.net_generated_vias(net),
        stop,
    };
    e.work
        .charge_each((view.tracks.len() + view.vias.len()) as u64)?;
    view.plan()
}
