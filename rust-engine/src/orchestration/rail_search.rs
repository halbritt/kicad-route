//! Connect a power recipient and the fragments of a displaced donor while reserving clearance for each new path.

use super::neck_search::{Limit, Map, Meter};
use std::{cmp::Reverse, collections::BinaryHeap};
impl Map {
    fn multilayer_search(
        &self,
        masks: &[&[u8]],
        first: &[u8],
        vias: &[u8],
        m: &mut Meter,
    ) -> Result<Option<Vec<(i32, i32, i32)>>, Limit> {
        struct Span {
            face: i32,
            y: i32,
            left: i32,
            right: i32,
            src: Option<i32>,
            dst: Option<i32>,
            edges: Vec<(usize, i32, i32)>,
        }
        let cells = (self.nx * self.ny) as usize;
        let area = |j: usize| {
            masks[j]
                .iter()
                .chain(masks[j + 1])
                .filter(|&&x| x != 0)
                .count()
        };
        let (start, end) = if area(3) <= area(5) { (3, 5) } else { (5, 3) };
        m.w((4 * cells) as u64)?;
        let mut proximity = vec![self.nx + self.ny; cells];
        for i in 0..cells {
            if masks[end][i] != 0 && first[i] == 0 || masks[end + 1][i] != 0 && masks[1][i] == 0 {
                proximity[i] = 0;
            }
        }
        for y in 0..self.ny {
            for x in 0..self.nx {
                let i = self.idx((x, y));
                if x > 0 {
                    proximity[i] = proximity[i].min(proximity[i - 1] + 1);
                }
                if y > 0 {
                    proximity[i] = proximity[i].min(proximity[i - self.nx as usize] + 1);
                }
            }
        }
        for y in (0..self.ny).rev() {
            for x in (0..self.nx).rev() {
                let i = self.idx((x, y));
                if x + 1 < self.nx {
                    proximity[i] = proximity[i].min(proximity[i + 1] + 1);
                }
                if y + 1 < self.ny {
                    proximity[i] = proximity[i].min(proximity[i + self.nx as usize] + 1);
                }
            }
        }
        m.w((5 * cells) as u64)?;
        let mut spans: Vec<Span> = vec![];
        let mut grids = [vec![], vec![]];
        let mut lim = [self.nx, self.ny, -1, -1];
        for face in 0..2 {
            let mut last = (spans.len(), spans.len());
            let blocked = if face == 0 { first } else { masks[1] };
            let from = masks[start + face];
            let to = masks[end + face];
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
                        face: face as i32,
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
                grids[face].push(last);
            }
        }
        for y in 0..self.ny {
            let (mut i, ei) = grids[0][y as usize];
            let (mut j, ej) = grids[1][y as usize];
            while i < ei && j < ej {
                m.w(6)?;
                let left = spans[i].left.max(spans[j].left);
                let right = spans[i].right.min(spans[j].right);
                let mut x = left;
                while x <= right {
                    m.w(2)?;
                    if vias[self.idx((x, y))] != 0 {
                        x += 1;
                        continue;
                    }
                    let lo = x;
                    while x <= right && vias[self.idx((x, y))] == 0 {
                        m.w(1)?;
                        x += 1;
                    }
                    spans[i].edges.push((j, lo, x - 1));
                    spans[j].edges.push((i, lo, x - 1));
                }
                if spans[i].right <= spans[j].right {
                    i += 1
                } else {
                    j += 1
                }
            }
        }
        let dist = |x: i32, y: i32| proximity[self.idx((x, y))];
        let mut prev = vec![usize::MAX; spans.len()];
        let mut loc = vec![0; spans.len()];
        let mut best = vec![i32::MAX; spans.len()];
        let mut heap = BinaryHeap::new();
        for (i, s) in spans.iter().enumerate() {
            if let Some(x) = s.src {
                loc[i] = x;
                best[i] = 0;
                heap.push(Reverse((4 * dist(x, s.y), 0, i)));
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
                let mut raw = vec![(x, spans[i].y, spans[i].face)];
                while prev[j] != usize::MAX {
                    let k = prev[j];
                    raw.push((loc[j], spans[j].y, spans[j].face));
                    if spans[j].y != spans[k].y || spans[j].face != spans[k].face {
                        raw.push((loc[j], spans[k].y, spans[k].face));
                    }
                    j = k;
                }
                raw.push((loc[j], spans[j].y, spans[j].face));
                raw.reverse();
                raw.dedup();
                let mut path = vec![raw[0]];
                let mut start = 0;
                while start + 1 < raw.len() {
                    let mut end = start;
                    while end + 1 < raw.len() && raw[end + 1].2 == raw[start].2 {
                        end += 1
                    }
                    if end == start {
                        start += 1;
                        path.push(raw[start]);
                        continue;
                    }
                    let blocked = if raw[start].2 == 0 { first } else { masks[1] };
                    while end > start + 1 {
                        let line =
                            self.line((raw[start].0, raw[start].1), (raw[end].0, raw[end].1));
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
                let inc = (x - loc[i]).abs()
                    + 1
                    + if spans[j].face != spans[i].face {
                        24
                    } else {
                        0
                    };
                m.w(5)?;
                if c + inc < best[j] {
                    loc[j] = x;
                    best[j] = c + inc;
                    prev[j] = i;
                    heap.push(Reverse((best[j] + 4 * dist(x, spans[j].y), best[j], j)));
                    m.w(16)?;
                }
            }
        }
        Ok(None)
    }
}

pub(super) fn solve(
    map: &Map,
    fields: &[Vec<u8>],
    donor: usize,
    r: i32,
    vd: i32,
    m: &mut Meter,
) -> Result<Option<Vec<(usize, Vec<(i32, i32, i32)>)>>, Limit> {
    if donor != 3 {
        return Ok(None);
    }
    let cells = (map.nx * map.ny) as usize;
    let all = fields.iter().map(Vec::as_slice).collect::<Vec<_>>();
    let order = [1usize, 0, 2];
    let (i, j, k) = (0, 1, 2);
    let mut copper = [vec![0u8; cells], vec![0u8; cells]];
    let mut obstacles = [
        all[0..3].iter().map(|x| x.to_vec()).collect::<Vec<_>>(),
        all[7..10].iter().map(|x| x.to_vec()).collect::<Vec<_>>(),
    ];
    m.w((8 * cells) as u64)?;
    let mut result = vec![];
    for op in order {
        let n = if op == 0 { 0 } else { 1 };
        let components: [&[u8]; 4] = if op == 0 {
            [all[3], all[4], all[5], all[6]]
        } else if op == 1 {
            [
                all[10 + i * 2],
                all[11 + i * 2],
                all[10 + j * 2],
                all[11 + j * 2],
            ]
        } else {
            for l in 0..2 {
                m.w(cells as u64 * 2)?;
                for (c, (&u, &v)) in copper[l]
                    .iter_mut()
                    .zip(all[10 + 2 * i + l].iter().zip(all[10 + 2 * j + l]))
                {
                    *c |= u | v;
                }
            }
            [all[10 + 2 * k], all[11 + 2 * k], &copper[0], &copper[1]]
        };
        let masks = vec![
            &obstacles[n][0][..],
            &obstacles[n][1],
            &obstacles[n][2],
            components[0],
            components[1],
            components[2],
            components[3],
        ];
        let Some(path) = map.multilayer_search(&masks, masks[0], masks[2], m)? else {
            return Ok(None);
        };
        if op != 2 {
            for e in path.windows(2) {
                let (x, y, h) = e[0];
                let (u, v, l) = e[1];
                if h == l {
                    map.sweep(&mut obstacles[1 - n][h as usize], (x, y), (u, v), r, m)?;
                    map.sweep(&mut obstacles[1 - n][2], (x, y), (u, v), r + vd, m)?;
                    if n == 1 {
                        map.sweep(&mut copper[h as usize], (x, y), (u, v), 2, m)?;
                    }
                } else {
                    for face in 0..2 {
                        map.disk(&mut obstacles[1 - n][face], (x, y), r + vd, m)?;
                        if n == 1 {
                            map.disk(&mut copper[face], (x, y), vd, m)?;
                        }
                    }
                    map.disk(&mut obstacles[1 - n][2], (x, y), r + vd * 2, m)?;
                }
            }
        }
        result.push((n, path));
    }
    Ok(Some(result))
}
