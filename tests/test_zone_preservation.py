"""Independent checks of stock and engine zone definitions."""

import json
import sys

import pcbnew
import pytest

from lab import zone_preservation as audit


def save(board, path):
    assert pcbnew.SaveBoard(str(path), board, aSkipSettings=True)
    return path


def zone(board, owner=None):
    parent = board if owner is None else owner
    item = pcbnew.ZONE(parent)
    item.SetLayer(pcbnew.F_Cu)
    if owner is None:
        item.SetNet(board.FindNet("GND"))
    else:
        item.SetIsRuleArea(True)
        item.SetDoNotAllowVias(True)
    item.SetZoneName("test pour")
    item.SetLocalClearance(250_000)
    outline = item.Outline()
    outline.NewOutline()
    for x, y in [(0, 0), (12, 0), (12, 8), (0, 8)]:
        outline.Append(pcbnew.FromMM(x), pcbnew.FromMM(y))
    parent.Add(item)
    return item


@pytest.fixture
def board():
    doc = pcbnew.BOARD()
    for name in ("GND", "VCC"):
        doc.Add(pcbnew.NETINFO_ITEM(doc, name))
    return doc


def test_added_pour_and_unmodified_inputs(board, tmp_path, monkeypatch, capsys):
    source = save(board, tmp_path / "source.kicad_pcb")
    zone(board)
    target = save(board, tmp_path / "routed.kicad_pcb")
    before = {p.name: p.read_bytes() for p in tmp_path.iterdir()}
    monkeypatch.setattr(sys, "argv", ["audit", str(source), str(target)])
    assert audit.main() == 1
    report = json.loads(capsys.readouterr().out)
    assert not report["preserved"] and report["original_sha256"] != report["routed_sha256"]
    assert report["zones"]["original"] == 0 and report["zones"]["routed"] == 1
    added, = report["zones"]["added"]
    assert added["net"] == "GND" and added["layers"] == ["F.Cu"]
    assert not report["rule_areas"]["added"]
    assert before == {p.name: p.read_bytes() for p in tmp_path.iterdir()}


def test_duplicate_definitions_retain_multiplicity(board, tmp_path):
    zone(board)
    one = save(board, tmp_path / "one.kicad_pcb")
    zone(board)
    two = save(board, tmp_path / "two.kicad_pcb")
    lost = audit.audit(two, one)
    assert not lost["preserved"] and len(lost["zones"]["removed"]) == 1
    assert not lost["zones"]["added"]


@pytest.mark.parametrize("edit", ["priority", "net", "clearance", "outline", "layer"])
def test_modified_definitions(board, tmp_path, edit):
    area = zone(board)
    source = save(board, tmp_path / "before.kicad_pcb")
    if edit == "priority":
        area.SetAssignedPriority(2)
    elif edit == "net":
        area.SetNet(board.FindNet("VCC"))
    elif edit == "clearance":
        area.SetLocalClearance(400_000)
    elif edit == "outline":
        area.Move(pcbnew.VECTOR2I(0, 300_000))
    else:
        area.SetLayer(pcbnew.B_Cu)
    report = audit.audit(source, save(board, tmp_path / "after.kicad_pcb"))
    assert not report["preserved"]
    assert len(report["zones"]["removed"]) == len(report["zones"]["added"]) == 1
    assert report["zones"]["removed"] != report["zones"]["added"]


@pytest.mark.parametrize("footprint", [False, True])
def test_rule_area_changes_are_separate(board, tmp_path, footprint):
    owner = pcbnew.FOOTPRINT(board) if footprint else board
    if footprint:
        owner.SetReference("U3")
        board.Add(owner)
    area = zone(board, owner)
    source = save(board, tmp_path / "original.kicad_pcb")
    area.SetDoNotAllowVias(False)
    area.SetDoNotAllowTracks(True)
    report = audit.audit(source, save(board, tmp_path / "candidate.kicad_pcb"))
    assert not report["preserved"] and report["zones"]["routed"] == 0
    old, = report["rule_areas"]["removed"]
    new, = report["rule_areas"]["added"]
    assert old["no_vias"] and not new["no_vias"]
    assert new["owner"]["kind"] == ("footprint" if footprint else "board")


def test_fill_state_and_generated_teardrops_do_not_change_definition(board, tmp_path, monkeypatch):
    zone(board)
    original = save(board, tmp_path / "original.kicad_pcb")
    real = audit.extract

    def refilled(path, out):
        real(path, out)
        if path != original:
            data = json.loads(out.read_text())
            data["zones"][0]["filled"] = not data["zones"][0]["filled"]
            data["teardrop_zones"] += 1
            out.write_text(json.dumps(data))

    monkeypatch.setattr(audit, "extract", refilled)
    match = audit.audit(original, save(board, tmp_path / "after.kicad_pcb"))
    assert match["preserved"]
    assert match["teardrops"] == {"original": 0, "routed": 1}


def test_incomplete_area_extraction_is_not_a_match(board, tmp_path, monkeypatch):
    source = save(board, tmp_path / "empty.kicad_pcb")
    real = audit.extract

    def incomplete(path, out):
        real(path, out)
        data = json.loads(out.read_text())
        data["rule_areas_status"] = "NOT_RUN"
        out.write_text(json.dumps(data))

    monkeypatch.setattr(audit, "extract", incomplete)
    with pytest.raises(ValueError, match="rule.area"):
        audit.audit(source, source)


def test_empty_and_route_only_pass(board, tmp_path, monkeypatch, capsys):
    source = save(board, tmp_path / "source.kicad_pcb")
    track = pcbnew.PCB_TRACK(board)
    track.SetStart(pcbnew.VECTOR2I(0, 0))
    track.SetEnd(pcbnew.VECTOR2I(0, 500_000))
    track.SetWidth(200_000)
    board.Add(track)
    target = save(board, tmp_path / "target.kicad_pcb")
    monkeypatch.setattr(sys, "argv", ["audit", str(source), str(target)])
    assert audit.main() == 0
    assert json.loads(capsys.readouterr().out)["preserved"]


def test_audit_rejects_mismatched_snapshot_digest(board, tmp_path, monkeypatch):
    source = save(board, tmp_path / "board.kicad_pcb")
    real = audit.extract

    def stale(path, out):
        real(path, out)
        data = json.loads(out.read_text())
        data["sha256"] = "0" * 64
        out.write_text(json.dumps(data))

    monkeypatch.setattr(audit, "extract", stale)
    with pytest.raises(RuntimeError, match="changed while reading"):
        audit.audit(source, source)


def test_invalid_input_is_distinct_from_zone_changes(board, tmp_path, monkeypatch, capsys):
    source = save(board, tmp_path / "source.kicad_pcb")
    missing = tmp_path / "missing.kicad_pcb"
    monkeypatch.setattr(sys, "argv", ["audit", str(source), str(missing)])
    with pytest.raises(SystemExit) as failure:
        audit.main()
    assert failure.value.code == 2
    assert not capsys.readouterr().out
