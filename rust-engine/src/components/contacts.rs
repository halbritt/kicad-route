//! Ordered broad phase for copper connectivity. The caller always checks
//! exact overlaps and applies the native copper contact predicate.
use super::{Failure, WorkBudget};
use crate::spatial::CopperAabb;

pub(super) struct Properties {
    pub layers: u32,
    pub bounds: CopperAabb,
    pub parts: u64,
}

pub(super) struct Contacts {
    count: usize,
    bins: Option<Bins>,
    #[cfg(feature = "cuda")]
    device: Option<DeviceContacts>,
}

impl Contacts {
    pub fn build(props: &[Properties], work: &WorkBudget, geometric_only: bool) -> Self {
        let count = props.len();
        // A partially affordable traversal can still visit thousands
        // of rows. Binning is linear and pays for itself after a few
        // dozen. Only submit a full device job if the full scan fits.
        let prepare = geometric_only
            && (32..=32_768).contains(&count)
            && work.remaining() >= count.min(64) as u64 * count as u64;
        #[cfg(feature = "cuda")]
        let device = (prepare && work.remaining() >= (count as u64).pow(2))
            .then(|| DeviceContacts::build(props, work))
            .flatten();
        #[cfg(feature = "cuda")]
        let prepare = prepare && device.is_none();
        Self {
            count,
            bins: if prepare {
                Bins::build(props, work)
            } else {
                None
            },
            #[cfg(feature = "cuda")]
            device,
        }
    }

    /// Live storage shared with the row being visited, in 64-bit entries.
    pub fn stored_entries(&self) -> usize {
        #[cfg(feature = "cuda")]
        if let Some(device) = &self.device {
            // Device scratch has already been released. Each saved row is 32 shorts.
            return 8 * device.0.len();
        }
        self.bins
            .as_ref()
            .map_or(0, |b| b.data.len() + 4 * b.offsets.len())
    }

    pub fn visit(
        &self,
        i: usize,
        paid: bool,
        mut f: impl FnMut(usize) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        if paid {
            #[cfg(feature = "cuda")]
            if let Some(row) = self.device.as_ref().and_then(|d| d.row(i)) {
                return row.iter().try_for_each(|&j| f(j as usize));
            }
            if let Some(bins) = &self.bins {
                for (idx, mut bits) in bins.row(i).enumerate() {
                    while bits != 0 {
                        f(idx * 64 + bits.trailing_zeros() as usize)?;
                        bits &= bits - 1;
                    }
                }
                return Ok(());
            }
        }
        // No index, dense device row, jumpers or a partial charge.
        (0..self.count).try_for_each(f)
    }
}

/// For each axis store bit sets for the two inequalities making up
/// box overlap. Quantize outwards to a fixed number of bins, so the
/// index stays linear in the number of items. Check the exact bounds
/// on every hit. Bits follow input order, including ties on a boundary.
struct Bins {
    data: Vec<u64>,
    offsets: Vec<[usize; 4]>,
    stride: usize,
}
impl Bins {
    fn build(props: &[Properties], work: &WorkBudget) -> Option<Self> {
        const BINS: usize = 64;
        let n = props.len();
        let stride = n.div_ceil(64);
        if n < 72 || 4 * BINS * stride + 4 * n > work.limits().max_search_entries {
            return None;
        }
        let bounds = props.iter().map(|p| p.bounds).reduce(CopperAabb::union)?;
        let mut data = vec![0; 4 * BINS * stride];
        let mut offsets = vec![[0; 4]; n];
        for axis in 0..2 {
            let origin = bounds.min[axis];
            let block = (bounds.max[axis].abs_diff(origin) / BINS as u64) + 1;
            let bin = |coord: i64| (coord.abs_diff(origin) / block) as usize;
            let first = 2 * axis * BINS;
            let last = first + 2 * BINS - 1;
            for (i, p) in props.iter().enumerate() {
                let b = p.bounds;
                let lo = bin(b.min[axis]);
                let hi = bin(b.max[axis]);
                data[(first + lo) * stride + i / 64] |= 1u64 << (i % 64);
                data[(last - hi) * stride + i / 64] |= 1u64 << (i % 64);
                offsets[i][2 * axis] = (first + hi) * stride;
                offsets[i][2 * axis + 1] = (last - lo) * stride;
            }
        }
        for axis in data.chunks_exact_mut(BINS * stride) {
            for i in stride..axis.len() {
                axis[i] |= axis[i - stride];
            }
        }
        Some(Self {
            data,
            offsets,
            stride,
        })
    }
    fn row(&self, i: usize) -> impl Iterator<Item = u64> + '_ {
        let [a, b, c, d] = self.offsets[i];
        let rows = [a, b, c, d].map(|base| &self.data[base..base + self.stride]);
        (0..self.stride).map(move |k| rows[0][k] & rows[1][k] & rows[2][k] & rows[3][k])
    }
}

