"""Public custom-rule acceptance under the installed native KiCad rule compiler."""
import hashlib
import json

import pcbnew
import pytest

from tests.test_rust_engine_native import _built_rust_engine, bridge, guarded_cli, native_board


@pytest.fixture
def unrouted_board(native_board):
    board = pcbnew.LoadBoard(str(native_board))
    for track in list(board.GetTracks()):
        board.Remove(track)
    assert pcbnew.SaveBoard(str(native_board), board, True)
    return native_board


@pytest.mark.parametrize(('condition', 'width'), [
    ("A.Type == 'tRaCk'", 350000),
    ("A.Type == 'Tr*' && A.NetName == 'sIg??l'", 350000),
    ("'Tr*' == A.Type", 200000),
    ("A.Layer == 'F.*'", 350000),
    ("'F.*' == A.Layer", 200000),
])
def test_native_condition_patterns_route_at_the_applicable_width(
        unrouted_board, tmp_path, guarded_cli, condition, width):
    run, _ = guarded_cli
    rules = unrouted_board.with_suffix('.kicad_dru')
    text = f'(version 1)\n(rule wide (condition "{condition}") (constraint track_width (min 0.35mm)))\n'
    rules.write_text(text)
    output = tmp_path / 'routed.kicad_pcb'
    proc = run([str(_built_rust_engine(run)), 'route-native', str(unrouted_board), str(output)], check=False)
    operation = json.loads(proc.stdout)
    assert operation['status'] == 'complete', operation.get('reason')
    assert proc.returncode == 0
    assert rules.read_text() == text
    board = pcbnew.LoadBoard(str(output))
    board.BuildConnectivity()
    assert board.GetConnectivity().GetUnconnectedCount(False) == 0
    added_widths = {item.GetWidth() for item in board.GetTracks()
                    if item.GetNetname() == 'SIGNAL' and not isinstance(item, pcbnew.PCB_VIA)}
    assert added_widths == {width}


@pytest.mark.parametrize(('attribute', 'condition'), [
    (pcbnew.PAD_ATTRIB_PTH, "A.Type == 'Pad' && A.Pad_Type == 'Through-hole' && B.Type == 'Track'"),
    (pcbnew.PAD_ATTRIB_NPTH, "A.Type == 'Pad' && A.Pad_Type == 'NPTH, mechanical' && B.Type == 'Track'"),
    (pcbnew.PAD_ATTRIB_PTH, "A.isPlated() && B.Type == 'Track' && A.Net != B.Net"),
    (pcbnew.PAD_ATTRIB_NPTH, "!B.isPlated() && A.Type == 'Track' && A.Net != B.Net"),
])
def test_native_drilled_pad_clearance_detours_around_hole(
        unrouted_board, tmp_path, guarded_cli, attribute, condition):
    board = pcbnew.LoadBoard(str(unrouted_board))
    footprint = pcbnew.FOOTPRINT(board)
    footprint.SetReference('H1')
    footprint.SetPosition(pcbnew.VECTOR2I(10_000_000, 10_000_000))
    board.Add(footprint)
    pad = pcbnew.PAD(footprint)
    plated = attribute == pcbnew.PAD_ATTRIB_PTH
    pad.SetNumber('1' if plated else '')
    pad.SetAttribute(attribute)
    pad.SetLayerSet(pcbnew.PAD.PTHMask() if plated else pcbnew.PAD.UnplatedHoleMask())
    pad.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
    diameter = 1_000_000 if plated else 600_000
    pad.SetSize(pcbnew.VECTOR2I(diameter, diameter))
    pad.SetDrillSize(pcbnew.VECTOR2I(600_000, 600_000))
    pad.SetPosition(footprint.GetPosition())
    pad.SetNetCode(0)
    footprint.Add(pad)
    assert pcbnew.SaveBoard(str(unrouted_board), board, True)
    text = f"""(version 1)
(rule gap
  (condition "{condition}")
  (constraint hole_clearance (min 2.5mm)))
"""
    unrouted_board.with_suffix('.kicad_dru').write_text(text)
    output = tmp_path / 'routed.kicad_pcb'
    run, _ = guarded_cli
    proc = run([str(_built_rust_engine(run)), 'route-native', str(unrouted_board), str(output)], check=False)
    operation = json.loads(proc.stdout)
    assert proc.returncode == 0 and operation['status'] == 'complete', operation.get('reason')
    assert output.with_suffix('.kicad_dru').read_text() == text
    saved = pcbnew.LoadBoard(str(output))
    saved.BuildConnectivity()
    assert saved.GetConnectivity().GetUnconnectedCount(False) == 0
    # Any path between these pads must cross the vertical line through the drill.
    offsets = [abs(point.y - 10_000_000) - track.GetWidth() // 2
               for track in saved.GetTracks() if not isinstance(track, pcbnew.PCB_VIA)
               for point in (track.GetStart(), track.GetEnd())]
    assert max(offsets) >= 300_000 + 2_500_000
    report = bridge.native_violations(output, tmp_path / 'drc.json')
    assert not any(v['type'] == 'hole_clearance' for v in report['violations'])


