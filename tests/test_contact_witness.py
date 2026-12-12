import pytest

from lab import contact_witness as witness
from tools import rust_engine_kicad as bridge


def test_exact_squared_distance_handles_interior_projection_endpoints_and_degenerate_segment():
    d = witness.distance_squared
    assert d((2, 2), (0, 0), (4, 0)) == (64, 16)
    assert d((0, 4), (1, 0), (1, 0)) == (17, 1)
    assert d((7, 4), (0, 0), (4, 0)) == (25, 1)


def test_concave_cut_and_stroke_do_not_justify_corner_only_containment():
    outer = [(0, 0), (100, 0), (100, 100), (56, 100),
             (56, 35), (44, 35), (44, 100), (0, 100)]
    box = (15, 30, 85, 70)
    assert not witness.covered(box, outer, 2)[0]
    rect = outer[:3] + [(0, 100)]
    assert witness.covered(box, rect, 0)[0]
    assert witness.covered((-1, 20, 35, 65), rect[::-1], 8)[0]
    assert not witness.covered((-6, 20, 35, 65), rect, 8)[0]


@pytest.mark.parametrize("name", sorted(witness.CONTROLS))
def test_control_round_trips_native_shapes_and_net_ownership(tmp_path, name):
    project = tmp_path / "source.kicad_pro"
    project.write_text("{}")
    edge, angle, same, _ = witness.CONTROLS[name]
    board = witness.control(tmp_path / name, project, edge, angle, same, 50000)
    request = bridge.export_board(board)
    obstacle, = request["graphics"]
    pad = next(p for p in request["pads"] if p["footprint_ref"] == "J1")
    assert pad["local_clearance_nm"] == 50000
    assert pad["shape"]["kind"] == ("convex_polygon" if angle else "rect")
    assert (pad["net"] == obstacle["net"]) == same
    assert witness.certificate(pad, obstacle)["proved"] == name.endswith("covered")
    assert project.read_bytes() == board.with_suffix(".kicad_pro").read_bytes()


def test_guard_identity_is_separate_from_a_generic_search_failure():
    assert not witness.refusal({"reason": "frontier exhausted"})
    reason = "isolated surface pad a (P, net 3) is enclosed by foreign copper polygon b on F.Cu"
    assert witness.refusal({"reason": reason}).groups() == ("a", "b")
