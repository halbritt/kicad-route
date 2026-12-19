//! Repeated start-point probes of an immutable source component.
use super::*;

struct Entry {
    mask: u32,
    lo: Point,
    hi: Point,
}
impl Entry {
    fn new(c: Copper<'_>, stackup: &[String]) -> Self {
        use crate::model::Shape;
        let (lo, hi) = match c {
            Copper::Pad(p)
                if !matches!(p.shape, Shape::ConvexPolygon { .. } | Shape::Union { .. }) =>
            {
                c.copper_bounds()
            }
            Copper::Track(_) | Copper::Via(_) => c.copper_bounds(),
            // Keep unbounded vertex arrays on the original path.
            _ => ([i64::MIN; 2], [i64::MAX; 2]),
        };
        Entry {
            mask: c.layer_mask(stackup),
            lo,
            hi,
        }
    }
    fn meets(&self, p: Point, r: i64) -> bool {
        (0..2).all(|i| p[i] + r >= self.lo[i] && p[i] - r <= self.hi[i])
    }
    fn track(&self, s: Copper<'_>, t: &Track, layer: usize, r: i64, mode: PadContact) -> bool {
        self.mask & (1 << layer) != 0 && self.meets(t.start, r) && s.route_contact_on_layer(t, mode)
    }
}

// Index the prefix already visited by a scalar scan. Inflate each box
// by the largest supported probe radius so a lookup needs just the tile
// containing the probe center. Larger probes keep the original scan.
const TILE_SHIFT: u32 = 22;
const HALO: i64 = 1 << (TILE_SHIFT - 3);
fn tile(p: Point) -> Point {
    p.map(|v| v >> TILE_SHIFT)
}
#[derive(Default)]
struct Grid {
    indexed: usize,
    bins: FxHashMap<Point, Vec<usize>>,
    wide: Vec<usize>,
}
impl Grid {
    fn insert(&mut self, i: usize, entry: &Entry) {
        self.indexed += 1;
        let lo = tile(entry.lo.map(|v| v.saturating_sub(HALO)));
        let hi = tile(entry.hi.map(|v| v.saturating_add(HALO)));
        // Bound fanout to four tiles. Long traces and unbounded shapes
        // stay in a separate list merged with the tile in input order.
        if hi[0] - lo[0] > 1 || hi[1] - lo[1] > 1 {
            self.wide.push(i);
        } else {
            for x in lo[0]..=hi[0] {
                for y in lo[1]..=hi[1] {
                    self.bins.entry([x, y]).or_default().push(i);
                }
            }
        }
    }
    fn candidates(&self, p: Point) -> impl Iterator<Item = usize> + '_ {
        let mut bin = self
            .bins
            .get(&tile(p))
            .into_iter()
            .flatten()
            .copied()
            .peekable();
        let mut wide = self.wide.iter().copied().peekable();
        std::iter::from_fn(move || match (bin.peek(), wide.peek()) {
            (Some(a), Some(b)) if b < a => wide.next(),
            (Some(_), _) => bin.next(),
            _ => wide.next(),
        })
    }
}

pub(super) struct SourceContacts<'a> {
    source: &'a [Copper<'a>],
    stackup: &'a [String],
    work: &'a WorkBudget,
    items: Vec<Entry>,
    indexed: bool,
    grid: Option<Grid>,
}
impl<'a> SourceContacts<'a> {
    pub fn new(source: &'a [Copper<'a>], stackup: &'a [String], work: &'a WorkBudget) -> Self {
        Self {
            source,
            stackup,
            work,
            items: Vec::new(),
            indexed: (8..=work.limits().max_search_entries).contains(&source.len()),
            // One entry, at most four tile keys and four indices per item.
            grid: (48..=work.limits().max_search_entries / 9)
                .contains(&source.len())
                .then(Grid::default),
        }
    }
    fn entry(&mut self, i: usize) -> &Entry {
        if self.items.len() == i {
            let item = Entry::new(self.source[i], self.stackup);
            if let Some(grid) = self.grid.as_mut() {
                // Stop at the first compound pad. Its multi-unit charge
                // must stay indivisible at a work or control boundary.
                if grid.indexed == i && self.source[i].primitive_count() == 1 {
                    grid.insert(i, &item);
                }
            }
            self.items.push(item);
        }
        &self.items[i]
    }
    pub fn track(&mut self, t: &Track, layer: usize, mode: PadContact) -> Result<bool, Failure> {
        debug_assert_eq!(t.start, t.end);
        debug_assert_eq!(self.stackup[layer], t.layer);
        if !self.indexed {
            for &s in self.source {
                if s.route_contact(t, self.stackup, self.work, mode)? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let r = (t.width_nm + 1) / 2;
        let mut start = 0;
        if let Some(grid) = self.grid.as_ref().filter(|_| r <= HALO) {
            for i in grid.candidates(t.start) {
                self.work.charge_each((i + 1 - start) as u64)?;
                start = i + 1;
                if self.items[i].track(self.source[i], t, layer, r, mode) {
                    return Ok(true);
                }
            }
            self.work.charge_each((grid.indexed - start) as u64)?;
            start = grid.indexed;
        }
        for (i, &s) in self.source.iter().enumerate().skip(start) {
            self.work.charge(s.primitive_count())?;
            if self.entry(i).track(s, t, layer, r, mode) {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub fn via(&mut self, v: &Via, layer: usize) -> Result<bool, Failure> {
        let span = Copper::Via(v).layer_mask(self.stackup);
        let r = (v.diameter_nm + 1) / 2;
        for (i, &s) in self.source.iter().enumerate() {
            let (mask, near) = if self.indexed {
                let e = self.entry(i);
                (e.mask, e.meets(v.at, r))
            } else {
                (s.layer_mask(self.stackup), true)
            };
            if mask & (1 << layer) != 0 {
                self.work.charge(s.primitive_count())?;
                if near && mask & span != 0 && s.via_contact(v) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}
