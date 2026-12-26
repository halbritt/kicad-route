use super::{Engine, Failure};
use crate::model::Input;
use std::collections::BTreeSet;

pub(super) fn input() -> Input {
    let mut input: Input = serde_json::from_slice(include_bytes!(
        "../../tests/fixtures/multiterminal-native-two-nets.json"
    ))
    .unwrap();
    input.layers = vec!["F.Cu".to_owned(), "B.Cu".to_owned()];
    input.pads.clear();
    input.project_rules = Some(
        serde_json::json!({
            "meta": {"version":3},
            "board": {"design_settings": {"rules": {
                "min_via_diameter":0.5, "min_through_hole_diameter":0.25,
                "min_hole_to_hole":0.1, "allow_blind_buried_vias":false,
                "allow_microvias":false
            }}},
            "net_settings": {"classes":[{"name":"Default","track_width":0.25,
                "clearance":1.0,"via_diameter":0.5,"via_drill":0.25}]}
        })
        .to_string(),
    );
    input
}

pub(super) fn check_stitch(
    stitch: fn(&mut Engine, &mut u64, u64, &BTreeSet<u32>) -> Result<(), Failure>,
) {
    use crate::model::{Via, ViaKind};
    let mut board = input();
    let track = board.tracks.remove(0);
    let shape = [
        [2_000_000, 2_000_000],
        [18_000_000, 2_000_000],
        [18_000_000, 18_000_000],
        [2_000_000, 18_000_000],
    ];
    board.zones.push(
        serde_json::from_value(serde_json::json!({
            "id":"00000000-0000-4000-8000-000000000015","net":track.net,
            "layers":["F.Cu","B.Cu"],"connection":"solid","refillable":true,"filled":true,
            "outer":shape,"layer_fills":[
               {"layer":"F.Cu","polygons":[{"outer":shape}]},
               {"layer":"B.Cu","polygons":[{"outer":shape}]}
            ]
        }))
        .unwrap(),
    );
    let via = Via {
        id: track.id,
        net: track.net,
        at: [10_000_000, 10_000_000],
        diameter_nm: 500_000,
        drill_nm: 250_000,
        start_layer: "F.Cu".into(),
        end_layer: "B.Cu".into(),
        kind: ViaKind::Through,
        locked: true,
    };
    for existing in [false, true] {
        let mut q = board.clone();
        if existing {
            q.vias.push(via.clone());
        }
        let mut e = Engine::new(q).unwrap();
        let mut states = 0;
        e.transaction(|tx| stitch(tx.engine, &mut states, 500, &BTreeSet::from([via.net])))
            .unwrap();
        assert_eq!(e.copper.generated_vias().count(), usize::from(!existing));
        assert_eq!(e.copper.input_vias().len(), usize::from(existing));
        assert_eq!(states == 0, existing);
    }
}
