use super::{Engine, Failure, PathEdge, PlacedViaKey, Point, ViaKind};
use crate::geometry::{fill_landing_ranges, segments_near};
use std::collections::BTreeSet;
struct Regions {
    parent: Vec<usize>,
    size: Vec<usize>,
}
impl Regions {
    fn root(&mut self, mut n: usize) -> usize {
        while self.parent[n] != n {
            self.parent[n] = self.parent[self.parent[n]];
            n = self.parent[n];
        }
        n
    }
    fn join(&mut self, a: usize, b: usize) {
        let (mut a, mut b) = (self.root(a), self.root(b));
        if a == b {
            return;
        }
        if self.size[a] < self.size[b] {
            std::mem::swap(&mut a, &mut b)
        }
        self.parent[b] = a;
        self.size[a] += self.size[b];
    }
}
pub(super) fn stitch(
    engine: &mut Engine,
    expanded: &mut u64,
    limit: u64,
    allowed: &BTreeSet<u32>,
) -> Result<(), Failure> {
    if engine.layer_count() != 2 {
        return Ok(());
    }
    let nets: BTreeSet<_> = engine
        .input
        .zones
        .iter()
        .filter(|z| z.refillable && z.filled && allowed.contains(&z.net))
        .map(|z| z.net)
        .collect();
    for net in nets {
        if !engine.layer_policy.via_allowed(net, 0, 1)
            || engine
                .effective_rules
                .disallow_via_on(net, engine.all_layers_slice())
        {
            continue;
        }
        let zones: Vec<_> = engine
            .input
            .zones
            .iter()
            .filter(|z| z.filled && z.refillable && z.net == net)
            .collect();
        let layers: BTreeSet<_> = zones
            .iter()
            .flat_map(|z| &z.layer_fills)
            .map(|f| &f.layer)
            .collect();
        if layers.len() != 2 {
            continue;
        }
        let origin = engine.input.bounds.min;
        let hi = engine.input.bounds.max;
        let (diam, _) =
            engine
                .effective_rules
                .via_dims_for(net, false, engine.all_layers_slice())?;
        let pitch = (diam / 3)
            .max((hi[0] - origin[0]).max(hi[1] - origin[1]) / 160)
            .max(1);
        let nx = ((hi[0] - origin[0]) / pitch + 1) as usize;
        let ny = ((hi[1] - origin[1]) / pitch + 1) as usize;
        let area = nx * ny;
        let xy = |x: usize, y: usize| [origin[0] + x as i64 * pitch, origin[1] + y as i64 * pitch];
        let ix = |v: i64, axis: usize| {
            ((v - origin[axis]).div_euclid(pitch)).clamp(0, [nx, ny][axis] as i64 - 1) as usize
        };
        if area * 10 > engine.input.limits.max_search_entries {
            continue;
        }
        engine.work.search_storage(area * 10)?;
        engine.work.charge(area as u64 * 16)?;
        let mut mask = vec![false; area * 2];
        for z in &zones {
            for fill in &z.layer_fills {
                let l = engine.layer_index(&fill.layer).unwrap();
                for poly in &fill.polygons {
                    let bb = crate::ring_aabb(&poly.outer);
                    let verts = poly.outer.len() + poly.holes.iter().map(Vec::len).sum::<usize>();
                    let first_row = ix(bb.min[1], 1);
                    let last_row = ix(bb.max[1], 1);
                    // Small contours already have little work per row. Use the full contour
                    // when the extra scratch would exceed the operation's storage allowance.
                    let banded = verts > 32
                        && verts
                            .saturating_mul(2)
                            .saturating_add(poly.holes.len())
                            .saturating_add(area * 10)
                            <= engine.input.limits.max_search_entries;
                    for band in (first_row..=last_row).step_by(8) {
                        let end = (band + 7).min(last_row);
                        let reduced;
                        let (scan, count) = if banded {
                            engine.work.charge(
                                (verts as u64).saturating_mul(3) + poly.holes.len() as u64,
                            )?;
                            reduced = crate::geometry::horizontal_band(
                                poly,
                                xy(0, band)[1],
                                xy(0, end)[1],
                            );
                            let count = reduced.outer.len()
                                + reduced.holes.iter().map(Vec::len).sum::<usize>();
                            (&reduced, count)
                        } else {
                            (poly, verts)
                        };
                        if scan.outer.is_empty() {
                            continue;
                        }
                        for y in band..=end {
                            engine
                                .work
                                .charge(count as u64 * (1 + count.max(1).ilog2() as u64))?;
                            for (lo, hi) in fill_landing_ranges(scan, 0, xy(0, y)[1]) {
                                let first = ix(lo, 0);
                                let last = ix(hi, 0);
                                engine.work.charge((last - first + 1) as u64)?;
                                for x in first..=last {
                                    let p = xy(x, y);
                                    if lo <= p[0] && p[0] <= hi {
                                        mask[l * area + y * nx + x] = true
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let gap = engine.effective_rules.net(net).clearance_nm.max(
            zones
                .iter()
                .map(|z| z.local_clearance_nm)
                .max()
                .unwrap_or(0),
        );
        let mut carve = |l: usize, a: Point, b: Point, d: i64| -> Result<(), Failure> {
            let r = d / 2 + pitch / 4;
            for y in ix(a[1].min(b[1]) - r, 1)..=ix(a[1].max(b[1]) + r, 1) {
                let left = ix(a[0].min(b[0]) - r, 0);
                let right = ix(a[0].max(b[0]) + r, 0);
                engine.work.charge((right - left + 1) as u64)?;
                for x in left..=right {
                    let i = l * area + y * nx + x;
                    let p = xy(x, y);
                    if mask[i] && segments_near(p, p, a, b, i128::from(2 * r), false) {
                        mask[i] = false
                    }
                }
            }
            Ok(())
        };
        for t in engine.copper.generated().filter(|t| t.net != net) {
            let clr = gap.max(engine.effective_rules.net(t.net).clearance_nm);
            carve(
                engine.layer_index(&t.layer).unwrap(),
                t.start,
                t.end,
                t.width_nm + 2 * clr,
            )?;
        }
        for v in engine.copper.generated_vias().filter(|v| v.net != net) {
            let clr = gap.max(engine.effective_rules.net(v.net).clearance_nm);
            for l in 0..2 {
                carve(l, v.at, v.at, v.diameter_nm + 2 * clr)?;
            }
        }
        let mut regions = Regions {
            parent: (0..2 * area).collect(),
            size: vec![1; 2 * area],
        };
        for layer in 0..2 {
            for y in 0..ny {
                for x in 0..nx {
                    let i = layer * area + y * nx + x;
                    if !mask[i] {
                        continue;
                    }
                    if x > 0 && mask[i - 1] {
                        regions.join(i, i - 1)
                    }
                    if y > 0 && mask[i - nx] {
                        regions.join(i, i - nx)
                    }
                }
            }
        }
        let existing = engine
            .input
            .vias
            .iter()
            .filter(|v| v.net == net)
            .map(|v| v.at)
            .chain(
                engine
                    .copper
                    .net_generated_vias(net)
                    .into_iter()
                    .map(|v| v.at),
            )
            .chain(
                engine
                    .input
                    .pads
                    .iter()
                    .filter(|p| p.net == net && p.drill.is_some() && p.layers.len() > 1)
                    .map(|p| p.copper_center()),
            );
        for p in existing {
            let x = ix(p[0] + pitch / 2, 0);
            let y = ix(p[1] + pitch / 2, 1);
            let i = y * nx + x;
            if mask[i] && mask[i + area] {
                regions.join(i, i + area)
            }
        }
        let mut options = Vec::new();
        for y in 1..ny - 1 {
            for x in 1..nx - 1 {
                let i = y * nx + x;
                if !mask[i] || !mask[i + area] {
                    continue;
                }
                let (a, b) = (regions.root(i), regions.root(i + area));
                if a == b || regions.size[a].min(regions.size[b]) < 4 {
                    continue;
                }
                let mut margin = 0;
                for d in 1..=4 {
                    if x < d || x + d >= nx || y < d || y + d >= ny {
                        break;
                    }
                    let near = [i - d, i + d, i - d * nx, i + d * nx];
                    if !near.iter().all(|&j| mask[j] && mask[j + area]) {
                        break;
                    }
                    margin = d;
                }
                options.push((
                    std::cmp::Reverse(margin),
                    std::cmp::Reverse(regions.size[a].min(regions.size[b])),
                    i,
                ));
            }
        }
        engine
            .work
            .charge(options.len() as u64 * (1 + options.len().max(1).ilog2() as u64))?;
        options.sort_unstable();

        let stop = limit.min(*expanded + 256);
        for (_, _, i) in options {
            if *expanded >= stop {
                break;
            }
            if regions.root(i) == regions.root(i + area) {
                continue;
            }
            *expanded += 1;
            let at = xy(i % nx, i / nx);
            if engine
                .legal_via(net, at, 0, 1, ViaKind::Through, &[])?
                .is_some()
            {
                engine.insert_edges(
                    net,
                    vec![PathEdge::Via(PlacedViaKey {
                        at,
                        start_layer: 0,
                        end_layer: 1,
                        kind: 0,
                    })],
                )?;
                regions.join(i, i + area);
            }
        }
    }
    Ok(())
}
