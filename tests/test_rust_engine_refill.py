"""A four-layer plane cut must survive the native validation diagnostics."""
import json

import pcbnew
import pytest

from tests.test_rust_engine_native import (
    _add_rect_outline, _built_rust_engine, guarded_cli, native_board,
)


def _plane_cut(native_board):
    board = pcbnew.LoadBoard(str(native_board))
    board.SetCopperLayerCount(4)
    anchor, = board.GetTracks()
    anchor.SetStart(pcbnew.VECTOR2I(10_000_000, 12_000_000))
    ground = pcbnew.FOOTPRINT(board)
    ground.SetReference('J3')
    ground.SetPosition(anchor.GetStart())
    board.Add(ground)
    pad = pcbnew.PAD(ground)
    pad.SetNumber('1')
    pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
    pad.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
    pad.SetSize(pcbnew.VECTOR2I(1_000_000, 1_000_000))
    pad.SetPosition(anchor.GetStart())
    pad.SetLayerSet(next(iter(board.GetPads())).GetLayerSet())
    pad.SetNet(anchor.GetNet())
    ground.Add(pad)
    zone = pcbnew.ZONE(board)
    zone.SetLayer(pcbnew.F_Cu)
    zone.SetNet(anchor.GetNet())
    zone.SetIslandRemovalMode(pcbnew.ISLAND_REMOVAL_MODE_NEVER)
    _add_rect_outline(zone.Outline(), 8_000_000, 4_000_000, 12_000_000, 17_000_000)
    board.Add(zone)
    return board, zone


def test_fill_isolated_by_foreign_track(native_board, tmp_path, guarded_cli):
    run, _ = guarded_cli
    board, zone = _plane_cut(native_board)
    assert pcbnew.SaveBoard(str(native_board), board)
    original = native_board.read_bytes()

    def drc(path, refill):
        report = tmp_path / 'drc.json'
        run(['kicad-cli', 'pcb', 'drc', '--severity-all', '--all-track-errors',
             '--format', 'json', '--output', str(report),
             *(['--refill-zones'] if refill else []), str(path)])
        return json.loads(report.read_text())

    def islands(report):
        return [v for v in report['violations'] if v['type'] == 'isolated_copper']

    baseline = drc(native_board, True)
    assert not islands(baseline)
    assert not [v for v in baseline['violations'] if v['severity'] == 'error']
    signal = pcbnew.PCB_TRACK(board)
    signal.SetNet(board.FindNet('SIGNAL'))
    signal.SetLayer(pcbnew.F_Cu)
    signal.SetStart(pcbnew.VECTOR2I(3_000_000, 10_000_000))
    signal.SetEnd(pcbnew.VECTOR2I(17_000_000, 10_000_000))
    signal.SetWidth(200_000)
    board.Add(signal)
    draft = tmp_path / 'draft.kicad_pcb'
    assert pcbnew.SaveBoard(str(draft), board)
    assert not islands(drc(draft, False))
    finding, = islands(drc(draft, True))
    assert finding['severity'] == 'warning'
    assert finding['items'][0]['uuid'] == zone.m_Uuid.AsString()

    output = tmp_path / 'routed.kicad_pcb'
    proc = run([str(_built_rust_engine(run)), 'route-native', str(native_board),
                str(output), '--protect', 'existing', '--threads', '1'], check=False)
    op = json.loads(proc.stdout)
    assert proc.returncode != 0 and op['status'] == 'native_validation_failed', op['reason']
    assert op['routing']['status'] == 'complete'
    assert not op['publication']['published'] and not output.exists()
    assert native_board.read_bytes() == original
    assert 'isolated_copper' in op['reason'] and zone.m_Uuid.AsString() in op['reason']


def _back_plane(native_board):
    board, zone = _plane_cut(native_board)
    back = pcbnew.ZONE(board)
    back.SetLayer(pcbnew.B_Cu)
    back.SetNet(zone.GetNet())
    _add_rect_outline(back.Outline(), 8_000_000, 4_000_000, 12_000_000, 17_000_000)
    board.Add(back)
    anchor = pcbnew.PCB_VIA(board)
    anchor.SetPosition(pcbnew.VECTOR2I(10_000_000, 14_000_000))
    anchor.SetWidth(600_000)
    anchor.SetDrill(300_000)
    anchor.SetNet(zone.GetNet())
    anchor.SetLocked(True)
    board.Add(anchor)
    assert pcbnew.SaveBoard(str(native_board), board)
    return board, zone, anchor