@pytest.mark.parametrize('condition', ["A.Type == 'via'", "A.isPlated()"])
def test_native_hole_size_sets_the_drill_on_each_generated_via(
        unrouted_board, tmp_path, guarded_cli, condition):
    board = pcbnew.LoadBoard(str(unrouted_board))
    back = pcbnew.LSET()
    back.AddLayer(pcbnew.B_Cu)
    next(pad for pad in board.GetPads() if pad.GetParentFootprint().GetReference() == 'J2').SetLayerSet(back)
    assert pcbnew.SaveBoard(str(unrouted_board), board, True)
    rules = unrouted_board.with_suffix('.kicad_dru')
    text = f"""(version 1)
(rule drill (condition "{condition}") (constraint hole_size (min 0.45mm)))
(rule mechanical (condition "!A.isPlated()") (constraint hole_size (min 0.8mm)))
(rule edge (condition "A.Type == 'Pad' && A.Fabrication_Property == 'Castellated pad'")
      (constraint hole_size (min 1.1mm)))
"""
    rules.write_text(text)
    output = tmp_path / 'routed.kicad_pcb'
    run, _ = guarded_cli
    proc = run([str(_built_rust_engine(run)), 'route-native', str(unrouted_board), str(output)], check=False)
    operation = json.loads(proc.stdout)
    assert proc.returncode == 0 and operation['status'] == 'complete', operation.get('reason')
    saved = pcbnew.LoadBoard(str(output))
    assert {v.GetDrillValue() for v in saved.GetTracks() if isinstance(v, pcbnew.PCB_VIA)} == {450000}
    assert rules.read_text() == output.with_suffix('.kicad_dru').read_text() == text
    report = bridge.native_violations(output, tmp_path / 'drill-check.json')
    assert not any(v['type'] == 'drill_out_of_range' for v in report['violations'])


@pytest.mark.parametrize(('extra', 'reason'), [
    (b'(rule broken (constraint via_drill (min 0.1mm)))', 'via_drill'),
    (b'(rule broken (layer "No.Such.Layer") (constraint track_width (min 0.9mm)))',
     'KiCad did not load the supplied custom design rules'),
])
def test_native_refuses_file_with_valid_width_rule_and_invalid_rule(
        unrouted_board, tmp_path, guarded_cli, extra, reason):
    run, _ = guarded_cli
    rules = unrouted_board.with_suffix('.kicad_dru')
    text = (b"(version 1)\n(rule wide (condition \"A.Type == 'track'\") "
            b"(constraint track_width (min 0.35mm)))\n"
            + extra + b"\n")
    rules.write_bytes(text)
    source = unrouted_board.read_bytes()
    output = tmp_path / 'routed.kicad_pcb'
    proc = run([str(_built_rust_engine(run)), 'route-native', str(unrouted_board), str(output)], check=False)
    operation = json.loads(proc.stdout)
    assert proc.returncode != 0
    assert reason in operation['reason']
    assert not operation['publication']['published']
    assert not output.exists()
    assert unrouted_board.read_bytes() == source and rules.read_bytes() == text


