//! Proposal search over connected horizontal intervals. Exact insertion
//! validates the selected edges against the original board in a transaction.
use super::*;

struct Raster {
    first: i64,
    pitch: i64,
    half: i64,
    height: usize,
    x: X,
    y: X,
    owner: u32,
    wide: bool,
    lines: Vec<Vec<(X, u32)>>,
    total: usize,
    cap: usize,
}
impl Raster {
    fn new(e: &Engine, pitch: i64, b: Bounds, margin: i64, via: bool, held: usize) -> R<Self> {
        let bounds = e.input.bounds;
        let height = ((bounds.max[1] - bounds.min[1]) / pitch + 1) as usize;
        let first = bounds.min[1] + (bounds.max[1] - bounds.min[1]) % pitch / 2;
        let cap = e.input.limits.max_search_entries.saturating_sub(held);
        e.work.search_storage(held + 3 * height)?;
        e.work.charge(height as u64)?;
        let half = if via { 0 } else { (pitch + 1) / 2 };
        let lo = [0, 1].map(|k| max(b.min[k], bounds.min[k] + margin));
        let hi = [0, 1].map(|k| min(b.max[k], bounds.max[k] - margin));
        Ok(Self {
            first,
            pitch,
            half,
            height,
            x: (lo[0], hi[0]),
            y: (lo[1], hi[1]),
            owner: 0,
            wide: false,
            lines: vec![vec![]; height],
            total: 0,
            cap,
        })
    }
    fn rows(&self, lo: i64, hi: i64) -> std::ops::Range<usize> {
        let at = |v: i64| {
            (v - self.first)
                .div_euclid(self.pitch)
                .clamp(-1, self.height as i64)
        };
        ((at(lo - 1) + 1) as usize)..((at(hi) + 1).min(self.height as i64) as usize)
    }
    fn center(&self, row: usize) -> i64 {
        self.first + row as i64 * self.pitch
    }
    fn take(&mut self, e: &Engine, rows: &std::ops::Range<usize>, cost: u64) -> R<()> {
        self.total += rows.len();
        if self.total * 3 + 3 * self.height > self.cap {
            return Err(miss("interval storage allowance"));
        }
        e.work.charge(6 + cost * rows.len() as u64)
    }
    // A centerline segment needs clearance on its own row. For a
    // vertical step, either the closest y is an endpoint or it lies
    // inside the rectangle within half a pitch of a row. Only the
    // second case needs the full radius away from the centerline.
    // Diagonal shortcuts remain subject to exact insertion.
    fn rect(&mut self, e: &Engine, a: Point, b: Point, r: i64) -> R<()> {
        let rows = self.rows(a[1] - r - self.half + 1, b[1] + r + self.half - 1);
        self.take(e, &rows, 4)?;
        for row in rows {
            let y = self.center(row);
            let d = 0.max(a[1] - y).max(y - b[1]);
            let dy = if self.wide {
                (d - self.half).max(0)
            } else if d <= self.half {
                0
            } else {
                d
            };
            if dy >= r {
                continue;
            }
            let dx = ((r as u128).pow(2) - (dy as u128).pow(2) - 1).isqrt() as i64;
            self.lines[row].push(((a[0] - dx, b[0] + dx), self.owner));
        }
        Ok(())
    }
    fn capsule(&mut self, e: &Engine, mut a: Point, mut b: Point, r: i64) -> R<()> {
        if a[0] == b[0] || a[1] == b[1] {
            return self.rect(e, a.min(b), a.max(b), r);
        }
        if a[1] > b[1] {
            std::mem::swap(&mut a, &mut b);
        }
        let rows = self.rows(a[1] - r - self.half + 1, b[1] + r + self.half - 1);
        self.take(e, &rows, 6)?;
        // The projection of a line segment with round caps onto each
        // horizontal strip. Account for the two offset sides and both caps.
        let dx = (b[0] - a[0]) as f64;
        let dy = (b[1] - a[1]) as f64;
        let slope = dx / dy;
        let s = (dx * dx + dy * dy).sqrt();
        let ax = dy * r as f64 / s;
        let ay = -dx * r as f64 / s;
        for row in rows {
            let y = self.center(row);
            let (bot, top) = ((y - self.half) as f64, (y + self.half) as f64);
            let (mut left, mut right) = (f64::INFINITY, f64::NEG_INFINITY);
            for p in [a, b] {
                let sep = (p[1].abs_diff(y) as i64 - self.half).max(0);
                if sep >= r {
                    continue;
                }
                let radius = ((r as f64).powi(2) - (sep as f64).powi(2)).sqrt();
                left = left.min(p[0] as f64 - radius);
                right = right.max(p[0] as f64 + radius);
            }
            for sign in [-1., 1.] {
                let (x0, y0) = (a[0] as f64 + sign * ax, a[1] as f64 + sign * ay);
                let bottom = bot.max(y0);
                let ceiling = top.min(y0 + dy);
                if bottom <= ceiling {
                    let p = x0 + (bottom - y0) * slope;
                    let q = x0 + (ceiling - y0) * slope;
                    left = left.min(p.min(q));
                    right = right.max(p.max(q));
                }
            }
            if left <= right {
                self.lines[row].push(((left.floor() as i64, right.ceil() as i64), self.owner))
            }
        }
        Ok(())
    }
    fn sorted(&mut self, e: &Engine) -> R<()> {
        for row in &mut self.lines {
            let n = row.len() as u64;
            e.work.charge(1 + n * (1 + u64::from(n.max(1).ilog2())))?;
            row.sort_unstable();
        }
        Ok(())
    }
    fn storage(&self) -> usize {
        3 * self.total + 3 * self.height
    }
    // The first set contains geometry that existed at the start of the pass.
    // Only geometry generated since the start uses the second set.
    fn finish(self, e: &Engine, fixed: &Raster, net: u32) -> R<(Vec<Vec<X>>, usize)> {
        let mut result = Vec::with_capacity(self.height);
        let mut count = 0;
        for row in 0..self.height {
            let y = self.center(row);
            let a = &fixed.lines[row];
            let b = &self.lines[row];
            let mut v = Vec::new();
            e.work.charge(5 + 2 * (a.len() + b.len()) as u64)?;
            if y - self.half >= self.y.0 && y + self.half <= self.y.1 {
                let mut begin = self.x.0;
                let (mut i, mut j) = (0, 0);
                while i < a.len() || j < b.len() {
                    let ((lo, hi), owner) = if j == b.len() || i < a.len() && a[i] <= b[j] {
                        i += 1;
                        a[i - 1]
                    } else {
                        j += 1;
                        b[j - 1]
                    };
                    if owner == net {
                        continue;
                    }
                    if begin < lo && begin <= self.x.1 {
                        v.push((begin, min(lo - 1, self.x.1)))
                    }
                    begin = begin.max(hi + 1);
                    if begin > self.x.1 {
                        break;
                    }
                }
                if begin <= self.x.1 {
                    v.push((begin, self.x.1))
                }
            }
            count += v.len();
            if 2 * count + self.storage() + 3 * self.height > self.cap {
                return Err(miss("corridor storage allowance"));
            }
            result.push(v)
        }
        Ok((result, count))
    }
}
#[derive(PartialEq, Eq)]
struct Key {
    salt: u32,
    clearance: i64,
    pitch: i64,
    width: i64,
    min: Point,
    max: Point,
    edge: i64,
}
#[derive(Default)]
pub(super) struct Atlas {
    entries: [Option<(Key, Raster)>; 3],
    wide: bool,
    transient: bool,
}
impl Atlas {
    /// A plane has one contact graph per measurement. Release each
    /// face immediately after generating its open spans. A signal pass
    /// reuses the original obstacles across many successive nets.
    pub(super) fn plane(wide: bool) -> Self {
        Self {
            wide,
            transient: true,
            ..Self::default()
        }
    }
    pub(super) fn storage(&self) -> usize {
        self.entries
            .iter()
            .flatten()
            .map(|(_, r)| r.storage() + 8)
            .sum()
    }
}
// A conservative obstacle estimate for proposals. Existing refillable
// pours do not define fixed copper. The engine handles outline curves,
// irregular artwork, area rules, via drilling and exact clearances again.
pub(super) fn lanes(
    e: &Engine,
    net: u32,
    l: usize,
    pitch: i64,
    held: usize,
    cache: &mut Atlas,
) -> R<(Vec<Vec<X>>, usize)> {
    use DruItemKind::{Graphic as G, Pad as P, Track as T, Via as V};
    let layers = e.all_layers_slice();
    let via = l == 2;
    let kind = if via { V } else { T };
    let (width, bounds, edge) = if via {
        let Some(p) = e.via_plan(net, 0, 1, ViaKind::Through, 0)? else {
            let height = ((e.input.bounds.max[1] - e.input.bounds.min[1]) / pitch + 1) as usize;
            e.work.search_storage(held + height * 3 + cache.storage())?;
            e.work.charge(height as u64)?;
            return Ok((vec![vec![]; height], 0));
        };
        (p.diam, p.bounds, p.edge_clearance)
    } else {
        let p = e
            .edge_plan(net, l)?
            .ok_or_else(|| miss("layer unavailable"))?;
        (p.width_nm, p.bounds, p.edge_clearance)
    };
    let rad = (width + 1) / 2;

    let clearance = |other, object, face: usize, local| {
        rad + e
            .effective_rules
            .pair_clearance(net, kind, other, object, &layers[face], local)
    };
    let gap = |other, object, local| {
        if via {
            max(
                clearance(other, object, 0, local),
                clearance(other, object, 1, local),
            )
        } else {
            clearance(other, object, l, local)
        }
    };

    if net == 0 {
        return Err(miss("unassigned corridor"));
    }
    let salt = if e.effective_rules.dru_rules.is_empty() {
        0
    } else {
        net
    };
    let key = Key {
        salt,
        clearance: e.effective_rules.net(net).clearance_nm,
        pitch,
        width,
        min: bounds.min,
        max: bounds.max,
        edge,
    };
    if cache.entries[l]
        .as_ref()
        .is_none_or(|(other, _)| *other != key)
    {
        cache.entries[l] = None;
        let mut a = Raster::new(
            e,
            pitch,
            bounds,
            rad + edge,
            via,
            held + cache.storage() + 8,
        )?;
        a.wide = cache.wide;
        for p in &e.input.pads {
            e.work.charge(4)?;
            let mask = Copper::Pad(p).layer_mask(layers);
            if via || mask & (1 << l) != 0 {
                a.owner = if via { 0 } else { p.net };
                // A union's bounding box can obscure a legal via between
                // neighbouring pads. Keep the pad's clearance and ownership
                // on every part. Exact insertion checks the whole pad again.
                let g = gap(p.net, P, p.local_clearance_nm);
                let extra = p.shape.parts().len().saturating_sub(1);
                if extra != 0 {
                    e.work.charge(4 * extra as u64)?;
                }
                for part in p.geometry().parts() {
                    let (mut lo, mut hi) = part.copper_bounds();
                    let radius = match *part.shape {
                        Shape::Circle { radius_nm } | Shape::RoundRect { radius_nm, .. } => {
                            radius_nm
                        }
                        Shape::BoxExact { radius_2x, .. } => radius_2x / 2,
                        Shape::Capsule {
                            start_nm,
                            end_nm,
                            width_nm,
                        } if start_nm[0] == end_nm[0] || start_nm[1] == end_nm[1] => width_nm / 2,
                        _ => 0,
                    };
                    let bevel = radius.min((hi[0] - lo[0]) / 2).min((hi[1] - lo[1]) / 2);
                    for k in 0..2 {
                        lo[k] += bevel;
                        hi[k] -= bevel
                    }
                    a.rect(e, lo, hi, bevel + g)?;
                }
            }
        }
        for t in e.copper.input() {
            e.work.charge(2)?;
            if !via && layers[l] != t.layer {
                continue;
            }
            a.owner = t.net;
            let layer = e
                .layer_index(&t.layer)
                .ok_or_else(|| miss("track layer unavailable"))?;
            a.capsule(
                e,
                t.start,
                t.end,
                (t.width_nm + 1) / 2 + clearance(t.net, T, layer, None),
            )?;
        }
        for v in e.copper.input_vias() {
            e.work.charge(2)?;
            {
                a.owner = if via { 0 } else { v.net };
                a.rect(e, v.at, v.at, (v.diameter_nm + 1) / 2 + gap(v.net, V, None))?;
            }
        }
        for h in &e.input.holes {
            e.work.charge(3)?;
            a.owner = if via { 0 } else { h.net };
            let (lo, hi) = h.shape.bounds(h.at);
            let r = if hi[0] - lo[0] == hi[1] - lo[1] {
                (hi[0] - lo[0]) / 2
            } else {
                0
            };
            let (a1, b1) = ([lo[0] + r, lo[1] + r], [hi[0] - r, hi[1] - r]);
            a.rect(e, a1, b1, r + rad + e.effective_rules.max_hole_clearance_nm)?;
        }
        for s in &e.spoke_corridors {
            e.work.charge(5)?;
            if !via && s.layer_idx != l {
                continue;
            }
            a.owner = s.net;
            let lo = [0, 1].map(|i| s.verts.iter().map(|p| p[i]).min().unwrap());
            let hi = [0, 1].map(|i| s.verts.iter().map(|p| p[i]).max().unwrap());
            let local = (s.local_clearance_nm > 0).then_some(s.local_clearance_nm);
            a.rect(
                e,
                lo,
                hi,
                clearance(s.net, DruItemKind::Zone, s.layer_idx, local),
            )?;
        }
        for g in &e.input.graphics {
            e.work.charge(3)?;
            if !via && layers[l] != g.layer {
                continue;
            }
            a.owner = g.net;
            let (lo, hi) = g.copper_bounds();
            let k = e
                .layer_index(&g.layer)
                .ok_or_else(|| miss("graphic layer unavailable"))?;
            a.rect(e, lo, hi, clearance(g.net, G, k, None))?;
        }
        a.owner = 0;
        if let Some(outline) = &e.input.board_outline {
            for poly in &outline.polygons {
                for ring in std::iter::once(&poly.outer).chain(&poly.holes) {
                    e.work.charge(ring.len() as u64)?;
                    for (x, y) in ring.iter().zip(ring.iter().cycle().skip(1)) {
                        a.capsule(e, *x, *y, edge + rad)?;
                    }
                }
            }
        }

        a.sorted(e)?;
        cache.entries[l] = Some((key, a));
    }
    let other = held + cache.storage();
    let fixed = &cache.entries[l]
        .as_ref()
        .ok_or_else(|| miss("missing corridor mask"))?
        .1;
    let mut a = Raster::new(e, pitch, bounds, rad + edge, via, other)?;
    a.wide = cache.wide;
    for t in e.copper.generated() {
        e.work.charge(2)?;
        if t.net == net || (!via && layers[l] != t.layer) {
            continue;
        }
        let layer = e
            .layer_index(&t.layer)
            .ok_or_else(|| miss("track layer unavailable"))?;
        a.capsule(
            e,
            t.start,
            t.end,
            (t.width_nm + 1) / 2 + clearance(t.net, T, layer, None),
        )?;
    }
    for v in e.copper.generated_vias() {
        e.work.charge(2)?;
        if v.net != net || via {
            a.rect(e, v.at, v.at, (v.diameter_nm + 1) / 2 + gap(v.net, V, None))?;
        }
    }
    a.sorted(e)?;
    let result = a.finish(e, fixed, net);
    if cache.transient {
        cache.entries[l] = None;
    }
    result
}
