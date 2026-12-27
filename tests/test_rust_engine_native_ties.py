"""Physical contact and native preservation of separately named net-tie pads."""
from collections import Counter
import hashlib
import json

import pcbnew
import pytest

from tests.test_rust_engine_native import _built_rust_engine, bridge, guarded_cli, native_board


def _paired(source, *, back=False, offset=0, fault=None):
    b = pcbnew.LoadBoard(str(source))
    for track in list(b.GetTracks()):
        b.Remove(track)
    layer = pcbnew.B_Cu if back else pcbnew.F_Cu
    layers = pcbnew.LSET()
    layers.AddLayer(layer)
    terminals = sorted(b.GetFootprints(), key=lambda f: f.GetReference())
    codes = [b.FindNet(name).GetNetCode() for name in ('SIGNAL', 'OBSTACLE')]
    for fp, code in zip(terminals, codes):
        fp.SetLayer(layer)
        p, = fp.Pads()
        p.SetLayerSet(layers)
        p.SetNetCode(code)
    f = pcbnew.FOOTPRINT(b)
    f.SetReference('NT1')
    f.SetLayer(layer)
    f.SetPosition(pcbnew.VECTOR2I(10000000, 10000000))
    b.Add(f)
    f.AddNetTiePadGroup({'unknown': 'A,Z', 'duplicate': 'A,A', 'empty': 'A,,B'}.get(fault, 'A, B'))
    if fault == 'overlap':
        f.AddNetTiePadGroup('B,A')
    if fault == 'jumper':
        f.SetDuplicatePadNumbersAreJumpers(True)
    for name, x, code in zip('AB', (9200000, 10800000), codes):
        p = pcbnew.PAD(f)
        p.SetNumber(name)
        p.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        p.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
        p.SetSize(pcbnew.VECTOR2I(400000, 400000))
        p.SetPosition(pcbnew.VECTOR2I(x, 10000000))
        p.SetLayerSet(layers)
        if name == 'B' and fault in ('unnamed', 'same'):
            code = codes[0] if fault == 'same' else 0
        p.SetNetCode(code)
        f.Add(p)
    for i in range(0 if fault == 'missing' else 2 if fault == 'extra' else 1):
        g = pcbnew.PCB_SHAPE(f)
        g.SetLayer(pcbnew.B_Cu if fault == 'layer' else layer)
        g.SetShape(pcbnew.SHAPE_T_POLY)
        g.SetFilled(True)
        g.SetWidth(0)
        if fault == 'assigned':
            g.SetNetCode(codes[0])
        poly = g.GetPolyShape()
        k = poly.NewOutline()
        left = 9400000 if fault == 'tangent' else 9200000
        delta = 1000000 if fault == 'detached' or i else 0
        for x, y in ((left, 9900000), (10800000, 9900000),
                     (10800000, 10100000), (left, 10100000)):
            poly.Append(x, y + delta, k)
        f.Add(g)
    if offset:
        for item in [*b.GetDrawings(), *b.GetFootprints()]:
            item.Move(pcbnew.VECTOR2I(offset, offset))
    assert pcbnew.SaveBoard(str(source), b)


def _run(source, run, mode, output, *args):
    request = output.with_suffix('.json')
    proc = run([str(_built_rust_engine(run)), 'route-native', str(source), str(output),
                '--bridge-mode', mode, '--save-request', str(request), *args], check=False)
    return proc.returncode, json.loads(proc.stdout), request


def _measure(source):
    board = pcbnew.LoadBoard(str(source))
    board.BuildConnectivity()
    pads = {bridge.item_id(p): (p.GetNumber(), p.GetNetname(), bridge.point(p.GetPosition()))
            for p in board.GetPads()}
    tie, = [f for f in board.GetFootprints() if f.IsNetTie()]
    g, = [g for g in tie.GraphicalItems() if pcbnew.IsCopperLayer(g.GetLayer())]
    members = sorted(bridge.item_id(p) for p in tie.Pads())
    assert all(sorted(bridge.item_id(t) for t in tie.GetNetTiePads(p)) == members for p in tie.Pads())
    graphic = (bridge.item_id(g), g.GetLayer(), g.GetWidth(), g.IsSolidFill(), g.GetNetname(),
               bridge._extract_graphic_poly_rings(g, context_label='tie'))
    report = bridge.native_violations(source, source.with_suffix('.drc.json'),
                                      refill_zones=True)
    assert not [v for v in report['violations'] if v['severity'] == 'error']
    assert len(report['unconnected_items']) == board.GetConnectivity().GetUnconnectedCount(False)
    opened = Counter(pads[v['items'][0]['uuid']][1] for v in report['unconnected_items'])
    tracks = [t.GetNetname() for t in board.GetTracks()]
    return (pads, members, graphic, bridge.item_id(tie)), opened, tracks


