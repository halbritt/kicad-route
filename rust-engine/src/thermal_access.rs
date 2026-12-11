use crate::{
    geometry,
    model::{Point, Zone},
    zones::SpokeCorridor,
};
use std::collections::{BTreeMap, VecDeque};
pub(crate) fn extension(
    zone: &Zone,
    face: &str,
    layer_idx: usize,
    root: Point,
    dir: [f64; 2],
    gap: i64,
) -> Vec<SpokeCorridor> {
    let Some(fill) = zone.layer_fills.iter().find(|f| f.layer == face) else {
        return Vec::new();
    };
    let step = (zone.min_thickness_nm / 4).max(1);
    let radius = gap / 2 + zone.min_thickness_nm;
    if radius <= 0 || radius > step * 24 {
        return Vec::new();
    }
    let reach = 6 * radius;
    let mut rows = BTreeMap::new();
    let mut inside = |[x, y]: Point| {
        let crosses = rows.entry(y).or_insert_with(|| {
            let mut intervals = Vec::new();
            for poly in &fill.polygons {
                let mut xs = Vec::new();
                for ring in std::iter::once(&poly.outer).chain(&poly.holes) {
                    for (&a, &b) in ring.iter().zip(ring.iter().cycle().skip(1)) {
                        if (a[1] > y) != (b[1] > y) {
                            xs.push(
                                a[0] as f64
                                    + (y - a[1]) as f64 * (b[0] - a[0]) as f64
                                        / (b[1] - a[1]) as f64,
                            );
                        }
                    }
                }
                xs.sort_by(f64::total_cmp);
                for pair in xs.chunks_exact(2) {
                    intervals.push((pair[0], pair[1]));
                }
            }
            intervals
        });
        crosses
            .iter()
            .any(|&(lo, hi)| lo <= x as f64 && x as f64 <= hi)
    };
    const D: [Point; 4] = [[1, 0], [-1, 0], [0, 1], [0, -1]];
    let mut pending = VecDeque::from([root]);
    let mut predecessor = BTreeMap::from([(root, root)]);
    let diagonals = [
        (1., 0.),
        (0.7071, 0.7071),
        (0., 1.),
        (-0.7071, 0.7071),
        (-1., 0.),
        (-0.7071, -0.7071),
        (0., -1.),
        (0.7071, -0.7071),
    ];
    let mut end = None;
    while let Some(p) = pending.pop_front() {
        if diagonals.iter().all(|&(dx, dy)| {
            inside([
                p[0] + (dx * radius as f64).round() as i64,
                p[1] + (dy * radius as f64).round() as i64,
            ])
        }) {
            end = Some(p);
            break;
        }
        for [dx, dy] in D {
            let q = [p[0] + dx * step, p[1] + dy * step];
            let a = q[0] - root[0];
            let b = q[1] - root[1];
            if predecessor.contains_key(&q)
                || a.abs() > reach
                || b.abs() > reach
                || (a as f64) * dir[0] + (b as f64) * dir[1] < -(gap as f64)
            {
                continue;
            }
            if D.iter()
                .all(|d| inside([q[0] + d[0] * (step / 2), q[1] + d[1] * (step / 2)]))
            {
                predecessor.insert(q, p);
                pending.push_back(q);
            }
        }
    }
    let mut extra = Vec::new();
    let Some(mut p) = end else { return extra };
    while p != root {
        let next = predecessor[&p];
        let d = [(next[0] - p[0]).signum(), (next[1] - p[1]).signum()];
        let mut last = next;
        while last != root {
            let prev = predecessor[&last];
            if [(prev[0] - last[0]).signum(), (prev[1] - last[1]).signum()] != d {
                break;
            }
            last = prev;
        }
        let half = zone.min_thickness_nm / 2;
        let n = [-d[1] * half, d[0] * half];
        let verts = [
            [p[0] - n[0], p[1] - n[1]],
            [last[0] - n[0], last[1] - n[1]],
            [last[0] + n[0], last[1] + n[1]],
            [p[0] + n[0], p[1] + n[1]],
        ];
        if geometry::is_ccw_convex_polygon(&verts) {
            extra.push(SpokeCorridor {
                net: zone.net,
                layer_idx,
                local_clearance_nm: zone.local_clearance_nm,
                verts,
            });
        }
        p = last;
    }
    extra
}
