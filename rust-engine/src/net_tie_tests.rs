use crate::{model::*, Engine};
use serde_json::{json, Value};

const L: Point = [3_000_000, 3_000_000];
const R: Point = [5_000_000, 3_000_000];
const A: Point = [1_000_000, 3_000_000];
const B: Point = [7_000_000, 3_000_000];
fn id(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}
fn fixture() -> Value {
    let project = json!({
        "meta":{"version":3},
        "board":{"design_settings":{"rules":{
            "min_via_diameter":0.3, "min_through_hole_diameter":0.15,
            "min_via_annular_width":0.05, "min_hole_to_hole":0.1
        }}},
        "net_settings":{"classes":[{"name":"Default","track_width":0.2,
            "clearance":0.1,"via_diameter":0.3,"via_drill":0.15}]}
    });
    let pad = |n, net, at: Point, reference: &str, number: &str| {
        json!({
            "id":id(n),"net":net,"at":at,"layers":["F.Cu"],"footprint_ref":reference,
            "pad_number":number,"shape":{"kind":"circle","radius_nm":100000}
        })
    };
    json!({
        "version":1,"layer":"F.Cu","layers":["F.Cu","B.Cu"],"source_id":"d".repeat(64),
        "bounds":{"min":[0,0],"max":[8_000_000,6_000_000]},
        "rules":{"width_nm":200_000,"clearance_nm":100_000,"grid_nm":100_000,"edge_clearance_nm":100_000},
        "project_rules":project.to_string(),"max_expansions":100_000,
        "nets":[{"id":1,"name":"LEFT"},{"id":2,"name":"RIGHT"},{"id":3,"name":"OTHER"}],
        "pads":[pad(1,1,L,"X","A"),pad(2,2,R,"X","B"),pad(3,1,A,"J1","1"),pad(4,2,B,"J2","1")],
        "graphics":[{"id":id(5),"net":0,"layer":"F.Cu","shape":{"kind":"polygon",
            "outer":[[3000000,2900000],[5000000,2900000],[5000000,3100000],[3000000,3100000]],
            "width_nm":0,"filled":true}}],
        "components":[{"ref_des":"X","pad_numbers":["A","B"],"net_ids":[1,2],
          "net_tie":{"footprint_id":id(7),"pad_ids":[id(1),id(2)],"graphic_id":id(5)}}],
        "tracks":[]
    })
}
fn decode(value: Value) -> Input {
    serde_json::from_value(value).unwrap()
}
fn engine(v: Value) -> Engine {
    Engine::new(decode(v)).unwrap()
}

#[test]
fn independent_routes_reach_each_land_without_shorting_the_nets() {
    let input = decode(fixture());
    input.validate().unwrap();
    let mut e = Engine::new(input).unwrap();
    assert!(e.jumper_groups.is_empty());
    for (net, a, b) in [(1, A, L), (2, B, R)] {
        assert!(e.legal_edge(net, a, b).unwrap());
        assert!(e.legal_edge(net, b, a).unwrap());
        assert!(e.legal_edge(net, [(a[0] + b[0]) / 2, b[1]], b).unwrap());
        assert_eq!(e.copper().tracks().filter(|t| t.net == net).count(), 0);
        e.route(net, 100000).unwrap();
        assert!(e.copper().tracks().any(|t| t.net == net));
    }
    assert_eq!(e.copper().vias().count(), 0);
}