def test_native_custom_rule_check_detects_a_discarded_file_on_an_unrouted_board(unrouted_board):
    original = unrouted_board.read_bytes()
    pro = unrouted_board.with_suffix('.kicad_pro')
    project = pro.read_bytes() if pro.is_file() else None
    valid = b'(version 1)\n(rule drill (constraint hole_size (min 0.3mm)))\n'
    bridge.verify_native_rule_loading(unrouted_board, project, valid, 30)
    with pytest.raises(bridge.NativeValidationError, match='custom design rules|rule_compile_error|console error'):
        bridge.verify_native_rule_loading(
            unrouted_board, project, valid + b'(rule bad (constraint no_such_constraint (min 0.1mm)))\n', 30)
    assert unrouted_board.read_bytes() == original
    assert not unrouted_board.with_suffix('.kicad_dru').exists()


@pytest.mark.parametrize('artwork', [
    '',
    '(rule line (constraint text_thickness (min 0.15mm)))',
    '(rule height (layer "?.Silkscreen") (constraint text_height (min 1mm)))',
    '''(rule legend (layer "?.Silkscreen") (condition "A.Type == 'Text' || A.Type == 'Text Box'")
            (constraint text_thickness (min 0.15mm)) (constraint text_height (min 1mm)))''',
    '''(rule pad_silk (layer outer) (condition "A.Type == 'pad' && B.Layer == '?.Silkscreen'")
            (constraint silk_clearance (min 0.15mm)))''',
])
def test_static_artwork_never_masks_copper_rule(unrouted_board, tmp_path, guarded_cli, artwork):
    run, _ = guarded_cli
    rules = unrouted_board.with_suffix('.kicad_dru')
    text = f'''(version 1)
{artwork}
(rule wide (layer outer) (condition "A.Type == 'Track'") (constraint track_width (min 0.35mm)))
'''
    rules.write_text(text)
    original = unrouted_board.read_bytes()
    output = tmp_path / 'routed.kicad_pcb'
    proc = run([str(_built_rust_engine(run)), 'route-native', str(unrouted_board), str(output)],
               check=False)
    op = json.loads(proc.stdout)
    assert proc.returncode == 0 and op['status'] == 'complete', op.get('reason')
    assert unrouted_board.read_bytes() == original and rules.read_text() == text
    assert output.with_suffix('.kicad_dru').read_text() == text
    saved = pcbnew.LoadBoard(str(output))
    tracks = [t for t in saved.GetTracks() if not isinstance(t, pcbnew.PCB_VIA)]
    assert {t.GetWidth() for t in tracks} == {350_000}
    # A deliberately narrowed copy must also trip the native compiler's rule.
    tracks[0].SetWidth(200_000)
    invalid = tmp_path / 'invalid.kicad_pcb'
    assert pcbnew.SaveBoard(str(invalid), saved)
    invalid.with_suffix('.kicad_dru').write_text(text)
    report = tmp_path / 'report.json'
    run(['kicad-cli', 'pcb', 'drc', '--refill-zones', '--format', 'json',
         '--severity-all', '--output', str(report), str(invalid)])
    assert any(v['type'] == 'track_width' and v['severity'] == 'error'
               for v in json.loads(report.read_text())['violations'])


