//! Compare parallel signal paths against nearby tracks on the same layer.
use crate::{
    geometry,
    model::{Failure, Point, Track},
    rules::DruItemKind,
    spatial::{SweptAabb, TrackGeom},
    Engine,
};
use std::ops::ControlFlow;

// The fixed neighbor is the projection axis. Keep both overlap and
// distance scaled by its length. Comparing these values needs no division
// and works for a skewed, diagonal or reversed segment.
fn parallel(other: TrackGeom, t: &Track) -> Option<(i128, i128)> {
    let (a, b) = (other.start, other.end);
    let offset = geometry::orientation(a, b, t.start);
    if offset != geometry::orientation(a, b, t.end) {
        return None;
    }
    let along = |p: Point| -> i128 {
        i128::from(p[0] - a[0]) * i128::from(b[0] - a[0])
            + i128::from(p[1] - a[1]) * i128::from(b[1] - a[1])
    };
    let (u, v) = (along(t.start), along(t.end));
    let common = u.max(v).min(along(b)) - u.min(v).max(0);
    (common > 0).then_some((common, offset.abs()))
}

fn increases(other: TrackGeom, old: [&Track; 2], t: &Track, clearance: i64) -> bool {
    let Some((run, gap)) = parallel(other, t) else {
        return false;
    };
    // Beyond this corridor another track of this width, with its
    // clearance on both sides, would fit between the parallel pair.
    let span = 3 * i128::from(t.width_nm) + i128::from(other.width_nm) + 4 * i128::from(clearance);
    if !geometry::segments_near(t.start, t.end, other.start, other.end, span, true) {
        return false;
    }
    let before = old
        .into_iter()
        .filter_map(|p| parallel(other, p))
        .filter(|&(_, off)| off <= gap)
        .map(|(d, _)| d)
        .sum::<i128>();
    run > before
}

pub(super) fn clear(
    e: &Engine,
    layer: usize,
    old: [&Track; 2],
    t: &Track,
) -> Result<bool, Failure> {
    let margin = t.width_nm + 2 * e.effective_rules.max_pair_clearance_nm;
    let bounds = SweptAabb::swept(t.start, t.end, t.width_nm, margin);
    let flow = e.copper.visit_layer_candidates_with_net_filtered(
        layer,
        bounds,
        Some(t.net),
        &e.work,
        |net, other| {
            e.work.charge_each(12)?;
            let clearance = e.effective_rules.pair_clearance(
                t.net,
                DruItemKind::Track,
                net,
                DruItemKind::Track,
                &t.layer,
                None,
            );
            Ok(if increases(other, old, t, clearance) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        },
    )?;
    Ok(!flow.is_break())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn line(start: Point, end: Point) -> Track {
        Track {
            id: "".into(),
            start,
            end,
            net: 1,
            width_nm: 2,
            layer: "F.Cu".into(),
            locked: false,
        }
    }
    #[test]
    fn equal_run_may_move_away_but_not_closer_or_extend() {
        let axis = TrackGeom {
            start: [20, 5],
            end: [0, 5],
            width_nm: 2,
        };
        let a = line([0, 10], [12, 10]);
        let b = line([12, 10], [12, 15]);
        assert!(!increases(axis, [&a, &b], &line([12, 11], [0, 11]), 1));
        assert!(increases(axis, [&a, &b], &line([12, 9], [0, 9]), 1));
        assert!(increases(axis, [&a, &b], &line([13, 10], [0, 10]), 1));
        assert!(!increases(axis, [&a, &b], &line([17, 12], [0, 12]), 1));
        assert!(increases(axis, [&a, &b], &line([17, 12], [0, 12]), 2));
        assert!(parallel(axis, &line([20, 10], [32, 10])).is_none());
        assert!(parallel(axis, &line([0, 9], [12, 12])).is_none());
    }
    #[test]
    fn clip_skew_and_diagonal_projections_at_both_ends() {
        let axis = TrackGeom {
            start: [0, 0],
            end: [20, 10],
            width_nm: 2,
        };
        assert_eq!(parallel(axis, &line([30, 18], [-4, 1])), Some((500, 60)));
        assert_eq!(parallel(axis, &line([20, 13], [8, 7])), Some((270, 60)));
        let axis = TrackGeom {
            start: [0, 0],
            end: [10, 10],
            width_nm: 2,
        };
        assert_eq!(parallel(axis, &line([-2, 4], [3, 9])), Some((100, 60)));
    }
}
