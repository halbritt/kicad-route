//! Collinear overlap queries for one proposal. Existing copper cannot
//! change until the whole batch has passed continuous clearance checks.
use crate::{budget::WorkBudget, geometry, CopperStore, Failure, Point, Track};
use rustc_hash::FxHashMap;

#[derive(PartialEq, Eq, Hash)]
enum Line {
    X(i64),
    Y(i64),
    Sum(i64),
    Difference(i64),
    Other,
}

fn line(t: &Track) -> Line {
    let [x, y] = t.start;
    let [u, v] = t.end;
    if x == u {
        Line::X(x)
    } else if y == v {
        Line::Y(y)
    } else if x.abs_diff(u) == y.abs_diff(v) {
        if (x < u) == (y < v) {
            Line::Difference(x - y)
        } else {
            Line::Sum(x + y)
        }
    } else {
        Line::Other
    }
}

enum Item<'a> {
    Existing(&'a Track),
    New(usize),
}

struct Index<'a> {
    lines: FxHashMap<Line, Vec<Item<'a>>>,
    existing: Option<usize>,
}

pub(super) struct Batch<'a> {
    copper: &'a CopperStore,
    work: &'a WorkBudget,
    tracks: Vec<Track>,
    index: Option<Index<'a>>,
}

impl<'a> Batch<'a> {
    pub(super) fn new(copper: &'a CopperStore, work: &'a WorkBudget, count: usize) -> Self {
        let total = copper
            .input()
            .len()
            .saturating_add(copper.generated_item_count())
            .saturating_add(count);
        // One item and at most one distinct key per track.
        let index = (count >= 32 && total <= work.limits().max_search_entries / 2).then(|| Index {
            lines: FxHashMap::default(),
            existing: None,
        });
        Self {
            copper,
            work,
            tracks: Vec::new(),
            index,
        }
    }

    pub(super) fn push(&mut self, track: Track) {
        if let Some(index) = &mut self.index {
            let n = index.existing.expect("checked before accepting a piece");
            // Clipping may have split one proposed segment into many.
            if n + self.tracks.len() >= self.work.limits().max_search_entries / 2 {
                self.index = None;
            } else {
                index
                    .lines
                    .entry(line(&track))
                    .or_default()
                    .push(Item::New(self.tracks.len()));
            }
        }
        self.tracks.push(track);
    }

    pub(super) fn into_tracks(self) -> Vec<Track> {
        self.tracks
    }

    /// Endpoints on a line are ordered lexicographically, including
    /// vertical lines. Clipping at existing endpoints preserves exact
    /// integer coordinates without projecting or rounding.
    pub(super) fn covered(&mut self, seg: &Track) -> Result<Vec<(Point, Point)>, Failure> {
        let mut intervals = Vec::new();
        let mut visit = |t: &Track| {
            if t.net != seg.net || t.layer != seg.layer || t.width_nm < seg.width_nm {
                return;
            }
            let lo = seg.start.min(seg.end).max(t.start.min(t.end));
            let hi = seg.start.max(seg.end).min(t.start.max(t.end));
            if lo < hi
                && geometry::orientation(seg.start, seg.end, t.start) == 0
                && geometry::orientation(seg.start, seg.end, t.end) == 0
            {
                intervals.push((lo, hi));
            }
        };
        if let Some(index) = &mut self.index {
            if let Some(n) = index.existing {
                self.work.charge_each((n + self.tracks.len()) as u64)?;
            } else {
                let mut n = 0;
                for t in self.copper.tracks() {
                    self.work.charge(1)?;
                    index
                        .lines
                        .entry(line(t))
                        .or_default()
                        .push(Item::Existing(t));
                    n += 1;
                }
                index.existing = Some(n);
            }
            if let Some(items) = index.lines.get(&line(seg)) {
                for item in items {
                    visit(match item {
                        Item::Existing(t) => t,
                        Item::New(i) => &self.tracks[*i],
                    });
                }
            }
        } else {
            for t in self.copper.tracks().chain(&self.tracks) {
                self.work.charge(1)?;
                visit(t);
            }
        }
        Ok(intervals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Limits;

    #[test]
    fn indexed_overlap_preserves_order_and_partial_work_when_pieces_multiply() {
        let make = |i: i64| {
            let [dx, dy] = [[1, 0], [0, 1], [1, 1], [1, -1], [2, 1], [1, 2]][i as usize % 6];
            let at = |n: i64| [dx * n - 12, dy * n + 1];
            let (start, end) = (at(i % 7 - 4), at(8 - i % 5));
            let (start, end) = if i % 4 < 2 {
                (start, end)
            } else {
                (end, start)
            };
            Track {
                id: format!("track-{i}"),
                net: if i % 11 == 0 { 2 } else { 1 },
                layer: if i % 13 == 0 { "B.Cu" } else { "F.Cu" }.into(),
                start,
                end,
                width_nm: if i % 7 == 0 { 1 } else { 2 },
                locked: false,
            }
        };
        let board = CopperStore::new_multilayer(
            (0..12).map(make).collect(),
            vec![],
            vec!["F.Cu".into(), "B.Cu".into()],
            Default::default(),
            &"a".repeat(64),
            12,
        );
        // The first limit disables the index at construction. The second
        // fits the proposal until clipping adds more than 32 pieces.
        for max_search_entries in [87, 88, 1024] {
            for max_work in (0..230).chain([525, 892, 1409, 2000, 3000, 5000, 10000]) {
                let limits = Limits {
                    max_search_entries,
                    max_work,
                    ..Limits::default()
                };
                let a = WorkBudget::new(limits);
                let b = WorkBudget::new(limits);
                let mut indexed = Batch::new(&board, &a, 32);
                let mut scalar = Batch::new(&board, &b, 1);
                assert_eq!(indexed.index.is_some(), max_search_entries >= 88);
                for i in 12..92 {
                    let t = make(i);
                    let got = indexed.covered(&t).map_err(|e| e.status);
                    let want = scalar.covered(&t).map_err(|e| e.status);
                    assert_eq!(got, want);
                    assert_eq!(a.used(), b.used());
                    if got.is_err() {
                        break;
                    }
                    indexed.push(t.clone());
                    scalar.push(t);
                    if i == 44 {
                        assert_eq!(indexed.index.is_some(), max_search_entries > 88);
                    }
                }
            }
        }
    }
}
