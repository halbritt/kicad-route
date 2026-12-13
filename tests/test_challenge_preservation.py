"""Real KiCad save/load controls for the isolated challenge checkpoint."""
import pytest
import pcbnew

from lab import challenge as c


@pytest.fixture
def checkpoint(tmp_path):
    source = tmp_path / "source.kicad_pcb"
    raw = tmp_path / "raw.kicad_pcb"
    board = pcbnew.BOARD()
    for name in ("SIG", "ALT"):
        board.Add(pcbnew.NETINFO_ITEM(board, name))
    fp = pcbnew.FOOTPRINT(board)
    board.Add(fp)
    fp.SetReference("J1")
    for n in range(3):
        pad = pcbnew.PAD(fp)
        fp.Add(pad)
        pad.SetPosition(pcbnew.VECTOR2I(2000000 * (n + 1), 5000000))
        pad.SetSize(pcbnew.VECTOR2I(1000000, 1000000))
        if n < 2:
            pad.SetAttribute(pcbnew.PAD_ATTRIB_NPTH)
            pad.SetDrillSize(pcbnew.VECTOR2I(500000, 500000))
            pad.SetLayerSet(pcbnew.PAD.UnplatedHoleMask())
        else:
            pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
            pad.SetNumber("1")
            pad.SetLayerSet(pcbnew.PAD.SMDMask())
            pad.SetNet(board.FindNet("SIG"))
    assert pcbnew.SaveBoard(str(raw), board, True)
    text = raw.read_bytes()
    assert text.count(b'(layers "*.Cu" "*.Mask")') == 2
    # Two distinct source masks must stay distinct even on the same footprint.
    source.write_bytes(text.replace(b'(layers "*.Cu"', b'(layers "F&B.Cu"', 1))
    loaded = pcbnew.LoadBoard(str(source))
    trace = pcbnew.PCB_TRACK(loaded)
    trace.SetStart(pcbnew.VECTOR2I(6000000, 5000000))
    trace.SetEnd(pcbnew.VECTOR2I(8000000, 5000000))
    trace.SetNet(loaded.FindNet("SIG"))
    trace.SetWidth(200000)
    loaded.Add(trace)
    assert pcbnew.SaveBoard(str(raw), loaded, True)
    return source, raw


def test_checkpoint_preserves_both_masks_and_generated_trace(checkpoint):
    source, raw = checkpoint
    inputs = source.read_bytes(), raw.read_bytes()
    exact = c.grade._geometry(source)
    assert c.grade._geometry(raw) != exact
    result = c.preserve_checkpoint(source, raw)
    assert c.grade._geometry(result) == exact
    assert (source.read_bytes(), raw.read_bytes()) == inputs
    assert result.read_bytes().replace(b'"F&B.Cu"', b'"*.Cu"') == inputs[1]
    assert c.preserve_checkpoint(source, result) == result


@pytest.mark.parametrize("change", ["layer", "pad", "footprint", "net", "stackup", "mask"])
def test_checkpoint_rejects_other_edits(checkpoint, change):
    source, raw = checkpoint
    board = pcbnew.LoadBoard(str(raw))
    signal = next(p for p in board.GetPads() if p.GetNumber() == "1")
    if change == "layer":
        layers = signal.GetLayerSet()
        layers.AddLayer(pcbnew.B_Cu)
        signal.SetLayerSet(layers)
    elif change == "pad":
        signal.Move(pcbnew.VECTOR2I(10000, 0))
    elif change == "footprint":
        next(iter(board.GetFootprints())).Move(pcbnew.VECTOR2I(0, 10000))
    elif change == "net":
        signal.SetNet(board.FindNet("ALT"))
    elif change == "stackup":
        board.SetCopperLayerCount(4)
    elif change == "mask":
        # Removing an outer mask opening is not a wildcard conversion.
        pad = next(p for p in board.GetPads() if p.GetAttribute() == pcbnew.PAD_ATTRIB_NPTH)
        layers = pcbnew.LSET()
        for layer in (pcbnew.F_Cu, pcbnew.B_Cu, pcbnew.B_Mask):
            layers.AddLayer(layer)
        pad.SetLayerSet(layers)
    assert pcbnew.SaveBoard(str(raw), board, True)
    assert c.grade._geometry(source) != c.grade._geometry(raw)
    with pytest.raises(ValueError, match="checkpoint"):
        c.preserve_checkpoint(source, raw)


def test_unknown_writer_format_is_not_repaired(checkpoint):
    source, raw = checkpoint
    data = raw.read_bytes().replace(b'(layers "*.Cu" "*.Mask")', b'(layers  "*.Cu" "*.Mask")')
    raw.write_bytes(data)
    with pytest.raises(ValueError, match="fields missing or ambiguous"):
        c.preserve_checkpoint(source, raw)
    assert raw.read_bytes() == data


def test_completed_output_never_uses_checkpoint_repair(checkpoint, tmp_path, monkeypatch):
    source, raw = checkpoint
    case = tmp_path / "case"
    (case / "native/input").mkdir(parents=True)
    (case / "native/input" / source.name).write_bytes(source.read_bytes())
    (case / "native/routed").mkdir()
    (case / "native/routed" / source.name).write_bytes(raw.read_bytes())
    (case / "native/request.json").write_text("{}")
    monkeypatch.setattr(c, "check_mapping", lambda *_: None)
    monkeypatch.setattr(c, "preserve_checkpoint", lambda *_: pytest.fail("changed completed output"))
    row = dict(complete=True, geometry_ok=False, identity={"files": {"board": {"name": source.name}}})
    with pytest.raises(ValueError, match="unsafe physical grade"):
        c.audit_output({}, row, None, case)