#[test]
fn reject_traversal_and_nonmember_contacts_even_at_one_nanometre() {
    let e = engine(fixture());
    let clear = |n, a, b, w| e.edge_clears_artwork(n, 0, a, b, w).unwrap();
    assert!(clear(1, A, L, 200000));
    assert!(!clear(1, A, L, 200001));
    assert!(!clear(1, A, [L[0] + 1, L[1]], 200000));
    assert!(!clear(1, [A[0], A[1] + 1], L, 200000));
    assert!(!clear(1, A, R, 200000));
    assert!(!clear(1, [4000000, 1000000], [4000000, 5000000], 200000));
    assert!(!clear(2, A, L, 200000));
    assert!(!clear(3, A, L, 200000));
    assert!(e.edge_clears_artwork(3, 1, A, R, 200000).unwrap());
    for net in [1, 2, 3] {
        assert!(e
            .legal_via(net, [4000000, 2000000], 0, 1, ViaKind::Through, &[])
            .unwrap()
            .is_some());
        assert!(e
            .legal_via(net, [4000000, 3000000], 0, 1, ViaKind::Through, &[])
            .unwrap()
            .is_none());
    }
}

#[test]
fn absent_declaration_and_adjacent_copper_stay_blocking() {
    let mut src = fixture();
    src["components"][0]
        .as_object_mut()
        .unwrap()
        .remove("net_tie");
    let plain = decode(src);
    assert!(serde_json::to_value(&plain)
        .unwrap()
        .pointer("/components/0/net_tie")
        .is_none());
    assert!(!Engine::new(plain).unwrap().legal_edge(1, A, L).unwrap());
    let mut src = fixture();
    let mut foil = src["graphics"][0].clone();
    foil["id"] = json!(id(6));
    for pt in foil["shape"]["outer"].as_array_mut().unwrap() {
        pt[0] = json!(pt[0].as_i64().unwrap() - 500000);
    }
    src["graphics"].as_array_mut().unwrap().push(foil);
    assert!(!engine(src).legal_edge(1, A, L).unwrap());
}

#[test]
fn declarations_fail_closed_when_members_or_physical_support_change() {
    for (path, value) in [
        ("/components/0/net_tie/pad_ids", json!([id(1), id(1)])),
        ("/components/0/net_tie/pad_ids", json!([id(2), id(3)])),
        ("/components/0/net_tie/graphic_id", json!(id(999))),
        ("/components/0/net_tie/footprint_id", json!("")),
        (
            "/components/0/net_tie/footprint_id",
            json!("00000000-0000-0000-0000-000000000000"),
        ),
        ("/components/0/net_tie/footprint_id", json!(id(1))),
        ("/components/0/net_tie/footprint_id", json!(id(5))),
        ("/components/0/ref_des", json!("Y")),
        ("/components/0/net_ids", json!([1, 3])),
        ("/components/0/pad_numbers", json!(["A", "C"])),
        ("/pads/0/net", json!(2)),
        ("/pads/0/net", json!(0)),
        ("/pads/0/pad_number", json!("B")),
        ("/pads/0/layers", json!(["F.Cu", "B.Cu"])),
        ("/pads/2/footprint_ref", json!("X")),
        ("/graphics/0/layer", json!("B.Cu")),
        ("/graphics/0/net", json!(1)),
        ("/graphics/0/shape/filled", json!(false)),
        ("/graphics/0/shape/width_nm", json!(50)),
        ("/graphics/0/shape/outer/1", json!([3800000, 3000000])),
        ("/graphics", json!([])),
        ("/pads/0/at", json!([2900000, 3000000])),
        ("/pads/0/at", json!([2800000, 3000000])),
    ] {
        let mut src = fixture();
        *src.pointer_mut(path).unwrap() = value;
        let input = decode(src);
        assert!(input.validate().is_err(), "{path}");
        assert!(Engine::new(input).is_err(), "{path}");
    }
    let mut src = fixture();
    src["components"][0]["net_tie"]
        .as_object_mut()
        .unwrap()
        .remove("footprint_id")
        .unwrap();
    assert!(serde_json::from_value::<Input>(src).is_err());
    let mut src = fixture();
    src["components"][0]["jumper_pad_groups"] = json!([[id(1), id(2)]]);
    assert!(decode(src).validate().is_err());
    let mut src = fixture();
    let c = src["components"][0].clone();
    src["components"].as_array_mut().unwrap().push(c);
    assert!(decode(src).validate().is_err());
}

