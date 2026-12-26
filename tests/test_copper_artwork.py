"""Native KiCad artwork controls outside campaign scoring."""

import json
import sys
from types import SimpleNamespace

import pcbnew
import pytest

from lab import copper_artwork as artwork


def xy(x, y):
    return pcbnew.VECTOR2I(x * 1_000_000, y * 1_000_000)


def save(board, path):
    assert pcbnew.SaveBoard(str(path), board, aSkipSettings=True)
    return path


def text(owner, layer, content):
    item = pcbnew.PCB_TEXT(owner)
    item.SetLayer(layer)
    item.SetText(content)
    item.SetPosition(xy(11, 12))
    owner.Add(item)
    return item


def uid(item):
    return item.m_Uuid.AsString()


@pytest.fixture
def layout(tmp_path):
    board = pcbnew.BOARD()
    board.SetCopperLayerCount(4)
    legend = text(board, pcbnew.F_Cu, 'trim (1) "A"')
    back = text(board, pcbnew.B_Cu, 'trim (1) "A"')
    box = pcbnew.PCB_TEXTBOX(board)
    box.SetText("fill")
    box.SetLayer(pcbnew.F_Cu)
    box.SetStart(xy(3, 2))
    box.SetEnd(xy(17, 15))
    board.Add(box)
    arc = pcbnew.PCB_SHAPE(board)
    arc.SetShape(pcbnew.SHAPE_T_ARC)
    arc.SetArcGeometry(xy(0, 0), xy(4, 1), xy(8, 0))
    arc.SetWidth(100_000)
    arc.SetLayer(pcbnew.In1_Cu)
    board.Add(arc)
    silk = text(board, pcbnew.F_SilkS, "assembly")
    footprint = pcbnew.FOOTPRINT(board)
    footprint.SetReference("J7")
    board.Add(footprint)
    footprint.SetPosition(xy(23, 9))
    footprint.Reference().SetLayer(pcbnew.F_Cu)
    copper = text(footprint, pcbnew.B_Cu, "rear")
    source = save(board, tmp_path / "source.kicad_pcb")
    return SimpleNamespace(
        src=source, dst=tmp_path / "result.kicad_pcb", board=board, front=legend, back=back,
        box=box, arc=arc, silk=silk, fp=footprint, rear=copper,
    )


def test_untouched_save_and_route_additions_preserve_artwork(layout):
    layout.silk.SetText("new legend")
    track = pcbnew.PCB_TRACK(layout.board)
    track.SetStart(xy(15, 18))
    track.SetEnd(xy(19, 18))
    track.SetWidth(220_000)
    layout.board.Add(track)
    save(layout.board, layout.dst)
    prior = {p.name: p.read_bytes() for p in layout.src.parent.iterdir()}
    result = artwork.audit(layout.src, layout.dst)
    assert result["preserved"] and result["differences"] == []
    assert result["original_count"] == result["routed_count"] == 6
    assert prior == {p.name: p.read_bytes() for p in layout.src.parent.iterdir()}


def test_copper_text_moved_to_silk_is_not_a_pass(layout, monkeypatch, capsys):
    layout.front.SetLayer(pcbnew.F_SilkS)
    layout.back.SetLayer(pcbnew.B_SilkS)
    save(layout.board, layout.dst)
    monkeypatch.setattr(sys, "argv", ["audit", str(layout.src), str(layout.dst)])
    assert artwork.main() == 1
    report = json.loads(capsys.readouterr().out)
    assert not report["preserved"] and report["routed_count"] == 4
    assert {x["uuid"] for x in report["differences"]} == {uid(layout.front), uid(layout.back)}
    assert all(x["changes"] == ["layer"] for x in report["differences"])


@pytest.mark.parametrize("edit", [
    "text", "position", "knockout", "box", "arc", "stroke", "field", "footprint_text",
])
def test_same_layer_edits(layout, edit):
    if edit == "text":
        layout.front.SetText('trim (1) "B"')
    elif edit == "position":
        layout.front.Move(xy(1, 0))
    elif edit == "knockout":
        layout.front.SetIsKnockout(True)
    elif edit == "box":
        layout.box.SetText("full")
    elif edit == "arc":
        layout.arc.SetArcGeometry(xy(0, 0), xy(4, 2), xy(8, 0))
    elif edit == "stroke":
        layout.arc.SetWidth(110_000)
    elif edit == "field":
        layout.fp.SetReference("J8")
    else:
        layout.rear.SetText("Rear")
    result = artwork.audit(layout.src, save(layout.board, layout.dst))
    assert not result["preserved"]
    diff, = result["differences"]
    assert diff["changes"] == ["object"] and diff["from"] == diff["to"]


