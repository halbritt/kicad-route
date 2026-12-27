//! Read the declaration at the owning footprint. Recheck fixed copper
//! at source application, refill and publication using stable net names.
use super::*;
use crate::model::NetTie;

pub(super) fn read(
    fp: &SexprNode<'_>,
    reference: &str,
    pads: &[Pad],
    graphics: &[CopperGraphic],
) -> Result<Option<NetTie>, FormatError> {
    let mut clauses = fp.find_children("net_tie_pad_groups");
    let Some(clause) = clauses.next() else {
        if fp
            .find_child("attr")
            .is_some_and(|a| a.children().iter().any(|c| c.as_str() == Some("net_tie")))
        {
            return Err(FormatError::unsupported("net tie is missing pad groups"));
        }
        return Ok(None);
    };
    let fail = || {
        FormatError::unsupported("net tie requires two distinct numbered surface pads on one footprint and one unassigned copper polygon")
    };
    if clauses.next().is_some()
        || clause.children().len() != 1
        || reference.trim().is_empty()
        || fp.find_children("pad").count() != 2
        || fp
            .find_children("pad")
            .any(|p| p.children().get(1).and_then(|a| a.as_str()) != Some("smd"))
        || fp
            .find_children("duplicate_pad_numbers_are_jumpers")
            .any(|n| parse_yes_no_flag(n) != Some(false))
        || fp.find_child("jumper_pad_groups").is_some()
    {
        return Err(fail());
    }
    let id_error = || FormatError::unsupported("net tie requires a stable footprint ID");
    let mut ids = fp.find_children("uuid");
    let id = ids.next().ok_or_else(id_error)?;
    if ids.next().is_some() || id.children().len() != 1 || fp.find_child("tstamp").is_some() {
        return Err(id_error());
    }
    let footprint_id = id.children()[0]
        .as_str()
        .ok_or_else(id_error)?
        .to_ascii_lowercase();
    if !crate::model::canonical_uuid(&footprint_id) {
        return Err(id_error());
    }
    let group = clause.children()[0].as_str().ok_or_else(fail)?;
    let mut members = group.split(',').map(|s| s.trim_matches([' ', '\t']));
    let (Some(a), Some(b), None) = (members.next(), members.next(), members.next()) else {
        return Err(fail());
    };
    let [p, q] = pads else { return Err(fail()) };
    let [g] = graphics else { return Err(fail()) };
    let named = |name: &str| pads.iter().any(|p| p.pad_number.as_deref() == Some(name));
    if a == b
        || a.is_empty()
        || b.is_empty()
        || !named(a)
        || !named(b)
        || !group.is_ascii()
        || group.contains('\\')
        || p.net == 0
        || q.net == 0
        || p.net == q.net
        || g.net != 0
        || !matches!(g.layer.as_str(), "F.Cu" | "B.Cu")
        || pads.iter().any(|p| {
            p.drill.is_some()
                || p.footprint_ref.as_deref() != Some(reference)
                || match p.layers.as_slice() {
                    [] => g.layer != "F.Cu",
                    [l] => l != &g.layer,
                    _ => true,
                }
        })
    {
        return Err(fail());
    }
    let mut copper = fp.children().iter().filter(|g| {
        g.head() != Some("pad") && node_layer_name(g).is_some_and(is_copper_layer_name)
    });
    let Some(poly) = copper.next() else {
        return Err(fail());
    };
    if copper.next().is_some()
        || poly.head() != Some("fp_poly")
        || parse_uuid_node(poly).as_ref() != Some(&g.id)
        || poly.find_children("pts").count() != 1
        || !poly
            .find_child("pts")
            .is_some_and(|n| n.children().len() == 4 && n.find_children("xy").count() == 4)
        || !matches!(&g.shape,GraphicShape::Polygon{outer,holes,filled:true,width_nm:0}if outer.len()==4&&holes.is_empty())
    {
        return Err(fail());
    }
    let mut pad_ids = [p.id.clone(), q.id.clone()];
    pad_ids.sort();
    Ok(Some(NetTie {
        footprint_id,
        pad_ids,
        graphic_id: g.id.clone(),
    }))
}

#[derive(PartialEq, Eq)]
struct Land {
    number: String,
    net: String,
    center: Point,
    layer: String,
    shape: Shape,
}

#[derive(PartialEq, Eq, Default)]
struct Fixed {
    groups: BTreeMap<String, NetTie>,
    lands: BTreeMap<String, Land>,
    foil: BTreeMap<String, CopperGraphic>,
}
fn changed() -> FormatError {
    FormatError::native_validation("fixed net tie group, member or bridge differs from source")
}

