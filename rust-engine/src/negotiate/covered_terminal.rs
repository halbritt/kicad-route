//! A surface-only pad wholly inside fixed foreign copper has no legal landing.
//! Test the enclosure before spending a board search on that net.
use super::{Engine, Failure, UnitSpec};
use crate::components::Copper;
use crate::geometry::{intersects, point_in_simple_polygon};
use crate::model::{GraphicShape, Point, Status};
use crate::spatial::{CopperAabb, SweptAabb};
use std::ops::ControlFlow;

fn enclosed((lo, hi): (Point, Point), outer: &[Point], stroke: i64) -> bool {
    // A filled, stroked polygon covers its interior plus a disk of radius
    // stroke/2 around the boundary. Insetting the box by at most stroke/4
    // on either axis moves its corners by less than that radius.
    let inset: Point = std::array::from_fn(|k| (stroke / 4).min((hi[k] - lo[k]) / 2));
    let lo: Point = std::array::from_fn(|k| lo[k] + inset[k]);
    let hi: Point = std::array::from_fn(|k| hi[k] - inset[k]);
    let corners = [lo, [hi[0], lo[1]], hi, [lo[0], hi[1]]];
    if !point_in_simple_polygon(lo, outer) {
        return false;
    }
    for i in 0..outer.len() {
        let a = outer[i];
        let b = outer[(i + 1) % outer.len()];
        // Exclude both boundary crossings and a concavity inside the box.
        if (0..2).all(|k| lo[k] <= a[k] && a[k] <= hi[k])
            || (0..4).any(|j| intersects(a, b, corners[j], corners[(j + 1) % 4]))
        {
            return false;
        }
    }
    true
}

pub(super) fn check(engine: &Engine, units: &[UnitSpec]) -> Result<(), Failure> {
    for graphic in &engine.input.graphics {
        engine.work.charge(1)?;
        let GraphicShape::Polygon {
            outer,
            holes,
            width_nm,
            filled: true,
        } = &graphic.shape
        else {
            continue;
        };
        if !holes.is_empty() {
            continue;
        }
        let Some(layer) = engine.layer_index(&graphic.layer) else {
            continue;
        };
        engine.work.charge(outer.len() as u64)?;
        let bounds = graphic.shape.copper_bounds();
        let query = SweptAabb::from_copper(CopperAabb::from_bounds(bounds));
        let _ = engine.pad_spatial[layer].visit_matching(query,Some(graphic.net),&engine.work,|idx,_| {
            let pad=&engine.input.pads[idx as usize];
            if pad.net == 0 || pad.net == graphic.net || pad.drill.is_some()
                || Copper::Pad(pad).layer_mask(engine.all_layers_slice()).count_ones()!=1 {
                return Ok(ControlFlow::Continue(()));
            }
            engine.work.charge(pad.shape.parts().len() as u64)?;
            let pad_bounds=pad.copper_bounds();
            if (0..2).any(|k| pad_bounds.0[k]<bounds.0[k] || pad_bounds.1[k]>bounds.1[k]) {
                return Ok(ControlFlow::Continue(()));
            }
            engine.work.charge(6*outer.len() as u64)?;
            if !enclosed(pad_bounds,outer,*width_nm) { return Ok(ControlFlow::Continue(())); }
            engine.work.charge((units.len()+engine.input.zones.len()) as u64)?;
            if !units.iter().any(|u| u.nets.contains(&pad.net)) || engine.input.zones.iter().any(|z| z.net==pad.net) {
                return Ok(ControlFlow::Continue(()));
            }
            // Plated lands, jumpers and existing copper can already carry the
            // connection beyond the polygon. Only an isolated pad needs a landing.
            let groups=engine.components(pad.net)?;
            if groups.len()>1 && groups.iter().any(|g|matches!(g.as_slice(),[Copper::Pad(p)] if p.id==pad.id)) {
                return Err(engine.work.failure(Status::Unroutable,&format!(
                    "isolated surface pad {} ({}, net {}) is enclosed by foreign copper polygon {} on {}",
                    pad.id, pad.fromto_id.as_deref().unwrap_or("unnamed pad"), pad.net, graphic.id, graphic.layer)));
            }
            Ok(ControlFlow::Continue(()))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obstruction_requires_an_active_isolated_surface_pad() {
        use crate::model::{CopperGraphic, Track};
        use crate::negotiate::{RouteUnitAdapter, SingleEndedAdapter};
        let mut input = crate::negotiate::tests::test_input();
        input.graphics.push(CopperGraphic {
            id: "f0000000-0000-4000-8000-000000000001".into(),
            net: 0,
            layer: "F.Cu".into(),
            shape: GraphicShape::Polygon {
                outer: vec![[3, 40], [17, 40], [17, 60], [3, 60]],
                holes: vec![],
                filled: true,
                width_nm: 0,
            },
        });
        let engine = Engine::new(input.clone()).unwrap();
        let units = SingleEndedAdapter::all().units(&engine).unwrap();
        let error = check(&engine, &units).unwrap_err();
        assert_eq!(error.status, Status::Unroutable);
        assert!(error.reason.contains(&input.graphics[0].id));
        assert!(error.reason.contains(&input.pads[0].id));
        assert!(check(&engine, &[]).is_ok());
        input.tracks.push(Track {
            id: "e0000000-0000-4000-8000-000000000001".into(),
            net: 1,
            start: [10, 50],
            end: [30, 50],
            width_nm: 2,
            locked: true,
            layer: "F.Cu".into(),
        });
        assert!(check(&Engine::new(input.clone()).unwrap(), &units).is_ok());
        input.tracks.clear();
        input.graphics[0].net = 1;
        assert!(check(&Engine::new(input).unwrap(), &units).is_ok());
    }

    #[test]
    fn a_stroked_enclosure_excludes_crossings_and_uncovered_corners() {
        let rect = [[0, 0], [100, 0], [100, 100], [0, 100]];
        assert!(enclosed(([-2, 20], [30, 70]), &rect, 12));
        assert!(!enclosed(([-8, 20], [30, 70]), &rect, 12));
        let concave = [
            [0, 0],
            [100, 0],
            [100, 100],
            [51, 100],
            [51, 25],
            [49, 25],
            [49, 100],
            [0, 100],
        ];
        assert!(!enclosed(([30, 20], [60, 70]), &concave, 0));
    }
}
