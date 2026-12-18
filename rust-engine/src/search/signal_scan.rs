use super::*;
use std::collections::VecDeque;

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
    check: bool,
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
        e.work.charge(1)?;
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
    // Engine setup moves imported tracks and vias into the copper store.
    // Respect imported and generated obstacles in the same clearance field.
    for t in e.copper.tracks() {
        e.work.charge(1)?;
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
        e.work.charge(1)?;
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
        e.work.charge(1)?;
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
    if !check {
        return Ok(g);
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
    let groups = [anchors(e, net, 0, step)?, anchors(e, net, 1, step)?];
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
        field(e, net, 0, lo, step, nx, ny, true)?,
        field(e, net, 1, lo, step, nx, ny, true)?,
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
    let mut visit = vec![None; lanes.len()];
    let mut queue = VecDeque::new();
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
                    queue.push_back(i);
                }
            }
        }
    }
    let via_allowed = e.layer_policy.via_allowed(net, 0, 1)
        && !e.effective_rules.disallow_via_on(net, e.all_layers_slice());
    let mut via_cache = std::collections::HashMap::new();

    while let Some(i) = queue.pop_front() {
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
        if via_allowed {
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
                queue.push_back(j)
            }
        }
    }
    Ok(())
}

// Searches maximal free runs on one layer. Rasterization proposes a path,
// but every returned segment must pass the continuous clearance oracle.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Planar {
    Surface,
    Escape,
    Repair,
}
pub(crate) fn planar(
    e: &Engine,
    net: u32,
    l: usize,
    a: Point,
    b: Point,
    exp: &mut u64,
    stop: u64,
    mode: Planar,
) -> Result<Option<Vec<PathEdge>>, Failure> {
    if *exp >= stop || a == b {
        return Ok(None);
    }
    let width = e.effective_rules.track_width_for(net, e.layer_name(l))?;
    let clear = e.effective_rules.net(net).clearance_nm;
    let step = ((width + clear) / if mode == Planar::Surface { 6 } else { 8 }).max(1);
    let mut lo = e.input.bounds.min;
    let mut hi = e.input.bounds.max;
    if mode == Planar::Repair {
        let extension = 6 * (width + clear);
        for k in 0..2 {
            lo[k] = lo[k].max(a[k].min(b[k]) - extension);
            hi[k] = hi[k].min(a[k].max(b[k]) + extension);
        }
    }
    let nx = ((hi[0] - lo[0]) / step + 1) as usize;
    let ny = ((hi[1] - lo[1]) / step + 1) as usize;
    let area = nx.saturating_mul(ny);
    let cap = e.limits().max_search_entries;
    if area > cap * 3 / 4 || ny > cap / 64 || (area as u64) * 10 > e.work.remaining() {
        return Ok(None);
    }
    e.work.charge(3 * area as u64)?;
    let mut g = field(e, net, l, lo, step, nx, ny, false)?;
    let margin = (width + 1) / 2
        + e.effective_rules.edge_clearance_for(
            net,
            crate::rules::DruItemKind::Track,
            &e.all_layers_slice()[l..=l],
        );
    e.work.charge(area as u64)?;
    for y in 0..ny {
        for x in 0..nx {
            let pt = g.point(x, y);
            if (0..2).any(|k| {
                pt[k] - margin < e.input.bounds.min[k] || pt[k] + margin > e.input.bounds.max[k]
            }) {
                g.free[y * nx + x] = false;
            }
        }
    }
    let (Some((ax, ay)), Some((bx, by))) = (g.snap(a), g.snap(b)) else {
        return Ok(None);
    };
    if !g.free[ay * nx + ax] || !g.free[by * nx + bx] {
        return Ok(None);
    }
    let mut runs = Vec::new();
    let mut starts = Vec::new();
    let mut root = None;
    let mut end = None;
    for y in 0..ny {
        starts.push(runs.len());
        let mut x = 0;
        while x < nx {
            if !g.free[y * nx + x] {
                x += 1;
                continue;
            }
            let first = x;
            while x < nx && g.free[y * nx + x] {
                x += 1;
            }
            if area + ny + 1 + 16 * (runs.len() + 1) > cap {
                return Ok(None);
            }
            if y == ay && (first..x).contains(&ax) {
                root = Some(runs.len());
            }
            if y == by && (first..x).contains(&bx) {
                end = Some(runs.len());
            }
            runs.push(Span {
                y,
                lo: first,
                hi: x - 1,
            });
        }
    }
    starts.push(runs.len());
    e.work.search_storage(area + ny + 1 + 16 * runs.len())?;
    e.work.charge(4 * runs.len() as u64)?;
    let (Some(root), Some(end)) = (root, end) else {
        return Ok(None);
    };
    let mut parents = vec![usize::MAX; runs.len()];
    let mut heap = std::collections::BinaryHeap::new();
    let log = 1 + runs.len().max(1).ilog2() as u64;
    let rank = |i: usize, d: usize| {
        let r = runs[i];
        let h = r.y.abs_diff(by) + bx.abs_diff(bx.clamp(r.lo, r.hi));
        std::cmp::Reverse((if mode != Planar::Surface { h } else { h + d }, h, d, i))
    };
    parents[root] = root;
    heap.push(rank(root, 0));
    while let Some(std::cmp::Reverse((_, _, d, i))) = heap.pop() {
        if *exp >= stop {
            return Ok(None);
        }
        *exp += 1;
        e.work.charge(1 + log)?;
        if i == end {
            break;
        }
        let r = runs[i];
        for y in [r.y.checked_sub(1), Some(r.y + 1).filter(|&k| k < ny)]
            .into_iter()
            .flatten()
        {
            e.work.charge((starts[y + 1] - starts[y]) as u64)?;
            for j in starts[y]..starts[y + 1] {
                let q = runs[j];
                if q.lo > r.hi {
                    break;
                }
                if q.hi < r.lo || parents[j] != usize::MAX {
                    continue;
                }
                e.work.charge(1 + log)?;
                parents[j] = i;
                heap.push(rank(j, d + 1));
            }
        }
    }
    if parents[end] == usize::MAX {
        return Ok(None);
    }
    let mut pts = vec![b, g.point(bx, by)];
    let mut x = bx;
    let mut i = end;
    while i != root {
        e.work.charge(3)?;
        let j = parents[i];
        let (u, v) = (runs[i], runs[j]);
        x = x.clamp(v.lo.max(u.lo), u.hi.min(v.hi));
        pts.extend([g.point(x, u.y), g.point(x, v.y)]);
        i = j;
    }
    pts.extend([g.point(ax, ay), a]);
    pts.dedup();
    let mut path = Vec::new();
    let mut idx = 0;
    while idx + 1 < pts.len() {
        e.work.charge(1)?;
        let start = pts[idx];
        let visible = |j: usize| -> Result<bool, Failure> {
            if start == pts[j] {
                return Ok(true);
            }
            e.legal_edge_on(net, l, start, pts[j])
        };
        let mut yes = idx;
        let mut no = pts.len();
        let mut stride = 1;
        while idx + stride < pts.len() {
            if !visible(idx + stride)? {
                no = idx + stride;
                break;
            }
            yes = idx + stride;
            stride *= 2;
        }
        while yes + 1 < no {
            let mid = (yes + no) / 2;
            if visible(mid)? {
                yes = mid;
            } else {
                no = mid;
            }
        }
        if yes == idx {
            return Ok(None);
        }
        if start != pts[yes] {
            path.push(track(start, pts[yes], l as u8));
        }
        idx = yes;
    }
    Ok(Some(path))
}