@pytest.mark.parametrize(('rule', 'reason'), [
    ('(rule via_silk (condition "A.Type == \'*Text\' && B.Type == \'Via\'") '
     '(constraint silk_clearance (min 0.2mm)))', 'silk_clearance'),
    ('(rule unknown (constraint text_height (min 1mm)) '
     '(constraint via_drill (min 0.12mm)))', 'via_drill'),
    ("(rule unmodeled (condition \"A.isPlated('bad')\") (constraint hole_size (min 0.5mm)))",
     'isPlated'),
    ("(rule mixed (condition \"A.Type == 'Via' || A.Fabrication_Property == 'Castellated pad'\") "
     "(constraint hole_size (min 0.5mm)))", 'Fabrication_Property'),
    ('''(rule empty (constraint clearance) (severity ignore)
          (condition "A.memberOfFootprint('')"))''', 'footprint predicate'),
    ('''(rule broad (constraint hole_clearance) (severity ignore)
          (condition "A.memberOfFootprint('J1') || B.Type == 'Track'"))''', 'positive footprint'),
    ('''(rule missing (constraint clearance) (condition "A.Reference == 'Q1'"))''',
     'severity ignore'),
    ('''(rule via (constraint silk_clearance (min 0.2mm))
          (condition "A.Reference == 'TP*' && B.Type == 'Via'"))''', 'silk_clearance'),
    ('''(rule active (constraint clearance (min 0.2mm))
          (condition "A.memberOfFootprint('J1')"))''', 'footprint predicate'),
    ('''(rule combined (constraint courtyard_clearance) (severity ignore)
          (condition "A.Reference == 'TP*'") (constraint text_height (min 0.4mm)))''',
     'only constraint'),
])
def test_unhandled_rule_after_text_is_still_refused(unrouted_board, tmp_path, guarded_cli, rule, reason):
    run, _ = guarded_cli
    rules = unrouted_board.with_suffix('.kicad_dru')
    text = f'(version 1)\n(rule line (constraint text_thickness (min 0.1mm)))\n{rule}\n'
    rules.write_text(text)
    source = unrouted_board.read_bytes()
    output = tmp_path / 'routed.kicad_pcb'
    proc = run([str(_built_rust_engine(run)), 'route-native', str(unrouted_board), str(output)],
               check=False)
    op = json.loads(proc.stdout)
    assert proc.returncode != 0 and op['status'] == 'unsupported'
    assert reason in op['reason'] and not op['publication']['published']
    assert '1 of 2, 0 routing, 1 native grade only' in op['reason']
    assert op['request']['dru_sha256'] == hashlib.sha256(text.encode()).hexdigest()
    assert not output.exists()
    assert unrouted_board.read_bytes() == source and rules.read_text() == text


def test_grouped_text_stays_in_native_grade_with_via_restrictions(unrouted_board, tmp_path, guarded_cli):
    run, _ = guarded_cli
    board = pcbnew.LoadBoard(str(unrouted_board))
    back = pcbnew.LSET()
    back.AddLayer(pcbnew.B_Cu)
    next(p for p in board.GetPads() if p.GetParentFootprint().GetReference() == 'J2').SetLayerSet(back)
    text = pcbnew.PCB_TEXT(board)
    text.SetLayer(pcbnew.F_SilkS)
    text.SetText('probe')
    text.SetPosition(pcbnew.VECTOR2I(10_000_000, 4_000_000))
    text.SetTextSize(pcbnew.VECTOR2I(900_000, 900_000))
    text.SetTextThickness(110_000)
    board.Add(text)
    assert pcbnew.SaveBoard(str(unrouted_board), board)
    sidecar = unrouted_board.with_suffix('.kicad_dru')
    content = '''(version 1)
(rule legend (layer "?.Silkscreen") (condition "A.Type == 'Text'")
    (constraint text_height (min 1.5mm)) (constraint text_thickness (min 0.2mm)))
(rule drill (condition "A.Type == 'via'") (constraint hole_size (min 0.45mm)))
(rule land (condition "A.Type == 'via'") (constraint via_diameter (min 0.95mm)))
'''
    sidecar.write_text(content)
    output = tmp_path / 'routed.kicad_pcb'
    proc = run([str(_built_rust_engine(run)), 'route-native', str(unrouted_board), str(output)],
               check=False)
    op = json.loads(proc.stdout)
    assert proc.returncode == 0 and op['status'] == 'complete', op.get('reason')
    assert sidecar.read_text() == content
    saved = pcbnew.LoadBoard(str(output))
    via, = [t for t in saved.GetTracks() if isinstance(t, pcbnew.PCB_VIA)]
    assert via.GetWidth(pcbnew.F_Cu) >= 950_000 and via.GetDrillValue() >= 450_000

    def grade(path):
        assert path.with_suffix('.kicad_dru').read_text() == content
        report = tmp_path / 'grade.json'
        run(['kicad-cli', 'pcb', 'drc', '--refill-zones', '--format', 'json',
             '--severity-all', '--output', str(report), str(path)])
        violations = json.loads(report.read_text())['violations']
        for finding in violations:
            if finding['type'] in ('text_height', 'text_thickness'):
                assert finding['severity'] == 'warning'
            if finding['type'] in ('via_diameter', 'drill_out_of_range'):
                assert finding['severity'] == 'error'
        return {v['type'] for v in violations}

    measured = grade(output)
    assert {'text_height', 'text_thickness'} <= measured
    assert 'drill_out_of_range' not in measured and 'via_diameter' not in measured
    via.SetDrill(300_000)
    via.SetWidth(700_000)
    bad = tmp_path / 'bad-via.kicad_pcb'
    assert pcbnew.SaveBoard(str(bad), saved)
    bad.with_suffix('.kicad_dru').write_text(content)
    assert {'via_diameter', 'drill_out_of_range'} <= grade(bad)