def test_footprint_transform_is_part_of_artwork_identity(layout):
    layout.fp.Move(xy(1, 2))
    result = artwork.audit(layout.src, save(layout.board, layout.dst))
    assert {d["uuid"] for d in result["differences"]} == {uid(layout.rear), uid(layout.fp.Reference())}
    assert all("owner" in d["changes"] for d in result["differences"])


def test_identical_replacement_still_changes_identity(layout):
    layout.board.Remove(layout.front)
    replacement = text(layout.board, pcbnew.F_Cu, layout.front.GetText())
    result = artwork.audit(layout.src, save(layout.board, layout.dst))
    assert {d["uuid"]: d["changes"] for d in result["differences"]} == {
        uid(layout.front): ["removed"], uid(replacement): ["added"],
    }


def test_new_copper_from_non_copper_is_reported(layout):
    layout.silk.SetLayer(pcbnew.F_Cu)
    result = artwork.audit(layout.src, save(layout.board, layout.dst))
    diff, = result["differences"]
    assert diff["uuid"] == uid(layout.silk) and diff["to"] == "F.Cu"
    assert result["routed_count"] == result["original_count"] + 1


def test_empty_native_boards_have_no_copper_artwork(tmp_path):
    board = pcbnew.BOARD()
    path = save(board, tmp_path / "bare.kicad_pcb")
    result = artwork.audit(path, path)
    assert result["preserved"] and result["original_count"] == 0


def test_unmodified_variable_can_render_different_copper(tmp_path):
    board = pcbnew.BOARD()
    fp = pcbnew.FOOTPRINT(board)
    board.Add(fp)
    fp.SetReference("J1")
    label = text(fp, pcbnew.F_Cu, "${REFERENCE}")
    src = save(board, tmp_path / "source.kicad_pcb")
    fp.SetReference("J2")
    dst = save(board, tmp_path / "result.kicad_pcb")
    result = artwork.audit(src, dst)
    diff, = result["differences"]
    assert diff["uuid"] == uid(label) and diff["changes"] == ["shown_text"]


def test_missing_native_identity_is_inconclusive(layout):
    layout.src.write_bytes(layout.src.read_bytes().replace(f'(uuid "{uid(layout.front)}")'.encode(), b""))
    with pytest.raises(ValueError, match="unstable"):
        artwork.audit(layout.src, layout.src)


def test_duplicate_uuid_is_ambiguous(layout, monkeypatch):
    # The native board refuses to bind two items to the same UUID.
    monkeypatch.setattr(artwork, "_items", lambda _: [(layout.front, None), (layout.front, None)])
    with pytest.raises(ValueError, match="duplicate drawing UUID"):
        artwork._index(layout.board)


def test_writer_omission_cannot_pass_as_empty_artwork(layout, monkeypatch):
    monkeypatch.setattr(artwork, "design", lambda _: [])
    with pytest.raises(ValueError, match="lost copper artwork"):
        artwork.audit(layout.src, layout.src)


def test_polygon_vertex_can_change_inside_unchanged_bounds(tmp_path):
    board = pcbnew.BOARD()
    polygon = pcbnew.PCB_SHAPE(board)
    polygon.SetShape(pcbnew.SHAPE_T_POLY)
    polygon.SetLayer(pcbnew.B_Cu)
    polygon.SetFilled(True)
    board.Add(polygon)

    def write(name, notch):
        points = [(0, 0), (6, 0), (6, 6), (3, notch), (0, 6)]
        shape = pcbnew.SHAPE_POLY_SET()
        outline = shape.NewOutline()
        for x, y in points:
            shape.Append(1_000_000 * x, 1_000_000 * y, outline)
        polygon.SetPolyShape(shape)
        return save(board, tmp_path / name)

    original = write("source.kicad_pcb", 4)
    routed = write("result.kicad_pcb", 3)
    diff, = artwork.audit(original, routed)["differences"]
    assert diff["changes"] == ["object"] and diff["uuid"] == uid(polygon)


def test_failure_is_distinct_from_a_valid_mismatch(layout, monkeypatch, capsys):
    save(layout.board, layout.dst)
    monkeypatch.setattr(artwork, "design", lambda _: [])
    monkeypatch.setattr(sys, "argv", ["audit", str(layout.src), str(layout.dst)])
    with pytest.raises(SystemExit) as error:
        artwork.main()
    assert error.value.code == 2
    streams = capsys.readouterr()
    assert not streams.out and "lost copper artwork" in streams.err
