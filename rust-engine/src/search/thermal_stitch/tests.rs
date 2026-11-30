use super::*;
use crate::model::Input;
use serde_json::json;

const MM: i64 = 1_000_000;

fn rectangle(left: i64, right: i64) -> [[i64; 2]; 4] {
    [
        [left * MM, MM],
        [right * MM, MM],
        [right * MM, 6 * MM],
        [left * MM, 6 * MM],
    ]
}

#[test]
fn bridges_a_single_pad_to_shared_fill_only_on_an_allowed_signal_layer() {
    let zone = "60000000-0000-4000-8000-000000000000";
    let pad = |id, x, y| {
        json!({
            "id":format!("10000000-0000-4000-8000-{id:012}"), "net":1,
            "at":[x*MM,y*MM], "layers":["B.Cu"], "shape":{"kind":"circle","radius_nm":300_000}
        })
    };
    let request = json!({
        "version":1, "source_id":"a".repeat(64), "layer":"F.Cu", "layers":["F.Cu","B.Cu"],
        "bounds":{"min":[0,0],"max":[12*MM,8*MM]},
        "rules":{"width_nm":200000,"clearance_nm":200000,"grid_nm":200000,"edge_clearance_nm":0},
        "nets":[{"id":1,"name":"PLANE"}], "pads":[pad(1,3,3),pad(2,7,2),pad(3,7,5)],
        "tracks":[], "max_expansions":10000,
        "zones":[{"id":zone,"net":1,"layers":["B.Cu"],"outer":rectangle(1,10),
            "filled":true,"refillable":true,"min_thickness_nm":200000,"connection":"thermal",
            "thermal_gap_nm":200000,"thermal_spoke_width_nm":200000,
            "layer_fills":[{"layer":"B.Cu","polygons":[{"outer":rectangle(1,4)},{"outer":rectangle(5,10)}]}]}]
    });
    for (allowed, count) in [(vec!["F.Cu", "B.Cu"], 1), (vec!["B.Cu"], 0)] {
        let mut data = request.clone();
        data["routing_options"] = json!({"layer_policy":{"signal_layers":allowed}});
        let input: Input = serde_json::from_value(data).unwrap();
        let reported = [(zone.to_owned(), input.pads[0].id.clone())].into();
        let mut engine = Engine::new(input).unwrap();
        engine
            .operation(|tx| stitch(tx.engine, &reported, &mut 0))
            .unwrap();
        let tracks: Vec<_> = engine.copper.generated().collect();
        assert_eq!(tracks.len(), count);
        assert_eq!(engine.copper.generated_vias().count(), 2 * count);
        if let [track] = tracks.as_slice() {
            assert_eq!(track.layer, "F.Cu");
            assert!(track.start[0] <= 4 * MM && track.end[0] >= 5 * MM);
        }
    }
}
