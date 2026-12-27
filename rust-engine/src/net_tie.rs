//! Fixed copper between *different* nets. A tie never joins logical components.
//! Only a proved approach to a circular member can meet its own bridge.
use crate::{
    budget::WorkBudget,
    geometry::{cross, dot, pads_touch, point_in_pad, sub},
    model::{
        ComponentInfo, CopperGraphic, Failure, GraphicShape, Input, Pad, Point, Shape, Status,
    },
};
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct Index(BTreeMap<usize, Bridge>);

struct Bridge {
    vertices: [Point; 4],
    ends: [End; 2],
}
struct End {
    net: u32,
    center: Point,
    diameter: i64,
    edge: usize,
}

fn invalid(message: &str) -> Failure {
    Failure::new(Status::Invalid, message)
}
fn unsupported(message: &str) -> Failure {
    Failure::new(Status::Unsupported, message)
}

fn side(v: &[Point; 4], i: usize, p: Point) -> i128 {
    cross(sub(v[(i + 1) % 4], v[i]), sub(p, v[i]))
}

// Require an integer witness strictly *inside* the pad and on or inside
// the foil. The midpoint may be half-integral on either axis. Trying its
// floor and ceiling never expands a pad or the foil by a tolerance.
fn contact(v: &[Point; 4], i: usize, p: &Pad, winding: i128) -> bool {
    let u = v[i];
    let w = v[(i + 1) % 4];
    let adjacent = |x: i64, y: i64| {
        let m = x + y;
        [m.div_euclid(2), m.div_euclid(2) + m.rem_euclid(2)]
    };
    adjacent(u[0], w[0]).into_iter().any(|x| {
        adjacent(u[1], w[1])
            .into_iter()
            .any(|y| (0..4).all(|j| side(v, j, [x, y]) * winding >= 0) && point_in_pad([x, y], p))
    })
}

fn end(v: &[Point; 4], p: &Pad, winding: i128) -> Result<End, Failure> {
    let mut matches = (0..4).filter(|&i| contact(v, i, p, winding));
    let edge = matches
        .next()
        .ok_or_else(|| unsupported("net tie bridge must overlap each member pad"))?;
    if matches.next().is_some() {
        return Err(unsupported("net tie bridge end is ambiguous"));
    }
    let diameter = match p.shape {
        Shape::Circle { radius_nm } => 2 * radius_nm,
        _ => 0,
    };
    Ok(End {
        net: p.net,
        center: p.at,
        diameter,
        edge,
    })
}

fn bridge(
    g: &CopperGraphic,
    default_layer: &str,
    pads: [&Pad; 2],
    work: &WorkBudget,
) -> Result<Bridge, Failure> {
    let [p, q] = pads;
    if p.net == 0 || q.net == 0 || p.net == q.net || g.net != 0 {
        return Err(invalid(
            "net tie requires distinct named nets and an unassigned graphic",
        ));
    }
    if !matches!(g.layer.as_str(), "F.Cu" | "B.Cu")
        || pads.iter().any(|p| {
            p.drill.is_some()
                || match p.layers.as_slice() {
                    [] => default_layer != g.layer,
                    [layer] => layer != &g.layer,
                    _ => true,
                }
        })
    {
        return Err(unsupported(
            "net tie requires two surface pads on the bridge layer",
        ));
    }
    let GraphicShape::Polygon {
        outer,
        holes,
        width_nm: 0,
        filled: true,
    } = &g.shape
    else {
        return Err(unsupported(
            "net tie requires a solid filled polygon without a stroke",
        ));
    };
    let Ok(vertices): Result<[Point; 4], _> = outer.as_slice().try_into() else {
        return Err(unsupported("net tie bridge must have four vertices"));
    };
    let winding = side(&vertices, 0, vertices[2]).signum();
    if !holes.is_empty()
        || winding == 0
        || (1..4).any(|i| side(&vertices, i, vertices[(i + 2) % 4]).signum() != winding)
    {
        return Err(unsupported(
            "net tie requires a strictly convex bridge without holes",
        ));
    }
    let counts = pads.map(|p| p.shape.parts().len() as u64);
    work.charge(counts[0] * counts[1] + 16 * (counts[0] + counts[1]))?;
    if pads_touch(p, q) {
        return Err(unsupported(
            "net tie members must be physically separate pads",
        ));
    }
    let ends = [end(&vertices, p, winding)?, end(&vertices, q, winding)?];
    if ends[0].edge.abs_diff(ends[1].edge) != 2 {
        return Err(unsupported(
            "net tie pads must contact opposite bridge edges",
        ));
    }
    Ok(Bridge { vertices, ends })
}

