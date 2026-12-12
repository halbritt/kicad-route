//! A seed at a filled graphic's vertex can leave a dangling track along
//! the outline before the path turns out into free space. Start at the bend
//! when the whole first run already lies on one edge of that same artwork.
use super::{geometry, Copper, Failure, PathEdge, WorkBudget};
use crate::model::GraphicShape;

pub(super) fn trim(
    edges: &mut Vec<PathEdge>,
    source: &[Copper<'_>],
    layers: &[String],
    work: &WorkBudget,
) -> Result<(), Failure> {
    let [PathEdge::Track { start, end, layer }, _, ..] = edges[..] else {
        return Ok(());
    };
    work.charge(source.len() as u64)?;
    for item in source {
        let Copper::Graphic(g) = item else { continue };
        let GraphicShape::Polygon {
            outer,
            filled: true,
            ..
        } = &g.shape
        else {
            continue;
        };
        // Only the source component can supply a seed, and a polygon
        // contributes its first vertex. Never use a nearby foreign graphic.
        if g.layer != layers[layer as usize] || outer.first() != Some(&start) || outer.len() < 3 {
            continue;
        }
        let mut bend = end;
        for (i, edge) in edges.iter().enumerate().skip(1) {
            work.charge(1)?;
            let PathEdge::Track {
                start: from,
                end: to,
                layer: next,
            } = *edge
            else {
                break;
            };
            if next != layer || from != bend {
                break;
            }
            if geometry::orientation(start, bend, to) == 0 {
                if (0..2).any(|axis| from[axis].cmp(&to[axis]) != start[axis].cmp(&end[axis])) {
                    break;
                }
                bend = to;
                continue;
            }
            for corner in [outer[1], outer[outer.len() - 1]] {
                if geometry::orientation(start, corner, bend) == 0
                    && (0..2).all(|a| {
                        (start[a].min(corner[a])..=start[a].max(corner[a])).contains(&bend[a])
                    })
                {
                    // Preserve every remaining edge, via, and input item.
                    work.charge(edges.len() as u64)?;
                    edges.drain(..i);
                    return Ok(());
                }
            }
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CopperGraphic, Limits, Point, Status};

    fn track(start: Point, end: Point) -> PathEdge {
        PathEdge::Track {
            start,
            end,
            layer: 0,
        }
    }

    fn graphic(filled: bool) -> CopperGraphic {
        CopperGraphic {
            id: "aa000000-0000-4000-8000-000000000001".into(),
            net: 1,
            layer: "F.Cu".into(),
            shape: GraphicShape::Polygon {
                outer: vec![[60, 80], [30, 80], [30, 60], [60, 60]],
                holes: vec![],
                width_nm: 1,
                filled,
            },
        }
    }

    #[test]
    fn removes_only_the_redundant_run_on_a_source_graphic() {
        let source = graphic(true);
        let items = [Copper::Graphic(&source)];
        let stack = vec!["F.Cu".into()];
        for (mid, bend, exit) in [
            ([60, 77], [60, 74], [150, 74]),
            ([56, 80], [52, 80], [52, 110]),
        ] {
            let path = vec![track([60, 80], mid), track(mid, bend), track(bend, exit)];
            let mut edges = path.clone();
            let work = WorkBudget::new(Limits::default());
            trim(&mut edges, &items, &stack, &work).unwrap();
            assert_eq!(edges, vec![track(bend, exit)]);
            assert_eq!(work.used(), 6);
            // A budget failure must not partially trim the path.
            let short = WorkBudget::new(Limits {
                max_work: 5,
                ..Limits::default()
            });
            let mut unchanged = path.clone();
            let err = trim(&mut unchanged, &items, &stack, &short).unwrap_err();
            assert_eq!(err.status, Status::WorkExhausted);
            assert_eq!(unchanged, path);
        }
    }

    #[test]
    fn preserves_a_required_bend_and_other_sources() {
        let source = graphic(true);
        let outline = graphic(false);
        for (g, layer, start, bend) in [
            (&source, "F.Cu", [60, 80], [60, 55]), // bend beyond the copper
            (&source, "F.Cu", [60, 80], [70, 70]), // different slope
            (&source, "F.Cu", [60, 90], [60, 70]), // different seed
            (&outline, "F.Cu", [60, 80], [60, 70]),
            (&source, "B.Cu", [60, 80], [60, 70]),
        ] {
            let path = vec![track(start, bend), track(bend, [150, bend[1]])];
            let mut edges = path.clone();
            trim(
                &mut edges,
                &[Copper::Graphic(g)],
                &[layer.into()],
                &WorkBudget::new(Limits::default()),
            )
            .unwrap();
            assert_eq!(edges, path);
        }
    }
}