@pytest.mark.parametrize('back,offset,subset', [
    (False, 0, False), (True, 0, False), (False, 230000000, True)])
def test_native_net_tie_round_trip(native_board, guarded_cli, back, offset, subset):
    _paired(native_board, back=back, offset=offset)
    source = native_board.read_bytes()
    before, opens, tracks = _measure(native_board)
    assert not tracks and opens == Counter(SIGNAL=1, OBSTACLE=1)
    run, _ = guarded_cli
    projections = []
    for mode in ('rust', 'python'):
        output = native_board.with_name(f'{mode}.kicad_pcb')
        args = ('--nets', 'SIGNAL') if subset else ()
        code, op, request = _run(native_board, run, mode, output, *args)
        assert code == 0 and op['status'] == 'complete', op.get('reason')
        assert op['export_backend'] == op['apply_backend'] == mode
        assert hashlib.sha256(request.read_bytes()).hexdigest() == op['request']['request_sha256']
        doc = json.loads(request.read_bytes())
        c, = [c for c in doc['components'] if c['ref_des'] == 'NT1']
        assert not c.get('jumper_pad_groups')
        assert c['net_tie'] == {'footprint_id': before[3], 'pad_ids': before[1],
                                 'graphic_id': before[2][0]}
        projections.append((c['net_tie'], doc['pads'], doc['graphics']))
        saved, remaining, added = _measure(output)
        assert saved == before
        assert remaining == (Counter(OBSTACLE=1) if subset else Counter())
        assert set(added) == ({'SIGNAL'} if subset else {'SIGNAL', 'OBSTACLE'})
        assert native_board.read_bytes() == source
    assert projections[0] == projections[1]


@pytest.mark.parametrize('fault', [
    'missing', 'extra', 'layer', 'detached', 'tangent', 'assigned', 'same', 'unnamed',
    'unknown', 'duplicate', 'empty', 'overlap', 'jumper'])
def test_native_net_tie_refuses_ambiguous_copper(native_board, guarded_cli, fault):
    _paired(native_board, fault=fault)
    source = native_board.read_bytes()
    run, _ = guarded_cli
    for mode in ('rust', 'python'):
        output = native_board.with_name(f'{mode}.kicad_pcb')
        code, op, _ = _run(native_board, run, mode, output)
        assert code != 0 and op['status'] in ('invalid', 'unsupported'), op
        assert 'net tie' in str(op['reason']).lower().replace('-', ' '), op
        assert not output.exists() and not op['publication']['published']
        assert native_board.read_bytes() == source


@pytest.mark.parametrize('fault', ['foil', 'declaration', 'terminal', 'shift', 'parent'])
def test_net_tie_change_during_save_blocks_publication(native_board, guarded_cli, monkeypatch, fault):
    _paired(native_board)
    raw = native_board.read_bytes()
    request = native_board.with_name('q.json')
    plan = native_board.with_name('p.json')
    output = native_board.with_name('must-not-exist.kicad_pcb')
    data = bridge.export_board(native_board)
    bridge.write_request(data, request)
    run, _ = guarded_cli
    run([str(_built_rust_engine(run)), str(request), str(plan)])
    result = json.loads(plan.read_bytes())
    assert result['status'] == 'complete'
    save = pcbnew.SaveBoard
    count = []

    def change(path, board):
        f, = [fp for fp in board.GetFootprints() if fp.IsNetTie()]
        g, = [i for i in f.GraphicalItems() if pcbnew.IsCopperLayer(i.GetLayer())]
        if fault == 'parent':
            from pathlib import Path
            parent = bridge.item_id(f).encode()
            substitute = b'70000000-0000-4000-8000-000000000008'
            ok = save(path, board)
            assert ok
            doc = Path(path).read_bytes()
            assert doc.count(parent) == 1 and substitute not in doc
            Path(path).write_bytes(doc.replace(parent, substitute))
            count.append(path)
            return ok
        if fault == 'foil':
            f.Remove(g)
        elif fault == 'declaration':
            f.ClearNetTiePadGroups()
        elif fault == 'terminal':
            next(iter(f.Pads())).Move(pcbnew.VECTOR2I(5000, 0))
        else:
            g.Move(pcbnew.VECTOR2I(0, 5000))
        count.append(path)
        return save(path, board)

    monkeypatch.setattr(pcbnew, 'SaveBoard', change)
    with pytest.raises(bridge.NativeValidationError, match='net tie'):
        bridge.apply_plan(native_board, result, output, expected_request=request.read_bytes())
    assert len(count) == 1 and not output.exists()
    assert native_board.read_bytes() == raw