#[test]
fn back_copper_and_reversed_winding_use_only_their_own_side() {
    let mut src = fixture();
    for pad in src["pads"].as_array_mut().unwrap() {
        pad["layers"] = json!(["B.Cu"]);
    }
    src["graphics"][0]["layer"] = json!("B.Cu");
    src["graphics"][0]["shape"]["outer"]
        .as_array_mut()
        .unwrap()
        .reverse();
    let e = engine(src);
    assert!(e.legal_edge_on_layer(1, "B.Cu", A, L).unwrap());
    assert!(!e.legal_edge_on_layer(1, "B.Cu", B, R).unwrap());
    assert!(e.legal_edge_on_layer(2, "B.Cu", B, R).unwrap());
    assert!(e.legal_edge_on_layer(3, "F.Cu", A, R).unwrap());
}

#[test]
fn rotated_half_nm_midpoint_requires_contact_without_tolerance() {
    let mut src = fixture();
    src["graphics"][0]["shape"]["outer"] = json!([
        [3070711, 2929290],
        [5070710, 4929289],
        [4929289, 5070710],
        [2929290, 3070711]
    ]);
    src["pads"][1]["at"] = json!([5000000, 5000000]);
    let e = engine(src.clone());
    assert!(e
        .edge_clears_artwork(1, 0, [2000000, 2000000], L, 200000)
        .unwrap());
    assert!(e
        .edge_clears_artwork(2, 0, [6000000, 6000000], [5000000, 5000000], 200000)
        .unwrap());
    assert!(!e
        .edge_clears_artwork(1, 0, [2000000, 2000000], [3100000, 3100000], 200000)
        .unwrap());
    src["pads"][0]["at"] = json!([2900000, 2900000]);
    assert!(decode(src).validate().is_err());
}

#[test]
fn compound_and_offset_terminals_require_positive_overlap() {
    let mut src = fixture();
    src["pads"][0]["at"] = json!([2800000, 3000000]);
    src["pads"][0]["shape"] = json!({"kind":"union","shapes":[
        {"kind":"circle","radius_nm":100000},
        {"kind":"convex_polygon","vertices":[[2800000,2950000],[3100000,2950000],
              [3100000,3050000],[2800000,3050000]]}]});
    let e = engine(src.clone());
    // No clearance exception for the compound member even with a valid contact.
    assert!(!e.edge_clears_artwork(1, 0, A, L, 100000).unwrap());
    assert!(e.edge_clears_artwork(2, 0, B, R, 200000).unwrap());
    for i in [1, 2] {
        src["pads"][0]["shape"]["shapes"][1]["vertices"][i][0] = json!(3000000);
    }
    assert!(decode(src).validate().is_err());
}

#[test]
fn omitted_layers_inherit_the_routing_layer_only() {
    let mut v = fixture();
    for pad in v["pads"].as_array_mut().unwrap() {
        pad.as_object_mut().unwrap().remove("layers");
    }
    assert!(engine(v.clone()).legal_edge(1, A, L).unwrap());
    v["graphics"][0]["layer"] = json!("B.Cu");
    assert!(decode(v).validate().is_err());
}

#[test]
fn a_clearance_only_approach_cannot_project_past_the_member_disk() {
    let mut v = fixture();
    for row in v["graphics"][0]["shape"]["outer"].as_array_mut().unwrap() {
        row[1] = json!(if row[1].as_i64().unwrap() < 3000000 {
            2800000
        } else {
            3200000
        });
    }
    let e = engine(v);
    assert!(e
        .edge_clears_artwork(1, 0, [2000000, 3000000], [2900000, 3000000], 100000)
        .unwrap());
    assert!(!e
        .edge_clears_artwork(1, 0, [2000000, 3100001], [2900000, 3100001], 100000)
        .unwrap());
}
