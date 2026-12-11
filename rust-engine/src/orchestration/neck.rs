//! Preserve narrow connections between copper pours while rerouting generated tracks on the same face.

use super::{
    neck_search::{self, Limit, Map, Meter, Pt},
    *,
};
use crate::{
    geometry as geom,
    model::{OutlinePolygon, Pad, Point, Track},
};
type Box2 = (Point, Point);

pub(super) struct Window {
    pub map: Map,
    pub origin: Point,
    pub pitch: i64,
}
impl Window {
    pub(super) fn n(&self) -> usize {
        (self.map.nx * self.map.ny) as usize
    }
    pub(super) fn point(&self, (x, y): Pt) -> Point {
        [
            self.origin[0] + x as i64 * self.pitch,
            self.origin[1] + y as i64 * self.pitch,
        ]
    }
    pub(super) fn grid(&self, p: Point) -> Pt {
        let a = std::array::from_fn::<_, 2, _>(|i| {
            ((p[i] - self.origin[i]) as f64 / self.pitch as f64).round_ties_even() as i32
        });
        (a[0], a[1])
    }
    pub(super) fn paint(
        &self,
        mask: &mut [u8],
        (lo, hi): Box2,
        r: i64,
        m: &mut Meter,
        inside: impl Fn(Point) -> bool,
    ) -> Result<(), Limit> {
        let a = self.grid(lo.map(|c| c - r - self.pitch));
        let b = self.grid(hi.map(|c| c + r + self.pitch));
        let (x0, x1, y0, y1) = (
            a.0.max(0),
            b.0.min(self.map.nx - 1),
            a.1.max(0),
            b.1.min(self.map.ny - 1),
        );
        if x0 > x1 || y0 > y1 {
            return Ok(());
        }
        m.w(((x1 - x0 + 1) * (y1 - y0 + 1)) as u64 * 2)?;
        for y in y0..=y1 {
            for x in x0..=x1 {
                if inside(self.point((x, y))) {
                    mask[self.map.idx((x, y))] = 1;
                }
            }
        }
        Ok(())
    }
    pub(super) fn boundaries(
        &self,
        q: &Input,
        diameter: i64,
        m: &mut Meter,
    ) -> Result<Vec<u8>, Limit> {
        let Some(out) = &q.board_outline else {
            return Ok(vec![0; self.n()]);
        };
        let inside = self.islands(&out.polygons, m)?;
        let mut blocked = inside
            .into_iter()
            .map(|v| u8::from(v == 0))
            .collect::<Vec<_>>();
        let rules = q
            .board_design_settings
            .as_ref()
            .map_or(0, |c| c.min_edge_clearance_nm)
            .max(q.rules.edge_clearance_nm);
        let r = (diameter + 1) / 2 + rules + self.pitch;
        for p in &out.polygons {
            for ring in std::iter::once(&p.outer).chain(&p.holes) {
                m.w(ring.len() as u64)?;
                for (&a, &b) in ring.iter().zip(ring.iter().cycle().skip(1)) {
                    let bb = (
                        std::array::from_fn(|k| a[k].min(b[k])),
                        std::array::from_fn(|k| a[k].max(b[k])),
                    );
                    self.paint(&mut blocked, bb, r, m, |v| {
                        geom::point_near_segment(v, a, b, i128::from(2 * r), true)
                    })?;
                }
            }
        }
        Ok(blocked)
    }
    fn ring(
        &self,
        mask: &mut [u16],
        ring: &[Point],
        value: u16,
        m: &mut Meter,
    ) -> Result<(), Limit> {
        if ring.len() < 3 {
            return Ok(());
        }
        m.w(ring.len() as u64 * 4)?;
        let verts = ring.iter().map(|&p| self.grid(p)).collect::<Vec<_>>();
        let lo = verts.iter().map(|p| p.1).min().unwrap().max(0);
        let hi = verts
            .iter()
            .map(|p| p.1)
            .max()
            .unwrap()
            .min(self.map.ny - 1);
        for y in lo..=hi {
            m.w(verts.len() as u64 + 1)?;
            let mut crosses = Vec::new();
            for (&(x, a), &(z, b)) in verts.iter().zip(verts.iter().cycle().skip(1)) {
                if (a <= y && y < b) || (b <= y && y < a) {
                    crosses.push(x as f64 + (y - a) as f64 * (z - x) as f64 / (b - a) as f64);
                }
            }
            crosses.sort_by(f64::total_cmp);
            for lr in crosses.chunks_exact(2) {
                let a = (lr[0].round() as i32).max(0);
                let b = (lr[1].round() as i32).min(self.map.nx - 1);
                if a <= b {
                    m.w((b - a + 1) as u64)?;
                    mask[self.map.idx((a, y))..=self.map.idx((b, y))].fill(value);
                }
            }
        }
        Ok(())
    }
    pub(super) fn islands(&self, ps: &[OutlinePolygon], m: &mut Meter) -> Result<Vec<u16>, Limit> {
        let mut a = vec![0; self.n()];
        m.w(self.n() as u64)?;
        for (i, p) in ps.iter().enumerate() {
            if p.outer.len() < 3 {
                continue;
            }
            m.w(p.outer.len() as u64 * 2)?;
            let l = self.grid(std::array::from_fn(|k| {
                p.outer.iter().map(|pt| pt[k]).min().unwrap()
            }));
            let h = self.grid(std::array::from_fn(|k| {
                p.outer.iter().map(|pt| pt[k]).max().unwrap()
            }));
            let (x0, x1, y0, y1) = (
                l.0.max(0),
                h.0.min(self.map.nx - 1),
                l.1.max(0),
                h.1.min(self.map.ny - 1),
            );
            if x0 > x1 || y0 > y1 {
                continue;
            }
            let tile = Window {
                map: Map {
                    nx: x1 - x0 + 1,
                    ny: y1 - y0 + 1,
                },
                origin: self.point((x0, y0)),
                pitch: self.pitch,
            };
            let mut b = vec![0; tile.n()];
            m.w(tile.n() as u64 * 2)?;
            tile.ring(&mut b, &p.outer, (i + 1).try_into().map_err(|_| Limit)?, m)?;
            for h in &p.holes {
                tile.ring(&mut b, h, 0, m)?
            }
            for y in 0..tile.map.ny {
                let row = self.map.idx((x0, y + y0));
                let local = tile.map.idx((0, y));
                for x in 0..tile.map.nx as usize {
                    if b[local + x] != 0 {
                        a[row + x] = b[local + x]
                    }
                }
            }
        }
        Ok(a)
    }
}
pub(super) fn paint_capsule(
    w: &Window,
    b: &mut [u8],
    a: Point,
    c: Point,
    d: i64,
    m: &mut Meter,
) -> Result<(), Limit> {
    let rad = d as f64 / 2.;
    let dx = (c[0] - a[0]) as f64;
    let dy = (c[1] - a[1]) as f64;
    let length = dx.hypot(dy);
    let (ox, oy) = if length == 0. {
        (0., 0.)
    } else {
        (-dy * rad / length, dx * rad / length)
    };
    let aa = (a[0] as f64, a[1] as f64);
    let cc = (c[0] as f64, c[1] as f64);
    let corners = [
        (aa.0 + ox, aa.1 + oy),
        (cc.0 + ox, cc.1 + oy),
        (cc.0 - ox, cc.1 - oy),
        (aa.0 - ox, aa.1 - oy),
    ];
    let lo = ((a[1].min(c[1]) - w.origin[1] - (d + 1) / 2).div_euclid(w.pitch) - 1).max(0);
    let hi = ((a[1].max(c[1]) - w.origin[1] + (d + 1) / 2).div_euclid(w.pitch) + 1)
        .min(w.map.ny as i64 - 1);
    if a[0].min(c[0]) - (d + 1) / 2 > w.point((w.map.nx - 1, 0))[0]
        || a[0].max(c[0]) + (d + 1) / 2 < w.origin[0]
    {
        return Ok(());
    }
    for row in lo..=hi {
        let y = (w.origin[1] + row * w.pitch) as f64;
        let mut l = f64::INFINITY;
        let mut h = f64::NEG_INFINITY;
        m.w(12)?;
        for (x, t) in [aa, cc] {
            let dd = rad * rad - (y - t) * (y - t);
            if dd >= 0. {
                let width = dd.sqrt();
                l = l.min(x - width);
                h = h.max(x + width)
            }
        }
        if length > 0. {
            for (&u, &v) in corners.iter().zip(corners.iter().cycle().skip(1)) {
                if u.1 != v.1 && y >= u.1.min(v.1) && y <= u.1.max(v.1) {
                    let x = u.0 + (y - u.1) * (v.0 - u.0) / (v.1 - u.1);
                    l = l.min(x);
                    h = h.max(x)
                }
            }
        }
        if l > h {
            continue;
        }
        let mut x0 = (((l - w.origin[0] as f64) / w.pitch as f64).floor() as i32 - 1).max(0);
        let mut x1 =
            (((h - w.origin[0] as f64) / w.pitch as f64).ceil() as i32 + 1).min(w.map.nx - 1);
        while x0 <= x1
            && !geom::point_near_segment(w.point((x0, row as i32)), a, c, i128::from(d), true)
        {
            m.w(1)?;
            x0 += 1
        }
        while x0 <= x1
            && !geom::point_near_segment(w.point((x1, row as i32)), a, c, i128::from(d), true)
        {
            m.w(1)?;
            x1 -= 1
        }
        if x0 <= x1 {
            m.w((x1 - x0 + 1) as u64)?;
            b[w.map.idx((x0, row as i32))..=w.map.idx((x1, row as i32))].fill(1);
        }
    }
    Ok(())
}
pub(super) fn paint_track(
    w: &Window,
    b: &mut [u8],
    t: &Track,
    r: i64,
    m: &mut Meter,
) -> Result<(), Limit> {
    paint_capsule(w, b, t.start, t.end, t.width_nm + 2 * r, m)
}

