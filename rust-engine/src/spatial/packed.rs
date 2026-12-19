//! Compact static leaf envelopes. The exact predicates still see their
//! original i64 coordinates and run in the same order as the scalar scan.
use super::{CopperAabb, LeafEntry, STATIC_LEAF_CAP};
use std::arch::x86_64::*;

const _: () = assert!(STATIC_LEAF_CAP <= u32::BITS as usize);

#[derive(Debug)]
pub(super) struct Columns {
    data: Vec<i32>,
    stride: usize,
}

impl Columns {
    pub(super) fn new(entries: &[LeafEntry]) -> Option<Self> {
        if entries.len() < 8 || !is_x86_feature_detected!("avx2") {
            return None;
        }
        let stride = entries.len();
        // Pad the last column for a full last load. Earlier columns may
        // read the start of the next one. Inactive lanes are always masked.
        let mut data = Vec::with_capacity(4 * stride + 7);
        for axis in 0..2 {
            for e in entries {
                data.push(i32::try_from(e.copper.min[axis]).ok()?);
            }
        }
        for axis in 0..2 {
            for e in entries {
                data.push(i32::try_from(e.copper.max[axis]).ok()?);
            }
        }
        data.resize(4 * stride + 7, 0);
        Some(Self { data, stride })
    }

    #[inline]
    pub(super) fn matches(&self, start: usize, count: usize, q: CopperAabb) -> (u32, usize) {
        // Preserve the first min-x stop position even for off-board queries.
        if q.max[0] < i64::from(i32::MIN) {
            return (0, 1);
        }
        let clamp = |x: i64| x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let valid = q.min[0] <= i64::from(i32::MAX)
            && q.min[1] <= i64::from(i32::MAX)
            && q.max[1] >= i64::from(i32::MIN);
        assert!(count <= STATIC_LEAF_CAP && start <= self.stride && count <= self.stride - start);
        // SAFETY: construction requires AVX2. The checked span and seven
        // trailing elements cover all four unaligned vector loads.
        let (hits, scanned) =
            unsafe { self.scan(start, count, q.min.map(clamp), q.max.map(clamp)) };
        (if valid { hits } else { 0 }, scanned)
    }

    #[target_feature(enable = "avx2")]
    unsafe fn scan(&self, start: usize, count: usize, lo: [i32; 2], hi: [i32; 2]) -> (u32, usize) {
        let xmin = _mm256_set1_epi32(lo[0]);
        let ymin = _mm256_set1_epi32(lo[1]);
        let xmax = _mm256_set1_epi32(hi[0]);
        let ymax = _mm256_set1_epi32(hi[1]);
        let bits = |v| _mm256_movemask_ps(_mm256_castsi256_ps(v)) as u32;
        let mut hits = 0u32;
        let mut scanned = count;
        for offset in (0..count).step_by(8) {
            let load = |column: usize| {
                let pos = column * self.stride + start + offset;
                _mm256_loadu_si256(self.data.as_ptr().add(pos).cast())
            };
            let beyond = _mm256_cmpgt_epi32(load(0), xmax);
            let excluded = _mm256_or_si256(
                _mm256_or_si256(beyond, _mm256_cmpgt_epi32(load(1), ymax)),
                _mm256_or_si256(
                    _mm256_cmpgt_epi32(xmin, load(2)),
                    _mm256_cmpgt_epi32(ymin, load(3)),
                ),
            );
            hits |= (!bits(excluded) & 0xff) << offset;
            let stop = bits(beyond);
            if stop != 0 {
                // The scalar loop charges the first entry past the right edge.
                scanned = count.min(offset + stop.trailing_zeros() as usize + 1);
                break;
            }
        }
        (hits & (u32::MAX >> (32 - scanned)), scanned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_masks_match_scalar_visited_prefix_including_wide_queries() {
        let entries: Vec<_> = (0..67)
            .map(|i| LeafEntry {
                ordinal: i as u32,
                net: 1,
                copper: CopperAabb {
                    min: [i, i % 11],
                    max: [i + 4, i % 11 + 1],
                },
            })
            .collect();
        let Some(columns) = Columns::new(&entries) else {
            return;
        };
        for count in 1..=STATIC_LEAF_CAP {
            for start in [0, 7, entries.len() - count] {
                for right in (-4..74).chain([i64::MIN + 10, i64::MAX]) {
                    for top in [i64::MIN + 10, 0, 4, 12, i64::MAX] {
                        let q = CopperAabb {
                            min: [right - 10, top - 3],
                            max: [right, top],
                        };
                        let mut expected = (0, 0);
                        for (i, e) in entries[start..start + count].iter().enumerate() {
                            expected.1 += 1;
                            if e.copper.min[0] > right {
                                break;
                            }
                            expected.0 |= u32::from(e.copper.overlaps(q)) << i;
                        }
                        assert_eq!(columns.matches(start, count, q), expected);
                    }
                }
            }
        }
    }
}
