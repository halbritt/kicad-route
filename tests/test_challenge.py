from copy import deepcopy
from types import SimpleNamespace

import pytest

from lab import challenge as c, panel_bridge


def test_mapping_requires_holes_and_conductive_pads_separately():
    def pad(uid, net, kind, layer=c.pcbnew.F_Cu):
        return SimpleNamespace(m_Uuid=SimpleNamespace(AsString=lambda: uid), GetNetname=lambda: net,
                               GetAttribute=lambda: kind, GetNumber=lambda: "",
                               GetLayerSet=lambda: SimpleNamespace(Seq=lambda: [layer]))

    board = SimpleNamespace(GetPads=lambda: [pad("p1", "n", c.pcbnew.PAD_ATTRIB_SMD),
                                            pad("p2", "", c.pcbnew.PAD_ATTRIB_NPTH),
                                            pad("p3", "", c.pcbnew.PAD_ATTRIB_SMD, c.pcbnew.F_Paste)])
    request = dict(nets=[dict(id=0, name=""), dict(id=1, name="n")],
                   pads=[dict(id="p1", net=1)], holes=[dict(id="p2", net=0)])
    c.check_mapping(request, board)
    for key in ("pads", "holes"):
        for changed in ([], request[key] * 2, [dict(id="p2", net=1)]):
            with pytest.raises(ValueError, match="mapping differs"):
                c.check_mapping({**request, key: changed}, board)


def test_class_width_is_checked_on_generated_copper(tmp_path):
    board = tmp_path / "board.kicad_pcb"
    project = board.with_suffix(".kicad_pro")
    levels = dict.fromkeys(("track_width", "clearance", "unconnected_items", "shorting_items"), "error")
    c.grade._write(project, {"board": {"design_settings": {"rules": {"min_track_width": 0.1},
                                                            "rule_severities": levels}}})
    request = dict(project_rules=project.read_text(),
                   board_design_settings=dict(min_track_width_nm=100000,
                                              netclasses=[dict(name="Default", track_width_nm=200000)]))
    track = SimpleNamespace(GetNetname=lambda: "some", GetWidth=lambda: 200000)
    assert c.check_rules(request, board, [track]) == (100000, {"200000": 1})
    track.GetWidth = lambda: 150000
    with pytest.raises(ValueError, match="class mismatch"):
        c.check_rules(request, board, [track])
    project.write_text("{}")
    with pytest.raises(ValueError, match="project rules"):
        c.check_rules(request, board, [track])


def test_missing_permissions_and_strata_do_not_count(tmp_path):
    row = c.qualify(dict(name="x", origin="upstream", family="a", license="unknown",
                         review="pending", permitted_use="unknown", stratum="zone"),
                    {}, {}, None, tmp_path / "result")
    assert row["exclusions"] and not row["attempts"]
    sibling = dict(case={"family": "a", "stratum": "mixed"}, exclusions=[])
    stats = c.coverage([row, sibling, deepcopy(sibling)])
    assert stats["mixed"] == {"families": 1, "remaining": 2}
    assert stats["zone"] == {"families": 0, "remaining": 3}
    with pytest.raises(ValueError, match="authentic"):
        c.check_stratum(dict(stratum="protected", transform="strip_routes"), dict(existing=8))


def test_qualification_counts_repeats_and_requires_equivalence(tmp_path, monkeypatch):
    monkeypatch.setattr(c, "provenance", lambda *a: {"zones": 2})
    monkeypatch.setattr(c, "audit_output", lambda *a: {"opens": 0})
    hashes = iter(["a", "b"])
    monkeypatch.setattr(c.discovery, "screen", lambda *a: dict(admitted=True, outcome="complete",
                                                                request_sha256=next(hashes),
                                                                identity={"files": {}}))
    result = c.qualify({"stratum": "zone", "files": {}}, {}, {}, None, tmp_path / "result")
    assert len(result["attempts"]) == 2
    assert result["exclusions"] == ["unstable repeats"]


def test_four_way_bridge_keeps_attrition_and_rejects_request_drift():
    def panel(rev, name):
        measure = dict(status="complete", identity="same", request_sha256="pin",
                       work=900, expansions=50, wall_s=2,
                       audit=dict(checkpoint=False, opens=0, introduced_errors=0, track_length_mm=10, vias=1))
        return dict(tools=dict(revision=rev, sha256=dict(engine=rev)), rows=[
            dict(case=dict(name=name), exclusions=[], attempts=[measure, measure]),
            dict(case=dict(name="refusal"), exclusions=["unsupported"]),
        ])

    four = [panel(rev, name) for name in ("old", "new") for rev in ("a", "b")]
    four[-1]["rows"][0]["attempts"][0]["work"] -= 10
    output = panel_bridge.bridge(*four)
    assert output["old"][0]["deltas"]["work"] == 0
    assert output["new"][0]["deltas"]["work"] == -10
    assert output["new"][1]["deltas"] is None
    four[-1]["rows"][0]["attempts"][0]["request_sha256"] = "changed"
    with pytest.raises(ValueError, match="request"):
        panel_bridge.bridge(*four)