def test_isolated_fill_can_reconnect_through_back_plane(native_board, tmp_path, guarded_cli):
    run, _ = guarded_cli
    board, zone, anchor = _back_plane(native_board)
    original = native_board.read_bytes()

    output = tmp_path / 'routed.kicad_pcb'
    proc = run([str(_built_rust_engine(run)), 'route-native', str(native_board),
                str(output), '--protect', 'existing', '--threads', '1'], check=False)
    op = json.loads(proc.stdout)
    assert proc.returncode == 0 and op['status'] == 'complete', op
    assert op['publication']['published'] and native_board.read_bytes() == original
    assert any(p['phase'] == 'rust_refill_repair' and p['status'] == 'ok' for p in op['phases'])
    assert op['routing']['added_via_count'] == 1
    final = pcbnew.LoadBoard(str(output))
    vias = {v.m_Uuid.AsString(): v for v in final.GetTracks() if isinstance(v, pcbnew.PCB_VIA)}
    fixed = vias.pop(anchor.m_Uuid.AsString())
    assert fixed.IsLocked() and fixed.GetPosition() == anchor.GetPosition()
    stitch, = vias.values()
    assert stitch.GetNetname() == fixed.GetNetname() == zone.GetNetname()
    assert stitch.GetY() < 10_000_000
    report = tmp_path / 'fresh.json'
    run(['kicad-cli', 'pcb', 'drc', '--severity-all', '--all-track-errors',
         '--format', 'json', '--output', str(report), '--refill-zones', str(output)])
    fresh = json.loads(report.read_text())
    assert not fresh['unconnected_items']
    assert not [v for v in fresh['violations']
                if v['severity'] == 'error' or v['type'] == 'isolated_copper']


@pytest.mark.parametrize('mode,backend', [('auto', 'rust'), ('python', 'python')])
def test_changed_lettering_blocks_publication(native_board, tmp_path, guarded_cli, mode, backend):
    """A missing face changes the original stored outline on native save."""
    run, _ = guarded_cli
    if backend == 'rust':
        _back_plane(native_board)  # Force a native save by refilling zones.
    uid = '1820b020-1ff4-4e3b-a0ba-49055a8c5269'
    # A synthetic glyph avoids depending on a particular installed font.
    drawing = f"""(gr_text "X" (at 4 5 0) (layer "B.SilkS") (uuid "{uid}")
        (effects (font (face "Unavailable Fixture Typeface") (size 1 1)
                       (thickness 0.15)) (justify mirror))
        (render_cache "X" 0 (polygon (pts (xy 3.5 5.5) (xy 4 4.5) (xy 4.5 5.5)))))"""
    board = native_board.read_text().rstrip()
    assert board.endswith(')')
    native_board.write_text(board[:-1] + drawing + ')\n')
    original = native_board.read_bytes()
    output = tmp_path / 'routed.kicad_pcb'
    proc = run([str(_built_rust_engine(run)), 'route-native', str(native_board), str(output),
                '--bridge-mode', mode, '--protect', 'existing', '--threads', '1'], check=False)
    op = json.loads(proc.stdout)
    assert proc.returncode != 0 and op['status'] == 'native_validation_failed', op
    assert op['apply_backend'] == backend and op['routing']['status'] == 'complete'
    assert 'stored lettering' in op['reason'] and uid in op['reason']
    assert not op['publication']['published'] and not output.exists()
    assert native_board.read_bytes() == original


def test_shadow_predictor_against_true_cut_and_clear_corridor(native_board, tmp_path, guarded_cli):
    """Compare the same conductor on the cut face and the opposite face."""
    import shutil
    from lab.pour_prediction import compare

    run, _ = guarded_cli
    board = pcbnew.LoadBoard(str(native_board))
    anchor, = board.GetTracks()
    anchor.SetStart(pcbnew.VECTOR2I(10_000_000, 12_000_000))
    zone = pcbnew.ZONE(board)
    zone.SetLayer(pcbnew.F_Cu)
    zone.SetNet(anchor.GetNet())
    zone.SetIslandRemovalMode(pcbnew.ISLAND_REMOVAL_MODE_NEVER)
    _add_rect_outline(zone.Outline(), 8_000_000, 4_000_000, 12_000_000, 17_000_000)
    board.Add(zone)

    def refill(source, stem):
        filled = tmp_path / (stem + '.kicad_pcb')
        shutil.copyfile(source, filled)
        run(['kicad-cli', 'pcb', 'drc', '--refill-zones', '--save-board', '--format', 'json',
             '--output', str(tmp_path / (stem + '.json')), str(filled)])
        return filled

    assert pcbnew.SaveBoard(str(native_board), board)
    original = refill(native_board, 'original')
    signal = pcbnew.PCB_TRACK(board)
    signal.SetNet(board.FindNet('SIGNAL'))
    signal.SetStart(pcbnew.VECTOR2I(3_000_000, 10_000_000))
    signal.SetEnd(pcbnew.VECTOR2I(17_000_000, 10_000_000))
    signal.SetWidth(200_000)
    board.Add(signal)
    for layer, expected in ((pcbnew.F_Cu, 'true_positive'), (pcbnew.B_Cu, 'true_negative')):
        signal.SetLayer(layer)
        draft = tmp_path / ('draft-' + expected + '.kicad_pcb')
        assert pcbnew.SaveBoard(str(draft), board)
        measured = refill(draft, expected)
        assert compare(original, draft, measured)['counts'] == {expected: 1}
