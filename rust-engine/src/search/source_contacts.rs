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
}

pub(super) struct SourceContacts<'a> {
    source: &'a [Copper<'a>],
    stackup: &'a [String],
    work: &'a WorkBudget,
    items: Vec<Entry>,
    indexed: bool,
}
impl<'a> SourceContacts<'a> {
    pub fn new(source: &'a [Copper<'a>], stackup: &'a [String], work: &'a WorkBudget) -> Self {
        Self {
            source,
            stackup,
            work,
            items: Vec::new(),
            indexed: (8..=work.limits.max_search_entries).contains(&source.len()),
        }
    }
    fn entry(&mut self, i: usize) -> &Entry {
        if self.items.len() == i {
            self.items.push(Entry::new(self.source[i], self.stackup));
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
        for (i, &s) in self.source.iter().enumerate() {
            self.work.charge(s.primitive_count())?;
            let entry = self.entry(i);
            if entry.mask & (1 << layer) != 0
                && entry.meets(t.start, r)
                && s.route_contact_on_layer(t, mode)
            {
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