impl Index {
    pub(crate) fn allows(&self, graphic: usize, net: u32, a: Point, b: Point, width: i64) -> bool {
        let Some(bridge) = self.0.get(&graphic) else {
            return false;
        };
        let Some(end) = bridge.ends.iter().find(|e| e.net == net) else {
            return false;
        };
        if width <= 0 || width > end.diameter {
            return false;
        }
        let v = &bridge.vertices;
        let i = end.edge;
        let inside = side(v, i, v[(i + 2) % 4]).signum();
        let slack = i128::from(end.diameter).pow(2) - i128::from(width).pow(2);
        // For every X on the segment and Y on the convex foil, bound
        // 8 (X-C) dot (Y-C) at the extreme points. If |Y-X| <= W/2,
        // |Y-C|² = |Y-X|² + 2 (X-C) dot (Y-C) - |X-C|² <= D²/4.
        // Any overlap therefore lies inside the designated circular pad.
        // Also bound a clearance-only approach. Both normal projections
        // must lie on the member edge and inside the member disk. Convexity
        // then keeps every nearest point on this foil inside the same pad.
        let edge = sub(v[(i + 1) % 4], v[i]);
        let len2 = dot(edge, edge);
        let height = cross(sub(end.center, v[i]), edge);
        [a, b].into_iter().all(|x| {
            let along = dot(sub(x, end.center), edge);
            side(v, i, x) * inside <= 0
                && (0..=len2).contains(&dot(sub(x, v[i]), edge))
                && 4 * (along * along + height * height) <= i128::from(end.diameter).pow(2) * len2
                && v.iter()
                    .all(|&y| 8 * dot(sub(x, end.center), sub(y, end.center)) <= slack)
        })
    }
}

fn pair<'a>(
    c: &ComponentInfo,
    all: &[&'a Pad],
    ids: &[String; 2],
) -> Result<[&'a Pad; 2], Failure> {
    if !c.jumper_pad_groups.is_empty() || c.ref_des.trim().is_empty() {
        return Err(unsupported(
            "net tie needs an identified footprint without jumpers",
        ));
    }
    let [p, q] = all else {
        return Err(unsupported("net tie needs exactly two pads"));
    };
    let [p, q] = if p.id == ids[0] && q.id == ids[1] {
        [*p, *q]
    } else if q.id == ids[0] && p.id == ids[1] {
        [*q, *p]
    } else {
        return Err(invalid("net tie pad IDs do not match the footprint"));
    };
    let (Some(a), Some(b)) = (&p.pad_number, &q.pad_number) else {
        return Err(invalid("net tie member needs a pad number"));
    };
    let simple = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b',' | b'\\'))
    };
    if a == b
        || !simple(a)
        || !simple(b)
        || c.pad_numbers.len() != 2
        || !c.pad_numbers.contains(a)
        || !c.pad_numbers.contains(b)
        || c.net_ids.len() != 2
        || !c.net_ids.contains(&p.net)
        || !c.net_ids.contains(&q.net)
    {
        return Err(invalid(
            "net tie pad numbers or net identities are inconsistent",
        ));
    }
    Ok([p, q])
}

pub(crate) fn index(input: &Input, work: &WorkBudget) -> Result<Index, Failure> {
    let mut index = Index::default();
    if !input.components.iter().any(|c| c.net_tie.is_some()) {
        return Ok(index);
    }
    work.charge((input.pads.len() + input.graphics.len() + input.components.len()) as u64)?;
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut pads = BTreeMap::<&str, Vec<&Pad>>::new();
    for c in &input.components {
        *counts.entry(&c.ref_des).or_default() += 1;
        if c.net_tie.is_some() {
            pads.insert(&c.ref_des, Vec::new());
        }
    }
    for p in &input.pads {
        if let Some(members) = p.footprint_ref.as_deref().and_then(|key| pads.get_mut(key)) {
            members.push(p);
        }
    }
    let graphics: BTreeMap<_, _> = input
        .graphics
        .iter()
        .enumerate()
        .map(|(i, g)| (g.id.as_str(), (i, g)))
        .collect();
    for c in &input.components {
        let Some(tie) = &c.net_tie else { continue };
        if counts[c.ref_des.as_str()] != 1 {
            return Err(invalid("ambiguous net tie reference"));
        }
        let [p, q] = pair(c, &pads[c.ref_des.as_str()], &tie.pad_ids)?;
        let &(i, g) = graphics
            .get(tie.graphic_id.as_str())
            .ok_or_else(|| invalid("unknown net tie bridge"))?;
        let b = bridge(g, &input.layer, [p, q], work)?;
        if index.0.insert(i, b).is_some() {
            return Err(invalid("a graphic cannot bridge multiple net ties"));
        }
    }
    Ok(index)
}