#[cfg(feature = "cuda")]
struct DeviceContacts(Vec<[u16; 32]>);

#[cfg(feature = "cuda")]
impl DeviceContacts {
    fn build(props: &[Properties], work: &WorkBudget) -> Option<Self> {
        let n = props.len();
        // The box and 32 output shorts are mirrored on the device.
        // Budget an extra int4 per 256-box tile for the device index.
        if n > 16_384
            || n * 20 + 4 * n.div_ceil(256) > work.limits().max_search_entries
            || !crate::cuda::use_device(n >= 3072 && crate::cuda::warm())
        {
            return None;
        }
        Self::run(props)
    }
    fn run(props: &[Properties]) -> Option<Self> {
        let n = props.len();
        if n == 0 || n > 16384 {
            return None;
        }
        let boxes = props
            .iter()
            .map(|p| {
                let bb = p.bounds;
                Some([
                    i32::try_from(bb.min[0]).ok()?,
                    i32::try_from(bb.min[1]).ok()?,
                    i32::try_from(bb.max[0]).ok()?,
                    i32::try_from(bb.max[1]).ok()?,
                ])
            })
            .collect::<Option<Vec<_>>>()?;
        let mut masks = vec![[0; 32]; n];
        unsafe extern "C" {
            fn route_contacts(b: *const [i32; 4], n: u32, out: *mut [u16; 32]) -> i32;
        }
        // SAFETY: Each array has n initialized rows of the declared size.
        // The device synchronizes before returning and retains no pointers.
        let status = unsafe { route_contacts(boxes.as_ptr(), n as u32, masks.as_mut_ptr()) };
        if std::env::var_os("KICAD_ROUTE_CUDA_TRACE").is_some() {
            eprintln!(
                "route_contacts points={n} comparisons={} device_status={status}",
                n * n
            );
        }
        if status != 0 {
            return None;
        }
        // Reject invalid indices or out-of-order sparse rows before
        // walking them. A count beyond capacity denotes CPU fallback.
        for (i, row) in masks.iter().enumerate() {
            if let Some(ids) = row[1..].get(..row[0] as usize) {
                if ids.iter().any(|&j| j as usize >= n || j as usize == i)
                    || ids.windows(2).any(|w| w[0] >= w[1])
                {
                    return None;
                }
            }
        }
        crate::cuda::mark_warm();
        Some(Self(masks))
    }
    fn row(&self, i: usize) -> Option<&[u16]> {
        let row = &self.0[i];
        // Larger counts mark a truncated row. Recompute it on the CPU.
        row[1..].get(..row[0] as usize)
    }
}

#[test]
fn binned_rows_cover_tangency_and_visit_in_input_order() {
    use crate::model::Limits;
    for n in [72usize, 127, 128, 129, 511] {
        let props: Vec<_> = (0..n as i64)
            .map(|i| {
                let x = i * 37 % 71 - 35;
                let y = i * 11 % 29 - 14;
                Properties {
                    layers: 1,
                    bounds: CopperAabb {
                        min: [x, y],
                        max: [x + i % 17, y + i % 5],
                    },
                    parts: 1,
                }
            })
            .collect();
        // A budget sufficient for 64 full rows cannot pay for all n.
        // Only fully charged rows can use the index, even in this case.
        let budget = |rows| {
            WorkBudget::new(Limits {
                max_work: rows * n as u64,
                ..Limits::default()
            })
        };
        assert!(Contacts::build(&props, &budget(63), true).bins.is_none());
        assert!(Contacts::build(&props, &budget(64), false).bins.is_none());
        let index = Contacts::build(&props, &budget(64), true);
        assert!(index.bins.is_some());
        assert_eq!(index.stored_entries(), 256 * n.div_ceil(64) + 4 * n);
        #[cfg(feature = "cuda")]
        assert!(index.device.is_none());
        for i in 0..n {
            let exact = |&j: &usize| props[i].bounds.overlaps(props[j].bounds);
            let expected: Vec<_> = (0..n).filter(exact).collect();
            let mut row = Vec::new();
            index
                .visit(i, true, |j| {
                    row.push(j);
                    Ok(())
                })
                .unwrap();
            assert!(row.windows(2).all(|w| w[0] < w[1]));
            assert_eq!(row.into_iter().filter(exact).collect::<Vec<_>>(), expected);
            let mut full = Vec::new();
            index
                .visit(i, false, |j| {
                    full.push(j);
                    Ok(())
                })
                .unwrap();
            assert_eq!(full, (0..n).collect::<Vec<_>>());
        }
    }
}

