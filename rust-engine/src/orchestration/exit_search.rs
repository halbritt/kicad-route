//! Route across connected horizontal spans on two copper faces, including layer changes through legal via sites.

use super::neck_search::{Limit, Meter};
use std::{cmp::Reverse, collections::BinaryHeap};

#[derive(Clone, Copy)]
struct Span {
    left: i32,
    right: i32,
    row: i32,
    face: i32,
    flags: u8,
    score: i32,
    at: i32,
    parent: usize,
    leave: i32,
}
pub(super) type Node = (i32, i32, i32);

/// Search connected horizontal spans. Bits specify legal, preferred, source and target cells.
pub(super) fn path(
    width: i32,
    height: i32,
    field: &[u8],
    weight: i32,
    max_span: i32,
    penalty: i32,
    m: &mut Meter,
) -> Result<Option<Vec<Node>>, Limit> {
    let count = (width * height) as usize;
    if width < 1 || height < 1 || field.len() != count * 3 {
        return Ok(None);
    }
    m.w(8 * count as u64)?;
    let mut index = vec![usize::MAX; 2 * count];
    let mut spans = Vec::<Span>::new();
    let mut bounds = [width, height, -1, -1];
    let idx = |x: i32, y: i32, f: i32| ((f * height + y) * width + x) as usize;
    for face in 0..2 {
        for row in 0..height {
            let mut x = 0;
            while x < width {
                let left = x;
                let flags = field[idx(x, row, face)];
                x += 1;
                m.w(1)?;
                if flags & 1 == 0 {
                    continue;
                }
                while x < width && x - left < max_span && field[idx(x, row, face)] == flags {
                    x += 1;
                    m.w(1)?
                }
                let s = Span {
                    left,
                    right: x - 1,
                    row,
                    face,
                    flags,
                    score: i32::MAX,
                    at: -1,
                    parent: usize::MAX,
                    leave: -1,
                };
                let id = spans.len();
                index[idx(left, row, face)..=idx(x - 1, row, face)].fill(id);
                m.w((x - left + 8) as u64)?;
                spans.push(s);
                if flags & 8 != 0 {
                    bounds = [
                        bounds[0].min(left),
                        bounds[1].min(row),
                        bounds[2].max(x - 1),
                        bounds[3].max(row),
                    ]
                }
            }
        }
    }
    if bounds[2] < 0 {
        return Ok(None);
    }
    let heuristic = |x: i32, y: i32| {
        weight
            * 10
            * (bounds[0] - x)
                .max(x - bounds[2])
                .max(bounds[1] - y)
                .max(y - bounds[3])
                .max(0)
    };
    let mut pq = BinaryHeap::new();
    for (i, s) in spans.iter_mut().enumerate() {
        m.w(1)?;
        if s.flags & 4 != 0 {
            s.at = (s.left + s.right) / 2;
            s.parent = i;
            s.score = 0;
            pq.push(Reverse((heuristic(s.at, s.row), i)));
            m.w(16)?
        }
    }
    while let Some(Reverse((prio, i))) = pq.pop() {
        m.w(16)?;
        let u = spans[i];
        if prio != u.score + heuristic(u.at, u.row) {
            continue;
        }
        m.state()?;
        if u.flags & 8 != 0 {
            let mut raw = Vec::new();
            let mut j = i;
            let mut x = u.at;
            loop {
                let s = spans[j];
                raw.push((x, s.row, s.face));
                raw.push((s.at, s.row, s.face));
                if s.parent == j {
                    break;
                }
                j = s.parent;
                x = s.leave
            }
            raw.reverse();
            raw.dedup();
            let mut result = Vec::new();
            let mut last = None;
            for e in raw.windows(2) {
                let (a, b) = (e[0], e[1]);
                let dir = (
                    (b.0 - a.0).signum(),
                    (b.1 - a.1).signum(),
                    (b.2 - a.2).signum(),
                );
                if last != Some(dir) {
                    result.push(a);
                    last = Some(dir)
                }
            }
            result.push(*raw.last().unwrap());
            return Ok(Some(result));
        }
        let relax = |k: usize,
                     from: i32,
                     to: i32,
                     cost: i32,
                     via_soft: bool,
                     spans: &mut Vec<Span>,
                     pq: &mut BinaryHeap<Reverse<(i32, usize)>>,
                     m: &mut Meter|
         -> Result<(), Limit> {
            m.w(7)?;
            if k == usize::MAX || k == i {
                return Ok(());
            }
            let v = &mut spans[k];
            let mut cost =
                u.score + cost + (if u.flags & 2 == 0 { 60 } else { 10 }) * (from - u.at).abs();
            if v.flags & 2 == 0 {
                cost += 50;
                if u.flags & 2 != 0 {
                    cost += penalty
                }
            }
            if via_soft {
                cost += penalty + 100
            }
            if cost < v.score {
                v.score = cost;
                v.at = to;
                v.parent = i;
                v.leave = from;
                pq.push(Reverse((cost + heuristic(to, v.row), k)));
                m.w(16)?
            }
            Ok(())
        };
        for x in [u.left - 1, u.right + 1] {
            if x >= 0 && x < width {
                relax(
                    index[idx(x, u.row, u.face)],
                    x.clamp(u.left, u.right),
                    x,
                    10,
                    false,
                    &mut spans,
                    &mut pq,
                    m,
                )?
            }
        }
        for y in [u.row - 1, u.row + 1] {
            if y < 0 || y >= height {
                continue;
            }
            let mut x = (u.left - 1).max(0);
            while x <= (u.right + 1).min(width - 1) {
                let k = index[idx(x, y, u.face)];
                m.w(2)?;
                if k == usize::MAX {
                    x += 1;
                    continue;
                }
                let v = spans[k];
                let lo = u.left.max(v.left);
                let hi = u.right.min(v.right);
                let from = if lo <= hi {
                    u.at.clamp(lo, hi)
                } else {
                    x.clamp(u.left, u.right)
                };
                let to = from.clamp(v.left, v.right);
                relax(
                    k,
                    from,
                    to,
                    if from == to { 10 } else { 14 },
                    false,
                    &mut spans,
                    &mut pq,
                    m,
                )?;
                x = v.right + 1;
            }
        }
        let mut x = u.left;
        while x <= u.right {
            let k = index[idx(x, u.row, 1 - u.face)];
            let via = field[idx(x, u.row, 2)];
            m.w(2)?;
            if k == usize::MAX || via & 1 == 0 {
                x += 1;
                continue;
            }
            let l = x;
            let r = spans[k].right.min(u.right);
            while x <= r && field[idx(x, u.row, 2)] == via {
                x += 1;
                m.w(1)?
            }
            let at = u.at.clamp(l, x - 1);
            relax(k, at, at, 140, via & 2 == 0, &mut spans, &mut pq, m)?;
        }
    }
    Ok(None)
}
