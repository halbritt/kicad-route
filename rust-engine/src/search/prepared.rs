//! Precompute the existing component heuristic for small, repeatedly visited
//! target sets. Layers reaching the same subset share a row of contact boxes.
//! A missing plan or an out-of-range query uses the general estimate.
use super::{Copper, Point, TargetBounds, TargetQuadrantSummary};
use crate::{budget::WorkBudget, model::Failure};

const LIMIT: i64 = 1 << 28;
const TARGETS: usize = u16::BITS as usize;
const ROWS: usize = 5; // via-only plus four distinct direct-contact sets

#[derive(Clone, Copy)]
struct Envelope {
    lo: [i32; 2],
    hi: [i32; 2],
    diagonal: i32,
    cost: u32,
}

impl Envelope {
    fn new(lo: Point, hi: Point, (radius, diagonal): (i64, i64), cost: u32) -> Self {
        Self {
            lo: lo.map(|v| (v - radius) as i32),
            hi: hi.map(|v| (v + radius) as i32),
            diagonal: diagonal as i32,
            cost,
        }
    }
}

struct Target {
    layers: u32,
    direct: Envelope,
    via: Envelope,
}

fn fits(p: Point) -> bool {
    p[0].unsigned_abs().max(p[1].unsigned_abs()) <= LIMIT as u64
}