def test_footprint_exceptions_leave_active_copper_rules_in_force(
        unrouted_board, tmp_path, guarded_cli):
    run, _ = guarded_cli
    active = """(version 1)
(rule width (condition "A.Type == 'Track'") (constraint track_width (min 0.35mm)))
(rule pad_gap (condition "A.Type == 'Pad' && B.Type == 'Track' && A.Net != B.Net")
      (constraint clearance (min 0.65mm)))
(rule legend (layer outer)
      (condition "A.Type == 'Pad' && B.Layer == '?.Silkscreen' && A.Reference != 'TP*'")
      (constraint silk_clearance (min 0.12mm)))
(rule outline (condition "A.Reference == 'MH*'") (severity ignore)
      (constraint courtyard_clearance))
(rule print (severity ignore) (constraint silk_clearance)
      (condition "A.memberOfFootprint('TP2') || A.memberOfFootprint('TP3')"))
(rule drill (constraint hole_clearance) (severity ignore)
      (condition "A.memberOfFootprint('TP4')"))
"""
    exception = """(rule test_contact (severity ignore) (constraint clearance)
      (condition "A.memberOfFootprint('J1') && A.Type == 'Pad' && B.Type == 'Track'"))
"""
    text = active + exception
    rules = unrouted_board.with_suffix('.kicad_dru')
    rules.write_text(text)
    source = unrouted_board.read_bytes()
    saved = tmp_path / 'routed.kicad_pcb'
    proc = run([str(_built_rust_engine(run)), 'route-native', str(unrouted_board), str(saved)],
               check=False)
    op = json.loads(proc.stdout)
    assert proc.returncode == 0 and op['status'] == 'complete', op.get('reason')
    assert op['request']['dru_sha256'] == hashlib.sha256(text.encode()).hexdigest()
    assert unrouted_board.read_bytes() == source and rules.read_text() == text
    assert saved.with_suffix('.kicad_dru').read_text() == text
    board = pcbnew.LoadBoard(str(saved))
    routed = [t for t in board.GetTracks() if not isinstance(t, pcbnew.PCB_VIA)]
    assert {t.GetWidth() for t in routed} == {350_000}

    # Two equal off-net gaps. Only the named footprint has a clearance
    # exception. A separate, deliberately narrow track must still fail.
    routed[0].SetWidth(200_000)
    for x in (3_000_000, 17_000_000):
        track = pcbnew.PCB_TRACK(board)
        track.SetStart(pcbnew.VECTOR2I(x - 400_000, 11_000_000))
        track.SetEnd(pcbnew.VECTOR2I(x + 400_000, 11_000_000))
        track.SetLayer(pcbnew.F_Cu)
        track.SetWidth(350_000)
        board.Add(track)
    altered = tmp_path / 'gaps.kicad_pcb'
    assert pcbnew.SaveBoard(str(altered), board)
    pads = {str(p.m_Uuid.AsString()): f.GetReference()
            for f in board.GetFootprints() for p in f.Pads()}
    assert set(pads.values()) == {'J1', 'J2'}
    for n, (content, expected) in enumerate([(active, {'J1', 'J2'}), (text, {'J2'})]):
        altered.with_suffix('.kicad_dru').write_text(content)
        report = tmp_path / f'report-{n}.json'
        run(['kicad-cli', 'pcb', 'drc', '--refill-zones', '--all-track-errors',
             '--format', 'json', '--severity-all', '--output', str(report), str(altered)])
        issues = json.loads(report.read_text())['violations']
        assert all(v['type'] != 'rule_compile_error' for v in issues)
        assert any(v['type'] == 'track_width' and v['severity'] == 'error' for v in issues)
        bad = {pads[i['uuid']] for v in issues
               if v['type'] == 'clearance' and v['severity'] == 'error'
               for i in v['items'] if i['uuid'] in pads}
        assert bad == expected
