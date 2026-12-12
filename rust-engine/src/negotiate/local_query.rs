//! Experimental per-cell filter over the ordinary, metered candidate stream.
//! A missed or reordered candidate is a hard failure in verification mode.
//! An oversized index or query falls back to the unfiltered broad stream.
use super::{BTreeMap, CopperAabb};

const MAX_REFERENCES: usize = 32_768;
const MAX_QUERY_CELLS: usize = 2048;
pub(super) const VIAS: usize = usize::MAX;

type Cell = (usize, i64, i64);

pub(super) struct Grid {
    pitch: i64,
    cells: BTreeMap<Cell, Vec<usize>>,
    remaining: usize,
    verify: bool,
}

fn range(bounds: CopperAabb, pitch: i64, cap: usize) -> Option<impl Iterator<Item = (i64, i64)>> {
    let [x0, y0] = bounds.min.map(|n| n.div_euclid(pitch));
    let [x1, y1] = bounds.max.map(|n| n.div_euclid(pitch));
    let width = x1.abs_diff(x0).checked_add(1)?;
    let height = y1.abs_diff(y0).checked_add(1)?;
    if width.checked_mul(height)? > cap as u64 {
        return None;
    }
    Some((x0..=x1).flat_map(move |x| (y0..=y1).map(move |y| (x, y))))
}

impl Grid {
    fn new(pitch: i64, verify: bool) -> Self {
        Self {
            pitch: pitch.max(1),
            cells: BTreeMap::new(),
            remaining: MAX_REFERENCES,
            verify,
        }
    }

    #[cfg(feature = "blocker-experiment")]
    pub(super) fn build<T, U, V, W>(
        pitch: i64,
        tracks: &[Vec<(CopperAabb, T, U)>],
        vias: &[(CopperAabb, V, W)],
    ) -> Option<Self> {
        let verify = match std::env::var("KICAD_ROUTE_LOCAL_BLOCKERS").as_deref() {
            Ok("verify") => true,
            Ok("1") => false,
            _ => return None,
        };
        let mut grid = Self::new(pitch, verify);
        for (layer, rows) in tracks.iter().enumerate() {
            grid.insert(layer, rows)?;
        }
        grid.insert(VIAS, vias)?;
        Some(grid)
    }

    fn insert<T, U>(&mut self, layer: usize, rows: &[(CopperAabb, T, U)]) -> Option<()> {
        for (i, (bounds, ..)) in rows.iter().enumerate() {
            for (x, y) in range(*bounds, self.pitch, self.remaining)? {
                self.cells.entry((layer, x, y)).or_default().push(i);
                self.remaining -= 1;
            }
        }
        Some(())
    }

    fn ordinals<T, U>(
        &self,
        layer: usize,
        query: CopperAabb,
        rows: &[(CopperAabb, T, U)],
    ) -> Option<Vec<usize>> {
        let mut hits = Vec::new();
        for (x, y) in range(query, self.pitch, MAX_QUERY_CELLS)? {
            if let Some(ids) = self.cells.get(&(layer, x, y)) {
                hits.extend_from_slice(ids);
            }
        }
        hits.sort_unstable();
        hits.dedup();
        hits.retain(|&i| rows[i].0.overlaps(query));
        if self.verify {
            let expected = rows
                .iter()
                .enumerate()
                .filter_map(|(i, row)| row.0.overlaps(query).then_some(i));
            assert!(
                expected.eq(hits.iter().copied()),
                "local blocker candidates diverged"
            );
        }
        Some(hits)
    }
}

pub(super) fn candidates<'a, T, U>(
    grid: Option<&Grid>,
    layer: usize,
    query: CopperAabb,
    rows: &'a [(CopperAabb, T, U)],
) -> impl Iterator<Item = &'a (CopperAabb, T, U)> {
    let ids = grid.and_then(|g| g.ordinals(layer, query, rows));
    (0..ids.as_ref().map_or(rows.len(), Vec::len))
        .map(move |i| &rows[ids.as_ref().map_or(i, |v| v[i])])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spatial::SweptAabb;

    #[test]
    fn random_signed_sweeps_preserve_every_candidate_and_ordinal() {
        let mut state = 0x31f131821812f431u64;
        let mut draw = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 32) as i64
        };
        let mut sweep = || {
            let a = [draw() % 2001 - 1000, draw() % 2001 - 1000];
            let b = [a[0] + draw() % 401 - 200, a[1] + draw() % 401 - 200];
            SweptAabb::swept(a, b, draw() % 61 + 1, draw() % 41)
                .clamp_i64()
                .unwrap()
        };
        for pitch in [51, 83, 200] {
            let mut grid = Grid::new(pitch, true);
            let rows: Vec<_> = (0..256).map(|id| (sweep(), id, ())).collect();
            grid.insert(0, &rows).unwrap();
            grid.insert(VIAS, &rows).unwrap();
            for _ in 0..1000 {
                let area = sweep();
                for layer in [0, VIAS] {
                    let hits = candidates(Some(&grid), layer, area, &rows);
                    assert!(hits.eq(rows.iter().filter(|row| row.0.overlaps(area))));
                }
            }
        }
    }

    #[test]
    fn tangencies_and_large_queries_keep_the_broad_oracle() {
        let zero = CopperAabb {
            min: [0, 0],
            max: [10, 10],
        };
        let large = CopperAabb {
            min: [i64::MIN; 2],
            max: [i64::MAX; 2],
        };
        let mut grid = Grid::new(1, true);
        let rows = [(zero, 1, ()), (zero, 2, ())];
        grid.insert(1, &rows).unwrap();
        for query in [
            large,
            CopperAabb {
                min: [-1, -1],
                max: [0, 0],
            },
        ] {
            assert!(candidates(Some(&grid), 1, query, &rows).eq(rows.iter()));
        }
        assert!(grid.insert(2, &[(large, 1, ())]).is_none());
        assert!(candidates(None, 2, zero, &rows).eq(rows.iter()));
    }
}