#[cfg(all(test, feature = "cuda"))]
#[test]
#[ignore = "requires a CUDA device"]
fn device_contacts_count_sparse_hits_across_batches() {
    // Row zero touches one box per 16 entries, straddling the 256-box boundary.
    let mut props: Vec<_> = (0..=512)
        .map(|i| {
            let p = if i % 16 == 0 { [0, 0] } else { [i, i] };
            Properties {
                layers: 1,
                bounds: CopperAabb { min: p, max: p },
                parts: 1,
            }
        })
        .collect();
    let expected: Vec<u16> = (16..512).step_by(16).collect();
    let full = DeviceContacts::run(&props).unwrap();
    assert_eq!(full.row(0), None);
    props.pop();
    let sparse = DeviceContacts::run(&props).unwrap();
    assert_eq!(sparse.row(0), Some(expected.as_slice()));
    assert_eq!(sparse.row(255), Some(&[][..]));
}

#[cfg(all(test, feature = "cuda"))]
#[test]
#[ignore = "requires a CUDA device"]
fn device_contacts_skip_disjoint_tiles_in_copper_order() {
    // The last tile has just one box and needs a second ballot. Touching
    // corners and degenerate boxes on signed coordinate limits count.
    let corners = [0, 255, 256, 31 * 256, 8191, 8192];
    let lo = i64::from(i32::MIN);
    let hi = i64::from(i32::MAX);
    let props: Vec<_> = (0..=8192)
        .map(|i| {
            let bounds = if i == 0 {
                CopperAabb {
                    min: [lo, hi - 7],
                    max: [lo + 5, hi],
                }
            } else {
                let p = if corners.contains(&i) {
                    [lo, hi]
                } else {
                    [hi, lo]
                };
                CopperAabb { min: p, max: p }
            };
            Properties {
                layers: 1,
                bounds,
                parts: 1,
            }
        })
        .collect();
    let contacts = DeviceContacts::run(&props).unwrap();
    for i in corners {
        let expected: Vec<_> = corners
            .into_iter()
            .filter(|&j| j != i)
            .map(|j| j as u16)
            .collect();
        assert_eq!(contacts.row(i), Some(expected.as_slice()));
    }
    assert_eq!(contacts.row(1), None);
}

#[cfg(all(test, feature = "cuda"))]
#[test]
#[ignore = "requires a CUDA device"]
fn device_contacts_match_ordered_overlaps_and_detect_overflow() {
    for n in [
        9, 32, 33, 64, 65, 193, 255, 256, 257, 300, 511, 512, 513, 2048, 4096, 8192, 16384,
    ] {
        let props: Vec<_> = (0..n as i64)
            .map(|i| {
                let x = (i * 13203) % 44043 - 12000;
                let y = (i * 50149) % 67853 - 3789;
                // Dense rows at the beginning and interior of warps, plus
                // shared edges at multiples of x and y in the first row.
                let bounds = if i % 125 == 0 {
                    CopperAabb {
                        min: [-20_000; 2],
                        max: [90_000; 2],
                    }
                } else if i < 32 {
                    CopperAabb {
                        min: [i * 30, 0],
                        max: [i * 30 + 30, 10],
                    }
                } else {
                    CopperAabb {
                        min: [x, y],
                        max: [x + 930, y + 930],
                    }
                };
                Properties {
                    layers: 1,
                    bounds,
                    parts: 1,
                }
            })
            .collect();
        let actual = DeviceContacts::run(&props).unwrap();
        for i in 0..n {
            let expected: Vec<_> = (0..n)
                .filter(|&j| j != i && props[i].bounds.overlaps(props[j].bounds))
                .take(32)
                .map(|j| j as u16)
                .collect();
            assert_eq!(
                (expected.len() < 32).then_some(expected.as_slice()),
                actual.row(i),
                "n={n} i={i}"
            );
        }
    }
}
