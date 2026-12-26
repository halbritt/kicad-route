use super::*;

struct Grid {
    lo: Point,
    step: i64,
    nx: usize,
    ny: usize,
    free: Vec<bool>,
}
impl Grid {
    fn point(&self, x: usize, y: usize) -> Point {
        [
            self.lo[0] + x as i64 * self.step,
            self.lo[1] + y as i64 * self.step,
        ]
    }
    fn snap(&self, p: Point) -> Option<(usize, usize)> {
        let x = (p[0] - self.lo[0] + self.step / 2).div_euclid(self.step);
        let y = (p[1] - self.lo[1] + self.step / 2).div_euclid(self.step);
        (x >= 0 && y >= 0 && x < self.nx as i64 && y < self.ny as i64)
            .then_some((x as usize, y as usize))
    }
    fn carve(
        &mut self,
        e: &Engine,
        lo: Point,
        hi: Point,
        inside: impl Fn(Point) -> bool,
    ) -> Result<(), Failure> {
        let x = (lo[0] - self.lo[0]).div_euclid(self.step).max(0);
        let u = ((hi[0] - self.lo[0]).div_euclid(self.step) + 1).min(self.nx as i64 - 1);
        let y = (lo[1] - self.lo[1]).div_euclid(self.step).max(0);
        let v = ((hi[1] - self.lo[1]).div_euclid(self.step) + 1).min(self.ny as i64 - 1);
        if x > u || y > v {
            return Ok(());
        }
        e.work.charge(((u - x + 1) * (v - y + 1)) as u64)?;
        for row in y..=v {
            for col in x..=u {
                let i = row as usize * self.nx + col as usize;
                if self.free[i] && inside(self.point(col as usize, row as usize)) {
                    self.free[i] = false
                }
            }
        }
        Ok(())
    }
}
fn capsule(g: &mut Grid, e: &Engine, a: Point, b: Point, d: i64) -> Result<(), Failure> {
    let r = (d + 1) / 2;
    g.carve(
        e,
        std::array::from_fn(|k| a[k].min(b[k]) - r),
        std::array::from_fn(|k| a[k].max(b[k]) + r),
        |p| crate::geometry::segments_near(p, p, a, b, i128::from(d), true),
    )
}
#[derive(Clone, Copy)]
struct Span {
    y: usize,
    lo: usize,
    hi: usize,
}
#[derive(Clone, Copy)]
struct Visit {
    group: usize,
    previous: usize,
    x: usize,
    anchor: Point,
}
fn scan_edge(e: &Engine, net: u32, l: usize, a: Point, b: Point) -> Result<bool, Failure> {
    if !e.legal_edge_on(net, l, a, b)? {
        return Ok(false);
    }
    let face = e.layer_name(l);
    let width = e.effective_rules.track_width_for(net, face)?;
    let guard = e.effective_rules.net(net).clearance_nm
        + (width + e.effective_rules.net(net).clearance_nm) / 12;
    let r = width / 2 + guard;
    for (i, m) in e.input.mask_apertures.iter().enumerate() {
        e.work.charge(1)?;
        if !((m.layer == "F.Mask" && face == "F.Cu") || (m.layer == "B.Mask" && face == "B.Cu")) {
            continue;
        }
        let bb = e.mask_aabbs[i];
        if (0..2).all(|k| a[k].min(b[k]) - r <= bb.max[k] && a[k].max(b[k]) + r >= bb.min[k])
            && crate::geometry::track_near_mask(a, b, width, guard, m, true)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn anchors(
    e: &Engine,
    net: u32,
    l: usize,
    step: i64,
) -> Result<Vec<(usize, BTreeSet<Point>)>, Failure> {
    let groups = e.components(net)?;
    let mut gp = Vec::new();
    for (i, items) in groups.iter().enumerate() {
        let mut anchors = BTreeSet::new();
        for obj in items {
            if obj.layer_mask(e.all_layers_slice()) & (1 << l) == 0 {
                continue;
            }
            match obj {
                Copper::Pad(p) => {
                    anchors.insert(p.copper_center());
                    let (lo, hi) = p.copper_bounds();
                    let pitch = 2 * step;
                    let nx = (hi[0] - lo[0]) / pitch + 1;
                    let ny = (hi[1] - lo[1]) / pitch + 1;
                    e.work.charge((nx * ny) as u64)?;
                    for y in 0..ny {
                        for x in 0..nx {
                            let q = [lo[0] + x * pitch, lo[1] + y * pitch];
                            if crate::geometry::track_near_pad(q, q, 0, 0, p, true) {
                                anchors.insert(q);
                            }
                        }
                    }
                }
                Copper::Via(v) => {
                    anchors.insert(v.at);
                }
                Copper::Track(t) => {
                    let cnt = (dist(t.start, t.end) / (step as u64 * 4)).clamp(1, 256) as i64;
                    e.work.charge(cnt as u64 + 1)?;
                    for k in 0..=cnt {
                        anchors.insert(std::array::from_fn(|axis| {
                            t.start[axis] + (t.end[axis] - t.start[axis]) * k / cnt
                        }));
                    }
                }
                Copper::ZoneFill { poly, .. } => {
                    anchors.extend(
                        poly.outer
                            .iter()
                            .step_by((poly.outer.len() / 48).max(1))
                            .copied(),
                    );
                }
                _ => (),
            }
        }
        if !anchors.is_empty() {
            gp.push((i, anchors));
        }
    }
    Ok(gp)
}
fn prune(
    e: &Engine,
    net: u32,
    l: usize,
    g: &mut Grid,
    y: usize,
    a: usize,
    b: usize,
) -> Result<(), Failure> {
    if e.legal_edge_on(net, l, g.point(a, y), g.point(b, y))? {
        return Ok(());
    }
    if a == b {
        g.free[y * g.nx + a] = false;
        return Ok(());
    }
    let m = (a + b) / 2;
    prune(e, net, l, g, y, a, m)?;
    prune(e, net, l, g, y, m + 1, b)
}
fn field(
    e: &Engine,
    net: u32,
    l: usize,
    lo: Point,
    step: i64,
    nx: usize,
    ny: usize,
) -> Result<Grid, Failure> {
    let area = nx * ny;
    let lname = e.layer_name(l).to_owned();
    let width = e.effective_rules.track_width_for(net, &lname)?;
    let clear = e.effective_rules.net(net).clearance_nm;
    let mut g = Grid {
        lo,
        step,
        nx,
        ny,
        free: vec![true; area],
    };
    let guard = step / 2;
    for p in &e.input.pads {
        if p.net == net || Copper::Pad(p).layer_mask(e.all_layers_slice()) & (1 << l) == 0 {
            continue;
        }
        let clr = clear.max(e.effective_rules.net(p.net).clearance_nm) + guard;
        let r = width / 2 + clr;
        let (p0, p1) = p.copper_bounds();
        g.carve(e, p0.map(|x| x - r), p1.map(|x| x + r), |q| {
            crate::geometry::track_near_pad(q, q, width, clr, p, true)
        })?;
    }
    // Imported and provisional copper need the same half-step margin.
    e.work
        .charge((e.copper.input().len() + e.copper.input_vias().len()) as u64)?;
    for t in e.copper.tracks() {
        if t.net != net && t.layer == lname {
            capsule(
                &mut g,
                e,
                t.start,
                t.end,
                width
                    + t.width_nm
                    + 2 * (guard + clear.max(e.effective_rules.net(t.net).clearance_nm)),
            )?;
        }
    }
    for v in e.copper.vias() {
        if v.net != net && Copper::Via(v).layer_mask(e.all_layers_slice()) & (1 << l) != 0 {
            capsule(
                &mut g,
                e,
                v.at,
                v.at,
                width
                    + v.diameter_nm
                    + 2 * (guard + clear.max(e.effective_rules.net(v.net).clearance_nm)),
            )?;
        }
    }
    for (i, m) in e.input.mask_apertures.iter().enumerate() {
        if !((m.layer == "F.Mask" && lname == "F.Cu") || (m.layer == "B.Mask" && lname == "B.Cu")) {
            continue;
        }
        let guard = clear + 2 * guard;
        let bb = e.mask_aabbs[i];
        let r = width / 2 + guard;
        g.carve(e, bb.min.map(|x| x - r), bb.max.map(|x| x + r), |q| {
            crate::geometry::track_near_mask(q, q, width, guard, m, true)
        })?;
    }
    for y in 0..ny {
        let mut x = 0;
        while x < nx {
            if !g.free[y * nx + x] {
                x += 1;
                continue;
            }
            let a = x;
            while x < nx && x - a < 48 && g.free[y * nx + x] {
                x += 1
            }
            prune(e, net, l, &mut g, y, a, x - 1)?;
        }
    }
    Ok(g)
}
#[derive(Clone, Copy)]
struct Lane {
    row: Span,
    l: usize,
}
fn chain(
    grids: &[Grid],
    lanes: &[Lane],
    v: &[Option<Visit>],
    mut i: usize,
    mut x: usize,
) -> Vec<(Point, usize)> {
    let mut out = Vec::new();
    loop {
        let a = lanes[i];
        let w = v[i].unwrap();
        let grid = &grids[a.l];
        out.extend([
            (grid.point(x, a.row.y), a.l),
            (grid.point(w.x, a.row.y), a.l),
        ]);
        if w.previous == i {
            out.push((w.anchor, a.l));
            break;
        }
        let b = lanes[w.previous];
        x = w.x.clamp(b.row.lo, b.row.hi);
        i = w.previous;
    }
    out.reverse();
    out.dedup();
    out
}
fn join(e: &mut Engine, net: u32, p: Vec<(Point, usize)>, before: usize) -> Result<bool, Failure> {
    let mut edges = Vec::new();
    let mut i = 0;
    while i + 1 < p.len() {
        let (a, l) = p[i];
        let mut j = i + 1;
        if p[j].1 != l {
            if a != p[j].0 {
                return Ok(false);
            }
            edges.push(PathEdge::Via(PlacedViaKey {
                at: a,
                start_layer: 0,
                end_layer: 1,
                kind: 0,
            }));
        } else {
            while j + 1 < p.len() && p[j + 1].1 == l {
                j += 1
            }
            while j > i + 1 && (a == p[j].0 || !scan_edge(e, net, l, a, p[j].0)?) {
                j -= 1
            }
            if a != p[j].0 {
                if !scan_edge(e, net, l, a, p[j].0)? {
                    return Ok(false);
                }
                edges.push(track(a, p[j].0, l as u8));
            }
        }
        i = j;
    }
    let result = e
        .transaction(|tx| -> Result<(), Failure> {
            tx.engine.insert_edges(net, edges)?;
            if tx.engine.components(net)?.len() >= before {
                return Err(Failure::new(Status::Unroutable, "no terminal join"));
            }
            Ok(())
        })
        .map_err(Failure::from);
    match result {
        Ok(()) => Ok(true),
        Err(f) if f.status == Status::Unroutable => Ok(false),
        Err(f) => Err(f),
    }
}
pub(crate) fn solve(e: &mut Engine, net: u32, exp: &mut u64, limit: u64) -> Result<(), Failure> {
    if e.layer_count() != 2 {
        return Ok(());
    }
    let enabled = super::super::allowed_track_layers(e, net)?;
    if !enabled.iter().all(|b| *b) {
        return Ok(());
    }
    let before = e.components(net)?.len();
    if before < 2 {
        return Ok(());
    }
    let width = e.effective_rules.track_width_for(net, e.layer_name(0))?;
    let clear = e.effective_rules.net(net).clearance_nm;
    let mut step = ((width + clear) / 12).max(1);
    let mut groups = [anchors(e, net, 0, step)?, anchors(e, net, 1, step)?];
    let zone_net = e.input.zones.iter().any(|z| z.net == net && z.filled);
    if zone_net {
        let mut mass = Vec::new();
        for (i, items) in e.components(net)?.iter().enumerate() {
            let mut weight = 0i128;
            for item in items {
                match item {
                    Copper::ZoneFill { poly, .. } => {
                        e.work.charge(poly.outer.len() as u64)?;
                        let sum: i128 = poly
                            .outer
                            .iter()
                            .zip(poly.outer.iter().cycle().skip(1))
                            .take(poly.outer.len())
                            .map(|(a, b)| a[0] as i128 * b[1] as i128 - a[1] as i128 * b[0] as i128)
                            .sum();
                        weight += sum.abs() / 2;
                    }
                    Copper::Pad(p) => {
                        let (lo, hi) = p.copper_bounds();
                        weight += (hi[0] - lo[0]) as i128 * (hi[1] - lo[1]) as i128;
                    }
                    Copper::Track(t) => weight += dist(t.start, t.end) as i128 * t.width_nm as i128,
                    _ => (),
                }
            }
            mass.push((std::cmp::Reverse(weight), i));
        }
        mass.sort_unstable();

        for layer in &mut groups {
            layer.retain(|(i, _)| *i == mass[0].1 || *i == mass[1].1);
        }
    }
    let mut candidates: Vec<Vec<(Point, usize)>> = vec![Vec::new(); before];
    for (l, layer) in groups.iter().enumerate() {
        for (group, points) in layer {
            candidates[*group].extend(
                points
                    .iter()
                    .step_by((points.len() / 48).max(1))
                    .map(|&p| (p, l)),
            );
        }
    }
    let mut nearest = None;
    for (i, group) in candidates.iter().enumerate() {
        for other in &candidates[i + 1..] {
            e.work.charge((group.len() * other.len()) as u64)?;
            for &(p, l) in group {
                for &(q, m) in other {
                    let k = (dist(p, q) + (l != m) as u64 * step as u64, p, q);
                    if nearest.is_none_or(|o| k < o) {
                        nearest = Some(k)
                    }
                }
            }
        }
    }
    let Some((d, a, b)) = nearest else {
        return Ok(());
    };
    let border = ((d as i64 / 3) + (width + clear) * 8).max((width + clear) * 12);
    let lo: Point = std::array::from_fn(|k| (a[k].min(b[k]) - border).max(e.input.bounds.min[k]));
    let hi: Point = std::array::from_fn(|k| (a[k].max(b[k]) + border).min(e.input.bounds.max[k]));
    let (lo, hi) = if zone_net {
        (e.input.bounds.min, e.input.bounds.max)
    } else {
        (lo, hi)
    };
    let max = e.input.limits.max_search_entries;
    let (nx, ny, area) = loop {
        let nx = ((hi[0] - lo[0]) / step + 1) as usize;
        let ny = ((hi[1] - lo[1]) / step + 1) as usize;
        if nx * ny * 7 < max {
            break (nx, ny, nx * ny);
        }
        step += step / 4 + 1;
        if step > width {
            return Ok(());
        }
    };
    e.work.search_storage(area * 7)?;
    e.work.charge(area as u64 * 8)?;
    let grids = [
        field(e, net, 0, lo, step, nx, ny)?,
        field(e, net, 1, lo, step, nx, ny)?,
    ];
    let mut lanes = Vec::new();
    let mut ids = vec![usize::MAX; area * 2];
    for (l, g) in grids.iter().enumerate() {
        for y in 0..ny {
            let mut x = 0;
            while x < nx {
                if !g.free[y * nx + x] {
                    x += 1;
                    continue;
                }
                let first = x;
                while x < nx && x - first < 32 && g.free[y * nx + x] {
                    ids[l * area + y * nx + x] = lanes.len();
                    x += 1
                }
                lanes.push(Lane {
                    row: Span {
                        y,
                        lo: first,
                        hi: x - 1,
                    },
                    l,
                });
            }
        }
    }
    if area * 4 + lanes.len() * 9 > max {
        return Ok(());
    }
    e.work.search_storage(area * 4 + lanes.len() * 9)?;
    let mut groups = groups;
    // Sample actual filled surfaces inside this window, including holes. A small
    // via island on the opposite face need not line up with a polygon vertex.
    for (i, island) in e.components(net)?.iter().enumerate() {
        for item in island {
            let Copper::ZoneFill {
                layer_idx: l, poly, ..
            } = item
            else {
                continue;
            };
            let bb = crate::ring_aabb(&poly.outer);
            let verts = poly.outer.len() + poly.holes.iter().map(Vec::len).sum::<usize>();
            let layer = &mut groups[*l];
            let pos = layer.iter().position(|(group, _)| *group == i);
            let Some(pos) = pos else { continue };
            let row_step = ((width / 2) / step).max(1) as usize;
            for y in (0..ny).step_by(row_step) {
                let ordinate = lo[1] + y as i64 * step;
                if ordinate < bb.min[1] || ordinate > bb.max[1] {
                    continue;
                }
                e.work
                    .charge(verts as u64 * (1 + verts.max(1).ilog2() as u64))?;
                for (left, right) in crate::geometry::fill_landing_ranges(poly, 0, ordinate) {
                    let mut x = (left - lo[0] + step - 1).div_euclid(step).max(0);
                    let end = (right - lo[0]).div_euclid(step).min(nx as i64 - 1);
                    while x <= end {
                        let j = ids[*l * area + y * nx + x as usize];
                        if j == usize::MAX {
                            x += 1;
                            continue;
                        }
                        let last = (lanes[j].row.hi as i64).min(end);
                        for coord in [x, (x + last) / 2, last] {
                            layer[pos].1.insert(grids[*l].point(coord as usize, y));
                        }
                        e.work.charge((last - x + 1) as u64)?;
                        x = last + 1;
                    }
                }
            }
        }
    }
    let mut visit = vec![None; lanes.len()];
    let mut queue = std::collections::BinaryHeap::new();
    let mut depth = vec![0usize; lanes.len()];
    for (l, layer) in groups.into_iter().enumerate() {
        for (group, points) in layer {
            for anchor in points {
                let Some((x, y)) = grids[l].snap(anchor) else {
                    continue;
                };
                let i = ids[l * area + y * nx + x];
                if i == usize::MAX {
                    continue;
                }
                if let Some(v) = visit[i] {
                    let v: Visit = v;
                    if v.group != group && *exp < limit {
                        *exp += 1;
                        if join(
                            e,
                            net,
                            vec![
                                (anchor, l),
                                (grids[l].point(x, y), l),
                                (grids[l].point(v.x, y), l),
                                (v.anchor, l),
                            ],
                            before,
                        )? {
                            return Ok(());
                        }
                    }
                } else {
                    visit[i] = Some(Visit {
                        group,
                        previous: i,
                        x,
                        anchor,
                    });
                    queue.push(std::cmp::Reverse((0usize, i)));
                }
            }
        }
    }
    let mut boxes = std::collections::BTreeMap::new();
    for (i, w) in visit.iter().enumerate() {
        if let Some(w) = w {
            let row = lanes[i].row;
            let b = boxes.entry(w.group).or_insert([nx, ny, 0, 0]);
            b[0] = b[0].min(w.x);
            b[1] = b[1].min(row.y);
            b[2] = b[2].max(w.x);
            b[3] = b[3].max(row.y);
        }
    }
    let heuristic = |group: usize, x: usize, y: usize| {
        boxes
            .iter()
            .filter(|(g, _)| **g != group)
            .map(|(_, b)| {
                b[0].saturating_sub(x)
                    + x.saturating_sub(b[2])
                    + b[1].saturating_sub(y)
                    + y.saturating_sub(b[3])
            })
            .min()
            .unwrap_or(0)
    };
    let via_allowed = e.layer_policy.via_allowed(net, 0, 1)
        && !e.effective_rules.disallow_via_on(net, e.all_layers_slice());
    let mut via_cache = std::collections::HashMap::new();

    while let Some(std::cmp::Reverse((_, i))) = queue.pop() {
        if *exp >= limit {
            break;
        }
        *exp += 1;
        let lane = lanes[i];
        let l = lane.l;
        let s = lane.row;
        let v = visit[i].unwrap();
        let mut links = Vec::new();
        for y in [s.y.checked_sub(1), Some(s.y + 1).filter(|&n| n < ny)]
            .into_iter()
            .flatten()
        {
            let mut x = s.lo;
            while x <= s.hi {
                let j = ids[l * area + y * nx + x];
                if j == usize::MAX {
                    x += 1;
                    continue;
                }
                let hi = lanes[j].row.hi.min(s.hi);
                links.push((j, v.x.clamp(x, hi)));
                x = hi + 1;
            }
        }
        for x in [s.lo.checked_sub(1), Some(s.hi + 1).filter(|&n| n < nx)]
            .into_iter()
            .flatten()
        {
            let j = ids[l * area + s.y * nx + x];
            if j != usize::MAX {
                links.push((j, x));
            }
        }
        if via_allowed && s.y % ((width / 2) / step).max(1) as usize == 0 {
            let mut x = s.lo;
            while x <= s.hi {
                let j = ids[(1 - l) * area + s.y * nx + x];
                if j == usize::MAX {
                    x += 1;
                    continue;
                }
                let hi = lanes[j].row.hi.min(s.hi);
                if visit[j].is_none_or(|w| w.group != v.group) {
                    for at in [v.x.clamp(x, hi), (x + hi) / 2, x, hi] {
                        let idx = s.y * nx + at;
                        let legal = if let Some(&val) = via_cache.get(&idx) {
                            val
                        } else {
                            let q = grids[l].point(at, s.y);
                            let val = e.legal_via(net, q, 0, 1, ViaKind::Through, &[])?.is_some();
                            via_cache.insert(idx, val);
                            val
                        };
                        if legal {
                            links.push((j, at));
                            break;
                        }
                    }
                }
                x = hi + 1;
            }
        }
        e.work
            .charge(links.len() as u64 + 3 * (s.hi - s.lo + 1) as u64)?;
        for (j, x) in links {
            if let Some(w) = visit[j] {
                if w.group == v.group {
                    continue;
                }
                let mut p = chain(&grids, &lanes, &visit, i, x.clamp(s.lo, s.hi));
                p.extend(chain(&grids, &lanes, &visit, j, x).into_iter().rev());
                p.dedup();
                if join(e, net, p, before)? {
                    return Ok(());
                }
            } else {
                visit[j] = Some(Visit {
                    group: v.group,
                    previous: i,
                    x,
                    anchor: v.anchor,
                });
                depth[j] = depth[i] + 1 + (x.abs_diff(v.x)) / 4 + (l != lanes[j].l) as usize * 8;
                queue.push(std::cmp::Reverse((
                    depth[j] + heuristic(v.group, x, lanes[j].row.y),
                    j,
                )))
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Via, ViaKind};

    use crate::search::inventory_tests::input;

    fn check_guard(e: &Engine, layer: usize, radius: i64) {
        // Three samples 250 um apart. The middle one is legal but less
        // than half a sample outside the exact clearance envelope.
        let start = [10_000_000 + radius - 150_000, 10_000_000];
        let g = field(e, 1, layer, start, 250_000, 3, 1).unwrap();
        assert!(e
            .legal_edge_on(1, layer, g.point(1, 0), g.point(1, 0))
            .unwrap());
        assert_eq!(g.free, vec![false, false, true]);
    }

    #[test]
    fn imported_trace_keeps_the_grid_guard_on_its_own_face() {
        let e = Engine::new(input()).unwrap();
        assert_eq!(e.copper.input().len(), 1);
        check_guard(&e, 0, 1_250_000);
        let g = field(&e, 1, 1, [11_100_000, 10_000_000], 250_000, 3, 1).unwrap();
        assert_eq!(g.free, vec![true; 3]);
    }

    #[test]
    fn imported_through_via_keeps_the_grid_guard_on_both_faces() {
        let mut q = input();
        let track = q.tracks.remove(0);
        q.vias.push(Via {
            id: track.id,
            at: [10_000_000, 10_000_000],
            net: track.net,
            locked: true,
            diameter_nm: 500_000,
            drill_nm: 250_000,
            start_layer: "F.Cu".into(),
            end_layer: "B.Cu".into(),
            kind: ViaKind::Through,
        });
        let e = Engine::new(q).unwrap();
        assert_eq!(e.copper.input_vias().len(), 1);
        for layer in 0..2 {
            check_guard(&e, layer, 1_375_000);
        }
    }
}