// Group surface pads by remaining space for a trace on their own layer.
// This screen proposes short leads, never certifies post-refill connectivity.
fn root(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}
pub(crate) fn islands(
    e: &mut Engine,
    net: u32,
    l: usize,
    exp: &mut u64,
    stop: u64,
) -> Result<(), Failure> {
    let last = e.layer_count() - 1;
    if *exp >= stop
        || !e.layer_policy.via_allowed(net, 0, last)
        || e.effective_rules.disallow_via_on(net, e.all_layers_slice())
        || !super::super::allowed_track_layers(e, net)?[l]
    {
        return Ok(());
    }
    let (diam, _) = match e
        .effective_rules
        .via_dims_for(net, false, e.all_layers_slice())
    {
        Ok(dims) => dims,
        Err(f) if f.status == Status::Unroutable => return Ok(()),
        Err(f) => return Err(f),
    };
    let width = e.effective_rules.track_width_for(net, e.layer_name(l))?;
    let clear = e.effective_rules.net(net).clearance_nm;
    let step = ((width + clear) / 6).max(1);
    let lo = e.input.bounds.min;
    let hi = e.input.bounds.max;
    let nx = ((hi[0] - lo[0]) / step + 1) as usize;
    let ny = ((hi[1] - lo[1]) / step + 1) as usize;
    let area = nx.saturating_mul(ny);
    let cap = e.limits().max_search_entries;
    if area > cap / 2 || 16 * area as u64 > e.work.remaining() {
        return Ok(());
    }
    let before = e.components(net)?.len();
    if before != 1 {
        return Ok(());
    }
    e.work.charge(area as u64 * 8)?;
    let g = field(e, net, l, lo, step, nx, ny, false)?;
    let mut parent = Vec::new();
    let mut tags = vec![usize::MAX; area];
    for y in 0..ny {
        let mut tag = usize::MAX;
        for x in 0..nx {
            let i = y * nx + x;
            if !g.free[i] {
                tag = usize::MAX;
                continue;
            }
            if tag == usize::MAX {
                tag = parent.len();
                if 2 * area + tag + 1 + e.input.pads.len() * 4 > cap {
                    return Ok(());
                }
                parent.push(tag);
            }
            tags[i] = tag;
            if y > 0 && tags[i - nx] != usize::MAX {
                let a = root(&mut parent, tag);
                let b = root(&mut parent, tags[i - nx]);
                parent[a.max(b)] = a.min(b);
            }
        }
    }
    e.work
        .search_storage(2 * area + parent.len() + e.input.pads.len() * 4)?;
    let mut group = |pt: Point| -> Option<usize> {
        let (x, y) = g.snap(pt)?;
        let id = tags[y * nx + x];
        if id == usize::MAX {
            None
        } else {
            Some(root(&mut parent, id))
        }
    };
    let mut anchored = BTreeSet::new();
    let mut candidates = Vec::new();
    for p in &e.input.pads {
        e.work
            .charge(1 + e.input.pads.len().max(1).ilog2() as u64)?;
        if p.net != net {
            continue;
        }
        let mask = Copper::Pad(p).layer_mask(e.all_layers_slice());
        if mask & (1 << l) == 0 {
            continue;
        }
        let center = p.copper_center();
        let Some(i) = group(center) else {
            continue;
        };
        if p.drill.is_some() && mask.count_ones() > 1 {
            anchored.insert(i);
        } else if p.drill.is_none() && crate::geometry::point_in_pad(center, p) {
            candidates.push((i, center, p.copper_bounds()));
        }
    }
    for v in e.copper.vias() {
        e.work.charge(1 + anchored.len().max(1).ilog2() as u64)?;
        if v.net == net && Copper::Via(v).layer_mask(e.all_layers_slice()) & (1 << l) != 0 {
            if let Some(i) = group(v.at) {
                anchored.insert(i);
            }
        }
    }
    if anchored.is_empty() {
        return Ok(());
    }
    for (id, center, (a, b)) in candidates {
        e.work.charge(1 + anchored.len().max(1).ilog2() as u64)?;
        if anchored.contains(&id) {
            continue;
        }
        'probe: for k in 0..4 {
            for dir in [
                [1, 0],
                [-1, 0],
                [0, 1],
                [0, -1],
                [1, 1],
                [1, -1],
                [-1, 1],
                [-1, -1],
            ] {
                if *exp >= stop {
                    return Ok(());
                }
                *exp += 1;
                let stride = (diam + 1) / 2 + clear + (width + clear) * k;
                let q = std::array::from_fn(|j| {
                    if dir[j] == 0 {
                        center[j]
                    } else if dir[j] < 0 {
                        a[j] - stride
                    } else {
                        b[j] + stride
                    }
                });
                if group(q) != Some(id)
                    || !e.legal_edge_on(net, l, center, q)?
                    || e.legal_via(net, q, 0, last, ViaKind::Through, &[])?
                        .is_none()
                {
                    continue;
                }
                let result = e
                    .transaction(|tx| -> Result<(), Failure> {
                        let mut edges = Vec::new();
                        edges.push(track(center, q, l as u8));
                        edges.push(PathEdge::Via(PlacedViaKey {
                            at: q,
                            start_layer: 0,
                            end_layer: last as u8,
                            kind: 0,
                        }));
                        tx.engine.insert_edges(net, edges)?;
                        if tx.engine.components(net)?.len() != before {
                            return Err(Failure::new(Status::Unroutable, "stitch is separate"));
                        }
                        Ok(())
                    })
                    .map_err(Failure::from);
                match result {
                    Ok(()) => {
                        anchored.insert(id);
                        break 'probe;
                    }
                    Err(f) if f.status == Status::Unroutable => {}
                    Err(f) => return Err(f),
                }
            }
        }
    }
    Ok(())
}