// The native writer may renumber nets. Compare named nets and exact geometry
// in the same coordinate frame, without sorting away ownership or pad IDs.
fn fixed(
    groups: BTreeMap<String, NetTie>,
    pads: &[Pad],
    graphics: &[CopperGraphic],
    nets: &[Net],
    default_layer: &str,
    shift: Point,
) -> Result<Fixed, FormatError> {
    let mut lands = BTreeMap::new();
    let mut foil = BTreeMap::new();
    let names: BTreeMap<_, _> = nets.iter().map(|n| (n.id, &n.name)).collect();
    let ids: BTreeSet<_> = groups.values().map(|g| &g.graphic_id).collect();
    let overflow = std::cell::Cell::new(false);
    let translate = |pt: &mut Point, scale: i128| {
        for k in 0..2 {
            let value = i128::from(pt[k]) + scale * i128::from(shift[k]);
            if let Ok(v) = i64::try_from(value) {
                pt[k] = v;
            } else {
                overflow.set(true);
            }
        }
    };
    for p in pads {
        let Some(tie) = p.footprint_ref.as_ref().and_then(|r| groups.get(r)) else {
            continue;
        };
        if !tie.pad_ids.contains(&p.id) || p.drill.is_some() || p.net == 0 {
            return Err(changed());
        }
        let mut center = p.at;
        translate(&mut center, 1);
        let mut shape = p.shape.clone();
        visit_shape(&mut shape, &mut |q| translate(q, 1), &mut |q| {
            translate(q, 2)
        });
        let layer = match p.layers.as_slice() {
            [] => default_layer.to_owned(),
            [l] => l.clone(),
            _ => return Err(changed()),
        };
        let land = Land {
            number: p.pad_number.clone().ok_or_else(changed)?,
            net: names.get(&p.net).copied().cloned().ok_or_else(changed)?,
            center,
            layer,
            shape,
        };
        if lands.insert(p.id.clone(), land).is_some() {
            return Err(changed());
        }
    }
    for graphic in graphics.iter().filter(|g| ids.contains(&g.id)) {
        let mut g = graphic.clone();
        visit_graphic(&mut g.shape, &mut |q| translate(q, 1));
        if foil.insert(g.id.clone(), g).is_some() {
            return Err(changed());
        }
    }
    if overflow.get() || lands.len() != 2 * groups.len() || foil.len() != groups.len() {
        return Err(changed());
    }
    Ok(Fixed {
        groups,
        lands,
        foil,
    })
}

fn measured(snap: &CopperSnapshot, shift: Point) -> Result<Fixed, FormatError> {
    fixed(
        snap.net_ties.clone(),
        &snap.pads,
        &snap.graphics,
        &snap.nets,
        "F.Cu",
        shift,
    )
}

pub(in crate::kicad_format) fn check_input(
    input: &Input,
    snap: &CopperSnapshot,
    shift: Point,
) -> Result<(), FormatError> {
    let mut groups = BTreeMap::new();
    for c in &input.components {
        if let Some(tie) = &c.net_tie {
            if groups.insert(c.ref_des.clone(), tie.clone()).is_some() {
                return Err(changed());
            }
        }
    }
    if groups.is_empty() && snap.net_ties.is_empty() {
        return Ok(());
    }
    if groups != snap.net_ties
        || fixed(
            groups,
            &input.pads,
            &input.graphics,
            &input.nets,
            &input.layer,
            [0, 0],
        )? != measured(snap, shift)?
    {
        return Err(changed());
    }
    Ok(())
}

// For full-board runs the ordinary connectivity checker can finish without
// reading the original board. A missing bridge cannot be detected by opens.
pub(super) fn check_saved(
    before: &[u8],
    after: &CopperSnapshot,
    input: Option<&Input>,
) -> Result<(), FormatError> {
    // The source is authoritative even when the request and the saved
    // board lost the same declaration. Skip parsing only for an ordinary
    // board with no declaration in any of the three inputs.
    let original = std::str::from_utf8(before).map_err(|_| changed())?;
    if after.net_ties.is_empty()
        && input.is_none_or(|req| req.components.iter().all(|c| c.net_tie.is_none()))
        && !original.contains("net_tie")
    {
        return Ok(());
    }
    let root = parse_single_root(original, false)?;
    let source = copper_snapshot_from_root(&root)?;
    if source.net_ties != after.net_ties || measured(&source, [0, 0])? != measured(after, [0, 0])? {
        return Err(changed());
    }
    if let Some(req) = input {
        let shift = super::super::apply::compute_centering_shift(&root, &source, req)?;
        check_input(req, after, shift)?;
    }
    Ok(())
}
