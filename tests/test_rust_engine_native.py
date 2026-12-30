"""Native I/O and executable vertical-slice checks for the Rust engine."""
import importlib.util
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import time
import subprocess
import sys
from unittest.mock import patch
import uuid

import pcbnew
import pytest

from tests.e2e_rust_router.kicad_verify import run_native_drc


ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location('rust_engine_kicad', ROOT / 'tools/rust_engine_kicad.py')
bridge = importlib.util.module_from_spec(SPEC)
# Later native CLI checks use this same source directory for the bridge.
with patch.object(sys, 'dont_write_bytecode', True):
    SPEC.loader.exec_module(bridge)
RULES = {'width_nm': 250000, 'clearance_nm': 1000000,
         'grid_nm': 250000, 'edge_clearance_nm': 500000}


def connection_tracks():
    corners = [[3000000, 10000000], [3000000, 2000000],
               [17000000, 2000000], [17000000, 10000000]]
    return [{'id': str(uuid.uuid4()), 'net': 1, 'start': start, 'end': end,
             'width_nm': 250000, 'locked': False}
            for start, end in zip(corners, corners[1:])]


@pytest.fixture
def guarded_cli(tmp_path):
    """Exercise real CLIs with project Python policy execution forbidden.

    Keep the normal host environment. A disposable sitecustomize audit hook
    permits the exact native-I/O exception and rejects other project Python.
    This is a regression probe, not a hostile-code security boundary.
    """
    guard = tmp_path / 'boundary-guard'
    guard.mkdir()
    log = guard / 'audit.jsonl'
    (guard / 'sitecustomize.py').write_text(f'''
import json, pathlib, sys
root = pathlib.Path({str(ROOT)!r}).resolve()
allowed = (root / 'tools/rust_engine_kicad.py').resolve()
log = pathlib.Path({str(log)!r})
def record(row):
    with log.open('a') as out:
        out.write(json.dumps(row) + '\\n')
def check(event, args):
    if event != 'exec':
        return
    filename = args[0].co_filename
    if filename.startswith('<'):
        return
    path = pathlib.Path(filename).resolve()
    if path.is_relative_to(root):
        record({{'path': str(path), 'allowed': path == allowed}})
        if path != allowed:
            raise RuntimeError('ARCHITECTURE_BOUNDARY: project Python policy is forbidden: ' + str(path))
record({{'guard_started': True}})
sys.addaudithook(check)
''')
    env = dict(os.environ)
    env['PYTHONPATH'] = str(guard) + os.pathsep + env.get('PYTHONPATH', '')
    env['PYTHONDONTWRITEBYTECODE'] = '1'

    def run(command, *, check=True):
        return subprocess.run(command, cwd=ROOT, env=env, check=check,
                              capture_output=True, text=True, timeout=60)
    return run, log


@pytest.fixture
def native_board(tmp_path):
    board = pcbnew.BOARD()
    for code, name in ((1, 'SIGNAL'), (2, 'OBSTACLE')):
        board.Add(pcbnew.NETINFO_ITEM(board, name, code))
    corners = [(0, 0), (20000000, 0), (20000000, 20000000), (0, 20000000)]
    for a, b in zip(corners, corners[1:] + corners[:1]):
        edge = pcbnew.PCB_SHAPE(board)
        edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
        edge.SetLayer(pcbnew.Edge_Cuts)
        edge.SetStart(pcbnew.VECTOR2I(*a))
        edge.SetEnd(pcbnew.VECTOR2I(*b))
        edge.SetWidth(50000)
        board.Add(edge)
    for index, x in enumerate((3000000, 17000000), 1):
        footprint = pcbnew.FOOTPRINT(board)
        footprint.SetReference(f'J{index}')
        footprint.SetPosition(pcbnew.VECTOR2I(x, 10000000))
        board.Add(footprint)
        pad = pcbnew.PAD(footprint)
        pad.SetNumber('1')
        pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        pad.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
        pad.SetSize(pcbnew.VECTOR2I(1000000, 1000000))
        pad.SetPosition(pcbnew.VECTOR2I(x, 10000000))
        layers = pcbnew.LSET()
        layers.AddLayer(pcbnew.F_Cu)
        pad.SetLayerSet(layers)
        pad.SetNetCode(1)
        footprint.Add(pad)
    obstacle = pcbnew.PCB_TRACK(board)
    obstacle.SetStart(pcbnew.VECTOR2I(10000000, 4000000))
    obstacle.SetEnd(pcbnew.VECTOR2I(10000000, 16000000))
    obstacle.SetWidth(250000)
    obstacle.SetLayer(pcbnew.F_Cu)
    obstacle.SetNetCode(2)
    obstacle.SetLocked(True)
    board.Add(obstacle)
    path = tmp_path / 'board.kicad_pcb'
    assert pcbnew.SaveBoard(str(path), board)
    return path



@pytest.fixture
def expected_request(native_board):
    """Retain request bytes for handcrafted native-validation plans.

    These tests intentionally fabricate edits; the hash is a consistency check,
    not proof that the Rust process produced them. Real CLI cases retain their
    own actual request, including any modified rules or source geometry.
    """
    path = native_board.with_name('expected-request.json')
    bridge.write_request(bridge.export_board(native_board, RULES, 100000), path)
    return path


@pytest.mark.parametrize(('mode', 'expected_opens'), [
    ('duplicate', 0), ('disabled', 3), ('custom', 0),
    ('external', 1), ('absent-overlap', 3), ('other-net', 1),
])
def test_native_footprint_jumpers(native_board, guarded_cli, mode, expected_opens):
    board = pcbnew.LoadBoard(str(native_board))
    local, remote = sorted(board.GetFootprints(), key=lambda fp: fp.GetReference())
    if mode == 'external':
        next(iter(remote.Pads())).SetNumber('C')
    else:
        board.Remove(remote)
    for item in list(board.GetTracks()):
        board.Remove(item)
    root = next(iter(local.Pads()))
    signal = root.GetNetCode()
    obstacle = board.FindNet('OBSTACLE').GetNetCode()
    local.SetDuplicatePadNumbersAreJumpers(mode == 'duplicate')
    numbers = ['1'] * 4 if mode in ('duplicate', 'disabled') else ['A', 'B', 'B', 'C']
    root.SetNumber(numbers[0])
    for number, x in zip(numbers[1:], (6, 10, 13)):
        pad = pcbnew.PAD(local)
        pad.SetNumber(number)
        pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        pad.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
        pad.SetSize(root.GetSize())
        pad.SetPosition(pcbnew.VECTOR2I(x * 1_000_000, root.GetPosition().y))
        pad.SetLayerSet(root.GetLayerSet())
        pad.SetNetCode(obstacle if mode == 'other-net' and number == 'B' else signal)
        local.Add(pad)
    assert pcbnew.SaveBoard(str(native_board), board)
    if mode not in ('duplicate', 'disabled'):
        # The two declarations share a number, and B has two physical pads.
        overlap = 'absent' if mode == 'absent-overlap' else 'B'
        marker = '(duplicate_pad_numbers_are_jumpers no)'
        text = native_board.read_text()
        assert marker in text
        native_board.write_text(text.replace(marker, marker +
            f' (jumper_pad_groups ("A" "{overlap}") ("{overlap}" "C"))'))
    def measure(path):
        pcb = pcbnew.LoadBoard(str(path))
        nets = {bridge.item_id(p): p.GetNetname() for p in [*pcb.GetPads(), *pcb.GetTracks()]}
        report = bridge.native_violations(path, path.with_suffix('.drc.json'))
        return Counter(nets[v['items'][0]['uuid']] for v in report['unconnected_items']), [t.GetNetname() for t in pcb.GetTracks()]
    before, tracks = measure(native_board)
    assert before['SIGNAL'] == expected_opens and not tracks
    output = native_board.with_name('jumper-routed.kicad_pcb')
    run, _ = guarded_cli
    op = json.loads(run([str(_built_rust_engine(run)), 'route-native', str(native_board),
                         str(output), '--nets', 'SIGNAL']).stdout)
    assert op['status'] == 'complete'
    after, tracks = measure(output)
    assert after == before - Counter(SIGNAL=expected_opens)
    assert bool(tracks) == bool(expected_opens)
    assert all(net == 'SIGNAL' for net in tracks)
    if not expected_opens:
        assert op['routing']['expanded_states'] == 0


def test_native_export_preserves_identity_rules_and_fixed_copper(native_board):
    original = native_board.read_bytes()
    data = bridge.export_board(native_board, RULES, 100000)
    assert data['version'] == 1
    assert data['bounds'] == {'min': [0, 0], 'max': [20000000, 20000000]}
    assert data['rules'] == RULES
    assert 'limits' not in data  # Existing inputs continue to use Rust defaults.
    assert len(data['pads']) == 2
    assert {tuple(p['at']) for p in data['pads']} == {(3000000, 10000000), (17000000, 10000000)}
    assert data['tracks'][0]['locked'] is True
    assert data['tracks'][0]['start'] == [10000000, 4000000]
    assert len({p['id'] for p in data['pads']} | {t['id'] for t in data['tracks']}) == 3
    assert native_board.read_bytes() == original


def multiterminal_board(path, variant):
    """Extend the native fixture with distinct terminals and fixed copper groups."""
    board = pcbnew.LoadBoard(str(path))
    signal_net = next(pad.GetNetCode() for pad in board.GetPads() if pad.GetNetname() == 'SIGNAL')
    positions = [(signal_net, (3000000, 3000000))]
    if variant in ('four', 'six', 'preconnected'):
        positions.append((signal_net, (17000000, 17000000)))
    if variant in ('six', 'preconnected'):
        positions.extend([(signal_net, (3000000, 17000000)), (signal_net, (17000000, 3000000))])
    if variant == 'multiple_nets':
        for edge in board.GetDrawings():
            for getter, setter in ((edge.GetStart, edge.SetStart), (edge.GetEnd, edge.SetEnd)):
                point = getter()
                if point.x == 20000000:
                    setter(pcbnew.VECTOR2I(40000000, point.y))
        board.Add(pcbnew.NETINFO_ITEM(board, 'SECOND_SIGNAL', 3))
        positions.extend((3, point) for point in (
            (23000000, 3000000), (37000000, 3000000),
            (23000000, 17000000), (37000000, 17000000)))
    for index, (net, position) in enumerate(positions, 3):
        footprint = pcbnew.FOOTPRINT(board)
        footprint.SetReference(f'J{index}')
        footprint.SetPosition(pcbnew.VECTOR2I(*position))
        board.Add(footprint)
        pad = pcbnew.PAD(footprint)
        pad.SetNumber('1')
        pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        pad.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
        pad.SetSize(pcbnew.VECTOR2I(1000000, 1000000))
        pad.SetPosition(pcbnew.VECTOR2I(*position))
        layers = pcbnew.LSET()
        layers.AddLayer(pcbnew.F_Cu)
        pad.SetLayerSet(layers)
        pad.SetNetCode(net)
        footprint.Add(pad)
    if variant == 'preconnected':
        for start, end in (
                ((3000000, 3000000), (3000000, 10000000)),
                ((17000000, 10000000), (17000000, 17000000)),
                ((6000000, 17000000), (8000000, 17000000))):
            track = pcbnew.PCB_TRACK(board)
            track.SetStart(pcbnew.VECTOR2I(*start))
            track.SetEnd(pcbnew.VECTOR2I(*end))
            track.SetLayer(pcbnew.F_Cu)
            track.SetWidth(RULES['width_nm'])
            track.SetNetCode(signal_net)
            track.SetLocked(True)
            board.Add(track)
    assert pcbnew.SaveBoard(str(path), board)


def native_copper_key(item):
    if isinstance(item, pcbnew.PAD):
        return ('pad', item.GetParentFootprint().GetReference(), item.GetNumber(), bridge.item_id(item))
    return ('track', bridge.item_id(item))


def native_copper_partitions(path):
    """Traverse KiCad's actual adjacency, independently of Rust contact code.

    GetConnectedPads/Tracks expose direct neighbors, so walk tracks as well as
    pads. Net labels alone and aggregate airwire counts do not establish these
    terminal partitions. Include every pad and track UUID: footprint labels can
    repeat, and disconnected track-only islands are real copper components.
    """
    board = pcbnew.LoadBoard(str(path))
    board.BuildConnectivity()
    connectivity = board.GetConnectivity()
    copper = list(board.GetPads()) + list(board.GetTracks())
    seen = set()
    partitions = {}
    for seed in copper:
        ident = bridge.item_id(seed)
        if ident in seen:
            continue
        pending, members = [seed], set()
        while pending:
            item = pending.pop()
            item_ident = bridge.item_id(item)
            if item_ident in seen:
                continue
            seen.add(item_ident)
            assert item.GetNetCode() == seed.GetNetCode()
            members.add(native_copper_key(item))
            pending.extend(connectivity.GetConnectedPads(item))
            pending.extend(connectivity.GetConnectedTracks(item))
        # KiCad can renumber integer net codes when saving a new net. Stable
        # names let this independent expectation detect actual net reassignment.
        partitions.setdefault(seed.GetNetname(), set()).add(frozenset(members))
    return partitions


@pytest.mark.parametrize('variant', ['three', 'four', 'six', 'preconnected', 'multiple_nets'])
def test_multiterminal_native_connectivity_preservation_and_drc(native_board, guarded_cli, variant):
    run, audit_log = guarded_cli
    multiterminal_board(native_board, variant)
    original = native_board.read_bytes()
    data = bridge.export_board(native_board, RULES, 100000)
    by_net = {'SIGNAL': {'J1', 'J2', 'J3'}}
    if variant in ('four', 'six', 'preconnected'):
        by_net['SIGNAL'].add('J4')
    if variant in ('six', 'preconnected'):
        by_net['SIGNAL'].update(('J5', 'J6'))
    if variant == 'multiple_nets':
        by_net['SECOND_SIGNAL'] = {'J4', 'J5', 'J6', 'J7'}
    board = pcbnew.LoadBoard(str(native_board))
    pads = {pad.GetParentFootprint().GetReference(): native_copper_key(pad) for pad in board.GetPads()}
    before_partitions = {net: {frozenset((pads[ref],)) for ref in refs} for net, refs in by_net.items()}
    if variant == 'preconnected':
        before_partitions['SIGNAL'] = {frozenset(pads[ref] for ref in group) for group in (
            ('J1', 'J3'), ('J2', 'J4'), ('J5',), ('J6',))}
    for track in board.GetTracks():
        groups = before_partitions.setdefault(track.GetNetname(), set())
        # The fixture has exactly two attached vertical incumbents; its third
        # SIGNAL incumbent is a separate island with no pad.
        attached = {3000000: ('J1', 'J3'), 17000000: ('J2', 'J4')}
        refs = attached.get(track.GetStart().x) if track.GetNetname() == 'SIGNAL' else None
        members = frozenset(pads[ref] for ref in refs) if refs else frozenset()
        if members:
            groups.remove(members)
        groups.add(members | {native_copper_key(track)})
    assert native_copper_partitions(native_board) == before_partitions
    request, plan_path = native_board.with_name('multi-request.json'), native_board.with_name('multi-plan.json')
    bridge.write_request(data, request)
    command = ['cargo', 'run', '--locked', '--offline', '--manifest-path',
               str(ROOT / 'rust-engine/Cargo.toml'), '--', str(request), str(plan_path)]
    execution = run(command, check=False)
    plan = json.loads(plan_path.read_bytes())
    assert execution.returncode == 0, (execution.stderr, plan)
    assert plan['version'] == 3 and plan['status'] == 'complete'
    assert plan['request_sha256'] == hashlib.sha256(request.read_bytes()).hexdigest()
    assert plan['added_tracks'] and plan['removed_track_ids'] == []
    assert 0 < plan['expanded_states'] <= data['max_expansions']
    assert 0 < plan['work_used'] <= 100000000
    # A second real execution must produce exactly the same edits and counters.
    repeated = native_board.with_name('multi-repeat.json')
    run([*command[:-1], str(repeated)])
    assert repeated.read_bytes() == plan_path.read_bytes()
    output = native_board.with_name('multi-routed.kicad_pcb')
    run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'), 'apply',
         str(native_board), str(plan_path), str(output), '--request', str(request)])
    expected = {net: {frozenset(members for group in groups for members in group)}
                for net, groups in before_partitions.items()}
    names = {net['id']: net['name'] for net in data['nets']}
    for track in plan['added_tracks']:
        net = names[track['net']]
        members, = expected[net]
        expected[net] = {members | {('track', track['id'])}}
    assert native_copper_partitions(output) == expected
    actual = bridge.export_board(output, RULES, 100000)
    assert actual['pads'] == data['pads'] and actual['nets'] == data['nets']
    assert {track['id']: track for track in actual['tracks']} == {
        track['id']: track for track in data['tracks'] + plan['added_tracks']}
    before = bridge.native_violations(native_board, native_board.with_name('multi-before-drc.json'))
    after = run_native_drc(output, sidecar_source=native_board).raw
    assert before['unconnected_items'] and after['unconnected_items'] == []
    key = lambda violation: json.dumps(violation, sort_keys=True)
    assert not (Counter(map(key, after['violations'])) - Counter(map(key, before['violations'])))
    assert native_board.read_bytes() == original
    observations = [json.loads(line) for line in audit_log.read_text().splitlines()]
    assert any(row.get('allowed', False) for row in observations)
    assert all(row.get('allowed', True) for row in observations)


def test_multiterminal_multipin_and_isolated_incumbent_components(native_board, guarded_cli):
    """Same-footprint pads and a padless island must each remain observable."""
    run, _ = guarded_cli
    board = pcbnew.LoadBoard(str(native_board))
    signal = next(pad.GetNetCode() for pad in board.GetPads() if pad.GetNetname() == 'SIGNAL')
    guard = next(track.GetNetCode() for track in board.GetTracks())
    for item in list(board.GetFootprints()) + list(board.GetTracks()):
        board.Remove(item)
    for edge in board.GetDrawings():
        for getter, setter in ((edge.GetStart, edge.SetStart), (edge.GetEnd, edge.SetEnd)):
            point = getter()
            if point.x == 20000000:
                setter(pcbnew.VECTOR2I(25000000, point.y))
    footprint = pcbnew.FOOTPRINT(board)
    footprint.SetReference('U1')
    board.Add(footprint)
    for number, position in enumerate(((4000000, 4000000), (4000000, 16000000),
                                       (20000000, 4000000), (20000000, 16000000)), 1):
        pad = pcbnew.PAD(footprint)
        pad.SetNumber(str(number))
        pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        pad.SetShape(pcbnew.PAD_SHAPE_RECT if number <= 2 else pcbnew.PAD_SHAPE_CIRCLE)
        pad.SetSize(pcbnew.VECTOR2I(1200000 if number <= 2 else 1000000, 1000000))
        pad.SetPosition(pcbnew.VECTOR2I(*position))
        layers = pcbnew.LSET()
        layers.AddLayer(pcbnew.F_Cu)
        pad.SetLayerSet(layers)
        pad.SetNetCode(signal)
        footprint.Add(pad)
    for net, start, end, locked in (
            (signal, (10000000, 8000000), (13000000, 11000000), False),
            (guard, (12000000, 2000000), (12000000, 6000000), True)):
        track = pcbnew.PCB_TRACK(board)
        track.SetStart(pcbnew.VECTOR2I(*start))
        track.SetEnd(pcbnew.VECTOR2I(*end))
        track.SetWidth(RULES['width_nm'])
        track.SetLayer(pcbnew.F_Cu)
        track.SetNetCode(net)
        track.SetLocked(locked)
        board.Add(track)
    assert pcbnew.SaveBoard(str(native_board), board)
    original = native_board.read_bytes()
    pads = {native_copper_key(pad) for pad in board.GetPads()}
    assert len(pads) == 4 and {key[1] for key in pads} == {'U1'}
    incumbent = next(track for track in board.GetTracks() if track.GetNetCode() == signal)
    obstacle = next(track for track in board.GetTracks() if track.GetNetCode() == guard)
    signal_members = pads | {native_copper_key(incumbent)}
    guard_members = frozenset((native_copper_key(obstacle),))
    expected_before = {'SIGNAL': {frozenset((key,)) for key in signal_members},
                       'OBSTACLE': {guard_members}}
    assert len(expected_before['SIGNAL']) == 5
    assert native_copper_partitions(native_board) == expected_before
    data = bridge.export_board(native_board, RULES, 100000)
    request, plan_path = native_board.with_name('multipin.json'), native_board.with_name('multipin-plan.json')
    bridge.write_request(data, request)
    run(['cargo', 'run', '--locked', '--offline', '--manifest-path',
         str(ROOT / 'rust-engine/Cargo.toml'), '--', str(request), str(plan_path)])
    plan = json.loads(plan_path.read_bytes())
    assert plan['status'] == 'complete' and plan['added_tracks']
    assert plan['removed_track_ids'] == []
    output = native_board.with_name('multipin-routed.kicad_pcb')
    run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'), 'apply',
         str(native_board), str(plan_path), str(output), '--request', str(request)])
    expected_after = {'SIGNAL': {frozenset(signal_members | {
        ('track', track['id']) for track in plan['added_tracks']})}, 'OBSTACLE': {guard_members}}
    assert native_copper_partitions(output) == expected_after
    assert expected_after != expected_before
    actual = bridge.export_board(output, RULES, 100000)
    assert actual['pads'] == data['pads'] and actual['nets'] == data['nets']
    assert {track['id']: track for track in actual['tracks']} == {
        track['id']: track for track in data['tracks'] + plan['added_tracks']}
    before = bridge.native_violations(native_board, native_board.with_name('multipin-before-drc.json'))
    after = run_native_drc(output, sidecar_source=native_board).raw
    assert before['unconnected_items'] and after['unconnected_items'] == []
    key = lambda violation: json.dumps(violation, sort_keys=True)
    assert not (Counter(map(key, after['violations'])) - Counter(map(key, before['violations'])))
    assert native_board.read_bytes() == original


@pytest.mark.parametrize('budget,status,exit_code', [
    ('max_expansions', 'budget_exhausted', 4), ('max_work', 'work_exhausted', 5),
])
def test_multiterminal_shared_budget_failure_cannot_publish_partial_board(
        native_board, guarded_cli, budget, status, exit_code):
    run, _ = guarded_cli
    multiterminal_board(native_board, 'six')
    original = native_board.read_bytes()
    data = bridge.export_board(native_board, RULES, 100000)
    request, plan_path = native_board.with_name('multi-control.json'), native_board.with_name('multi-control-plan.json')
    bridge.write_request(data, request)
    run(['cargo', 'run', '--locked', '--offline', '--manifest-path',
         str(ROOT / 'rust-engine/Cargo.toml'), '--', str(request), str(plan_path)])
    control = json.loads(plan_path.read_bytes())
    assert control['status'] == 'complete' and control['added_tracks']
    counter = 'expanded_states' if budget == 'max_expansions' else 'work_used'
    limit = control[counter] - 1
    assert limit > 0
    if budget == 'max_expansions':
        data[budget] = limit
    else:
        data['limits'] = {budget: limit}
    limited_request = native_board.with_name('multi-limited.json')
    limited_plan = native_board.with_name('multi-limited-plan.json')
    bridge.write_request(data, limited_request)
    engine = _built_rust_engine(run)
    failed = run([str(engine), str(limited_request), str(limited_plan)], check=False)
    assert failed.returncode == exit_code, failed.stderr
    result = json.loads(limited_plan.read_bytes())
    assert result['status'] == status and result['reason']
    assert result['added_tracks'] == [] and result['removed_track_ids'] == []
    assert 0 < result[counter] <= limit
    output = native_board.with_name('multi-partial.kicad_pcb')
    applied = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'), 'apply',
                   str(native_board), str(limited_plan), str(output), '--request', str(limited_request)], check=False)
    assert applied.returncode == 2
    assert json.loads(applied.stderr.splitlines()[-1])['status'] == 'invalid'
    assert not output.exists() and not list(native_board.parent.glob('.multi-partial-*'))
    assert native_board.read_bytes() == original


def test_multiterminal_native_apply_rejects_ignored_terminal(native_board, guarded_cli):
    run, _ = guarded_cli
    multiterminal_board(native_board, 'three')
    board = pcbnew.LoadBoard(str(native_board))
    for track in list(board.GetTracks()):
        board.Remove(track)
    for footprint in board.GetFootprints():
        if footprint.GetReference() == 'J3':
            footprint.SetPosition(pcbnew.VECTOR2I(10000000, 17000000))
    assert pcbnew.SaveBoard(str(native_board), board)
    original = native_board.read_bytes()
    data = bridge.export_board(native_board, RULES, 100000)
    request, partial_request = native_board.with_name('all-terminals.json'), native_board.with_name('ignored-terminal.json')
    bridge.write_request(data, request)
    ignored = next(pad['id'] for pad in data['pads'] if pad['at'] == [10000000, 17000000])
    bridge.write_request({**data, 'pads': [pad for pad in data['pads'] if pad['id'] != ignored]}, partial_request)
    partial_plan = native_board.with_name('ignored-terminal-plan.json')
    run(['cargo', 'run', '--locked', '--offline', '--manifest-path',
         str(ROOT / 'rust-engine/Cargo.toml'), '--', str(partial_request), str(partial_plan)])
    plan = json.loads(partial_plan.read_bytes())
    assert plan['status'] == 'complete'
    # Deliberately forge consistency metadata to exercise native validation.
    # A request digest is not authentication; it must not hide an omitted pad.
    plan['request_sha256'] = hashlib.sha256(request.read_bytes()).hexdigest()
    rejected = native_board.with_name('ignored-terminal-output.kicad_pcb')
    with pytest.raises(bridge.NativeValidationError, match='open connections'):
        bridge.apply_plan(native_board, plan, rejected, expected_request=request.read_bytes())
    assert not rejected.exists() and not list(native_board.parent.glob('.ignored-terminal-output-*'))
    complete_plan = native_board.with_name('all-terminals-plan.json')
    run([str(_built_rust_engine(run)), str(request), str(complete_plan)])
    accepted = native_board.with_name('all-terminals-output.kicad_pcb')
    bridge.apply_plan(native_board, json.loads(complete_plan.read_bytes()), accepted,
                      expected_request=request.read_bytes())
    source = pcbnew.LoadBoard(str(native_board))
    members = {native_copper_key(pad) for pad in source.GetPads()}
    members.update(('track', track['id']) for track in json.loads(complete_plan.read_bytes())['added_tracks'])
    assert native_copper_partitions(accepted) == {'SIGNAL': {frozenset(members)}}
    assert native_board.read_bytes() == original


def test_native_adapter_applies_exact_edit_list(native_board, expected_request):
    original = native_board.read_bytes()
    exported = bridge.export_board(native_board, RULES, 100000)
    added = connection_tracks()
    plan = {'version': 3, 'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(), 'source_id': exported['source_id'], 'status': 'complete',
            'added_tracks': added, 'removed_track_ids': [], 'expanded_states': 0, 'work_used': 0}
    output = native_board.with_name('output.kicad_pcb')
    bridge.apply_plan(native_board, plan, output, expected_request=expected_request.read_bytes())
    actual = bridge.export_board(output, RULES, 100000)
    assert {t['id']: t for t in actual['tracks']} == {
        t['id']: t for t in exported['tracks'] + added}
    assert actual['pads'] == exported['pads']
    assert native_board.read_bytes() == original


@pytest.mark.parametrize('variant', ['circle', 'rect_90', 'net_zero_pad', 'foreign_pad',
    'two_signal_nets', 'joined_pads_stray_track', 'track_components', 'clipped_goal',
    'first_contact', 'edge_stroke_boundary'])
def test_rust_route_preserves_copper_and_passes_native_connectivity_drc(native_board, guarded_cli, variant):
    run, audit_log = guarded_cli
    rules = RULES
    if variant != 'circle':
        board = pcbnew.LoadBoard(str(native_board))
        if variant == 'rect_90':
            for pad in board.GetPads():
                pad.SetShape(pcbnew.PAD_SHAPE_RECT)
                pad.SetSize(pcbnew.VECTOR2I(2000000, 1000000))
                pad.SetOrientationDegrees(90)
        elif variant == 'edge_stroke_boundary':
            # Carbon's native probe: clearance is measured from the outline
            # centerline, including when its visible stroke is 0.2 mm wide.
            rules = {**RULES, 'grid_nm': 125000}
            for edge in board.GetDrawings():
                edge.SetWidth(200000)
            for footprint in board.GetFootprints():
                footprint.SetPosition(pcbnew.VECTOR2I(footprint.GetPosition().x, 625000))
                for pad in footprint.Pads():
                    pad.SetSize(pcbnew.VECTOR2I(250000, 250000))
        elif variant == 'first_contact':
            # Fable F1, scaled uniformly by five to meet the exporter's 1 mm
            # native clearance floor. The original integer Rust witness stays
            # unchanged. The target centerline is clearance-shadowed; its near
            # copper edge admits a legal endpoint between lattice vertices.
            rules = {'width_nm': 1500000, 'clearance_nm': 1000000,
                     'grid_nm': 2500000, 'edge_clearance_nm': 1000000}
            for edge in board.GetDrawings():
                a, b = edge.GetStart(), edge.GetEnd()
                edge.SetStart(pcbnew.VECTOR2I(a.x * 5 // 2, a.y * 5 // 2))
                edge.SetEnd(pcbnew.VECTOR2I(b.x * 5 // 2, b.y * 5 // 2))
            for footprint in list(board.GetFootprints()):
                if footprint.GetReference() == 'J2':
                    board.Remove(footprint)
                else:
                    footprint.SetPosition(pcbnew.VECTOR2I(25000000, 10000000))
                    for pad in footprint.Pads():
                        pad.SetSize(pcbnew.VECTOR2I(3000000, 3000000))
            wall = next(iter(board.GetTracks()))
            wall.SetStart(pcbnew.VECTOR2I(10000000, 31500000))
            wall.SetEnd(pcbnew.VECTOR2I(40000000, 31500000))
            wall.SetWidth(500000)
            target = pcbnew.PCB_TRACK(board)
            target.SetLayer(pcbnew.F_Cu)
            target.SetNetCode(1)
            target.SetStart(pcbnew.VECTOR2I(10000000, 30000000))
            target.SetEnd(pcbnew.VECTOR2I(40000000, 30000000))
            target.SetWidth(500000)
            target.SetLocked(True)
            board.Add(target)
        elif variant == 'clipped_goal':
            rules = {**RULES, 'grid_nm': 10000000, 'width_nm': 2000000}
            for footprint in list(board.GetFootprints()):
                if footprint.GetReference() == 'J2':
                    board.Remove(footprint)
                else:
                    footprint.SetPosition(pcbnew.VECTOR2I(10000000, 10000000))
                    for pad in footprint.Pads():
                        pad.SetSize(pcbnew.VECTOR2I(2000000, 2000000))
            wall = next(iter(board.GetTracks()))
            wall.SetStart(pcbnew.VECTOR2I(18000000, 1000000))
            wall.SetEnd(pcbnew.VECTOR2I(18000000, 19000000))
            wall.SetWidth(2000000)
            target = pcbnew.PCB_TRACK(board)
            target.SetLayer(pcbnew.F_Cu)
            target.SetNetCode(1)
            target.SetStart(pcbnew.VECTOR2I(15000000, 5000000))
            target.SetEnd(pcbnew.VECTOR2I(15000000, 15000000))
            target.SetWidth(2000000)
            target.SetLocked(True)
            board.Add(target)
        elif variant in ('joined_pads_stray_track', 'track_components'):
            additions = connection_tracks() if variant == 'joined_pads_stray_track' else []
            additions.append({
                'net': 1 if variant == 'joined_pads_stray_track' else 2,
                'start': [12000000, 16500137] if variant == 'joined_pads_stray_track' else [14000000, 4000000],
                'end': [14000000, 17500137] if variant == 'joined_pads_stray_track' else [14000000, 8000000],
                'width_nm': 250000, 'locked': True,
            })
            for item in additions:
                track = pcbnew.PCB_TRACK(board)
                track.SetLayer(pcbnew.F_Cu)
                track.SetNetCode(item['net'])
                track.SetStart(pcbnew.VECTOR2I(*item['start']))
                track.SetEnd(pcbnew.VECTOR2I(*item['end']))
                track.SetWidth(item['width_nm'])
                track.SetLocked(item['locked'])
                board.Add(track)
        else:
            net = 0 if variant == 'net_zero_pad' else 2
            positions = [(10000000, 2000000)]
            if variant == 'two_signal_nets':
                net = 3
                board.Add(pcbnew.NETINFO_ITEM(board, 'SECOND_SIGNAL', net))
                positions = [(3000000, 5000000), (17000000, 5000000)]
            for index, position in enumerate(positions, 3):
                footprint = pcbnew.FOOTPRINT(board)
                footprint.SetReference(f'J{index}')
                footprint.SetPosition(pcbnew.VECTOR2I(*position))
                board.Add(footprint)
                pad = pcbnew.PAD(footprint)
                pad.SetNumber('1')
                pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
                pad.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
                pad.SetSize(pcbnew.VECTOR2I(1000000, 1000000))
                pad.SetPosition(pcbnew.VECTOR2I(*position))
                layers = pcbnew.LSET()
                layers.AddLayer(pcbnew.F_Cu)
                pad.SetLayerSet(layers)
                pad.SetNetCode(net)
                footprint.Add(pad)
        assert pcbnew.SaveBoard(str(native_board), board)
    original = native_board.read_bytes()
    request = native_board.with_name('request.json')
    plan_path = native_board.with_name('plan.json')
    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(rules))
    export_command = ['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'), 'export',
                      str(native_board), str(request), '--rules', str(rules_path)]
    if variant == 'circle':
        limits_path = native_board.with_name('limits.json')
        limits_path.write_text(json.dumps({'max_work': 100000000}))
        export_command.extend(['--limits', str(limits_path)])
    run(export_command)
    exported = json.loads(request.read_text())
    if variant == 'circle':
        assert exported['limits'] == {'max_work': 100000000}
    if variant == 'rect_90':
        assert all(p['shape'] == {'kind': 'rect', 'half_size_nm': [500000, 1000000]}
                   for p in exported['pads'])
    run(
        ['cargo', 'run', '--locked', '--offline', '--manifest-path',
         str(ROOT / 'rust-engine/Cargo.toml'), '--', str(request), str(plan_path)],
    )
    plan = json.loads(plan_path.read_text())
    assert plan['version'] == 3
    assert plan['request_sha256'] == hashlib.sha256(request.read_bytes()).hexdigest()
    assert plan['status'] == 'complete'
    assert plan['added_tracks']
    assert 0 < plan['expanded_states'] <= exported['max_expansions']
    assert type(plan['work_used']) is int and 0 < plan['work_used'] <= 100000000
    if variant == 'first_contact':
        assert any(29000001 <= endpoint[1] <= 29500000
                   for track in plan['added_tracks']
                   for endpoint in (track['start'], track['end']))
    elif variant == 'edge_stroke_boundary':
        assert all(track['start'][1] == track['end'][1] == 625000
                   for track in plan['added_tracks'])
    output = native_board.with_name('routed.kicad_pcb')
    run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'), 'apply',
         str(native_board), str(plan_path), str(output), '--request', str(request)])
    observed = [json.loads(line) for line in audit_log.read_text().splitlines()]
    assert sum(row.get('guard_started', False) for row in observed) >= 2
    assert sum(row.get('allowed', False) for row in observed) >= 2
    assert all(row.get('allowed', True) for row in observed)
    actual = bridge.export_board(output, rules, 100000)
    assert actual['rules'] == exported['rules']
    assert actual['pads'] == exported['pads']
    assert actual['nets'] == exported['nets']
    assert {t['id']: t for t in actual['tracks']} == {
        t['id']: t for t in exported['tracks'] + plan['added_tracks']}
    assert native_board.read_bytes() == original

    reports = []
    before_opens = 2 if variant in ('two_signal_nets', 'foreign_pad', 'track_components') else 1
    for label, path, expected_opens in [('before', native_board, before_opens), ('after', output, 0)]:
        board = pcbnew.LoadBoard(str(path))
        board.BuildConnectivity()
        assert board.GetConnectivity().GetUnconnectedCount(False) == expected_opens
        report_path = native_board.with_name(f'{label}-drc.json')
        subprocess.run(
            ['kicad-cli', 'pcb', 'drc', '--format', 'json', '--severity-all', '--all-track-errors',
             '--output', str(report_path), str(path)],
            check=True, capture_output=True, text=True, timeout=30,
        )
        report = json.loads(report_path.read_text())
        assert len(report['unconnected_items']) == expected_opens
        reports.append(report)
    # The intentionally isolated protected track has a pre-existing dangling
    # warning. No new warning or error is allowed, including new copper items.
    key = lambda violation: json.dumps(violation, sort_keys=True)
    assert not (Counter(map(key, reports[1]['violations']))
                - Counter(map(key, reports[0]['violations'])))


@pytest.mark.parametrize('tamper,reason', [
    ('empty', 'open connections'), ('crossing', 'DRC violations'),
    ('thin', 'native minimum'),
])
def test_native_apply_rejects_false_complete_plans_before_publication(native_board, expected_request, tamper, reason):
    original = native_board.read_bytes()
    added = connection_tracks()
    if tamper == 'empty':
        added = []
    elif tamper == 'crossing':
        added = [{**added[0], 'end': [17000000, 10000000]}]
    else:
        added[0]['width_nm'] = 1
    plan = {'version': 3, 'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(), 'status': 'complete',
            'source_id': hashlib.sha256(original).hexdigest(),
            'added_tracks': added, 'removed_track_ids': [], 'expanded_states': 0, 'work_used': 0}
    output = native_board.with_name('rejected.kicad_pcb')
    with pytest.raises(bridge.NativeValidationError, match=reason) as error:
        bridge.apply_plan(native_board, plan, output, expected_request=expected_request.read_bytes())
    if tamper == 'crossing':
        locked = json.loads(expected_request.read_bytes())['tracks'][0]
        assert locked['locked'] and locked['id'] in str(error.value)
        assert "changed net from 'OBSTACLE' to 'SIGNAL'" in str(error.value)
    assert not output.exists()
    assert not list(native_board.parent.glob('.rejected-*'))
    assert native_board.read_bytes() == original


@pytest.mark.parametrize('kind', ['track', 'via'])
def test_native_apply_rejects_saved_net_reassignment(native_board, expected_request, kind):
    # The two nets use the same class. KiCad assigns a connected track or
    # via to the pads' net at save time, even if the plan says otherwise.
    original = native_board.read_bytes()
    request = expected_request.read_bytes()
    tracks = connection_tracks()
    vias = []
    if kind == 'track':
        tracks[1]['net'] = 2
        changed = tracks[1]['id']
    else:
        changed = str(uuid.uuid4())
        vias.append(dict(id=changed, net=2, at=tracks[0]['end'], diameter_nm=800000,
                         drill_nm=400000, start_layer='F.Cu', end_layer='B.Cu',
                         kind='through', locked=False))
    plan = dict(version=3, status='complete', source_id=hashlib.sha256(original).hexdigest(),
                request_sha256=hashlib.sha256(request).hexdigest(), added_tracks=tracks,
                added_vias=vias, removed_track_ids=[], expanded_states=0, work_used=0)
    output = native_board.with_name('reassigned.kicad_pcb')
    report = native_board.with_name('reassigned.json')
    with pytest.raises(bridge.NativeValidationError, match=f'{changed}.*OBSTACLE.*SIGNAL'):
        bridge.apply_plan(native_board, plan, output, expected_request=request, validation_report=report)
    assert not output.exists() and not report.exists()
    assert native_board.read_bytes() == original


def test_native_apply_refuses_conflicting_request_net_names(native_board, expected_request):
    request = json.loads(expected_request.read_bytes())
    next(n for n in request['nets'] if n['name'] == 'SIGNAL')['name'] = 'OTHER'
    with pytest.raises(bridge.NativeValidationError, match='net name differs'):
        bridge._load_copper_edits(native_board, request, {}, connection_tracks(), [])


def test_native_apply_maps_request_net_ids_through_names(native_board, expected_request):
    # A Rust export can number nets in a different order than pcbnew.
    request = json.loads(expected_request.read_bytes())
    for item in request['nets']:
        if item['id']:
            item['id'] = 3 - item['id']
    for item in request['pads'] + request['tracks']:
        if item['net']:
            item['net'] = 3 - item['net']
    request['routing_options'] = {'net_filters': ['SIGNAL']}
    tracks = [dict(t, net=2) for t in connection_tracks()]
    via = dict(id=str(uuid.uuid4()), net=2, at=tracks[0]['end'], diameter_nm=800000,
               drill_nm=400000, start_layer='F.Cu', end_layer='B.Cu', kind='through', locked=False)
    board, _, selected, *_, expected = bridge._load_copper_edits(
        native_board, request, {}, tracks, [via])
    assert selected == {'SIGNAL'}
    actual = {bridge.item_id(item): item.GetNetname() for item in board.GetTracks()}
    assert actual == expected
    assert {actual[t['id']] for t in tracks + [via]} == {'SIGNAL'}
    with pytest.raises(bridge.NativeValidationError, match='outside --nets selection'):
        bridge._load_copper_edits(native_board, request, {}, connection_tracks(), [])


@pytest.mark.parametrize('change', [None, 'plan', 'request'])
def test_frontier_checks_saved_net_names(native_board, expected_request, monkeypatch, change):
    from lab import rsi_frontier

    case = native_board.parent / 'case'
    inputs = case / 'native/input'
    inputs.mkdir(parents=True)
    shutil.copyfile(native_board, inputs / native_board.name)
    request = inputs.parent / 'request.json'
    shutil.copyfile(expected_request, request)
    tracks = connection_tracks()
    if change == 'plan':
        tracks[1]['net'] = 2
    elif change == 'request':
        data = json.loads(request.read_bytes())
        next(n for n in data['nets'] if n['name'] == 'SIGNAL')['name'] = 'OTHER'
        request.write_text(json.dumps(data))
    digest = hashlib.sha256(request.read_bytes()).hexdigest()
    metrics = dict(status='work_exhausted', request_sha256=digest, work=10, expansions=2)

    class Replay:
        @staticmethod
        def run(argv, log, *, cwd, timeout):
            record = dict(source_id=hashlib.sha256(native_board.read_bytes()).hexdigest(),
                          status='work_exhausted', request_sha256=digest, work_used=10, expanded_states=2)
            (cwd / 'result.json').write_text(json.dumps(record))
            (cwd / 'frontier.json').write_text(json.dumps(dict(tracks=tracks, vias=[])))
            return dict(timed_out=False, exit_code=5)

    monkeypatch.setattr(rsi_frontier, 'candidate_env', lambda argv, **kwargs: argv)
    saved, error = rsi_frontier.replay(ROOT, 'observer', case, metrics, 30, Replay)
    path = case / 'frontier' / native_board.name
    if change:
        expected = tracks[1]['id'] if change == 'plan' else 'net name differs'
        assert saved is None and expected in error
        assert not path.exists()
    else:
        assert error is None and saved == path
        assert len(pcbnew.LoadBoard(str(saved)).GetTracks()) == 4


def test_native_apply_cli_reports_typed_validation_failure(native_board, expected_request, guarded_cli):
    run, _ = guarded_cli
    plan = native_board.with_name('empty-plan.json')
    plan.write_text(json.dumps({'version': 3, 'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(), 'status': 'complete',
        'source_id': hashlib.sha256(native_board.read_bytes()).hexdigest(),
        'added_tracks': [], 'removed_track_ids': [], 'expanded_states': 0, 'work_used': 0}))
    output = native_board.with_name('rejected.kicad_pcb')
    result = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
                  'apply', str(native_board), str(plan), str(output), '--request', str(expected_request)], check=False)
    assert result.returncode == 2
    failure = json.loads(result.stderr.splitlines()[-1])
    assert failure['status'] == 'native_validation_failed'
    assert 'DRC: 1' in failure['reason']
    assert 'J1' in failure['reason'] and 'J2' in failure['reason']
    assert not output.exists()


def test_missing_native_drc_tool_cannot_publish_a_candidate(native_board, expected_request, monkeypatch, tmp_path):
    empty_path = tmp_path / 'no-native-tool'
    empty_path.mkdir()
    monkeypatch.setenv('PATH', str(empty_path))
    plan = {'version': 3, 'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(), 'status': 'complete',
            'source_id': hashlib.sha256(native_board.read_bytes()).hexdigest(),
            'added_tracks': connection_tracks(), 'removed_track_ids': [], 'expanded_states': 0, 'work_used': 0}
    output = native_board.with_name('no-drc-output.kicad_pcb')
    with pytest.raises(bridge.NativeValidationError, match='native DRC did not produce'):
        bridge.apply_plan(native_board, plan, output, expected_request=expected_request.read_bytes())
    assert not output.exists()
    assert not list(native_board.parent.glob('.no-drc-output-*'))


@pytest.mark.parametrize('path', ['src/kicad_route/cli.py',
                                  'src/kicad_route/router/py_router/route.py'])
def test_actual_legacy_entrypoints_cannot_pass_the_candidate_boundary(guarded_cli, path):
    run, audit_log = guarded_cli
    result = run(['/usr/bin/python3', str(ROOT / path), '--help'], check=False)
    assert result.returncode != 0
    assert 'ARCHITECTURE_BOUNDARY' in result.stderr
    observed = [json.loads(line) for line in audit_log.read_text().splitlines()]
    assert {'path': str(ROOT / path), 'allowed': False} in observed


@pytest.mark.parametrize('contact', ['axis_tangent', 'diagonal_sub_nm'])
def test_rust_does_not_report_tangent_copper_as_connected(native_board, contact):
    board = pcbnew.LoadBoard(str(native_board))
    board.Remove(next(iter(board.GetTracks())))
    rules = RULES
    segments = [((3000000, 10000000), (16400000, 10000000))]
    if contact == 'diagonal_sub_nm':
        # Retained native/Rust counterexample: 0.185 nm ideal overlap still
        # leaves a native open. The shifted second terminal fits a 0.1 mm grid.
        positions = {'J1': (1000000, 4000000), 'J2': (2400000, 5400000)}
        for footprint in board.GetFootprints():
            footprint.SetPosition(pcbnew.VECTOR2I(*positions[footprint.GetReference()]))
            for pad in footprint.Pads():
                pad.SetSize(pcbnew.VECTOR2I(200000, 200000))
        segments = [((1000000, 4000000), (3142620, 3416878)),
                    ((2050220, 3921453), (2444123, 5368809))]
        rules = {**RULES, 'grid_nm': 100000}
    for start, end in segments:
        track = pcbnew.PCB_TRACK(board)
        track.SetLayer(pcbnew.F_Cu)
        track.SetNetCode(1)
        track.SetStart(pcbnew.VECTOR2I(*start))
        track.SetEnd(pcbnew.VECTOR2I(*end))
        track.SetWidth(200000)
        board.Add(track)
    assert pcbnew.SaveBoard(str(native_board), board)
    board = pcbnew.LoadBoard(str(native_board))
    board.BuildConnectivity()
    assert board.GetConnectivity().GetUnconnectedCount(False) == 1
    original = native_board.read_bytes()
    exported = bridge.export_board(native_board, rules, 100000)
    request = native_board.with_name('request.json')
    plan_path = native_board.with_name('plan.json')
    request.write_text(json.dumps(exported))
    subprocess.run(
        ['cargo', 'run', '--locked', '--offline', '--manifest-path',
         str(ROOT / 'rust-engine/Cargo.toml'), '--', str(request), str(plan_path)],
        cwd=ROOT, check=True, capture_output=True, text=True, timeout=60,
    )
    plan = json.loads(plan_path.read_text())
    assert plan['version'] == 3
    assert plan['status'] == 'complete'
    assert plan['added_tracks'], 'KiCad still has an open: tangent contact cannot skip routing'
    output = native_board.with_name('routed.kicad_pcb')
    bridge.apply_plan(native_board, plan, output, expected_request=request.read_bytes())
    board = pcbnew.LoadBoard(str(output))
    board.BuildConnectivity()
    assert board.GetConnectivity().GetUnconnectedCount(False) == 0
    actual = bridge.export_board(output, rules, 100000)
    assert {t['id']: t for t in actual['tracks']} == {
        t['id']: t for t in exported['tracks'] + plan['added_tracks']}
    assert native_board.read_bytes() == original


def test_native_adapter_accepts_valid_rule_import_and_rejects_malformed(native_board):
    native_board.with_suffix('.kicad_pro').write_text('{"meta":{"version":3}}')
    native_board.with_suffix('.kicad_dru').write_text('(version 1)')
    exported = bridge.export_board(native_board, RULES, 100000)
    assert 'project_rules' in exported and 'custom_rules' in exported

    native_board.with_suffix('.kicad_pro').write_text('{"meta":{"version":99}}')
    with pytest.raises(bridge.UnsupportedBoard):
        bridge.export_board(native_board, RULES, 100000)
    native_board.with_suffix('.kicad_pro').write_text('{"meta":{"version":3}}')
    native_board.with_suffix('.kicad_dru').write_text('(version 99)')
    with pytest.raises(bridge.UnsupportedBoard):
        bridge.export_board(native_board, RULES, 100000)
    native_board.with_suffix('.kicad_dru').write_text('(version 1')
    with pytest.raises(ValueError):
        bridge.export_board(native_board, RULES, 100000)


def test_native_adapter_rejects_below_native_floor(native_board):
    with pytest.raises(ValueError, match='below native floor'):
        bridge.export_board(native_board, {**RULES, 'width_nm': 100000}, 100000)


def test_native_adapter_exports_pad_and_footprint_local_clearance(native_board):
    board = pcbnew.LoadBoard(str(native_board))
    footprints = list(board.GetFootprints())
    footprints[0].SetLocalClearance(1500000)
    next(iter(footprints[1].Pads())).SetLocalClearance(2000000)
    assert pcbnew.SaveBoard(str(native_board), board)
    exported = bridge.export_board(native_board, RULES, 100000)
    clearances = {p.get('local_clearance_nm') for p in exported['pads']}
    assert clearances == {1500000, 2000000}


@pytest.mark.parametrize('feature', [
    'copper_field', 'copper_textbox', 'footprint_edge', 'footprint_placement_zone', 'footprint_copper_zone', 'net_tie',
])
def test_native_adapter_rejects_unrepresented_native_geometry_and_rules(native_board, expected_request, feature):
    board = pcbnew.LoadBoard(str(native_board))
    footprint = next(iter(board.GetFootprints()))
    if feature == 'copper_field':
        footprint.Reference().SetLayer(pcbnew.F_Cu)
        footprint.Reference().SetVisible(True)
    elif feature == 'copper_textbox':
        tb = pcbnew.PCB_TEXTBOX(footprint)
        tb.SetLayer(pcbnew.F_Cu)
        tb.SetText('BOX')
        tb.SetStart(pcbnew.VECTOR2I(5000000, 5000000))
        tb.SetEnd(pcbnew.VECTOR2I(12000000, 12000000))
        footprint.Add(tb)
    elif feature == 'footprint_edge':
        # An unclosed single Edge.Cuts segment inside a footprint invalidates the board outline.
        edge = pcbnew.PCB_SHAPE(footprint)
        edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
        edge.SetLayer(pcbnew.Edge_Cuts)
        edge.SetStart(pcbnew.VECTOR2I(5000000, 5000000))
        edge.SetEnd(pcbnew.VECTOR2I(15000000, 5000000))
        footprint.Add(edge)
    elif feature == 'footprint_placement_zone':
        zone = pcbnew.ZONE(footprint)
        zone.SetLayer(pcbnew.F_Cu)
        zone.SetIsRuleArea(True)
        zone.SetPlacementAreaEnabled(True)
        polygon = zone.Outline()
        polygon.NewOutline()
        for x, y in [(5000000, 5000000), (15000000, 5000000), (15000000, 15000000)]:
            polygon.Append(x, y)
        footprint.Add(zone)
    elif feature == 'footprint_copper_zone':
        zone = pcbnew.ZONE(footprint)
        zone.SetLayer(pcbnew.F_Cu)
        zone.SetIsRuleArea(False)
        zone.SetNetCode(1)
        polygon = zone.Outline()
        polygon.NewOutline()
        for x, y in [(5000000, 5000000), (15000000, 5000000), (15000000, 15000000)]:
            polygon.Append(x, y)
        footprint.Add(zone)
    elif feature == 'net_tie':
        footprint.AddNetTiePadGroup('1,2')
    assert pcbnew.SaveBoard(str(native_board), board)
    with pytest.raises(bridge.UnsupportedBoard):
        bridge.export_board(native_board, RULES, 100000)
    output = native_board.with_name('unsupported-output.kicad_pcb')
    plan = {'version': 3, 'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(), 'status': 'complete',
            'source_id': hashlib.sha256(native_board.read_bytes()).hexdigest(),
            'added_tracks': connection_tracks(), 'removed_track_ids': [], 'expanded_states': 0, 'work_used': 0}
    with pytest.raises(bridge.UnsupportedBoard):
        bridge.apply_plan(native_board, plan, output, expected_request=expected_request.read_bytes())
    assert not output.exists()


@pytest.mark.parametrize('location', ['board', 'footprint'])
@pytest.mark.parametrize('layer', [pcbnew.Margin, pcbnew.Dwgs_User])
def test_native_margin_geometry_is_rejected_but_documentation_graphics_are_allowed(
        native_board, expected_request, location, layer):
    board = pcbnew.LoadBoard(str(native_board))
    parent = board if location == 'board' else next(iter(board.GetFootprints()))
    shape = pcbnew.PCB_SHAPE(parent)
    shape.SetShape(pcbnew.SHAPE_T_SEGMENT)
    shape.SetLayer(layer)
    shape.SetStart(pcbnew.VECTOR2I(10000000, 5000000))
    shape.SetEnd(pcbnew.VECTOR2I(10000000, 15000000))
    shape.SetWidth(50000)
    parent.Add(shape)
    assert pcbnew.SaveBoard(str(native_board), board)
    # Save/reload and native DRC establish why otherwise identical drawings
    # have different acceptance outcomes; this is not only a layer-name check.
    report_path = native_board.with_name('margin-drc.json')
    subprocess.run(
        ['kicad-cli', 'pcb', 'drc', '--format', 'json', '--severity-all',
         '--output', str(report_path), str(native_board)],
        check=True, capture_output=True, text=True, timeout=30,
    )
    report = json.loads(report_path.read_text())
    edge_errors = [v for v in report['violations'] if v['type'] == 'copper_edge_clearance']
    output = native_board.with_name('margin-output.kicad_pcb')
    plan = {'version': 3, 'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(), 'status': 'complete',
            'source_id': hashlib.sha256(native_board.read_bytes()).hexdigest(),
            'added_tracks': connection_tracks(), 'removed_track_ids': [], 'expanded_states': 0, 'work_used': 0}
    if layer == pcbnew.Margin:
        assert edge_errors, 'native DRC must demonstrate the unrepresented rule'
        with pytest.raises(bridge.UnsupportedBoard, match='Margin'):
            bridge.export_board(native_board, RULES, 100000)
        with pytest.raises(bridge.UnsupportedBoard, match='Margin'):
            bridge.apply_plan(native_board, plan, output, expected_request=expected_request.read_bytes())
        assert not output.exists()
    else:
        assert not edge_errors
        bridge.export_board(native_board, RULES, 100000)
        bridge.apply_plan(native_board, plan, output, expected_request=expected_request.read_bytes())
        assert output.exists()


@pytest.mark.parametrize('status,source', [('unroutable', None), ('internal_error', None),
                                        ('complete', 'stale')])
def test_native_adapter_does_not_write_failed_or_stale_plan(native_board, expected_request, status, source):
    original = native_board.read_bytes()
    data = bridge.export_board(native_board, RULES, 100000)
    plan = {'version': 3, 'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(), 'status': status, 'source_id': source or data['source_id'],
            'added_tracks': [], 'removed_track_ids': [], 'expanded_states': 0, 'work_used': 0}
    output = native_board.with_name('output.kicad_pcb')
    with pytest.raises(ValueError):
        bridge.apply_plan(native_board, plan, output, expected_request=expected_request.read_bytes())
    assert not output.exists()
    assert native_board.read_bytes() == original


@pytest.mark.parametrize('operation', ['export', 'apply'])
def test_native_operations_pin_one_snapshot_without_source_sidecars(native_board, expected_request, monkeypatch, operation):
    original = native_board.read_bytes()
    expected = bridge.export_board(native_board, RULES, 100000)
    changed = pcbnew.LoadBoard(str(native_board))
    for footprint in changed.GetFootprints():
        if footprint.GetReference() == 'J2':
            footprint.SetPosition(pcbnew.VECTOR2I(17000000, 12000000))
    staging = native_board.with_name('concurrent.kicad_pcb')
    assert pcbnew.SaveBoard(str(staging), changed)
    changed_bytes = staging.read_bytes()
    staging.unlink()
    before_names = set(native_board.parent.iterdir())
    read_bytes = Path.read_bytes
    read_bounded = bridge.read_bounded
    reads = []

    def concurrent_read(path):
        value = read_bounded(path)
        if path == native_board:
            reads.append(path)
            native_board.write_bytes(changed_bytes)
        return value

    monkeypatch.setattr(bridge, 'read_bounded', concurrent_read)
    output = native_board.with_name('snapshot-output.kicad_pcb')
    if operation == 'export':
        result = bridge.export_board(native_board, RULES, 100000)
        assert result == expected
        expected_names = before_names
    else:
        plan = {'version': 3, 'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(), 'status': 'complete',
                'source_id': hashlib.sha256(original).hexdigest(),
                'added_tracks': connection_tracks(), 'removed_track_ids': [], 'expanded_states': 0, 'work_used': 0}
        bridge.apply_plan(native_board, plan, output, expected_request=expected_request.read_bytes())
        assert bridge.export_board(output, RULES, 100000)['pads'] == expected['pads']
        expected_names = before_names | {output}
    assert len(reads) == 1
    assert read_bytes(native_board) == changed_bytes
    assert set(native_board.parent.iterdir()) == expected_names


def test_native_publication_preserves_a_destination_created_during_validation(native_board, expected_request, monkeypatch):
    plan = {'version': 3, 'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(), 'status': 'complete',
            'source_id': hashlib.sha256(native_board.read_bytes()).hexdigest(),
            'added_tracks': connection_tracks(), 'removed_track_ids': [], 'expanded_states': 0, 'work_used': 0}
    output = native_board.with_name('concurrent-output.kicad_pcb')
    real_link = bridge.os.link

    def race(source, destination):
        destination.write_bytes(b'concurrent owner output')
        return real_link(source, destination)

    monkeypatch.setattr(bridge.os, 'link', race)
    with pytest.raises(FileExistsError):
        bridge.apply_plan(native_board, plan, output, expected_request=expected_request.read_bytes())
    assert output.read_bytes() == b'concurrent owner output'
    assert not list(native_board.parent.glob('.concurrent-output-*'))


def test_native_drc_timeout_refuses_publication(native_board, expected_request, monkeypatch):
    plan = {'version': 3, 'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(), 'status': 'complete',
            'source_id': hashlib.sha256(native_board.read_bytes()).hexdigest(),
            'added_tracks': connection_tracks(), 'removed_track_ids': [], 'expanded_states': 0, 'work_used': 0}
    output = native_board.with_name('timeout-output.kicad_pcb')

    def timeout(command, **kwargs):
        raise subprocess.TimeoutExpired(command, kwargs['timeout'])

    monkeypatch.setattr(bridge.subprocess, 'run', timeout)
    with pytest.raises(bridge.NativeValidationError, match='timed out'):
        bridge.apply_plan(native_board, plan, output, expected_request=expected_request.read_bytes())
    assert not output.exists()
    assert not list(native_board.parent.glob('.timeout-output-*'))


@pytest.mark.parametrize('case,status', [
    ('stale', 'invalid'), ('failed_plan', 'invalid'), ('missing_field', 'invalid'),
    ('boolean_net', 'invalid'), ('lock_string', 'invalid'), ('huge_width', 'invalid'),
    ('bad_coordinate', 'invalid'), ('zero_length', 'invalid'), ('duplicate_id', 'invalid'),
    ('duplicate_json', 'invalid'), ('invalid_json', 'invalid'), ('root_list', 'invalid'),
    ('missing_file', 'io_error'), ('existing_output', 'output_exists'),
    ('unsupported_rules', 'unsupported'),
])
def test_apply_cli_reports_input_failures_without_publication(native_board, expected_request, guarded_cli, case, status):
    run, _ = guarded_cli
    original = native_board.read_bytes()
    additions = connection_tracks()
    plan = {'version': 3, 'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(), 'status': 'complete',
            'source_id': hashlib.sha256(original).hexdigest(),
            'added_tracks': additions, 'removed_track_ids': [], 'expanded_states': 0, 'work_used': 0}
    if case == 'stale':
        plan['source_id'] = '0' * 64
    elif case == 'failed_plan':
        plan['status'] = 'budget_exhausted'
    elif case == 'missing_field':
        del additions[0]['start']
    elif case == 'boolean_net':
        additions[0]['net'] = True
    elif case == 'lock_string':
        additions[0]['locked'] = 'false'
    elif case == 'huge_width':
        additions[0]['width_nm'] = 2 ** 32
    elif case == 'bad_coordinate':
        additions[0]['start'] = 42
    elif case == 'zero_length':
        additions.append({**additions[0], 'id': str(uuid.uuid4()), 'end': additions[0]['start']})
    elif case == 'duplicate_id':
        additions[1]['id'] = additions[0]['id']
    elif case == 'unsupported_rules':
        native_board.with_suffix('.kicad_dru').write_text('(version 99)')
    plan_path = native_board.with_name('invalid-plan.json')
    text = json.dumps(plan)
    if case == 'duplicate_json':
        text = text.replace('"version": 3', '"version": 3, "version": 3')
    elif case == 'invalid_json':
        text = '{'
    elif case == 'root_list':
        text = '[]'
    if case != 'missing_file':
        plan_path.write_text(text)
    output = native_board.with_name('invalid-output.kicad_pcb')
    if case == 'existing_output':
        output.write_bytes(b'existing owner output')
    result = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
                  'apply', str(native_board), str(plan_path), str(output), '--request', str(expected_request)], check=False)
    assert result.returncode == 2
    outcome = json.loads(result.stderr.splitlines()[-1])
    assert outcome['status'] == status
    assert outcome['reason']
    assert 'Traceback' not in result.stderr
    if case == 'existing_output':
        assert output.read_bytes() == b'existing owner output'
    else:
        assert not output.exists()
    assert not list(native_board.parent.glob('.invalid-output-*'))
    assert native_board.read_bytes() == original


@pytest.mark.parametrize('case,status', [('rules_list', 'invalid'),
    ('native_floor', 'invalid'), ('missing_source', 'io_error'),
    ('malformed_board', 'invalid'),
    ('project_rules', 'unsupported'), ('existing_output', 'output_exists')])
def test_export_cli_reports_input_failures_without_publication(native_board, guarded_cli, case, status):
    run, _ = guarded_cli
    original = native_board.read_bytes()
    rules = [] if case == 'rules_list' else dict(RULES)
    if case == 'native_floor':
        rules['width_nm'] = 1
    if case == 'project_rules':
        native_board.with_suffix('.kicad_pro').write_text('{"meta":{"version":99}}')
    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(rules))
    source = native_board.with_name('missing.kicad_pcb') if case == 'missing_source' else native_board
    if case == 'malformed_board':
        source = native_board.with_name('malformed.kicad_pcb')
        source.write_text('not a KiCad board\n')
    output = native_board.with_name('failed-request.json')
    if case == 'existing_output':
        output.write_bytes(b'existing owner output')
    result = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
                  'export', str(source), str(output), '--rules', str(rules_path)], check=False)
    assert result.returncode == 2
    assert json.loads(result.stderr.splitlines()[-1])['status'] == status
    assert 'Traceback' not in result.stderr
    if case == 'existing_output':
        assert output.read_bytes() == b'existing owner output'
    else:
        assert not output.exists()
    assert not list(native_board.parent.glob('.failed-request-*'))
    assert native_board.read_bytes() == original


def test_export_write_failure_does_not_publish_partial_json(tmp_path, monkeypatch):
    output = tmp_path / 'request.json'
    write = Path.write_text

    def fail(path, text, **kwargs):
        write(path, text[:4], **kwargs)
        raise OSError('injected short write')

    monkeypatch.setattr(Path, 'write_text', fail)
    with pytest.raises(OSError, match='short write'):
        bridge.write_request({'version': 1}, output)
    assert not output.exists()
    assert not list(tmp_path.iterdir())


@pytest.mark.parametrize('report', [[], {'violations': [], 'unconnected_items': {}}, {}])
def test_invalid_native_report_is_a_typed_validation_failure(tmp_path, monkeypatch, report):
    output = tmp_path / 'drc.json'

    def invalid_report(command, **kwargs):
        output.write_text(json.dumps(report))
        return subprocess.CompletedProcess(command, 0)

    monkeypatch.setattr(bridge.subprocess, 'run', invalid_report)
    with pytest.raises(bridge.NativeValidationError, match='invalid violation/connectivity'):
        bridge.native_violations(tmp_path / 'board.kicad_pcb', output)


@pytest.mark.parametrize('counter', ['work_used', 'expanded_states'])
@pytest.mark.parametrize('value', ['missing', None, True, -1, 1.5, '1', 2**64])
def test_native_apply_rejects_invalid_work_counters(native_board, expected_request, guarded_cli, counter, value):
    run, _ = guarded_cli
    original = native_board.read_bytes()
    plan = {'version': 3, 'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(), 'status': 'complete',
            'source_id': hashlib.sha256(original).hexdigest(),
            'added_tracks': connection_tracks(), 'removed_track_ids': [],
            'expanded_states': 0, 'work_used': 0}
    if value == 'missing':
        del plan[counter]
    else:
        plan[counter] = value
    plan_path = native_board.with_name('counter-plan.json')
    plan_path.write_text(json.dumps(plan))
    output = native_board.with_name('counter-output.kicad_pcb')
    result = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
                  'apply', str(native_board), str(plan_path), str(output), '--request', str(expected_request)], check=False)
    assert result.returncode == 2
    failure = json.loads(result.stderr.splitlines()[-1])
    assert failure['status'] == 'invalid' and counter in failure['reason']
    assert not output.exists()
    assert native_board.read_bytes() == original


@pytest.mark.parametrize('limits_text,valid', [
    ('{}', True), ('{"max_work": 0, "max_depth": 1}', True),
    ('{"future_engine_policy": 7}', True),  # Rust owns schema/policy rejection.
    ('[]', False), ('null', False), ('{', False),
    ('{"max_work": 1, "max_work": 2}', False),
])
def test_export_budget_limits_json(native_board, guarded_cli, limits_text, valid):
    run, _ = guarded_cli
    original = native_board.read_bytes()
    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(RULES))
    limits_path = native_board.with_name('limits.json')
    limits_path.write_text(limits_text)
    output = native_board.with_name('limited-request.json')
    result = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
                  'export', str(native_board), str(output), '--rules', str(rules_path),
                  '--limits', str(limits_path)], check=False)
    if valid:
        assert result.returncode == 0, result.stderr
        assert json.loads(output.read_text())['limits'] == json.loads(limits_text)
    else:
        assert result.returncode == 2
        assert json.loads(result.stderr.splitlines()[-1])['status'] == 'invalid'
        assert not output.exists()
    assert native_board.read_bytes() == original


@pytest.mark.parametrize('limits,status,exit_code', [
    ({'max_work': 0}, 'work_exhausted', 5),
    ({'max_items': 0}, 'admission_exceeded', 6),
    ({'max_search_entries': 0}, 'admission_exceeded', 6),
    ({'max_journal_entries': 0}, 'journal_exhausted', 6),
    ({'max_depth': 0}, 'nesting_exhausted', 6),
])
def test_rust_budget_exhaustion_cannot_publish_native_output(
        native_board, guarded_cli, limits, status, exit_code):
    run, audit_log = guarded_cli
    original = native_board.read_bytes()
    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(RULES))
    limits_path = native_board.with_name('limits.json')
    limits_path.write_text(json.dumps(limits))
    request = native_board.with_name('limited-request.json')
    plan_path = native_board.with_name('limited-plan.json')
    run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'), 'export',
         str(native_board), str(request), '--rules', str(rules_path),
         '--limits', str(limits_path)])
    result = run(['cargo', 'run', '--locked', '--offline', '--manifest-path',
                  str(ROOT / 'rust-engine/Cargo.toml'), '--', str(request), str(plan_path)],
                 check=False)
    assert result.returncode == exit_code, result.stderr
    plan = json.loads(plan_path.read_text())
    assert plan['version'] == 3
    assert plan['status'] == status and plan['reason']
    assert plan['added_tracks'] == [] and plan['removed_track_ids'] == []
    assert type(plan['work_used']) is int and plan['work_used'] >= 0
    if 'max_work' in limits:
        assert plan['work_used'] <= limits['max_work']
    output = native_board.with_name('limited-output.kicad_pcb')
    applied = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
                   'apply', str(native_board), str(plan_path), str(output), '--request', str(request)], check=False)
    assert applied.returncode == 2
    assert json.loads(applied.stderr.splitlines()[-1])['status'] == 'invalid'
    assert not output.exists() and not list(native_board.parent.glob('.limited-output-*'))
    assert native_board.read_bytes() == original
    observations = [json.loads(line) for line in audit_log.read_text().splitlines()]
    assert sum(row.get('guard_started', False) for row in observations) >= 2
    assert all(row.get('allowed', True) for row in observations)


@pytest.mark.parametrize('case', ['missing_version', 'old_with_counters', 'old_without_counters', 'old_version2',
    'future_version', 'boolean_version', 'float_version', 'string_version',
    'missing_removals', 'null_removals', 'object_removals', 'string_removals',
    'nonstring_removal', 'non_uuid_removal', 'nil_uuid_removal',
    'uppercase_uuid_removal', 'duplicate_uuid_removal', 'supported_shape_removal'])
def test_native_result_schema_refusals(native_board, expected_request, guarded_cli, case):
    run, _ = guarded_cli
    original = native_board.read_bytes()
    dup_id = str(uuid.uuid4())
    plan = {'version': 3, 'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(), 'status': 'complete',
            'source_id': hashlib.sha256(original).hexdigest(),
            'added_tracks': connection_tracks(), 'removed_track_ids': [],
            'expanded_states': 0, 'work_used': 0}
    if case == 'missing_version':
        del plan['version']
    elif case.startswith('old_'):
        plan['version'] = 2 if case == 'old_version2' else 1
        if case == 'old_without_counters':
            del plan['expanded_states'], plan['work_used']
    elif case.endswith('_version'):
        plan['version'] = {'future_version': 4, 'boolean_version': True,
                           'float_version': 3.0, 'string_version': '3'}[case]
    elif case == 'missing_removals':
        del plan['removed_track_ids']
    else:
        plan['removed_track_ids'] = {'null_removals': None, 'object_removals': {},
            'string_removals': '', 'nonstring_removal': [1],
            'non_uuid_removal': ['not-a-uuid'],
            'nil_uuid_removal': ['00000000-0000-0000-0000-000000000000'],
            'uppercase_uuid_removal': [dup_id.upper()],
            'duplicate_uuid_removal': [dup_id, dup_id],
            'supported_shape_removal': [str(uuid.uuid4())]}[case]
    plan_path = native_board.with_name('schema-plan.json')
    plan_path.write_text(json.dumps(plan))
    output = native_board.with_name('schema-output.kicad_pcb')
    result = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
                  'apply', str(native_board), str(plan_path), str(output), '--request', str(expected_request)], check=False)
    assert result.returncode == 2
    failure = json.loads(result.stderr.splitlines()[-1])
    expected = 'unsupported' if case == 'supported_shape_removal' else 'invalid'
    assert failure['status'] == expected
    field = 'removed_track_ids' if 'removal' in case and expected == 'invalid' else None
    if field:
        assert field in failure['reason']
    elif expected == 'invalid':
        assert 'version3' in failure['reason']
    assert 'Traceback' not in result.stderr
    assert not output.exists() and native_board.read_bytes() == original


@pytest.mark.parametrize('document', ['board', 'plan', 'rules', 'limits', 'request'])
def test_native_cli_refuses_oversized_documents(native_board, expected_request, guarded_cli, document):
    run, _ = guarded_cli
    original = native_board.read_bytes()
    source = native_board.with_name('oversized.kicad_pcb')
    source.write_bytes(original)
    rules = native_board.with_name('rules.json')
    rules.write_text(json.dumps(RULES))
    limits = native_board.with_name('limits.json')
    limits.write_text('{}')
    plan = native_board.with_name('plan.json')
    plan.write_text('{}')
    oversized = {'board': source, 'plan': plan, 'rules': rules, 'limits': limits,
                 'request': expected_request}[document]
    with oversized.open('ab') as stream:
        stream.write(b' ' * (bridge.MAX_DOCUMENT_BYTES + 1 - oversized.stat().st_size))
    output = native_board.with_name('oversized-output')
    if document in ('plan', 'request'):
        command = ['apply', str(source), str(plan), str(output), '--request', str(expected_request)]
    else:
        command = ['export', str(source), str(output), '--rules', str(rules), '--limits', str(limits)]
    result = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'), *command], check=False)
    assert result.returncode == 2
    failure = json.loads(result.stderr.splitlines()[-1])
    assert failure['status'] == 'invalid'
    assert f'exceeds {bridge.MAX_DOCUMENT_BYTES} bytes' in failure['reason']
    assert 'Traceback' not in result.stderr
    assert not output.exists() and not list(native_board.parent.glob('.oversized-output-*'))
    assert native_board.read_bytes() == original


def test_native_exact_document_boundary_accepts_board_and_json(native_board, guarded_cli):
    run, _ = guarded_cli
    source_bytes = native_board.read_bytes()
    native_board.write_bytes(source_bytes + b' ' * (bridge.MAX_DOCUMENT_BYTES - len(source_bytes)))
    rules = native_board.with_name('rules.json')
    rule_bytes = json.dumps(RULES).encode()
    rules.write_bytes(rule_bytes + b' ' * (bridge.MAX_DOCUMENT_BYTES - len(rule_bytes)))
    output = native_board.with_name('boundary-request.json')
    result = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
                  'export', str(native_board), str(output), '--rules', str(rules)], check=False)
    assert result.returncode == 0, result.stderr
    exported = json.loads(output.read_text())
    assert exported['version'] == 1 and exported['rules'] == RULES
    assert exported['source_id'] == hashlib.sha256(native_board.read_bytes()).hexdigest()


@pytest.mark.parametrize('depth', [2000, 500000])
def test_deep_invalid_json_has_typed_cli_failure(native_board, expected_request, guarded_cli, depth):
    run, _ = guarded_cli
    plan = native_board.with_name('deep-plan.json')
    plan.write_text('{"nested":' + '[' * depth + '0' + ']' * depth + '}')
    output = native_board.with_name('deep-output.kicad_pcb')
    result = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
                  'apply', str(native_board), str(plan), str(output), '--request', str(expected_request)], check=False)
    assert result.returncode == 2
    failure = json.loads(result.stderr.splitlines()[-1])
    assert failure['status'] == 'invalid'
    if depth == 500000:
        assert failure['reason'] == 'JSON input exceeds parser nesting capacity'
    else:
        # Python 3.14's decoder accepts this depth; older decoders can refuse it.
        assert ('nesting capacity' in failure['reason'] or
                failure['reason'] == 'only a complete version3 Rust result can be written')
    assert 'Traceback' not in result.stderr and not output.exists()


def test_export_refuses_serialization_above_engine_input_limit(tmp_path):
    output = tmp_path / 'request.json'
    # Includes JSON syntax/indentation, so this payload is just above the bound.
    with pytest.raises(ValueError, match='exported JSON exceeds'):
        bridge.write_request({'padding': 'x' * bridge.MAX_DOCUMENT_BYTES}, output)
    assert not list(tmp_path.iterdir())


def test_export_serialization_has_no_nesting_indentation_growth(tmp_path):
    depth = 2000
    nested = 0
    for _ in range(depth):
        nested = [nested]
    output = tmp_path / 'request.json'
    bridge.write_request({'limits': {'nested': nested}}, output)
    assert output.stat().st_size < depth * 3 + 100
    # The representation is still the same object; the native seam does not
    # pre-empt Rust's validation of limits or select resource policy.
    loaded = json.loads(output.read_bytes())['limits']['nested']
    for _ in range(depth):
        assert isinstance(loaded, list) and len(loaded) == 1
        loaded = loaded[0]
    assert loaded == 0


def test_export_encoder_recursion_is_typed_and_leaves_no_output(tmp_path):
    nested = 0
    for _ in range(100000):
        nested = [nested]
    output = tmp_path / 'request.json'
    with pytest.raises(ValueError, match='exported JSON exceeds encoder nesting capacity'):
        bridge.write_request({'limits': {'nested': nested}}, output)
    assert not list(tmp_path.iterdir())


@pytest.mark.parametrize('extra', [0, 1])
def test_export_serialization_exact_byte_boundary(tmp_path, extra):
    output = tmp_path / 'request.json'
    payload = 'x' * (bridge.MAX_DOCUMENT_BYTES - len(b'{"padding":""}\n') + extra)
    if extra:
        with pytest.raises(ValueError, match='exported JSON exceeds'):
            bridge.write_request({'padding': payload}, output)
        assert not list(tmp_path.iterdir())
    else:
        bridge.write_request({'padding': payload}, output)
        assert output.stat().st_size == bridge.MAX_DOCUMENT_BYTES
        assert json.loads(output.read_bytes()) == {'padding': payload}


def test_oversized_native_report_is_a_validation_failure(tmp_path, monkeypatch):
    report = tmp_path / 'drc.json'

    def large_report(command, **kwargs):
        report.write_bytes(b' ' * (bridge.MAX_DOCUMENT_BYTES + 1))
        return subprocess.CompletedProcess(command, 0)

    monkeypatch.setattr(bridge.subprocess, 'run', large_report)
    with pytest.raises(bridge.NativeValidationError, match='exceeds'):
        bridge.native_violations(tmp_path / 'board.kicad_pcb', report)


def test_deep_native_report_has_typed_decoder_failure(tmp_path, monkeypatch):
    report = tmp_path / 'drc.json'

    def deep_report(command, **kwargs):
        report.write_text('{"nested":' + '[' * 500000 + '0' + ']' * 500000 + '}')
        return subprocess.CompletedProcess(command, 0)

    monkeypatch.setattr(bridge.subprocess, 'run', deep_report)
    with pytest.raises(bridge.NativeValidationError) as failure:
        bridge.native_violations(tmp_path / 'board.kicad_pcb', report)
    assert isinstance(failure.value.__cause__, RecursionError)


@pytest.mark.parametrize('identity', ['missing', None, True, 1, [], {}, '', '0' * 64,
                                    'A' * 64, 'uppercase_correct', 'trailing_space'])
def test_native_apply_requires_matching_request_identity(native_board, expected_request, guarded_cli, identity):
    run, _ = guarded_cli
    original = native_board.read_bytes()
    plan = {'version': 3, 'status': 'complete',
            'source_id': hashlib.sha256(original).hexdigest(),
            'added_tracks': connection_tracks(), 'removed_track_ids': [],
            'expanded_states': 0, 'work_used': 0}
    if identity != 'missing':
        plan['request_sha256'] = identity
    digest = hashlib.sha256(expected_request.read_bytes()).hexdigest()
    if identity == 'uppercase_correct':
        plan['request_sha256'] = digest.upper()
        assert plan['request_sha256'] != digest
    elif identity == 'trailing_space':
        plan['request_sha256'] = digest + ' '
    plan_path = native_board.with_name('unbound-plan.json')
    plan_path.write_text(json.dumps(plan))
    output = native_board.with_name('unbound-output.kicad_pcb')
    result = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
                  'apply', str(native_board), str(plan_path), str(output),
                  '--request', str(expected_request)], check=False)
    assert result.returncode == 2
    assert json.loads(result.stderr.splitlines()[-1]) == {
        'status': 'invalid',
        'reason': 'Rust plan request_sha256 does not match the expected request'}
    assert not output.exists() and not list(native_board.parent.glob('.unbound-output-*'))
    assert native_board.read_bytes() == original


@pytest.mark.parametrize('mode', ['omitted', 'missing_file'])
def test_native_apply_requires_request_document(native_board, expected_request, guarded_cli, mode):
    run, _ = guarded_cli
    plan = native_board.with_name('plan.json')
    plan.write_text('{}')
    output = native_board.with_name('missing-request-output.kicad_pcb')
    command = ['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
               'apply', str(native_board), str(plan), str(output)]
    if mode == 'missing_file':
        command.extend(['--request', str(expected_request.with_name('absent.json'))])
    result = run(command, check=False)
    assert result.returncode == 2
    if mode == 'omitted':
        assert '--request' in result.stderr and 'required' in result.stderr
    else:
        assert json.loads(result.stderr.splitlines()[-1])['status'] == 'io_error'
    assert not output.exists() and 'Traceback' not in result.stderr


@pytest.mark.parametrize('change', ['width', 'limits', 'expansions', 'whitespace'])
def test_native_apply_rejects_same_board_result_for_different_request(
        native_board, expected_request, guarded_cli, change):
    run, _ = guarded_cli
    original = native_board.read_bytes()
    request_a = expected_request.read_bytes()
    plan_path = native_board.with_name('plan-a.json')
    run(['cargo', 'run', '--locked', '--offline', '--manifest-path',
         str(ROOT / 'rust-engine/Cargo.toml'), '--', str(expected_request), str(plan_path)])
    plan = json.loads(plan_path.read_bytes())
    assert plan['status'] == 'complete'
    assert plan['request_sha256'] == hashlib.sha256(request_a).hexdigest()
    data = json.loads(request_a)
    if change == 'width':
        data['rules']['width_nm'] = 500000
    elif change == 'limits':
        data['limits'] = {'max_work': 1}
    elif change == 'expansions':
        data['max_expansions'] = 1
    request_b = native_board.with_name('request-b.json')
    request_b.write_bytes(request_a + b' ' if change == 'whitespace' else json.dumps(data).encode())
    assert json.loads(request_b.read_bytes())['source_id'] == plan['source_id']
    output = native_board.with_name('stale-output.kicad_pcb')
    result = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
                  'apply', str(native_board), str(plan_path), str(output),
                  '--request', str(request_b)], check=False)
    assert result.returncode == 2
    assert 'request_sha256' in json.loads(result.stderr.splitlines()[-1])['reason']
    assert not output.exists() and native_board.read_bytes() == original
    assert expected_request.read_bytes() == request_a


def test_failed_publication_cannot_apply_old_result_as_new_request(native_board, expected_request, guarded_cli):
    run, _ = guarded_cli
    original = native_board.read_bytes()
    plan_path = native_board.with_name('retained-plan.json')
    run(['cargo', 'run', '--locked', '--offline', '--manifest-path',
         str(ROOT / 'rust-engine/Cargo.toml'), '--', str(expected_request), str(plan_path)])
    old_bytes = plan_path.read_bytes()
    plan_a = json.loads(old_bytes)
    assert plan_a['status'] == 'complete'
    request_b = native_board.with_name('request-b.json')
    changed = json.loads(expected_request.read_bytes())
    changed['rules']['width_nm'] = 500000
    bridge.write_request(changed, request_b)
    engine = _built_rust_engine(run)
    fresh_path = native_board.with_name('fresh-b.json')
    run([str(engine), str(request_b), str(fresh_path)])
    plan_b = json.loads(fresh_path.read_bytes())
    assert plan_b['status'] == 'complete'
    assert plan_b['source_id'] == plan_a['source_id']
    assert {t['width_nm'] for t in plan_b['added_tracks']} == {500000}
    assert plan_b['request_sha256'] != plan_a['request_sha256']
    # F-M5-N4 uses a unique monotonic temp name per invocation, so a stale
    # PID-named temp file next to a target does not block publication or lose data.
    stale_probe = '''import os, pathlib, sys
target = pathlib.Path(sys.argv[3])
target.with_name(f".{target.name}.{os.getpid()}.tmp").write_bytes(b"foreign temporary")
os.execv(sys.argv[1], sys.argv[1:])
'''
    stale_target = native_board.with_name('stale-pid-temp-ok.json')
    stale_run = run(['/usr/bin/python3', '-c', stale_probe, str(engine), str(request_b), str(stale_target)], check=False)
    assert stale_run.returncode == 0
    assert json.loads(stale_target.read_bytes())['request_sha256'] == plan_b['request_sha256']
    foreign = list(native_board.parent.glob('.stale-pid-temp-ok.json.*.tmp'))
    assert len(foreign) == 1 and foreign[0].read_bytes() == b'foreign temporary'
    # A read-only output directory provokes a real publication failure over the
    # older retained plan, leaving old bytes untouched and returning rc 8.
    native_board.parent.chmod(0o555)
    try:
        failed = run([str(engine), str(request_b), str(plan_path)], check=False)
    finally:
        native_board.parent.chmod(0o755)
    assert failed.returncode == 8 and 'no fresh result established' in failed.stderr
    assert plan_path.read_bytes() == old_bytes
    output = native_board.with_name('mismatched-output.kicad_pcb')
    rejected = run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
                    'apply', str(native_board), str(plan_path), str(output),
                    '--request', str(request_b)], check=False)
    assert rejected.returncode == 2
    assert 'request_sha256' in json.loads(rejected.stderr.splitlines()[-1])['reason']
    assert not output.exists() and not list(native_board.parent.glob('.mismatched-output-*'))
    # Each matching pair remains usable; native apply itself checks DRC/opens.
    for label, result_path, request_path in [('a', plan_path, expected_request), ('b', fresh_path, request_b)]:
        accepted = native_board.with_name(f'matching-{label}.kicad_pcb')
        run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
             'apply', str(native_board), str(result_path), str(accepted),
             '--request', str(request_path)])
        assert accepted.exists()
    assert native_board.read_bytes() == original and plan_path.read_bytes() == old_bytes
    assert foreign[0].read_bytes() == b'foreign temporary'


def test_native_apply_pins_one_expected_request_read(native_board, expected_request, monkeypatch):
    request_a = expected_request.read_bytes()
    plan = {'version': 3, 'status': 'complete',
            'request_sha256': hashlib.sha256(request_a).hexdigest(),
            'source_id': hashlib.sha256(native_board.read_bytes()).hexdigest(),
            'added_tracks': connection_tracks(), 'removed_track_ids': [],
            'expanded_states': 0, 'work_used': 0}
    plan_path = native_board.with_name('pinned-plan.json')
    plan_path.write_text(json.dumps(plan))
    output = native_board.with_name('pinned-request-output.kicad_pcb')
    read_bounded = bridge.read_bounded
    reads = []

    def change_after_read(path):
        value = read_bounded(path)
        if path == expected_request:
            reads.append(path)
            expected_request.write_bytes(request_a + b' ')
        return value

    monkeypatch.setattr(bridge, 'read_bounded', change_after_read)
    monkeypatch.setattr('sys.argv', ['rust_engine_kicad.py', 'apply', str(native_board),
                                   str(plan_path), str(output), '--request', str(expected_request)])
    assert bridge.main() == 0
    assert reads == [expected_request] and output.exists()
    assert expected_request.read_bytes() == request_a + b' '


def test_exact_request_byte_limit_routes_and_applies(native_board, expected_request, guarded_cli):
    run, _ = guarded_cli
    original = native_board.read_bytes()
    body = expected_request.read_bytes()
    expected_request.write_bytes(body + b' ' * (bridge.MAX_DOCUMENT_BYTES - len(body)))
    plan_path = native_board.with_name('boundary-plan.json')
    run(['cargo', 'run', '--locked', '--offline', '--manifest-path',
         str(ROOT / 'rust-engine/Cargo.toml'), '--', str(expected_request), str(plan_path)])
    plan = json.loads(plan_path.read_bytes())
    assert plan['status'] == 'complete'
    assert plan['request_sha256'] == hashlib.sha256(expected_request.read_bytes()).hexdigest()
    output = native_board.with_name('boundary-output.kicad_pcb')
    run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'), 'apply',
         str(native_board), str(plan_path), str(output), '--request', str(expected_request)])
    assert output.exists() and native_board.read_bytes() == original


@pytest.mark.parametrize('kind', ['none', 'text', 'bytearray', 'memoryview', 'dict', 'path', 'oversized'])
@pytest.mark.parametrize('entrypoint', ['apply_plan', 'apply_snapshot'])
def test_native_request_api_admission(native_board, expected_request, entrypoint, kind):
    original = native_board.read_bytes()
    body = expected_request.read_bytes()
    if kind == 'oversized':
        # Match the digest of the entire oversized value so a missing size check
        # cannot be hidden by a later hash mismatch. The native plan is valid.
        body += b' ' * (bridge.MAX_DOCUMENT_BYTES + 1 - len(body))
        argument = body
        reason = f'expected request exceeds {bridge.MAX_DOCUMENT_BYTES} bytes'
    else:
        argument = {'none': None, 'text': body.decode(), 'bytearray': bytearray(body),
                    'memoryview': memoryview(body), 'dict': json.loads(body),
                    'path': expected_request}[kind]
        reason = 'expected request must be the exact request bytes'
    plan = {'version': 3, 'status': 'complete',
            'request_sha256': hashlib.sha256(body).hexdigest(),
            'source_id': hashlib.sha256(original).hexdigest(),
            'added_tracks': connection_tracks(), 'removed_track_ids': [],
            'expanded_states': 0, 'work_used': 0}
    output = native_board.with_name('api-refused.kicad_pcb')
    with pytest.raises(ValueError, match=reason):
        getattr(bridge, entrypoint)(native_board, plan, output, expected_request=argument)
    assert not output.exists() and not list(native_board.parent.glob('.api-refused-*'))
    assert native_board.read_bytes() == original


@pytest.mark.parametrize(
    'uuid_order',
    [
        None,       # Fresh random KiCad UUIDs on save
        (1, 2, 3),  # J1 (12M, 10M) smallest UUID
        (2, 1, 3),  # J2 (4M, 10M) smallest UUID
        (3, 2, 1),  # J3 (8M, 16M) smallest UUID
    ],
)
def test_multiterminal_t_corridor_normalizes_collinear_overlaps(native_board, guarded_cli, uuid_order):
    run, _ = guarded_cli
    board = pcbnew.LoadBoard(str(native_board))
    signal = next(pad.GetNetCode() for pad in board.GetPads() if pad.GetNetname() == 'SIGNAL')
    for item in list(board.GetFootprints()) + list(board.GetTracks()):
        board.Remove(item)
    for idx, pos in enumerate(((12000000, 10000000), (4000000, 10000000), (8000000, 16000000)), 1):
        fp = pcbnew.FOOTPRINT(board)
        fp.SetReference(f'J{idx}')
        fp.SetPosition(pcbnew.VECTOR2I(*pos))
        if uuid_order is not None:
            rank = uuid_order[idx - 1]
            fp.SetUuid(pcbnew.KIID(f'00000000-0000-4000-8000-{rank:012x}'))
        board.Add(fp)
        pad = pcbnew.PAD(fp)
        pad.SetNumber('1')
        pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        pad.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
        pad.SetSize(pcbnew.VECTOR2I(1000000, 1000000))
        pad.SetPosition(pcbnew.VECTOR2I(*pos))
        layers = pcbnew.LSET()
        layers.AddLayer(pcbnew.F_Cu)
        pad.SetLayerSet(layers)
        pad.SetNetCode(signal)
        if uuid_order is not None:
            rank = uuid_order[idx - 1]
            pad.SetUuid(pcbnew.KIID(f'00000000-0000-4000-8000-{100 + rank:012x}'))
        fp.Add(pad)
    for idx, (start, end) in enumerate((
            ((2300000, 8300000), (6750000, 8300000)),
            ((2300000, 11700000), (6750000, 11700000)),
            ((2300000, 8300000), (2300000, 11700000)),
            ((6750000, 11250000), (6750000, 15000000)),
            ((9250000, 8300000), (13700000, 8300000)),
            ((9250000, 11700000), (13700000, 11700000)),
            ((13700000, 8300000), (13700000, 11700000)),
            ((9250000, 11250000), (9250000, 15000000))), 1):
        t = pcbnew.PCB_TRACK(board)
        t.SetLayer(pcbnew.F_Cu)
        t.SetNetCode(0)
        t.SetStart(pcbnew.VECTOR2I(*start))
        t.SetEnd(pcbnew.VECTOR2I(*end))
        t.SetWidth(RULES['width_nm'])
        t.SetLocked(True)
        if uuid_order is not None:
            t.SetUuid(pcbnew.KIID(f'00000000-0000-4000-8000-{200 + idx:012x}'))
        board.Add(t)
    assert pcbnew.SaveBoard(str(native_board), board)
    data = bridge.export_board(native_board, {**RULES, 'grid_nm': 500000}, 100000)
    assert [p['at'] for p in data['pads']] == [
        [4000000, 10000000],
        [8000000, 16000000],
        [12000000, 10000000],
    ]
    assert data['tracks'] == sorted(
        data['tracks'],
        key=lambda t: (t['net'], t['start'], t['end'], t['width_nm'], t['locked'], t['id']),
    )
    request, plan_path = native_board.with_name('t-corridor.json'), native_board.with_name('t-plan.json')
    bridge.write_request(data, request)
    run(['cargo', 'run', '--locked', '--offline', '--manifest-path',
         str(ROOT / 'rust-engine/Cargo.toml'), '--', str(request), str(plan_path)])
    plan = json.loads(plan_path.read_bytes())
    assert plan['status'] == 'complete'
    tracks = plan['added_tracks']
    assert len(tracks) == 2
    assert sum(abs(t['end'][0] - t['start'][0]) + abs(t['end'][1] - t['start'][1]) for t in tracks) == 14000000
    for i, a in enumerate(tracks):
        for b in tracks[i + 1:]:
            for axis in (0, 1):
                ortho = 1 - axis
                if a['start'][ortho] == a['end'][ortho] == b['start'][ortho] == b['end'][ortho]:
                    alo, ahi = sorted((a['start'][axis], a['end'][axis]))
                    blo, bhi = sorted((b['start'][axis], b['end'][axis]))
                    assert min(ahi, bhi) <= max(alo, blo), (a, b)
    output = native_board.with_name('t-routed.kicad_pcb')
    run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'), 'apply',
         str(native_board), str(plan_path), str(output), '--request', str(request)])
    before = bridge.native_violations(native_board, native_board.with_name('t-before-drc.json'))
    after = run_native_drc(output, sidecar_source=native_board).raw
    assert before['unconnected_items'] and after['unconnected_items'] == []
    key = lambda violation: json.dumps(violation, sort_keys=True)
    assert not (Counter(map(key, after['violations'])) - Counter(map(key, before['violations'])))


def test_multiterminal_t_corridor_partial_overlap_trims_cleanly(native_board, guarded_cli):
    run, _ = guarded_cli
    board = pcbnew.LoadBoard(str(native_board))
    signal = next(pad.GetNetCode() for pad in board.GetPads() if pad.GetNetname() == 'SIGNAL')
    for item in list(board.GetFootprints()) + list(board.GetTracks()):
        board.Remove(item)
    for idx, pos in enumerate(((4000000, 10000000), (12000000, 10000000), (9000000, 16000000)), 1):
        fp = pcbnew.FOOTPRINT(board)
        fp.SetReference(f'J{idx}')
        fp.SetPosition(pcbnew.VECTOR2I(*pos))
        board.Add(fp)
        pad = pcbnew.PAD(fp)
        pad.SetNumber('1')
        pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        pad.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
        pad.SetSize(pcbnew.VECTOR2I(1000000, 1000000))
        pad.SetPosition(pcbnew.VECTOR2I(*pos))
        layers = pcbnew.LSET()
        layers.AddLayer(pcbnew.F_Cu)
        pad.SetLayerSet(layers)
        pad.SetNetCode(signal)
        fp.Add(pad)
    for start, end in (
            ((2300000, 8300000), (14700000, 8300000)),
            ((2300000, 11700000), (7750000, 11700000)),
            ((2300000, 8300000), (2300000, 11700000)),
            ((7750000, 11700000), (7750000, 14500000)),
            ((10250000, 11700000), (14700000, 11700000)),
            ((14700000, 8300000), (14700000, 11700000)),
            ((10250000, 11700000), (10250000, 14500000))):
        t = pcbnew.PCB_TRACK(board)
        t.SetLayer(pcbnew.F_Cu)
        t.SetNetCode(0)
        t.SetStart(pcbnew.VECTOR2I(*start))
        t.SetEnd(pcbnew.VECTOR2I(*end))
        t.SetWidth(RULES['width_nm'])
        t.SetLocked(True)
        board.Add(t)
    assert pcbnew.SaveBoard(str(native_board), board)
    data = bridge.export_board(native_board, {**RULES, 'grid_nm': 500000}, 100000)
    request, plan_path = native_board.with_name('t-partial.json'), native_board.with_name('t-partial-plan.json')
    bridge.write_request(data, request)
    run(['cargo', 'run', '--locked', '--offline', '--manifest-path',
         str(ROOT / 'rust-engine/Cargo.toml'), '--', str(request), str(plan_path)])
    plan = json.loads(plan_path.read_bytes())
    assert plan['status'] == 'complete'
    tracks = plan['added_tracks']
    assert len(tracks) == 2
    assert sum(abs(t['end'][0] - t['start'][0]) + abs(t['end'][1] - t['start'][1]) for t in tracks) == 14000000
    for i, a in enumerate(tracks):
        for b in tracks[i + 1:]:
            for axis in (0, 1):
                ortho = 1 - axis
                if a['start'][ortho] == a['end'][ortho] == b['start'][ortho] == b['end'][ortho]:
                    alo, ahi = sorted((a['start'][axis], a['end'][axis]))
                    blo, bhi = sorted((b['start'][axis], b['end'][axis]))
                    assert min(ahi, bhi) <= max(alo, blo), (a, b)
    output = native_board.with_name('t-partial-routed.kicad_pcb')
    run(['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'), 'apply',
         str(native_board), str(plan_path), str(output), '--request', str(request)])
    before = bridge.native_violations(native_board, native_board.with_name('t-partial-before-drc.json'))
    after = run_native_drc(output, sidecar_source=native_board).raw
    assert before['unconnected_items'] and after['unconnected_items'] == []
    key = lambda violation: json.dumps(violation, sort_keys=True)
    assert not (Counter(map(key, after['violations'])) - Counter(map(key, before['violations'])))


def _built_rust_engine(run):
    built = run(['cargo', 'build', '--locked', '--offline', '--message-format=json',
                 '--bin', 'kicad-route-engine', '--manifest-path', str(ROOT / 'rust-engine/Cargo.toml')])
    for line in built.stdout.splitlines():
        artifact = json.loads(line)
        if artifact['reason'] == 'compiler-artifact' and artifact.get('executable'):
            if artifact['target']['name'] == 'kicad-route-engine':
                return Path(artifact['executable'])
    raise AssertionError('cargo build did not report the kicad-route-engine executable')


def test_route_native_requires_an_operation_for_pair_tuning_controls(tmp_path, guarded_cli):
    from test_diff_pairs import pair_project

    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    source = pair_project(tmp_path / 'source') / 'pair.kicad_pcb'
    project = source.with_suffix('.kicad_pro')
    settings = project.read_bytes()
    board = pcbnew.LoadBoard(str(source))
    far = next(fp for fp in board.GetFootprints() if fp.GetReference() == 'J2')
    negative = next(pad for pad in far.Pads() if pad.GetNetname() == '/CAN-')
    negative.Move(pcbnew.VECTOR2I(pcbnew.FromMM(3), 0))
    assert pcbnew.SaveBoard(str(source), board)
    project.write_bytes(settings)
    for option, value in [('--length-match-tolerance', '0.01'), ('--meander-amplitude', '1')]:
        output = tmp_path / 'unused.kicad_pcb'
        proc = run([str(engine), 'route-native', str(source), str(output),
                    '--diff-pairs', 'auto', option, value], check=False)
        operation = json.loads(proc.stdout)
        assert proc.returncode == 2 and operation['status'] == 'invalid', operation
        assert option in operation['reason']
        assert not output.exists()

    output = tmp_path / 'matched.kicad_pcb'
    run([str(engine), 'route-native', str(source), str(output), '--diff-pairs', 'auto',
         '--length-match-group-json', '["/CAN+","/CAN-"]',
         '--length-match-tolerance', '0.01', '--meander-amplitude', '1'])
    saved = pcbnew.LoadBoard(str(output))
    lengths = Counter()
    for track in saved.GetTracks():
        assert not isinstance(track, pcbnew.PCB_VIA)
        lengths[track.GetNetname()] += track.GetLength()
    assert set(lengths) == {'/CAN+', '/CAN-'}
    assert abs(lengths['/CAN+'] - lengths['/CAN-']) <= 10_000


def test_sigkill_after_board_publication_preserves_board_and_original_rules(
        tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    source_dir = tmp_path / 'source'
    shutil.copytree(ROOT / 'fixtures/route_demo', source_dir)
    source = source_dir / 'route_demo.kicad_pcb'
    originals = {path: path.read_bytes() for path in
                 (source, source.with_suffix('.kicad_pro'), source.with_suffix('.kicad_dru'))}
    assert len(run_native_drc(source, refill_zones=True).unconnected_items) == 6

    control = tmp_path / 'control.kicad_pcb'
    control_report = tmp_path / 'control.json'
    run([str(engine), 'route-native', str(source), str(control),
         '--operation-result', str(control_report)])
    completed = json.loads(control_report.read_bytes())
    assert completed['status'] == 'complete'
    expected_hash = completed['publication']['output_sha256']
    assert hashlib.sha256(control.read_bytes()).hexdigest() == expected_hash

    board_dir = tmp_path / 'published'
    board_dir.mkdir()
    output = board_dir / control.name
    report = tmp_path / 'interrupted.json'
    trace = tmp_path / 'publish-syscalls.log'
    # Trace only the router parent. Its successful directory fsync follows the
    # board hard link. SIGKILL at the subsequent report link prevents return
    # to user space and cannot race a poll for the destination.
    stopped = run(['strace', '-o', str(trace), '-y',
                   '-P', str(board_dir), '-P', str(report),
                   '-e', 'trace=fsync,link,linkat', '-e', 'inject=link,linkat:signal=SIGKILL',
                   str(engine), 'route-native', str(source), str(output),
                   '--operation-result', str(report)], check=False)
    assert stopped.returncode == -signal.SIGKILL, stopped.stderr
    records = trace.read_text().splitlines()
    sync = next(i for i, line in enumerate(records)
                if line.startswith('fsync(') and f'<{board_dir}>' in line and line.endswith('= 0'))
    assert any(line.startswith(('link(', 'linkat(')) and f'"{report}"' in line
               for line in records[sync + 1:]), records
    assert not stopped.stdout.strip()
    assert not report.exists()
    assert hashlib.sha256(output.read_bytes()).hexdigest() == expected_hash
    assert all(path.read_bytes() == data for path, data in originals.items())
    reopened = run_native_drc(output, sidecar_source=source, refill_zones=True)
    assert reopened.unconnected_items == []
    assert reopened.violations == []
    assert all(path.read_bytes() == data for path, data in originals.items())


@pytest.mark.parametrize(('failed_directory', 'syscall'), [
    (None, 'fsync'), ('board', 'fsync'), ('board', 'openat'), ('request', 'fsync'), ('report', 'fsync'),
])
def test_native_publication_reports_directory_sync_errors(tmp_path, guarded_cli, failed_directory, syscall):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    source = ROOT / 'fixtures/route_demo/route_demo.kicad_pcb'
    destinations = {}
    for kind, name in [('board', 'routed.kicad_pcb'), ('request', 'input.json'), ('report', 'operation.json')]:
        folder = tmp_path / kind
        folder.mkdir()
        destinations[kind] = folder / name
    output, request, report = (destinations[k] for k in ('board', 'request', 'report'))
    trace = tmp_path / 'sync.log'
    watched = destinations[failed_directory or 'board'].parent
    command = ['strace', '-y', '-o', str(trace), '-P', str(watched), '-e', f'trace={syscall}']
    if failed_directory:
        # The board directory is opened first to lock publication, then to sync the link.
        occurrence = ':when=2' if failed_directory == 'board' and syscall == 'openat' else ''
        command += ['-e', f'inject={syscall}:error=EIO{occurrence}']
    result = run([*command, str(engine), 'route-native', str(source), str(output),
                  '--save-request', str(request), '--operation-result', str(report)], check=False)
    syncs = [line for line in trace.read_text().splitlines() if line.startswith(f'{syscall}(')]
    if failed_directory == "board" and syscall == "openat":
        assert len(syncs) == 2 and str(watched) in syncs[0] and "EIO" not in syncs[0], syncs
        syncs = syncs[1:]
    assert len(syncs) == 1 and str(watched) in syncs[0], syncs
    assert ('EIO' in syncs[0]) == bool(failed_directory), syncs
    assert result.returncode == (8 if failed_directory else 0), result.stderr
    final = json.loads(result.stdout)
    saved = json.loads(report.read_bytes())
    assert final['publication']['published'] and final['publication']['commit_point_reached']
    assert final['publication']['output_sha256'] == hashlib.sha256(output.read_bytes()).hexdigest()
    assert final['publication']['output_bytes'] == output.stat().st_size
    assert final['publication']['ambiguous_termination'] == bool(failed_directory)
    assert final['status'] == ('ambiguous_termination' if failed_directory else 'complete')
    assert final['staging']['cleaned_up']
    assert request.exists() == (failed_directory != 'board')
    if request.exists():
        assert final['request']['saved_request_path'] == str(request)
        assert hashlib.sha256(request.read_bytes()).hexdigest() == final['request']['request_sha256']
    if failed_directory:
        assert str(destinations[failed_directory]) in final['publication']['reconciliation_note']
        assert 'Input/output error' in final['reason']
    if failed_directory == 'report':
        # The operation report was already linked with the pre-sync state.
        # The process exit and stdout record the subsequent error.
        assert saved['status'] == 'complete'
        assert saved['publication']['output_sha256'] == final['publication']['output_sha256']
    else:
        assert saved == final
    phase = next(p for p in final['phases'] if p['phase'] == 'final_publish')
    assert phase['status'] == ('failed' if failed_directory in ('board', 'request') else 'ok')


@pytest.mark.parametrize("incumbent_project", [False, True])
def test_killed_board_link_rolls_back_only_new_companions(guarded_cli, tmp_path, incumbent_project):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    source = ROOT / "fixtures/route_demo/route_demo.kicad_pcb"
    output = tmp_path / "interrupted.kicad_pcb"
    project = output.with_suffix(".kicad_pro")
    rules = output.with_suffix(".kicad_dru")
    if incumbent_project:
        shutil.copyfile(source.with_suffix(".kicad_pro"), project)
        original_inode = project.stat().st_ino

    # The rule files are already in place when linking the board. Prevent that
    # syscall from succeeding and kill the publisher before it can unwind.
    proc = run(["strace", "-o", str(tmp_path / "trace"), "-P", str(output),
                "-e", "trace=link,linkat", "-e", "inject=link,linkat:error=EIO:signal=SIGKILL",
                str(engine), "route-native", str(source), str(output)], check=False)
    assert proc.returncode == -signal.SIGKILL, proc.stderr
    deadline = time.monotonic() + 5
    while any(tmp_path.glob(".kicad-route-pub-*")) and time.monotonic() < deadline:
        time.sleep(0.02)
    assert not any(tmp_path.glob(".kicad-route-pub-*"))
    assert not rules.exists() and not output.exists()
    assert project.exists() == incumbent_project
    if incumbent_project:
        assert project.stat().st_ino == original_inode
        assert project.read_bytes() == source.with_suffix(".kicad_pro").read_bytes()


def test_competing_board_publishers_preserve_winning_project(guarded_cli, tmp_path):
    from concurrent.futures import ThreadPoolExecutor

    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    source = ROOT / "fixtures/route_demo/route_demo.kicad_pcb"
    output = tmp_path / "racing.kicad_pcb"
    args = [str(engine), "route-native", str(source), str(output)]
    with ThreadPoolExecutor(max_workers=2) as workers:
        futures = [workers.submit(run, args, check=False) for _ in range(2)]
        results = [json.loads(f.result().stdout) for f in futures]
    assert sorted(op["status"] for op in results) == ["complete", "destination_exists"]
    for suffix in (".kicad_pro", ".kicad_dru"):
        assert output.with_suffix(suffix).read_bytes() == source.with_suffix(suffix).read_bytes()
    assert not run_native_drc(output, refill_zones=True).unconnected_items


def test_native_route_preserves_stencil_only_smd_apertures(native_board, guarded_cli):
    run, _ = guarded_cli
    board = pcbnew.LoadBoard(str(native_board))
    footprint = next(iter(board.GetFootprints()))
    copper_ids = {bridge.item_id(pad) for pad in board.GetPads()}
    stencil_layers = {}
    for layer in (pcbnew.F_Paste, pcbnew.B_Paste):
        pad = pcbnew.PAD(footprint)
        pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        pad.SetShape(pcbnew.PAD_SHAPE_RECT)
        pad.SetSize(pcbnew.VECTOR2I(700000, 800000))
        pad.SetPosition(pcbnew.VECTOR2I(7000000, 10000000))
        layers = pcbnew.LSET()
        layers.AddLayer(layer)
        pad.SetLayerSet(layers)
        footprint.Add(pad)
        stencil_layers[bridge.item_id(pad)] = [layer]
    assert pcbnew.SaveBoard(str(native_board), board)
    source_bytes = native_board.read_bytes()
    request = bridge.export_board(native_board, RULES, 100000)
    assert {pad['id'] for pad in request['pads']} == copper_ids
    assert not request.get('mask_apertures')

    rules = native_board.with_suffix('.json')
    rules.write_text(json.dumps(RULES))
    output = native_board.with_name('routed.kicad_pcb')
    run([str(_built_rust_engine(run)), 'route-native', str(native_board), str(output),
         '--rules', str(rules)])
    saved = pcbnew.LoadBoard(str(output))
    saved.BuildConnectivity()
    assert saved.GetConnectivity().GetUnconnectedCount(False) == 0
    saved_stencils = {bridge.item_id(p): p for p in saved.GetPads() if bridge.item_id(p) in stencil_layers}
    assert saved_stencils.keys() == stencil_layers.keys()
    for ident, pad in saved_stencils.items():
        assert list(pad.GetLayerSet().Seq()) == stencil_layers[ident]
        assert bridge.point(pad.GetSize()) == [700000, 800000]
        assert bridge.point(pad.GetPosition()) == [7000000, 10000000]
        assert pad.GetShape() == pcbnew.PAD_SHAPE_RECT
        assert pad.GetNetCode() == 0 and not pad.GetNumber()
    assert native_board.read_bytes() == source_bytes


@pytest.mark.parametrize('layers,net,number', [
    ([pcbnew.F_Paste, pcbnew.F_Mask], 0, ''),
    ([pcbnew.F_Paste], 1, ''),
    ([pcbnew.B_Paste], 0, '1'),
    ([], 0, ''),
])
def test_stencil_only_admission_keeps_unsupported_pads_out(native_board, layers, net, number):
    board = pcbnew.LoadBoard(str(native_board))
    pad = next(iter(board.GetPads()))
    pad.SetNetCode(net)
    pad.SetNumber(number)
    layer_set = pcbnew.LSET()
    for layer in layers:
        layer_set.AddLayer(layer)
    pad.SetLayerSet(layer_set)
    with pytest.raises(bridge.UnsupportedBoard, match='copper layer'):
        bridge.pad_shape(pad)


def test_route_native_end_to_end_under_guarded_cli(native_board, guarded_cli):
    run, audit_log = guarded_cli
    engine = _built_rust_engine(run)
    original = native_board.read_bytes()
    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(RULES))

    output_a = native_board.with_name('native-routed-a.kicad_pcb')
    op_result_a = native_board.with_name('native-op-a.json')
    saved_req_a = native_board.with_name('native-req-a.json')
    res_a = run([
        str(engine), 'route-native', str(native_board), str(output_a),
        '--rules', str(rules_path),
        '--operation-result', str(op_result_a),
        '--save-request', str(saved_req_a),
    ], check=False)
    assert res_a.returncode == 0, res_a.stderr

    op_a = json.loads(res_a.stdout)
    assert op_result_a.read_text() == res_a.stdout
    assert op_a['schema'] == 'kicad-route/native-operation/1'
    assert op_a['version'] == 1
    assert op_a['status'] == 'complete' and op_a['exit_code'] == 0
    assert op_a['binary']['name'] == 'kicad-route-engine'
    assert op_a['binary']['binary_sha256'] == hashlib.sha256(engine.read_bytes()).hexdigest()
    assert op_a['source']['source_sha256'] == hashlib.sha256(original).hexdigest()
    assert op_a['source']['snapshot_sha256'] == op_a['source']['source_sha256']
    assert op_a['source']['sidecar_check']['passed'] is True
    assert op_a['request']['request_sha256'] == hashlib.sha256(saved_req_a.read_bytes()).hexdigest()
    assert op_a['request']['request_json'].encode('utf-8') == saved_req_a.read_bytes()
    assert op_a['routing']['status'] == 'complete'
    assert op_a['routing']['added_track_count'] > 0
    assert op_a['staging']['cleaned_up'] is True
    assert not Path(op_a['staging']['dir']).exists()
    assert op_a['publication']['commit_point_reached'] is True
    assert op_a['publication']['published'] is True
    assert op_a['publication']['ambiguous_termination'] is False
    assert op_a['publication']['output_sha256'] == hashlib.sha256(output_a.read_bytes()).hexdigest()

    # Verify native KiCad connectivity, DRC, and copper preservation.
    assert native_board.read_bytes() == original
    board = pcbnew.LoadBoard(str(output_a))
    board.BuildConnectivity()
    assert board.GetConnectivity().GetUnconnectedCount(False) == 0
    before = bridge.native_violations(native_board, native_board.with_name('native-before-drc.json'))
    after = bridge.native_violations(output_a, native_board.with_name('native-after-drc.json'))
    assert before['unconnected_items'] and after['unconnected_items'] == []
    key = lambda violation: json.dumps(violation, sort_keys=True)
    assert not (Counter(map(key, after['violations'])) - Counter(map(key, before['violations'])))

    # A second run on identical inputs must have a distinct operation_id nonce.
    output_b = native_board.with_name('native-routed-b.kicad_pcb')
    res_b = run([
        str(engine), 'route-native', str(native_board), str(output_b),
        '--rules', str(rules_path),
    ], check=False)
    assert res_b.returncode == 0, res_b.stderr
    op_b = json.loads(res_b.stdout)
    assert op_b['operation_id'] != op_a['operation_id']
    assert op_b['request']['request_sha256'] == op_a['request']['request_sha256']
    assert op_b['publication']['output_sha256'] == op_a['publication']['output_sha256']

    assert op_a['export_backend'] == 'rust'
    assert op_a['apply_backend'] == 'rust'
    assert op_a['threads_used'] >= 1
    assert not audit_log.exists()

    # --bridge-mode python exercises tools/rust_engine_kicad.py under guarded_cli.
    output_c = native_board.with_name('native-routed-python.kicad_pcb')
    res_c = run([
        str(engine), 'route-native', str(native_board), str(output_c),
        '--rules', str(rules_path),
        '--bridge-mode', 'python',
    ], check=False)
    assert res_c.returncode == 0, res_c.stderr
    op_c = json.loads(res_c.stdout)
    assert op_c['export_backend'] == 'python'
    assert op_c['apply_backend'] == 'python'
    observed = [json.loads(line) for line in audit_log.read_text().splitlines()]
    assert sum(row.get('guard_started', False) for row in observed) >= 2
    assert sum(row.get('allowed', False) for row in observed) >= 2
    assert all(row.get('allowed', True) for row in observed)


@pytest.mark.parametrize('shape', ['islands', 'slots', 'window'])
def test_route_native_edge_loops_match_pcbnew(native_board, guarded_cli, shape):
    board = pcbnew.LoadBoard(str(native_board))
    for item in list(board.GetDrawings()):
        board.Remove(item)

    def graphic(kind, a, b, mid=None):
        def point(p):
            return pcbnew.VECTOR2I(*(round(q * 1_000_000) for q in p))
        edge = pcbnew.PCB_SHAPE(board)
        edge.SetLayer(pcbnew.Edge_Cuts)
        edge.SetShape(kind)
        edge.SetWidth(50_000)
        if mid is None:
            edge.SetStart(point(a))
            edge.SetEnd(point(b))
        else:
            edge.SetArcGeometry(point(a), point(mid), point(b))
        board.Add(edge)

    def rounded_box(x, y, w, h):
        # One-millimeter corners. Reverse alternate sides.
        d = 2 ** -0.5
        start = (x + 1, y)
        for dx, dy in ((1, -1), (1, 1), (-1, 1), (-1, -1)):
            cx = x + (w - 1 if dx > 0 else 1)
            cy = y + (h - 1 if dy > 0 else 1)
            a, b = (cx, cy + dy), (cx + dx, cy)
            if dx == dy:
                a, b = b, a
            side = (a, start) if dx == dy else (start, a)
            graphic(pcbnew.SHAPE_T_SEGMENT, *side)
            graphic(pcbnew.SHAPE_T_ARC, a, b, (cx + d * dx, cy + d * dy))
            start = b

    if shape == 'islands':
        for a, b in [((24, 6), (28, 20)), ((0, 0), (20, 20)), ((8, 22), (14, 26))]:
            graphic(pcbnew.SHAPE_T_RECT, a, b)
    elif shape == 'slots':
        for y, direction in [(0, 1), (20, -1)]:
            for x, lip in [(0, 8.5), (20, 11.5)]:
                graphic(pcbnew.SHAPE_T_SEGMENT, (x, y), (lip, y))
                graphic(pcbnew.SHAPE_T_SEGMENT, (lip, y), (lip, y + direction))
            graphic(pcbnew.SHAPE_T_ARC, (11.5, y + direction), (8.5, y + direction),
                    (10, y + direction * 2.5))
        for x in (0, 20):
            graphic(pcbnew.SHAPE_T_SEGMENT, (x, 20), (x, 0))
    else:
        rounded_box(2, 4, 5, 4)
        rounded_box(0, 0, 20, 20)

    # Half-nanometer ties in the slot polygons round before centering.
    for item in [*board.GetFootprints(), *board.GetDrawings(), *board.GetTracks()]:
        item.Move(pcbnew.VECTOR2I(140_000_000, 180_000_000))
    assert pcbnew.SaveBoard(str(native_board), board)
    _assert_protected_bridge_parity(native_board, guarded_cli)


def test_route_native_undrilled_offsets_and_linked_copper_holes(native_board, guarded_cli):
    board = pcbnew.LoadBoard(str(native_board))
    for pad in board.GetPads():
        pad.SetShape(pcbnew.PAD_SHAPE_RECT)
        pad.SetSize(pcbnew.VECTOR2I(1_600_000, 1_200_000))
        pad.SetOrientationDegrees(90)
        pad.SetOffset(pcbnew.VECTOR2I(400_000, 0))
    assert pcbnew.SaveBoard(str(native_board), board)
    # A solid copper drawing with two holes. The two horizontal links
    # each run in both directions. Neither belongs to the copper outline.
    drawing = """
    (gr_poly (pts
        (xy 18 5) (xy 17 5) (xy 16.75 2.5) (xy 15.75 2.6)
        (xy 15 4) (xy 14 4) (xy 13.5 2.7) (xy 12 3) (xy 11.5 5)
        (xy 12.5 6) (xy 13.7 6.5) (xy 14 4) (xy 15 4)
        (xy 15.5 6.1) (xy 16.6 6.2) (xy 17 5) (xy 18 5)
        (xy 17.9 7.5) (xy 10.5 7.8) (xy 10.8 1.2) (xy 17.8 1.5))
        (stroke (width 0.01) (type solid)) (fill solid) (layer "B.Cu")
        (uuid "77000000-0000-4000-8000-000000000001"))
    (gr_rect (start 14 15) (end 12 13) (stroke (width 0.15) (type solid))
        (fill solid) (layer "B.Mask") (uuid "77000000-0000-4000-8000-000000000002"))
    """
    native_board.write_text(native_board.read_text().rstrip()[:-1] + drawing + ')\n')
    request = _assert_protected_bridge_parity(native_board, guarded_cli)
    assert len(request['graphics'][0]['shape']['holes']) == 2
    assert request['mask_apertures'][0]['shape']['outer'][0] == [12_000_000, 13_000_000]
    assert len(request['pads']) == 2
    for pad in request['pads']:
        assert 'drill' not in pad
        assert pad['at'][1] == 10_000_000
        assert pad['shape']['center_2x'] == [2 * pad['at'][0], 19_200_000]


@pytest.mark.parametrize(('version', 'zero_floor'), [
    (20240201, 1_400_000),
    (20240202, None),
    (20241229, None),
])
def test_route_native_local_clearance_inheritance(tmp_path, guarded_cli, version, zero_floor):
    # Saving the input through pcbnew first would erase the pre-9 zero.
    path = tmp_path / 'local.kicad_pcb'
    pads = []
    for i, (parent, child) in enumerate([(1.4, 0), (1.4, -0.1), (-0.1, -0.1)]):
        pads.append(f"""
        (footprint "P" (layer "F.Cu") (uuid "{uuid.uuid4()}")
            (at {5 + i * 10} 10) (clearance {parent})
            (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu")
                (net 1 "S") (clearance {child}) (uuid "{uuid.uuid4()}")))""")
    box = ['0 0', '30 0', '30 20', '0 20', '0 0']
    edges = ''.join(f"""
        (gr_line (start {a}) (end {b}) (stroke (width 0.05) (type solid))
            (layer "Edge.Cuts") (uuid "{uuid.uuid4()}"))""" for a, b in zip(box, box[1:]))
    path.write_text(f"""(kicad_pcb (version {version}) (generator "pcbnew")
        (general (thickness 1.6))
        (layers (0 "F.Cu" signal) (31 "B.Cu" signal) (44 "Edge.Cuts" user))
        (net 0 "") (net 1 "S") {''.join(pads)} {edges})""")
    request = _assert_protected_bridge_parity(path, guarded_cli)
    assert {p['at'][0]: p.get('local_clearance_nm') for p in request['pads']} == {
        5_000_000: zero_floor, 15_000_000: 1_400_000, 25_000_000: None,
    }

    def settings(pcb):
        board = pcbnew.LoadBoard(str(pcb))
        return {p.m_Uuid.AsString(): (fp.GetLocalClearance(), p.GetLocalClearance())
                for fp in board.GetFootprints() for p in fp.Pads()}

    original = settings(path)
    for mode in ('auto', 'python'):
        assert settings(tmp_path / f'{mode}.kicad_pcb') == original


def _assert_protected_bridge_parity(native_board, guarded_cli):
    source = native_board.read_bytes()
    rules = native_board.with_name('rules.json')
    rules.write_text(json.dumps(RULES))
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    requests = []
    for mode, backend in [('auto', 'rust'), ('python', 'python')]:
        output = native_board.with_name(f'{mode}.kicad_pcb')
        # With explicit protection both bridges serialize the typed request.
        result = run([str(engine), 'route-native', str(native_board), str(output),
                      '--rules', str(rules), '--bridge-mode', mode, '--threads', '1',
                      '--protect', 'existing'])
        op = json.loads(result.stdout)
        assert op['status'] == 'complete' and op['publication']['published']
        assert op['export_backend'] == backend
        requests.append(op['request']['request_json'])
        report = bridge.native_violations(output, output.with_suffix('.json'))
        assert not report['unconnected_items']
        assert not [v for v in report['violations'] if v['severity'] == 'error']
    assert requests[0] == requests[1]
    assert native_board.read_bytes() == source
    return json.loads(requests[0])


@pytest.mark.parametrize('mode', ['unsupported_pro', 'unsupported_dru', 'dangling_pro', 'symlinked_board_with_bad_dru'])
def test_route_native_rejects_bad_and_dangling_sidecars_before_python(
        native_board, guarded_cli, tmp_path, mode):
    run, audit_log = guarded_cli
    engine = _built_rust_engine(run)
    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(RULES))

    source = native_board
    if mode == 'unsupported_pro':
        native_board.with_suffix('.kicad_pro').write_text('{"meta":{"version":99}}')
    elif mode == 'unsupported_dru':
        native_board.with_suffix('.kicad_dru').write_text('(version 99)')
    elif mode == 'dangling_pro':
        native_board.with_suffix('.kicad_pro').symlink_to(tmp_path / 'absent.kicad_pro')
    else:
        native_board.with_suffix('.kicad_dru').write_text('(version 99)')
        clean_dir = tmp_path / 'clean-dir'
        clean_dir.mkdir()
        source = clean_dir / 'alias.kicad_pcb'
        source.symlink_to(native_board)

    output = tmp_path / 'rejected-sidecar.kicad_pcb'
    res = run([
        str(engine), 'route-native', str(source), str(output),
        '--rules', str(rules_path),
    ], check=False)
    assert res.returncode == 2
    op = json.loads(res.stdout)
    if mode == 'dangling_pro':
        assert op['status'] == 'invalid'
        assert op['source']['sidecar_check']['passed'] is False
    else:
        assert op['status'] == 'unsupported'
    assert op['staging']['dir'] is None
    assert not output.exists()
    assert not audit_log.exists() or audit_log.read_text() == ''


@pytest.mark.parametrize("renamed", [False, True])
def test_route_native_accepts_valid_sidecars_and_multilayer_vias_end_to_end(
        native_board, guarded_cli, tmp_path, renamed):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.LoadBoard(str(native_board))
    board.SetCopperLayerCount(4)
    aliases = {pcbnew.F_Cu: 'top_copper', pcbnew.In1_Cu: 'pwr_plane',
               pcbnew.B_Cu: 'bottom_copper', pcbnew.F_Mask: 'front_mask'} if renamed else {}
    for layer, name in aliases.items():
        assert board.SetLayerName(layer, name)
    fps = list(board.GetFootprints())
    b_lset = pcbnew.LSET()
    b_lset.AddLayer(pcbnew.B_Cu)
    next(iter(fps[1].Pads())).SetLayerSet(b_lset)
    assert pcbnew.SaveBoard(str(native_board), board)
    native_board.with_suffix('.kicad_pro').write_text(json.dumps({
        'meta': {'version': 3},
        'board': {'design_settings': {'rules': {
            'min_track_width': 0.2,
            'min_clearance': 0.2,
            'min_via_diameter': 0.5,
            'min_through_hole_diameter': 0.3,
            'min_via_annular_width': 0.1,
            'min_hole_to_hole': 0.25,
        }}},
        'net_settings': {'classes': [{
            'name': 'Default',
            'track_width': 0.25,
            'clearance': 0.25,
            'via_diameter': 0.6,
            'via_drill': 0.3,
        }]},
    }))
    native_board.with_suffix('.kicad_dru').write_text(
        '(version 1)\n(rule "sig_width" (condition "A.NetName == \'SIGNAL\'") (constraint track_width (min 0.25mm)))'
    )
    output = tmp_path / 'routed-4l.kicad_pcb'
    request = tmp_path / 'request.json'
    res = run([str(engine), 'route-native', str(native_board), str(output),
               '--save-request', str(request)], check=False)
    assert res.returncode == 0, res.stderr
    op = json.loads(res.stdout)
    assert op['status'] == 'complete'
    assert op['routing']['added_via_count'] >= 1
    wire = json.loads(request.read_text())
    assert wire['layers'] == ['F.Cu', 'In1.Cu', 'In2.Cu', 'B.Cu']
    assert wire['board_design_settings'].get('layer_aliases', {}) == {
        pcbnew.LayerName(layer): name for layer, name in aliases.items()}
    routed = pcbnew.LoadBoard(str(output))
    assert all(routed.GetLayerName(layer) == name for layer, name in aliases.items())
    assert {track.TopLayer() for track in routed.GetTracks()
            if isinstance(track, pcbnew.PCB_VIA)} == {pcbnew.F_Cu}
    roundtrip = bridge.export_board(output)
    assert {(via['start_layer'], via['end_layer'])
            for via in roundtrip['vias']} == {('F.Cu', 'B.Cu')}
    assert {layer for pad in roundtrip['pads'] for layer in pad['layers']} == {'F.Cu', 'B.Cu'}


@pytest.mark.parametrize('project', [
    {},
    {'meta': {}, 'board': {'design_settings': {
        'rules': {'min_track_width': 0.35},
        'rule_severities': {'lib_footprint_issues': 'ignore'}}}},
])
def test_route_native_sparse_project_uses_kicad_rules(native_board, guarded_cli, project):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    sidecar = native_board.with_suffix('.kicad_pro')
    original = json.dumps(project).encode()
    sidecar.write_bytes(original)
    # The fixture saved this board before the sidecar existed. KiCad caches project
    # settings for open boards, so read the on-disk input in a fresh process.
    probe = run(['/usr/bin/python3', '-c', '''
import json, pcbnew, sys
board = pcbnew.LoadBoard(sys.argv[1])
settings = board.GetDesignSettings()
cls = settings.m_NetSettings.GetDefaultNetclass()
print(json.dumps([max(cls.GetTrackWidth(), settings.m_TrackMinWidth), cls.GetClearance(),
                  cls.GetViaDiameter(), cls.GetViaDrill()]))
''', str(native_board)])
    width, clearance, diameter, drill = json.loads(probe.stdout)
    assert width == (350000 if project else 200000)
    assert (clearance, diameter, drill) == (200000, 600000, 300000)

    output = native_board.with_name('sparse-routed.kicad_pcb')
    result = run([str(engine), 'route-native', str(native_board), str(output)], check=False)
    op = json.loads(result.stdout)
    assert op['status'] == 'complete', op.get('reason')
    assert op['request']['project_sha256'] == hashlib.sha256(original).hexdigest()
    assert sidecar.read_bytes() == original
    saved = pcbnew.LoadBoard(str(output))
    saved.BuildConnectivity()
    assert saved.GetConnectivity().GetUnconnectedCount(False) == 0
    tracks = [track for track in saved.GetTracks() if track.GetNetname() == 'SIGNAL']
    assert tracks
    assert {track.GetWidth() for track in tracks if not isinstance(track, pcbnew.PCB_VIA)} == {width}


@pytest.mark.parametrize(('project', 'reason'), [
    ({'meta': None}, 'meta must be an object'),
    ({'meta': {'version': True}}, 'meta.version must be an unsigned integer'),
    ({'net_settings': {'classes': {}}}, 'classes must be an array'),
    ({'board': {'design_settings': {'rules': {'min_track_width': '0.35'}}}}, 'min_track_width'),
    ({'net_settings': {'classes': [{'name': 'Default', 'track_width': 0.3, 'clearance': 0.2}]}},
     'resolved native Default netclass'),
])
def test_route_native_rejects_invalid_or_unresolved_sparse_project(
        native_board, guarded_cli, project, reason):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    native_board.with_suffix('.kicad_pro').write_text(json.dumps(project))
    output = native_board.with_name('unpublished.kicad_pcb')
    result = run([str(engine), 'route-native', str(native_board), str(output)], check=False)
    op = json.loads(result.stdout)
    assert result.returncode != 0 and reason in op['reason'], op
    assert not output.exists()


@pytest.mark.parametrize("case", [
    "matched", "matched_project_only", "matched_rule_link", "bare", "different_rules", "different_project", "missing_rules",
    "missing_project", "extra_rules", "dangling_rules",
])
def test_route_native_checks_destination_rule_files(tmp_path, guarded_cli, case):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    source = tmp_path / "source" / "route_demo.kicad_pcb"
    shutil.copytree(ROOT / "fixtures/route_demo", source.parent)
    output = tmp_path / "final.kicad_pcb"
    project = output.with_suffix(".kicad_pro")
    rules = output.with_suffix(".kicad_dru")
    source_project = source.with_suffix(".kicad_pro")
    source_rules = source.with_suffix(".kicad_dru")
    if case not in ("bare", "missing_project"):
        shutil.copyfile(source_project, project)
    if case not in ("bare", "missing_rules", "dangling_rules"):
        shutil.copyfile(source_rules, rules)
    if case == "matched_project_only":
        rules.unlink()
        source_rules.unlink()
    elif case == "matched_rule_link":
        rules.unlink()
        rules.symlink_to(source_rules)
    elif case == "different_rules":
        rules.write_text('(version 1)\n(rule "Wide" (constraint track_width (min 0.9mm)))')
    elif case == "different_project":
        settings = json.loads(project.read_bytes())
        settings["board"]["design_settings"]["rules"]["min_track_width"] = 0.9
        project.write_text(json.dumps(settings))
    elif case == "extra_rules":
        source_rules.unlink()
    elif case == "dangling_rules":
        rules.symlink_to(tmp_path / "absent-rules")
    companions = {path: path.read_bytes() for path in (source, source_project, source_rules,
                                                        project, rules) if path.is_file()}

    result = run([str(engine), "route-native", str(source), str(output), "--project",
                  str(source_project)], check=False)
    op = json.loads(result.stdout)
    assert all(path.read_bytes() == content for path, content in companions.items())
    if case in ("matched", "matched_project_only", "matched_rule_link", "bare", "missing_rules", "missing_project"):
        assert result.returncode == 0 and op["status"] == "complete", op
        assert op["routing"]["added_track_count"] > 0 and output.is_file()
        assert project.read_bytes() == source_project.read_bytes()
        assert rules.exists() == source_rules.exists()
        if source_rules.exists():
            assert rules.read_bytes() == source_rules.read_bytes()
        report = run_native_drc(output, refill_zones=True)
        assert not report.unconnected_items
        assert all(item["type"] != "track_width" for item in report.violations)
    else:
        assert result.returncode == 8 and op["status"] == "publication_refused", op
        assert "destination companion" in op["reason"]
        assert not op["publication"]["published"] and not output.exists()
        assert op["staging"]["dir"] is None
        if case == "dangling_rules":
            assert rules.is_symlink()


@pytest.mark.parametrize("flag", ["--operation-result", "--save-request"])
def test_route_native_cannot_publish_json_as_destination_rules(native_board, guarded_cli, tmp_path, flag):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    alias = tmp_path / "output-alias"
    alias.symlink_to(tmp_path, target_is_directory=True)
    output = tmp_path / "final.kicad_pcb"
    companion = alias / "final.kicad_dru"
    result = run([str(engine), "route-native", str(native_board), str(output), flag, str(companion)],
                 check=False)
    op = json.loads(result.stdout)
    assert result.returncode == 8 and op["status"] == "usage_refused", op
    assert "project and custom-rule files" in op["reason"]
    assert not output.exists() and not companion.exists()


def test_route_native_accepts_explicit_matching_project_flag(
        native_board, guarded_cli, tmp_path):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.LoadBoard(str(native_board))
    board.SetCopperLayerCount(4)
    fps = list(board.GetFootprints())
    b_lset = pcbnew.LSET()
    b_lset.AddLayer(pcbnew.B_Cu)
    next(iter(fps[1].Pads())).SetLayerSet(b_lset)
    assert pcbnew.SaveBoard(str(native_board), board)
    proj_path = native_board.with_suffix('.kicad_pro')
    proj_path.write_text(json.dumps({
        'meta': {'version': 3},
        'board': {'design_settings': {'rules': {
            'min_track_width': 0.2,
            'min_clearance': 0.2,
            'min_via_diameter': 0.5,
            'min_through_hole_diameter': 0.3,
            'min_via_annular_width': 0.1,
            'min_hole_to_hole': 0.25,
        }}},
        'net_settings': {'classes': [{
            'name': 'Default',
            'track_width': 0.35,
            'clearance': 0.3,
            'via_diameter': 0.7,
            'via_drill': 0.35,
        }]},
    }))
    output = tmp_path / 'routed-explicit-project.kicad_pcb'
    res = run([
        str(engine), 'route-native', str(native_board), str(output),
        '--project', str(proj_path),
    ], check=False)
    assert res.returncode == 0, res.stderr
    op = json.loads(res.stdout)
    assert op['status'] == 'complete'
    assert op['request']['project_path'] == str(proj_path)
    assert op['routing']['added_via_count'] >= 1
    routed = pcbnew.LoadBoard(str(output))
    routed_tracks = [t for t in routed.GetTracks() if type(t) is pcbnew.PCB_TRACK and t.GetNetname() == 'SIGNAL']
    assert routed_tracks and all(int(t.GetWidth()) >= 350000 for t in routed_tracks)


def test_route_native_embedded_default_netclass_fallback_and_dru_whitespace(
        native_board, guarded_cli, tmp_path):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    bridge._check_dru_framing(b'(  version\t1  )\n')
    board = pcbnew.LoadBoard(str(native_board))
    ds = board.GetDesignSettings()
    ds.m_MinClearance = 0
    ds.m_NetSettings.GetDefaultNetclass().SetClearance(200000)
    ds.m_NetSettings.GetDefaultNetclass().SetTrackWidth(200000)
    # Place a net-0 obstacle slightly off the y=10M line (gap 0.10mm < 0.20mm Default clearance).
    obs = pcbnew.PCB_TRACK(board)
    obs.SetLayer(pcbnew.F_Cu)
    obs.SetNetCode(0)
    obs.SetStart(pcbnew.VECTOR2I(9000000, 10300000))
    obs.SetEnd(pcbnew.VECTOR2I(11000000, 10300000))
    obs.SetWidth(200000)
    obs.SetLocked(True)
    board.Add(obs)
    assert pcbnew.SaveBoard(str(native_board), board)
    assert not native_board.with_suffix('.kicad_pro').exists()
    output = tmp_path / 'routed-embedded-default.kicad_pcb'
    res = run([str(engine), 'route-native', str(native_board), str(output)], check=False)
    assert res.returncode == 0, res.stderr
    before = bridge.native_violations(native_board, tmp_path / 'before-drc.json')
    after = run_native_drc(output, sidecar_source=native_board).raw
    assert after['unconnected_items'] == []
    key = lambda v: json.dumps(v, sort_keys=True)
    assert not (Counter(map(key, after['violations'])) - Counter(map(key, before['violations'])))


@pytest.mark.parametrize('mode', ['chained_pro', 'chained_dru', 'chained_parent_dir_pro'])
def test_route_native_rejects_chained_symlink_sidecars_before_python(
        native_board, guarded_cli, tmp_path, mode):
    run, audit_log = guarded_cli
    engine = _built_rust_engine(run)
    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(RULES))

    d1 = tmp_path / 'd1'
    d2 = tmp_path / 'd2'
    d3 = tmp_path / 'd3'
    for d in (d1, d2, d3):
        d.mkdir()
    real = d3 / 'real.kicad_pcb'
    real.write_bytes(native_board.read_bytes())

    mid = d2 / 'mid.kicad_pcb'
    mid.symlink_to(Path('..') / 'd3' / 'real.kicad_pcb')

    if mode == 'chained_pro':
        (d2 / 'mid.kicad_pro').write_text('{}')
        top = d1 / 'top.kicad_pcb'
        top.symlink_to(Path('..') / 'd2' / 'mid.kicad_pcb')
    elif mode == 'chained_dru':
        (d2 / 'mid.kicad_dru').write_text('(version 1)')
        top = d1 / 'top.kicad_pcb'
        top.symlink_to(Path('..') / 'd2' / 'mid.kicad_pcb')
    else:
        link_d2 = d1 / 'link_d2'
        link_d2.symlink_to(Path('..') / 'd2')
        (d2 / 'mid.kicad_pro').write_text('{}')
        top = d1 / 'top.kicad_pcb'
        top.symlink_to(Path('link_d2') / 'mid.kicad_pcb')

    output = tmp_path / 'rejected-chained.kicad_pcb'
    res = run([
        str(engine), 'route-native', str(top), str(output),
        '--rules', str(rules_path),
    ], check=False)
    assert res.returncode == 2
    op = json.loads(res.stdout)
    assert op['status'] == 'unsupported'
    assert op['source']['sidecar_check']['passed'] is False
    assert op['staging']['dir'] is None
    assert not output.exists()
    assert not audit_log.exists() or audit_log.read_text() == ''


def test_native_adapter_rejects_chained_symlink_sidecars(
        native_board, expected_request, tmp_path, monkeypatch):
    d1 = tmp_path / 'd1'
    d2 = tmp_path / 'd2'
    d3 = tmp_path / 'd3'
    for d in (d1, d2, d3):
        d.mkdir()
    real = d3 / 'real.kicad_pcb'
    real.write_bytes(native_board.read_bytes())
    mid = d2 / 'mid.kicad_pcb'
    mid.symlink_to(Path('..') / 'd3' / 'real.kicad_pcb')
    top = d1 / 'top.kicad_pcb'
    top.symlink_to(Path('..') / 'd2' / 'mid.kicad_pcb')

    # Clean 2-hop symlink chain succeeds on export_board
    exported = bridge.export_board(top, RULES, 100000)
    assert exported['source_id'] == hashlib.sha256(real.read_bytes()).hexdigest()

    # Intermediate .kicad_pro and .kicad_dru sidecars rejected in both export_board and apply_plan
    plan = {
        'version': 3,
        'status': 'complete',
        'request_sha256': hashlib.sha256(expected_request.read_bytes()).hexdigest(),
        'source_id': hashlib.sha256(real.read_bytes()).hexdigest(),
        'added_tracks': connection_tracks(),
        'removed_track_ids': [],
        'expanded_states': 0,
        'work_used': 0,
    }
    for suffix, content in (('.kicad_pro', '{}'), ('.kicad_dru', '(version 1)')):
        sidecar = d2 / f'mid{suffix}'
        sidecar.write_text(content)
        with pytest.raises(bridge.UnsupportedBoard, match='project/custom-rule'):
            bridge.export_board(top, RULES, 100000)
        with pytest.raises(bridge.UnsupportedBoard, match='project/custom-rule'):
            bridge.apply_plan(
                top,
                plan,
                tmp_path / f'out{suffix}.kicad_pcb',
                expected_request=expected_request.read_bytes(),
            )
        sidecar.unlink()

    # Post-read sidecar creation caught by source_snapshot re-check
    orig_read_bounded = bridge.read_bounded

    def add_sidecar_during_read(path):
        data = orig_read_bounded(path)
        if path == top:
            (d2 / 'mid.kicad_pro').write_text('{}')
        return data

    monkeypatch.setattr(bridge, 'read_bounded', add_sidecar_during_read)
    with pytest.raises(bridge.UnsupportedBoard, match='project/custom-rule'):
        with bridge.source_snapshot(top):
            pass


def test_route_native_pins_snapshot_under_source_mutation(native_board, guarded_cli, tmp_path):
    run, audit_log = guarded_cli
    engine = _built_rust_engine(run)
    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(RULES))
    t0_expected = bridge.export_board(native_board, RULES, 100000)

    changed = pcbnew.LoadBoard(str(native_board))
    for footprint in changed.GetFootprints():
        if footprint.GetReference() == 'J2':
            footprint.SetPosition(pcbnew.VECTOR2I(17000000, 12000000))
    mutated_tmp = tmp_path / 'mutated.kicad_pcb'
    assert pcbnew.SaveBoard(str(mutated_tmp), changed)
    mutated_bytes = mutated_tmp.read_bytes()

    wrapper = tmp_path / 'mutating_bridge.py'
    wrapper.write_text(f'''import pathlib, runpy, sys
real_bridge = {str(ROOT / 'tools/rust_engine_kicad.py')!r}
source_path = pathlib.Path({str(native_board)!r})
mutated = pathlib.Path({str(mutated_tmp)!r}).read_bytes()
sys.argv[0] = real_bridge
try:
    runpy.run_path(real_bridge, run_name='__main__')
finally:
    if sys.argv[1] == 'export':
        source_path.write_bytes(mutated)
''')
    output = tmp_path / 'snapshot-pinned.kicad_pcb'
    res = run([
        str(engine), 'route-native', str(native_board), str(output),
        '--rules', str(rules_path), '--native-bridge', str(wrapper),
    ], check=False)
    assert res.returncode == 0, res.stderr
    assert native_board.read_bytes() == mutated_bytes
    assert bridge.export_board(output, RULES, 100000)['pads'] == t0_expected['pads']
    observed = [json.loads(line) for line in audit_log.read_text().splitlines()]
    assert all(row.get('allowed', True) for row in observed)


def test_route_native_preserves_existing_destination_and_concurrent_writer(
        native_board, guarded_cli, tmp_path):
    run, audit_log = guarded_cli
    engine = _built_rust_engine(run)
    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(RULES))

    # 1) Pre-existing destination refused before Python
    existing = tmp_path / 'existing.kicad_pcb'
    existing.write_bytes(b'incumbent board')
    res_ex = run([
        str(engine), 'route-native', str(native_board), str(existing),
        '--rules', str(rules_path),
    ], check=False)
    assert res_ex.returncode == 8
    assert existing.read_bytes() == b'incumbent board'
    assert json.loads(res_ex.stdout)['status'] == 'destination_exists'
    assert not audit_log.exists() or audit_log.read_text() == ''

    # 2) Concurrent writer creates destination during apply before hard_link
    raced = tmp_path / 'raced.kicad_pcb'
    wrapper = tmp_path / 'race_bridge.py'
    wrapper.write_text(f'''import pathlib, runpy, sys
real_bridge = {str(ROOT / 'tools/rust_engine_kicad.py')!r}
dest = pathlib.Path({str(raced)!r})
sys.argv[0] = real_bridge
try:
    runpy.run_path(real_bridge, run_name='__main__')
except SystemExit as exc:
    if exc.code not in (None, 0):
        raise
if sys.argv[1] == 'apply':
    dest.write_bytes(b'concurrent writer board')
''')
    res_race = run([
        str(engine), 'route-native', str(native_board), str(raced),
        '--rules', str(rules_path), '--native-bridge', str(wrapper),
    ], check=False)
    assert res_race.returncode == 8
    assert raced.read_bytes() == b'concurrent writer board'
    op_race = json.loads(res_race.stdout)
    assert op_race['status'] == 'destination_exists'
    assert op_race['publication']['published'] is False
    assert op_race['staging']['cleaned_up'] is True
    assert not list(tmp_path.glob('.kicad-route-pub-*'))


@pytest.mark.parametrize('kind,expected_exit,expected_status', [
    ('max_expansions', 4, 'budget_exhausted'),
    ('max_work', 5, 'work_exhausted'),
])
def test_route_native_budget_exhaustion_and_residue_immunity(
        native_board, guarded_cli, tmp_path, kind, expected_exit, expected_status):
    run, audit_log = guarded_cli
    engine = _built_rust_engine(run)
    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(RULES))

    out = tmp_path / f'{kind}.kicad_pcb'
    cmd = [
        str(engine), 'route-native', str(native_board), str(out),
        '--rules', str(rules_path),
    ]
    if kind == 'max_expansions':
        cmd.extend(['--max-expansions', '1', '--threads', '1'])
    else:
        limits_path = native_board.with_name('limits-zero.json')
        limits_path.write_text(json.dumps({'max_work': 0}))
        cmd.extend(['--limits', str(limits_path)])

    res = run(cmd, check=False)
    assert res.returncode == expected_exit, res.stderr
    op = json.loads(res.stdout)
    assert op['status'] == expected_status
    assert op['publication']['published'] is False
    assert op['staging']['cleaned_up'] is True
    assert not out.exists()

    # F-M5-N4 residue immunity: foreign PID-named temp files never block route-native
    clean_out = tmp_path / 'residue-clean.kicad_pcb'
    for pid_guess in (os.getpid(), os.getpid() + 1):
        (tmp_path / f'.{clean_out.name}.{pid_guess}.tmp').write_bytes(b'foreign')
    res_ok = run([
        str(engine), 'route-native', str(native_board), str(clean_out),
        '--rules', str(rules_path),
    ], check=False)
    assert res_ok.returncode == 0, res_ok.stderr
    assert clean_out.exists()
    if audit_log.exists():
        observed = [json.loads(line) for line in audit_log.read_text().splitlines()]
        assert all(row.get('allowed', True) for row in observed)


def _add_rect_outline(poly_set, x0, y0, x1, y1):
    poly_set.NewOutline()
    for x, y in ((x0, y0), (x1, y0), (x1, y1), (x0, y1)):
        poly_set.Append(x, y)


def test_legacy_keepouts_without_timestamps_keep_distinct_repeatable_ids(native_board):
    board = pcbnew.LoadBoard(str(native_board))
    native_ids = []
    for x in (6_000_000, 6_000_000, 12_000_000):
        area = pcbnew.ZONE(board)
        area.SetLayer(pcbnew.F_Cu)
        area.SetIsRuleArea(True)
        area.SetDoNotAllowVias(True)
        native_ids.append(bridge.item_id(area))
        _add_rect_outline(area.Outline(), x, 8_000_000, x + 1_000_000, 10_000_000)
        board.Add(area)
    assert pcbnew.SaveBoard(str(native_board), board)
    source = native_board.read_text()
    for native_id in native_ids:
        assert source.count(native_id) == 1
        source = source.replace(native_id, '00000000-0000-0000-0000-000000000000')
    native_board.write_text(source)
    original = native_board.read_bytes()
    areas = bridge.export_board(native_board, RULES)['rule_areas']
    assert len(areas) == len({area['id'] for area in areas}) == 3
    assert all(area['no_vias'] and area['layers'] == ['F.Cu'] for area in areas)
    assert areas == bridge.export_board(native_board, RULES)['rule_areas']
    assert native_board.read_bytes() == original


def test_m3_3_native_board_rule_areas_export_and_unsupported_controls(
        native_board, guarded_cli, tmp_path):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.LoadBoard(str(native_board))
    ra = pcbnew.ZONE(board)
    ra.SetLayer(pcbnew.F_Cu)
    ra.SetIsRuleArea(True)
    ra.SetZoneName('keepout_1')
    ra.SetDoNotAllowTracks(True)
    ra.SetDoNotAllowVias(False)
    ra.SetDoNotAllowPads(True)
    ra.SetDoNotAllowFootprints(True)
    ra.SetDoNotAllowZoneFills(True)
    _add_rect_outline(ra.Outline(), 6000000, 8000000, 14000000, 12000000)
    board.Add(ra)
    assert pcbnew.SaveBoard(str(native_board), board)
    source_bytes = native_board.read_bytes()

    exported = bridge.export_board(native_board, RULES, 100000)
    assert len(exported['rule_areas']) == 1
    era = exported['rule_areas'][0]
    assert era['name'] == 'keepout_1'
    assert era['no_tracks'] is True and era['no_vias'] is False
    assert era['no_pads'] is True and era['no_footprints'] is True
    assert era['no_zone_fills'] is True

    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(RULES))
    out_board = tmp_path / 'routed-ko.kicad_pcb'
    res = run([str(engine), 'route-native', str(native_board), str(out_board),
               '--rules', str(rules_path)], check=False)
    assert res.returncode == 0, res.stderr
    assert native_board.read_bytes() == source_bytes

    # Negative control: curved arc in rule-area outline -> UnsupportedBoard
    import re
    arc_path = tmp_path / 'arc_ra.kicad_pcb'
    arc_text = native_board.read_text()
    arc_text2 = re.sub(
        r'\(xy 6 8\)\s*\(xy 14 8\)',
        '(arc (start 6 8) (mid 10 7) (end 14 8))',
        arc_text,
    )
    assert arc_text2 != arc_text
    arc_path.write_text(arc_text2)
    assert next(iter(pcbnew.LoadBoard(str(arc_path)).Zones())).Outline().Outline(0).ArcCount() > 0
    with pytest.raises(bridge.UnsupportedBoard):
        bridge.export_board(arc_path, RULES, 100000)


def test_m3_3_native_copper_zone_export_and_unsupported_controls(tmp_path, monkeypatch):
    board = pcbnew.BOARD()
    board.Add(pcbnew.NETINFO_ITEM(board, 'GND', 1))
    for a, b in zip([(0, 0), (20000000, 0), (20000000, 20000000), (0, 20000000)],
                    [(20000000, 0), (20000000, 20000000), (0, 20000000), (0, 0)]):
        edge = pcbnew.PCB_SHAPE(board)
        edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
        edge.SetLayer(pcbnew.Edge_Cuts)
        edge.SetStart(pcbnew.VECTOR2I(*a))
        edge.SetEnd(pcbnew.VECTOR2I(*b))
        edge.SetWidth(50000)
        board.Add(edge)
    z = pcbnew.ZONE(board)
    z.SetLayer(pcbnew.F_Cu)
    z.SetNetCode(1)
    z.SetIsRuleArea(False)
    _add_rect_outline(z.Outline(), 2000000, 2000000, 18000000, 18000000)
    board.Add(z)
    bpath = tmp_path / 'zone_board.kicad_pcb'
    assert pcbnew.SaveBoard(str(bpath), board)
    pro_path = tmp_path / 'zone_board.kicad_pro'
    pro_path.write_text(json.dumps({
        'meta': {'version': 3},
        'board': {'design_settings': {'rules': {'min_resolved_spokes': 3}}},
    }))
    source_bytes = bpath.read_bytes()

    exported = bridge.export_board(bpath, RULES, 100000)
    assert bpath.read_bytes() == source_bytes
    assert len(exported['zones']) == 1
    assert exported['zones'][0]['filled'] is True
    assert exported['zones'][0]['layer_fills']
    assert json.loads(exported['project_rules'])['board']['design_settings']['rules']['min_resolved_spokes'] == 3

    # Hatched copper zone fails closed
    z.SetFillMode(pcbnew.ZONE_FILL_MODE_HATCH_PATTERN)
    hatched_path = tmp_path / 'hatched.kicad_pcb'
    assert pcbnew.SaveBoard(str(hatched_path), board)
    with pytest.raises(bridge.UnsupportedBoard):
        bridge.export_board(hatched_path, RULES, 100000)

    # Teardrop zone fails closed
    z.SetFillMode(pcbnew.ZONE_FILL_MODE_POLYGONS)
    td_path = tmp_path / 'teardrop.kicad_pcb'
    assert pcbnew.SaveBoard(str(td_path), board)
    monkeypatch.setattr(pcbnew.ZONE, 'IsTeardropArea', lambda self: True)
    with pytest.raises(bridge.UnsupportedBoard):
        bridge.export_board(td_path, RULES, 100000)


def test_m3_3_native_route_and_pour_integrity_checks(guarded_cli, tmp_path):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.BOARD()
    for code, name in ((1, 'SIGNAL'), (2, 'GND')):
        board.Add(pcbnew.NETINFO_ITEM(board, name, code))
    for a, b in zip([(0, 0), (24000000, 0), (24000000, 20000000), (0, 20000000)],
                    [(24000000, 0), (24000000, 20000000), (0, 20000000), (0, 0)]):
        edge = pcbnew.PCB_SHAPE(board)
        edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
        edge.SetLayer(pcbnew.Edge_Cuts)
        edge.SetStart(pcbnew.VECTOR2I(*a))
        edge.SetEnd(pcbnew.VECTOR2I(*b))
        edge.SetWidth(50000)
        board.Add(edge)
    for idx, (x, y, net) in enumerate((
        (3000000, 16000000, 1), (21000000, 16000000, 1),
        (10000000, 6000000, 2), (14000000, 6000000, 2),
    ), 1):
        fp = pcbnew.FOOTPRINT(board)
        fp.SetReference(f'J{idx}')
        fp.SetPosition(pcbnew.VECTOR2I(x, y))
        board.Add(fp)
        p = pcbnew.PAD(fp)
        p.SetNumber('1')
        p.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        p.SetShape(pcbnew.PAD_SHAPE_RECT)
        p.SetSize(pcbnew.VECTOR2I(1500000, 1500000))
        p.SetPosition(pcbnew.VECTOR2I(x, y))
        ls = pcbnew.LSET()
        ls.AddLayer(pcbnew.F_Cu)
        p.SetLayerSet(ls)
        p.SetNetCode(net)
        fp.Add(p)
    z = pcbnew.ZONE(board)
    z.SetLayer(pcbnew.F_Cu)
    z.SetNetCode(2)
    z.SetIsRuleArea(False)
    _add_rect_outline(z.Outline(), 7000000, 2000000, 17000000, 18000000)
    board.Add(z)
    src = tmp_path / 'pour_board.kicad_pcb'
    assert pcbnew.SaveBoard(str(src), board)
    src_bytes = src.read_bytes()
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(RULES))

    out = tmp_path / 'pour_routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(src), str(out),
               '--rules', str(rules_path), '--pour-area-loss', '25.0'], check=False)
    assert res.returncode == 0, res.stderr
    assert src.read_bytes() == src_bytes
    op = json.loads(res.stdout)
    assert op['status'] == 'complete'
    assert any(
        p['phase'] == 'native_apply_validate' and p['status'] == 'ok'
        for p in op['phases']
    )
    assert out.exists()

    # Negative controls on _compare_pour_facts failure taxonomy using real extracted facts
    import copy
    fb = pcbnew.LoadBoard(str(out))
    pcbnew.ZONE_FILLER(fb).Fill(fb.Zones())
    filled_out = tmp_path / 'pour_filled.kicad_pcb'
    assert pcbnew.SaveBoard(str(filled_out), fb)
    real_facts = bridge._extract_pour_facts(filled_out)
    assert real_facts['layers'] and real_facts['pads']
    ref = {
        'min_resolved_spokes': real_facts['min_resolved_spokes'],
        'layers': copy.deepcopy(real_facts['layers']),
        'pads': copy.deepcopy(real_facts['pads']),
    }
    ok0, fails0 = bridge._compare_pour_facts(ref, ref, area_loss_pct=10.0, min_spokes=2)
    assert ok0 is True and fails0 == []
    pad_key = next(iter(ref['pads']))
    layer_key = next(iter(ref['layers']))
    for kind, mutate in [
        ('isolated_island', lambda c: c['pads'][pad_key].update({'in_main': False})),
        ('spokes_below_minimum', lambda c: c['pads'][pad_key].update({'spokes': 1, 'track_spokes': 0})),
        ('lost_fill_contact', lambda c: c['pads'][pad_key].update({'touches_fill': False})),
        ('lost_pad_reach', lambda c: c['pads'].pop(pad_key)),
        ('area_loss', lambda c: c['layers'][layer_key].update({'area_twice_nm2': 2_000_000_000_000})),
    ]:
        cand = copy.deepcopy(ref)
        mutate(cand)
        ok, failures = bridge._compare_pour_facts(
            ref, cand, area_loss_pct=10.0, min_spokes=2,
        )
        assert ok is False and any(f['kind'] == kind for f in failures), (kind, failures)


def test_shorter_route_preserves_the_last_validated_pour(tmp_path, monkeypatch):
    import copy

    paths = [tmp_path / (name + '.kicad_pcb') for name in ('original', 'routed', 'shorter')]
    for path in paths:
        path.write_bytes(b'(kicad_pcb)')
    pad = dict(connection='thermal', touches_fill=True, in_main=True, solid=False, spokes=3, track_spokes=1)
    accepted = {'layers': {'power': {'area_twice_nm2': 1_000_000}},
                'pads': {'terminal': pad}, 'min_resolved_spokes': 2}
    original = copy.deepcopy(accepted)
    original['pads']['terminal']['touches_fill'] = False
    original['layers']['power']['area_twice_nm2'] -= 10
    candidate = copy.deepcopy(accepted)
    measured = dict(zip(paths, (original, accepted, candidate)))

    def measure(path, board, **options):
        if not options['comparison_only']:
            assert not options['pad_checks_only']
        return measured[path]

    monkeypatch.setattr(bridge, '_extract_pour_facts', measure)
    original_path, prior, shorter = paths

    def compare():
        return bridge.pour_facts(original_path, shorter, prior_board=prior)

    assert compare() == {'passed': True, 'failures': [], 'preserved_prior': True}
    candidate['pads']['terminal']['track_spokes'] = 0
    # Three spokes still meet the board minimum. The previous route had four.
    assert bridge.pour_facts(original_path, shorter) == {'passed': True, 'failures': []}
    assert compare()['failures'] == [{'kind': 'changed_thermal_relief', 'pad': 'terminal'}]
    candidate['pads']['terminal'].update(track_spokes=1, solid=True)
    assert not compare()['preserved_prior']
    candidate['pads']['terminal']['solid'] = False
    candidate['layers']['power']['area_twice_nm2'] -= 1
    assert compare()['failures'][0]['kind'] == 'area_loss'
    candidate['layers']['power']['area_twice_nm2'] += 1
    candidate['pads']['terminal']['touches_fill'] = False
    assert compare()['failures'][0]['kind'] == 'lost_fill_contact'
    # The original check remains mandatory even when it is stricter.
    candidate['pads']['terminal']['touches_fill'] = True
    original['layers']['power']['area_twice_nm2'] += 20
    proof = bridge.pour_facts(original_path, shorter, prior_board=prior, pour_area_loss=0)
    assert proof['preserved_prior'] and not proof['passed']


def test_pour_tiles_match_eager_clipping_at_shared_edges_and_corners():
    # A large serrated ring forces several levels of exact KiCad clipping.
    # The central hole and a boundary-aligned query exercise empty children.
    poly = pcbnew.SHAPE_POLY_SET()
    poly.NewOutline()
    for i in range(1025):
        poly.Append(i * 10000 - 5120000, -3000000 + 125000 * (i % 2))
    poly.Append(5120000, 3000000)
    poly.Append(-5120000, 3000000)
    poly.BooleanSubtract(bridge._pour_rect_poly(-500000, -500000, 500000, 500000))
    assert poly.TotalVertices() > 256

    def eager(part, bb):
        x0, y0, x1, y1 = bb
        if part.TotalVertices() <= 256 or max(x1 - x0, y1 - y0) <= 500000:
            yield bridge._pour_bounds(part.BBox()), part
            return
        mx, my = (x0 + x1) // 2, (y0 + y1) // 2
        for q in ((x0, y0, mx, my), (mx, y0, x1, my), (x0, my, mx, y1), (mx, my, x1, y1)):
            piece = pcbnew.SHAPE_POLY_SET(part)
            piece.BooleanIntersection(bridge._pour_rect_poly(*q))
            if piece.OutlineCount():
                yield from eager(piece, q)

    extent = bridge._pour_bounds(poly.BBox())
    pieces = list(eager(poly, extent))
    assert len(pieces) > 4
    tiles = bridge._PourTiles(poly)
    outside = (5300000, 0, 5600000, 0)
    assert not list(tiles.query(outside)) and not tiles.children
    for query in ((0, 0, 0, 0), (-1000, -3000000, 1000, 0),
                  (2560000, -3000000, 2560000, 3000000), extent, (0, 0, 0, 0)):
        expected = [(bb, piece.Format()) for bb, piece in pieces if bridge._pour_hits(bb, query)]
        assert [(bb, piece.Format()) for bb, piece in tiles.query(query)] == expected

    for box in ((-500000, -500000, 500000, 500000),    # only the boundary of the hole
                (490000, -10000, 510000, 10000),       # crosses the boundary
                (-5000000, -10000, 5000000, 10000),    # spans several tiles
                (5120000, 0, 5200000, 1000000)):       # tangent to the outer edge
        probe = bridge._pour_rect_poly(*box)
        areas = []
        for _, piece in pieces:
            clipped = pcbnew.SHAPE_POLY_SET(probe)
            clipped.BooleanIntersection(piece)
            areas.append(clipped.Area())
        assert tiles.touches(probe) == (sum(areas) > 0)


@pytest.mark.skipif(getattr(pcbnew, 'GetMajorMinorVersion', lambda: '')() != '10.0',
                    reason='KiCad 10 line-chain formatting')
def test_pour_tiles_reuse_requires_the_exact_ordered_fill():
    def serrated(delta=0, rotate=False):
        poly = pcbnew.SHAPE_POLY_SET()
        poly.NewOutline()
        for i in range(int(rotate), 8193):
            poly.Append(i * 1000, 125000 * (i % 2) + (delta if i == 3 else 0))
        poly.Append(8192000, 3000000)
        poly.Append(0, 3000000)
        if rotate:
            poly.Append(0, 0)
        return poly

    original = serrated()
    cache = bridge._PourTileCache()
    tiles = cache.tiles(original)
    list(tiles.query((0, 0, 50000, 50000)))
    remaining = cache.remaining
    for _ in range(3):
        # A second layer or the saved candidate can reuse a partially
        # clipped tree. A hit costs no additional cache capacity.
        copy = pcbnew.SHAPE_POLY_SET(original)
        assert cache.tiles(copy) is tiles
        assert cache.remaining == remaining
    # Neither a cyclic shift nor a one-nanometre change affects the
    # bounds or vertex count. Both must get their own subdivisions.
    assert cache.tiles(serrated(rotate=True)) is not tiles
    original_tiles = cache.tiles(original)
    shifted = cache.tiles(serrated(1))
    assert shifted is not original_tiles
    assert cache.tiles(serrated(1)) is shifted
    perforated = pcbnew.SHAPE_POLY_SET(original)
    perforated.BooleanSubtract(bridge._pour_rect_poly(300000, 300000, 400000, 400000))
    assert perforated.HoleCount(0)
    assert cache.tiles(perforated) is not cache.tiles(perforated)

    cache = bridge._PourTileCache()
    cache.remaining = original.TotalVertices() - 1
    assert cache.tiles(original) is not cache.tiles(copy)


@pytest.mark.parametrize('loss', [
    'spokes_below_minimum', 'isolated_island', 'lost_fill_contact', 'lost_pad_reach',
])
def test_comparison_pour_measurements_preserve_native_failures(tmp_path, loss):
    from tests.e2e_rust_router.kicad_verify import BoardBuilder

    def example(candidate):
        b = BoardBuilder(copper_layers=2, seed=7812)
        b.set_rect_outline(0, 0, 20_000_000, 10_000_000)
        pos = (4_000_000, 5_000_000)
        fp = b.add_footprint('J1', pos)
        b.add_pad(fp, '1', 'GND', pos, shape=pcbnew.PAD_SHAPE_RECT)
        if candidate and loss == 'lost_pad_reach':
            return b
        zone = b.add_zone('GND', [pcbnew.F_Cu], [
            (1_000_000, 1_000_000), (19_000_000, 1_000_000),
            (19_000_000, 9_000_000), (1_000_000, 9_000_000),
        ])
        # The reference thermal policy must still be checked if the
        # candidate pad inherits a solid connection from its zone.
        if candidate:
            zone.SetPadConnection(pcbnew.ZONE_CONNECTION_FULL)
        rect = bridge._pour_rect_poly
        fill = rect(2_000_000, 3_000_000, 6_000_000, 7_000_000)
        if candidate and loss == 'spokes_below_minimum':
            fill = rect(2_000_000, 4_900_000, 6_000_000, 5_100_000)
        elif candidate:
            far = rect(9_000_000, 2_000_000, 18_000_000, 8_000_000)
            if loss == 'lost_fill_contact':
                fill = far
            else:
                fill.BooleanAdd(far)
        zone.SetFilledPolysList(pcbnew.F_Cu, fill)
        zone.SetIsFilled(True)
        return b

    source, changed = example(False), example(True)
    path = tmp_path / 'contact.kicad_pcb'
    extract = bridge._extract_pour_facts
    full = extract(path, source.board), extract(path, changed.board)
    for area in (None, 0.0):
        options = dict(comparison_only=True, pad_checks_only=area is None)
        ref = extract(path, source.board, **options)
        cand = extract(path, changed.board, reference_pads=ref['pads'], **options)
        compare = dict(area_loss_pct=area, min_spokes=3)
        expected = bridge._compare_pour_facts(*full, **compare)
        assert loss in [f['kind'] for f in expected[1]]
        assert bridge._compare_pour_facts(ref, cand, **compare) == expected


def test_pour_contact_uses_tracks_on_layers_without_fills(tmp_path):
    from tests.e2e_rust_router.kicad_verify import BoardBuilder

    b = BoardBuilder(copper_layers=4, seed=7801)
    left, right = (4_000_000, 5_000_000), (16_000_000, 5_000_000)
    b.set_rect_outline(0, 0, 20_000_000, 10_000_000)
    fp = b.add_footprint('J1', left)
    b.add_pad(fp, '1', 'GND', left, attrib=pcbnew.PAD_ATTRIB_PTH, drill_size_nm=(400000, 400000))
    b.add_via('GND', right, 600000, 300000)
    for x0, x1 in [(1_000_000, 7_000_000), (13_000_000, 19_000_000)]:
        zone = b.add_zone('GND', [pcbnew.F_Cu], [(x0, 2_000_000), (x1, 2_000_000),
                                                 (x1, 8_000_000), (x0, 8_000_000)])
        zone.SetFilledPolysList(pcbnew.F_Cu, bridge._pour_rect_poly(x0, 2_000_000, x1, 8_000_000))
        zone.SetIsFilled(True)
    path = tmp_path / 'relay.kicad_pcb'
    before = bridge._extract_pour_facts(path, b.board)
    assert before['layers']['GND@F.Cu']['islands_off_main'] == 1
    with patch.object(bridge, '_twice_fill_area', wraps=bridge._twice_fill_area) as area:
        islands = bridge._extract_pour_facts(path, b.board, pad_checks_only=True)
        assert area.call_count == 2
        assert islands['pads'] == before['pads']
    b.add_track('GND', left, right, 200000, layer=pcbnew.B_Cu)
    after = bridge._extract_pour_facts(path, b.board)
    assert after['layers']['GND@F.Cu']['islands_off_main'] == 0
    assert after['pads']['J1.1@F.Cu']['tracks_attached'] == 1
    with patch.object(bridge, '_twice_fill_area', side_effect=AssertionError('one island')):
        joined = bridge._extract_pour_facts(path, b.board, pad_checks_only=True)
    assert joined['pads'] == after['pads']
    assert bridge._compare_pour_facts(islands, joined) == bridge._compare_pour_facts(before, after)


def test_m3_3_extract_pour_facts_unions_overlapping_unnamed_zones(tmp_path):
    board = pcbnew.BOARD()
    board.Add(pcbnew.NETINFO_ITEM(board, 'GND', 1))
    for a, b in zip([(0, 0), (24000000, 0), (24000000, 20000000), (0, 20000000)],
                    [(24000000, 0), (24000000, 20000000), (0, 20000000), (0, 0)]):
        edge = pcbnew.PCB_SHAPE(board)
        edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
        edge.SetLayer(pcbnew.Edge_Cuts)
        edge.SetStart(pcbnew.VECTOR2I(*a))
        edge.SetEnd(pcbnew.VECTOR2I(*b))
        edge.SetWidth(50000)
        board.Add(edge)
    for idx, x in enumerate((4000000, 20000000), 1):
        fp = pcbnew.FOOTPRINT(board)
        fp.SetReference(f'J{idx}')
        fp.SetPosition(pcbnew.VECTOR2I(x, 10000000))
        board.Add(fp)
        p = pcbnew.PAD(fp)
        p.SetNumber('1')
        p.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        p.SetShape(pcbnew.PAD_SHAPE_RECT)
        p.SetSize(pcbnew.VECTOR2I(1500000, 1500000))
        p.SetPosition(pcbnew.VECTOR2I(x, 10000000))
        ls = pcbnew.LSET()
        ls.AddLayer(pcbnew.F_Cu)
        p.SetLayerSet(ls)
        p.SetNetCode(1)
        fp.Add(p)
    # Two overlapping unnamed copper zones on GND@F.Cu, each covering only one pad
    for x0, x1 in ((2000000, 14000000), (10000000, 22000000)):
        z = pcbnew.ZONE(board)
        z.SetLayer(pcbnew.F_Cu)
        z.SetNetCode(1)
        z.SetIsRuleArea(False)
        z.SetZoneName('')
        _add_rect_outline(z.Outline(), x0, 4000000, x1, 16000000)
        board.Add(z)
    pcbnew.ZONE_FILLER(board).Fill(board.Zones())
    bpath = tmp_path / 'unnamed_overlap.kicad_pcb'
    assert pcbnew.SaveBoard(str(bpath), board)

    facts = bridge._extract_pour_facts(bpath)
    layer = facts['layers']['GND@F.Cu']
    first, second = [z.GetFilledPolysList(pcbnew.F_Cu) for z in board.Zones()]
    copper = pcbnew.SHAPE_POLY_SET(first)
    copper.BooleanAdd(second)
    assert copper.Area() < first.Area() + second.Area()
    assert layer['area_twice_nm2'] == 2 * copper.Area()
    assert layer['polygons'] == 2
    assert layer['islands_off_main'] == 0, layer
    assert facts['pads']['J1.1@F.Cu']['in_main'] is True
    assert facts['pads']['J2.1@F.Cu']['in_main'] is True

    # Removing a nested third fill changes no physical copper on this layer.
    nested = pcbnew.ZONE(board)
    nested.SetLayer(pcbnew.F_Cu)
    nested.SetNetCode(1)
    nested.SetIslandRemovalMode(pcbnew.ISLAND_REMOVAL_MODE_NEVER)
    _add_rect_outline(nested.Outline(), 10_000_000, 8_000_000, 13_000_000, 11_000_000)
    board.Add(nested)
    pcbnew.ZONE_FILLER(board).Fill(board.Zones())
    with_nested = tmp_path / 'nested.kicad_pcb'
    assert pcbnew.SaveBoard(str(with_nested), board)
    measured = bridge.measure_layer_policy(with_nested, bpath, 0, None)
    row, = measured['pour']['layers']
    assert row['area_delta_mm2'] == 0 and row['area_delta_pct'] == 0
    assert measured['preservation'][0]['status'] == 'PASS'


def test_saved_pour_policy_detects_one_nm_keepout_change_and_keeps_explicit_holes(tmp_path):
    board = pcbnew.BOARD()
    board.Add(pcbnew.NETINFO_ITEM(board, 'GND', 1))
    edge = pcbnew.PCB_SHAPE(board)
    edge.SetLayer(pcbnew.Edge_Cuts)
    edge.SetShape(pcbnew.SHAPE_T_RECT)
    edge.SetStart(pcbnew.VECTOR2I(0, 0))
    edge.SetEnd(pcbnew.VECTOR2I(26_000_000, 16_000_000))
    edge.SetWidth(50_000)
    board.Add(edge)
    zone = pcbnew.ZONE(board)
    zone.SetLayer(pcbnew.F_Cu)
    zone.SetNetCode(1)
    zone.SetIslandRemovalMode(pcbnew.ISLAND_REMOVAL_MODE_NEVER)
    _add_rect_outline(zone.Outline(), 2_000_000, 2_000_000, 22_000_000, 12_000_000)
    board.Add(zone)
    keepout = pcbnew.ZONE(board)
    keepout.SetLayer(pcbnew.F_Cu)
    keepout.SetIsRuleArea(True)
    keepout.SetDoNotAllowZoneFills(True)
    board.Add(keepout)

    paths = []
    native_areas = []
    for name, extra_nm in (('source', 0), ('candidate', 1)):
        keepout.Outline().RemoveAllContours()
        _add_rect_outline(keepout.Outline(), 8_000_000, 5_000_000, 12_000_000 + extra_nm, 9_000_000)
        pcbnew.ZONE_FILLER(board).Fill(board.Zones())
        path = tmp_path / f'{name}.kicad_pcb'
        assert pcbnew.SaveBoard(str(path), board)
        paths.append(path)
        saved = pcbnew.LoadBoard(str(path))
        saved_zone = next(z for z in saved.Zones() if not z.GetIsRuleArea())
        fill = saved_zone.GetFilledPolysList(pcbnew.F_Cu)
        native_areas.append(fill.Area())
        assert not fill.Contains(pcbnew.VECTOR2I(10_000_000, 7_000_000))
        # A saved fractured cutout and a separate native hole ring describe identical copper.
        explicit = pcbnew.SHAPE_POLY_SET(fill)
        explicit.Unfracture()
        assert explicit.HoleCount(0) == 1 and explicit.Area() == fill.Area()
        saved_zone.SetFilledPolysList(pcbnew.F_Cu, explicit)
        explicit_area = bridge._extract_pour_facts(path, saved)['layers']['GND@F.Cu']['area_twice_nm2']
        assert explicit_area == 2 * native_areas[-1]
    assert native_areas[0] - native_areas[1] == 4_000_000
    inputs = [path.read_bytes() for path in paths]
    loss_pct = (native_areas[0] - native_areas[1]) * 100 / native_areas[0]
    for bound, expected in ((0, 'FAIL'), (loss_pct * 0.99, 'FAIL'), (loss_pct * 1.01, 'PASS')):
        output = tmp_path / f'measured-{bound}.json'
        subprocess.run([sys.executable, str(ROOT / 'tools/rust_engine_kicad.py'), 'measure-layer-policy',
                        *map(str, paths), str(output), '--pour-area-loss', str(bound)], check=True)
        result = json.loads(output.read_bytes())
        check, = result['preservation']
        row, = result['pour']['layers']
        assert check['status'] == expected
        assert row['area_mm2'][0] == row['area_mm2'][1]
        assert row['area_delta_mm2'] == -0.000004
        assert row['area_delta_pct'] == -loss_pct
        assert row['area_twice_nm2'] == [2 * a for a in native_areas]
        if expected == 'FAIL':
            failure, = check['detail']
            assert failure['area_delta_mm2'] == row['area_delta_mm2']
    assert [path.read_bytes() for path in paths] == inputs


def test_m4_1_crossing_nets_ripup_reroute_preserves_input_and_drc(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.BOARD()
    for code, name in ((1, 'NET_A'), (2, 'NET_B'), (3, 'PRE_LOCK'), (4, 'PRE_OPEN')):
        board.Add(pcbnew.NETINFO_ITEM(board, name, code))
    for a, b in zip([(0, 0), (24000000, 0), (24000000, 17000000), (0, 17000000)],
                    [(24000000, 0), (24000000, 17000000), (0, 17000000), (0, 0)]):
        edge = pcbnew.PCB_SHAPE(board)
        edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
        edge.SetLayer(pcbnew.Edge_Cuts)
        edge.SetStart(pcbnew.VECTOR2I(*a))
        edge.SetEnd(pcbnew.VECTOR2I(*b))
        edge.SetWidth(50000)
        board.Add(edge)
    # Pre-existing locked and unlocked input tracks (must remain immutable).
    pre_specs = []
    for net, y, locked in ((3, 14500000, True), (4, 15500000, False)):
        t = pcbnew.PCB_TRACK(board)
        t.SetNetCode(net)
        t.SetLayer(pcbnew.F_Cu)
        t.SetStart(pcbnew.VECTOR2I(2000000, y))
        t.SetEnd(pcbnew.VECTOR2I(22000000, y))
        t.SetWidth(250000)
        t.SetLocked(locked)
        board.Add(t)
        pre_specs.append((t.m_Uuid.AsString(), net, y, locked))
    # NET_A (4, 8mm) -> (20, 8mm); NET_B (12, 4.5mm) -> (12, 13mm) inside F.Cu U-keepout.
    for idx, (x, y, net) in enumerate((
        (4000000, 8000000, 1), (20000000, 8000000, 1),
        (12000000, 4500000, 2), (12000000, 13000000, 2),
    ), 1):
        fp = pcbnew.FOOTPRINT(board)
        fp.SetReference(f'J{idx}')
        fp.SetPosition(pcbnew.VECTOR2I(x, y))
        board.Add(fp)
        p = pcbnew.PAD(fp)
        p.SetNumber('1')
        p.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        p.SetShape(pcbnew.PAD_SHAPE_RECT)
        p.SetSize(pcbnew.VECTOR2I(1000000, 1000000))
        p.SetPosition(pcbnew.VECTOR2I(x, y))
        ls = pcbnew.LSET()
        ls.AddLayer(pcbnew.F_Cu)
        p.SetLayerSet(ls)
        p.SetNetCode(net)
        fp.Add(p)
    # U-keepout on F.Cu around J3 (NET_B) open only toward y=8mm; B.Cu blocked so F.Cu rip-up is forced.
    ko = pcbnew.ZONE(board)
    ko.SetLayer(pcbnew.F_Cu)
    ko.SetIsRuleArea(True)
    ko.SetDoNotAllowTracks(True)
    ko.SetDoNotAllowVias(True)
    ko.SetDoNotAllowZoneFills(True)
    ko.Outline().NewOutline()
    for px, py in (
        (9000000, 2000000), (15000000, 2000000), (15000000, 7500000),
        (14000000, 7500000), (14000000, 3000000), (10000000, 3000000),
        (10000000, 7500000), (9000000, 7500000),
    ):
        ko.Outline().Append(px, py)
    board.Add(ko)
    ko_b = pcbnew.ZONE(board)
    ko_b.SetLayer(pcbnew.B_Cu)
    ko_b.SetIsRuleArea(True)
    ko_b.SetDoNotAllowTracks(True)
    ko_b.SetDoNotAllowVias(True)
    ko_b.SetDoNotAllowZoneFills(True)
    _add_rect_outline(ko_b.Outline(), 0, 0, 24000000, 17000000)
    board.Add(ko_b)
    src = tmp_path / 'f8_crossing.kicad_pcb'
    assert pcbnew.SaveBoard(str(src), board)
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps({
        'width_nm': 250000, 'clearance_nm': 500000, 'grid_nm': 250000, 'edge_clearance_nm': 500000,
    }))
    out_a = tmp_path / 'routed_a.kicad_pcb'
    out_b = tmp_path / 'routed_b.kicad_pcb'
    for out in (out_a, out_b):
        res = run([str(engine), 'route-native', str(src), str(out), '--rules', str(rules_path)], check=False)
        assert res.returncode == 0, res.stderr
    assert out_a.read_bytes() == out_b.read_bytes()
    routed = pcbnew.LoadBoard(str(out_a))
    routed.BuildConnectivity()
    assert routed.GetConnectivity().GetUnconnectedCount(False) == 0
    seen_tracks = {t.m_Uuid.AsString(): t for t in routed.GetTracks() if t.GetClass() == 'PCB_TRACK'}
    for uid, net, y, locked in pre_specs:
        assert uid in seen_tracks
        assert seen_tracks[uid].GetNetCode() == net
        assert seen_tracks[uid].GetStart().y == y
        assert seen_tracks[uid].IsLocked() == locked


def _make_rect_board(path, x0, y0, x1, y1, *, pad_margin=3_000_000):
    board = pcbnew.BOARD()
    board.Add(pcbnew.NETINFO_ITEM(board, 'SIGNAL', 1))
    corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
    for a, b in zip(corners, corners[1:] + corners[:1]):
        edge = pcbnew.PCB_SHAPE(board)
        edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
        edge.SetLayer(pcbnew.Edge_Cuts)
        edge.SetStart(pcbnew.VECTOR2I(*a))
        edge.SetEnd(pcbnew.VECTOR2I(*b))
        edge.SetWidth(50000)
        board.Add(edge)
    cy = (y0 + y1) // 2
    for idx, px in enumerate((x0 + pad_margin, x1 - pad_margin), 1):
        fp = pcbnew.FOOTPRINT(board)
        fp.SetReference(f'J{idx}')
        fp.SetPosition(pcbnew.VECTOR2I(px, cy))
        board.Add(fp)
        p = pcbnew.PAD(fp)
        p.SetNumber('1')
        p.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        p.SetShape(pcbnew.PAD_SHAPE_RECT)
        p.SetSize(pcbnew.VECTOR2I(1000000, 1000000))
        p.SetPosition(pcbnew.VECTOR2I(px, cy))
        ls = pcbnew.LSET()
        ls.AddLayer(pcbnew.F_Cu)
        p.SetLayerSet(ls)
        p.SetNetCode(1)
        fp.Add(p)
    assert pcbnew.SaveBoard(str(path), board)
    return path


def test_off_origin_centering_round_trip_and_span_boundaries(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps({
        'width_nm': 250000, 'clearance_nm': 250000, 'grid_nm': 250000, 'edge_clearance_nm': 500000,
    }))

    # 1. Off-origin 110mm..130mm x 150mm..170mm round-trip: 0nm drift, 0 opens, 0 DRC.
    src_off = _make_rect_board(tmp_path / 'off_origin.kicad_pcb', 110_000_000, 150_000_000, 130_000_000, 170_000_000)
    out_off = tmp_path / 'off_origin_routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(src_off), str(out_off), '--rules', str(rules_path)], check=False)
    assert res.returncode == 0, res.stderr
    b_in, b_out = pcbnew.LoadBoard(str(src_off)), pcbnew.LoadBoard(str(out_off))
    assert [(fp.GetReference(), p.GetPosition().x, p.GetPosition().y) for fp in b_out.GetFootprints() for p in fp.Pads()] == [
        (fp.GetReference(), p.GetPosition().x, p.GetPosition().y) for fp in b_in.GetFootprints() for p in fp.Pads()
    ]
    b_out.BuildConnectivity()
    assert b_out.GetConnectivity().GetUnconnectedCount(False) == 0
    assert any(t.GetStart().x >= 110_000_000 and t.GetStart().y >= 150_000_000 for t in b_out.GetTracks())
    drc_off = bridge.native_violations(out_off, tmp_path / 'off_origin_drc.json')
    assert drc_off['unconnected_items'] == [] and drc_off['violations'] == []

    # 2. Exact 200.000000mm span succeeds; 200.000001mm span fails closed with UnsupportedBoard (exit 2).
    exact_200 = _make_rect_board(tmp_path / 'exact_200.kicad_pcb', 0, 0, 200_000_000, 20_000_000)
    req_200 = bridge.export_snapshot(exact_200, rules=json.loads(rules_path.read_text()))
    assert req_200['bounds'] == {'min': [-100_000_000, 0], 'max': [100_000_000, 20_000_000]}
    out_200 = tmp_path / 'exact_200_routed.kicad_pcb'
    res_200 = run([str(engine), 'route-native', str(exact_200), str(out_200), '--rules', str(rules_path)], check=False)
    assert res_200.returncode == 0, res_200.stderr

    over_200 = _make_rect_board(tmp_path / 'over_200.kicad_pcb', 0, 0, 200_000_001, 20_000_000)
    with pytest.raises(bridge.UnsupportedBoard):
        bridge.export_snapshot(over_200, rules=json.loads(rules_path.read_text()))
    res_over = run([str(engine), 'route-native', str(over_200), str(tmp_path / 'over_200_routed.kicad_pcb'), '--rules', str(rules_path)], check=False)
    assert res_over.returncode == 2

    # 3. Malformed / mismatched expected_request['bounds'] in apply_snapshot fails closed.
    bad_req = dict(req_200)
    bad_req['bounds'] = {'min': 'bad'}
    bad_req_bytes = json.dumps(bad_req).encode()
    plan_ok = {'version': bridge.RESULT_VERSION, 'source_id': req_200['source_id'], 'request_sha256': hashlib.sha256(bad_req_bytes).hexdigest(), 'status': 'complete', 'added_tracks': [], 'added_vias': [], 'removed_track_ids': []}
    with pytest.raises((bridge.UnsupportedBoard, ValueError)):
        bridge.apply_snapshot(exact_200, plan_ok, tmp_path / 'bad_bounds.kicad_pcb', expected_request=bad_req_bytes)


def test_unprotected_smd_via_in_pad_rejected_and_protected_allowed(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)

    def make_via_in_pad_board(path, *, cap_vias: bool, fill_vias: bool, box_fcu: bool):
        board = pcbnew.BOARD()
        board.SetCopperLayerCount(2)
        board.Add(pcbnew.NETINFO_ITEM(board, 'SIG', 1))
        settings = board.GetDesignSettings()
        settings.m_CapVias = cap_vias
        settings.m_FillVias = fill_vias
        for a, b in [((0, 0), (40_000_000, 0)), ((40_000_000, 0), (40_000_000, 20_000_000)),
                     ((40_000_000, 20_000_000), (0, 20_000_000)), ((0, 20_000_000), (0, 0))]:
            edge = pcbnew.PCB_SHAPE(board)
            edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
            edge.SetLayer(pcbnew.Edge_Cuts)
            edge.SetStart(pcbnew.VECTOR2I(*a))
            edge.SetEnd(pcbnew.VECTOR2I(*b))
            edge.SetWidth(50_000)
            board.Add(edge)
        for idx, (px, layer) in enumerate(((10_000_000, pcbnew.F_Cu), (30_000_000, pcbnew.B_Cu)), 1):
            fp = pcbnew.FOOTPRINT(board)
            fp.SetReference(f'J{idx}')
            fp.SetPosition(pcbnew.VECTOR2I(px, 10_000_000))
            board.Add(fp)
            pad = pcbnew.PAD(fp)
            pad.SetNumber('1')
            pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
            pad.SetShape(pcbnew.PAD_SHAPE_RECT)
            pad.SetSize(pcbnew.VECTOR2I(1_000_000, 1_000_000))
            pad.SetPosition(pcbnew.VECTOR2I(px, 10_000_000))
            ls = pcbnew.LSET()
            ls.AddLayer(layer)
            pad.SetLayerSet(ls)
            pad.SetNetCode(1)
            fp.Add(pad)
        if box_fcu:
            ko = pcbnew.ZONE(board)
            ko.SetIsRuleArea(True)
            ko.SetLayer(pcbnew.F_Cu)
            ko.SetDoNotAllowTracks(True)
            ko.SetDoNotAllowVias(False)
            _add_rect_outline(ko.Outline(), 8_000_000, 8_000_000, 12_000_000, 12_000_000)
            board.Add(ko)
        assert pcbnew.SaveBoard(str(path), board)
        return path

    rules = {'width_nm': 200_000, 'clearance_nm': 200_000, 'grid_nm': 1_000_000, 'edge_clearance_nm': 500_000}
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(rules))

    # 1. Unprotected board steps off the SMD pad before dropping a via; boxed board refuses via-in-pad.
    open_unprot = make_via_in_pad_board(tmp_path / 'open_unprot.kicad_pcb', cap_vias=False, fill_vias=False, box_fcu=False)
    exported = bridge.export_snapshot(open_unprot, rules=rules)
    assert exported['board_design_settings']['cap_vias'] is False
    assert exported['board_design_settings']['fill_vias'] is False
    out_unprot = tmp_path / 'open_unprot_routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(open_unprot), str(out_unprot), '--rules', str(rules_path)], check=False)
    assert res.returncode == 0, res.stderr
    b_unprot = pcbnew.LoadBoard(str(out_unprot))
    b_unprot.BuildConnectivity()
    assert b_unprot.GetConnectivity().GetUnconnectedCount(False) == 0
    j1_pad = next(p for fp in b_unprot.GetFootprints() if fp.GetReference() == 'J1' for p in fp.Pads())
    vias_unprot = [t for t in b_unprot.GetTracks() if type(t) is pcbnew.PCB_VIA]
    assert vias_unprot
    assert all(not j1_pad.HitTest(v.GetPosition(), v.GetDrillValue() // 2, pcbnew.F_Cu) for v in vias_unprot)

    boxed_unprot = make_via_in_pad_board(tmp_path / 'boxed_unprot.kicad_pcb', cap_vias=False, fill_vias=False, box_fcu=True)
    res_box = run([str(engine), 'route-native', str(boxed_unprot), str(tmp_path / 'boxed_unprot_routed.kicad_pcb'), '--rules', str(rules_path)], check=False)
    assert res_box.returncode == 3

    # 2. Protected (m_CapVias=True and m_FillVias=True) exports flags and allows Type VII via-in-pad.
    boxed_prot = make_via_in_pad_board(tmp_path / 'boxed_prot.kicad_pcb', cap_vias=True, fill_vias=True, box_fcu=True)
    exported_prot = bridge.export_snapshot(boxed_prot, rules=rules)
    assert exported_prot['board_design_settings']['cap_vias'] is True
    assert exported_prot['board_design_settings']['fill_vias'] is True
    out_prot = tmp_path / 'boxed_prot_routed.kicad_pcb'
    res_prot = run([str(engine), 'route-native', str(boxed_prot), str(out_prot), '--rules', str(rules_path)], check=False)
    assert res_prot.returncode == 0, res_prot.stderr
    b_prot = pcbnew.LoadBoard(str(out_prot))
    b_prot.BuildConnectivity()
    assert b_prot.GetConnectivity().GetUnconnectedCount(False) == 0
    assert any(t.GetPosition().x == 10_000_000 and t.GetPosition().y == 10_000_000
               for t in b_prot.GetTracks() if type(t) is pcbnew.PCB_VIA)


def test_copper_pcb_text_avoidance_preservation_and_fail_closed_knockout(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    src = _make_rect_board(tmp_path / 'copper_text.kicad_pcb', 0, 0, 30_000_000, 20_000_000, pad_margin=5_000_000)
    board = pcbnew.LoadBoard(str(src))
    text = pcbnew.PCB_TEXT(board)
    text.SetText('CU')
    text.SetLayer(pcbnew.F_Cu)
    text.SetPosition(pcbnew.VECTOR2I(15_000_000, 10_000_000))
    text.SetTextSize(pcbnew.VECTOR2I(2_000_000, 2_000_000))
    text.SetTextThickness(200_000)
    text_uuid = text.m_Uuid.AsString()
    board.Add(text)
    assert pcbnew.SaveBoard(str(src), board)
    original_bytes = src.read_bytes()

    rules = {'width_nm': 250_000, 'clearance_nm': 250_000, 'grid_nm': 250_000, 'edge_clearance_nm': 500_000}
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(rules))
    exported = bridge.export_snapshot(src, rules=rules)
    assert len(exported['graphics']) >= 10
    assert all(g['layer'] == 'F.Cu' and g['shape']['kind'] == 'segment' for g in exported['graphics'])
    assert len({g['id'] for g in exported['graphics']}) == len(exported['graphics'])
    assert src.read_bytes() == original_bytes

    out = tmp_path / 'copper_text_routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(src), str(out), '--rules', str(rules_path)], check=False)
    assert res.returncode == 0, res.stderr
    assert src.read_bytes() == original_bytes
    routed = pcbnew.LoadBoard(str(out))
    routed.BuildConnectivity()
    assert routed.GetConnectivity().GetUnconnectedCount(False) == 0
    preserved_texts = [d for d in routed.GetDrawings() if type(d) is pcbnew.PCB_TEXT and d.m_Uuid.AsString() == text_uuid]
    assert len(preserved_texts) == 1 and preserved_texts[0].GetText() == 'CU'
    drc = run_native_drc(out, sidecar_source=src).raw
    assert drc['unconnected_items'] == [] and drc['violations'] == []

    # Fail-closed controls: knockout PCB_TEXT and PCB_DIMENSION_BASE on F.Cu must still be refused.
    ko_path = tmp_path / 'knockout_text.kicad_pcb'
    ko_board = pcbnew.LoadBoard(str(src))
    ko_text = next(d for d in ko_board.GetDrawings() if type(d) is pcbnew.PCB_TEXT)
    ko_text.SetIsKnockout(True)
    assert pcbnew.SaveBoard(str(ko_path), ko_board)
    with pytest.raises(bridge.UnsupportedBoard):
        bridge.export_snapshot(ko_path, rules=rules)
    assert run([str(engine), 'route-native', str(ko_path), str(tmp_path / 'ko_out.kicad_pcb'), '--rules', str(rules_path)], check=False).returncode == 2

    dim_path = tmp_path / 'dim.kicad_pcb'
    dim_board = pcbnew.LoadBoard(str(src))
    dim = pcbnew.PCB_DIM_ALIGNED(dim_board)
    dim.SetLayer(pcbnew.F_Cu)
    dim.SetStart(pcbnew.VECTOR2I(5_000_000, 5_000_000))
    dim.SetEnd(pcbnew.VECTOR2I(10_000_000, 5_000_000))
    dim_board.Add(dim)
    assert pcbnew.SaveBoard(str(dim_path), dim_board)
    with pytest.raises(bridge.UnsupportedBoard):
        bridge.export_snapshot(dim_path, rules=rules)

    # Fail-closed controls: board-level and footprint-level PCB_TEXTBOX on copper/mask layers must fail closed (rc=2).
    for tb_kind, tb_layer in (('board_cu', pcbnew.F_Cu), ('footprint_cu', pcbnew.F_Cu), ('board_mask', pcbnew.F_Mask)):
        tb_path = tmp_path / f'textbox_{tb_kind}.kicad_pcb'
        tb_board = pcbnew.LoadBoard(str(src))
        tb_parent = tb_board if tb_kind.startswith('board') else next(iter(tb_board.GetFootprints()))
        tb = pcbnew.PCB_TEXTBOX(tb_parent)
        tb.SetLayer(tb_layer)
        tb.SetText('TB')
        tb.SetStart(pcbnew.VECTOR2I(12_000_000, 12_000_000))
        tb.SetEnd(pcbnew.VECTOR2I(18_000_000, 18_000_000))
        tb_parent.Add(tb)
        assert pcbnew.SaveBoard(str(tb_path), tb_board)
        with pytest.raises(bridge.UnsupportedBoard, match='text box'):
            bridge.export_snapshot(tb_path, rules=rules)
        assert run([str(engine), 'route-native', str(tb_path), str(tmp_path / f'tb_{tb_kind}_out.kicad_pcb'), '--rules', str(rules_path)], check=False).returncode == 2


def test_saved_track_lands_across_the_edge_of_a_filled_copper_graphic(native_board, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.LoadBoard(str(native_board))
    for obstacle in list(board.GetTracks()):
        board.Remove(obstacle)
    graphic = pcbnew.PCB_SHAPE(board)
    graphic.SetShape(pcbnew.SHAPE_T_RECT)
    graphic.SetStart(pcbnew.VECTOR2I(12_000_000, 7_000_000))
    graphic.SetEnd(pcbnew.VECTOR2I(18_000_000, 13_000_000))
    graphic.SetLayer(pcbnew.F_Cu)
    graphic.SetWidth(0)
    graphic.SetFilled(True)
    graphic.SetNet(board.FindNet('SIGNAL'))
    board.Add(graphic)
    assert pcbnew.SaveBoard(str(native_board), board)
    rules = native_board.with_suffix('.json')
    rules.write_text(json.dumps(RULES))
    out = native_board.with_name('routed.kicad_pcb')
    run([str(engine), 'route-native', str(native_board), str(out), '--rules', str(rules)])
    routed = pcbnew.LoadBoard(str(out))
    routed.BuildConnectivity()
    assert routed.GetConnectivity().GetUnconnectedCount(False) == 0
    segments = [t for t in routed.GetTracks() if type(t) is pcbnew.PCB_TRACK]
    assert len(segments) == 1
    endpoints = [segments[0].GetStart(), segments[0].GetEnd()]
    assert any(12_000_000 <= p.x <= 18_000_000 and 7_000_000 <= p.y <= 13_000_000 for p in endpoints)


def test_pad_interior_track_attachment_native_collision(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.BOARD()
    board.Add(pcbnew.NETINFO_ITEM(board, 'RF', 1))
    for a, b in [((-2_000_000, -2_000_000), (14_000_000, -2_000_000)),
                 ((14_000_000, -2_000_000), (14_000_000, 6_000_000)),
                 ((14_000_000, 6_000_000), (-2_000_000, 6_000_000)),
                 ((-2_000_000, 6_000_000), (-2_000_000, -2_000_000))]:
        edge = pcbnew.PCB_SHAPE(board)
        edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
        edge.SetLayer(pcbnew.Edge_Cuts)
        edge.SetStart(pcbnew.VECTOR2I(*a))
        edge.SetEnd(pcbnew.VECTOR2I(*b))
        edge.SetWidth(50_000)
        board.Add(edge)
    for idx, px in enumerate((0, 10_000_000), 1):
        fp = pcbnew.FOOTPRINT(board)
        fp.SetReference(f'J{idx}')
        fp.SetPosition(pcbnew.VECTOR2I(px, 2_000_000))
        board.Add(fp)
        pad = pcbnew.PAD(fp)
        pad.SetNumber('1')
        pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        pad.SetShape(pcbnew.PAD_SHAPE_RECT)
        pad.SetSize(pcbnew.VECTOR2I(400_000, 400_000))
        pad.SetPosition(pcbnew.VECTOR2I(px, 2_000_000))
        ls = pcbnew.LSET()
        ls.AddLayer(pcbnew.F_Cu)
        pad.SetLayerSet(ls)
        pad.SetNetCode(1)
        fp.Add(pad)
    src = tmp_path / 'rf_interior.kicad_pcb'
    assert pcbnew.SaveBoard(str(src), board)
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps({
        'width_nm': 293_000, 'clearance_nm': 200_000, 'grid_nm': 293_000, 'edge_clearance_nm': 500_000,
    }))
    out = tmp_path / 'rf_interior_routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(src), str(out), '--rules', str(rules_path)], check=False)
    assert res.returncode == 0, res.stderr
    routed = pcbnew.LoadBoard(str(out))
    routed.BuildConnectivity()
    assert routed.GetConnectivity().GetUnconnectedCount(False) == 0
    endpoints = [pt for t in routed.GetTracks() if type(t) is pcbnew.PCB_TRACK for pt in (t.GetStart(), t.GetEnd())]
    for fp in routed.GetFootprints():
        pad = next(iter(fp.Pads()))
        shape = pad.GetEffectiveShape(pcbnew.F_Cu)
        assert any(shape.Collide(pt, 0) for pt in endpoints), f'pad {fp.GetReference()} lacks interior track vertex'
    drc = run_native_drc(out, sidecar_source=src).raw
    assert drc['unconnected_items'] == [] and drc['violations'] == []


def test_footprint_owned_zones_and_rule_areas_export_avoidance_and_preservation(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.BOARD()
    board.SetCopperLayerCount(4)
    board.Add(pcbnew.NETINFO_ITEM(board, 'SIG', 1))
    for a, b in [((0, 0), (20_000_000, 0)), ((20_000_000, 0), (20_000_000, 20_000_000)),
                 ((20_000_000, 20_000_000), (0, 20_000_000)), ((0, 20_000_000), (0, 0))]:
        edge = pcbnew.PCB_SHAPE(board)
        edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
        edge.SetLayer(pcbnew.Edge_Cuts)
        edge.SetStart(pcbnew.VECTOR2I(*a))
        edge.SetEnd(pcbnew.VECTOR2I(*b))
        edge.SetWidth(50_000)
        board.Add(edge)
    for idx, x in enumerate((4_000_000, 16_000_000), 1):
        fp = pcbnew.FOOTPRINT(board)
        fp.SetReference(f'J{idx}')
        fp.SetPosition(pcbnew.VECTOR2I(x, 10_000_000))
        board.Add(fp)
        pad = pcbnew.PAD(fp)
        pad.SetNumber('1')
        pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        pad.SetShape(pcbnew.PAD_SHAPE_RECT)
        pad.SetSize(pcbnew.VECTOR2I(1_200_000, 1_200_000))
        pad.SetPosition(pcbnew.VECTOR2I(x, 10_000_000))
        ls = pcbnew.LSET()
        ls.AddLayer(pcbnew.F_Cu)
        pad.SetLayerSet(ls)
        pad.SetNetCode(1)
        fp.Add(pad)
    # Footprint-owned keepout blocking tracks/vias/fills right between J1 and J2 on all copper layers.
    ko_fp = pcbnew.FOOTPRINT(board)
    ko_fp.SetReference('KO1')
    ko_fp.SetPosition(pcbnew.VECTOR2I(10_000_000, 10_000_000))
    board.Add(ko_fp)
    ko = pcbnew.ZONE(ko_fp)
    ko.SetIsRuleArea(True)
    ko.SetZoneName('fp_keepout')
    ko.SetDoNotAllowTracks(True)
    ko.SetDoNotAllowVias(True)
    ko.SetDoNotAllowZoneFills(True)
    ko_layers = pcbnew.LSET()
    for lid in (pcbnew.F_Cu, pcbnew.In1_Cu, pcbnew.In2_Cu, pcbnew.B_Cu):
        ko_layers.AddLayer(lid)
    ko.SetLayerSet(ko_layers)
    _add_rect_outline(ko.Outline(), 8_000_000, 8_000_000, 12_000_000, 12_000_000)
    ko_fp.Add(ko)
    ko_uuid = ko.m_Uuid.AsString()
    # Second footprint owning an ANT1-style zone-fill-only rule area on inner layers.
    ant_fp = pcbnew.FOOTPRINT(board)
    ant_fp.SetReference('ANT1')
    ant_fp.SetPosition(pcbnew.VECTOR2I(10_000_000, 4_000_000))
    board.Add(ant_fp)
    ant_z = pcbnew.ZONE(ant_fp)
    ant_z.SetIsRuleArea(True)
    ant_z.SetDoNotAllowZoneFills(True)
    ant_layers = pcbnew.LSET()
    ant_layers.AddLayer(pcbnew.In1_Cu)
    ant_layers.AddLayer(pcbnew.In2_Cu)
    ant_z.SetLayerSet(ant_layers)
    _add_rect_outline(ant_z.Outline(), 9_000_000, 3_000_000, 11_000_000, 5_000_000)
    ant_fp.Add(ant_z)
    ant_uuid = ant_z.m_Uuid.AsString()
    src = tmp_path / 'fp_rule_areas.kicad_pcb'
    assert pcbnew.SaveBoard(str(src), board)
    src_bytes = src.read_bytes()

    exported = bridge.export_board(src, RULES, 100000)
    by_id = {ra['id']: ra for ra in exported['rule_areas']}
    assert set(by_id) == {ko_uuid, ant_uuid}
    assert by_id[ko_uuid]['no_tracks'] is True and by_id[ko_uuid]['no_vias'] is True and by_id[ko_uuid]['no_zone_fills'] is True
    assert by_id[ant_uuid]['no_zone_fills'] is True and by_id[ant_uuid]['layers'] == ['In1.Cu', 'In2.Cu']

    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(RULES))
    out = tmp_path / 'fp_rule_areas_routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(src), str(out), '--rules', str(rules_path)], check=False)
    assert res.returncode == 0, res.stderr
    assert src.read_bytes() == src_bytes

    routed = pcbnew.LoadBoard(str(out))
    routed.BuildConnectivity()
    assert routed.GetConnectivity().GetUnconnectedCount(False) == 0
    drc = run_native_drc(out, sidecar_source=src).raw
    assert drc['unconnected_items'] == [] and drc['violations'] == []
    tracks = [t for t in routed.GetTracks() if type(t) is pcbnew.PCB_TRACK]
    ko_box = pcbnew.SHAPE_RECT(8_000_000, 8_000_000, 4_000_000, 4_000_000)
    assert tracks and not any(t.GetEffectiveShape(pcbnew.F_Cu).Collide(ko_box, 0) for t in tracks)
    out_fp_zones = {z.m_Uuid.AsString(): z for fp in routed.GetFootprints() for z in fp.Zones()}
    assert set(out_fp_zones) == {ko_uuid, ant_uuid}
    assert out_fp_zones[ko_uuid].GetIsRuleArea() and out_fp_zones[ko_uuid].GetDoNotAllowTracks()
    assert out_fp_zones[ant_uuid].GetIsRuleArea() and out_fp_zones[ant_uuid].GetDoNotAllowZoneFills()

    # Fail-closed negative controls: footprint-owned copper zones (net != 0, net == 0, and hatched) -> UnsupportedBoard (rc=2)
    for label, net_code, fill_mode in (
        ('net1', 1, pcbnew.ZONE_FILL_MODE_POLYGONS),
        ('net0', 0, pcbnew.ZONE_FILL_MODE_POLYGONS),
        ('hatched', 1, pcbnew.ZONE_FILL_MODE_HATCH_PATTERN),
    ):
        bad_board = pcbnew.LoadBoard(str(src))
        bad_fp = next(f for f in bad_board.GetFootprints() if f.GetReference() == 'ANT1')
        fz = pcbnew.ZONE(bad_fp)
        fz.SetIsRuleArea(False)
        fz.SetLayer(pcbnew.F_Cu)
        fz.SetNetCode(net_code)
        fz.SetFillMode(fill_mode)
        _add_rect_outline(fz.Outline(), 1_000_000, 1_000_000, 3_000_000, 3_000_000)
        bad_fp.Add(fz)
        bad_path = tmp_path / f'fp_copper_{label}.kicad_pcb'
        assert pcbnew.SaveBoard(str(bad_path), bad_board)
        with pytest.raises(bridge.UnsupportedBoard, match='footprint copper zones'):
            bridge.export_board(bad_path, RULES, 100000)
        assert run([str(engine), 'route-native', str(bad_path), str(tmp_path / f'fp_copper_{label}_out.kicad_pcb'), '--rules', str(rules_path)], check=False).returncode == 2


def test_teardrop_enabled_board_without_copper_pours_refills_and_saves_teardrops(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.BOARD()
    board.Add(pcbnew.NETINFO_ITEM(board, 'SIG', 1))
    for a, b in [((0, 0), (20_000_000, 0)), ((20_000_000, 0), (20_000_000, 10_000_000)),
                 ((20_000_000, 10_000_000), (0, 10_000_000)), ((0, 10_000_000), (0, 0))]:
        edge = pcbnew.PCB_SHAPE(board)
        edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
        edge.SetLayer(pcbnew.Edge_Cuts)
        edge.SetStart(pcbnew.VECTOR2I(*a))
        edge.SetEnd(pcbnew.VECTOR2I(*b))
        edge.SetWidth(50_000)
        board.Add(edge)
    for idx, x in enumerate((4_000_000, 16_000_000), 1):
        fp = pcbnew.FOOTPRINT(board)
        fp.SetReference(f'J{idx}')
        fp.SetPosition(pcbnew.VECTOR2I(x, 5_000_000))
        fp.Reference().SetVisible(False)
        fp.Value().SetVisible(False)
        board.Add(fp)
        pad = pcbnew.PAD(fp)
        pad.SetNumber('1')
        pad.SetAttribute(pcbnew.PAD_ATTRIB_PTH)
        pad.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
        pad.SetSize(pcbnew.VECTOR2I(1_600_000, 1_600_000))
        pad.SetDrillSize(pcbnew.VECTOR2I(800_000, 800_000))
        pad.SetLayerSet(pad.PTHMask())
        pad.SetPosition(pcbnew.VECTOR2I(x, 5_000_000))
        pad.SetNetCode(1)
        pad.SetTeardropsEnabled(True)
        fp.Add(pad)
    src = tmp_path / 'teardrop_pads.kicad_pcb'
    assert pcbnew.SaveBoard(str(src), board)
    assert list(pcbnew.LoadBoard(str(src)).Zones()) == []
    src_bytes = src.read_bytes()
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(RULES))

    out = tmp_path / 'teardrop_routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(src), str(out), '--rules', str(rules_path)], check=False)
    assert res.returncode == 0, res.stderr
    assert src.read_bytes() == src_bytes
    op = json.loads(res.stdout)
    assert op['status'] == 'complete'

    routed = pcbnew.LoadBoard(str(out))
    routed.BuildConnectivity()
    assert routed.GetConnectivity().GetUnconnectedCount(False) == 0
    td_zones = [z for z in routed.Zones() if z.IsTeardropArea()]
    assert len(td_zones) > 0
    assert all(p.GetTeardropsEnabled() for p in routed.GetPads())
    drc = run_native_drc(out, sidecar_source=src).raw
    assert drc['unconnected_items'] == [] and drc['violations'] == []

    # Control: without SetTeardropsEnabled or copper pours, no teardrop zones are generated.
    plain_board = pcbnew.LoadBoard(str(src))
    for p in plain_board.GetPads():
        p.SetTeardropsEnabled(False)
    plain_src = tmp_path / 'plain_pads.kicad_pcb'
    assert pcbnew.SaveBoard(str(plain_src), plain_board)
    plain_out = tmp_path / 'plain_routed.kicad_pcb'
    res_plain = run([str(engine), 'route-native', str(plain_src), str(plain_out), '--rules', str(rules_path)], check=False)
    assert res_plain.returncode == 0, res_plain.stderr
    assert sum(1 for z in pcbnew.LoadBoard(str(plain_out)).Zones() if z.IsTeardropArea()) == 0


def test_scoped_native_refill_respects_teardrop_net_selection(tmp_path, native_board, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.LoadBoard(str(native_board))
    signal_pads = list(board.GetPads())
    obstacle = next(iter(board.GetTracks()))
    obstacle_code = obstacle.GetNetCode()
    obstacle_pads = []
    for pad in signal_pads:
        pad.SetTeardropsEnabled(True)
        fp = pad.GetParentFootprint()
        fp.Reference().SetVisible(False)
        fp.Value().SetVisible(False)
        other = pcbnew.PAD(fp)
        other.SetNumber('2')
        other.SetAttribute(pad.GetAttribute())
        other.SetShape(pad.GetShape())
        other.SetSize(pad.GetSize(pcbnew.F_Cu))
        other.SetLayerSet(pad.GetLayerSet())
        other.SetPosition(pcbnew.VECTOR2I(pad.GetPosition().x, 4_000_000))
        other.SetNetCode(obstacle_code)
        other.SetTeardropsEnabled(True)
        fp.Add(other)
        obstacle_pads.append(other)
    obstacle.SetStart(obstacle_pads[0].GetPosition())
    obstacle.SetEnd(obstacle_pads[1].GetPosition())
    assert pcbnew.SaveBoard(str(native_board), board)
    original = native_board.read_bytes()
    assert not list(board.Zones())
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(RULES))

    def route(name, *filters):
        dest = tmp_path / name
        dest.mkdir()
        output = dest / 'board.kicad_pcb'
        result = run([str(engine), 'route-native', str(native_board), str(output),
                      '--rules', str(rules_path), *filters], check=False)
        return result, output

    def teardrop_nets(output):
        saved = pcbnew.LoadBoard(str(output))
        return {z.GetNetname() for z in saved.Zones() if z.IsTeardropArea()}

    whole, whole_board = route('whole')
    assert whole.returncode == 0, whole.stderr
    assert teardrop_nets(whole_board) == {'SIGNAL', 'OBSTACLE'}
    saved = pcbnew.LoadBoard(str(whole_board))
    codes = {'SIGNAL': 31, 'OBSTACLE': 52}
    measured = bridge._refilled_copper(saved, [0, 0], codes)
    assert {g['net'] for g in measured['teardrops']} == {31, 52}
    with pytest.raises(bridge.NativeValidationError, match='unexpected refill teardrop net'):
        bridge._refilled_copper(saved, [0, 0], {'SIGNAL': 31})

    scoped, refused = route('scoped', '--nets', 'SIGNAL')
    assert scoped.returncode == 2, scoped.stdout
    assert 'teardrop' in scoped.stdout and 'OBSTACLE' in scoped.stdout
    assert not list(refused.parent.iterdir())
    assert native_board.read_bytes() == original

    for pad in obstacle_pads:
        pad.SetTeardropsEnabled(False)
    assert pcbnew.SaveBoard(str(native_board), board)
    permitted, permitted_board = route('selected-only', '--nets', '!OBSTACLE')
    assert permitted.returncode == 0, permitted.stderr
    assert teardrop_nets(permitted_board) == {'SIGNAL'}


def _assert_fail_closed_export_apply_and_cli(run, engine, board_path: Path, rules: dict, rules_path: Path,
                                             out_dir: Path, tag: str, match: str):
    with pytest.raises(bridge.UnsupportedBoard, match=match):
        bridge.export_snapshot(board_path, rules=rules)
    req_bytes = json.dumps({'bounds': {'min': [0, 0], 'max': [20_000_000, 20_000_000]}}).encode('utf-8')
    plan = {
        'version': bridge.RESULT_VERSION,
        'source_id': hashlib.sha256(board_path.read_bytes()).hexdigest(),
        'request_sha256': hashlib.sha256(req_bytes).hexdigest(),
        'status': 'complete',
        'added_tracks': [],
        'added_vias': [],
        'removed_track_ids': [],
        'expanded_states': 0,
        'work_used': 0,
    }
    apply_out = out_dir / f'{tag}_apply.kicad_pcb'
    with pytest.raises(bridge.UnsupportedBoard, match=match):
        bridge.apply_plan(board_path, plan, apply_out, expected_request=req_bytes)
    assert not apply_out.exists()
    cli_out = out_dir / f'{tag}_cli.kicad_pcb'
    res = run([str(engine), 'route-native', str(board_path), str(cli_out), '--rules', str(rules_path)], check=False)
    assert res.returncode == 2, (tag, res.stdout, res.stderr)
    assert not cli_out.exists()


def _make_mask_probe_board(path: Path, *, mask_min_width: int, mask_to_copper: int):
    board = pcbnew.BOARD()
    board.SetCopperLayerCount(2)
    ds = board.GetDesignSettings()
    ds.m_SolderMaskMinWidth = mask_min_width
    ds.m_SolderMaskToCopperClearance = mask_to_copper
    board.Add(pcbnew.NETINFO_ITEM(board, 'SIG', 1))
    board.Add(pcbnew.NETINFO_ITEM(board, 'GND', 2))
    for a, b in [((0, 0), (20_000_000, 0)), ((20_000_000, 0), (20_000_000, 20_000_000)),
                 ((20_000_000, 20_000_000), (0, 20_000_000)), ((0, 20_000_000), (0, 0))]:
        edge = pcbnew.PCB_SHAPE(board)
        edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
        edge.SetLayer(pcbnew.Edge_Cuts)
        edge.SetStart(pcbnew.VECTOR2I(*a))
        edge.SetEnd(pcbnew.VECTOR2I(*b))
        edge.SetWidth(50_000)
        board.Add(edge)
    for idx, (x, y, net_code) in enumerate([(5_000_000, 10_000_000, 1), (15_000_000, 10_000_000, 1),
                                            (10_000_000, 12_000_000, 2)], 1):
        fp = pcbnew.FOOTPRINT(board)
        fp.SetReference(f'J{idx}')
        fp.SetPosition(pcbnew.VECTOR2I(x, y))
        fp.Reference().SetVisible(False)
        fp.Value().SetVisible(False)
        board.Add(fp)
        pad = pcbnew.PAD(fp)
        pad.SetNumber('1')
        pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        pad.SetShape(pcbnew.PAD_SHAPE_RECT)
        pad.SetSize(pcbnew.VECTOR2I(1_000_000, 1_000_000))
        pad.SetPosition(pcbnew.VECTOR2I(x, y))
        ls = pcbnew.LSET()
        ls.AddLayer(pcbnew.F_Cu)
        ls.AddLayer(pcbnew.F_Mask)
        pad.SetLayerSet(ls)
        pad.SetNetCode(net_code)
        fp.Add(pad)
    assert pcbnew.SaveBoard(str(path), board)
    return path
@pytest.mark.parametrize('mask_layer', [pcbnew.F_Mask, pcbnew.B_Mask])
@pytest.mark.parametrize('mask_rules_active', [False, True])
def test_solder_mask_pcb_field_fail_closed_and_positive_controls(
        tmp_path, guarded_cli, mask_layer, mask_rules_active):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    rules = {'width_nm': 250_000, 'clearance_nm': 250_000, 'grid_nm': 250_000, 'edge_clearance_nm': 500_000}
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(rules))
    mw = 100_000 if mask_rules_active else 0
    mc = 250_000 if mask_rules_active else 0

    src = _make_mask_probe_board(tmp_path / 'field_vis.kicad_pcb', mask_min_width=mw, mask_to_copper=mc)
    board = pcbnew.LoadBoard(str(src))
    g1 = next(fp for fp in board.GetFootprints() if fp.GetReference() == 'J3')
    ref = g1.Reference()
    ref.SetLayer(mask_layer)
    if mask_layer == pcbnew.B_Mask:
        ref.SetMirrored(True)
    ref.SetPosition(pcbnew.VECTOR2I(10_000_000, 11_000_000))
    ref.SetTextSize(pcbnew.VECTOR2I(3_000_000, 3_000_000))
    ref.SetTextThickness(500_000)
    ref.SetVisible(True)
    assert pcbnew.SaveBoard(str(src), board)
    _assert_fail_closed_export_apply_and_cli(
        run, engine, src, rules, rules_path, tmp_path,
        f'field_{mask_layer}_{mask_rules_active}', 'footprint solder-mask fields',
    )

    # Positive control 1: invisible PCB_FIELD on solder mask does not emit an aperture and routes cleanly.
    invis_src = tmp_path / 'field_invis.kicad_pcb'
    ref.SetVisible(False)
    assert pcbnew.SaveBoard(str(invis_src), board)
    bridge.export_snapshot(invis_src, rules=rules)
    invis_out = tmp_path / 'field_invis_routed.kicad_pcb'
    res_invis = run([str(engine), 'route-native', str(invis_src), str(invis_out), '--rules', str(rules_path)], check=False)
    assert res_invis.returncode == 0, res_invis.stderr
    drc_invis = bridge.native_violations(invis_out, tmp_path / 'field_invis_drc.json')
    assert drc_invis['unconnected_items'] == [] and drc_invis['violations'] == []

    # Positive control 2: visible PCB_FIELD on solder mask when footprint allows solder-mask bridges.
    bridge_src = tmp_path / 'field_bridge.kicad_pcb'
    ref.SetVisible(True)
    g1.SetAllowSolderMaskBridges(True)
    assert pcbnew.SaveBoard(str(bridge_src), board)
    bridge.export_snapshot(bridge_src, rules=rules)
    bridge_out = tmp_path / 'field_bridge_routed.kicad_pcb'
    res_bridge = run([str(engine), 'route-native', str(bridge_src), str(bridge_out), '--rules', str(rules_path)], check=False)
    assert res_bridge.returncode == 0, res_bridge.stderr
    drc_bridge = bridge.native_violations(bridge_out, tmp_path / 'field_bridge_drc.json')
    assert drc_bridge['unconnected_items'] == [] and drc_bridge['violations'] == []
@pytest.mark.parametrize('mask_layer,layer_name', [(pcbnew.F_Mask, 'F.Mask'), (pcbnew.B_Mask, 'B.Mask')])
def test_solder_mask_non_shape_drawings_and_arc_poly_fail_closed_with_zero_mask_rules(
        tmp_path, guarded_cli, mask_layer, layer_name):
    import base64
    import struct
    import zlib

    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    rules = {'width_nm': 250_000, 'clearance_nm': 250_000, 'grid_nm': 250_000, 'edge_clearance_nm': 500_000}
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(rules))
    base_src = _make_mask_probe_board(tmp_path / 'base.kicad_pcb', mask_min_width=0, mask_to_copper=0)

    # 1. PCB_DIM_ALIGNED on F.Mask/B.Mask with mask_rules_active=False must fail closed.
    dim_src = tmp_path / f'dim_{layer_name}.kicad_pcb'
    dim_board = pcbnew.LoadBoard(str(base_src))
    dim = pcbnew.PCB_DIM_ALIGNED(dim_board)
    dim.SetLayer(mask_layer)
    dim.SetStart(pcbnew.VECTOR2I(10_000_000, 9_500_000))
    dim.SetEnd(pcbnew.VECTOR2I(10_000_000, 12_500_000))
    dim_board.Add(dim)
    assert pcbnew.SaveBoard(str(dim_src), dim_board)
    _assert_fail_closed_export_apply_and_cli(
        run, engine, dim_src, rules, rules_path, tmp_path, f'dim_{layer_name}', 'non-shape graphics',
    )

    # 2. PCB_REFERENCE_IMAGE on F.Mask/B.Mask with mask_rules_active=False must fail closed.
    def _png_chunk(tag: bytes, data: bytes) -> bytes:
        return struct.pack('>I', len(data)) + tag + data + struct.pack('>I', zlib.crc32(tag + data) & 0xffffffff)

    png_bytes = (
        b'\x89PNG\r\n\x1a\n'
        + _png_chunk(b'IHDR', struct.pack('>IIBBBBB', 1, 1, 8, 2, 0, 0, 0))
        + _png_chunk(b'IDAT', zlib.compress(b'\x00\xff\x00\x00'))
        + _png_chunk(b'IEND', b'')
    )
    img_b64 = base64.b64encode(png_bytes).decode('ascii')
    img_src = tmp_path / f'refimg_{layer_name}.kicad_pcb'
    img_sexpr = (
        f'  (image\n    (at 10 11)\n    (layer "{layer_name}")\n'
        f'    (uuid "{uuid.uuid4()}")\n    (data "{img_b64}")\n  )\n'
    )
    img_src.write_text(base_src.read_text().replace('\n)', '\n' + img_sexpr + ')'))
    assert any(type(d) is pcbnew.PCB_REFERENCE_IMAGE and d.GetLayer() == mask_layer
               for d in pcbnew.LoadBoard(str(img_src)).GetDrawings())
    _assert_fail_closed_export_apply_and_cli(
        run, engine, img_src, rules, rules_path, tmp_path, f'refimg_{layer_name}', 'non-shape graphics',
    )

    # 3. SHAPE_T_POLY with curved arcs on F.Mask/B.Mask must fail closed in export and apply_plan.
    arc_poly_src = tmp_path / f'arc_poly_{layer_name}.kicad_pcb'
    arc_poly_sexpr = (
        f'  (gr_poly\n    (pts (xy 8 8) (xy 10 8) (arc (start 10 8) (mid 11 9) (end 10 10)) (xy 8 10))\n'
        f'    (stroke (width 0.1) (type solid))\n    (fill yes)\n    (layer "{layer_name}")\n  )\n'
    )
    arc_poly_src.write_text(base_src.read_text().replace('\n)', '\n' + arc_poly_sexpr + ')'))
    _assert_fail_closed_export_apply_and_cli(
        run, engine, arc_poly_src, rules, rules_path, tmp_path, f'arc_poly_{layer_name}', 'curved arc polygon',
    )


@pytest.mark.parametrize('case', [
    'board_f_rect', 'board_f_poly', 'board_f_segment', 'board_f_text',
    'board_b_rect', 'fp_b_rect', 'fp_b_text',
])
def test_solder_mask_zero_to_copper_shape_and_text_detour_and_drc(tmp_path, guarded_cli, case):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    rules = {'width_nm': 250_000, 'clearance_nm': 250_000, 'grid_nm': 250_000, 'edge_clearance_nm': 500_000}
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(rules))
    src = _make_mask_probe_board(tmp_path / f'{case}.kicad_pcb', mask_min_width=0, mask_to_copper=0)
    board = pcbnew.LoadBoard(str(src))
    is_b = '_b_' in case
    if is_b:
        b_ls = pcbnew.LSET()
        b_ls.AddLayer(pcbnew.B_Cu)
        b_ls.AddLayer(pcbnew.B_Mask)
        for fp in board.GetFootprints():
            for p in fp.Pads():
                p.SetLayerSet(b_ls)
    g1 = next(fp for fp in board.GetFootprints() if fp.GetReference() == 'J3')
    mask_layer = pcbnew.B_Mask if is_b else pcbnew.F_Mask
    owner = g1 if case.startswith('fp_') else board
    if case.endswith('_rect'):
        s = pcbnew.PCB_SHAPE(owner)
        s.SetLayer(mask_layer)
        s.SetShape(pcbnew.SHAPE_T_RECT)
        s.SetFilled(True)
        s.SetWidth(0)
        s.SetStart(pcbnew.VECTOR2I(9_000_000, 9_500_000))
        s.SetEnd(pcbnew.VECTOR2I(11_000_000, 12_500_000))
        owner.Add(s)
    elif case.endswith('_poly'):
        s = pcbnew.PCB_SHAPE(owner)
        s.SetLayer(mask_layer)
        s.SetShape(pcbnew.SHAPE_T_POLY)
        s.SetFilled(True)
        s.SetWidth(0)
        ps = s.GetPolyShape()
        oi = ps.NewOutline()
        for px, py in [(9_000_000, 9_500_000), (11_000_000, 9_500_000),
                       (11_000_000, 12_500_000), (9_000_000, 12_500_000)]:
            ps.Append(px, py, oi)
        owner.Add(s)
    elif case.endswith('_segment'):
        s = pcbnew.PCB_SHAPE(owner)
        s.SetLayer(mask_layer)
        s.SetShape(pcbnew.SHAPE_T_SEGMENT)
        s.SetStart(pcbnew.VECTOR2I(10_000_000, 9_500_000))
        s.SetEnd(pcbnew.VECTOR2I(10_000_000, 12_500_000))
        s.SetWidth(1_000_000)
        owner.Add(s)
    else:
        t = pcbnew.PCB_TEXT(owner)
        t.SetLayer(mask_layer)
        t.SetText('MASK')
        t.SetPosition(pcbnew.VECTOR2I(10_000_000, 11_000_000))
        t.SetTextSize(pcbnew.VECTOR2I(2_000_000, 3_000_000))
        t.SetTextThickness(400_000)
        if is_b:
            t.SetMirrored(True)
        owner.Add(t)
    assert pcbnew.SaveBoard(str(src), board)
    out = tmp_path / f'{case}_routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(src), str(out), '--rules', str(rules_path)], check=False)
    assert res.returncode == 0, (case, res.stdout, res.stderr)
    drc = run_native_drc(out, sidecar_source=src).raw
    assert drc['unconnected_items'] == [] and drc['violations'] == [], (case, drc)


@pytest.mark.parametrize('layer', [pcbnew.F_Cu, pcbnew.F_Mask], ids=['copper', 'mask'])
def test_native_nearly_complete_arc_detours_and_reopens(tmp_path, guarded_cli, layer):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    src = _make_mask_probe_board(tmp_path / 'arc.kicad_pcb', mask_min_width=0, mask_to_copper=0)
    board = pcbnew.LoadBoard(str(src))
    arc = pcbnew.PCB_SHAPE(board)
    arc.SetLayer(layer)
    arc.SetShape(pcbnew.SHAPE_T_ARC)
    arc.SetArcGeometry(pcbnew.VECTOR2I(11_600_000, 10_900_300),
                       pcbnew.VECTOR2I(8_400_000, 10_900_900),
                       pcbnew.VECTOR2I(11_599_999, 10_899_000))
    arc.SetWidth(200_000)
    if layer == pcbnew.F_Cu:
        arc.SetNetCode(board.FindNet('GND').GetNetCode())
    board.Add(arc)
    assert pcbnew.SaveBoard(str(src), board)
    rules = {'width_nm': 250_000, 'clearance_nm': 250_000, 'grid_nm': 250_000,
             'edge_clearance_nm': 500_000}
    key = 'graphics' if layer == pcbnew.F_Cu else 'mask_apertures'
    snapshot = bridge.export_board(src, rules, 100000)
    assert any(item['shape']['kind'] == 'arc' for item in snapshot[key])
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(rules))
    before = run_native_drc(src, sidecar_source=src).raw
    assert len(before['unconnected_items']) == 1 and before['violations'] == []
    out = tmp_path / 'routed.kicad_pcb'
    done = run([str(engine), 'route-native', str(src), str(out), '--rules', str(rules_path)], check=False)
    assert done.returncode == 0, (done.stdout, done.stderr)
    saved = pcbnew.LoadBoard(str(out))
    assert any(track.GetStart().y != track.GetEnd().y for track in saved.GetTracks())
    after = run_native_drc(out, sidecar_source=src).raw
    assert after['unconnected_items'] == [] and after['violations'] == []


def test_native_new_stroke_anchors_into_locked_circular_arc(tmp_path, guarded_cli):
    from tests.e2e_rust_router.kicad_verify import BoardBuilder

    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = BoardBuilder(seed=2309)
    board.set_rect_outline(-4_000_000, -4_000_000, 4_000_000, 4_000_000)
    start, mid, end = (1_999_326, 343), (-2_000_674, 1_158), (1_999_325, -1_287)
    for ref, at, diameter in [('J1', start, 200_000), ('J2', (499_326, 2_000_753), 40_000)]:
        fp = board.add_footprint(ref, at)
        board.add_pad(fp, '1', 'SIG', at, size_nm=(diameter, diameter), shape=pcbnew.PAD_SHAPE_CIRCLE)
    arc = board.add_arc('SIG', start, mid, end, 20_000, locked=True)
    src = board.save(tmp_path / 'input').pcb_path
    original = src.read_bytes()
    before = run_native_drc(src, sidecar_source=src).raw
    assert len(before['unconnected_items']) == 1
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps({'width_nm': 250_000, 'clearance_nm': 250_000,
                                     'grid_nm': 100_000, 'edge_clearance_nm': 500_000}))
    out = tmp_path / 'routed.kicad_pcb'
    done = run([str(engine), 'route-native', str(src), str(out), '--rules', str(rules_path)], check=False)
    assert done.returncode == 0, (done.stdout, done.stderr)
    assert src.read_bytes() == original
    after = run_native_drc(out, sidecar_source=src).raw
    assert after['unconnected_items'] == []
    # The source arc is narrower than its project rule. Preserve its native
    # finding and its exact copper while attaching the open pad to its sweep.
    assert Counter(v['type'] for v in before['violations']) == {'track_width': 1}
    assert after['violations'] == before['violations']
    saved = pcbnew.LoadBoard(str(out))
    saved.BuildConnectivity()
    saved_arc, = [t for t in saved.GetTracks() if t.GetClass() == 'PCB_ARC']
    assert (bridge.item_id(saved_arc), saved_arc.GetWidth(), saved_arc.IsLocked()) == (
        bridge.item_id(arc), 20_000, True)
    assert [bridge.point(get()) for get in (saved_arc.GetStart, saved_arc.GetMid, saved_arc.GetEnd)] == [
        list(start), list(mid), list(end)]
    neighbors = list(saved.GetConnectivity().GetConnectedTracks(saved_arc))
    assert any(t.GetClass() == 'PCB_TRACK' for t in neighbors)


def test_solder_mask_expansion_zero_to_copper_detour_and_drc(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    rules = {'width_nm': 250_000, 'clearance_nm': 250_000, 'grid_nm': 250_000, 'edge_clearance_nm': 500_000}
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(rules))
    src = _make_mask_probe_board(tmp_path / 'mask_exp.kicad_pcb', mask_min_width=0, mask_to_copper=0)
    board = pcbnew.LoadBoard(str(src))
    ds = board.GetDesignSettings()
    ds.m_SolderMaskExpansion = 350_000
    g1 = next(fp for fp in board.GetFootprints() if fp.GetReference() == 'J3')
    g1.SetPosition(pcbnew.VECTOR2I(10_000_000, 10_950_000))
    next(iter(g1.Pads())).SetPosition(pcbnew.VECTOR2I(10_000_000, 10_950_000))
    # Also verify PCB_SHAPE mask aperture exports expansion_nm=350_000 while PCB_TEXT keeps 0.
    s = pcbnew.PCB_SHAPE(board)
    s.SetLayer(pcbnew.F_Mask)
    s.SetShape(pcbnew.SHAPE_T_RECT)
    s.SetFilled(True)
    s.SetWidth(0)
    s.SetStart(pcbnew.VECTOR2I(14_000_000, 14_000_000))
    s.SetEnd(pcbnew.VECTOR2I(16_000_000, 15_000_000))
    board.Add(s)
    t = pcbnew.PCB_TEXT(board)
    t.SetLayer(pcbnew.F_Mask)
    t.SetText('T')
    t.SetPosition(pcbnew.VECTOR2I(15_000_000, 17_000_000))
    t.SetTextSize(pcbnew.VECTOR2I(500_000, 500_000))
    t.SetTextThickness(100_000)
    board.Add(t)
    assert pcbnew.SaveBoard(str(src), board)

    snap = bridge.export_snapshot(src, rules=rules)
    shape_exps = {ma['shape']['kind']: ma.get('expansion_nm', 0) for ma in snap['mask_apertures']}
    assert shape_exps['polygon'] == 350_000
    assert shape_exps['segment'] == 0

    out = tmp_path / 'mask_exp_routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(src), str(out), '--rules', str(rules_path)], check=False)
    assert res.returncode == 0, (res.stdout, res.stderr)
    drc = run_native_drc(out, sidecar_source=src).raw
    assert drc['unconnected_items'] == [] and drc['violations'] == [], drc


@pytest.mark.parametrize('pad_margin,expected', [(None, 900_000), (450_000, 450_000), (0, 0)])
def test_local_mask_margin_precedence_and_native_route(tmp_path, guarded_cli, pad_margin, expected):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    src = _make_mask_probe_board(tmp_path / 'local.kicad_pcb', mask_min_width=0, mask_to_copper=0)
    board = pcbnew.LoadBoard(str(src))
    obstacle = next(fp for fp in board.GetFootprints() if fp.GetReference() == 'J3')
    obstacle.SetPosition(pcbnew.VECTOR2I(10_000_000, 10_950_000))
    obstacle.SetLocalSolderMaskMargin(900_000)
    pad = next(iter(obstacle.Pads()))
    if pad_margin is not None:
        pad.SetLocalSolderMaskMargin(pad_margin)
    assert pcbnew.SaveBoard(str(src), board)
    snap = bridge.export_snapshot(src)
    assert snap['board_design_settings']['pad_mask_expansion_nm'] == {bridge.item_id(pad): expected}
    out = tmp_path / 'routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(src), str(out)], check=False)
    assert res.returncode == 0, (res.stdout, res.stderr)
    loaded = pcbnew.LoadBoard(str(out))
    final = next(fp for fp in loaded.GetFootprints() if fp.GetReference() == 'J3')
    assert final.GetLocalSolderMaskMargin() == 900_000
    assert next(iter(final.Pads())).GetLocalSolderMaskMargin() == pad_margin
    drc = run_native_drc(out, sidecar_source=src).raw
    assert drc['unconnected_items'] == [] and drc['violations'] == [], drc


def test_solder_mask_allow_bridges_in_fps_and_unrepresented_mask_gaps_fail_closed(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    rules = {'width_nm': 250_000, 'clearance_nm': 250_000, 'grid_nm': 250_000, 'edge_clearance_nm': 500_000}
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(rules))
    base_src = _make_mask_probe_board(tmp_path / 'base_gaps.kicad_pcb', mask_min_width=0, mask_to_copper=0)

    # 1. m_AllowSoldermaskBridgesInFPs=True does NOT bypass fp visible PCB_FIELD or fp F.Mask shape checks.
    fp_bridges_src = tmp_path / 'allow_in_fps_field.kicad_pcb'
    b1 = pcbnew.LoadBoard(str(base_src))
    b1.GetDesignSettings().m_AllowSoldermaskBridgesInFPs = True
    g1 = next(fp for fp in b1.GetFootprints() if fp.GetReference() == 'J3')
    ref = g1.Reference()
    ref.SetLayer(pcbnew.F_Mask)
    ref.SetPosition(pcbnew.VECTOR2I(10_000_000, 11_000_000))
    ref.SetTextSize(pcbnew.VECTOR2I(2_000_000, 2_000_000))
    ref.SetTextThickness(300_000)
    ref.SetVisible(True)
    assert pcbnew.SaveBoard(str(fp_bridges_src), b1)
    _assert_fail_closed_export_apply_and_cli(
        run, engine, fp_bridges_src, rules, rules_path, tmp_path, 'allow_in_fps_field', 'footprint solder-mask fields',
    )

    ref.SetVisible(False)
    ms = pcbnew.PCB_SHAPE(g1)
    ms.SetLayer(pcbnew.F_Mask)
    ms.SetShape(pcbnew.SHAPE_T_RECT)
    ms.SetFilled(True)
    ms.SetWidth(0)
    ms.SetStart(pcbnew.VECTOR2I(9_000_000, 9_500_000))
    ms.SetEnd(pcbnew.VECTOR2I(11_000_000, 12_500_000))
    g1.Add(ms)
    fp_shape_src = tmp_path / 'allow_in_fps_shape.kicad_pcb'
    assert pcbnew.SaveBoard(str(fp_shape_src), b1)
    fp_shape_out = tmp_path / 'allow_in_fps_shape_routed.kicad_pcb'
    res_fp = run([str(engine), 'route-native', str(fp_shape_src), str(fp_shape_out), '--rules', str(rules_path)], check=False)
    assert res_fp.returncode == 0, (res_fp.stdout, res_fp.stderr)
    drc_fp = bridge.native_violations(fp_shape_out, tmp_path / 'allow_in_fps_drc.json')
    assert drc_fp['unconnected_items'] == [] and drc_fp['violations'] == [], drc_fp

    # 2. Copper PCB_SHAPE.SetHasSolderMask(True) and PCB_SHAPE.SetLocalSolderMaskMargin fail closed.
    b2 = pcbnew.LoadBoard(str(base_src))
    cu_sm = pcbnew.PCB_SHAPE(b2)
    cu_sm.SetLayer(pcbnew.F_Cu)
    cu_sm.SetShape(pcbnew.SHAPE_T_RECT)
    cu_sm.SetFilled(True)
    cu_sm.SetStart(pcbnew.VECTOR2I(9_000_000, 5_000_000))
    cu_sm.SetEnd(pcbnew.VECTOR2I(11_000_000, 6_000_000))
    cu_sm.SetHasSolderMask(True)
    b2.Add(cu_sm)
    cu_sm_src = tmp_path / 'cu_has_sm.kicad_pcb'
    assert pcbnew.SaveBoard(str(cu_sm_src), b2)
    _assert_fail_closed_export_apply_and_cli(
        run, engine, cu_sm_src, rules, rules_path, tmp_path, 'cu_has_sm', 'solder-mask openings',
    )

    b3 = pcbnew.LoadBoard(str(base_src))
    next(fp for fp in b3.GetFootprints() if fp.GetReference() == 'J3').Pads()[0].SetLocalSolderMaskMargin(0)
    ms_local_src = tmp_path / 'pad_zero_sm_margin.kicad_pcb'
    assert pcbnew.SaveBoard(str(ms_local_src), b3)
    zero_snapshot = bridge.export_snapshot(ms_local_src, rules=rules)
    assert list(zero_snapshot['board_design_settings']['pad_mask_expansion_nm'].values()) == [0]

    # 3. Untented via / m_TentViasFront=False / mismatched pad mask layer / degenerate 3-collinear gr_poly fail closed.
    b4 = pcbnew.LoadBoard(str(base_src))
    b4.GetDesignSettings().m_TentViasFront = False
    tent_src = tmp_path / 'untented_board.kicad_pcb'
    assert pcbnew.SaveBoard(str(tent_src), b4)
    _assert_fail_closed_export_apply_and_cli(
        run, engine, tent_src, rules, rules_path, tmp_path, 'untented_board', 'untented vias',
    )

    b5 = pcbnew.LoadBoard(str(base_src))
    v = pcbnew.PCB_VIA(b5)
    v.SetPosition(pcbnew.VECTOR2I(3_000_000, 3_000_000))
    v.SetWidth(600_000)
    v.SetDrill(300_000)
    v.SetNetCode(2)
    v.SetFrontTentingMode(pcbnew.TENTING_MODE_NOT_TENTED)
    b5.Add(v)
    via_untent_src = tmp_path / 'via_untented.kicad_pcb'
    assert pcbnew.SaveBoard(str(via_untent_src), b5)
    _assert_fail_closed_export_apply_and_cli(
        run, engine, via_untent_src, rules, rules_path, tmp_path, 'via_untented', 'untented vias',
    )

    b6 = pcbnew.LoadBoard(str(base_src))
    bad_pad = next(fp for fp in b6.GetFootprints() if fp.GetReference() == 'J3').Pads()[0]
    bad_ls = pcbnew.LSET()
    bad_ls.AddLayer(pcbnew.F_Cu)
    bad_ls.AddLayer(pcbnew.B_Mask)
    bad_pad.SetLayerSet(bad_ls)
    bad_pad_src = tmp_path / 'pad_mismatch_mask.kicad_pcb'
    assert pcbnew.SaveBoard(str(bad_pad_src), b6)
    _assert_fail_closed_export_apply_and_cli(
        run, engine, bad_pad_src, rules, rules_path, tmp_path, 'pad_mismatch_mask', 'must match its copper layer',
    )

    collinear_src = tmp_path / 'collinear_fmask_poly.kicad_pcb'
    collinear_sexpr = (
        '  (gr_poly\n    (pts (xy 1 1) (xy 2 1) (xy 3 1))\n'
        '    (stroke (width 0.1) (type solid))\n    (fill yes)\n    (layer "F.Mask")\n  )\n'
    )
    collinear_src.write_text(base_src.read_text().replace('\n)', '\n' + collinear_sexpr + ')'))
    _assert_fail_closed_export_apply_and_cli(
        run, engine, collinear_src, rules, rules_path, tmp_path, 'collinear_poly', 'empty polygon graphic',
    )

    # 4. NPTH with UnplatedHoleMask() and m_SolderMaskExpansion=450k exports mask apertures and routes DRC-clean.
    b7 = pcbnew.LoadBoard(str(base_src))
    b7.GetDesignSettings().m_SolderMaskExpansion = 450_000
    mh_fp = pcbnew.FOOTPRINT(b7)
    mh_fp.SetReference('MH1')
    mh_fp.SetPosition(pcbnew.VECTOR2I(10_000_000, 10_000_000))
    mh_fp.Reference().SetVisible(False)
    mh_fp.Value().SetVisible(False)
    b7.Add(mh_fp)
    mh = pcbnew.PAD(mh_fp)
    mh.SetNumber('1')
    mh.SetAttribute(pcbnew.PAD_ATTRIB_NPTH)
    mh.SetLayerSet(mh.UnplatedHoleMask())
    mh.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
    mh.SetSize(pcbnew.VECTOR2I(400_000, 400_000))
    mh.SetDrillShape(pcbnew.PAD_DRILL_SHAPE_CIRCLE)
    mh.SetDrillSize(pcbnew.VECTOR2I(400_000, 400_000))
    mh.SetPosition(mh_fp.GetPosition())
    mh_fp.Add(mh)
    npth_src = tmp_path / 'npth_mask.kicad_pcb'
    assert pcbnew.SaveBoard(str(npth_src), b7)
    npth_snap = bridge.export_snapshot(npth_src, rules=rules)
    assert sorted(ma['layer'] for ma in npth_snap['mask_apertures']) == ['B.Mask', 'F.Mask']
    assert all(ma.get('expansion_nm') == 450_000 for ma in npth_snap['mask_apertures'])
    npth_out = tmp_path / 'npth_mask_routed.kicad_pcb'
    res_npth = run([str(engine), 'route-native', str(npth_src), str(npth_out), '--rules', str(rules_path)], check=False)
    assert res_npth.returncode == 0, (res_npth.stdout, res_npth.stderr)
    drc_npth = bridge.native_violations(npth_out, tmp_path / 'npth_mask_drc.json')
    assert drc_npth['unconnected_items'] == [] and drc_npth['violations'] == [], drc_npth


def test_native_diff_pair_zero_mask_rules_and_expansion_detour_drc(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)

    def _make_dp_board(path: Path, *, expansion_nm: int):
        board = pcbnew.BOARD()
        board.SetCopperLayerCount(2)
        ds = board.GetDesignSettings()
        ds.m_SolderMaskExpansion = expansion_nm
        ds.m_SolderMaskMinWidth = 0
        ds.m_SolderMaskToCopperClearance = 0
        board.Add(pcbnew.NETINFO_ITEM(board, 'DP_P', 1))
        board.Add(pcbnew.NETINFO_ITEM(board, 'DP_N', 2))
        board.Add(pcbnew.NETINFO_ITEM(board, 'GND', 3))
        for a, b in [((0, 0), (40_000_000, 0)), ((40_000_000, 0), (40_000_000, 30_000_000)),
                     ((40_000_000, 30_000_000), (0, 30_000_000)), ((0, 30_000_000), (0, 0))]:
            edge = pcbnew.PCB_SHAPE(board)
            edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
            edge.SetLayer(pcbnew.Edge_Cuts)
            edge.SetStart(pcbnew.VECTOR2I(*a))
            edge.SetEnd(pcbnew.VECTOR2I(*b))
            edge.SetWidth(50_000)
            board.Add(edge)
        ls = pcbnew.LSET()
        ls.AddLayer(pcbnew.F_Cu)
        ls.AddLayer(pcbnew.F_Mask)
        pad_dy = 1_000_000 if expansion_nm > 0 else 300_000
        for idx, (x, y, nc) in enumerate([
            (8_000_000, 15_000_000 - pad_dy, 1), (8_000_000, 15_000_000 + pad_dy, 2),
            (32_000_000, 15_000_000 - pad_dy, 1), (32_000_000, 15_000_000 + pad_dy, 2),
        ], 1):
            fp = pcbnew.FOOTPRINT(board)
            fp.SetReference(f'D{idx}')
            fp.SetPosition(pcbnew.VECTOR2I(x, y))
            fp.Reference().SetVisible(False)
            fp.Value().SetVisible(False)
            board.Add(fp)
            p = pcbnew.PAD(fp)
            p.SetNumber('1')
            p.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
            p.SetLayerSet(ls)
            p.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
            p.SetSize(pcbnew.VECTOR2I(350_000, 350_000))
            p.SetPosition(fp.GetPosition())
            p.SetNetCode(nc)
            fp.Add(p)
        gnd_fp = pcbnew.FOOTPRINT(board)
        gnd_fp.SetReference('G1')
        gnd_fp.SetPosition(pcbnew.VECTOR2I(20_000_000, 15_000_000 if expansion_nm > 0 else 18_000_000))
        gnd_fp.Reference().SetVisible(False)
        gnd_fp.Value().SetVisible(False)
        board.Add(gnd_fp)
        gp = pcbnew.PAD(gnd_fp)
        gp.SetNumber('1')
        gp.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        gp.SetLayerSet(ls)
        gp.SetShape(pcbnew.PAD_SHAPE_RECT)
        gp.SetSize(pcbnew.VECTOR2I(400_000, 400_000))
        gp.SetPosition(gnd_fp.GetPosition())
        gp.SetNetCode(3)
        gnd_fp.Add(gp)
        if expansion_nm == 0:
            # 1) F.Mask rect bridging GND & centerline; 2) empty F.Mask rect along centerline (self-bridge hazard).
            for (x0, y0, x1, y1) in [
                (15_000_000, 14_000_000, 17_000_000, 18_500_000),
                (23_000_000, 14_200_000, 25_000_000, 15_800_000),
            ]:
                ms = pcbnew.PCB_SHAPE(board)
                ms.SetLayer(pcbnew.F_Mask)
                ms.SetShape(pcbnew.SHAPE_T_RECT)
                ms.SetFilled(True)
                ms.SetWidth(0)
                ms.SetStart(pcbnew.VECTOR2I(x0, y0))
                ms.SetEnd(pcbnew.VECTOR2I(x1, y1))
                board.Add(ms)
        assert pcbnew.SaveBoard(str(path), board)
        pro_path = path.with_suffix('.kicad_pro')
        pro_path.write_text(json.dumps({
            'meta': {'filename': pro_path.name, 'version': 1},
            'board': {'design_settings': {'rules': {
                'solder_mask_bridge': 'error',
                'solder_mask_expansion': expansion_nm / 1_000_000.0,
                'solder_mask_min_width': 0.0,
                'solder_mask_to_copper_clearance': 0.0,
            }}},
            'net_settings': {
                'classes': [
                    {'name': 'Default', 'clearance': 0.2, 'track_width': 0.25,
                     'via_diameter': 0.6, 'via_drill': 0.3},
                    {'name': 'DIFF', 'clearance': 0.2, 'track_width': 0.25,
                     'diff_pair_width': 0.25, 'diff_pair_gap': 0.35,
                     'diff_pair_via_gap': 0.25, 'via_diameter': 0.6, 'via_drill': 0.3},
                ],
                'netclass_assignments': {'DP_P': ['DIFF'], 'DP_N': ['DIFF']},
            },
        }))

    for tag, exp_nm in [('zero_to_cu_apertures', 0), ('pad_expansion_350k', 350_000)]:
        src = tmp_path / f'dp_{tag}.kicad_pcb'
        out = tmp_path / f'dp_{tag}_routed.kicad_pcb'
        _make_dp_board(src, expansion_nm=exp_nm)
        res = run([
            str(engine), 'route-native', str(src), str(out),
            '--diff-pairs', 'auto', '--pair-layers', 'F.Cu',
        ], check=False)
        assert res.returncode == 0, (tag, res.stdout, res.stderr)
        drc = run_native_drc(out, sidecar_source=src).raw
        assert drc['unconnected_items'] == [] and drc['violations'] == [], (tag, drc)


def test_solder_mask_pad_bridging_e1_e2_d_and_diff_pair_drc(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    rules = {'width_nm': 250_000, 'clearance_nm': 250_000, 'grid_nm': 250_000, 'edge_clearance_nm': 500_000}
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(rules))

    # 1. E1 / pad_web_touches_rect: min_width=200k, exp=0, to_cu=0; J3 (GND) top=11.5M, F.Mask rect bottom=11.4M (100k web < 200k).
    e1_src = _make_mask_probe_board(tmp_path / 'e1_web.kicad_pcb', mask_min_width=200_000, mask_to_copper=0)
    b_e1 = pcbnew.LoadBoard(str(e1_src))
    s_e1 = pcbnew.PCB_SHAPE(b_e1)
    s_e1.SetLayer(pcbnew.F_Mask)
    s_e1.SetShape(pcbnew.SHAPE_T_RECT)
    s_e1.SetFilled(True)
    s_e1.SetWidth(0)
    s_e1.SetStart(pcbnew.VECTOR2I(9_000_000, 9_500_000))
    s_e1.SetEnd(pcbnew.VECTOR2I(11_000_000, 11_400_000))
    b_e1.Add(s_e1)
    assert pcbnew.SaveBoard(str(e1_src), b_e1)
    e1_out = tmp_path / 'e1_web_routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(e1_src), str(e1_out), '--rules', str(rules_path)], check=False)
    assert res.returncode == 0, (res.stdout, res.stderr)
    drc = bridge.native_violations(e1_out, tmp_path / 'e1_web_drc.json')
    assert drc['unconnected_items'] == [] and drc['violations'] == [], drc

    # 2. E2 / pad_exp_touches_text: exp=200k and 350k, to_cu=0; J3 (GND) near F.Mask PCB_TEXT "I".
    for exp_nm, j3_y in [(200_000, 12_000_000), (350_000, 12_400_000)]:
        e2_src = _make_mask_probe_board(tmp_path / f'e2_text_{exp_nm}.kicad_pcb', mask_min_width=0, mask_to_copper=0)
        b_e2 = pcbnew.LoadBoard(str(e2_src))
        b_e2.GetDesignSettings().m_SolderMaskExpansion = exp_nm
        j3 = next(fp for fp in b_e2.GetFootprints() if fp.GetReference() == 'J3')
        j3.SetPosition(pcbnew.VECTOR2I(10_000_000, j3_y))
        j3_pad = next(iter(j3.Pads()))
        j3_pad.SetSize(pcbnew.VECTOR2I(800_000, 800_000))
        j3_pad.SetPosition(j3.GetPosition())
        t_e2 = pcbnew.PCB_TEXT(b_e2)
        t_e2.SetLayer(pcbnew.F_Mask)
        t_e2.SetText('I')
        t_e2.SetPosition(pcbnew.VECTOR2I(10_000_000, 10_800_000))
        t_e2.SetTextSize(pcbnew.VECTOR2I(2_000_000, 2_000_000))
        t_e2.SetTextThickness(200_000)
        b_e2.Add(t_e2)
        assert pcbnew.SaveBoard(str(e2_src), b_e2)
        e2_out = tmp_path / f'e2_text_{exp_nm}_routed.kicad_pcb'
        res = run([str(engine), 'route-native', str(e2_src), str(e2_out), '--rules', str(rules_path)], check=False)
        assert res.returncode == 0, (exp_nm, res.stdout, res.stderr)
        drc = bridge.native_violations(e2_out, tmp_path / f'e2_text_{exp_nm}_drc.json')
        assert drc['unconnected_items'] == [] and drc['violations'] == [], (exp_nm, drc)

    # 3. D_npth_mask_bridge: NPTH F.Mask circle tangent to GND pad copper with m_SolderMaskExpansion=200k, to_cu=0.
    d_src = _make_mask_probe_board(tmp_path / 'd_npth.kicad_pcb', mask_min_width=0, mask_to_copper=0)
    b_d = pcbnew.LoadBoard(str(d_src))
    b_d.GetDesignSettings().m_SolderMaskExpansion = 200_000
    j3_d = next(fp for fp in b_d.GetFootprints() if fp.GetReference() == 'J3')
    j3_d.SetPosition(pcbnew.VECTOR2I(10_000_000, 12_000_000))
    j3_d_pad = next(iter(j3_d.Pads()))
    j3_d_pad.SetSize(pcbnew.VECTOR2I(1_000_000, 1_000_000))
    j3_d_pad.SetPosition(j3_d.GetPosition())
    npth_fp = pcbnew.FOOTPRINT(b_d)
    npth_fp.SetReference('H1')
    npth_fp.SetPosition(pcbnew.VECTOR2I(10_000_000, 10_500_000))
    npth_fp.Reference().SetVisible(False)
    npth_fp.Value().SetVisible(False)
    b_d.Add(npth_fp)
    npth_pad = pcbnew.PAD(npth_fp)
    npth_pad.SetNumber('1')
    npth_pad.SetAttribute(pcbnew.PAD_ATTRIB_NPTH)
    npth_pad.SetLayerSet(npth_pad.UnplatedHoleMask())
    npth_pad.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
    npth_pad.SetSize(pcbnew.VECTOR2I(2_000_000, 2_000_000))
    npth_pad.SetDrillShape(pcbnew.PAD_DRILL_SHAPE_CIRCLE)
    npth_pad.SetDrillSize(pcbnew.VECTOR2I(2_000_000, 2_000_000))
    npth_pad.SetPosition(npth_fp.GetPosition())
    npth_fp.Add(npth_pad)
    assert pcbnew.SaveBoard(str(d_src), b_d)
    d_before = bridge.native_violations(d_src, tmp_path / 'd_npth_before_drc.json')
    d_out = tmp_path / 'd_npth_routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(d_src), str(d_out), '--rules', str(rules_path)], check=False)
    assert res.returncode == 0, (res.stdout, res.stderr)
    drc = bridge.native_violations(d_out, tmp_path / 'd_npth_drc.json')
    assert drc['unconnected_items'] == []
    assert drc['violations'] == d_before['violations'], (d_before['violations'], drc['violations'])
    assert not any('SIG' in json.dumps(v) for v in drc['violations']), drc['violations']

    # 4a. pad_exp_touches_rect (single-ended): exp=350k, to_cu=0, J3 (GND) 500um from F.Mask rect.
    pr_src = _make_mask_probe_board(tmp_path / 'pad_exp_rect.kicad_pcb', mask_min_width=0, mask_to_copper=0)
    b_pr = pcbnew.LoadBoard(str(pr_src))
    b_pr.GetDesignSettings().m_SolderMaskExpansion = 350_000
    j3_pr = next(fp for fp in b_pr.GetFootprints() if fp.GetReference() == 'J3')
    j3_pr.SetPosition(pcbnew.VECTOR2I(10_000_000, 12_400_000))
    j3_pr_pad = next(iter(j3_pr.Pads()))
    j3_pr_pad.SetSize(pcbnew.VECTOR2I(800_000, 800_000))
    j3_pr_pad.SetPosition(j3_pr.GetPosition())
    s_pr = pcbnew.PCB_SHAPE(b_pr)
    s_pr.SetLayer(pcbnew.F_Mask)
    s_pr.SetShape(pcbnew.SHAPE_T_RECT)
    s_pr.SetFilled(True)
    s_pr.SetWidth(0)
    s_pr.SetStart(pcbnew.VECTOR2I(9_000_000, 9_500_000))
    s_pr.SetEnd(pcbnew.VECTOR2I(11_000_000, 11_500_000))
    b_pr.Add(s_pr)
    assert pcbnew.SaveBoard(str(pr_src), b_pr)
    pr_out = tmp_path / 'pad_exp_rect_routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(pr_src), str(pr_out), '--rules', str(rules_path)], check=False)
    assert res.returncode == 0, (res.stdout, res.stderr)
    drc = bridge.native_violations(pr_out, tmp_path / 'pad_exp_rect_drc.json')
    assert drc['unconnected_items'] == [] and drc['violations'] == [], drc

    # 4b. DP_PAD_EXP_TOUCHES_RECT: diff-pair with exp=350k, to_cu=0, GND pad 500um from F.Mask rect.
    dp_src = tmp_path / 'dp_pad_exp_rect.kicad_pcb'
    dp_board = pcbnew.BOARD()
    dp_board.SetCopperLayerCount(2)
    dp_ds = dp_board.GetDesignSettings()
    dp_ds.m_SolderMaskExpansion = 350_000
    dp_ds.m_SolderMaskMinWidth = 0
    dp_ds.m_SolderMaskToCopperClearance = 0
    dp_board.Add(pcbnew.NETINFO_ITEM(dp_board, 'DP_P', 1))
    dp_board.Add(pcbnew.NETINFO_ITEM(dp_board, 'DP_N', 2))
    dp_board.Add(pcbnew.NETINFO_ITEM(dp_board, 'GND', 3))
    for a, b in [((0, 0), (40_000_000, 0)), ((40_000_000, 0), (40_000_000, 30_000_000)),
                 ((40_000_000, 30_000_000), (0, 30_000_000)), ((0, 30_000_000), (0, 0))]:
        edge = pcbnew.PCB_SHAPE(dp_board)
        edge.SetShape(pcbnew.SHAPE_T_SEGMENT)
        edge.SetLayer(pcbnew.Edge_Cuts)
        edge.SetStart(pcbnew.VECTOR2I(*a))
        edge.SetEnd(pcbnew.VECTOR2I(*b))
        edge.SetWidth(50_000)
        dp_board.Add(edge)
    dp_ls = pcbnew.LSET()
    dp_ls.AddLayer(pcbnew.F_Cu)
    dp_ls.AddLayer(pcbnew.F_Mask)
    for idx, (x, y, nc) in enumerate([
        (8_000_000, 14_000_000, 1), (8_000_000, 16_000_000, 2),
        (32_000_000, 14_000_000, 1), (32_000_000, 16_000_000, 2),
    ], 1):
        fp = pcbnew.FOOTPRINT(dp_board)
        fp.SetReference(f'D{idx}')
        fp.SetPosition(pcbnew.VECTOR2I(x, y))
        fp.Reference().SetVisible(False)
        fp.Value().SetVisible(False)
        dp_board.Add(fp)
        p = pcbnew.PAD(fp)
        p.SetNumber('1')
        p.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        p.SetLayerSet(dp_ls)
        p.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
        p.SetSize(pcbnew.VECTOR2I(350_000, 350_000))
        p.SetPosition(fp.GetPosition())
        p.SetNetCode(nc)
        fp.Add(p)
    gnd_fp = pcbnew.FOOTPRINT(dp_board)
    gnd_fp.SetReference('G1')
    gnd_fp.SetPosition(pcbnew.VECTOR2I(20_000_000, 17_400_000))
    gnd_fp.Reference().SetVisible(False)
    gnd_fp.Value().SetVisible(False)
    dp_board.Add(gnd_fp)
    gp = pcbnew.PAD(gnd_fp)
    gp.SetNumber('1')
    gp.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
    gp.SetLayerSet(dp_ls)
    gp.SetShape(pcbnew.PAD_SHAPE_RECT)
    gp.SetSize(pcbnew.VECTOR2I(800_000, 800_000))
    gp.SetPosition(gnd_fp.GetPosition())
    gp.SetNetCode(3)
    gnd_fp.Add(gp)
    dp_ms = pcbnew.PCB_SHAPE(dp_board)
    dp_ms.SetLayer(pcbnew.F_Mask)
    dp_ms.SetShape(pcbnew.SHAPE_T_RECT)
    dp_ms.SetFilled(True)
    dp_ms.SetWidth(0)
    dp_ms.SetStart(pcbnew.VECTOR2I(19_000_000, 14_000_000))
    dp_ms.SetEnd(pcbnew.VECTOR2I(21_000_000, 16_500_000))
    dp_board.Add(dp_ms)
    assert pcbnew.SaveBoard(str(dp_src), dp_board)
    dp_pro = dp_src.with_suffix('.kicad_pro')
    dp_pro.write_text(json.dumps({
        'meta': {'filename': dp_pro.name, 'version': 1},
        'board': {'design_settings': {'rules': {
            'solder_mask_bridge': 'error',
            'solder_mask_expansion': 0.35,
            'solder_mask_min_width': 0.0,
            'solder_mask_to_copper_clearance': 0.0,
        }}},
        'net_settings': {
            'classes': [
                {'name': 'Default', 'clearance': 0.2, 'track_width': 0.25, 'via_diameter': 0.6, 'via_drill': 0.3},
                {'name': 'DIFF', 'clearance': 0.2, 'track_width': 0.25,
                 'diff_pair_width': 0.25, 'diff_pair_gap': 0.35, 'diff_pair_via_gap': 0.25,
                 'via_diameter': 0.6, 'via_drill': 0.3},
            ],
            'netclass_assignments': {'DP_P': ['DIFF'], 'DP_N': ['DIFF']},
        },
    }))
    dp_out = tmp_path / 'dp_pad_exp_rect_routed.kicad_pcb'
    res = run([str(engine), 'route-native', str(dp_src), str(dp_out), '--diff-pairs', 'auto', '--pair-layers', 'F.Cu'], check=False)
    assert res.returncode == 0, (res.stdout, res.stderr)
    drc = bridge.native_violations(dp_out, tmp_path / 'dp_pad_exp_rect_drc.json')
    assert drc['unconnected_items'] == [] and drc['violations'] == [], drc


def test_unfilled_collinear_gr_poly_fails_closed_while_5pt_collinear_edge_rect_routes(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    rules = {'width_nm': 250_000, 'clearance_nm': 250_000, 'grid_nm': 250_000, 'edge_clearance_nm': 500_000}
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(rules))
    base_src = _make_mask_probe_board(tmp_path / 'base_poly.kicad_pcb', mask_min_width=0, mask_to_copper=0)

    # Unfilled 3-collinear-point gr_poly must fail closed identically in load_supported, export_snapshot, apply_plan, and route-native.
    unfilled_src = tmp_path / 'unfilled_collinear_poly.kicad_pcb'
    unfilled_sexpr = (
        '  (gr_poly\n    (pts (xy 9 9) (xy 10 9) (xy 11 9))\n'
        '    (stroke (width 0.1) (type solid))\n    (fill no)\n    (layer "F.Mask")\n  )\n'
    )
    unfilled_src.write_text(base_src.read_text().replace('\n)', '\n' + unfilled_sexpr + ')'))
    with pytest.raises(bridge.UnsupportedBoard, match='degenerate polygon graphic'):
        bridge.load_supported(unfilled_src)
    _assert_fail_closed_export_apply_and_cli(
        run, engine, unfilled_src, rules, rules_path, tmp_path, 'unfilled_collinear_poly', 'degenerate polygon graphic',
    )
    cli_check = tmp_path / 'unfilled_collinear_cli_status.kicad_pcb'
    res_bad = run([str(engine), 'route-native', str(unfilled_src), str(cli_check), '--rules', str(rules_path)], check=False)
    assert res_bad.returncode == 2
    assert json.loads(res_bad.stderr.strip().splitlines()[-1])['status'] == 'unsupported'

    # Valid 5-point rectangle with 3 collinear edge points (both unfilled and filled) must route cleanly.
    for fill_flag in ('no', 'yes'):
        rect5_src = tmp_path / f'rect5_fill_{fill_flag}.kicad_pcb'
        rect5_sexpr = (
            '  (gr_poly\n    (pts (xy 9 13) (xy 10 13) (xy 11 13) (xy 11 15) (xy 9 15))\n'
            f'    (stroke (width 0.1) (type solid))\n    (fill {fill_flag})\n    (layer "F.Mask")\n  )\n'
        )
        rect5_src.write_text(base_src.read_text().replace('\n)', '\n' + rect5_sexpr + ')'))
        bridge.load_supported(rect5_src)
        snap = bridge.export_snapshot(rect5_src, rules=rules)
        assert snap['mask_apertures'], fill_flag
        rect5_out = tmp_path / f'rect5_fill_{fill_flag}_routed.kicad_pcb'
        res_ok = run([str(engine), 'route-native', str(rect5_src), str(rect5_out), '--rules', str(rules_path)], check=False)
        assert res_ok.returncode == 0, (fill_flag, res_ok.stdout, res_ok.stderr)
        drc_ok = bridge.native_violations(rect5_out, tmp_path / f'rect5_fill_{fill_flag}_drc.json')
        assert drc_ok['unconnected_items'] == [] and drc_ok['violations'] == [], (fill_flag, drc_ok)


@pytest.mark.parametrize('form, label', [
    ('(gr_arc {})', 'arc graphic'),
    ('(footprint "U" (fp_arc {}))', 'arc graphic'),
    ('(arc {})', 'copper arc'),
])
def test_source_arc_validation_before_kicad_normalizes_folded_arcs(form, label):
    def validate(points):
        body = '(kicad_pcb ' + form.format(points) + ')'
        bridge.validate_native_pad_scalars(body.encode())

    with pytest.raises(bridge.UnsupportedBoard, match=f'degenerate {label}'):
        validate('(end 0 0) (start -1 -1) (mid 0.000001 0.000001)')
    validate('(start -1 -1) (mid -0.5 -0.5) (end 0 0)')
    validate('(start -1 -1) (mid 0.000001 0.000002) (end 0 0)')
    validate('(start 0 0) (end 1 0) (angle 90)')
    bridge.validate_native_pad_scalars(
        b'(kicad_pcb (gr_text "(gr_arc (start 1 1) (mid 3 1) (end 2 1))"))'
    )


def test_normalized_copper_arc_retains_midpoint_for_export_only(native_board):
    # Simulate a KiCad build that converted the arc into its chord. Point
    # coordinates and the UUID survive, but saving the board would lose copper.
    board = pcbnew.LoadBoard(str(native_board))
    track = next(t for t in board.GetTracks() if type(t) is pcbnew.PCB_TRACK)
    ident = track.m_Uuid.AsString()
    start, end = bridge.point(track.GetStart()), bridge.point(track.GetEnd())
    mid = [start[0] - 1, start[1] - 1]
    raw = [(ident, (start, mid, end))]
    with patch.object(bridge, 'validate_native_pad_scalars', return_value=raw):
        data = bridge.export_snapshot(native_board, RULES)
        assert not any(t['id'] == ident for t in data['tracks'])
        graphic = next(g for g in data['graphics'] if g['id'] == ident)
        assert graphic['shape']['kind'] == 'arc'
        assert graphic['shape']['mid'] == mid
        with pytest.raises(bridge.UnsupportedBoard, match='flattened a copper arc'):
            bridge.load_supported(native_board)
    with pytest.raises(bridge.UnsupportedBoard, match='changed a copper arc'):
        bridge._flattened_copper_arcs(board, [(ident, (end, mid, start))])
    with pytest.raises(bridge.UnsupportedBoard, match='unidentified copper arc'):
        bridge._flattened_copper_arcs(board, [(None, (start, mid, end))])


def test_degenerate_rect_circle_arc_and_zone_fail_closed_uniformly(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    rules = {'width_nm': 250_000, 'clearance_nm': 250_000, 'grid_nm': 250_000, 'edge_clearance_nm': 500_000}
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(rules))
    base_src = _make_mask_probe_board(tmp_path / 'base_degen.kicad_pcb', mask_min_width=0, mask_to_copper=0)
    base_text = base_src.read_text()

    def _with_board_sexpr(name: str, sexpr: str) -> Path:
        p = tmp_path / f'{name}.kicad_pcb'
        p.write_text(base_text.replace('\n)', '\n' + sexpr + ')'))
        return p

    def _with_fp_shape(name: str, *, shape_t: int, start, end, filled: bool, is_circle: bool = False) -> Path:
        p = tmp_path / f'{name}.kicad_pcb'
        b = pcbnew.LoadBoard(str(base_src))
        fp = next(f for f in b.GetFootprints() if f.GetReference() == 'J3')
        s = pcbnew.PCB_SHAPE(fp)
        s.SetLayer(pcbnew.F_Mask)
        s.SetShape(shape_t)
        s.SetFilled(filled)
        s.SetWidth(100_000)
        if is_circle:
            s.SetCenter(pcbnew.VECTOR2I(*start))
            s.SetEnd(pcbnew.VECTOR2I(*end))
        else:
            s.SetStart(pcbnew.VECTOR2I(*start))
            s.SetEnd(pcbnew.VECTOR2I(*end))
        fp.Add(s)
        assert pcbnew.SaveBoard(str(p), b)
        return p

    b_zhole = pcbnew.LoadBoard(str(base_src))
    z_hole = pcbnew.ZONE(b_zhole)
    z_hole.SetLayer(pcbnew.F_Cu)
    ol = z_hole.Outline()
    oi = ol.NewOutline()
    for px, py in [(2_000_000, 14_000_000), (6_000_000, 14_000_000),
                   (6_000_000, 18_000_000), (2_000_000, 18_000_000)]:
        ol.Append(px, py, oi)
    hi = ol.NewHole(oi)
    for px, py in [(3_000_000, 15_000_000), (4_000_000, 15_000_000), (5_000_000, 15_000_000)]:
        ol.Append(px, py, oi, hi)
    b_zhole.Add(z_hole)
    zone_hole_src = tmp_path / 'zone_collinear_hole.kicad_pcb'
    assert pcbnew.SaveBoard(str(zone_hole_src), b_zhole)

    cases = [
        ('gr_rect_zh_f0', _with_board_sexpr('gr_rect_zh_f0',
            '  (gr_rect (start 9 9) (end 11 9) (stroke (width 0.1) (type solid)) (fill no) (layer "F.Mask"))\n'),
            'degenerate rectangle graphic', True),
        ('gr_rect_zh_f1', _with_board_sexpr('gr_rect_zh_f1',
            '  (gr_rect (start 9 9) (end 11 9) (stroke (width 0.1) (type solid)) (fill yes) (layer "F.Mask"))\n'),
            'degenerate rectangle graphic', False),
        ('gr_rect_zw_f0', _with_board_sexpr('gr_rect_zw_f0',
            '  (gr_rect (start 9 9) (end 9 11) (stroke (width 0.1) (type solid)) (fill no) (layer "F.Mask"))\n'),
            'degenerate rectangle graphic', False),
        ('gr_rect_zw_f1', _with_board_sexpr('gr_rect_zw_f1',
            '  (gr_rect (start 9 9) (end 9 11) (stroke (width 0.1) (type solid)) (fill yes) (layer "F.Mask"))\n'),
            'degenerate rectangle graphic', False),
        ('fp_rect_zh_f0', _with_fp_shape('fp_rect_zh_f0',
            shape_t=pcbnew.SHAPE_T_RECT, start=(0, -1_000_000), end=(2_000_000, -1_000_000), filled=False),
            'degenerate rectangle graphic', True),
        ('fp_rect_zh_f1', _with_fp_shape('fp_rect_zh_f1',
            shape_t=pcbnew.SHAPE_T_RECT, start=(0, -1_000_000), end=(2_000_000, -1_000_000), filled=True),
            'degenerate rectangle graphic', False),
        ('fp_rect_zw_f0', _with_fp_shape('fp_rect_zw_f0',
            shape_t=pcbnew.SHAPE_T_RECT, start=(0, -1_000_000), end=(0, 1_000_000), filled=False),
            'degenerate rectangle graphic', False),
        ('fp_rect_zw_f1', _with_fp_shape('fp_rect_zw_f1',
            shape_t=pcbnew.SHAPE_T_RECT, start=(0, -1_000_000), end=(0, 1_000_000), filled=True),
            'degenerate rectangle graphic', False),
        ('gr_circle_r0_f0', _with_board_sexpr('gr_circle_r0_f0',
            '  (gr_circle (center 9 9) (end 9 9) (stroke (width 0.1) (type solid)) (fill no) (layer "F.Mask"))\n'),
            'degenerate circle graphic', True),
        ('gr_circle_r0_f1', _with_board_sexpr('gr_circle_r0_f1',
            '  (gr_circle (center 9 9) (end 9 9) (stroke (width 0.1) (type solid)) (fill yes) (layer "F.Mask"))\n'),
            'degenerate circle graphic', False),
        ('fp_circle_r0_f0', _with_fp_shape('fp_circle_r0_f0',
            shape_t=pcbnew.SHAPE_T_CIRCLE, start=(0, 0), end=(0, 0), filled=False, is_circle=True),
            'degenerate circle graphic', False),
        ('gr_arc_same_end', _with_board_sexpr('gr_arc_same_end',
            '  (gr_arc (start 9 9) (mid 10 10) (end 9 9) (stroke (width 0.1) (type solid)) (layer "F.Mask"))\n'),
            'degenerate arc graphic', True),
        ('gr_arc_folded', _with_board_sexpr('gr_arc_folded',
            '  (gr_arc (start 9 9) (mid 11 9) (end 10 9) (stroke (width 0.1) (type solid)) (layer "F.Mask"))\n'),
            'degenerate arc graphic', False),
        ('zone_collinear', _with_board_sexpr('zone_collinear',
            '  (zone (net 0) (net_name "") (layer "F.Cu") (polygon (pts (xy 1 1) (xy 2 1) (xy 3 1))))\n'),
            'copper zone outline polygon is degenerate', True),
        ('zone_collinear_hole', zone_hole_src, 'copper zone hole polygon is degenerate', False),
        ('rule_area_collinear', _with_board_sexpr('rule_area_collinear',
            '  (zone (net 0) (net_name "") (layer "F.Cu")\n'
            '    (keepout (tracks not_allowed) (vias allowed) (pads allowed) (copperpour allowed) (footprints allowed))\n'
            '    (polygon (pts (xy 1 1) (xy 2 1) (xy 3 1))))\n'),
            'rule area outline polygon is degenerate', False),
    ]

    req_bytes = json.dumps({'bounds': {'min': [0, 0], 'max': [20_000_000, 20_000_000]}}).encode('utf-8')
    for tag, src_path, match, check_cli in cases:
        with pytest.raises(bridge.UnsupportedBoard, match=match):
            bridge.load_supported(src_path)
        with pytest.raises(bridge.UnsupportedBoard, match=match):
            bridge.export_snapshot(src_path, rules=rules)
        plan = {
            'version': bridge.RESULT_VERSION,
            'source_id': hashlib.sha256(src_path.read_bytes()).hexdigest(),
            'request_sha256': hashlib.sha256(req_bytes).hexdigest(),
            'status': 'complete',
            'added_tracks': [],
            'added_vias': [],
            'removed_track_ids': [],
            'expanded_states': 0,
            'work_used': 0,
        }
        apply_out = tmp_path / f'{tag}_apply.kicad_pcb'
        with pytest.raises(bridge.UnsupportedBoard, match=match):
            bridge.apply_plan(src_path, plan, apply_out, expected_request=req_bytes)
        assert not apply_out.exists(), tag
        if check_cli:
            cli_out = tmp_path / f'{tag}_cli.kicad_pcb'
            res_cli = run([str(engine), 'route-native', str(src_path), str(cli_out), '--rules', str(rules_path)], check=False)
            assert res_cli.returncode == 2, (tag, res_cli.stdout, res_cli.stderr)
            assert json.loads(res_cli.stderr.strip().splitlines()[-1])['status'] == 'unsupported', (tag, res_cli.stderr)
            assert not cli_out.exists(), tag

    # Positive control: normal gr_rect, fp_rect, and non-zero-radius gr_circle route cleanly.
    pos_src = tmp_path / 'normal_rect_circle_pos.kicad_pcb'
    b_pos = pcbnew.LoadBoard(str(base_src))
    gr_r = pcbnew.PCB_SHAPE(b_pos)
    gr_r.SetLayer(pcbnew.F_Mask)
    gr_r.SetShape(pcbnew.SHAPE_T_RECT)
    gr_r.SetFilled(False)
    gr_r.SetWidth(100_000)
    gr_r.SetStart(pcbnew.VECTOR2I(9_000_000, 13_000_000))
    gr_r.SetEnd(pcbnew.VECTOR2I(11_000_000, 15_000_000))
    b_pos.Add(gr_r)
    gr_c = pcbnew.PCB_SHAPE(b_pos)
    gr_c.SetLayer(pcbnew.F_Mask)
    gr_c.SetShape(pcbnew.SHAPE_T_CIRCLE)
    gr_c.SetFilled(False)
    gr_c.SetWidth(100_000)
    gr_c.SetCenter(pcbnew.VECTOR2I(15_000_000, 15_000_000))
    gr_c.SetEnd(pcbnew.VECTOR2I(16_000_000, 15_000_000))
    b_pos.Add(gr_c)
    fp_j3 = next(f for f in b_pos.GetFootprints() if f.GetReference() == 'J3')
    fp_r = pcbnew.PCB_SHAPE(fp_j3)
    fp_r.SetLayer(pcbnew.F_Mask)
    fp_r.SetShape(pcbnew.SHAPE_T_RECT)
    fp_r.SetFilled(True)
    fp_r.SetWidth(0)
    fp_r.SetStart(pcbnew.VECTOR2I(9_500_000, 16_500_000))
    fp_r.SetEnd(pcbnew.VECTOR2I(10_500_000, 17_500_000))
    fp_j3.Add(fp_r)
    assert pcbnew.SaveBoard(str(pos_src), b_pos)
    bridge.load_supported(pos_src)
    pos_snap = bridge.export_snapshot(pos_src, rules=rules)
    assert len(pos_snap['mask_apertures']) == 3
    pos_out = tmp_path / 'normal_rect_circle_routed.kicad_pcb'
    res_pos = run([str(engine), 'route-native', str(pos_src), str(pos_out), '--rules', str(rules_path)], check=False)
    assert res_pos.returncode == 0, (res_pos.stdout, res_pos.stderr)
    drc_pos = bridge.native_violations(pos_out, tmp_path / 'normal_rect_circle_drc.json')
    assert drc_pos['unconnected_items'] == [] and drc_pos['violations'] == [], drc_pos


def test_zone_layer_fills_skips_collinear_rings(tmp_path, monkeypatch):
    base_src = _make_mask_probe_board(tmp_path / 'base_fill.kicad_pcb', mask_min_width=0, mask_to_copper=0)
    b = pcbnew.LoadBoard(str(base_src))
    z = pcbnew.ZONE(b)
    z.SetLayer(pcbnew.F_Cu)
    z.SetIsFilled(True)
    ol = z.Outline()
    oi = ol.NewOutline()
    for px, py in [(2_000_000, 14_000_000), (6_000_000, 14_000_000),
                   (6_000_000, 18_000_000), (2_000_000, 18_000_000)]:
        ol.Append(px, py, oi)
    fill = z.GetFilledPolysList(pcbnew.F_Cu)
    ci = fill.NewOutline()
    for px, py in [(3_000_000, 15_000_000), (4_000_000, 15_000_000), (5_000_000, 15_000_000)]:
        fill.Append(px, py, ci)
    ch = fill.NewHole(ci)
    for px, py in [(3_200_000, 15_200_000), (3_800_000, 15_200_000),
                   (3_800_000, 15_800_000), (3_200_000, 15_800_000)]:
        fill.Append(px, py, ci, ch)
    vi = fill.NewOutline()
    for px, py in [(2_000_000, 14_000_000), (6_000_000, 14_000_000),
                   (6_000_000, 18_000_000), (2_000_000, 18_000_000)]:
        fill.Append(px, py, vi)
    hi = fill.NewHole(vi)
    for px, py in [(3_000_000, 16_000_000), (4_000_000, 16_000_000), (5_000_000, 16_000_000)]:
        fill.Append(px, py, vi, hi)
    hi2 = fill.NewHole(vi)
    for px, py in [(3_500_000, 14_500_000), (4_500_000, 14_500_000),
                   (4_500_000, 15_500_000), (3_500_000, 15_500_000)]:
        fill.Append(px, py, vi, hi2)
    b.Add(z)
    fill_pcb = tmp_path / 'fill_collinear.kicad_pcb'
    assert pcbnew.SaveBoard(str(fill_pcb), b)
    assert fill.OutlineCount() == 2
    assert fill.HoleCount(vi) == 2

    class _NoopZoneFiller:
        def __init__(self, _board):
            pass

        def Fill(self, _zones):
            return True

    collinear_results = []
    real_is_collinear = bridge._is_collinear_ring

    def _spy_collinear(pts):
        res = real_is_collinear(pts)
        collinear_results.append((len(pts), res))
        return res

    monkeypatch.setattr(bridge.pcbnew, 'LoadBoard', lambda _p: b)
    monkeypatch.setattr(bridge.pcbnew, 'ZONE_FILLER', _NoopZoneFiller)
    monkeypatch.setattr(bridge, '_is_collinear_ring', _spy_collinear)

    rules = {'width_nm': 250_000, 'clearance_nm': 250_000, 'grid_nm': 250_000, 'edge_clearance_nm': 500_000}
    snap = bridge.export_snapshot(fill_pcb, rules=rules)
    assert len(snap['zones']) == 1
    layer_fills = snap['zones'][0]['layer_fills']
    assert len(layer_fills) == 1
    polys = layer_fills[0]['polygons']
    assert len(polys) == 1
    assert not real_is_collinear(polys[0]['outer'])
    assert len(polys[0]['holes']) == 1
    assert not real_is_collinear(polys[0]['holes'][0])
    assert sorted(polys[0]['holes'][0]) == sorted([
        [3_500_000, 14_500_000], [4_500_000, 14_500_000],
        [4_500_000, 15_500_000], [3_500_000, 15_500_000],
    ])
    assert sum(1 for _, skipped in collinear_results if skipped) == 2
    assert sum(1 for _, skipped in collinear_results if not skipped) >= 2


def test_tier5_native_drc_rejects_ignored_clearance_exclusions_and_rule_compile_error(tmp_path, guarded_cli, monkeypatch):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps({
        'width_nm': 200_000, 'clearance_nm': 200_000,
        'grid_nm': 200_000, 'edge_clearance_nm': 500_000,
    }))

    def _build_two_pad_board(pcb_path: Path, *, gap_violation: bool):
        b = pcbnew.BOARD()
        b.SetCopperLayerCount(2)
        ds = b.GetDesignSettings()
        ds.m_TrackMinWidth = 150_000
        ds.m_MinClearance = 200_000
        ds.m_CopperEdgeClearance = 200_000
        ec = pcbnew.PCB_SHAPE(b)
        ec.SetShape(pcbnew.SHAPE_T_RECT)
        ec.SetLayer(pcbnew.Edge_Cuts)
        ec.SetStart(pcbnew.VECTOR2I(0, 0))
        ec.SetEnd(pcbnew.VECTOR2I(20_000_000, 12_000_000))
        b.Add(ec)
        n1 = pcbnew.NETINFO_ITEM(b, 'N1', 1)
        n2 = pcbnew.NETINFO_ITEM(b, 'N2', 2)
        b.Add(n1)
        b.Add(n2)
        for name, net, pos in [('J1', n1, (2_000_000, 6_000_000)),
                               ('J2', n1, (18_000_000, 6_000_000)),
                               ('J3', n2, (10_000_000, 6_500_000 if gap_violation else 9_000_000))]:
            fp = pcbnew.FOOTPRINT(b)
            fp.SetReference(name)
            fp.SetPosition(pcbnew.VECTOR2I(*pos))
            p = pcbnew.PAD(fp)
            p.SetNumber('1')
            p.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
            p.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
            p.SetSize(pcbnew.VECTOR2I(600_000, 600_000))
            ls = pcbnew.LSET()
            ls.AddLayer(pcbnew.F_Cu)
            p.SetLayerSet(ls)
            p.SetPosition(pcbnew.VECTOR2I(*pos))
            p.SetNet(net)
            fp.Add(p)
            b.Add(fp)
        pcb_path.parent.mkdir(parents=True, exist_ok=True)
        assert pcbnew.SaveBoard(str(pcb_path), b)

    # 1. rule_severities clearance=ignore fails closed in apply_plan and route-native
    src_ign = tmp_path / 'ign' / 'board.kicad_pcb'
    _build_two_pad_board(src_ign, gap_violation=False)
    src_ign.with_suffix('.kicad_pro').write_text(json.dumps({
        'meta': {'version': 3},
        'board': {'design_settings': {'rule_severities': {'clearance': 'ignore'}}},
    }))
    out_ign = tmp_path / 'ign' / 'out.kicad_pcb'
    r_ign = subprocess.run(
        [str(engine), 'route-native', str(src_ign), str(out_ign), '--rules', str(rules_path)],
        capture_output=True, text=True, timeout=60,
    )
    assert r_ign.returncode == 2, (r_ign.returncode, r_ign.stdout, r_ign.stderr)
    assert not out_ign.exists()

    req_ign = bridge.export_board(src_ign, {'width_nm': 200_000, 'clearance_nm': 200_000, 'grid_nm': 200_000, 'edge_clearance_nm': 500_000})
    req_ign_bytes = json.dumps(req_ign, separators=(',', ':')).encode('utf-8')
    plan_ign = {
        'version': 3,
        'status': 'complete',
        'request_sha256': hashlib.sha256(req_ign_bytes).hexdigest(),
        'source_id': hashlib.sha256(src_ign.read_bytes()).hexdigest(),
        'added_tracks': [{
            'id': '10000000-0000-4000-8000-000000000901',
            'net': 1, 'layer': 'F.Cu',
            'start': [2_000_000, 6_000_000], 'end': [18_000_000, 6_000_000],
            'width_nm': 200_000, 'locked': False,
        }],
        'added_vias': [],
        'removed_track_ids': [],
        'expanded_states': 0,
        'work_used': 0,
    }
    with pytest.raises(bridge.NativeValidationError, match='ignored required physical checks'):
        bridge.apply_plan(src_ign, plan_ign, tmp_path / 'ign' / 'apply_out.kicad_pcb', expected_request=req_ign_bytes)

    # 2. Broken .kicad_dru emitting rule_compile_error fails closed in apply_plan and route-native
    src_dru = tmp_path / 'dru' / 'board.kicad_pcb'
    _build_two_pad_board(src_dru, gap_violation=False)
    src_dru.with_suffix('.kicad_dru').write_text('(version 1)\n(rule broken_rule (constraint unknown_bogus_constraint (min 0.5mm)))\n')
    out_dru = tmp_path / 'dru' / 'out.kicad_pcb'
    r_dru = subprocess.run(
        [str(engine), 'route-native', str(src_dru), str(out_dru), '--rules', str(rules_path)],
        capture_output=True, text=True, timeout=60,
    )
    assert r_dru.returncode == 2, (r_dru.returncode, r_dru.stdout, r_dru.stderr)
    assert not out_dru.exists()

    # 3. Direct apply_plan strips drc_exclusions before DRC and rejects bad track clearance
    src_excl = tmp_path / 'excl' / 'board.kicad_pcb'
    _build_two_pad_board(src_excl, gap_violation=True)
    src_excl.with_suffix('.kicad_pro').write_text(json.dumps({
        'meta': {'version': 3},
        'board': {'design_settings': {'drc_exclusions': [['clearance|1|2|3', ''], 'clearance|0|0|0']}},
    }))
    req_excl = bridge.export_board(src_excl, {'width_nm': 200_000, 'clearance_nm': 200_000, 'grid_nm': 200_000, 'edge_clearance_nm': 500_000})
    req_excl_bytes = json.dumps(req_excl, separators=(',', ':')).encode('utf-8')
    plan_excl = {
        'version': 3,
        'status': 'complete',
        'request_sha256': hashlib.sha256(req_excl_bytes).hexdigest(),
        'source_id': hashlib.sha256(src_excl.read_bytes()).hexdigest(),
        'added_tracks': [{
            'id': '10000000-0000-4000-8000-000000000902',
            'net': 1, 'layer': 'F.Cu',
            'start': [2_000_000, 6_000_000], 'end': [18_000_000, 6_000_000],
            'width_nm': 200_000, 'locked': False,
        }],
        'added_vias': [],
        'removed_track_ids': [],
        'expanded_states': 0,
        'work_used': 0,
    }
    staged_exclusions_seen = []
    real_native_violations = bridge.native_violations

    def _spy_native_violations(path, report, **kwargs):
        pro_file = Path(path).with_suffix('.kicad_pro')
        if pro_file.exists():
            staged_exclusions_seen.append(
                json.loads(pro_file.read_text(encoding='utf-8'))['board']['design_settings']['drc_exclusions']
            )
        return real_native_violations(path, report, **kwargs)

    with monkeypatch.context() as mp:
        mp.setattr(bridge, 'native_violations', _spy_native_violations)
        with pytest.raises(bridge.NativeValidationError, match='candidate introduces native DRC violations'):
            bridge.apply_plan(src_excl, plan_excl, tmp_path / 'excl' / 'out.kicad_pcb', expected_request=req_excl_bytes)
    assert staged_exclusions_seen and all(ex == [] for ex in staged_exclusions_seen)

    # 4. R2-GAP-04: ignored track_dangling / via_dangling fail closed in apply_plan
    for chk in ('track_dangling', 'via_dangling'):
        src_dang = tmp_path / f'dang_{chk}' / 'board.kicad_pcb'
        _build_two_pad_board(src_dang, gap_violation=False)
        src_dang.with_suffix('.kicad_pro').write_text(json.dumps({
            'meta': {'version': 3},
            'board': {'design_settings': {'rule_severities': {chk: 'ignore'}}},
        }))
        req_dang = bridge.export_board(src_dang, {'width_nm': 200_000, 'clearance_nm': 200_000, 'grid_nm': 200_000, 'edge_clearance_nm': 500_000})
        req_dang_bytes = json.dumps(req_dang, separators=(',', ':')).encode('utf-8')
        plan_dang = {
            'version': 3,
            'status': 'complete',
            'request_sha256': hashlib.sha256(req_dang_bytes).hexdigest(),
            'source_id': hashlib.sha256(src_dang.read_bytes()).hexdigest(),
            'added_tracks': [{
                'id': '10000000-0000-4000-8000-000000000904',
                'net': 1, 'layer': 'F.Cu',
                'start': [2_000_000, 6_000_000], 'end': [18_000_000, 6_000_000],
                'width_nm': 200_000, 'locked': False,
            }],
            'added_vias': [],
            'removed_track_ids': [],
            'expanded_states': 0,
            'work_used': 0,
        }
        with pytest.raises(bridge.NativeValidationError, match=chk):
            bridge.apply_plan(src_dang, plan_dang, tmp_path / f'dang_{chk}' / 'out.kicad_pcb', expected_request=req_dang_bytes)

    # 5. R2-GAP-01: "board": null in .kicad_pro fails cleanly with ValueError (never AttributeError)
    src_null = tmp_path / 'board_null' / 'board.kicad_pcb'
    _build_two_pad_board(src_null, gap_violation=False)
    src_null.with_suffix('.kicad_pro').write_text(json.dumps({'meta': {'version': 3}, 'board': None}))
    req_null = bridge.export_board(src_null, {'width_nm': 200_000, 'clearance_nm': 200_000, 'grid_nm': 200_000, 'edge_clearance_nm': 500_000})
    req_null_bytes = json.dumps(req_null, separators=(',', ':')).encode('utf-8')
    plan_null = {
        'version': 3,
        'status': 'complete',
        'request_sha256': hashlib.sha256(req_null_bytes).hexdigest(),
        'source_id': hashlib.sha256(src_null.read_bytes()).hexdigest(),
        'added_tracks': [{
            'id': '10000000-0000-4000-8000-000000000905',
            'net': 1, 'layer': 'F.Cu',
            'start': [2_000_000, 6_000_000], 'end': [18_000_000, 6_000_000],
            'width_nm': 200_000, 'locked': False,
        }],
        'added_vias': [],
        'removed_track_ids': [],
        'expanded_states': 0,
        'work_used': 0,
    }
    with pytest.raises(ValueError, match='board must be an object'):
        bridge.apply_plan(src_null, plan_null, tmp_path / 'board_null' / 'out.kicad_pcb', expected_request=req_null_bytes)


def test_tier5_symlinked_board_preserves_target_sidecars_and_fifo_fails_fast(tmp_path):
    real_dir = tmp_path / 'real'
    link_dir = tmp_path / 'link'
    real_dir.mkdir()
    link_dir.mkdir()
    real_pcb = real_dir / 'board.kicad_pcb'
    b = pcbnew.BOARD()
    b.SetCopperLayerCount(2)
    ec = pcbnew.PCB_SHAPE(b)
    ec.SetShape(pcbnew.SHAPE_T_RECT)
    ec.SetLayer(pcbnew.Edge_Cuts)
    ec.SetStart(pcbnew.VECTOR2I(0, 0))
    ec.SetEnd(pcbnew.VECTOR2I(20_000_000, 12_000_000))
    b.Add(ec)
    n1 = pcbnew.NETINFO_ITEM(b, 'N1', 1)
    b.Add(n1)
    for name, pos in [('J1', (2_000_000, 6_000_000)), ('J2', (18_000_000, 6_000_000))]:
        fp = pcbnew.FOOTPRINT(b)
        fp.SetReference(name)
        fp.SetPosition(pcbnew.VECTOR2I(*pos))
        p = pcbnew.PAD(fp)
        p.SetNumber('1')
        p.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
        p.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        p.SetSize(pcbnew.VECTOR2I(600_000, 600_000))
        ls = pcbnew.LSET()
        ls.AddLayer(pcbnew.F_Cu)
        p.SetLayerSet(ls)
        p.SetPosition(pcbnew.VECTOR2I(*pos))
        p.SetNet(n1)
        fp.Add(p)
        b.Add(fp)
    assert pcbnew.SaveBoard(str(real_pcb), b)
    real_pro = real_pcb.with_suffix('.kicad_pro')
    real_dru = real_pcb.with_suffix('.kicad_dru')
    real_pro.write_text(json.dumps({
        'meta': {'version': 3},
        'board': {'design_settings': {'rules': {'min_resolved_spokes': 4}}},
    }))
    real_dru.write_text('(version 1)\n(rule wide_clr (constraint clearance (min 0.35mm)))\n')
    link_pcb = link_dir / 'board.kicad_pcb'
    link_pcb.symlink_to(real_pcb)

    rules = {'width_nm': 200_000, 'clearance_nm': 200_000, 'grid_nm': 200_000, 'edge_clearance_nm': 500_000}
    snap_sym = bridge.export_snapshot(link_pcb, rules=rules)
    assert 'project_rules' in snap_sym and 'custom_rules' in snap_sym
    assert snap_sym['board_design_settings']['min_resolved_spokes'] == 4

    req_sym = bridge.export_board(link_pcb, rules=rules)
    req_bytes = json.dumps(req_sym, separators=(',', ':')).encode('utf-8')
    plan = {
        'version': 3,
        'status': 'complete',
        'request_sha256': hashlib.sha256(req_bytes).hexdigest(),
        'source_id': hashlib.sha256(real_pcb.read_bytes()).hexdigest(),
        'added_tracks': [{
            'id': '10000000-0000-4000-8000-000000000903',
            'net': 1, 'layer': 'F.Cu',
            'start': [2_000_000, 6_000_000], 'end': [18_000_000, 6_000_000],
            'width_nm': 200_000, 'locked': False,
        }],
        'added_vias': [],
        'removed_track_ids': [],
        'expanded_states': 0,
        'work_used': 0,
    }
    sym_out = link_dir / 'sym_applied.kicad_pcb'
    bridge.apply_plan(link_pcb, plan, sym_out, expected_request=req_bytes)
    assert sym_out.exists()

    # FIFO sidecar must fail immediately without hanging
    fifo_dir = tmp_path / 'fifo'
    fifo_dir.mkdir()
    fifo_pcb = fifo_dir / 'fifo_board.kicad_pcb'
    fifo_pcb.write_bytes(real_pcb.read_bytes())
    os.mkfifo(fifo_pcb.with_suffix('.kicad_pro'))
    with pytest.raises(ValueError, match='regular file'):
        bridge.resolve_sidecars(fifo_pcb)



def test_stackup_sheets_use_total_height_and_complete_electrical_values():
    def layer(text):
        board = f'(kicad_pcb (setup (stackup (layer "dielectric 1" (type "prepreg") {text}))))'
        result, = bridge._parse_pcb_stackup(board.encode())
        return result

    mixed = layer('(thickness .060 locked) (material "µA") (epsilon_r 3) '
                  r'addsublayer (material "B\"2") (thickness .140) (epsilon_r 5)')
    assert mixed['thickness_nm'] == 200_000
    assert mixed['material'] == 'µA + B"2'
    assert mixed['epsilon_r'] == pytest.approx(25 / 6, rel=1e-14)
    shared = layer('(material "2116") (thickness .030) (epsilon_r 1) '
                   'addsublayer (material "2116") (thickness .140) (epsilon_r 4.5) '
                   'addsublayer (material "2116") (thickness .030) (epsilon_r 1)')
    assert shared['epsilon_r'] == 4.5
    assert shared['material'] == '2116'
    assert shared['thickness_nm'] == 200_000
    assert layer('(thickness .2) (material "addsublayer")')['material'] == 'addsublayer'
    for a, b in [('', '(epsilon_r 4)'), ('(epsilon_r 4)', ''), ('(epsilon_r 0)', '(epsilon_r 4)'),
                 ('(epsilon_r 4) (epsilon_r 5)', '(epsilon_r 4)')]:
        value = layer(f'(thickness .08) {a} addsublayer (thickness .12) {b}')
        assert value['thickness_nm'] == 200_000
        assert 'epsilon_r' not in value


def test_stackup_sheets_reject_incomplete_or_ambiguous_thickness():
    for body in (
        '(type core) addsublayer (thickness .2)',
        '(type core) (thickness .1) addsublayer',
        '(type core) (thickness .1) addsublayer addsublayer (thickness .2)',
        '(type core) (thickness .1) (thickness .2) addsublayer (thickness .3)',
        '(type core) (thickness -.01) addsublayer (thickness .1)',
        '(type core) (thickness 0) addsublayer (thickness .1)',
        '(type prepreg) (thickness 200) addsublayer (thickness .1)',
        '(type copper) (thickness .02) addsublayer (thickness .01)',
    ):
        board = f'(kicad_pcb (setup (stackup (layer X {body}))))'
        with pytest.raises(bridge.UnsupportedBoard, match='sheet'):
            bridge._parse_pcb_stackup(board.encode())


def test_tier5_stackup_utf8_collinear_bowtie_and_parse_last_json_line():
    # GAP-04: UTF-8 layer names and escaped S-expression strings
    sexpr = b'(kicad_pcb (setup (stackup (layer "\xc2\xb5Cu" (type "copper") (thickness 0.035)) (layer "In\\"1\\\\Cu" (type "copper") (thickness 0.035)))))'
    parsed = bridge._parse_pcb_stackup(sexpr)
    assert [layer['name'] for layer in parsed] == ['µCu', 'In"1\\Cu']

    # GAP-08: zero-area bowtie and folded 5-point ring rejected
    assert bridge._is_collinear_ring([[0, 0], [1000, 1000], [1000, 0], [0, 1000]]) is True
    assert bridge._is_collinear_ring([[0, 0], [1000, 0], [1000, 1000], [1000, 0], [0, 0]]) is True
    assert bridge._is_collinear_ring([[0, 0], [1000, 0], [1000, 1000], [0, 1000]]) is False

    # GAP-05: parse_last_json_line edge cases
    from tests.e2e_rust_router.drivers import parse_last_json_line
    assert parse_last_json_line('{"a": 1} [1, 2]') is None
    assert parse_last_json_line('{"a": 1}\n[1, 2]') is None
    assert parse_last_json_line('{"ok": 1}\n{"ok": 2') is None
    assert parse_last_json_line('{"a": NaN}') is None
    assert parse_last_json_line('{"a": Infinity}') is None
    assert parse_last_json_line('{"a": 1} {"b": 2}') == {'b': 2}
    assert parse_last_json_line('{"msg": "hi\\n"} {"b": 2}') == {'b': 2}









@pytest.mark.parametrize('options,should_publish', [
    ([], True),
    (['--protect', 'existing'], True),
    (['--diff-pairs', 'auto'], True),
    (['--nets', 'SIGNAL', 'OBSTACLE'], True),
    (['--protect', 'locked', '--nets', 'S*', 'OBS*',
      '--layer-policy-json', '{"signal_layers":["F.Cu","B.Cu"],"per_net_signal_layers":{"OBSTACLE":["F.Cu"]}}'],
     True),
    (['--nets', 'SIGNAL'], False),
])
def test_route_native_repairs_ground_split_by_signal_on_refill(
        native_board, guarded_cli, tmp_path, options, should_publish):
    board = pcbnew.LoadBoard(str(native_board))
    signal = board.FindNet('SIGNAL').GetNetCode()
    ground = board.FindNet('OBSTACLE').GetNetCode()
    for track in list(board.GetTracks()):
        board.Remove(track)
    # A signal on B.Cu crosses a narrow ground pour between two plated pads.
    for fp in board.GetFootprints():
        pad = next(iter(fp.Pads()))
        pad.SetAttribute(pcbnew.PAD_ATTRIB_PTH)
        pad.SetDrillSize(pcbnew.VECTOR2I(400000, 400000))
        pad.SetLayerSet(pcbnew.LSET.AllCuMask())
        pad.SetNetCode(ground)
    surface_pads = [('S1', signal, 10_000_000, 4_000_000), ('S2', signal, 10_000_000, 16_000_000)]
    scoped = '--nets' in options
    if scoped:
        board.Add(pcbnew.NETINFO_ITEM(board, 'AUX', 3))
        surface_pads.extend([('A1', 3, 2_000_000, 2_000_000), ('A2', 3, 4_000_000, 2_000_000)])
    for ref, net, x, y in surface_pads:
        fp = pcbnew.FOOTPRINT(board)
        fp.SetReference(ref)
        fp.SetPosition(pcbnew.VECTOR2I(x, y))
        pad = pcbnew.PAD(fp)
        pad.SetPosition(fp.GetPosition())
        pad.SetNumber('1')
        pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
        pad.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
        pad.SetSize(pcbnew.VECTOR2I(1_000_000, 1_000_000))
        bottom = pcbnew.LSET()
        bottom.AddLayer(pcbnew.B_Cu)
        pad.SetLayerSet(bottom)
        pad.SetNetCode(net)
        fp.Add(pad)
        board.Add(fp)
    plane = pcbnew.ZONE(board)
    plane.SetLayer(pcbnew.B_Cu)
    plane.SetNetCode(ground)
    plane.SetPadConnection(pcbnew.ZONE_CONNECTION_FULL)
    _add_rect_outline(plane.Outline(), 1_000_000, 8_000_000, 19_000_000, 12_000_000)
    board.Add(plane)
    fixed = pcbnew.PCB_TRACK(board)
    fixed.SetNetCode(ground)
    fixed.SetLayer(pcbnew.F_Cu)
    fixed.SetWidth(200_000)
    fixed.SetStart(pcbnew.VECTOR2I(3_000_000, 10_000_000))
    fixed.SetEnd(pcbnew.VECTOR2I(3_800_000, 10_000_000))
    fixed.SetLocked(True)
    board.Add(fixed)
    assert pcbnew.SaveBoard(str(native_board), board)
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    source_bytes = native_board.read_bytes()
    destination = tmp_path / 'published'
    destination.mkdir()
    candidate = destination / 'repaired.kicad_pcb'
    process = run([str(engine), 'route-native', str(native_board), str(candidate), *options], check=False)
    op = json.loads(process.stdout)
    assert native_board.read_bytes() == source_bytes
    if not should_publish:
        assert op['status'] == 'native_validation_failed' and process.returncode != 0
        assert 'excluded net OBSTACLE' in op['reason']
        assert all(p['phase'] != 'rust_refill_repair' for p in op['phases'])
        assert list(destination.iterdir()) == []
        return
    assert process.returncode == 0, op.get('reason')
    assert any(p['phase'] == 'rust_refill_repair' and p['status'] == 'ok' for p in op['phases'])
    assert op['publication']['published']
    saved = pcbnew.LoadBoard(str(candidate))
    saved.BuildConnectivity()
    retained = next(t for t in saved.GetTracks() if bridge.item_id(t) == bridge.item_id(fixed))
    assert retained.IsLocked() and retained.GetNetname() == 'OBSTACLE'
    assert (retained.GetStart(), retained.GetEnd(), retained.GetLayer(), retained.GetWidth()) == (
        fixed.GetStart(), fixed.GetEnd(), fixed.GetLayer(), fixed.GetWidth())
    assert {t.GetNetname() for t in saved.GetTracks() if bridge.item_id(t) != bridge.item_id(fixed)} == {
        'SIGNAL', 'OBSTACLE'}
    if '--layer-policy-json' in options:
        ground_repairs = [t for t in saved.GetTracks() if t.GetNetname() == 'OBSTACLE'
                          and bridge.item_id(t) != bridge.item_id(fixed)]
        assert ground_repairs and all(t.GetClass() == 'PCB_TRACK' and t.GetLayer() == pcbnew.F_Cu
                                      for t in ground_repairs)
    final = bridge.native_violations(candidate, tmp_path / 'repaired-drc.json', refill_zones=True)
    if scoped:
        assert bridge._native_opens_by_net(final, bridge._native_copper_components(saved)[0]) == {'AUX': 1}
    else:
        assert not final['unconnected_items']
    assert not [v for v in final['violations'] if v['severity'] == 'error']

@pytest.mark.parametrize('allowed,expected', [(None, 'B.Cu'), (['F.Cu'], 'F.Cu')])
def test_route_native_layer_policy_is_applied_to_saved_four_layer_copper(
        native_board, guarded_cli, tmp_path, allowed, expected):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.LoadBoard(str(native_board))
    board.SetCopperLayerCount(4)
    for pad in board.GetPads():
        pad.SetAttribute(pcbnew.PAD_ATTRIB_PTH)
        pad.SetDrillSize(pcbnew.VECTOR2I(400_000, 400_000))
        pad.SetLayerSet(pad.PTHMask())
    assert pcbnew.SaveBoard(str(native_board), board)
    source = native_board.read_bytes()
    rules = tmp_path / 'rules.json'
    rules.write_text(json.dumps(RULES))
    policy = {'signal_layers': ['F.Cu', 'B.Cu'], 'layer_costs': [1000, 1]}
    if allowed:
        policy['per_net_signal_layers'] = {'SIGNAL': allowed}
    output = tmp_path / 'routed.kicad_pcb'
    request = tmp_path / 'request.json'
    run_result = run([str(engine), 'route-native', str(native_board), str(output),
                      '--rules', str(rules), '--layer-policy-json', json.dumps(policy),
                      '--save-request', str(request)], check=False)
    operation = json.loads(run_result.stdout)
    assert operation['status'] == 'complete', operation.get('failure')
    assert run_result.returncode == 0
    assert json.loads(request.read_text())['routing_options']['layer_policy'] == policy
    saved = pcbnew.LoadBoard(str(output))
    signal = [t for t in saved.GetTracks() if t.GetNetname() == 'SIGNAL']
    tracks = [t for t in signal if not isinstance(t, pcbnew.PCB_VIA)]
    assert tracks and {saved.GetLayerName(t.GetLayer()) for t in tracks} == {expected}
    if allowed:
        assert all(not isinstance(t, pcbnew.PCB_VIA) for t in signal)
    assert native_board.read_bytes() == source

@pytest.mark.parametrize('source_at,via_at,diameter', [
    ((5_000_000, 16_200_000), (30_000_000, 16_000_000), 500_000),
    ((15_800_000, 30_000_000), (16_000_000, 5_000_000), 600_000),
])
def test_native_track_lands_inside_the_existing_via(source_at, via_at, diameter, guarded_cli, tmp_path):
    from tests.e2e_rust_router.kicad_verify import BoardBuilder

    fixture = BoardBuilder(copper_layers=4, seed=22711)
    fixture.set_rect_outline(0, 0, 40_000_000, 40_000_000)
    load_at = tuple(c + 2_000_000 for c in via_at)
    for ref, at, layer in [('SRC', source_at, pcbnew.F_Cu), ('LOAD', load_at, pcbnew.B_Cu)]:
        footprint = fixture.add_footprint(ref, at)
        fixture.add_pad(footprint, '1', 'N', at, size_nm=(700_000, 700_000), layers=[layer])
    via = fixture.add_via('N', via_at, diameter, 300_000, locked=True)
    fixture.add_track('N', via_at, load_at, 200_000, layer=pcbnew.B_Cu, locked=True)
    fixture.set_project_rules()
    source = fixture.save(tmp_path / 'source').pcb_path
    assert len(run_native_drc(source).unconnected_items) == 1
    run, _ = guarded_cli
    output = tmp_path / 'routed.kicad_pcb'
    run([str(_built_rust_engine(run)), 'route-native', str(source), str(output)])
    result = run_native_drc(output, sidecar_source=source)
    assert not result.unconnected_items and not result.violations

    saved = pcbnew.LoadBoard(str(output))
    copper = list(saved.GetTracks())
    vias = [t for t in copper if t.GetClass() == 'PCB_VIA']
    assert len(vias) == 1 and vias[0].m_Uuid.AsString() == via.m_Uuid.AsString()
    ends = [p for t in copper if t.GetClass() == 'PCB_TRACK' and t.GetLayer() == pcbnew.F_Cu
            for p in (t.GetStart(), t.GetEnd())]
    assert any(4 * ((p.x - via_at[0]) ** 2 + (p.y - via_at[1]) ** 2) <= diameter ** 2 for p in ends), (
        'the only route to the via ends outside its copper body', via_at, diameter, ends)


def test_route_native_per_net_policy_refuses_through_via_crossing_excluded_inner_layers(
        native_board, guarded_cli, tmp_path):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.LoadBoard(str(native_board))
    board.SetCopperLayerCount(4)
    back = pcbnew.LSET()
    back.AddLayer(pcbnew.B_Cu)
    next(iter(board.GetPads())).SetLayerSet(back)
    assert pcbnew.SaveBoard(str(native_board), board)
    original = native_board.read_bytes()
    rules = tmp_path / 'rules.json'
    rules.write_text(json.dumps(RULES))
    policy = {'signal_layers': ['F.Cu', 'B.Cu'],
              'per_net_signal_layers': {'SIGNAL': ['F.Cu', 'B.Cu']}}
    target = tmp_path / 'out.kicad_pcb'
    result = run([str(engine), 'route-native', str(native_board), str(target), '--rules', str(rules),
                  '--layer-policy-json', json.dumps(policy)], check=False)
    assert result.returncode != 0
    assert json.loads(result.stdout)['status'] == 'unroutable'
    assert native_board.read_bytes() == original
    assert not target.exists()


def test_layer_policy_inventory_preserves_independent_via_diameters(tmp_path):
    source = ROOT / 'fixtures/route_demo/route_demo.kicad_pcb'
    board = pcbnew.LoadBoard(str(source))
    via = next(item for item in board.GetTracks() if item.GetClass() == 'PCB_VIA')
    uid = via.m_Uuid.AsString()
    top = int(via.GetWidth(pcbnew.F_Cu))
    via.Padstack().SetMode(pcbnew.PADSTACK.MODE_FRONT_INNER_BACK)
    via.SetWidth(pcbnew.B_Cu, top + 50_000)
    candidate = tmp_path / 'candidate.kicad_pcb'
    assert pcbnew.SaveBoard(str(candidate), board, True)
    output = tmp_path / 'inventory.json'
    proc = subprocess.run([sys.executable, str(ROOT / 'tools/rust_engine_kicad.py'),
                           'measure-layer-policy', str(source), str(candidate), str(output),
                           '--pour-area-loss', '0.5'],
                          capture_output=True, text=True, check=True)
    assert 'PCB_VIA::GetWidth called without a layer argument' not in proc.stderr
    facts = json.loads(output.read_bytes())
    before, after = (next(v for v in facts[key]['vias'] if v['uuid'] == uid)
                     for key in ('source', 'candidate'))
    assert before['diameter'] == after['diameter'] == top
    assert 'diameters_by_layer' not in before
    assert after['diameters_by_layer'] == {'F.Cu': top, 'B.Cu': top + 50_000}


def test_layer_policy_probe_measures_saved_track_and_rule_bytes_without_changing_input(native_board, tmp_path):
    board = native_board
    rules = board.with_suffix('.kicad_dru')
    rules.write_text('(version 1)\n')
    output = tmp_path / 'policy.json'
    data = board.read_bytes()
    subprocess.run([sys.executable, str(ROOT / 'tools/rust_engine_kicad.py'), 'measure-layer-policy',
                    str(board), str(board), str(output), '--pour-area-loss', '0.5'], check=True)
    facts = json.loads(output.read_bytes())
    assert facts['source'] == facts['candidate']
    assert facts['candidate']['sha256'] == hashlib.sha256(data).hexdigest()
    track, = facts['candidate']['tracks']
    assert (track['net'], track['layer'], track['width']) == ('OBSTACLE', 'F.Cu', 250000)
    assert facts['sidecars']['.kicad_dru'] == hashlib.sha256(rules.read_bytes()).hexdigest()
    assert facts['pour'] == {'area_loss_limit_pct': 0.5, 'layers': []}
    assert board.read_bytes() == data


def test_scoped_readback_uses_native_copper_components(native_board, tmp_path):
    multiterminal_board(native_board, 'preconnected')
    original = pcbnew.LoadBoard(str(native_board))
    original.BuildConnectivity()
    before = bridge.native_violations(native_board, tmp_path / 'before.json')
    signal = {bridge.item_id(pad): pad for pad in original.GetPads() if pad.GetNetname() == 'SIGNAL'}
    # Substitute an equivalent endpoint in an actual KiCad ratsnest edge.
    after = json.loads(json.dumps(before))
    endpoints = (endpoint for finding in after['unconnected_items'] for endpoint in finding['items'])
    for endpoint in endpoints:
        pad = signal.get(endpoint['uuid'])
        if pad is None:
            continue
        others = [peer for peer in original.GetConnectivity().GetConnectedItems(pad)
                  if isinstance(peer, pcbnew.PAD) and bridge.item_id(peer) != endpoint['uuid']]
        if others:
            endpoint['uuid'] = bridge.item_id(others[0])
            break
    else:
        pytest.fail('fixture needs an open whose endpoint has another connected pad')
    bridge._verify_saved_connectivity(original, native_board, before, after, {'OBSTACLE'})

    # A second edge on an untouched net still fails even with identical copper.
    after['unconnected_items'].append(after['unconnected_items'][0])
    with pytest.raises(bridge.NativeValidationError, match='new open connections'):
        bridge._verify_saved_connectivity(original, native_board, before, after, {'OBSTACLE'})

    # Exchange two same-net connections. The total native open count stays
    # fixed, but an original pad pair on the unselected net loses its path.
    trunk = next(track for track in original.GetTracks() if tuple(track.GetStart()) == (3000000, 3000000))
    trunk.SetStart(pcbnew.VECTOR2I(3000000, 17000000))
    candidate = tmp_path / 'changed.kicad_pcb'
    assert pcbnew.SaveBoard(str(candidate), original)
    changed = pcbnew.LoadBoard(str(candidate))
    changed.BuildConnectivity()
    after = bridge.native_violations(candidate, tmp_path / 'after.json')
    assert len(after['unconnected_items']) == len(before['unconnected_items'])
    with pytest.raises(bridge.NativeValidationError, match='lost an original connection on SIGNAL'):
        bridge._verify_saved_connectivity(changed, native_board, before, after, {'OBSTACLE'})


def test_native_apply_limits_every_copper_edit_to_the_selected_nets(tmp_path, guarded_cli):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    source = ROOT / 'fixtures/route_demo/route_demo.kicad_pcb'
    request = tmp_path / 'selected.json'
    routed = tmp_path / 'selected.kicad_pcb'
    run([str(engine), 'route-native', str(source), str(routed), '--nets', '!SIG_A', '!SIG_B',
         '--protect', 'existing', '--save-request', str(request)])
    result = tmp_path / 'result.json'
    run([str(engine), str(request), str(result)])
    plan = json.loads(result.read_bytes())
    options = json.loads(request.read_bytes())
    codes = {net['name']: net['id'] for net in options['nets']}
    excluded = {codes['/SIG_A'], codes['/SIG_B']}
    assert plan['added_tracks'] and not any(t['net'] in excluded for t in plan['added_tracks'])

    # Rebind only the equivalent selection spelling. The standalone adapter
    # must enforce the native board's net names on every proposed edit.
    options['routing_options']['net_filters'] = ['!SIG_[AB]']
    request.write_text(json.dumps(options))
    plan['request_sha256'] = hashlib.sha256(request.read_bytes()).hexdigest()
    result.write_text(json.dumps(plan))
    target = tmp_path / 'applied.kicad_pcb'
    command = ['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'), 'apply',
               str(source), str(result), str(target), '--request', str(request)]
    run(command)
    original = pcbnew.LoadBoard(str(source))
    saved = pcbnew.LoadBoard(str(target))
    def copper(board):
        records = {}
        for item in board.GetTracks():
            if isinstance(item, pcbnew.PCB_VIA):
                geometry = (tuple(item.GetPosition()), item.TopLayer(), item.BottomLayer(),
                            item.GetWidth(item.TopLayer()), item.GetDrillValue(), item.GetViaType())
            else:
                geometry = (tuple(item.GetStart()), tuple(item.GetEnd()), item.GetLayer(), item.GetWidth())
            records[bridge.item_id(item)] = (item.GetNetCode(), item.IsLocked(), geometry)
        return records

    old, new = copper(original), copper(saved)
    assert old and all(new[key] == geometry for key, geometry in old.items())
    assert new.keys() - old.keys()
    assert all(new[key][0] not in excluded for key in new.keys() - old.keys())
    target.unlink()

    track = dict(plan['added_tracks'][0], id=str(uuid.uuid4()), net=codes['/SIG_A'])
    via = dict(id=str(uuid.uuid4()), net=codes['/SIG_B'], at=[1_000_000, 1_000_000],
               diameter_nm=600_000, drill_nm=300_000, start_layer='F.Cu', end_layer='B.Cu',
               kind='through', locked=False)
    allowed = plan['added_tracks'][0]['net']
    name = next(name for name, code in codes.items() if code == allowed)
    pair = {'pos_net': allowed, 'pos_name': name, 'neg_net': codes['/SIG_A'], 'neg_name': '/SIG_A'}
    for field, edits, message in [
            ('added_tracks', [*plan['added_tracks'], track], 'outside --nets selection'),
            ('added_vias', [via], 'outside --nets selection'),
            ('diff_pairs', [pair], 'outside --nets selection'),
            ('bus_groups', [[allowed, codes['/SIG_B']]], 'outside --nets selection'),
            ('removed_track_ids', [next(iter(old))], 'cannot remove input copper'),
            ('removed_via_ids', [via['id']], 'unsupported fields')]:
        result.write_text(json.dumps({**plan, field: edits}))
        refused = run(command, check=False)
        assert refused.returncode == 2 and message in refused.stderr
        assert not target.exists()

    # Unchanged global open counts do not prove the selected groups were joined.
    result.write_text(json.dumps({**plan, 'added_tracks': [], 'added_vias': []}))
    refused = run(command, check=False)
    assert refused.returncode == 2 and 'open connections on selected nets' in refused.stderr
    assert not target.exists()

    for malformed, reason in [({'net_filters': '!SIG_[AB]'}, 'list of patterns'),
                              ({'net_filters': [True]}, 'nonempty patterns'),
                              ({'protect_mode': 'unknown'}, 'invalid protect_mode')]:
        options['routing_options'] = malformed
        request.write_text(json.dumps(options))
        result.write_text(json.dumps({**plan, 'request_sha256': hashlib.sha256(request.read_bytes()).hexdigest()}))
        refused = run(command, check=False)
        assert refused.returncode == 2 and reason in refused.stderr
        assert not target.exists()


def test_native_scope_resolves_literal_bus_lanes_and_active_low_sheet_names():
    names = {1: '/bank/D[0]', 2: '/bank/D0', 3: '/bank/!RESET', 4: '/other/D1'}
    assert bridge._selected_net_codes(names, {'net_filters': ['D[[]0]']}) == {1}
    assert bridge._selected_net_codes(names, {'net_filters': ['D[01]', '!/other/*']}) == {2}
    assert bridge._selected_net_codes(names, {'net_filters': [r'\!RESET']}) == {3}
    assert bridge._selected_net_codes(names, {'net_filters': [r'!\!RESET']}) == {1, 2, 4}
    for invalid in [None, [''], ['!'], [True], ['!RESET'], ['missing']]:
        with pytest.raises(ValueError):
            bridge._selected_net_codes(names, {'net_filters': invalid})


def test_native_apply_distinguishes_bus_lane_from_bracket_class(native_board, guarded_cli):
    run, _ = guarded_cli
    # Only the literal bus lane has unjoined terminals. The other net owns
    # the barrier already present in this board.
    doc = native_board.read_text().replace('"SIGNAL"', '"/bank/D[0]"').replace('"OBSTACLE"', '"/bank/D0"')
    native_board.write_text(doc)
    expected = bridge.export_board(native_board, RULES, 100000)
    lane = next(n['id'] for n in expected['nets'] if n['name'] == '/bank/D[0]')
    req = native_board.with_name('request.json')
    plan = native_board.with_name('plan.json')
    out = native_board.with_name('literal-lane.kicad_pcb')
    cmd = ['/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'), 'apply',
           str(native_board), str(plan), str(out), '--request', str(req)]
    tracks = [dict(t, net=lane) for t in connection_tracks()]
    for pattern in ('D[0]', 'D[[]0]'):
        expected['routing_options'] = {'net_filters': [pattern]}
        req.write_text(json.dumps(expected))
        plan.write_text(json.dumps({'version': 3, 'status': 'complete', 'source_id': expected['source_id'],
                                    'request_sha256': hashlib.sha256(req.read_bytes()).hexdigest(),
                                    'added_tracks': tracks, 'removed_track_ids': [],
                                    'expanded_states': 0, 'work_used': 0}))
        result = run(cmd, check=False)
        if pattern == 'D[0]':
            assert result.returncode == 2 and 'outside --nets selection' in result.stderr
            assert not out.exists()
        else:
            assert result.returncode == 0, result.stderr
            saved = pcbnew.LoadBoard(str(out))
            assert {bridge.item_id(t) for t in saved.GetTracks() if t.GetNetname() == '/bank/D[0]'} == {
                t['id'] for t in tracks}


@pytest.mark.parametrize('kind', ['lib_footprint_issues', 'text_height', 'clearance'])
def test_roundtrip_drc_marker_location(kind):
    item = {'uuid': str(uuid.uuid4()), 'pos': {'x': 2, 'y': 3}, 'description': 'Footprint J1'}
    marker = {'uuid': str(uuid.UUID(int=0)), 'pos': {'x': 4, 'y': 5}, 'description': 'Rule Area on F.Cu'}
    finding = {'type': kind, 'severity': 'warning', 'description': 'unchanged rule', 'items': [item, marker]}
    moved = {**marker, 'pos': {'x': 9, 'y': 10}}
    key = bridge.native_finding_key
    assert (key(finding) == key({**finding, 'items': [item, moved]})) == (kind != 'clearance')
    assert key(finding) != key({**finding, 'items': [{**item, 'pos': moved['pos']}, marker]})
    assert key(finding) != key({**finding, 'description': 'worse measured value'})
    assert key(finding) != key({**finding, 'severity': 'error'})


def test_route_native_m3_threads_bridge_mode_and_content_hash(native_board, guarded_cli, tmp_path):
    run, audit_log = guarded_cli
    engine = _built_rust_engine(run)
    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(RULES))

    out = tmp_path / 'm3-rust.kicad_pcb'
    res = run([
        str(engine), 'route-native', str(native_board), str(out),
        '--rules', str(rules_path),
        '--threads', '2',
        '--bridge-mode', 'auto',
    ], check=False)
    assert res.returncode == 0, res.stderr
    op = json.loads(res.stdout)
    assert op['export_backend'] == 'rust'
    assert op['apply_backend'] == 'rust'
    assert op['threads_used'] == 2
    assert op['winning_arm'] is not None
    assert not audit_log.exists()

    # Non-stock native-bridge content falls back to full subprocess execution.
    copied_bridge = tmp_path / 'modified_bridge.py'
    copied_bridge.write_text(
        (ROOT / 'tools/rust_engine_kicad.py').read_text() + '\n# modified-content-sentinel\n'
    )
    out_mod = tmp_path / 'm3-modified-bridge.kicad_pcb'
    res_mod = run([
        str(engine), 'route-native', str(native_board), str(out_mod),
        '--rules', str(rules_path),
        '--native-bridge', str(copied_bridge),
    ], check=False)
    assert res_mod.returncode == 0, res_mod.stderr
    op_mod = json.loads(res_mod.stdout)
    assert op_mod['export_backend'] == 'python'
    assert op_mod['apply_backend'] == 'python'

    for bad_args in (['--threads', '0'], ['--bridge-mode', 'bogus']):
        bad = run([
            str(engine), 'route-native', str(native_board), str(tmp_path / 'bad.kicad_pcb'),
            '--rules', str(rules_path), *bad_args,
        ], check=False)
        assert bad.returncode == 8


def test_route_native_decoupled_python_export_rust_apply_on_copper_text(native_board, guarded_cli, tmp_path):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(RULES))

    board_text = native_board.read_text()
    copper_text_node = '\n  (gr_text "M3TXT" (at 10 2 0) (layer "F.Cu") (effects (font (size 1 1) (thickness 0.15))))\n'
    idx = board_text.rfind(')')
    native_board.write_text(board_text[:idx] + copper_text_node + board_text[idx:])

    refused = run([
        str(engine), 'route-native', str(native_board), str(tmp_path / 'refused.kicad_pcb'),
        '--rules', str(rules_path),
        '--bridge-mode', 'rust',
    ], check=False)
    assert refused.returncode == 2

    out = tmp_path / 'decoupled.kicad_pcb'
    res = run([
        str(engine), 'route-native', str(native_board), str(out),
        '--rules', str(rules_path),
        '--bridge-mode', 'auto',
    ], check=False)
    assert res.returncode == 0, res.stderr
    op = json.loads(res.stdout)
    assert op['export_backend'] == 'python'
    assert op['export_fallback_reason'] == 'copper_or_mask_text'
    assert op['apply_backend'] == 'rust'
    assert out.exists()


@pytest.fixture
def zoned_text_source(native_board, tmp_path):
    board = pcbnew.LoadBoard(str(native_board))
    zone = pcbnew.ZONE(board)
    zone.SetLayer(pcbnew.F_Cu)
    zone.SetNet(next(n for n in board.GetNetsByNetcode().values() if n.GetNetname() == 'SIGNAL'))
    _add_rect_outline(zone.Outline(), 16_000_000, 14_000_000, 19_000_000, 17_000_000)
    board.Add(zone)
    source = tmp_path / 'text-zone.kicad_pcb'
    assert pcbnew.SaveBoard(str(source), board)
    prefix, end = source.read_text().rsplit(')', 1)
    # KiCad derives the individual glyph stroke IDs from the text UUID.
    # An omitted UUID would get a different random value on every load.
    source.write_text(prefix + '(gr_text "ABC" (at 10 2 0) (layer "F.Cu") '
                      '(uuid "10000000-0000-4000-8000-000000000123") '
                      '(effects (font (size 1 1) (thickness 0.15)))))' + end)
    rules = tmp_path / 'rules.json'
    rules.write_text(json.dumps(RULES))
    return source, rules


def test_native_refill_retains_outer_layer_only_mounting_holes(zoned_text_source, guarded_cli, tmp_path):
    run, _ = guarded_cli
    source, rules = zoned_text_source
    board = pcbnew.LoadBoard(str(source))
    fp = pcbnew.FOOTPRINT(board)
    fp.SetReference('MH1')
    fp.SetPosition(pcbnew.VECTOR2I(3_000_000, 3_000_000))
    board.Add(fp)
    hole = pcbnew.PAD(fp)
    hole.SetAttribute(pcbnew.PAD_ATTRIB_NPTH)
    hole.SetPosition(fp.GetPosition())
    hole.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
    hole.SetSize(pcbnew.VECTOR2I(800_000, 800_000))
    hole.SetDrillSize(pcbnew.VECTOR2I(800_000, 800_000))
    hole.SetLayerSet(hole.UnplatedHoleMask())
    fp.Add(hole)
    assert pcbnew.SaveBoard(str(source), board)
    text = source.read_text()
    assert text.count('(layers "*.Cu" "*.Mask")') == 1
    source.write_text(text.replace('(layers "*.Cu" "*.Mask")', '(layers "F&B.Cu" "*.Mask")'))
    original = source.read_bytes()

    def pads(path):
        loaded = pcbnew.LoadBoard(str(path))
        return {p.m_Uuid.AsString(): (p.GetLayerSet().FmtHex(), tuple(p.GetPosition()))
                for p in loaded.GetPads()}

    target = tmp_path / 'outer-only.kicad_pcb'
    proc = run([str(_built_rust_engine(run)), 'route-native', str(source), str(target),
                '--threads', '1', '--protect', 'existing', '--rules', str(rules)])
    op = json.loads(proc.stdout)
    assert op['status'] == 'complete' and op['apply_backend'] == 'rust'
    assert source.read_bytes() == original
    assert pads(source) == pads(target)
    assert '(layers "F&B.Cu" "*.Mask")' in target.read_text()
    checks = [phase for phase in op['phases'] if 'outer-layer pads' in (phase.get('detail') or '')]
    assert len(checks) == 1
    assert {'--refill-zones', '--save-board'} <= set(checks[0]['child']['argv'])


def test_dual_face_native_portfolio_preserves_budget_and_ordinary_route(
        native_board, guarded_cli, tmp_path):
    """A native measurement can spend one strategy's allowance after an ordinary miss."""
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.LoadBoard(str(native_board))
    for track in list(board.GetTracks()):
        board.Remove(track)

    # Carry a single fixed plane net on both sides. The long plated pad
    # blocks a direct connection between the two existing signal pads.
    plane = board.FindNet('OBSTACLE')
    fp = pcbnew.FOOTPRINT(board)
    fp.SetReference('J3')
    fp.SetPosition(pcbnew.VECTOR2I(10_000_000, 10_000_000))
    board.Add(fp)
    pad = pcbnew.PAD(fp)
    pad.SetNumber('1')
    pad.SetPosition(fp.GetPosition())
    pad.SetAttribute(pcbnew.PAD_ATTRIB_PTH)
    pad.SetLayerSet(pcbnew.LSET.AllCuMask())
    pad.SetShape(pcbnew.PAD_SHAPE_RECT)
    pad.SetSize(pcbnew.VECTOR2I(1_000_000, 14_000_000))
    pad.SetDrillSize(pcbnew.VECTOR2I(400_000, 400_000))
    pad.SetNetCode(plane.GetNetCode())
    fp.Add(pad)
    for face in (pcbnew.F_Cu, pcbnew.B_Cu):
        zone = pcbnew.ZONE(board)
        zone.SetLayer(face)
        zone.SetNet(plane)
        zone.SetPadConnection(pcbnew.ZONE_CONNECTION_FULL)
        _add_rect_outline(zone.Outline(), 7_000_000, 3_000_000, 13_000_000, 17_000_000)
        board.Add(zone)
    pcbnew.ZONE_FILLER(board).Fill(board.Zones())
    assert pcbnew.SaveBoard(str(native_board), board)
    original = native_board.read_bytes()
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(RULES))

    attempts = []
    for threads in (7, 8):
        output = tmp_path / f'limited-{threads}.kicad_pcb'
        proc = run([str(engine), 'route-native', str(native_board), str(output),
                    '--rules', str(rules_path), '--threads', str(threads),
                    '--max-expansions', '1'], check=False)
        op = json.loads(proc.stdout)
        assert proc.returncode == 4 and op['status'] == 'budget_exhausted', op.get('reason')
        assert not op['publication']['published'] and not output.exists()
        assert op['staging']['cleaned_up'] and native_board.read_bytes() == original
        assert op['routing']['expanded_states'] <= 1
        fallback = [p for p in op['phases'] if p['phase'] == 'measured_islands']
        assert len(fallback) == (1 if threads == 8 else 0)
        if fallback:
            assert fallback[0]['status'] == 'failed'
        attempts.append((op['request']['request_sha256'], op['routing']))
    assert attempts[0] == attempts[1]

    output = tmp_path / 'connected.kicad_pcb'
    proc = run([str(engine), 'route-native', str(native_board), str(output),
                '--rules', str(rules_path), '--threads', '8'])
    op = json.loads(proc.stdout)
    assert op['winning_arm'] and op['winning_arm'] != 'measured_islands'
    assert not any(p['phase'] in ('measured_islands', 'measure_refilled_copper')
                   for p in op['phases'])
    assert op['publication']['published'] and output.exists()
    assert native_board.read_bytes() == original
    drc = bridge.native_violations(output, tmp_path / 'connected.json', refill_zones=True)
    assert not drc['unconnected_items']
    assert not [v for v in drc['violations'] if v['severity'] == 'error']


def test_zoned_fallback_reuses_a_separate_source_check(zoned_text_source, guarded_cli, tmp_path):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    source, rules = zoned_text_source
    original = source.read_bytes()
    hashes = set()
    for threads in (1, 2):
        destination = tmp_path / f'out-{threads}.kicad_pcb'
        res = run([str(engine), 'route-native', str(source), str(destination),
                   '--threads', str(threads), '--rules', str(rules)])
        op = json.loads(res.stdout)
        assert op['export_backend'] == 'python'
        assert op['export_fallback_reason'] == 'copper_or_mask_text'
        assert op['apply_backend'] == 'rust'
        reference = [phase for phase in op['phases'] if phase['phase'] == 'native_reference_drc']
        assert len(reference) == (1 if threads == 2 else 0)
        if reference:
            child = reference[0]['child']
            assert child['exit_code'] == 0
            assert {'--refill-zones', '--save-board', '--severity-all'} <= set(child['argv'])
        assert destination.exists() and source.read_bytes() == original
        hashes.add(op['request']['request_sha256'])
    assert len(hashes) == 1


@pytest.mark.parametrize('fail_export', [False, True])
def test_zoned_fallback_child_failure_blocks_publication(
        zoned_text_source, guarded_cli, tmp_path, fail_export):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    source, rules = zoned_text_source
    destination = tmp_path / 'out.kicad_pcb'
    # Only this child sees the failure fixture. In the exporter-failure
    # case a rendezvous ensures the reference child is already running.
    marker = tmp_path / 'reference.pid'
    cli = tmp_path / 'kicad-cli'
    cli.write_text(f'''#!/usr/bin/python3
import os, pathlib, time
pathlib.Path({str(marker)!r}).write_text(str(os.getpid()))
if {fail_export}:
    time.sleep(60)
raise SystemExit(73)
''')
    cli.chmod(0o700)
    cmd = [str(engine), 'route-native', str(source), str(destination),
           '--threads', '2', '--rules', str(rules), '--timeout-ms', '20000']
    if fail_export:
        exporter = tmp_path / 'export-failure'
        exporter.write_text(f'''#!/usr/bin/python3
import pathlib, time
while not pathlib.Path({str(marker)!r}).exists():
    time.sleep(0.01)
raise SystemExit(75)
''')
        exporter.chmod(0o700)
        cmd.extend(['--python', str(exporter)])
    res = subprocess.run(cmd, cwd=ROOT, env=dict(os.environ, PATH=f"{tmp_path}{os.pathsep}{os.environ['PATH']}"),
                         capture_output=True, text=True, timeout=35)
    op = json.loads(res.stdout)
    assert res.returncode != 0 and not destination.exists()
    assert op['status'] == ('child_process_error' if fail_export else 'native_validation_failed')
    failure = next(p for p in op['phases'] if p['status'] == 'failed')
    assert failure['phase'] == ('native_export' if fail_export else 'native_reference_drc')
    assert failure['child']['exit_code'] == (75 if fail_export else 73)
    with pytest.raises(ProcessLookupError):
        os.kill(int(marker.read_text()), 0)


@pytest.mark.parametrize('payload', [b'', b'X', b'R', b'Rbad\0path', b'R' + b'x' * 65537],
                         ids=['eof', 'wrong-signal', 'no-candidate', 'nul', 'oversized'])
def test_pour_worker_rejects_incomplete_parent_input(tmp_path, monkeypatch, payload):
    import io
    before = tmp_path / 'reference.kicad_pcb'
    before.write_bytes(b'(kicad_pcb)')
    stream = io.TextIOWrapper(io.BytesIO(payload))
    monkeypatch.setattr(sys, 'stdin', stream)
    with patch.object(bridge, '_extract_pour_facts', return_value={}) as extract:
        with pytest.raises(bridge.NativeValidationError, match='refilled'):
            bridge.pour_facts(before, None)
        assert extract.call_count == int(payload.startswith(b'R'))


@pytest.mark.skipif(getattr(pcbnew, 'GetMajorMinorVersion', lambda: '')() != '10.0',
                    reason='KiCad 10 saved-board reader')
@pytest.mark.parametrize('removed', [None, 'pad', 'via'])
def test_saved_pour_reader_preserves_project_geometry_and_annuli(tmp_path, removed):
    from tests.e2e_rust_router.kicad_verify import BoardBuilder

    b = BoardBuilder(copper_layers=4, seed=7093)
    b.set_rect_outline(0, 0, 20_000_000, 10_000_000)
    b.set_project_rules({'max_error': 0.01})
    pos = (5_000_000, 5_000_000)
    fp = b.add_footprint('J1', pos)
    pad = b.add_pad(fp, '1', 'GND', pos, attrib=pcbnew.PAD_ATTRIB_PTH,
                    drill_size_nm=(400000, 400000))
    via = b.add_via('GND', (8_000_000, 5_000_000), 600000, 300000)
    if removed:
        (pad if removed == 'pad' else via).SetRemoveUnconnected(True)
    zone = b.add_zone('GND', [pcbnew.F_Cu], [(1000000, 1000000), (11000000, 1000000),
                                             (11000000, 9000000), (1000000, 9000000)])
    zone.SetFilledPolysList(pcbnew.F_Cu, bridge._pour_rect_poly(1000000, 1000000, 11000000, 9000000))
    zone.SetIsFilled(True)
    bundle = b.save(tmp_path / 'worker')
    path = bundle.pcb_path
    data = path.read_bytes()
    # A custom rule file or unsupported writer leaves the standard loader in charge.
    dru = path.with_suffix('.kicad_dru')
    dru.write_text('(version 1)\n')
    assert bridge._load_saved_pour_board(path, data) is None
    dru.unlink()
    assert bridge._load_saved_pour_board(path, b'(kicad_pcb)') is None
    fast = bridge._load_saved_pour_board(path, data)
    if removed:
        assert fast is None
        return
    assert fast is not None
    assert bridge._load_saved_pour_board(path, data) is None
    control = tmp_path / 'control' / path.name
    shutil.copytree(path.parent, control.parent)
    loaded = pcbnew.LoadBoard(str(control))
    assert fast.GetDesignSettings().m_MaxError == loaded.GetDesignSettings().m_MaxError == 10000
    actual = bridge._extract_pour_facts(path, fast)
    expected = bridge._extract_pour_facts(control, loaded)
    assert actual['layers']['GND@F.Cu']['area_twice_nm2'] > 0
    for facts in [actual, expected]:
        facts['zones'] = [bridge.item_id(z) for z in facts['zones']]
    assert actual == expected


@pytest.mark.parametrize(('layer', 'threads'), [
    (pcbnew.B_Cu, 1), (pcbnew.B_Cu, 2), (pcbnew.F_Cu, 1),
])
def test_native_saved_pour_comparison(native_board, guarded_cli, tmp_path, layer, threads):
    # The signal crosses the plane on the front only. Its clearance cutout
    # must fail the zero-loss check even though the thermal stays intact.
    run, audit_log = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.LoadBoard(str(native_board))
    net = pcbnew.NETINFO_ITEM(board, 'SHIELD')
    board.Add(net)
    fp = pcbnew.FOOTPRINT(board)
    fp.SetReference('G1')
    fp.SetPosition(pcbnew.VECTOR2I(3_000_000, 16_000_000))
    board.Add(fp)
    pad = pcbnew.PAD(fp)
    pad.SetNumber('1')
    pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
    pad.SetShape(pcbnew.PAD_SHAPE_CIRCLE)
    pad.SetSize(pcbnew.VECTOR2I(1_500_000, 1_500_000))
    pad.SetPosition(fp.GetPosition())
    layers = pcbnew.LSET()
    layers.AddLayer(layer)
    pad.SetLayerSet(layers)
    pad.SetNet(net)
    fp.Add(pad)
    zone = pcbnew.ZONE(board)
    zone.SetLayer(layer)
    zone.SetNet(net)
    zone.SetIslandRemovalMode(pcbnew.ISLAND_REMOVAL_MODE_NEVER)
    zone.SetPadConnection(pcbnew.ZONE_CONNECTION_THERMAL)
    _add_rect_outline(zone.Outline(), 1_000_000, 1_000_000, 19_000_000, 19_000_000)
    board.Add(zone)
    assert pcbnew.SaveBoard(str(native_board), board)
    original = native_board.read_bytes()
    rules = tmp_path / 'rules.json'
    rules.write_text(json.dumps(RULES))
    output = tmp_path / 'checked.kicad_pcb'
    proc = run([str(engine), 'route-native', str(native_board), str(output),
                '--rules', str(rules), '--threads', str(threads),
                '--pour-area-loss', '0', '--pour-min-spokes', '4'], check=False)
    assert native_board.read_bytes() == original
    op = json.loads(proc.stdout)
    assert op['export_backend'] == op['apply_backend'] == 'rust'
    detail = next(p['detail'] or '' for p in op['phases'] if p['phase'] == 'native_apply_validate')
    if layer == pcbnew.F_Cu:
        assert proc.returncode and op['status'] == 'native_validation_failed'
        assert 'area_loss:SHIELD@F.Cu' in detail
        assert not output.exists() and not op['publication']['published']
        assert any(json.loads(row).get('allowed') for row in audit_log.read_text().splitlines())
        return
    assert proc.returncode == 0 and op['status'] == 'complete', proc.stderr
    assert op['publication']['published']
    facts = bridge._extract_pour_facts(output, comparison_only=True)
    thermal = facts['pads']['G1.1@B.Cu']
    assert thermal['touches_fill'] and thermal['in_main'] and thermal['spokes'] == 4
    if run(['kicad-cli', 'version']).stdout.strip() == '10.0.9':
        assert 'verified unchanged pour contacts' in detail
        assert not audit_log.exists()
    else:
        assert any(json.loads(row).get('allowed') for row in audit_log.read_text().splitlines())


def test_pour_facts_cli_and_zoned_route_native(native_board, guarded_cli, tmp_path):
    run, audit_log = guarded_cli
    engine = _built_rust_engine(run)
    board = pcbnew.LoadBoard(str(native_board))
    zone = pcbnew.ZONE(board)
    zone.SetLayer(pcbnew.F_Cu)
    sig_net = next(n for n in board.GetNetsByNetcode().values() if n.GetNetname() == 'SIGNAL')
    zone.SetNet(sig_net)
    _add_rect_outline(zone.Outline(), 16_000_000, 14_000_000, 19_000_000, 17_000_000)
    board.Add(zone)
    zoned_src = tmp_path / 'zoned.kicad_pcb'
    assert pcbnew.SaveBoard(str(zoned_src), board)
    rules_path = tmp_path / 'rules.json'
    rules_path.write_text(json.dumps(RULES))

    # Direct pour-facts subcommand test on identical board
    pour_out = tmp_path / 'pour-out.json'
    pf_res = run([
        '/usr/bin/python3', str(ROOT / 'tools/rust_engine_kicad.py'),
        'pour-facts', str(zoned_src), str(zoned_src), str(pour_out),
        '--pour-area-loss', '5.0', '--pour-min-spokes', '2',
    ], check=False)
    assert pf_res.returncode == 0, pf_res.stderr
    pf_doc = json.loads(pour_out.read_text())
    assert pf_doc['passed'] is True
    assert pf_doc['failures'] == []

    # End-to-end zoned route-native under Rust export & apply + pour-facts
    out_zoned = tmp_path / 'zoned-routed.kicad_pcb'
    res = run([
        str(engine), 'route-native', str(zoned_src), str(out_zoned),
        '--rules', str(rules_path),
        '--threads', '2',
    ], check=False)
    assert res.returncode == 0, res.stderr
    op = json.loads(res.stdout)
    assert op['export_backend'] == 'rust'
    assert op['apply_backend'] == 'rust'
    assert out_zoned.exists()
    observed = [json.loads(line) for line in audit_log.read_text().splitlines()]
    assert any(row.get('allowed') for row in observed)


def test_route_native_nets_partial_connectivity_under_rust_bridge(native_board, guarded_cli, tmp_path):
    run, audit_log = guarded_cli
    engine = _built_rust_engine(run)
    rules_path = native_board.with_name('rules.json')
    rules_path.write_text(json.dumps(RULES))

    out = tmp_path / 'partial-nets.kicad_pcb'
    res = run([
        str(engine), 'route-native', str(native_board), str(out),
        '--rules', str(rules_path),
        '--nets', 'SIGNAL',
        '--threads', '2',
        '--bridge-mode', 'auto',
    ], check=False)
    assert res.returncode == 0, res.stderr
    op = json.loads(res.stdout)
    assert op['export_backend'] == 'rust'
    assert op['apply_backend'] == 'rust'
    assert not audit_log.exists()
    board = pcbnew.LoadBoard(str(out))
    board.BuildConnectivity()
    assert board.GetConnectivity().GetUnconnectedCount(False) == 0


def _plane_lanes(*, dual=False):
    from tests.e2e_rust_router.kicad_verify import BoardBuilder

    b = BoardBuilder(copper_layers=2, seed=9246)
    b.set_rect_outline(0, 0, 30_000_000, 20_000_000)
    for i, (net, layers) in enumerate((('GND', [pcbnew.F_Cu, pcbnew.B_Cu]),
                                        ('VDD', [pcbnew.F_Cu, pcbnew.B_Cu] if dual else [pcbnew.F_Cu]))):
        y = 5_000_000 + i * 10_000_000
        for j, x in enumerate((5_000_000, 25_000_000)):
            fp = b.add_footprint(f'J{i * 2 + j + 1}', (x, y))
            b.add_pad(fp, '1', net, (x, y), attrib=pcbnew.PAD_ATTRIB_PTH,
                      drill_size_nm=(400_000, 400_000))
        b.add_zone(net, layers, [(x, y + dy) for x, dy in (
            (1_000_000, -3_000_000), (29_000_000, -3_000_000),
            (29_000_000, 3_000_000), (1_000_000, 3_000_000))],
            pad_connection=pcbnew.ZONE_CONNECTION_FULL)
    return b


def test_measured_open_belongs_to_its_pad_net_even_with_a_bracketed_plane_name(
        guarded_cli, tmp_path):
    run, _ = guarded_cli
    b = _plane_lanes()
    for i, at in enumerate(((4_000_000, 9_250_000), (25_000_000, 10_750_000))):
        fp = b.add_footprint(f'P{i + 1}', at)
        b.add_pad(fp, '1', 'DATA[GND]', at)
    source = b.save(tmp_path / 'source').pcb_path
    original = source.read_bytes()
    destination = tmp_path / source.name
    # Stop after the first draft so KiCad observes the unconnected signal.
    result = run([str(_built_rust_engine(run)), 'route-native', str(source), str(destination),
                  '--threads', '1', '--max-expansions', '1'], check=False)
    op = json.loads(result.stdout)
    assert result.returncode == 4 and op['status'] == 'budget_exhausted'
    assert not op['publication']['published'] and not destination.exists()
    assert source.read_bytes() == original
    request = json.loads(op['request']['request_json'])
    signal, = [net['id'] for net in request['nets'] if net['name'] == 'DATA[GND]']
    measured, = [p for p in op['phases'] if p['phase'] == 'measure_refilled_copper']
    assert measured['detail'].startswith('1 open connections,')
    assert measured['detail'].endswith(f'residuals {{{signal}: 1}}')


@pytest.mark.parametrize('dual', [False, True])
def test_join_cleanup_uses_the_completed_measured_route(guarded_cli, tmp_path, dual):
    run, _ = guarded_cli
    b = _plane_lanes(dual=dual)
    for i, at in enumerate(((4_000_000, 9_250_000), (25_000_000, 10_750_000))):
        fp = b.add_footprint(f'P{i + 1}', at)
        b.add_pad(fp, '1', 'SIGNAL', at)
    source = b.save(tmp_path / 'source').pcb_path
    original = source.read_bytes()
    destination = tmp_path / source.name
    res = run([str(_built_rust_engine(run)), 'route-native', str(source), str(destination),
               '--threads', '2'], check=False)
    op = json.loads(res.stdout)
    assert res.returncode == 0 and op['publication']['published'], op
    assert op['routing']['added_track_count'] >= 2
    phases = [p['phase'] for p in op['phases']]
    if dual:
        assert 'measure_refilled_copper' not in phases
        assert 'rust_shorten' not in phases
    else:
        assert op.get('winning_arm') is None
        assert phases.index('measure_refilled_copper') < phases.index('native_apply_validate')
        assert phases.index('native_apply_validate') < phases.index('rust_shorten')
    assert source.read_bytes() == original
    assert not run_native_drc(destination, refill_zones=True).unconnected_items


def test_measured_report_requires_the_same_publication_name(guarded_cli, tmp_path):
    run, _ = guarded_cli
    engine = _built_rust_engine(run)
    b = _plane_lanes()
    source = b.save(tmp_path / 'source').pcb_path
    original = source.read_bytes()
    for name in (source.name, 'renamed.kicad_pcb'):
        destination = tmp_path / name
        res = run([str(engine), 'route-native', str(source), str(destination),
                   '--threads', '2'], check=False)
        op = json.loads(res.stdout)
        assert res.returncode == 0, (op['phases'], res.stderr)
        measured = [p for p in op['phases'] if p['phase'] == 'measure_refilled_copper']
        assert measured, op['phases']
        final, = [p for p in op['phases'] if p['phase'] == 'native_apply_validate']
        assert {'--refill-zones', '--save-board', '--severity-all'} <= set(final['child']['argv'])
        if name == source.name:
            assert final['child'] == measured[-1]['child']
            assert 'measure_refilled_copper' in final['detail']
        else:
            assert final['child']['argv'] != measured[-1]['child']['argv']
            assert any(arg.endswith(name) for arg in final['child']['argv'])
        assert source.read_bytes() == original
        assert not run_native_drc(destination, refill_zones=True).unconnected_items