struct Pair<'a> {
    nets: [u32; 2],
    layer: String,
    pins: [&'a Pad; 4],
    window: Window,
    removed: BTreeSet<String>,
    escapes: [BTreeSet<String>; 4],
    width: i64,
    clear: i64,
}
fn candidates<'a>(
    q: &'a Input,
    original: &Input,
    added: &[Track],
    m: &mut Meter,
) -> Result<Vec<Pair<'a>>, Limit> {
    let Some(settings) = q.board_design_settings.as_ref() else {
        return Ok(vec![]);
    };
    let mut pads = BTreeMap::<u32, Vec<&Pad>>::new();
    for p in &q.pads {
        pads.entry(p.net).or_default().push(p)
    }
    let mut groups = BTreeMap::new();
    for (net, p) in &pads {
        m.w((p.len() + 1) as u64)?;
        if p.len() != 2
            || q.zones.iter().any(|z| z.net == *net)
            || p[0].layers.len() != 1
            || p[0].layers != p[1].layers
        {
            continue;
        }
        let (Some(a), Some(b)) = (&p[0].footprint_ref, &p[1].footprint_ref) else {
            continue;
        };
        if a == b {
            continue;
        }
        groups
            .entry((a.min(b), a.max(b), p[0].layers[0].clone()))
            .or_insert_with(Vec::new)
            .push(*net);
    }
    let mut out = Vec::new();
    for ((_, _, layer), group) in groups {
        if group.len() != 2 {
            continue;
        }
        let nets = [group[0], group[1]];
        let donors = added
            .iter()
            .filter(|t| nets.contains(&t.net))
            .collect::<Vec<_>>();
        m.w((q.tracks.len() + q.vias.len()) as u64)?;
        if donors.is_empty()
            || original.tracks.iter().any(|t| nets.contains(&t.net))
            || q.vias.iter().any(|v| nets.contains(&v.net))
            || donors.iter().any(|t| t.locked || t.layer != layer)
        {
            continue;
        }
        let width = settings.default_track_width_nm;
        let clear = settings.default_clearance_nm;
        if width <= 0 || clear <= 0 || donors.iter().any(|t| t.width_nm != width) {
            continue;
        }
        let pitch = (width.min(clear) / 6).max(1);
        let margin = (10 * width).max(4 * clear);
        let pins = [
            pads[&nets[0]][0],
            pads[&nets[0]][1],
            pads[&nets[1]][0],
            pads[&nets[1]][1],
        ];
        let points = pins
            .iter()
            .map(|p| p.at)
            .chain(donors.iter().flat_map(|t| [t.start, t.end]))
            .collect::<Vec<_>>();
        let origin = std::array::from_fn(|i| points.iter().map(|p| p[i]).min().unwrap() - margin);
        let dim = std::array::from_fn::<_, 2, _>(|i| {
            ((points.iter().map(|p| p[i]).max().unwrap() + margin - origin[i] + pitch - 1) / pitch)
                + 1
        });
        if dim.iter().any(|&d| d > 32767) || dim[0] * dim[1] > q.limits.max_search_entries as i64 {
            continue;
        }
        let window = Window {
            map: Map {
                nx: dim[0] as i32,
                ny: dim[1] as i32,
            },
            origin,
            pitch,
        };
        let mut removed = donors.iter().map(|t| t.id.clone()).collect::<BTreeSet<_>>();
        let mut escapes: [BTreeSet<String>; 4] = Default::default();
        for (pin, keep) in pins.iter().zip(&mut escapes) {
            let mut len = 0;
            let mut ends = BTreeSet::new();
            loop {
                let mut choices = Vec::new();
                for t in &donors {
                    m.w(4)?;
                    if t.net != pin.net || keep.contains(&t.id) {
                        continue;
                    }
                    for (a, b) in [(t.start, t.end), (t.end, t.start)] {
                        if ends.contains(&a) || (ends.is_empty() && geom::point_in_pad(a, pin)) {
                            let d = ((a[0] - b[0]) as f64).hypot((a[1] - b[1]) as f64) as i64;
                            choices.push((d, &t.id, b));
                            break;
                        }
                    }
                }
                let Some((dist, id, pos)) = choices.into_iter().min() else {
                    break;
                };
                if len + dist > 4 * width {
                    break;
                }
                removed.remove(id);
                keep.insert(id.clone());
                ends.insert(pos);
                len += dist;
            }
        }
        if !removed.is_empty() {
            out.push(Pair {
                nets,
                layer,
                pins,
                window,
                removed,
                escapes,
                width,
                clear,
            });
        }
    }
    Ok(out)
}

