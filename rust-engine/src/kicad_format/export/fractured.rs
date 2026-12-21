//! Split simple chains of holes joined by horizontal cuts in filled
//! copper or mask graphics. A cut appears once in each direction.
//! More general unions and ambiguous contacts need KiCad's simplifier.
use super::*;

type Rings = (Vec<Point>, Vec<Vec<Point>>);
type Segment = (Point, Point);

fn fallback() -> FormatError {
    FormatError::fallback(
        FallbackReason::UnsupportedNativeFeature,
        "complex filled graphic requires pcbnew",
    )
}

fn edges(points: &[Point]) -> impl Iterator<Item = Segment> + '_ {
    points
        .iter()
        .copied()
        .zip(points.iter().copied().cycle().skip(1))
}

pub(super) fn graphic_rings(mut points: Vec<Point>) -> Result<Rings, FormatError> {
    if stable_outline_ring(&points) {
        return Ok((filled_polygon(points), Vec::new()));
    }
    if points.len() > 4096
        || points
            .iter()
            .any(|p| (0..2).any(|i| p[i].abs_diff(points[0][i]) > 2 * ENGINE_MAX_NM as u64))
    {
        return Err(fallback());
    }
    orient_outer_ring(&mut points);
    let all: BTreeSet<_> = edges(&points).collect();
    if all.len() != points.len() {
        return Err(fallback());
    }
    let mut next = BTreeMap::new();
    let mut cuts = Vec::new();
    for &(a, b) in &all {
        if all.contains(&(b, a)) {
            if a[1] != b[1] || a[0].abs_diff(b[0]) <= OUTLINE_GAP_NM as u64 {
                return Err(fallback());
            }
            if a[0] > b[0] {
                cuts.push((a, b));
            }
        } else if next.insert(a, b).is_some() {
            return Err(fallback());
        }
    }
    // Right-to-left chain. Each link must clear the preceding one
    // horizontally. Keep the scan order unambiguous.
    cuts.reverse();
    if cuts.is_empty()
        || cuts
            .windows(2)
            .any(|w| w[0].1[0] <= w[1].0[0] || w[0].0[1] <= w[1].0[1])
    {
        return Err(fallback());
    }

    // The simplified exterior and each intermediate hole close at a
    // cut's right end. The final hole closes at its left end.
    let outer = take_ring(&mut next, cuts[0].0, true)?;
    let mut holes: Vec<Vec<Point>> = Vec::with_capacity(cuts.len());
    for (i, &(_, left)) in cuts.iter().enumerate() {
        let end = cuts.get(i + 1).map_or(left, |c| c.0);
        let hole = take_ring(&mut next, end, false)?;
        if !hole.contains(&left)
            || !geometry::point_in_simple_polygon(left, &outer)
            || touching(&outer, &hole)
            || holes.iter().any(|h| {
                touching(h, &hole)
                    || geometry::point_in_simple_polygon(left, h)
                    || geometry::point_in_simple_polygon(h[0], &hole)
            })
        {
            return Err(fallback());
        }
        holes.push(hole);
    }
    if !next.is_empty()
        || cuts.iter().any(|&cut| {
            std::iter::once(&outer)
                .chain(&holes)
                .any(|ring| crosses(cut, ring))
        })
    {
        return Err(fallback());
    }
    // KiCad emits the end of the chain first, then the intermediate
    // holes in the order of the descending horizontal scan.
    holes.rotate_right(1);
    Ok((outer, holes))
}

fn take_ring(
    next: &mut BTreeMap<Point, Point>,
    end: Point,
    outer: bool,
) -> Result<Vec<Point>, FormatError> {
    let mut ring = Vec::new();
    let mut p = end;
    loop {
        p = next.remove(&p).ok_or_else(fallback)?;
        ring.push(p);
        if p == end {
            break;
        }
    }
    if (ring_area2(&ring) > 0) != outer
        || !stable_outline_ring(&ring)
        || edges(&ring)
            .zip(ring.iter().cycle().skip(2))
            .any(|((a, b), &c)| {
                cross_i128(a, b, c) == 0
                    || (0..2).all(|j| a[j].abs_diff(b[j]) <= OUTLINE_GAP_NM as u64)
            })
    {
        return Err(fallback());
    }
    Ok(ring)
}

fn touching(first: &[Point], second: &[Point]) -> bool {
    edges(first).any(|(a, b)| {
        edges(second)
            .any(|(c, d)| geometry::segments_near(a, b, c, d, 2 * i128::from(OUTLINE_GAP_NM), true))
    })
}

fn crosses((right, left): Segment, ring: &[Point]) -> bool {
    edges(ring).any(|(a, b)| {
        let overlap = |end, p: Point| {
            p[1] == left[1]
                && if end == right {
                    p[0] < right[0]
                } else {
                    p[0] > left[0]
                }
        };
        if a == right || a == left {
            overlap(a, b)
        } else if b == right || b == left {
            overlap(b, a)
        } else {
            geometry::segments_near(right, left, a, b, 2 * i128::from(OUTLINE_GAP_NM), true)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unambiguous_cut_can_split_a_graphic() {
        let path = vec![
            [9000, 5000],
            [7000, 5000],
            [5000, 3000],
            [3000, 5000],
            [5000, 7000],
            [7000, 5000],
            [9000, 5000],
            [8000, 9000],
            [1000, 9000],
            [1000, 1000],
            [8000, 1000],
        ];
        let (outer, holes) = graphic_rings(path.clone()).unwrap();
        assert_eq!(outer.len(), 5);
        assert_eq!(holes.len(), 1);
        assert_eq!(
            holes[0],
            [[5000, 3000], [3000, 5000], [5000, 7000], [7000, 5000]]
        );
        for i in 0..path.len() {
            let mut rotated = path.clone();
            rotated.rotate_left(i);
            rotated.reverse();
            assert_eq!(
                graphic_rings(rotated).unwrap(),
                (outer.clone(), holes.clone())
            );
        }
        for (idx, point) in [
            // Broken return, touching boundary, excursion outside, narrow
            // link, and a self-intersection.
            (5, [7001, 5000]),
            (3, [1000, 5000]),
            (3, [500, 5000]),
            (1, [8992, 5000]),
            (4, [5000, 2000]),
        ] {
            let mut changed = path.clone();
            changed[idx] = point;
            if idx == 1 {
                changed[5] = point;
            }
            assert!(
                matches!(graphic_rings(changed), Err(FormatError::Fallback(..))),
                "{idx}"
            );
        }
    }
}
