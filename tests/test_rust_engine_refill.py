"""A four-layer plane cut must survive the native validation diagnostics."""
import json

import pcbnew

from tests.test_rust_engine_native import (
    _add_rect_outline, _built_rust_engine, guarded_cli, native_board,
)


def test_fill_isolated_by_foreign_track(native_board, tmp_path, guarded_cli):
    run, _ = guarded_cli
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
