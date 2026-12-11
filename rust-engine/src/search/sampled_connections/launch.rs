//! Seed alternate-layer tree roots from nearby surface pad edges.
use super::{distance, Copper, Engine, Failure, Point, Tree, ViaKind};
pub(super) fn launches(
    engine: &Engine,
    net: u32,
    tree: &mut Tree,
    toward: Point,
    expanded: &mut u64,
    stop: u64,
) -> Result<(), Failure> {
    let last = engine.layer_count() - 1;
    if last == 0
        || engine
            .effective_rules
            .disallow_via_on(net, engine.all_layers_slice())
        || !engine.layer_policy.via_allowed(net, 0, last)
    {
        return Ok(());
    }
    let diam = match engine
        .effective_rules
        .via_dims_for(net, false, engine.all_layers_slice())
    {
        Ok((d, _)) => d,
        Err(e) if e.status == crate::model::Status::Unroutable => return Ok(()),
        Err(e) => return Err(e),
    };
    let allowed = super::super::allowed_track_layers(engine, net)?;
    let mut pads = Vec::new();
    let stack = engine.all_layers_slice();
    let gap = engine.effective_rules.net(net).clearance_nm;
    for pad in &engine.input.pads {
        engine.work.charge(1)?;
        if pad.net != net || pad.drill.is_some() {
            continue;
        }
        let mask = Copper::Pad(pad).layer_mask(stack);
        if !mask.is_power_of_two() {
            continue;
        }
        let layer = mask.trailing_zeros() as u8;
        let p = pad.copper_center();
        if !tree.keys.contains(&(p, layer)) {
            continue;
        }
        pads.push((distance(p, toward), p, layer, pad.copper_bounds()));
        pads.sort_unstable();
        pads.truncate(2);
    }
    for (_, p, layer, (lo, hi)) in pads {
        engine.work.charge(tree.nodes.len() as u64)?;
        let Some(idx) = tree.nodes.iter().position(|n| n.layer == layer && n.p == p) else {
            continue;
        };
        let width = engine
            .effective_rules
            .track_width_for(net, engine.layer_name(layer as usize))?;
        let stride = engine.input.rules.grid_nm.max(width + gap);
        for dir in [
            [0, 0],
            [-1, 0],
            [1, 0],
            [0, -1],
            [0, 1],
            [-1, -1],
            [-1, 1],
            [1, -1],
            [1, 1],
        ] {
            let edge = (0..2)
                .filter(|&k| dir[k] != 0)
                .map(|k| {
                    if dir[k] > 0 {
                        hi[k] - p[k]
                    } else {
                        p[k] - lo[k]
                    }
                })
                .min()
                .unwrap_or(0);
            for offset in [0, stride, 2 * stride] {
                if *expanded >= stop {
                    return Ok(());
                }
                *expanded += 1;
                let delta = edge + (diam + 1) / 2 + gap + offset;
                let q = [p[0] + dir[0] * delta, p[1] + dir[1] * delta];
                if q != p && !engine.legal_edge_on(net, layer as usize, p, q)? {
                    break;
                }
                if engine
                    .legal_via(net, q, 0, last, ViaKind::Through, &[])?
                    .is_some()
                {
                    let root = if q == p {
                        idx
                    } else {
                        match tree.push(engine, q, layer, idx)? {
                            Some(i) => i,
                            None => break,
                        }
                    };
                    for l in 0..=last {
                        if l != layer as usize && allowed[l] {
                            tree.push(engine, q, l as u8, root)?;
                        }
                    }
                    break;
                }
                if q == p {
                    break;
                }
            }
        }
    }
    Ok(())
}