fn masks(
    pair: &Pair,
    q: &Input,
    remaining: &[Track],
    m: &mut Meter,
) -> Result<Vec<Vec<u8>>, Limit> {
    let w = &pair.window;
    let wid = pair.width;
    let clear = pair.clear;
    let r = (wid + 1) / 2 + clear + w.pitch;
    let mut masks = vec![vec![0; w.n()]; 6];
    m.w(w.n() as u64 * 8)?;
    if let Some(out) = &q.board_outline {
        let _ = out;
        let board = w.boundaries(q, wid, m)?;
        for i in 0..w.n() {
            if board[i] != 0 {
                masks[0][i] = 1;
                masks[1][i] = 1
            }
        }
    }
    for (i, &net) in pair.nets.iter().enumerate() {
        let b = &mut masks[i];
        for p in &q.pads {
            m.w(1)?;
            if p.net != net && p.layers.contains(&pair.layer) {
                w.paint(b, p.copper_bounds(), r, m, |pt| {
                    geom::track_near_pad(pt, pt, 0, r, p, true)
                })?;
            }
        }
        for t in remaining {
            m.w(1)?;
            if t.net != net && t.layer == pair.layer {
                paint_track(w, b, t, r, m)?
            }
        }
        for v in &q.vias {
            m.w(1)?;
            if v.net != net {
                let radius = (v.diameter_nm + 1) / 2 + r;
                w.paint(b, (v.at, v.at), radius, m, |p| {
                    geom::point_near_segment(p, v.at, v.at, i128::from(radius * 2), true)
                })?
            }
        }
        let face = if pair.layer == "F.Cu" {
            "F.Mask"
        } else {
            "B.Mask"
        };
        for a in &q.mask_apertures {
            m.w(1)?;
            if a.layer == face {
                w.paint(b, a.copper_bounds(), r, m, |p| {
                    geom::track_near_mask(p, p, 0, r, a, true)
                })?
            }
        }
    }
    for (i, p) in pair.pins.iter().enumerate() {
        let b = &mut masks[2 + i];
        w.paint(b, p.copper_bounds(), 0, m, |pt| geom::point_in_pad(pt, p))?;
        for t in remaining {
            if pair.escapes[i].contains(&t.id) {
                paint_track(w, b, t, 0, m)?
            }
        }
    }
    Ok(masks)
}

