//! Bounded span searches and geometry raster operations shared by measured routing repairs.

use std::{cmp::Reverse, collections::BinaryHeap};
pub(super) type Pt = (i32, i32);
#[derive(Debug)]
pub(super) struct Limit;
pub(super) struct Meter {
    pub exp: u64,
    pub work: u64,
    pub max_exp: u64,
    pub max_work: u64,
}
impl Meter {
    pub fn w(&mut self, n: u64) -> Result<(), Limit> {
        if n > self.max_work - self.work {
            self.work = self.max_work;
            return Err(Limit);
        }
        self.work += n;
        Ok(())
    }
    pub(super) fn state(&mut self) -> Result<(), Limit> {
        if self.exp >= self.max_exp {
            return Err(Limit);
        }
        self.exp += 1;
        Ok(())
    }
}
pub(super) struct Map {
    pub nx: i32,
    pub ny: i32,
}
impl Map {
    pub(super) fn idx(&self, (x, y): Pt) -> usize {
        (y * self.nx + x) as usize
    }
    fn valid(&self, (x, y): Pt) -> bool {
        x >= 0 && y >= 0 && x < self.nx && y < self.ny
    }
    pub(super) fn disk(
        &self,
        mask: &mut [u8],
        center: Pt,
        r: i32,
        m: &mut Meter,
    ) -> Result<(), Limit> {
        for y in (center.1 - r).max(0)..=(center.1 + r).min(self.ny - 1) {
            let dy = y - center.1;
            let w = ((i64::from(r) * i64::from(r) - i64::from(dy) * i64::from(dy)) as f64).sqrt()
                as i32;
            if center.0 + w < 0 || center.0 - w >= self.nx {
                continue;
            }
            let left = self.idx(((center.0 - w).max(0), y));
            let right = self.idx(((center.0 + w).min(self.nx - 1), y));
            m.w((right - left + 5) as u64)?;
            mask[left..=right].fill(1);
        }
        Ok(())
    }
    pub(super) fn sweep(
        &self,
        mask: &mut [u8],
        a: Pt,
        b: Pt,
        r: i32,
        m: &mut Meter,
    ) -> Result<(), Limit> {
        // Center samples are monotonic along a straight segment. In each output
        // row their overlapping disks form one interval, including rounded caps.
        let top = (a.1.min(b.1) - r).max(0);
        let bottom = (a.1.max(b.1) + r).min(self.ny - 1);
        if top > bottom {
            return Ok(());
        }
        let mut rows = vec![(i32::MAX, i32::MIN); (bottom - top + 1) as usize];
        m.w((rows.len() * 2) as u64)?;
        let mut last = None;
        for q in self.line(a, b) {
            m.w(2)?;
            if last == Some(q) {
                continue;
            }
            last = Some(q);
            for y in (q.1 - r).max(top)..=(q.1 + r).min(bottom) {
                let dy = y - q.1;
                let w = ((i64::from(r) * i64::from(r) - i64::from(dy) * i64::from(dy)) as f64)
                    .sqrt() as i32;
                let row = &mut rows[(y - top) as usize];
                row.0 = row.0.min(q.0 - w);
                row.1 = row.1.max(q.0 + w);
                m.w(7)?;
            }
        }
        for (i, (lo, hi)) in rows.into_iter().enumerate() {
            let (lo, hi) = (lo.max(0), hi.min(self.nx - 1));
            if lo > hi {
                continue;
            }
            let y = top + i as i32;
            let l = self.idx((lo, y));
            let h = self.idx((hi, y));
            mask[l..=h].fill(1);
            m.w((h - l + 6) as u64)?;
        }
        Ok(())
    }
    pub(super) fn line(&self, a: Pt, b: Pt) -> Vec<Pt> {
        let dx = b.0 - a.0;
        let dy = b.1 - a.1;
        let n = (dx.abs().max(dy.abs()) * 2).max(1);
        (0..=n)
            .map(|i| {
                (
                    (a.0 as f64 + dx as f64 * i as f64 / n as f64).round() as i32,
                    (a.1 as f64 + dy as f64 * i as f64 / n as f64).round() as i32,
                )
            })
            .collect()
    }
    fn search(
        &self,
        blocked: &[u8],
        from: &[u8],
        to: &[u8],
        m: &mut Meter,
    ) -> Result<Option<Vec<Pt>>, Limit> {
        struct Span {
            y: i32,
            left: i32,
            right: i32,
            src: Option<i32>,
            dst: Option<i32>,
            edges: Vec<(usize, i32, i32)>,
        }
        let mut spans: Vec<Span> = vec![];
        let mut last = (0, 0);
        let mut lim = [self.nx, self.ny, -1, -1];
        for y in 0..self.ny {
            let start = spans.len();
            let mut x = 0;
            while x < self.nx {
                let i = self.idx((x, y));
                m.w(3)?;
                if blocked[i] != 0 {
                    x += 1;
                    continue;
                }
                let left = x;
                let mut src = None;
                let mut dst = None;
                while x < self.nx && blocked[self.idx((x, y))] == 0 {
                    let i = self.idx((x, y));
                    m.w(8)?;
                    if x > 0 && x + 1 < self.nx && y > 0 && y + 1 < self.ny {
                        let deep = |s: &[u8]| {
                            s[i] != 0
                                && s[i - 1] != 0
                                && s[i + 1] != 0
                                && s[i - self.nx as usize] != 0
                                && s[i + self.nx as usize] != 0
                        };
                        if deep(from) {
                            src = Some(x)
                        }
                        if deep(to) {
                            dst = Some(x);
                            lim[0] = lim[0].min(x);
                            lim[1] = lim[1].min(y);
                            lim[2] = lim[2].max(x);
                            lim[3] = lim[3].max(y);
                        }
                    }
                    x += 1;
                    if x - left >= 24 {
                        break;
                    }
                }
                let id = spans.len();
                let mut edges = vec![];
                if id > start && spans[id - 1].right + 1 == left {
                    edges.push((id - 1, left - 1, left - 1));
                    spans[id - 1].edges.push((id, left, left));
                }
                spans.push(Span {
                    y,
                    left,
                    right: x - 1,
                    src,
                    dst,
                    edges,
                });
            }
            let mut i = last.0;
            let mut j = start;
            while i < last.1 && j < spans.len() {
                m.w(8)?;
                let a = spans[i].left.max(spans[j].left);
                let b = spans[i].right.min(spans[j].right);
                if a <= b {
                    spans[i].edges.push((j, a, b));
                    spans[j].edges.push((i, a, b));
                }
                if spans[i].right <= spans[j].right {
                    i += 1
                } else {
                    j += 1
                }
            }
            last = (start, spans.len());
        }
        let dist = |x: i32, y: i32| {
            (lim[0] - x).max(x - lim[2]).max(0) + (lim[1] - y).max(y - lim[3]).max(0)
        };
        let mut prev = vec![usize::MAX; spans.len()];
        let mut loc = vec![0; spans.len()];
        let mut best = vec![i32::MAX; spans.len()];
        let mut heap = BinaryHeap::new();
        for (i, s) in spans.iter().enumerate() {
            if let Some(x) = s.src {
                loc[i] = x;
                best[i] = 0;
                heap.push(Reverse((2 * dist(x, s.y), 0, i)));
            }
        }
        while let Some(Reverse((_, c, i))) = heap.pop() {
            m.w(16)?;
            if best[i] != c {
                continue;
            }
            m.state()?;
            if let Some(x) = spans[i].dst {
                let mut j = i;
                let mut raw = vec![(x, spans[i].y)];
                while prev[j] != usize::MAX {
                    let k = prev[j];
                    raw.push((loc[j], spans[j].y));
                    if spans[j].y != spans[k].y {
                        raw.push((loc[j], spans[k].y));
                    }
                    j = k;
                }
                raw.push((loc[j], spans[j].y));
                raw.reverse();
                raw.dedup();
                let mut path = vec![raw[0]];
                let mut start = 0;
                while start + 1 < raw.len() {
                    let mut end = raw.len() - 1;
                    while end > start + 1 {
                        let line = self.line(raw[start], raw[end]);
                        m.w(line.len() as u64 * 3)?;
                        if line.into_iter().all(|p| blocked[self.idx(p)] == 0) {
                            break;
                        }
                        end -= 1;
                    }
                    path.push(raw[end]);
                    start = end;
                }
                return Ok(Some(path));
            }
            for &(j, lo, hi) in &spans[i].edges {
                let x = loc[i].clamp(lo, hi);
                let inc = (x - loc[i]).abs() + 1;
                m.w(5)?;
                if c + inc < best[j] {
                    loc[j] = x;
                    best[j] = c + inc;
                    prev[j] = i;
                    heap.push(Reverse((best[j] + 2 * dist(x, spans[j].y), best[j], j)));
                    m.w(16)?;
                }
            }
        }
        Ok(None)
    }
}
pub(super) fn solve(
    map: &Map,
    m: &mut Meter,
    mutual: i32,
    masks: &[Vec<u8>],
    zones: &[(i32, Vec<u16>, Vec<u16>)],
) -> Result<Option<[Vec<Pt>; 2]>, Limit> {
    let n = (map.nx * map.ny) as usize;
    let mut strips = vec![];
    for (radius, old, new) in zones {
        let radius = *radius;
        m.w((n * 2) as u64)?;
        if old.iter().all(|&v| v == 0) {
            continue;
        }
        for axis in 0..2 {
            let (rows, cols) = if axis == 0 {
                (map.ny, map.nx)
            } else {
                (map.nx, map.ny)
            };
            for row in 0..rows {
                let pt = |col| if axis == 0 { (col, row) } else { (row, col) };
                let mut last = None;
                for col in 0..cols {
                    m.w(3)?;
                    let k = map.idx(pt(col));
                    if old[k] == 0 {
                        continue;
                    }
                    if let Some((p, v)) = last {
                        if v != old[k] && col > p + 1 && new[k] != 0 {
                            m.w((col - p + 1) as u64)?;
                            if (p..=col).all(|h| new[map.idx(pt(h))] == new[k]) {
                                strips.push((col - p, axis, row, p, col, radius));
                            }
                        }
                    }
                    last = Some((col, old[k]));
                }
            }
        }
    }
    m.w((strips.len() * 16) as u64)?;
    strips.sort();
    let mut tried: Vec<(i32, Pt)> = vec![];
    for (_, axis, row, p, col, r) in strips {
        let pt = |a| if axis == 0 { (a, row) } else { (row, a) };
        let mid = pt((p + col) / 2);
        if tried
            .iter()
            .any(|(ax, q)| *ax == axis && (q.0 - mid.0).abs() + (q.1 - mid.1).abs() < r)
        {
            continue;
        }
        tried.push((axis, mid));

        for order in [[0, 1], [1, 0]] {
            let mut obs = [masks[0].to_vec(), masks[1].to_vec()];
            m.w((n * 2) as u64)?;
            for j in p - 2..=col + 2 {
                let q = pt(j);
                if map.valid(q) {
                    for mask in &mut obs {
                        map.disk(mask, q, r, m)?;
                    }
                }
            }
            let mut paths = [vec![], vec![]];
            for (k, &net) in order.iter().enumerate() {
                let Some(path) =
                    map.search(&obs[net], &masks[2 + net * 2], &masks[3 + net * 2], m)?
                else {
                    break;
                };
                if k == 0 {
                    for edge in path.windows(2) {
                        map.sweep(&mut obs[order[1]], edge[0], edge[1], mutual, m)?;
                    }
                }
                paths[net] = path;
            }
            if paths.iter().all(|p| !p.is_empty()) {
                return Ok(Some(paths));
            }
        }
    }
    Ok(None)
}