fn contacts(
    targets: &[TargetBounds<'_>],
    widths: &[Option<i64>; 32],
    max_width: i64,
    grid: i64,
    via: u32,
    restrict_smd: bool,
) -> Option<Vec<Target>> {
    if !(1..=TARGETS).contains(&targets.len()) || !(1..=LIMIT).contains(&max_width) {
        return None;
    }
    let width = *widths.iter().flatten().next()?;
    if !(1..=max_width).contains(&width) || widths.iter().flatten().any(|&w| w != width) {
        return None;
    }
    // A larger contact radius can save at most ceil(delta / grid) steps
    // on either axis. The circle's diagonal support increases by at most
    // 2*delta. Only skip the via alternative on a direct layer when its
    // cost covers both savings, even for the largest possible radius.
    let max_radius = (max_width as u64).div_ceil(2);
    if u64::from(via) < 2 * max_radius.div_ceil(grid as u64) {
        return None;
    }
    let enabled = widths
        .iter()
        .enumerate()
        .fold(0, |mask, (l, w)| mask | (u32::from(w.is_some()) << l));
    let mut out = Vec::with_capacity(targets.len());
    for t in targets {
        if !fits(t.lo) || !fits(t.hi) {
            return None;
        }
        let layers = t.mask & enabled;
        let direct = t.box_margins(width)?;
        // On a restricted SMD target, every legal arrival track is the
        // same width. Without such a layer the original uses max_width.
        let crossing = if width == max_width
            || (restrict_smd
                && layers != 0
                && matches!(t.copper, Copper::Pad(pad) if pad.drill.is_none()))
        {
            direct
        } else {
            t.box_margins(max_width)?
        };
        out.push(Target {
            layers,
            direct: Envelope::new(t.lo, t.hi, direct, 0),
            via: Envelope::new(t.lo, t.hi, crossing, via),
        });
    }
    Some(out)
}

fn quadrants(q: &TargetQuadrantSummary, via: u32) -> Option<Vec<Target>> {
    if !(1..=TARGETS).contains(&q.boxes.len()) {
        return None;
    }
    let mut out = Vec::with_capacity(q.boxes.len());
    for &(layer, lo, hi) in &q.boxes {
        if !fits(lo) || !fits(hi) {
            return None;
        }
        let direct = Envelope::new(lo, hi, (0, 0), 0);
        out.push(Target {
            layers: u32::from(q.layer_has_track[layer]) << layer,
            direct,
            via: Envelope {
                cost: via,
                ..direct
            },
        });
    }
    Some(out)
}

struct Grid {
    bias: i32,
    multiplier: u64,
    shift: u32,
}

impl Grid {
    fn new(grid: i64) -> Self {
        // With h=floor(log2(grid-1)), grid is in (2^h, 2^(h+1)].
        // The rounded-up reciprocal fits u32. For numerators below 2^31
        // its positive error is < 2^(-h-1) <= 1/grid, so truncation gives
        // the exact integer quotient, even on a grid line.
        let shift = 32 + ((grid - 1) as u64).ilog2();
        Self {
            bias: grid as i32 - 1,
            multiplier: (1u64 << shift).div_ceil(grid as u64),
            shift,
        }
    }

    #[inline(always)]
    fn ceil(&self, gap: i32) -> u32 {
        let numerator = (gap.max(0) + self.bias) as u64;
        ((numerator * self.multiplier) >> self.shift) as u32
    }

    #[inline(always)]
    fn distance(&self, t: &Envelope, [x, y]: [i32; 2]) -> u32 {
        // Let L=LIMIT and R be the contact radius (<= L/2). Signed gaps
        // are in [-L-R, 2L-R]. For a circle of radius r <= L the extra
        // term is 2*(r+R) minus its diagonal support, otherwise zero.
        // Thus dx+dy+extra <= 6L, and even with the bias it is < 2^31.
        // Grid >= 2 leaves room for the via cost (<= L) in u32.
        let dx = (t.lo[0] - x).max(x - t.hi[0]);
        let dy = (t.lo[1] - y).max(y - t.hi[1]);
        let axes = self.ceil(dx) + self.ceil(dy);
        axes.max(self.ceil(dx + dy + t.diagonal)) + t.cost
    }
}

pub(super) struct Prepared {
    data: Vec<Envelope>,
    offsets: [u8; 32],
    count: usize,
    summary: bool,
    grid: Grid,
}

impl Prepared {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        max_entries: usize,
        bounds: &[TargetBounds<'_>],
        summary: Option<&TargetQuadrantSummary>,
        widths: &[Option<i64>; 32],
        max_width: i64,
        grid: i64,
        step: u64,
        via: u64,
        restrict_smd: bool,
    ) -> Option<Self> {
        if step != 1 || !(2..=LIMIT).contains(&grid) || via > LIMIT as u64 {
            return None;
        }
        // Bound both temporary target descriptors and the expanded rows
        // before allocating. A smaller storage limit uses the ordinary path.
        let count = summary.map_or(bounds.len(), |q| q.boxes.len());
        if count > max_entries / (ROWS + 1) {
            return None;
        }
        let targets = match summary {
            Some(q) => quadrants(q, via as u32)?,
            None => contacts(bounds, widths, max_width, grid, via as u32, restrict_smd)?,
        };
        debug_assert_eq!(targets.len(), count);
        let mut offsets = [0; 32];
        let mut subsets = [0u16; ROWS];
        let mut used = 1;
        let mut layers = targets.iter().fold(0, |mask, t| mask | t.layers);
        while layers != 0 {
            let l = layers.trailing_zeros() as usize;
            layers &= layers - 1;
            let mut subset = 0;
            for (i, t) in targets.iter().enumerate() {
                if t.layers & (1 << l) != 0 {
                    subset |= 1u16 << i;
                }
            }
            let row = match subsets[..used].iter().position(|&s| s == subset) {
                Some(row) => row,
                None => {
                    *subsets.get_mut(used)? = subset;
                    used += 1;
                    used - 1
                }
            };
            offsets[l] = (row * count) as u8;
        }
        let mut data = Vec::with_capacity(count * used);
        for &mask in &subsets[..used] {
            for (i, t) in targets.iter().enumerate() {
                data.push(if mask & (1 << i) != 0 {
                    t.direct
                } else {
                    t.via
                });
            }
        }
        Some(Self {
            data,
            offsets,
            count,
            summary: summary.is_some(),
            grid: Grid::new(grid),
        })
    }

    #[inline(always)]
    pub(super) fn estimate(
        &self,
        p: Point,
        layer: usize,
        work: &WorkBudget,
    ) -> Option<Result<u64, Failure>> {
        if !fits(p) {
            return None;
        }
        // Preserve a single summary charge versus per-item charges, including
        // the work actually consumed at a cancellation or budget boundary.
        let charged = if self.summary {
            work.charge(self.count as u64)
        } else {
            work.charge_each(self.count as u64)
        };
        Some(charged.map(|()| {
            let start = usize::from(self.offsets[layer]);
            let row = &self.data[start..start + self.count];
            let point = p.map(|v| v as i32);
            u64::from(
                row.iter()
                    .map(|t| self.grid.distance(t, point))
                    .min()
                    .unwrap(),
            )
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Limits;

    #[test]
    fn reciprocal_preserves_exact_grid_boundaries() {
        for d in [2, 3, 7, 8, 9, 250_000, LIMIT - 1, LIMIT] {
            let grid = Grid::new(d);
            for multiple in [0, 1, 2, 6 * LIMIT / d] {
                for delta in -1..=1 {
                    let x = multiple * d + delta;
                    assert_eq!(i64::from(grid.ceil(x as i32)), (x.max(0) + d - 1) / d);
                }
            }
        }
    }

    #[test]
    fn quadrant_rows_use_one_charge_and_keep_disabled_faces_distinct() {
        let mut q = TargetQuadrantSummary {
            layer_has_track: vec![true, false, true, true, true, true],
            boxes: vec![
                (0, [-LIMIT, -5], [-11, 10]),
                (1, [1, 1], [9, 13]),
                (2, [4, 7], [LIMIT, 8]),
            ],
        };
        let build = |q: &TargetQuadrantSummary| {
            Prepared::new(100, &[], Some(q), &[None; 32], 4, 3, 1, 25, false)
        };
        let plan = build(&q).unwrap();
        assert!(Prepared::new(17, &[], Some(&q), &[None; 32], 4, 3, 1, 25, false).is_none());
        for layer in 0..4 {
            for p in [[0, 0], [5, 7], [14, -10], [-LIMIT, LIMIT]] {
                for max_work in 0..=3 {
                    let budget = || {
                        WorkBudget::new(Limits {
                            max_work,
                            ..Limits::default()
                        })
                    };
                    let old = budget();
                    let new = budget();
                    let want = q.estimate(p, layer, 1, 25, 3, &old).map_err(|e| e.status);
                    let got = plan.estimate(p, layer, &new).unwrap().map_err(|e| e.status);
                    assert_eq!((got, new.used()), (want, old.used()));
                }
            }
        }
        let work = WorkBudget::new(Limits::default());
        assert!(plan.estimate([LIMIT + 1, 0], 1, &work).is_none());
        assert_eq!(work.used(), 0);
        q.boxes.extend((3..6).map(|l| (l, [1, 1], [2, 2])));
        assert!(build(&q).is_none());
    }
}