pub(super) fn change(
    current: &Input,
    original: &Input,
    plan: &Output,
    counts: &BTreeMap<u32, usize>,
    states: &mut u64,
    work: &mut u64,
    restore: impl Fn(&Output) -> Result<export::RefilledCopperData, (OperationStatus, String)>,
) -> Result<Option<Vec<Track>>, (OperationStatus, String)> {
    let mut meter = Meter {
        exp: 0,
        work: 0,
        max_exp: original.max_expansions - *states,
        max_work: original.limits.max_work - *work,
    };
    let mut stage_error = None;
    let proposal = (|| -> Result<Option<Vec<Track>>, Limit> {
        for p in candidates(current, original, &plan.added_tracks, &mut meter)? {
            let mut zones = Vec::new();
            for z in &current.zones {
                if !counts.contains_key(&z.net) {
                    continue;
                }
                let Some(f) = z.layer_fills.iter().find(|f| f.layer == p.layer) else {
                    continue;
                };
                let old = p.window.islands(&f.polygons, &mut meter)?;
                if old.iter().all(|&x| x < 2) {
                    continue;
                }
                zones.push((z, old));
            }
            if zones.is_empty() {
                continue;
            }
            let mut stripped = plan.clone();
            stripped.added_tracks.retain(|t| !p.removed.contains(&t.id));
            let restored = restore(&stripped).map_err(|e| {
                stage_error = Some(e);
                Limit
            })?;
            let mut bands = Vec::new();
            for (z, old) in zones {
                let Some(f) = restored
                    .zones
                    .get(&z.id)
                    .and_then(|fs| fs.iter().find(|f| f.layer == p.layer))
                else {
                    continue;
                };
                let pitch = p.window.pitch;
                let r =
                    (p.width + z.min_thickness_nm) / 2 + p.clear.max(z.local_clearance_nm) + pitch;
                bands.push((
                    ((r + pitch - 1) / pitch) as i32,
                    old,
                    p.window.islands(&f.polygons, &mut meter)?,
                ))
            }
            let tracks = original
                .tracks
                .iter()
                .chain(&stripped.added_tracks)
                .cloned()
                .collect::<Vec<_>>();
            let masks = masks(&p, current, &tracks, &mut meter)?;
            let mutual = ((p.width + p.clear + 2 * p.window.pitch - 1) / p.window.pitch) as i32;
            let Some(paths) =
                neck_search::solve(&p.window.map, &mut meter, mutual, &masks, &bands)?
            else {
                continue;
            };
            for (net, path) in p.nets.iter().zip(paths) {
                for e in path.windows(2) {
                    let start = p.window.point(e[0]);
                    let end = p.window.point(e[1]);
                    if start == end {
                        continue;
                    }
                    let hash = Sha256::digest(
                        format!(
                            "surface-pair/{}/{net}/{start:?}/{end:?}",
                            original.source_id
                        )
                        .as_bytes(),
                    );
                    let mut uuid: [u8; 16] = hash[..16].try_into().unwrap();
                    uuid[6] = (uuid[6] & 15) | 0x40;
                    uuid[8] = (uuid[8] & 63) | 0x80;
                    stripped.added_tracks.push(Track {
                        id: kicad_format::format_uuid_bytes(&uuid),
                        net: *net,
                        start,
                        end,
                        width_nm: p.width,
                        locked: false,
                        layer: p.layer.clone(),
                    });
                }
            }
            return Ok(Some(stripped.added_tracks));
        }
        Ok(None)
    })();
    *states += meter.exp;
    *work += meter.work;

    if let Some(e) = stage_error {
        return Err(e);
    }
    Ok(proposal.ok().flatten())
}
