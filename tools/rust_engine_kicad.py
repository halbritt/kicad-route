#!/usr/bin/env python3
"""Native KiCad I/O for the standalone Rust engine's first supported subset.

This module makes no routing decisions. Rust owns the edit list; pcbnew owns
native decoding and encoding. Unsupported native features are rejected.
"""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict
from contextlib import contextmanager
from decimal import Decimal, InvalidOperation
import errno
import fnmatch
import hashlib
from itertools import chain, zip_longest
import json
import math
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import uuid

import pcbnew


INPUT_VERSION = 1
RESULT_VERSION = 3
ENGINE_MAX_NM = 100_000_000
# Per-document admission, not a bound on parsed/native allocations or runtime.
MAX_DOCUMENT_BYTES = 16 * 1024 * 1024
MAX_SYMLINK_HOPS = 40
_ORIGINAL_SUBPROCESS_RUN = subprocess.run


def read_bounded(path: Path):
    flags = os.O_RDONLY | getattr(os, 'O_NONBLOCK', 0)
    fd = os.open(path, flags)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise ValueError(f'input document must be a regular file: {path}')
        chunks = []
        total = 0
        while total <= MAX_DOCUMENT_BYTES:
            chunk = os.read(fd, min(65536, MAX_DOCUMENT_BYTES + 1 - total))
            if not chunk:
                break
            chunks.append(chunk)
            total += len(chunk)
        body = b''.join(chunks)
    finally:
        os.close(fd)
    if len(body) > MAX_DOCUMENT_BYTES:
        raise ValueError(f'input document exceeds {MAX_DOCUMENT_BYTES} bytes: {path}')
    return body


class UnsupportedBoard(ValueError):
    pass


class NativeValidationError(ValueError):
    pass


class NativeOpenConnections(NativeValidationError):
    """After refill, required connections are still open on nets the request may route."""


CONSOLE_ERROR_RE = re.compile(
    r'(?im)^(?:\d{2}:\d{2}:\d{2}:\s*)?(?:fatal\s+)?error\b'
)
CRITICAL_PHYSICAL_DRC_CHECKS = frozenset({
    'shorting_items',
    'clearance',
    'copper_edge_clearance',
    'copper_sliver',
    'hole_clearance',
    'holes_co_located',
    'hole_to_hole',
    'track_width',
    'via_diameter',
    'microvia_drill_out_of_range',
    'annular_width',
    'drill_out_of_range',
    'tracks_crossing',
    'zones_intersect',
    'items_not_allowed',
    'isolated_copper',
    'starved_thermal',
    'unconnected_items',
    'connection_width',
    'track_dangling',
    'via_dangling',
})


NIL_UUID = "00000000-0000-0000-0000-000000000000"


def native_finding_key(finding):
    # KiCad attaches a synthetic rule-area marker to some non-copper warnings.
    # Its position changes after a load/save with zero edits. The physical
    # item's position, identity, measured value, rule and severity stay material.
    if (finding.get('type') in ('lib_footprint_issues', 'text_height')
            and finding.get('severity') == 'warning'):
        items = finding.get('items', [])
        if len(items) == 2 and items[0].get('uuid') not in (None, NIL_UUID):
            marker = items[1]
            if (marker.get('uuid') == NIL_UUID
                    and marker.get('description', '').startswith('Rule Area on ')):
                marker = {k: v for k, v in marker.items() if k != 'pos'}
                finding = {**finding, 'items': [items[0], marker]}
    return json.dumps(finding, sort_keys=True)


def native_violations(path: Path, report: Path, *, timeout: float = 30.0,
                      refill_zones: bool = False, save_board: bool = False):
    if not math.isfinite(timeout) or timeout <= 0:
        raise NativeValidationError('native DRC timeout must be positive and finite')
    if save_board and not refill_zones:
        raise ValueError('save_board requires refill_zones=True')
    command = ['kicad-cli', 'pcb', 'drc', '--format', 'json', '--severity-all', '--all-track-errors', '--units', 'mm']
    if refill_zones:
        command.append('--refill-zones')
    if save_board:
        command.append('--save-board')
    command.extend(['--output', str(report), str(path)])
    try:
        stdout = ''
        stderr = ''
        if subprocess.run is not _ORIGINAL_SUBPROCESS_RUN:
            completed = subprocess.run(command, check=True, capture_output=True, text=True, timeout=timeout)
            stdout = getattr(completed, 'stdout', '') or ''
            stderr = getattr(completed, 'stderr', '') or ''
        else:
            proc = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            in_main = threading.current_thread() is threading.main_thread()
            previous_sigterm = None
            if in_main:
                def _on_sigterm(_signum, _frame):
                    raise InterruptedError('native DRC interrupted by SIGTERM')
                previous_sigterm = signal.signal(signal.SIGTERM, _on_sigterm)
            try:
                stdout, stderr = proc.communicate(timeout=timeout)
                if proc.returncode != 0:
                    raise subprocess.CalledProcessError(proc.returncode, command, output=stdout, stderr=stderr)
            except subprocess.TimeoutExpired as error:
                proc.kill()
                proc.wait()
                raise NativeValidationError(f'native DRC timed out after {timeout}s') from error
            except BaseException:
                if proc.poll() is None:
                    proc.kill()
                proc.wait()
                raise
            finally:
                if in_main and previous_sigterm is not None:
                    signal.signal(signal.SIGTERM, previous_sigterm)
        console = f'{stdout}\n{stderr}'.strip()
        if console and CONSOLE_ERROR_RE.search(console):
            raise NativeValidationError(f'native DRC emitted console error: {console}')
        data = json.loads(read_bounded(report))
        if not isinstance(data, dict) or not isinstance(data.get('violations'), list) or not isinstance(data.get('unconnected_items'), list):
            raise ValueError('native DRC report has invalid violation/connectivity fields')
        if (subprocess.run is _ORIGINAL_SUBPROCESS_RUN or 'coordinate_units' in data) and data.get('coordinate_units') != 'mm':
            raise NativeValidationError(f"native DRC report unexpected coordinate_units: {data.get('coordinate_units')!r}")
        compile_errs = [v for v in data['violations'] if isinstance(v, dict) and v.get('type') == 'rule_compile_error']
        if compile_errs:
            raise NativeValidationError(f'native DRC reported rule_compile_error: {compile_errs[0].get("description", compile_errs)}')
        ignored_raw = data.get('ignored_checks')
        if isinstance(ignored_raw, list):
            ignored_critical = [
                entry.get('key')
                for entry in ignored_raw
                if isinstance(entry, dict) and entry.get('key') in CRITICAL_PHYSICAL_DRC_CHECKS
            ]
            if ignored_critical:
                raise NativeValidationError(f'native DRC ignored required physical checks: {ignored_critical}')
        return data
    except NativeValidationError:
        raise
    except (OSError, ValueError, KeyError, RecursionError, subprocess.SubprocessError) as error:
        raise NativeValidationError(f'native DRC did not produce a valid result: {error}') from error


def point(value):
    return [int(value.x), int(value.y)]


def verify_native_rule_loading(candidate: Path, project: bytes | None, rules: bytes, timeout: float):
    # KiCad can discard an invalid .kicad_dru with a successful exit and
    # an empty diagnostic list. Check the same rules in a disposable native
    # copy. The deliberate violation must name the appended rule and its track.
    with tempfile.TemporaryDirectory(dir=candidate.parent) as probe_dir:
        probe = Path(probe_dir) / candidate.name
        board = pcbnew.LoadBoard(str(candidate))
        if board is None:
            raise NativeValidationError('cannot load board for custom-rule check')
        marker = f'kicad_route_rule_check_{uuid.uuid4().hex}'
        net = pcbnew.NETINFO_ITEM(board, marker)
        board.Add(net)
        track = pcbnew.PCB_TRACK(board)
        track.SetNet(net)
        track.SetLayer(pcbnew.F_Cu)
        track.SetStart(pcbnew.VECTOR2I(0, 0))
        track.SetEnd(pcbnew.VECTOR2I(1000000, 0))
        track.SetWidth(250000)
        board.Add(track)
        if not pcbnew.SaveBoard(str(probe), board, True):
            raise NativeValidationError('cannot save board for custom-rule check')
        _copy_private_footprint_table(candidate, probe)
        if project is not None:
            probe.with_suffix('.kicad_pro').write_bytes(project)
        check = f"""\n(rule "{marker}" (condition "A.NetName == '{marker}'") (constraint disallow track))\n"""
        probe.with_suffix('.kicad_dru').write_bytes(rules + check.encode())
        report = native_violations(probe, probe.parent / 'rules.json', timeout=timeout)
        if not any(
            v.get('type') == 'items_not_allowed' and v.get('severity') in ('error', 'warning')
            and f"rule '{marker}'" in v.get('description', '')
            and any(item.get('uuid') == item_id(track) for item in v.get('items', []))
            for v in report['violations']
        ):
            raise NativeValidationError('KiCad did not load the supplied custom design rules')


def item_id(item):
    return item.m_Uuid.AsString()


def _is_canonical_board_alias(path: Path, resolved: Path) -> bool:
    if path == resolved:
        return True
    if path.name != resolved.name:
        return False
    parent = path.parent if path.parent != Path('') else Path('.')
    try:
        return Path(os.path.realpath(parent)) == resolved.parent
    except OSError:
        return False


def _check_sidecar_at(path: Path, resolved: Path):
    if not path.name:
        return
    is_canon = _is_canonical_board_alias(path, resolved)
    if path.parent.resolve() != resolved.parent and os.path.lexists(path.with_name('fp-lib-table')):
        raise UnsupportedBoard(f'ambiguous symlink-hop fp-lib-table shadows canonical board: {path.parent}')
    for suffix in ('.kicad_pro', '.kicad_dru'):
        sidecar = path.with_suffix(suffix)
        try:
            os.lstat(sidecar)
        except (FileNotFoundError, NotADirectoryError):
            continue
        if not is_canon:
            raise UnsupportedBoard(f'project/custom-rule ambiguous symlink-hop {suffix} sidecar shadows canonical board: {sidecar}')


def _check_pro_framing(raw: bytes):
    try:
        doc = json.loads(raw.decode('utf-8'))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ValueError(f'malformed .kicad_pro JSON: {exc}') from exc
    if not isinstance(doc, dict):
        raise ValueError('.kicad_pro root must be a JSON object')
    if 'meta' in doc:
        meta = doc['meta']
        if not isinstance(meta, dict):
            raise ValueError('.kicad_pro meta must be an object')
        if 'version' in meta:
            version = meta['version']
            if type(version) is not int or version < 0:
                raise ValueError('.kicad_pro meta.version must be an unsigned integer')
            if version not in (1, 2, 3):
                raise UnsupportedBoard(f'unsupported .kicad_pro meta.version {version}')


def _text_variable_excerpt(text, start):
    end = text.find('}', start + 2, start + 128)
    return text[start:end + 1] if end >= 0 else text[start:start + 128]


def _check_dru_framing(raw: bytes):
    try:
        text = raw.decode('utf-8')
    except UnicodeDecodeError as exc:
        raise ValueError(f'.kicad_dru is not valid UTF-8: {exc}') from exc
    # KiCad expands the file before tokenizing it. A multiline variable in a
    # comment can introduce an active rule.
    pos = text.find('${')
    if pos >= 0:
        raise UnsupportedBoard(f'.kicad_dru uses unsupported KiCad text variable {_text_variable_excerpt(text, pos)!r}')
    depth = 0
    in_str = False
    esc = False
    in_comment = False
    for ch in text:
        if in_comment:
            if ch == '\n':
                in_comment = False
            continue
        if in_str:
            if esc:
                esc = False
            elif ch == '\\':
                esc = True
            elif ch == '"':
                in_str = False
            continue
        if ch == '#':
            in_comment = True
        elif ch == '"':
            in_str = True
        elif ch == '(':
            depth += 1
        elif ch == ')':
            depth -= 1
            if depth < 0:
                raise ValueError('unbalanced parentheses in .kicad_dru')
    if in_str or depth != 0:
        raise ValueError('unterminated string or unbalanced parentheses in .kicad_dru')
    stripped = '\n'.join(l for l in text.splitlines() if not l.lstrip().startswith('#')).strip()
    if not re.match(r'\(\s*version\s+1\s*\)', stripped):
        raise UnsupportedBoard('.kicad_dru requires (version 1) header')


def resolve_sidecars(path: Path, *, project_path: Path | None = None) -> tuple[bytes | None, bytes | None]:
    resolved = Path(os.path.realpath(path))
    cur = path
    seen: set[Path] = set()
    for hop in range(MAX_SYMLINK_HOPS + 1):
        if cur not in seen:
            seen.add(cur)
            _check_sidecar_at(cur, resolved)
        parent = cur.parent if cur.parent != Path('') else Path('.')
        canon_parent: Path | None = None
        if cur.name:
            try:
                canon_parent = Path(os.path.realpath(parent))
                norm_cur = canon_parent / cur.name
                if norm_cur not in seen:
                    seen.add(norm_cur)
                    _check_sidecar_at(norm_cur, resolved)
            except OSError:
                canon_parent = None
        try:
            st = os.lstat(cur)
        except OSError:
            break
        if not stat.S_ISLNK(st.st_mode):
            break
        if hop >= MAX_SYMLINK_HOPS:
            raise OSError(errno.ELOOP, 'too many levels of symbolic links', str(path))
        target = Path(os.readlink(cur))
        cur = target if target.is_absolute() else (canon_parent or parent) / target
    if resolved not in seen:
        _check_sidecar_at(resolved, resolved)

    if project_path is not None:
        if project_path.suffix != '.kicad_pro' or project_path.stem != path.stem:
            raise ValueError(f'--project {project_path} must be a .kicad_pro matching board stem {path.stem}')
        proj_parent_real = Path(os.path.realpath(project_path.parent if project_path.parent != Path('') else Path('.')))
        if proj_parent_real != resolved.parent:
            raise ValueError(f'--project {project_path} directory does not match board directory {resolved.parent}')
        if not os.path.exists(project_path):
            raise ValueError(f'--project file does not exist: {project_path}')

    pro_bytes = None
    dru_bytes = None
    for suffix in ('.kicad_pro', '.kicad_dru'):
        sidecar = resolved.with_suffix(suffix)
        try:
            st = os.lstat(sidecar)
        except (FileNotFoundError, NotADirectoryError):
            continue
        if stat.S_ISLNK(st.st_mode):
            try:
                st = os.stat(sidecar)
            except FileNotFoundError as exc:
                raise ValueError(f'dangling sidecar symlink: {sidecar}') from exc
        if not stat.S_ISREG(st.st_mode):
            raise ValueError(f'sidecar must be a regular file: {sidecar}')
        try:
            raw = read_bounded(sidecar)
        except OSError as exc:
            raise ValueError(f'cannot read sidecar {sidecar}: {exc}') from exc
        if suffix == '.kicad_pro':
            _check_pro_framing(raw)
            pro_bytes = raw
        else:
            _check_dru_framing(raw)
            dru_bytes = raw
    return pro_bytes, dru_bytes


def reject_external_rules(path: Path):
    return resolve_sidecars(path)


def _footprint_table(board: Path) -> bytes | None:
    table = board.with_name('fp-lib-table')
    return read_bounded(table) if os.path.lexists(table) else None


def _table_tokens(text):
    # Descriptions and quoted paths can contain literal '(uri ...)' text.
    previous = None
    want_uri = False
    for token in re.finditer(r'#[^\n]*|"(?:\\.|[^"\\])*"|[()]|[^\s()"]+', text):
        spelling = token.group()
        if spelling.startswith('#'):
            continue
        value = _unescape_sexpr_str(spelling[1:-1]) if spelling.startswith('"') else spelling
        yield token, value, want_uri
        want_uri = previous == '(' and spelling == 'uri'
        previous = spelling


def _library_reference(uri, directory):
    """Resolve local libraries and normalize the spelling of environment-based URIs."""
    if Path(uri).is_absolute() and '$' not in uri:
        return Path(uri)
    variable = re.fullmatch(r'\$(?:\{([A-Za-z_]\w*)\}|\(([A-Za-z_]\w*)\))/([^$]+)', uri)
    if variable:
        name = variable[1] or variable[2]
        suffix = variable[3]
        if name == 'KIPRJMOD' and not Path(suffix).is_absolute():
            return directory / suffix
        if name != 'KIPRJMOD' and (re.fullmatch(r'KICAD(?:\d+)?_(?:FOOTPRINT_DIR|3RD_PARTY)', name)
                                    or Path(os.environ.get(name, '')).is_absolute()):
            return '${' + name + '}/' + suffix
    raise UnsupportedBoard(f'cannot relocate footprint library URI {uri!r}; use an absolute '
                           'path, ${KIPRJMOD}/, or a KiCad footprint directory variable')


def _same_library(left, right):
    if left == right:
        return True
    try:
        if left.samefile(right):
            return True
        if left.is_file() and right.is_file():
            return read_bounded(left) == read_bounded(right)
        if not (left.is_dir() and right.is_dir() and left.suffix == right.suffix == '.pretty'):
            return False
        # A native library's footprints are its .kicad_mod files. A destination
        # can contain an independent byte-identical copy of the same library.
        for item in left.iterdir():
            if item.suffix == '.kicad_mod':
                other = right / item.name
                if not other.is_file() or read_bounded(item) != read_bounded(other):
                    return False
        return all((left / item.name).is_file() for item in right.iterdir() if item.suffix == '.kicad_mod')
    except FileNotFoundError:
        return False


def _equivalent_tables(raw, project, incumbent, destination):
    left = _table_tokens(raw.decode('utf-8'))
    right = _table_tokens(incumbent.decode('utf-8'))
    for source, target in zip_longest(left, right):
        if source is None or target is None or source[2] != target[2]:
            return False
        a, b = source[1], target[1]
        if source[2]:
            path_a = _library_reference(a, project)
            path_b = _library_reference(b, destination)
            if isinstance(path_a, Path) and isinstance(path_b, Path):
                if not _same_library(path_a, path_b):
                    return False
            elif path_a != path_b:
                return False
            continue
        if source[0].group() != target[0].group():
            return False
    return True


def _relocated_footprint_table(raw, project, destination=None):
    """Keep portable URIs. Rebase local URIs that would resolve elsewhere."""
    text = raw.decode('utf-8')
    parts, offset, size = [], 0, len(raw)
    for token, uri, is_uri in _table_tokens(text):
        if not is_uri:
            continue
        path = _library_reference(uri, project)
        if not uri.startswith(('${KIPRJMOD}/', '$(KIPRJMOD)/')):
            continue
        if destination is not None and _same_library(path, _library_reference(uri, destination)):
            continue
        if destination is not None and not path.exists():
            raise UnsupportedBoard(f'cannot relocate missing source footprint library {path}')
        substitution = json.dumps(str(path), ensure_ascii=False)
        size += len(substitution.encode()) - len(token.group().encode())
        if size > MAX_DOCUMENT_BYTES:
            raise ValueError(f'relocated footprint library table exceeds {MAX_DOCUMENT_BYTES} bytes')
        parts.extend((text[offset:token.start()], substitution))
        offset = token.end()
    return (''.join(parts) + text[offset:]).encode('utf-8') if parts else raw


def _copy_private_footprint_table(board: Path, destination: Path):
    table = _footprint_table(board)
    if table is not None:
        destination.with_name('fp-lib-table').write_bytes(
            _relocated_footprint_table(table, board.resolve().parent))


@contextmanager
def source_snapshot(path: Path, *, project_path: Path | None = None,
                    library_project: Path | None = None, footprint_publication=None):
    canonical = Path(os.path.realpath(path))
    pro_before, dru_before = resolve_sidecars(path, project_path=project_path)
    table = _footprint_table(canonical)
    body = read_bounded(path)
    if table != _footprint_table(canonical):
        raise ValueError('project footprint library table changed during snapshot admission')
    pro_after, dru_after = resolve_sidecars(path, project_path=project_path)
    if pro_before != pro_after or dru_before != dru_after:
        raise ValueError('sidecar changed during snapshot admission')
    if Path(os.path.realpath(path)) != canonical:
        raise ValueError('source board path changed during snapshot admission')
    with tempfile.TemporaryDirectory(prefix='kicad-route-source-') as directory:
        snapshot = (Path(directory) / canonical.name).with_suffix('.kicad_pcb')
        snapshot.write_bytes(body)
        if table is not None:
            project = library_project or canonical.parent
            snapshot.with_name('fp-lib-table').write_bytes(_relocated_footprint_table(table, project))
        if pro_after is not None:
            snapshot.with_suffix('.kicad_pro').write_bytes(pro_after)
        if dru_after is not None:
            snapshot.with_suffix('.kicad_dru').write_bytes(dru_after)
        yield snapshot
        if footprint_publication is not None and table is not None:
            _, destination, staged_table = footprint_publication
            destination = destination.resolve()
            desired = _relocated_footprint_table(table, project, destination)
            incumbent = _footprint_table(destination / canonical.name)
            if incumbent is not None and incumbent != desired:
                try:
                    equivalent = _equivalent_tables(table, project, incumbent, destination)
                except (UnicodeError, UnsupportedBoard):
                    equivalent = False
                if equivalent:
                    desired = incumbent
            with staged_table.open('xb') as output:
                output.write(desired)


def _cu_stack(board):
    copper = list(board.GetEnabledLayers().CuStack())
    if not (2 <= len(copper) <= 32):
        raise UnsupportedBoard('board copper stackup must have 2 to 32 layers')
    if copper[0] != pcbnew.F_Cu or copper[-1] != pcbnew.B_Cu:
        raise UnsupportedBoard('board copper stackup must start at F.Cu and end at B.Cu')
    valid_inner = {getattr(pcbnew, f'In{i}_Cu') for i in range(1, 31) if hasattr(pcbnew, f'In{i}_Cu')}
    for lid in copper[1:-1]:
        if lid not in valid_inner:
            raise UnsupportedBoard('unsupported inner copper layer in stackup')
    return copper, [pcbnew.LayerName(lid) for lid in copper]


def _extract_drill_shape(pad, cu_layers=None):
    for getter in (pad.GetSecondaryDrillSize, pad.GetTertiaryDrillSize):
        if point(getter()) != [0, 0]:
            raise UnsupportedBoard('secondary or tertiary pad drills are not represented')
    check_layers = cu_layers if cu_layers is not None else (pcbnew.F_Cu, pcbnew.B_Cu)
    if hasattr(pad, 'IsBackdrilledOrPostMachined'):
        if any(pad.IsBackdrilledOrPostMachined(layer) for layer in check_layers):
            raise UnsupportedBoard('backdrilled or post-machined pads are not represented')
    drill_shape = pad.GetDrillShape()
    if drill_shape not in (pcbnew.PAD_DRILL_SHAPE_CIRCLE, pcbnew.PAD_DRILL_SHAPE_OBLONG):
        raise UnsupportedBoard('only circular and oblong pad drills are supported')
    drill_size = point(pad.GetDrillSize())
    if any(v <= 0 for v in drill_size):
        raise ValueError('pad drill dimensions must be positive')
    hole = pad.GetEffectiveHoleShape()
    if hole is None or hole.Type() == pcbnew.SH_NULL:
        raise UnsupportedBoard('native pad hole effective shape is unavailable')
    pad_pos = point(pad.GetPosition())
    if hole.Type() == pcbnew.SH_CIRCLE:
        circle = pcbnew.Cast_to_SHAPE_CIRCLE(hole)
        if circle is None:
            raise UnsupportedBoard('native pad hole circle is unavailable')
        center = point(circle.GetCenter())
        diam = 2 * int(circle.GetRadius())
        if drill_size[0] == drill_size[1]:
            diam = max(diam, drill_size[0])
        if center == pad_pos:
            return {'kind': 'circle', 'diameter_nm': diam}
        return {'kind': 'capsule', 'start_nm': center, 'end_nm': center, 'width_nm': diam}
    if hole.Type() == pcbnew.SH_SEGMENT:
        seg = pcbnew.Cast_to_SHAPE_SEGMENT(hole)
        if seg is None:
            raise UnsupportedBoard('native pad hole segment is unavailable')
        s = seg.GetSeg()
        a, b = [int(s.A.x), int(s.A.y)], [int(s.B.x), int(s.B.y)]
        w = int(seg.GetWidth())
        if a == b and a == pad_pos:
            return {'kind': 'circle', 'diameter_nm': w}
        return {'kind': 'capsule', 'start_nm': a, 'end_nm': b, 'width_nm': w}
    raise UnsupportedBoard('native pad hole effective shape is not represented')


def _simplify_ring(pts):
    dedup = []
    for pt in pts:
        if not dedup or dedup[-1] != pt:
            dedup.append(pt)
    if len(dedup) > 1 and dedup[0] == dedup[-1]:
        dedup.pop()
    return dedup


def _cross(a, b, c):
    return (b[0] - a[0]) * (c[1] - b[1]) - (b[1] - a[1]) * (c[0] - b[0])


def _dot(a, b, c):
    return (b[0] - a[0]) * (c[0] - b[0]) + (b[1] - a[1]) * (c[1] - b[1])


def _is_collinear_ring(pts, *, check_area=True):
    n = len(pts)
    if n < 3:
        return True
    a, b = pts[0], pts[1]
    if all(_cross(a, b, pts[i]) == 0 for i in range(2, n)):
        return True
    if not check_area:
        return False
    area2 = sum(
        pts[i][0] * pts[(i + 1) % n][1] - pts[(i + 1) % n][0] * pts[i][1]
        for i in range(n)
    )
    return area2 == 0


def _orient_ccw_convex(pts):
    pts = _simplify_ring(pts)
    if len(pts) < 3:
        return pts, False
    area2 = sum(pts[i][0] * pts[(i + 1) % len(pts)][1] - pts[(i + 1) % len(pts)][0] * pts[i][1]
                for i in range(len(pts)))
    if area2 == 0:
        return pts, False
    if area2 < 0:
        pts.reverse()
    cleaned = []
    n = len(pts)
    for i in range(n):
        a, b, c = pts[(i - 1) % n], pts[i], pts[(i + 1) % n]
        if _cross(a, b, c) == 0 and _dot(a, b, c) >= 0:
            continue
        cleaned.append(b)
    if len(cleaned) < 3:
        return cleaned, False
    m = len(cleaned)
    for i in range(m):
        if _cross(cleaned[i], cleaned[(i + 1) % m], cleaned[(i + 2) % m]) <= 0:
            return cleaned, False
    return cleaned, True


def _effective_primitive_shape(shape, pad_pos):
    if shape.Type() == pcbnew.SH_CIRCLE:
        circle = pcbnew.Cast_to_SHAPE_CIRCLE(shape)
        if circle is None:
            raise UnsupportedBoard('native pad effective circle is unavailable')
        center = point(circle.GetCenter())
        r = int(circle.GetRadius())
        if center == pad_pos:
            return {'kind': 'circle', 'radius_nm': r}
        return {'kind': 'box_exact', 'center_2x': [2 * center[0], 2 * center[1]],
                'half_size_2x': [2 * r, 2 * r], 'radius_2x': 2 * r}
    if shape.Type() == pcbnew.SH_SEGMENT:
        seg = pcbnew.Cast_to_SHAPE_SEGMENT(shape)
        if seg is None:
            raise UnsupportedBoard('native pad effective segment is unavailable')
        s = seg.GetSeg()
        a, b = [int(s.A.x), int(s.A.y)], [int(s.B.x), int(s.B.y)]
        w = int(seg.GetWidth())
        if a == b and a == pad_pos and w % 2 == 0:
            return {'kind': 'circle', 'radius_nm': w // 2}
        return {'kind': 'capsule', 'start_nm': a, 'end_nm': b, 'width_nm': w}
    if shape.Type() == pcbnew.SH_RECT:
        rc = pcbnew.Cast_to_SHAPE_RECT(shape)
        if rc is None:
            raise UnsupportedBoard('native pad effective rect is unavailable')
        pos, sz = point(rc.GetPosition()), point(rc.GetSize())
        return {'kind': 'box_exact',
                'center_2x': [2 * pos[0] + sz[0], 2 * pos[1] + sz[1]],
                'half_size_2x': sz, 'radius_2x': 0}
    return None


def _decode_effective_pad_shape(pad, radius_hint=None, *, layer_id=pcbnew.F_Cu):
    raw_effective = pad.GetEffectiveShape(layer_id)
    if raw_effective is None or raw_effective.Type() == pcbnew.SH_NULL:
        raise UnsupportedBoard('native pad effective shape is unavailable')
    if raw_effective.Type() == pcbnew.SH_COMPOUND:
        comp = pcbnew.Cast_to_SHAPE_COMPOUND(raw_effective)
        if comp is None:
            raise UnsupportedBoard('native pad effective shape is unavailable')
        subs = list(comp.GetSubshapes())
    else:
        subs = [raw_effective]
    pad_pos = point(pad.GetPosition())
    if len(subs) == 1:
        primitive = _effective_primitive_shape(subs[0], pad_pos)
        if primitive is not None:
            return primitive
    if len(subs) == 5 and subs[0].Type() == pcbnew.SH_RECT and all(s.Type() == pcbnew.SH_SEGMENT for s in subs[1:]):
        widths = {int(pcbnew.Cast_to_SHAPE_SEGMENT(s).GetWidth()) for s in subs[1:]}
        if len(widths) != 1:
            raise UnsupportedBoard('native rounded-pad segment widths are inconsistent')
        w_seg = next(iter(widths))
        if w_seg % 2 != 0:
            raise UnsupportedBoard('native rounded-pad segment width is odd')
        rc = pcbnew.Cast_to_SHAPE_RECT(subs[0])
        if rc is None:
            raise UnsupportedBoard('native pad effective rect is unavailable')
        pos, sz = point(rc.GetPosition()), point(rc.GetSize())
        return {'kind': 'box_exact',
                'center_2x': [2 * pos[0] + sz[0], 2 * pos[1] + sz[1]],
                'half_size_2x': [sz[0] + w_seg, sz[1] + w_seg], 'radius_2x': w_seg}
    if subs and subs[0].Type() == pcbnew.SH_SIMPLE:
        r_nm = 0
        if len(subs) == 5 and all(s.Type() == pcbnew.SH_SEGMENT for s in subs[1:]):
            widths = {int(pcbnew.Cast_to_SHAPE_SEGMENT(s).GetWidth()) for s in subs[1:]}
            if len(widths) != 1:
                raise UnsupportedBoard('native rounded-pad segment widths are inconsistent')
            w_seg = next(iter(widths))
            if w_seg % 2 != 0:
                raise UnsupportedBoard('native rounded-pad segment width is odd')
            r_nm = w_seg // 2
        elif len(subs) != 1:
            raise UnsupportedBoard('native pad effective compound shape is not represented')
        elif radius_hint is not None:
            r_nm = radius_hint
        poly = pcbnew.Cast_to_SHAPE_SIMPLE(subs[0])
        if poly is None:
            raise UnsupportedBoard('native pad effective polygon is unavailable')
        raw_pts = [point(poly.CPoint(j)) for j in range(poly.PointCount())]
        pts = _simplify_ring(raw_pts)
        if len(pts) == 1:
            c = pts[0]
            if r_nm <= 0:
                raise UnsupportedBoard('degenerate zero-radius pad polygon')
            if c == pad_pos:
                return {'kind': 'circle', 'radius_nm': r_nm}
            return {'kind': 'box_exact', 'center_2x': [2 * c[0], 2 * c[1]],
                    'half_size_2x': [2 * r_nm, 2 * r_nm], 'radius_2x': 2 * r_nm}
        if len(pts) == 2:
            if r_nm <= 0:
                raise UnsupportedBoard('degenerate zero-width pad segment')
            return {'kind': 'capsule', 'start_nm': pts[0], 'end_nm': pts[1], 'width_nm': 2 * r_nm}
        oriented, ok = _orient_ccw_convex(pts)
        if ok:
            return {'kind': 'convex_polygon', 'vertices': oriented, 'radius_nm': r_nm}
        if r_nm > 0 and len(pts) >= 3:
            # Collinear rounded-rect corners collapse to a capsule along the major axis.
            best = max(((pts[i], pts[j]) for i in range(len(pts)) for j in range(i + 1, len(pts))),
                       key=lambda pair: (pair[0][0] - pair[1][0]) ** 2 + (pair[0][1] - pair[1][1]) ** 2)
            return {'kind': 'capsule', 'start_nm': best[0], 'end_nm': best[1], 'width_nm': 2 * r_nm}
        raise UnsupportedBoard('non-convex pad polygon is not supported')
    raise UnsupportedBoard('native pad effective shape is not represented')


def _custom_polygon_points(shape):
    if shape.Type() == pcbnew.SH_RECT:
        rect = pcbnew.Cast_to_SHAPE_RECT(shape)
        x, y = point(rect.GetPosition())
        w, h = point(rect.GetSize())
        return [[x, y], [x + w, y], [x + w, y + h], [x, y + h]]
    if shape.Type() == pcbnew.SH_SIMPLE:
        poly = pcbnew.Cast_to_SHAPE_SIMPLE(shape)
        if poly.IsClosed() and poly.IsSolid() and poly.GetWidth() == 0 and 3 <= poly.PointCount() <= 64:
            return [point(poly.CPoint(i)) for i in range(poly.PointCount())]
    return []


def _convex_contains_anchor(edges, anchor):
    if anchor.Type() == pcbnew.SH_CIRCLE:
        circle = pcbnew.Cast_to_SHAPE_CIRCLE(anchor)
        center, radius = point(circle.GetCenter()), int(circle.GetRadius())
        for a, b in edges:
            # Signed distance to this edge, squared without a square root.
            cross = _cross(a, b, center)
            length_sq = (b[0] - a[0]) ** 2 + (b[1] - a[1]) ** 2
            if cross < 0 or cross ** 2 < radius ** 2 * length_sq:
                return False
        return True
    corners = _custom_polygon_points(anchor)
    return bool(corners) and all(_cross(a, b, v) >= 0 for a, b in edges for v in corners)


def _custom_convex_polygon(piece, label):
    points = _custom_polygon_points(piece)
    vertices, convex = _orient_ccw_convex(points)
    edges = list(zip(vertices, vertices[1:] + vertices[:1]))
    # Repeated loops and self-crossings can have same-sign consecutive turns.
    if (not convex or len(set(map(tuple, vertices))) != len(vertices)
            or any(_cross(a, b, v) < 0 for a, b in edges for v in vertices)):
        raise UnsupportedBoard(f'{label}: non-convex, degenerate, or oversized native copper polygon is not represented')
    return {'kind': 'convex_polygon', 'vertices': vertices, 'radius_nm': 0}, edges


def _chamfered_pad(pad, copper):
    """Read the same simple polygon KiCad uses in PAD::buildEffectiveShapes."""
    if pad.GetAttribute() not in (pcbnew.PAD_ATTRIB_SMD, pcbnew.PAD_ATTRIB_CONN) or len(copper) != 1:
        raise UnsupportedBoard('chamfered pads must be single-sided surface pads')
    if not (0 < pad.GetChamferPositions() <= 15 and 0 < pad.GetChamferRectRatio() <= 0.5
            and 0 <= pad.GetRoundRectRadiusRatio() <= 0.5):
        raise UnsupportedBoard('chamfered pad needs explicit corners and valid ratios')
    raw = pad.GetEffectiveShape(copper[0])
    if raw and raw.Type() == pcbnew.SH_COMPOUND:
        compound = pcbnew.Cast_to_SHAPE_COMPOUND(raw)
        pieces = list(compound.GetSubshapes()) if compound else []
    else:
        pieces = [raw] if raw else []
    if len(pieces) != 1 or pieces[0].Type() != pcbnew.SH_SIMPLE:
        raise UnsupportedBoard('chamfered pad needs one simple native polygon')
    shape, _ = _custom_convex_polygon(pieces[0], 'chamfered pad')
    return shape


def _custom_primitives(pad):
    # SWIG's GetPrimitives has no iterable binding. KiCad's writer keeps
    # arc vertices and thermal-spoke proxies that its collision shapes can
    # tessellate or omit. Quoted properties are not elements.
    writer = pcbnew.PCB_IO_KICAD_SEXPR()
    writer.Format(pad)
    for token in re.finditer(r'"(?:\\.|[^"\\])*"|\(\s*([^()\s"]+)', writer.GetStringOutput(True)):
        name = token.group(1)
        if name and (name == 'arc' or name.startswith('gr_')):
            yield name


def _custom_outline(pad, layer, label):
    # KiCad's PAD::doCheckPad tests for split copper using this approximation.
    # Use it only for validation. It is not the exported shape.
    merged = pcbnew.SHAPE_POLY_SET()
    pad.MergePrimitivesAsPolygon(layer, merged)
    if merged.OutlineCount() > 1:
        raise ValueError(f'{label}: padstack_invalid (custom pad shape must resolve to a single polygon, '
                         f'found {merged.OutlineCount()} outlines)')
    if merged.OutlineCount() == 0:
        raise UnsupportedBoard(f'{label}: empty custom copper is not represented')
    return merged


def _plated_polygon_layer(pad, layer, label):
    if _custom_outline(pad, layer, label).HasHoles():
        raise UnsupportedBoard(f'{label}: custom polygon contains a cutout')
    raw = pad.GetEffectiveShape(layer)
    compound = pcbnew.Cast_to_SHAPE_COMPOUND(raw) if raw and raw.Type() == pcbnew.SH_COMPOUND else None
    pieces = list(compound.GetSubshapes()) if compound else []
    if len(pieces) < 2 or pieces[1].Type() != pcbnew.SH_SIMPLE:
        raise UnsupportedBoard(f'{label}: expected a filled polygon after the anchor')
    polygon, edges = _custom_convex_polygon(pieces[1], label)
    if not _convex_contains_anchor(edges, pieces[0]):
        raise UnsupportedBoard(f'{label}: anchor protrudes beyond the polygon')
    if len(pieces) == 2:
        return polygon

    # A uniformly stroked filled polygon is the convex polygon swept by
    # a disk of half the stroke width. Check all native capsules exactly.
    pending = {tuple(sorted((tuple(a), tuple(b)))) for a, b in edges}
    vertices = set(map(tuple, polygon['vertices']))
    width = None
    repeated = False
    for piece in pieces[2:]:
        if piece.Type() != pcbnew.SH_SEGMENT:
            raise UnsupportedBoard(f'{label}: non-linear polygon stroke')
        stroke = pcbnew.Cast_to_SHAPE_SEGMENT(piece)
        if width is None:
            width = stroke.GetWidth()
        if width <= 0 or width % 2 or stroke.GetWidth() != width:
            raise UnsupportedBoard(f'{label}: polygon stroke requires a uniform positive even width')
        segment = stroke.GetSeg()
        edge = tuple(sorted((tuple(point(segment.A)), tuple(point(segment.B)))))
        # KiCad can repeat the closing vertex. Its disk is already included
        # in the two adjacent capsules, provided it lies at a vertex.
        if not repeated and edge[0] == edge[1] and edge[0] in vertices:
            repeated = True
            continue
        if edge not in pending:
            raise UnsupportedBoard(f'{label}: stroke disagrees with the polygon')
        pending.remove(edge)
    if pending:
        raise UnsupportedBoard(f'{label}: incomplete polygon stroke')
    polygon['radius_nm'] = width // 2
    return polygon


def _plated_custom_polygon(pad, copper):
    label = f'custom pad {pad.GetParentFootprint().GetReference()}.{pad.GetNumber()}'
    board = pad.GetBoard()
    if (board is None or set(copper) != set(board.GetEnabledLayers().CuStack())
            or pad.Padstack().Mode() != pcbnew.PADSTACK.MODE_NORMAL
            or pad.GetUnconnectedLayerMode() != pcbnew.UNCONNECTED_LAYER_MODE_KEEP_ALL):
        raise UnsupportedBoard(f'{label}: plated polygon must use uniform copper on every enabled layer')
    if pad.GetCustomShapeInZoneOpt() != pcbnew.CUSTOM_SHAPE_ZONE_MODE_OUTLINE:
        raise UnsupportedBoard(f'{label}: plated polygon requires outline zone clearance')
    if list(_custom_primitives(pad)) != ['gr_poly']:
        # Keep reporting disjoint copper as an invalid padstack.
        _custom_outline(pad, copper[0], label)
        raise UnsupportedBoard(f'{label}: expected one native polygon on a plated custom pad')
    polygon = _plated_polygon_layer(pad, copper[0], label)
    for layer in copper[1:]:
        if _plated_polygon_layer(pad, layer, label) != polygon:
            raise UnsupportedBoard(f'{label}: plated polygon copper differs between layers')
    return polygon


def _custom_pad_shape(pad, layer):
    label = f'custom pad {pad.GetParentFootprint().GetReference()}.{pad.GetNumber()}'
    _custom_outline(pad, layer, label)
    if pad.GetAttribute() not in (pcbnew.PAD_ATTRIB_SMD, pcbnew.PAD_ATTRIB_CONN):
        raise UnsupportedBoard(f'{label}: only single-sided surface custom pads are represented')
    mask = {pcbnew.F_Cu: pcbnew.F_Mask, pcbnew.B_Cu: pcbnew.B_Mask}.get(layer)
    if mask is None or not pad.GetLayerSet().Contains(mask):
        raise UnsupportedBoard(f'{label}: a solder-mask opening on the copper face is required')
    expected_types = [(pcbnew.SH_CIRCLE, pcbnew.SH_RECT, pcbnew.SH_SIMPLE)]  # anchor
    primitive_types = {'gr_poly': (pcbnew.SH_SIMPLE,), 'gr_rect': (pcbnew.SH_RECT, pcbnew.SH_SIMPLE),
                       'gr_circle': (pcbnew.SH_CIRCLE,), 'gr_line': (pcbnew.SH_SEGMENT,)}
    for name in _custom_primitives(pad):
        if name in primitive_types:
            expected_types.append(primitive_types[name])
            if len(expected_types) > 16:
                raise UnsupportedBoard(f'{label}: a union of more than 16 copper shapes is not represented')
        else:
            raise UnsupportedBoard(f'{label}: native {name} primitive is not represented')

    raw = pad.GetEffectiveShape(layer)
    compound = pcbnew.Cast_to_SHAPE_COMPOUND(raw) if raw and raw.Type() == pcbnew.SH_COMPOUND else None
    pieces = list(compound.GetSubshapes()) if compound else []
    if len(pieces) != len(expected_types):
        raise UnsupportedBoard(f'{label}: compound copper needs more than one analytical shape per native primitive')
    if any(p.Type() not in types for p, types in zip(pieces, expected_types)):
        raise UnsupportedBoard(f'{label}: a native primitive has an unsupported analytical copper shape')

    pad_pos = point(pad.GetPosition())
    shapes = []
    for piece in pieces:
        if piece.Type() == pcbnew.SH_SEGMENT and (piece.GetWidth() <= 0 or piece.GetWidth() % 2):
            raise UnsupportedBoard(f'{label}: custom copper line needs a positive even width in nanometres')
        shape = _effective_primitive_shape(piece, pad_pos)
        if shape is None:
            shape, _ = _custom_convex_polygon(piece, label)
        shapes.append(shape)
    if len(shapes) == 1:
        return shapes[0]
    if len(shapes) == 2 and pieces[1].Type() in (pcbnew.SH_RECT, pcbnew.SH_SIMPLE):
        polygon, edges = _custom_convex_polygon(pieces[1], label)
        if _convex_contains_anchor(edges, pieces[0]):
            return polygon
    if pad.GetCustomShapeInZoneOpt() != pcbnew.CUSTOM_SHAPE_ZONE_MODE_OUTLINE and any(
            not z.GetIsRuleArea() and z.GetLayerSet().Contains(layer) for z in pad.GetBoard().Zones()):
        raise UnsupportedBoard(f'{label}: convex-hull zone clearance for compound copper is not represented')
    # One native identity, terminal, net, and mask opening. Rust validates
    # positive-area connectivity and measures contacts on the complete union.
    return {'kind': 'union', 'shapes': shapes}


def pad_shape(pad, cu_layers=None):
    """Decode the pad shape, returning None for standalone stencil apertures."""
    raw_copper = [layer for layer in pad.GetLayerSet().Seq() if pcbnew.IsCopperLayer(layer)]
    attrib = pad.GetAttribute()
    if cu_layers is not None:
        cu_set = set(cu_layers)
        if attrib == pcbnew.PAD_ATTRIB_PTH:
            copper = [layer for layer in raw_copper if layer in cu_set]
        elif attrib == pcbnew.PAD_ATTRIB_NPTH:
            copper = []
        else:
            if any(layer not in cu_set for layer in raw_copper):
                raise UnsupportedBoard('pad references a disabled copper layer')
            copper = raw_copper
    else:
        copper = [] if attrib == pcbnew.PAD_ATTRIB_NPTH else raw_copper
    layer_set = pad.GetLayerSet()
    has_f_mask = layer_set.Contains(pcbnew.F_Mask)
    has_b_mask = layer_set.Contains(pcbnew.B_Mask)
    if attrib in (pcbnew.PAD_ATTRIB_SMD, pcbnew.PAD_ATTRIB_CONN):
        if any(point(getter()) != [0, 0] for getter in (
                pad.GetDrillSize, pad.GetSecondaryDrillSize, pad.GetTertiaryDrillSize)):
            raise UnsupportedBoard('drilled pads are not represented')
        if not copper and not pad.GetNumber() and pad.GetNetCode() == 0:
            layers = set(layer_set.Seq())
            if layers and layers <= {pcbnew.F_Paste, pcbnew.B_Paste}:
                return None
        if len(copper) != 1:
            raise UnsupportedBoard('SMD pads must sit on exactly one copper layer')
        cu_layer = copper[0]
        if (has_f_mask and cu_layer != pcbnew.F_Cu) or (has_b_mask and cu_layer != pcbnew.B_Cu):
            raise UnsupportedBoard('SMD pad solder-mask layer must match its copper layer')
    elif attrib == pcbnew.PAD_ATTRIB_PTH:
        if not copper:
            raise UnsupportedBoard('through-hole pads must include at least one copper layer')
        if (has_f_mask and pcbnew.F_Cu not in copper) or (has_b_mask and pcbnew.B_Cu not in copper):
            raise UnsupportedBoard('PTH pad solder-mask layer must match its copper layers')
        if hasattr(pad, 'GetPadstackMode') and hasattr(pcbnew, 'PAD_MODE_NORMAL'):
            if pad.GetPadstackMode() != pcbnew.PAD_MODE_NORMAL:
                raise UnsupportedBoard('non-uniform PTH padstack mode is not represented')
        if any(v <= 0 for v in point(pad.GetDrillSize())):
            raise ValueError('pad drill dimensions must be positive')
    elif attrib == pcbnew.PAD_ATTRIB_NPTH:
        if copper or int(pad.GetNetCode()) != 0:
            raise UnsupportedBoard('NPTH mounting holes cannot carry copper layers or a net')
    else:
        raise UnsupportedBoard('only SMD, PTH and NPTH pads are supported')
    size = point(pad.GetSize())
    if any(v <= 0 for v in size):
        raise ValueError('pad dimensions must be positive')
    kind = pad.GetShape()
    if kind == pcbnew.PAD_SHAPE_CUSTOM:
        if attrib == pcbnew.PAD_ATTRIB_PTH:
            if cu_layers is None and pad.GetBoard() is not None:
                enabled = set(pad.GetBoard().GetEnabledLayers().CuStack())
                copper = [layer for layer in copper if layer in enabled]
            return _plated_custom_polygon(pad, copper)
        return _custom_pad_shape(pad, copper[0] if copper else pcbnew.F_Cu)
    if kind == pcbnew.PAD_SHAPE_CHAMFERED_RECT:
        return _chamfered_pad(pad, copper)
    if kind not in (pcbnew.PAD_SHAPE_CIRCLE, pcbnew.PAD_SHAPE_RECT,
                    pcbnew.PAD_SHAPE_OVAL, pcbnew.PAD_SHAPE_ROUNDRECT,
                    pcbnew.PAD_SHAPE_TRAPEZOID):
        raise UnsupportedBoard('only circular, rectangular, oval, rounded-rectangle and trapezoid pads are supported')
    if kind == pcbnew.PAD_SHAPE_CIRCLE and size[0] != size[1]:
        raise UnsupportedBoard('circular pads require equal dimensions')
    radius = 0
    if kind == pcbnew.PAD_SHAPE_ROUNDRECT:
        if pad.GetChamferPositions() != 0:
            raise UnsupportedBoard('chamfered pads are not represented')
        ratio = pad.GetRoundRectRadiusRatio()
        native_radius = pad.GetRoundRectCornerRadius()
        if not math.isfinite(ratio) or not 0 <= ratio <= 0.5 or not math.isfinite(native_radius):
            raise ValueError('rounded pad radius ratio must be finite and between zero and one half')
        radius = int(native_radius)
        max_radius = (min(size) + 1) // 2 if ratio == 0.5 else min(size) // 2
        if radius != native_radius or not 0 <= radius <= max_radius:
            raise ValueError('rounded pad radius must be an integer within either half size')

    offset = point(pad.GetOffset())
    angle = pad.GetOrientationDegrees() % 180
    is_ortho = angle in (0, 90)
    is_even = size[0] % 2 == 0 and size[1] % 2 == 0

    return _decode_effective_pad_shape_checked(pad, copper, attrib, size, kind, radius, angle, is_ortho, is_even, offset)


def _pad_shape_on_layer(pad, layer_id, size, kind, radius, angle, is_ortho, is_even, offset):
    if offset == [0, 0] and is_ortho and is_even and kind in (
            pcbnew.PAD_SHAPE_CIRCLE, pcbnew.PAD_SHAPE_RECT,
            pcbnew.PAD_SHAPE_OVAL, pcbnew.PAD_SHAPE_ROUNDRECT):
        if kind == pcbnew.PAD_SHAPE_CIRCLE:
            return {'kind': 'circle', 'radius_nm': size[0] // 2}
        half = [v // 2 for v in size]
        if kind == pcbnew.PAD_SHAPE_RECT:
            radius = 0
        elif kind == pcbnew.PAD_SHAPE_OVAL:
            radius = min(half)
        else:
            raw_effective = pad.GetEffectiveShape(layer_id)
            if raw_effective is None or raw_effective.Type() == pcbnew.SH_NULL:
                raise UnsupportedBoard('native rounded-pad effective shape is unavailable')
            if raw_effective.Type() == pcbnew.SH_CIRCLE:
                circle = pcbnew.Cast_to_SHAPE_CIRCLE(raw_effective)
                if circle is None or point(circle.GetCenter()) != point(pad.GetPosition()) or circle.GetRadius() != radius:
                    raise UnsupportedBoard('native rounded-pad effective circle is not represented')
                return {'kind': 'circle', 'radius_nm': radius}
            effective = pcbnew.Cast_to_SHAPE_COMPOUND(raw_effective)
            if effective is None:
                raise UnsupportedBoard('native rounded-pad effective shape is not represented')
            if effective.Size() == 1 and effective.UniqueSubshape().Type() == pcbnew.SH_CIRCLE:
                circle = pcbnew.Cast_to_SHAPE_CIRCLE(effective.UniqueSubshape())
                if circle is None or point(circle.GetCenter()) != point(pad.GetPosition()) or circle.GetRadius() != radius:
                    raise UnsupportedBoard('native rounded-pad effective circle is not represented')
                return {'kind': 'circle', 'radius_nm': radius}
        if angle == 90:
            half.reverse()
        if kind == pcbnew.PAD_SHAPE_RECT:
            return {'kind': 'rect', 'half_size_nm': half}
        return {'kind': 'round_rect', 'half_size_nm': half, 'radius_nm': radius}

    if kind == pcbnew.PAD_SHAPE_CIRCLE or (kind == pcbnew.PAD_SHAPE_OVAL and size[0] == size[1]):
        shape_pos = point(pad.ShapePos(layer_id))
        if size[0] % 2 == 0 and shape_pos == point(pad.GetPosition()):
            return {'kind': 'circle', 'radius_nm': size[0] // 2}
        return {'kind': 'box_exact', 'center_2x': [2 * shape_pos[0], 2 * shape_pos[1]],
                'half_size_2x': [size[0], size[0]], 'radius_2x': size[0]}

    if is_ortho and (kind == pcbnew.PAD_SHAPE_RECT or (kind == pcbnew.PAD_SHAPE_ROUNDRECT and radius <= min(size) // 2)):
        w, h = size[0], size[1]
        if angle == 90:
            w, h = h, w
        shape_pos = point(pad.ShapePos(layer_id))
        if kind == pcbnew.PAD_SHAPE_ROUNDRECT:
            raw_effective = pad.GetEffectiveShape(layer_id)
            if raw_effective is None or raw_effective.Type() == pcbnew.SH_NULL:
                raise UnsupportedBoard('native rounded-pad effective shape is unavailable')
            if raw_effective.Type() == pcbnew.SH_CIRCLE:
                circle = pcbnew.Cast_to_SHAPE_CIRCLE(raw_effective)
                if circle is None:
                    raise UnsupportedBoard('native rounded-pad effective circle is not represented')
                c_pos = point(circle.GetCenter())
                c_r = int(circle.GetRadius())
                if c_pos == point(pad.GetPosition()):
                    return {'kind': 'circle', 'radius_nm': c_r}
                return {'kind': 'box_exact', 'center_2x': [2 * c_pos[0], 2 * c_pos[1]],
                        'half_size_2x': [2 * c_r, 2 * c_r], 'radius_2x': 2 * c_r}
            if raw_effective.Type() == pcbnew.SH_COMPOUND:
                effective = pcbnew.Cast_to_SHAPE_COMPOUND(raw_effective)
                if effective is None:
                    raise UnsupportedBoard('native rounded-pad effective shape is not represented')
                if effective.Size() == 1 and effective.UniqueSubshape().Type() == pcbnew.SH_CIRCLE:
                    circle = pcbnew.Cast_to_SHAPE_CIRCLE(effective.UniqueSubshape())
                    if circle is None:
                        raise UnsupportedBoard('native rounded-pad effective circle is not represented')
                    c_pos = point(circle.GetCenter())
                    c_r = int(circle.GetRadius())
                    if c_pos == point(pad.GetPosition()):
                        return {'kind': 'circle', 'radius_nm': c_r}
                    return {'kind': 'box_exact', 'center_2x': [2 * c_pos[0], 2 * c_pos[1]],
                            'half_size_2x': [2 * c_r, 2 * c_r], 'radius_2x': 2 * c_r}
        radius_2x = 0 if kind == pcbnew.PAD_SHAPE_RECT else 2 * radius
        return {'kind': 'box_exact', 'center_2x': [2 * shape_pos[0], 2 * shape_pos[1]],
                'half_size_2x': [w, h], 'radius_2x': radius_2x}

    return _decode_effective_pad_shape(pad, radius_hint=radius if kind == pcbnew.PAD_SHAPE_ROUNDRECT else None, layer_id=layer_id)


def _decode_effective_pad_shape_checked(pad, copper, attrib, size, kind, radius, angle, is_ortho, is_even, offset):
    ref_layer = copper[0] if copper else pcbnew.F_Cu
    shape = _pad_shape_on_layer(pad, ref_layer, size, kind, radius, angle, is_ortho, is_even, offset)
    if attrib == pcbnew.PAD_ATTRIB_PTH and len(copper) > 1:
        for extra_layer in copper[1:]:
            if _pad_shape_on_layer(pad, extra_layer, size, kind, radius, angle, is_ortho, is_even, offset) != shape:
                raise UnsupportedBoard('non-uniform PTH padstack across copper layers is not represented')
    return shape


def _check_decimal_nm(value, *, min_mm, max_mm, message, label='pad dimensions'):
    if '_' in value:
        raise ValueError(message)
    try:
        num = Decimal(value)
    except InvalidOperation as error:
        raise ValueError(message) from error
    if not num.is_finite():
        raise ValueError(message)
    if num <= min_mm if min_mm == 0 and message.startswith('pad dimensions') else not (min_mm <= num <= max_mm):
        raise ValueError(message)
    if min_mm == 0 and num > max_mm:
        raise ValueError(message)
    _, digits, exponent = num.as_tuple()
    if exponent < -6 and any(digits[max(0, len(digits) + exponent + 6):]):
        raise ValueError(f'{label} must be exact integer nanometres')
    return num


_ARC_LABELS = {'gr_arc': 'arc graphic', 'fp_arc': 'arc graphic', 'arc': 'copper arc'}
_ARC_POINTS = ('start', 'mid', 'end')


def _check_source_arc(head, fields):
    # KiCad can convert a folded arc to a segment during LoadBoard, losing
    # the midpoint. Keep legacy center/end/angle decoding with pcbnew.
    points = dict(fields)
    if 'mid' not in points:
        return
    if len(fields) != len(points):
        raise UnsupportedBoard(f'duplicate {_ARC_LABELS[head]} field')
    ident = points.pop('uuid', None)
    if points.keys() != set(_ARC_POINTS):
        raise UnsupportedBoard(f'invalid {_ARC_LABELS[head]} points')

    def coordinate(value):
        # pcbnew stores VECTOR2I coordinates in signed 32-bit nanometres.
        mm = _check_decimal_nm(
            value, min_mm=Decimal('-2147.483648'), max_mm=Decimal('2147.483647'),
            label='arc coordinates', message='arc coordinates must fit native integer nanometres',
        )
        return int(mm * 1_000_000)

    arc = tuple([coordinate(v) for v in points[k]] for k in _ARC_POINTS)
    _check_arc_points(*arc, context_label=_ARC_LABELS[head])
    if head == 'arc' and _cross(*arc) != 0:
        return ident, arc


def _source_chamfer(pad, fields):
    """KiCad stores a chamfer as two extra fields on a roundrect."""
    corners = {'top_left': 1, 'top_right': 2, 'bottom_left': 4, 'bottom_right': 8}
    if len(pad) < 3 or pad[1] not in ('smd', 'connect') or pad[2] != 'roundrect':
        raise UnsupportedBoard('chamfered pad needs a surface roundrect')
    names = fields.get('chamfer', [])
    ratios = fields.get('chamfer_ratio', [])
    ids = fields.get('uuid', []) + fields.get('tstamp', [])
    if (len(ids) != 1 or len(names) != 1 or not names[0] or len(ratios) != 1
            or len(ratios[0]) != 1 or len(ids[0]) != 1
            or not set(names[0]) <= corners.keys() or len(set(names[0])) != len(names[0])):
        raise UnsupportedBoard('chamfered pad needs one identity, ratio and set of distinct corners')
    value = ratios[0][0]
    try:
        ratio = Decimal(value)
    except InvalidOperation as error:
        raise ValueError('invalid chamfered pad ratio') from error
    if '_' in value or not ratio.is_finite() or not 0 < ratio <= Decimal('.5') or not float(ratio):
        raise ValueError('chamfered pad ratio must be positive and at most one half')
    pad_id = str(uuid.UUID(ids[0][0].strip('"')))
    return pad_id, sum(corners[name] for name in names[0]), float(ratio)


def validate_native_pad_scalars(body: bytes, *, chamfers=None):
    """Check pad scalars and arc points before pcbnew normalizes the model.

    This small S-expression token walk validates source scalars only. Native
    decoding still owns the board, and Rust owns all copper geometry decisions.
    Return the source copper arcs for comparison with the native model.
    Quoted text cannot manufacture a pad or arc expression.
    """
    copper_arcs = []
    stack = []
    tokens = re.finditer(r'\(|\)|"(?:\\.|[^"\\])*"|[^\s()"]+|"', body.decode('utf-8'))
    for match in tokens:
        token = match.group()
        if token == '"':
            raise ValueError('unterminated string in native board expression')
        if token == '(':
            in_pad_descendant = bool(stack and (stack[-1][0] == 'pad' or stack[-1][2]))
            in_pad_direct = bool(stack and stack[-1][0] == 'pad')
            in_drill_direct = bool(stack and stack[-1][0] == 'drill')
            stack.append([None, [], in_pad_descendant, in_pad_direct, False, in_drill_direct, None])
        elif token == ')':
            if not stack:
                raise ValueError('unbalanced native board expression')
            head, values, in_pad_descendant, in_pad_direct, saw_size, in_drill_direct, fields = stack.pop()
            if head in _ARC_POINTS and stack and stack[-1][0] in _ARC_LABELS:
                if len(values) != 2:
                    raise ValueError('arc point requires two coordinates')
                stack[-1][1].append((head, values))
                continue
            if head == 'uuid' and stack and stack[-1][0] == 'arc':
                if len(values) != 1:
                    raise ValueError('copper arc requires one UUID')
                stack[-1][1].append((head, str(uuid.UUID(values[0].strip('"')))))
                continue
            if head in _ARC_LABELS:
                arc = _check_source_arc(head, values)
                if arc and stack and stack[-1][0] == 'kicad_pcb':
                    copper_arcs.append(arc)
                continue
            if in_pad_descendant and head == 'drill':
                pad_frame = next((frame for frame in reversed(stack) if frame[0] == 'pad'), None)
                pad_attrib = pad_frame[1][1] if pad_frame and len(pad_frame[1]) >= 2 else None
                drill_vals = values[1:] if values and values[0] == 'oval' else values
                if not drill_vals:
                    if pad_attrib == 'smd' and saw_size:
                        continue
                    if pad_attrib not in ('thru_hole', 'np_thru_hole'):
                        raise UnsupportedBoard('drilled pads are not represented')
                    raise ValueError('pad drill dimensions must be declared explicitly')
                if pad_attrib not in ('thru_hole', 'np_thru_hole'):
                    raise UnsupportedBoard('drilled pads are not represented')
                if not 1 <= len(drill_vals) <= 2:
                    raise ValueError('pad drill dimensions must be declared explicitly')
                for v in drill_vals:
                    num = _check_decimal_nm(v, min_mm=0, max_mm=200,
                                            message='pad drill dimensions must be finite positive scalars <= 200 mm')
                    if num <= 0:
                        raise ValueError('pad drill dimensions must be positive and at most 200 mm')
                continue
            if in_pad_descendant and in_drill_direct and head == 'offset':
                if len(values) != 2:
                    raise ValueError('drill offset requires two coordinates')
                for v in values:
                    _check_decimal_nm(v, min_mm=-200, max_mm=200,
                                      message='drill offset must be finite scalars within +/-200 mm')
                if stack and stack[-1][0] == 'drill':
                    stack[-1][4] = True
                continue
            if in_pad_descendant and head == 'padstack':
                raise UnsupportedBoard('custom pad stacks are not represented')
            if in_pad_descendant and head in ('chamfer', 'chamfer_ratio') and not in_pad_direct:
                raise UnsupportedBoard('nested chamfered pad fields are not represented')
            if in_pad_direct and head in ('chamfer', 'chamfer_ratio', 'uuid', 'tstamp'):
                if stack[-1][6] is None:
                    stack[-1][6] = {}
                stack[-1][6].setdefault(head, []).append(values)
            if head == 'pad' and fields and ('chamfer' in fields or 'chamfer_ratio' in fields):
                record = _source_chamfer(values, fields)
                if chamfers is not None:
                    chamfers.append(record)
            if head == 'pad' and not saw_size:
                raise ValueError('pad dimensions must be declared explicitly')
            if not in_pad_direct or head not in ('size', 'roundrect_rratio'):
                continue
            if any('_' in value for value in values):
                raise ValueError('pad dimensions/radius must be finite numeric scalars')
            try:
                numbers = [Decimal(value) for value in values]
            except InvalidOperation as error:
                raise ValueError('pad dimensions/radius must be finite numeric scalars') from error
            if not all(v.is_finite() for v in numbers):
                raise ValueError('pad dimensions/radius must be finite numeric scalars')
            if head == 'size':
                if len(numbers) != 2 or any(v <= 0 or v > 200 for v in numbers):
                    raise ValueError('pad dimensions must be positive and at most 200 mm')
                for value in numbers:
                    _, digits, exponent = value.as_tuple()
                    if exponent < -6 and any(digits[max(0, len(digits) + exponent + 6):]):
                        raise ValueError('pad dimensions must be exact integer nanometres')
                stack[-1][4] = True
            if head == 'roundrect_rratio' and (len(numbers) != 1 or not 0 <= numbers[0] <= Decimal('.5')):
                raise ValueError('rounded pad radius ratio must be between zero and one half')
        elif stack:
            if stack[-1][0] is None:
                stack[-1][0] = token
            elif stack[-1][0] == 'uuid' and len(stack) >= 2 and stack[-2][0] == 'arc':
                stack[-1][1].append(token)
            elif stack[-1][0] in _ARC_POINTS and len(stack) >= 2 and stack[-2][0] in _ARC_LABELS:
                stack[-1][1].append(token)
            elif stack[-1][0] == 'pad':
                stack[-1][1].append(token)
            elif stack[-1][3] and stack[-1][0] in (
                    'size', 'roundrect_rratio', 'drill', 'chamfer', 'chamfer_ratio', 'uuid', 'tstamp'):
                stack[-1][1].append(token)
            elif stack[-1][5] and stack[-1][0] == 'offset':
                stack[-1][1].append(token)
    if stack:
        raise ValueError('unbalanced native board expression')
    return copper_arcs


def _extract_text_shapes(drawing, *, layer, base_id, context_label):
    if drawing.IsKnockout():
        raise UnsupportedBoard(f'{context_label} knockout text graphics are not represented')
    eff = drawing.GetEffectiveShape(layer)
    if eff is None or eff.Type() == pcbnew.SH_NULL:
        return []
    if eff.Type() == pcbnew.SH_COMPOUND:
        comp = pcbnew.Cast_to_SHAPE_COMPOUND(eff)
        if comp is None:
            raise UnsupportedBoard(f'{context_label} non-shape graphics are not represented')
        subshapes = list(comp.GetSubshapes())
    else:
        subshapes = [eff]
    shapes = []
    for sub in subshapes:
        stype = sub.Type()
        if stype == pcbnew.SH_SEGMENT:
            seg_shape = pcbnew.Cast_to_SHAPE_SEGMENT(sub)
            if seg_shape is None:
                raise UnsupportedBoard(f'{context_label} non-shape graphics are not represented')
            seg = seg_shape.GetSeg()
            a, b = point(seg.A), point(seg.B)
            width_nm = int(seg_shape.GetWidth())
            if width_nm < 0:
                raise UnsupportedBoard(f'{context_label} negative-width text stroke is not represented')
            if a == b:
                if width_nm >= 2:
                    shapes.append({'kind': 'circle', 'center': a, 'radius_nm': width_nm // 2,
                                   'width_nm': 0, 'filled': True})
                continue
            shapes.append({'kind': 'segment', 'start': a, 'end': b, 'width_nm': width_nm})
        elif stype == pcbnew.SH_RECT:
            rect = pcbnew.Cast_to_SHAPE_RECT(sub)
            if rect is None:
                raise UnsupportedBoard(f'{context_label} non-shape graphics are not represented')
            pos = point(rect.GetPosition())
            sz = point(rect.GetSize())
            width_nm = max(0, int(rect.GetWidth()))
            filled = bool(rect.IsSolid())
            if sz[0] <= 0 or sz[1] <= 0:
                raise UnsupportedBoard(f'{context_label} degenerate text rectangle is not represented')
            corners = [pos, [pos[0] + sz[0], pos[1]], [pos[0] + sz[0], pos[1] + sz[1]], [pos[0], pos[1] + sz[1]]]
            shapes.append({'kind': 'polygon', 'outer': corners, 'width_nm': width_nm, 'filled': filled})
        elif stype == pcbnew.SH_CIRCLE:
            circ = pcbnew.Cast_to_SHAPE_CIRCLE(sub)
            if circ is None:
                raise UnsupportedBoard(f'{context_label} non-shape graphics are not represented')
            radius_nm = int(circ.GetRadius())
            if radius_nm <= 0:
                raise UnsupportedBoard(f'{context_label} degenerate text circle is not represented')
            shapes.append({
                'kind': 'circle',
                'center': point(circ.GetCenter()),
                'radius_nm': radius_nm,
                'width_nm': max(0, int(circ.GetWidth())),
                'filled': bool(circ.IsSolid()),
            })
        elif stype == pcbnew.SH_POLY_SET:
            poly_set = pcbnew.Cast_to_SHAPE_POLY_SET(sub)
            if poly_set is None:
                raise UnsupportedBoard(f'{context_label} non-shape graphics are not represented')
            width_nm = max(0, int(poly_set.GetWidth()))
            filled = bool(poly_set.IsSolid())
            if filled:
                poly_set = pcbnew.SHAPE_POLY_SET(poly_set)
                poly_set.Simplify()
            count = poly_set.OutlineCount()
            if count <= 0:
                raise UnsupportedBoard('empty polygon graphic is not represented')
            for o_idx in range(count):
                outline_ring = poly_set.Outline(o_idx)
                if outline_ring.ArcCount() != 0:
                    raise UnsupportedBoard(f'{context_label} curved arc text polygons are not represented')
                outer = _extract_poly_ring(outline_ring)
                if len(outer) < 3 or _is_collinear_ring(outer, check_area=filled):
                    raise UnsupportedBoard('degenerate polygon graphic is not represented')
                holes = []
                for h in range(poly_set.HoleCount(o_idx)):
                    hole_ring = poly_set.Hole(o_idx, h)
                    if hole_ring.ArcCount() != 0:
                        raise UnsupportedBoard(f'{context_label} curved arc text holes are not represented')
                    hole = _extract_poly_ring(hole_ring)
                    if len(hole) < 3 or _is_collinear_ring(hole):
                        raise UnsupportedBoard('degenerate polygon hole graphic is not represented')
                    holes.append(hole)
                shape_obj = {'kind': 'polygon', 'outer': outer, 'width_nm': width_nm, 'filled': filled}
                if holes:
                    shape_obj['holes'] = holes
                shapes.append(shape_obj)
        else:
            raise UnsupportedBoard(f'{context_label} non-shape graphics are not represented')
    base_uuid = uuid.UUID(base_id)
    return [(str(uuid.uuid5(base_uuid, str(idx))), shape_obj) for idx, shape_obj in enumerate(shapes)]


def _extract_graphic_poly_rings(drawing, *, context_label):
    raw_set = drawing.GetPolyShape()
    for idx in range(raw_set.OutlineCount()):
        if raw_set.Outline(idx).ArcCount() != 0:
            raise UnsupportedBoard(f'{context_label} curved arc polygon graphics are not represented')
        for h in range(raw_set.HoleCount(idx)):
            if raw_set.Hole(idx, h).ArcCount() != 0:
                raise UnsupportedBoard(f'{context_label} curved arc polygon holes are not represented')
    poly_set = raw_set
    if bool(drawing.IsSolidFill()):
        poly_set = pcbnew.SHAPE_POLY_SET(raw_set)
        poly_set.Simplify()
    count = poly_set.OutlineCount()
    if count <= 0:
        raise UnsupportedBoard('empty polygon graphic is not represented')
    rings = []
    for idx in range(count):
        outline_ring = poly_set.Outline(idx)
        if outline_ring.ArcCount() != 0:
            raise UnsupportedBoard(f'{context_label} curved arc polygon graphics are not represented')
        outer = _extract_poly_ring(outline_ring)
        if len(outer) < 3 or _is_collinear_ring(outer, check_area=bool(drawing.IsSolidFill())):
            raise UnsupportedBoard('degenerate polygon graphic is not represented')
        holes = []
        for h in range(poly_set.HoleCount(idx)):
            hole_ring = poly_set.Hole(idx, h)
            if hole_ring.ArcCount() != 0:
                raise UnsupportedBoard(f'{context_label} curved arc polygon holes are not represented')
            hole = _extract_poly_ring(hole_ring)
            if len(hole) < 3 or _is_collinear_ring(hole):
                raise UnsupportedBoard('degenerate polygon hole graphic is not represented')
            holes.append(hole)
        rings.append((outer, holes))
    return rings


def _check_graphic_drawing(drawing, *, context_label, layer=None):
    if isinstance(drawing, pcbnew.PCB_DIMENSION_BASE):
        raise UnsupportedBoard(f'{context_label} non-shape graphics are not represented')
    if type(drawing) is pcbnew.PCB_TEXT:
        if drawing.IsKnockout():
            raise UnsupportedBoard(f'{context_label} knockout text graphics are not represented')
        _extract_text_shapes(drawing, layer=drawing.GetLayer() if layer is None else layer,
                             base_id=item_id(drawing), context_label=context_label)
        return
    if isinstance(drawing, pcbnew.PCB_TEXTBOX):
        raise UnsupportedBoard(f'{context_label} text box graphics are not represented')
    if not isinstance(drawing, pcbnew.PCB_SHAPE):
        raise UnsupportedBoard(f'{context_label} non-shape graphics are not represented')
    if drawing.GetLocalSolderMaskMargin() is not None:
        raise UnsupportedBoard(f'{context_label} solder-mask margins are not represented')
    effective_layer = drawing.GetLayer() if layer is None else layer
    if pcbnew.IsCopperLayer(effective_layer) and drawing.HasSolderMask():
        raise UnsupportedBoard(f'{context_label} solder-mask openings are not represented')
    if drawing.GetShape() == pcbnew.SHAPE_T_BEZIER:
        raise UnsupportedBoard(f'{context_label} Bezier curves are not represented')
    if drawing.IsHatchedFill():
        raise UnsupportedBoard(f'{context_label} hatched fill graphics are not represented')
    _extract_graphic_shapes(drawing, base_id=item_id(drawing), layer=effective_layer, context_label=context_label)


def _check_arc_points(start, mid, end, *, context_label='arc graphic'):
    if (
        start == mid
        or mid == end
        or start == end
        or (_cross(start, mid, end) == 0 and _dot(start, mid, end) <= 0)
    ):
        raise UnsupportedBoard(f'degenerate {context_label} is not represented')


def _extract_poly_ring(poly):
    pts = [point(poly.CPoint(j)) for j in range(poly.PointCount())]
    return _simplify_ring(pts)


def _extract_graphic_shapes(drawing, *, base_id, layer=None, context_label='graphic'):
    if type(drawing) is pcbnew.PCB_TEXT:
        return _extract_text_shapes(drawing, layer=drawing.GetLayer() if layer is None else layer,
                                    base_id=base_id, context_label=context_label)
    if isinstance(drawing, pcbnew.PCB_TEXTBOX):
        raise UnsupportedBoard(f'{context_label} text box graphics are not represented')
    shape_t = drawing.GetShape()
    width_nm = int(drawing.GetWidth())
    if width_nm < 0:
        raise UnsupportedBoard(f'{context_label} negative-width graphic is not represented')
    filled = bool(drawing.IsSolidFill())
    if shape_t == pcbnew.SHAPE_T_SEGMENT:
        a, b = point(drawing.GetStart()), point(drawing.GetEnd())
        if a == b:
            return []
        return [(base_id, {'kind': 'segment', 'start': a, 'end': b, 'width_nm': width_nm})]
    if shape_t == pcbnew.SHAPE_T_ARC:
        start, mid, end = point(drawing.GetStart()), point(drawing.GetArcMid()), point(drawing.GetEnd())
        _check_arc_points(start, mid, end)
        return [(base_id, {
            'kind': 'arc',
            'start': start,
            'mid': mid,
            'end': end,
            'width_nm': width_nm,
        })]
    if shape_t == pcbnew.SHAPE_T_CIRCLE:
        center = point(drawing.GetCenter())
        end = point(drawing.GetEnd())
        radius_nm = int(drawing.GetRadius())
        if radius_nm <= 0 or center == end:
            raise UnsupportedBoard('degenerate circle graphic is not represented')
        return [(base_id, {
            'kind': 'circle',
            'center': center,
            'radius_nm': radius_nm,
            'width_nm': width_nm,
            'filled': filled,
        })]
    if shape_t == pcbnew.SHAPE_T_RECT:
        corners = _simplify_ring([point(p) for p in drawing.GetRectCorners()])
        if len(corners) < 3 or _is_collinear_ring(corners):
            raise UnsupportedBoard('degenerate rectangle graphic is not represented')
        area2 = sum(corners[i][0] * corners[(i + 1) % len(corners)][1]
                    - corners[(i + 1) % len(corners)][0] * corners[i][1]
                    for i in range(len(corners)))
        if area2 < 0:
            corners.reverse()
        return [(base_id, {'kind': 'polygon', 'outer': corners, 'width_nm': width_nm, 'filled': filled})]
    if shape_t == pcbnew.SHAPE_T_POLY:
        rings = _extract_graphic_poly_rings(drawing, context_label=context_label)
        count = len(rings)
        out = []
        for idx, (outer, holes) in enumerate(rings):
            shape_obj = {'kind': 'polygon', 'outer': outer, 'width_nm': width_nm, 'filled': filled}
            if holes:
                shape_obj['holes'] = holes
            item_uuid = base_id if count == 1 else str(uuid.uuid5(uuid.UUID(base_id), str(idx)))
            out.append((item_uuid, shape_obj))
        return out
    raise UnsupportedBoard('unsupported native graphic shape')


def _zone_connection_str(conn, *, allow_inherited: bool = False):
    mapping = {
        pcbnew.ZONE_CONNECTION_NONE: 'none',
        pcbnew.ZONE_CONNECTION_THERMAL: 'thermal',
        pcbnew.ZONE_CONNECTION_FULL: 'solid',
        pcbnew.ZONE_CONNECTION_THT_THERMAL: 'tht_thermal',
    }
    if allow_inherited:
        mapping[pcbnew.ZONE_CONNECTION_INHERITED] = 'inherited'
    if conn not in mapping:
        raise UnsupportedBoard(f'unsupported zone pad connection mode: {conn}')
    return mapping[conn]


def _island_removal_str(mode):
    mapping = {
        pcbnew.ISLAND_REMOVAL_MODE_ALWAYS: 'always',
        pcbnew.ISLAND_REMOVAL_MODE_NEVER: 'never',
        pcbnew.ISLAND_REMOVAL_MODE_AREA: 'area_limit',
    }
    if mode not in mapping:
        raise UnsupportedBoard(f'unsupported zone island removal mode: {mode}')
    return mapping[mode]


def _extract_zone_polygons(zone, *, label: str):
    outline = zone.Outline()
    if outline is None or outline.OutlineCount() < 1:
        raise UnsupportedBoard(f'{label} must have at least one outline polygon')
    polygons = []
    for idx in range(outline.OutlineCount()):
        ring = outline.Outline(idx)
        if ring.ArcCount() != 0:
            raise UnsupportedBoard(f'{label} curved arc outlines are not represented')
        if not ring.IsClosed():
            raise UnsupportedBoard(f'{label} open outline is not represented')
        outer = _extract_poly_ring(ring)
        if len(outer) < 3 or _is_collinear_ring(outer):
            raise UnsupportedBoard(f'{label} outline polygon is degenerate')
        holes = []
        for h in range(outline.HoleCount(idx)):
            hr = outline.Hole(idx, h)
            if hr.ArcCount() != 0:
                raise UnsupportedBoard(f'{label} curved arc holes are not represented')
            if not hr.IsClosed():
                raise UnsupportedBoard(f'{label} open hole is not represented')
            hole = _extract_poly_ring(hr)
            if len(hole) < 3 or _is_collinear_ring(hole):
                raise UnsupportedBoard(f'{label} hole polygon is degenerate')
            holes.append(hole)
        poly = {'outer': outer}
        if holes:
            poly['holes'] = holes
        polygons.append(poly)
    return polygons


def _extract_rule_area_polygon(zone):
    return _extract_zone_polygons(zone, label='rule area')[0]


def _all_board_zones(board):
    zones = list(board.Zones())
    for footprint in board.GetFootprints():
        zones.extend(footprint.Zones())
    return zones


def _board_has_teardrops(board, all_zones=None) -> bool:
    zones = _all_board_zones(board) if all_zones is None else all_zones
    if hasattr(board, 'LegacyTeardrops') and board.LegacyTeardrops():
        return True
    if any(z.IsTeardropArea() for z in zones):
        return True
    if any(pad.GetTeardropsEnabled() for pad in board.GetPads()):
        return True
    if any(
        isinstance(track, pcbnew.PCB_VIA) and track.GetTeardropsEnabled()
        for track in board.GetTracks()
    ):
        return True
    return False


def _validate_zone(zone, cu_set):
    raw_copper = [l for l in zone.GetLayerSet().Seq() if pcbnew.IsCopperLayer(l)]
    if any(l not in cu_set for l in raw_copper):
        raise UnsupportedBoard('zone or rule area references a disabled copper layer')
    if zone.GetIsRuleArea():
        if zone.GetPlacementAreaEnabled():
            raise UnsupportedBoard('placement rule areas are not represented')
        _extract_zone_polygons(zone, label='rule area')
        return
    if zone.IsTeardropArea():
        raise UnsupportedBoard('teardrop zones are not represented')
    if zone.GetFillMode() != pcbnew.ZONE_FILL_MODE_POLYGONS:
        raise UnsupportedBoard('hatched copper zones are not represented')
    if not raw_copper:
        raise UnsupportedBoard('copper zone has no active copper layers')
    _zone_connection_str(zone.GetPadConnection(), allow_inherited=False)
    _island_removal_str(zone.GetIslandRemovalMode())
    _extract_zone_polygons(zone, label='copper zone')


def _via_kind_str(via_type):
    if via_type == pcbnew.VIATYPE_THROUGH:
        return 'through'
    if via_type in (pcbnew.VIATYPE_BLIND, pcbnew.VIATYPE_BURIED):
        return 'blind_buried'
    if via_type == pcbnew.VIATYPE_MICROVIA:
        return 'micro'
    raise UnsupportedBoard('unsupported via type')


def _extract_via(via, cu_layers):
    kind = _via_kind_str(via.GetViaType())
    if hasattr(via, 'IsBackdrilledOrPostMachined') and any(via.IsBackdrilledOrPostMachined(l) for l in cu_layers):
        raise UnsupportedBoard('backdrilled or post-machined vias are not represented')
    if via.HasSolderMask():
        raise UnsupportedBoard('vias with explicit solder-mask openings are not represented')
    if via.GetLocalSolderMaskMargin() is not None:
        raise UnsupportedBoard('via solder-mask margins are not represented')
    top, bot = via.TopLayer(), via.BottomLayer()
    if top not in cu_layers or bot not in cu_layers:
        raise UnsupportedBoard('via references a disabled copper layer')
    i0, i1 = cu_layers.index(top), cu_layers.index(bot)
    lo, hi = min(i0, i1), max(i0, i1)
    span = cu_layers[lo:hi + 1]
    if (pcbnew.F_Cu in span and not via.IsTented(pcbnew.F_Mask)) or (
        pcbnew.B_Cu in span and not via.IsTented(pcbnew.B_Mask)
    ):
        raise UnsupportedBoard('untented vias are not represented')
    widths = {int(via.GetWidth(l)) for l in span}
    if len(widths) != 1:
        raise UnsupportedBoard('non-uniform per-layer via widths are not represented')
    diam = next(iter(widths))
    drill = int(via.GetDrillValue())
    if diam <= 0 or drill <= 0 or diam < drill:
        raise ValueError('via diameter and drill must be positive with diameter >= drill')
    return {
        'id': item_id(via),
        'net': int(via.GetNetCode()),
        'at': point(via.GetPosition()),
        'diameter_nm': diam,
        'drill_nm': drill,
        'start_layer': pcbnew.LayerName(cu_layers[lo]),
        'end_layer': pcbnew.LayerName(cu_layers[hi]),
        'kind': kind,
        'locked': bool(via.IsLocked()),
    }


def _extract_npth_mask_apertures(pad, settings):
    layer_set = pad.GetLayerSet()
    mask_layers = [layer for layer in (pcbnew.F_Mask, pcbnew.B_Mask) if layer_set.Contains(layer)]
    if not mask_layers:
        return []
    size = point(pad.GetSize())
    drill = point(pad.GetDrillSize())
    if (
        size == drill
        and all(pad.GetSolderMaskExpansion(layer) <= 0 for layer in mask_layers)
        and settings.m_SolderMaskToCopperClearance == 0
    ):
        return []
    if point(pad.GetOffset()) != [0, 0] or pad.GetOrientationDegrees() % 90 != 0:
        raise UnsupportedBoard('NPTH solder-mask apertures with offset or non-orthogonal rotation are not represented')
    kind = pad.GetShape()
    if kind not in (pcbnew.PAD_SHAPE_CIRCLE, pcbnew.PAD_SHAPE_RECT, pcbnew.PAD_SHAPE_OVAL):
        raise UnsupportedBoard('NPTH solder-mask apertures with non-trivial shape are not represented')
    if kind == pcbnew.PAD_SHAPE_CIRCLE and (size[0] != size[1] or size[0] % 2 != 0):
        raise UnsupportedBoard('NPTH solder-mask apertures with non-trivial shape are not represented')
    if kind in (pcbnew.PAD_SHAPE_RECT, pcbnew.PAD_SHAPE_OVAL) and any(d % 2 for d in size):
        raise UnsupportedBoard('NPTH solder-mask apertures with non-trivial shape are not represented')
    base_uuid = uuid.UUID(item_id(pad))
    cx, cy = point(pad.GetPosition())
    out = []
    for ml in mask_layers:
        lname = 'F.Mask' if ml == pcbnew.F_Mask else 'B.Mask'
        if kind == pcbnew.PAD_SHAPE_CIRCLE:
            shape_obj = {'kind': 'circle', 'center': [cx, cy], 'radius_nm': size[0] // 2, 'width_nm': 0, 'filled': True}
        elif kind == pcbnew.PAD_SHAPE_OVAL:
            sx, sy = size if pad.GetOrientationDegrees() % 180 == 0 else reversed(size)
            width = min(sx, sy)
            dx, dy = (sx - width) // 2, (sy - width) // 2
            if dx == dy == 0:
                shape_obj = {'kind': 'circle', 'center': [cx, cy], 'radius_nm': width // 2, 'width_nm': 0, 'filled': True}
            else:
                shape_obj = {'kind': 'segment', 'start': [cx - dx, cy - dy], 'end': [cx + dx, cy + dy], 'width_nm': width}
        else:
            hx, hy = (size[0] // 2, size[1] // 2) if pad.GetOrientationDegrees() % 180 == 0 else (size[1] // 2, size[0] // 2)
            shape_obj = {
                'kind': 'polygon',
                'outer': [[cx - hx, cy - hy], [cx + hx, cy - hy], [cx + hx, cy + hy], [cx - hx, cy + hy]],
                'width_nm': 0,
                'filled': True,
            }
        exp_nm = max(0, int(pad.GetSolderMaskExpansion(ml)))
        aperture = {'id': str(uuid.uuid5(base_uuid, lname)), 'layer': lname, 'shape': shape_obj}
        if exp_nm > 0:
            aperture['expansion_nm'] = exp_nm
        out.append(aperture)
    return out


def _board_title_value(board, text):
    fields = board.GetTitleBlock()
    readers = {
        '${TITLE}': fields.GetTitle,
        '${REVISION}': fields.GetRevision,
        '${ISSUE_DATE}': fields.GetDate,
        '${COMPANY}': fields.GetCompany,
    }
    if text in readers:
        return readers[text]()
    if match := re.fullmatch(r'\$\{COMMENT([1-9])\}', text):
        return fields.GetComment(int(match[1]) - 1)
    return None


def _check_text_context(item, has_variants):
    if not isinstance(item, pcbnew.EDA_TEXT) or not item.HasTextVars():
        return
    layer = item.GetLayer()
    if not pcbnew.IsCopperLayer(layer) and layer not in (pcbnew.F_Mask, pcbnew.B_Mask):
        # Matching basenames preserve PROJECTNAME and FILENAME. Detect absolute
        # FILEPATH dependencies (also through fields or project variables) with
        # KiCad's own renderer, keeping the admitted project attached throughout.
        board = item.GetBoard()
        filename = board.GetFileName()
        native_text = item.GetShownText(False)
        alternate = Path(filename).parent / 'alternate' / Path(filename).name
        board.SetFileName(str(alternate))
        try:
            if item.GetShownText(False) != native_text:
                raise UnsupportedBoard(
                    f'text {item_id(item)} on {pcbnew.LayerName(layer)} depends on the absolute PCB path')
        finally:
            board.SetFileName(filename)
        return
    # These complete substitutions read a literal property of the same board.
    # Other expressions can resolve through the project, including recursively.
    text = item.GetText()
    footprint = item.GetParentFootprint()
    value = None
    if type(item) is pcbnew.PCB_TEXT:
        if text == '${LAYER}':
            value = item.GetLayerName()
        elif footprint is None and not has_variants:
            value = _board_title_value(item.GetBoard(), text)
            if value is not None and (value == 'CURRENT_DATE' or '@{' in value):
                value = None
        elif footprint is not None and not has_variants:
            if text == '${REFERENCE}':
                value = footprint.GetReference()
            elif text == '${VALUE}':
                value = footprint.GetValue()
    if value is not None and '${' not in value and item.GetShownText(False) == value:
        return
    # Export, private DRC and the published PCB can have different project paths.
    variable = _text_variable_excerpt(text, max(0, text.find('${')))
    raise UnsupportedBoard(
        f'text {item_id(item)} on {pcbnew.LayerName(layer)} uses unsupported KiCad text variable '
        f'{variable!r} whose shape can depend on the project or filename')


def load_supported(path: Path, *, project_path: Path | None = None):
    board, flattened = _load_native_geometry(path, project_path=project_path)
    if flattened:
        raise UnsupportedBoard('KiCad flattened a copper arc during load')
    return board


def _load_native_geometry(path, *, project_path=None):
    resolve_sidecars(path, project_path=project_path)
    chamfers = []
    source = read_bounded(path)
    copper_arcs = validate_native_pad_scalars(source, chamfers=chamfers)
    declared_ties = _source_tie_groups(source)
    del source
    board = pcbnew.LoadBoard(str(path))
    if board is None:
        raise ValueError(f'KiCad could not load {path}')
    if chamfers:
        actual = [(item_id(p), p.GetChamferPositions(), p.GetChamferRectRatio())
                  for p in board.GetPads() if p.GetShape() == pcbnew.PAD_SHAPE_CHAMFERED_RECT]
        if len({r[0] for r in chamfers}) != len(chamfers) or sorted(actual) != sorted(chamfers):
            raise UnsupportedBoard('chamfered pad identity, ratio or corners changed during load')
    cu_layers, _ = _cu_stack(board)
    cu_set = set(cu_layers)
    has_variants = len(board.GetVariantNamesForUI()) > 1  # includes the default variant
    for zone in board.Zones():
        _validate_zone(zone, cu_set)
    if any(drawing.GetLayer() == pcbnew.Margin for drawing in board.GetDrawings()):
        raise UnsupportedBoard('board Margin geometry is not represented')
    settings = board.GetDesignSettings()
    if any(value < 0 for value in (
            settings.m_SolderMaskExpansion, settings.m_SolderMaskMinWidth,
            settings.m_SolderMaskToCopperClearance)):
        raise UnsupportedBoard('negative solder-mask rules are not represented')
    if len(cu_layers) >= 2 and (not settings.m_TentViasFront or not settings.m_TentViasBack):
        raise UnsupportedBoard('untented vias are not represented')
    for drawing in board.GetDrawings():
        _check_text_context(drawing, has_variants)
        layer = drawing.GetLayer()
        if layer in cu_set:
            _check_graphic_drawing(drawing, context_label='board copper', layer=layer)
        elif pcbnew.IsCopperLayer(layer):
            raise UnsupportedBoard('board copper on disabled layer is not represented')
        elif layer in (pcbnew.F_Mask, pcbnew.B_Mask):
            _check_graphic_drawing(drawing, context_label='board solder-mask', layer=layer)
    for footprint in board.GetFootprints():
        for zone in footprint.Zones():
            if not zone.GetIsRuleArea():
                raise UnsupportedBoard('footprint copper zones are not represented')
            _validate_zone(zone, cu_set)
        if footprint.IsNetTie():
            _check_declared_tie(footprint, declared_ties)
        for field in footprint.GetFields():
            if field.IsVisible():
                _check_text_context(field, has_variants)
            field_layer = field.GetLayer()
            if pcbnew.IsCopperLayer(field_layer):
                raise UnsupportedBoard('footprint copper fields are not represented')
            if (
                field_layer in (pcbnew.F_Mask, pcbnew.B_Mask)
                and field.IsVisible()
                and not footprint.AllowSolderMaskBridges()
            ):
                raise UnsupportedBoard('footprint solder-mask fields are not represented')
        for drawing in footprint.GraphicalItems():
            _check_text_context(drawing, has_variants)
            layer = drawing.GetLayer()
            if layer == pcbnew.Margin:
                raise UnsupportedBoard('footprint Margin geometry is not represented')
            if layer in cu_set:
                _check_graphic_drawing(drawing, context_label='footprint copper', layer=layer)
            elif pcbnew.IsCopperLayer(layer):
                raise UnsupportedBoard('footprint copper on disabled layer is not represented')
            elif layer in (pcbnew.F_Mask, pcbnew.B_Mask):
                if not footprint.AllowSolderMaskBridges():
                    _check_graphic_drawing(drawing, context_label='footprint solder-mask', layer=layer)
        for pad in footprint.Pads():
            pad_shape(pad, cu_layers)
            if pad.GetAttribute() in (pcbnew.PAD_ATTRIB_PTH, pcbnew.PAD_ATTRIB_NPTH):
                _extract_drill_shape(pad, cu_layers)
            if pad.GetAttribute() == pcbnew.PAD_ATTRIB_NPTH and not footprint.AllowSolderMaskBridges():
                _extract_npth_mask_apertures(pad, settings)
    for track in board.GetTracks():
        if type(track) is pcbnew.PCB_TRACK and track.GetLayer() in cu_set:
            continue
        if type(track) is pcbnew.PCB_ARC and track.GetLayer() in cu_set:
            _check_arc_points(point(track.GetStart()), point(track.GetMid()), point(track.GetEnd()),
                              context_label='copper arc')
            continue
        if type(track) is pcbnew.PCB_VIA:
            _extract_via(track, cu_layers)
            continue
        raise UnsupportedBoard('track or via references unsupported type or disabled layer')
    _board_bounds_and_outline(board)
    if declared_ties:
        raise UnsupportedBoard('declared net tie lost during native load')
    return board, _flattened_copper_arcs(board, copper_arcs)


def _flattened_copper_arcs(board, copper_arcs):
    # Some KiCad versions reduce a near-full arc to its short chord. Preserve
    # the source geometry for the engine, but never apply a plan to that chord.
    if not copper_arcs:
        return {}
    tracks = {item_id(t): t for t in board.GetTracks()}
    flattened = {}
    anonymous = Counter()
    for ident, arc in copper_arcs:
        if ident is None:
            anonymous[tuple(arc[0]), tuple(arc[2])] += 1
            continue
        t = tracks.pop(ident, None)
        if type(t) is pcbnew.PCB_ARC:
            continue
        if (type(t) is not pcbnew.PCB_TRACK or point(t.GetStart()) != arc[0]
                or point(t.GetEnd()) != arc[2]):
            raise UnsupportedBoard('KiCad changed a copper arc during load')
        flattened[ident] = arc
    if anonymous:
        loaded = Counter((tuple(point(t.GetStart())), tuple(point(t.GetEnd())))
                         for t in tracks.values() if type(t) is pcbnew.PCB_ARC)
        if anonymous - loaded:
            raise UnsupportedBoard('KiCad flattened an unidentified copper arc during load')
    return flattened


def _try_rectangular_bounds(board):
    for fp in board.GetFootprints():
        if any(d.GetLayer() == pcbnew.Edge_Cuts for d in fp.GraphicalItems()):
            return None
    edges = []
    for drawing in board.GetDrawings():
        if drawing.GetLayer() == pcbnew.Edge_Cuts:
            if not isinstance(drawing, pcbnew.PCB_SHAPE) or drawing.GetShape() != pcbnew.SHAPE_T_SEGMENT:
                return None
            a, b = tuple(point(drawing.GetStart())), tuple(point(drawing.GetEnd()))
            edges.append(frozenset((a, b)))
    if len(edges) != 4:
        return None
    vertices = set().union(*edges)
    if len(vertices) != 4:
        return None
    xs, ys = sorted({p[0] for p in vertices}), sorted({p[1] for p in vertices})
    if len(xs) != 2 or len(ys) != 2:
        return None
    corners = [(xs[0], ys[0]), (xs[1], ys[0]), (xs[1], ys[1]), (xs[0], ys[1])]
    expected = {frozenset((corners[i], corners[(i + 1) % 4])) for i in range(4)}
    if set(edges) != expected:
        return None
    return {'min': list(corners[0]), 'max': list(corners[2])}


def rectangular_bounds(board):
    bounds = _try_rectangular_bounds(board)
    if bounds is not None:
        return bounds
    raise UnsupportedBoard('the board outline must be a single axis-aligned rectangle')


def _edge_curves(board):
    # KiCad simplifies the containment polygons. Preserve the original
    # centerlines for clearance, ignoring the drawing's stroke width.
    arcs, circles = [], []
    footprint_graphics = (d for fp in board.GetFootprints() for d in fp.GraphicalItems())
    for drawing in chain(board.GetDrawings(), footprint_graphics):
        if drawing.GetLayer() != pcbnew.Edge_Cuts or not isinstance(drawing, pcbnew.PCB_SHAPE):
            continue
        if drawing.GetShape() == pcbnew.SHAPE_T_ARC:
            start, end = sorted((point(drawing.GetStart()), point(drawing.GetEnd())))
            mid = point(drawing.GetArcMid())
            _check_arc_points(start, mid, end, context_label='Edge.Cuts arc')
            arcs.append((start, mid, end))
        elif drawing.GetShape() == pcbnew.SHAPE_T_CIRCLE:
            radius = int(drawing.GetRadius())
            if radius <= 0:
                raise UnsupportedBoard('degenerate Edge.Cuts circle is not represented')
            circles.append((point(drawing.GetCenter()), radius))
    # Match OutlineCurve ordering regardless of drawing order and arc direction.
    return [
        {'kind': 'arc', 'start': start, 'mid': mid, 'end': end}
        for start, mid, end in sorted(arcs)
    ] + [
        {'kind': 'circle', 'center': center, 'radius_nm': radius}
        for center, radius in sorted(circles)
    ]


def _board_bounds_and_outline(board):
    rect = _try_rectangular_bounds(board)
    if rect is not None:
        return rect, None
    outlines = pcbnew.SHAPE_POLY_SET()
    if not board.GetBoardPolygonOutlines(outlines, False) or outlines.OutlineCount() == 0:
        raise UnsupportedBoard('board outline is missing, open, or invalid')
    polygons = []
    min_x = min_y = 10**12
    max_x = max_y = -10**12
    for i in range(outlines.OutlineCount()):
        outer = _extract_poly_ring(outlines.Outline(i))
        if len(outer) < 3 or _is_collinear_ring(outer):
            raise UnsupportedBoard('board outline polygon is degenerate')
        for x, y in outer:
            min_x, max_x = min(min_x, x), max(max_x, x)
            min_y, max_y = min(min_y, y), max(max_y, y)
        holes = []
        for h in range(outlines.HoleCount(i)):
            hole = _extract_poly_ring(outlines.Hole(i, h))
            if len(hole) < 3 or _is_collinear_ring(hole):
                raise UnsupportedBoard('board outline hole polygon is degenerate')
            holes.append(hole)
        poly_obj = {'outer': outer}
        if holes:
            poly_obj['holes'] = holes
        polygons.append(poly_obj)
    outline = {'polygons': polygons}
    if curves := _edge_curves(board):
        outline['curves'] = curves
    return {'min': [min_x, min_y], 'max': [max_x, max_y]}, outline


def export_board(path: Path, rules: dict | None = None, max_expansions: int = 100000,
                 limits: dict | None = None, *, original_source: Path | None = None,
                 project_path: Path | None = None, footprint_publication=None):
    if original_source is not None:
        resolve_sidecars(original_source)
    library_project = footprint_publication[0] if footprint_publication else None
    with source_snapshot(path, project_path=project_path, library_project=library_project,
                         footprint_publication=footprint_publication) as snapshot:
        return export_snapshot(snapshot, rules, max_expansions, limits)


def _unescape_sexpr_str(s: str) -> str:
    if '\\' not in s:
        return s
    out: list[str] = []
    i = 0
    n = len(s)
    escapes = {'n': '\n', 'r': '\r', 't': '\t', '\\': '\\', '"': '"'}
    while i < n:
        ch = s[i]
        if ch == '\\' and i + 1 < n:
            nxt = s[i + 1]
            if nxt in escapes:
                out.append(escapes[nxt])
                i += 2
                continue
        out.append(ch)
        i += 1
    return ''.join(out)


def _sexpr_root(text: str, *, through_child: str | None = None):
    tokens = re.finditer(r'\(|\)|"(?:\\.|[^"\\])*"|[^\s()"]+', text)
    stack: list[list] = []
    root = None
    for m in tokens:
        tok = m.group()
        if tok == '(':
            stack.append([])
        elif tok == ')':
            if not stack:
                break
            node = stack.pop()
            if stack:
                stack[-1].append(node)
                if through_child is not None and len(stack) == 1 and node and node[0] == through_child:
                    return stack[0]
            else:
                root = node
                break
        else:
            if tok.startswith('"') and tok.endswith('"') and len(tok) >= 2:
                tok = _unescape_sexpr_str(tok[1:-1])
            if stack:
                stack[-1].append(tok)
    return root


def _dielectric_stackup_layer(name: str, fields: list) -> dict:
    """Read each sheet separately, then return one physical dielectric layer."""
    def one(nodes, key):
        values = [v[1:] for v in nodes if isinstance(v, list) and v and v[0] == key]
        if len(values) != 1:
            return None
        args = values[0]
        if len(args) == 1 or (key == 'thickness' and len(args) == 2 and args[1] == 'locked'):
            return args[0] if isinstance(args[0], str) else None
        return None

    def number(nodes, key):
        value = one(nodes, key)
        if value is None or '_' in value:
            return None
        try:
            parsed = float(value)
        except ValueError:
            return None
        return parsed if math.isfinite(parsed) else None

    kind = (one(fields, 'type') or '').lower()
    if kind not in ('prepreg', 'core'):
        raise UnsupportedBoard('multiple stackup sheets require a core or prepreg layer')

    height = 0
    names = []
    rated = []
    complete = True
    start = 0
    for i in range(len(fields) + 1):
        if i != len(fields) and fields[i] != 'addsublayer':
            continue
        sheet = fields[start:i]
        start = i + 1
        # The native reader rounds the thickness of each sheet separately.
        nm = (number(sheet, 'thickness') or 0) * 1_000_000
        if not math.isfinite(nm) or nm < 0.5:
            raise UnsupportedBoard('each dielectric sheet requires one positive thickness')
        t = math.floor(nm) + int(nm - math.floor(nm) >= 0.5)
        height += t
        if height > 2 * ENGINE_MAX_NM:
            raise UnsupportedBoard('combined dielectric sheet thickness exceeds the engine limit')
        material = one(sheet, 'material')
        if material:
            names.append(material)
        er = number(sheet, 'epsilon_r')
        if er is None or er < 1:
            complete = False
        elif er > 1:
            rated.append((t, er))

    entry = {'name': name, 'kind': kind, 'thickness_nm': height}
    if names:
        entry['material'] = names[0] if len(set(names)) == 1 else ' + '.join(names)
    if complete:
        # Same series model as the Rust exporter. KiCad writes 1.0 for an
        # unrated additional sheet. Missing properties remain unknown.
        er = rated[0][1] if rated else 1.0
        if any(value != er for _, value in rated):
            scale = 0.0
            for thickness, value in rated:
                scale += thickness / value
            er = sum(t for t, _ in rated) / scale
        if math.isfinite(er):
            entry['epsilon_r'] = er
    return entry


def _parse_pcb_stackup(body: bytes) -> list[dict]:
    """Extract (setup (stackup (layer ...))) entries from a .kicad_pcb S-expression."""
    # Export already validated the source and loaded it in KiCad. Stop at the
    # first top-level setup, before the (potentially huge) pad and fill trees.
    root = _sexpr_root(body.decode('utf-8'), through_child='setup')
    if not isinstance(root, list):
        return []
    setup = next((c for c in root if isinstance(c, list) and c and c[0] == 'setup'), None)
    if setup is None:
        return []
    stackup_node = next((c for c in setup if isinstance(c, list) and c and c[0] == 'stackup'), None)
    if stackup_node is None:
        return []
    out = []
    for child in stackup_node[1:]:
        if not isinstance(child, list) or len(child) < 2 or child[0] != 'layer':
            continue
        name = str(child[1])
        if 'addsublayer' in child[2:]:
            out.append(_dielectric_stackup_layer(name, child[2:]))
            continue
        kind = 'other'
        thickness_nm = 0
        epsilon_r = None
        material = None
        for sub in child[2:]:
            if not isinstance(sub, list) or len(sub) < 2:
                continue
            key, val = sub[0], sub[1]
            if key == 'type':
                t_low = str(val).lower()
                if t_low == 'copper':
                    kind = 'copper'
                elif t_low == 'core':
                    kind = 'core'
                elif t_low == 'prepreg':
                    kind = 'prepreg'
                elif 'mask' in t_low:
                    kind = 'solder_mask'
                else:
                    kind = 'other'
            elif key == 'thickness':
                try:
                    t_mm = float(val)
                    if math.isfinite(t_mm) and t_mm >= 0:
                        thickness_nm = int(round(t_mm * 1_000_000.0))
                except (TypeError, ValueError):
                    pass
            elif key == 'epsilon_r':
                try:
                    er = float(val)
                    if math.isfinite(er) and er > 0:
                        epsilon_r = er
                except (TypeError, ValueError):
                    pass
            elif key == 'material':
                material = str(val)
        entry = {'name': name, 'kind': kind, 'thickness_nm': thickness_nm}
        if epsilon_r is not None:
            entry['epsilon_r'] = epsilon_r
        if material is not None:
            entry['material'] = material
        out.append(entry)
    return out


def _visit_exported_shape_coords(shape: dict, fn_1x, fn_2x) -> None:
    kind = shape.get('kind')
    if kind == 'union':
        for child in shape['shapes']:
            _visit_exported_shape_coords(child, fn_1x, fn_2x)
    elif kind == 'box_exact':
        fn_2x(shape['center_2x'])
    elif kind == 'capsule':
        fn_1x(shape['start_nm'])
        fn_1x(shape['end_nm'])
    elif kind == 'convex_polygon':
        for pt in shape['vertices']:
            fn_1x(pt)


def _visit_exported_poly_coords(poly: dict, fn_1x) -> None:
    for pt in poly['outer']:
        fn_1x(pt)
    for hole in poly.get('holes', ()):
        for pt in hole:
            fn_1x(pt)


def _visit_exported_graphic_coords(shape: dict, fn_1x) -> None:
    kind = shape.get('kind')
    if kind == 'segment':
        fn_1x(shape['start'])
        fn_1x(shape['end'])
    elif kind == 'arc':
        fn_1x(shape['start'])
        fn_1x(shape['mid'])
        fn_1x(shape['end'])
    elif kind == 'circle':
        fn_1x(shape['center'])
    elif kind == 'polygon':
        _visit_exported_poly_coords(shape, fn_1x)


def _visit_exported_coords(result: dict, fn_1x, fn_2x) -> None:
    bounds = result['bounds']
    fn_1x(bounds['min'])
    fn_1x(bounds['max'])
    if 'board_outline' in result:
        for poly in result['board_outline']['polygons']:
            _visit_exported_poly_coords(poly, fn_1x)
        for curve in result['board_outline'].get('curves', ()):
            _visit_exported_graphic_coords(curve, fn_1x)
    for hole in result.get('holes', ()):
        fn_1x(hole['at'])
        _visit_exported_shape_coords(hole['shape'], fn_1x, fn_2x)
    for pad in result.get('pads', ()):
        fn_1x(pad['at'])
        _visit_exported_shape_coords(pad['shape'], fn_1x, fn_2x)
        if 'drill' in pad:
            _visit_exported_shape_coords(pad['drill'], fn_1x, fn_2x)
    for track in result.get('tracks', ()):
        fn_1x(track['start'])
        fn_1x(track['end'])
    for via in result.get('vias', ()):
        fn_1x(via['at'])
    for ra in result.get('rule_areas', ()):
        _visit_exported_poly_coords(ra, fn_1x)
        for ep in ra.get('extra_polygons', ()):
            _visit_exported_poly_coords(ep, fn_1x)
    for z in result.get('zones', ()):
        _visit_exported_poly_coords(z, fn_1x)
        for ep in z.get('extra_polygons', ()):
            _visit_exported_poly_coords(ep, fn_1x)
        for lf in z.get('layer_fills', ()):
            for fp in lf['polygons']:
                _visit_exported_poly_coords(fp, fn_1x)
    for g in result.get('graphics', ()):
        _visit_exported_graphic_coords(g['shape'], fn_1x)
    for ma in result.get('mask_apertures', ()):
        _visit_exported_graphic_coords(ma['shape'], fn_1x)


def _center_exported_coordinates_if_needed(result: dict) -> None:
    min_2x = [None, None]
    max_2x = [None, None]

    def accum_1x(pt):
        for k in (0, 1):
            v2 = 2 * pt[k]
            min_2x[k] = v2 if min_2x[k] is None else min(min_2x[k], v2)
            max_2x[k] = v2 if max_2x[k] is None else max(max_2x[k], v2)

    def accum_2x(pt2):
        for k in (0, 1):
            v2 = pt2[k]
            min_2x[k] = v2 if min_2x[k] is None else min(min_2x[k], v2)
            max_2x[k] = v2 if max_2x[k] is None else max(max_2x[k], v2)

    _visit_exported_coords(result, accum_1x, accum_2x)
    limit_2x = 2 * ENGINE_MAX_NM
    shift = [0, 0]
    for k in (0, 1):
        lo, hi = min_2x[k], max_2x[k]
        if lo is None or hi is None:
            continue
        if lo >= -limit_2x and hi <= limit_2x:
            shift[k] = 0
        else:
            s_lo = (-limit_2x - lo + 1) // 2
            s_hi = (limit_2x - hi) // 2
            if s_lo > s_hi:
                raise UnsupportedBoard(
                    f'board coordinates span more than {2 * ENGINE_MAX_NM} nm on axis {k}'
                )
            shift[k] = (s_lo + s_hi) // 2
    if shift == [0, 0]:
        return

    def shift_1x(pt):
        pt[0] += shift[0]
        pt[1] += shift[1]

    def shift_2x(pt2):
        pt2[0] += 2 * shift[0]
        pt2[1] += 2 * shift[1]

    _visit_exported_coords(result, shift_1x, shift_2x)


def _zone_layer_fills(zone, cu_layers):
    layer_fills = []
    for lid in cu_layers:
        if not zone.GetLayerSet().Contains(lid) or not zone.HasFilledPolysForLayer(lid):
            continue
        fill = zone.GetFilledPolysList(lid)
        fpolys = []
        for idx in range(fill.OutlineCount()):
            outer = _extract_poly_ring(fill.Outline(idx))
            if len(outer) < 3 or _is_collinear_ring(outer):
                continue
            fholes = []
            for h in range(fill.HoleCount(idx)):
                hr = _extract_poly_ring(fill.Hole(idx, h))
                if len(hr) >= 3 and not _is_collinear_ring(hr):
                    fholes.append(hr)
            fpoly = {'outer': outer}
            if fholes:
                fpoly['holes'] = fholes
            fpolys.append(fpoly)
        if fpolys:
            layer_fills.append({'layer': pcbnew.LayerName(lid), 'polygons': fpolys})
    return layer_fills


def _source_tie_groups(body):
    """Retain explicit membership before native loading can discard malformed data."""
    if b'net_tie' not in body:
        return {}
    groups = {}

    def children(node, key):
        return [x[1:] for x in node if isinstance(x, list) and x[:1] == [key]]

    for fp in _sexpr_root(body.decode('utf-8')) or ():
        if not isinstance(fp, list) or fp[:1] not in (['footprint'], ['module']):
            continue
        decl = children(fp, 'net_tie_pad_groups')
        if not decl and not any('net_tie' in a for a in children(fp, 'attr')):
            continue
        if (len(decl) != 1 or len(decl[0]) != 1 or not isinstance(decl[0][0], str)
                or children(fp, 'jumper_pad_groups') or len(children(fp, 'pad')) != 2):
            raise UnsupportedBoard('net tie requires one pair of pads without jumpers')
        numbers = sorted(n.strip(' \t') for n in decl[0][0].split(','))
        if (len(numbers) != 2 or numbers[0] == numbers[1] or any(
                not s or not s.isascii() or not s.isprintable() or '\\' in s or ' ' in s
                for s in numbers)):
            raise UnsupportedBoard('net tie requires two distinct unescaped pad numbers')
        uid = children(fp, 'uuid')
        if (children(fp, 'tstamp') or len(uid) != 1 or len(uid[0]) != 1
                or not isinstance(uid[0][0], str)
                or uid[0][0] in groups):
            raise UnsupportedBoard('net tie requires a stable footprint ID')
        groups[uid[0][0]] = numbers
    return groups


def _footprint_net_tie(fp):
    """Export the two members without ever joining their named nets."""
    pads = sorted(fp.Pads(), key=item_id)
    ids = [item_id(p) for p in pads]
    graphics = [g for g in fp.GraphicalItems() if pcbnew.IsCopperLayer(g.GetLayer())]
    if (not fp.GetReference().strip() or len(graphics) != 1 or len(pads) != 2
            or fp.GetDuplicatePadNumbersAreJumpers() or pads[0].GetNumber() == pads[1].GetNumber()
            or pads[0].GetNetname() == pads[1].GetNetname()
            or any(not p.GetNumber() or not p.GetNetname() or p.GetNetCode() <= 0
                   or p.GetAttribute() != pcbnew.PAD_ATTRIB_SMD
                   or sorted(item_id(q) for q in fp.GetNetTiePads(p)) != ids for p in pads)):
        raise UnsupportedBoard('net tie needs two separate named surface pads and one bridge')
    g, = graphics
    layer = g.GetLayer()
    if (layer not in (pcbnew.F_Cu, pcbnew.B_Cu)
            or any(list(p.GetLayerSet().CuStack()) != [layer] for p in pads)
            or not isinstance(g, pcbnew.PCB_SHAPE) or g.GetShape() != pcbnew.SHAPE_T_POLY
            or g.GetWidth() != 0 or not g.IsSolidFill() or g.GetNetCode() > 0):
        raise UnsupportedBoard('net tie requires one unassigned, filled polygon on the member layer')
    raw = g.GetPolyShape()
    rings = _extract_graphic_poly_rings(g, context_label='net tie')
    if (raw.OutlineCount() != 1 or raw.HoleCount(0) or raw.Outline(0).PointCount() != 4
            or len(rings) != 1 or rings[0][1] or len(rings[0][0]) != 4):
        raise UnsupportedBoard('net tie bridge must be a quadrilateral without holes')
    pts = rings[0][0]

    def side(i, pt):
        a, b = pts[i], pts[(i+1) % 4]
        return (b[0]-a[0]) * (pt[1]-a[1]) - (b[1]-a[1]) * (pt[0]-a[0])

    turns = [side(i, pts[(i+2) % 4]) for i in range(4)]
    if not (min(turns) > 0 or max(turns) < 0):
        raise UnsupportedBoard('net tie bridge must be strictly convex')

    # KiCad accepts missing foil when checking opens. Require a physical
    # witness in the pad at each end independently of that report.
    def witness(pad, i):
        a, b = pts[i], pts[(i+1) % 4]
        (x1, x2), (y1, y2) = [((v+w)//2, (v+w+1)//2) for v, w in zip(a, b)]
        for x in (x1, x2):
            for y in (y1, y2):
                if (all(side(k, (x, y)) * turns[0] >= 0 for k in range(4))
                        and all(pad.HitTest(pcbnew.VECTOR2I(x+dx, y+dy), 0)
                                for dx in (-1, 0, 1) for dy in (-1, 0, 1))):
                    return True
        return False

    ends = [[i for i in range(4) if witness(pad, i)] for pad in pads]
    if any(len(x) != 1 for x in ends) or abs(ends[0][0]-ends[1][0]) != 2:
        raise UnsupportedBoard('net tie bridge must overlap both pads at opposite ends')
    return {'footprint_id': item_id(fp), 'pad_ids': ids, 'graphic_id': item_id(g)}


def _check_declared_tie(fp, declared):
    if declared.pop(item_id(fp), None) != sorted(p.GetNumber() for p in fp.Pads()):
        raise UnsupportedBoard('net tie members changed during native load')
    return _footprint_net_tie(fp)


def _verify_fixed_net_ties(board, request, shift, *, saved_path=None):
    """Recheck the exact physical pads and foil before writing or accepting a board."""
    msg = 'fixed net tie group, member or bridge differs from request'
    components = [c for c in request.get('components', ()) if c.get('net_tie') is not None]
    footprints = [f for f in board.GetFootprints() if f.IsNetTie()]
    if not footprints and not components:
        return
    groups = {c['ref_des']: c['net_tie'] for c in components}
    if len(groups) != len(components) or len(footprints) != len(components):
        raise NativeValidationError(msg)
    by_pad = {p['id']: p for p in request['pads']}
    by_graphic = {g['id']: g for g in request.get('graphics', ())}
    names = _request_net_names(request)

    def move(pt, scale=1):
        for k in (0, 1):
            pt[k] += shift[k] * scale

    try:
        declared = _source_tie_groups(read_bounded(saved_path)) if saved_path else {}
        for f in footprints:
            ref = f.GetReference()
            tie = _check_declared_tie(f, declared) if saved_path else _footprint_net_tie(f)
            if groups.pop(ref, None) != tie:
                raise NativeValidationError(msg)
            for pad in f.Pads():
                p = by_pad.get(item_id(pad))
                at = point(pad.GetPosition())
                move(at)
                shape = pad_shape(pad)
                _visit_exported_shape_coords(shape, move, lambda q: move(q, 2))
                if (not p or p.get('drill') is not None or p.get('footprint_ref') != ref
                        or p.get('pad_number') != pad.GetNumber()
                        or names.get(p['net']) != pad.GetNetname()
                        or (p.get('layers') or [request['layer']]) !=
                           [pcbnew.LayerName(z) for z in pad.GetLayerSet().CuStack()]
                        or p['at'] != at or p['shape'] != shape):
                    raise NativeValidationError(msg)
            g, = [x for x in f.GraphicalItems() if pcbnew.IsCopperLayer(x.GetLayer())]
            (uid, shape), = _extract_graphic_shapes(g, base_id=item_id(g), context_label='net tie')
            _visit_exported_graphic_coords(shape, move)
            if by_graphic.get(uid) != {'id': uid, 'net': 0, 'layer': pcbnew.LayerName(g.GetLayer()),
                                       'shape': shape}:
                raise NativeValidationError(msg)
        if declared or groups:
            raise NativeValidationError(msg)
    except UnsupportedBoard as exc:
        raise NativeValidationError(f'{msg}. {exc}') from exc


def _footprint_jumpers(footprint, pads, formatter):
    """Return the declared same-net pad ID sets connected inside this footprint."""
    duplicate = footprint.GetDuplicatePadNumbersAreJumpers()
    custom = []
    if formatter is not None:
        # SWIG exposes JumperPadGroups() as an opaque C++ vector of sets.
        # Ask KiCad to serialize this footprint so pad ownership and legacy
        # UUID handling still follow the native loader.
        formatter.Format(footprint)
        root = _sexpr_root(formatter.GetStringOutput(True))
        custom = [group for node in root if isinstance(node, list)
                  and node[:1] == ['jumper_pad_groups'] for group in node[1:]]
    if not (duplicate or custom):
        return []
    by_number = defaultdict(list)
    for pad in pads:
        if pad['net']:
            by_number[pad.get('pad_number', '')].append(pad)
    # KiCad connects all pad instances named by each group, including
    # duplicate numbers inside a custom group when the duplicate flag is off.
    # Traverse only same-net edges, as in KiCad's per-net ratsnest.
    groups = []
    number_groups = chain(([name] for name in by_number) if duplicate else (), custom)
    for numbers in number_groups:
        by_net = defaultdict(list)
        for number in numbers:
            for pad in by_number.get(number, ()):
                by_net[pad['net']].append(pad['id'])
        groups.extend(sorted(members) for members in by_net.values() if len(members) > 1)
    return sorted(groups)


def export_snapshot(path: Path, rules: dict | None = None, max_expansions: int = 100000,
                    limits: dict | None = None):
    if limits is not None and not isinstance(limits, dict):
        raise ValueError('limits must be an object')
    board, flattened = _load_native_geometry(path)
    cu_layers, layer_names = _cu_stack(board)
    cu_set = set(cu_layers)
    settings = board.GetDesignSettings()
    minima = {'width_nm': settings.m_TrackMinWidth,
              'clearance_nm': settings.m_MinClearance,
              'edge_clearance_nm': settings.m_CopperEdgeClearance}
    if rules is not None:
        required_keys = {'width_nm', 'clearance_nm', 'grid_nm', 'edge_clearance_nm'}
        optional_rule_keys = {
            'hole_clearance_nm', 'same_net_hole_clearance_nm',
            'solder_mask_expansion_nm', 'solder_mask_min_width_nm',
            'solder_mask_to_copper_clearance_nm',
        }
        if not isinstance(rules, dict) or not required_keys.issubset(rules) or not set(rules).issubset(required_keys | optional_rule_keys):
            raise ValueError('all four explicit routing rules are required')
        if any(type(rules[k]) is not int or rules[k] <= 0 for k in required_keys):
            raise ValueError('routing rules must be positive integer nanometres')
        if any(type(rules[k]) is not int or rules[k] < 0 for k in set(rules) - required_keys):
            raise ValueError('optional routing rules must be nonnegative integer nanometres')
        for key, floor in minima.items():
            if rules[key] < floor:
                raise ValueError(f'{key}={rules[key]} is below native floor {floor}')
    if type(max_expansions) is not int or max_expansions <= 0:
        raise ValueError('max_expansions must be positive')
    bounds, board_outline = _board_bounds_and_outline(board)
    all_zones = _all_board_zones(board)
    has_copper_zones = any(not z.GetIsRuleArea() and not z.IsTeardropArea() for z in all_zones)
    pads = []
    pad_to_die_length_nm = {}
    pad_mask_expansions = {}
    holes = []
    components = []
    source_bytes = read_bounded(path)
    formatter = pcbnew.PCB_IO_KICAD_SEXPR() if b'jumper_pad_groups' in source_bytes else None
    for footprint in board.GetFootprints():
        start_pad = len(pads)
        fp_clr = footprint.GetLocalClearance()
        fp_zc = footprint.GetLocalZoneConnection()
        fp_ref = footprint.GetReference() or ''
        fp_pad_nums = []
        fp_net_ids = set()
        for pad in footprint.Pads():
            if pad.GetAttribute() == pcbnew.PAD_ATTRIB_NPTH:
                drill = _extract_drill_shape(pad, cu_layers)
                holes.append({'id': item_id(pad), 'net': 0,
                              'at': point(pad.GetPosition()), 'shape': drill})
                continue
            shape = pad_shape(pad, cu_layers)
            if shape is None:
                continue
            # KiCad resolves the pad override first, then its footprint, then the board.
            if pad.GetLocalSolderMaskMargin() is not None or footprint.GetLocalSolderMaskMargin() is not None:
                faces = [layer for layer in (pcbnew.F_Mask, pcbnew.B_Mask) if pad.GetLayerSet().Contains(layer)]
                if faces:
                    expansion = max(pad.GetSolderMaskExpansion(layer) for layer in faces)
                    pad_mask_expansions[item_id(pad)] = int(expansion)
            pad_layers = [pcbnew.LayerName(l) for l in pad.GetLayerSet().Seq() if l in cu_set]
            pad_net = int(pad.GetNetCode())
            entry = {'id': item_id(pad), 'net': pad_net,
                     'at': point(pad.GetPosition()), 'shape': shape}
            if pad_layers != ['F.Cu'] or len(layer_names) > 2:
                entry['layers'] = pad_layers
            pad_clr = pad.GetLocalClearance()
            # pcbnew resolves pre-9 zero values to inheritance at load.
            # A negative local value cannot reduce ordinary clearances.
            # Keep a positive parent floor and leave native diagnostics intact.
            eff_clr = pad_clr if pad_clr is not None and pad_clr >= 0 else fp_clr
            if eff_clr is not None and eff_clr > 0:
                entry['local_clearance_nm'] = int(eff_clr)
            if pad.GetAttribute() == pcbnew.PAD_ATTRIB_PTH:
                entry['drill'] = _extract_drill_shape(pad, cu_layers)
            if has_copper_zones:
                zc = pad.GetLocalZoneConnection()
                if zc == pcbnew.ZONE_CONNECTION_INHERITED:
                    zc = fp_zc
                if zc != pcbnew.ZONE_CONNECTION_INHERITED:
                    entry['zone_connection'] = _zone_connection_str(zc, allow_inherited=False)
                tg = pad.GetLocalThermalGapOverride()
                if tg is not None:
                    entry['thermal_gap_nm'] = int(tg)
                ts = pad.GetLocalThermalSpokeWidthOverride()
                if ts is not None:
                    entry['thermal_spoke_width_nm'] = int(ts)
                entry['thermal_spoke_angle_mdeg'] = int(round(pad.GetThermalSpokeAngleDegrees() * 1000.0))
                orient_mdeg = int(round(pad.GetOrientationDegrees() * 1000.0))
                if orient_mdeg != 0:
                    entry['orientation_mdeg'] = orient_mdeg
            pad_num = pad.GetNumber() or ''
            if fp_ref:
                entry['footprint_ref'] = fp_ref
            if pad_num:
                entry['pad_number'] = pad_num
                fp_pad_nums.append(pad_num)
            if fp_ref and pad_num:
                entry['fromto_id'] = f'{fp_ref}-{pad_num}'
            if pad_net != 0:
                fp_net_ids.add(pad_net)
            die_length = int(pad.GetPadToDieLength())
            if die_length:
                pad_to_die_length_nm[entry['id']] = die_length
            pads.append(entry)
        jumpers = _footprint_jumpers(footprint, pads[start_pad:], formatter)
        if fp_ref or jumpers:
            components.append({
                'ref_des': fp_ref,
                'dnp': bool(footprint.IsDNP()) if hasattr(footprint, 'IsDNP') else False,
                'exclude_from_bom': bool(footprint.IsExcludedFromBOM()) if hasattr(footprint, 'IsExcludedFromBOM') else False,
                'exclude_from_pos': bool(footprint.IsExcludedFromPosFiles()) if hasattr(footprint, 'IsExcludedFromPosFiles') else False,
                'pad_numbers': fp_pad_nums,
                'net_ids': sorted(fp_net_ids),
                **({'jumper_pad_groups': jumpers} if jumpers else {}),
                **({'net_tie': _footprint_net_tie(footprint)} if footprint.IsNetTie() else {}),
            })
    pads.sort(key=lambda item: (item['net'], item['at'], item['id']))
    holes.sort(key=lambda item: (item['at'], item['id']))
    components.sort(key=lambda item: (item['ref_des'], item['pad_numbers']))

    tracks = []
    vias = []
    graphics = []
    for track in board.GetTracks():
        source_arc = flattened.get(item_id(track)) if flattened else None
        if type(track) is pcbnew.PCB_TRACK and source_arc is None and track.GetLayer() in cu_set:
            lname = pcbnew.LayerName(track.GetLayer())
            item = {'id': item_id(track), 'net': int(track.GetNetCode()),
                    'start': point(track.GetStart()), 'end': point(track.GetEnd()),
                    'width_nm': int(track.GetWidth()), 'locked': bool(track.IsLocked())}
            if lname != 'F.Cu':
                item['layer'] = lname
            tracks.append(item)
        elif (type(track) is pcbnew.PCB_ARC or source_arc is not None) and track.GetLayer() in cu_set:
            layer_name = pcbnew.LayerName(track.GetLayer())
            start, mid, end = source_arc or (point(track.GetStart()), point(track.GetMid()), point(track.GetEnd()))
            _check_arc_points(start, mid, end, context_label='copper arc')
            graphics.append({
                'id': item_id(track),
                'net': int(track.GetNetCode()),
                'layer': layer_name,
                'shape': {
                    'kind': 'arc',
                    'start': start,
                    'mid': mid,
                    'end': end,
                    'width_nm': int(track.GetWidth()),
                },
            })
        elif type(track) is pcbnew.PCB_VIA:
            vias.append(_extract_via(track, cu_layers))
        else:
            raise UnsupportedBoard('track or via references unsupported type or disabled layer')
    tracks.sort(key=lambda item: (item.get('layer', 'F.Cu'), item['net'], item['start'], item['end'],
                                  item['width_nm'], item['locked'], item['id']))
    vias.sort(key=lambda item: (item['net'], item['at'], item['id']))

    if has_copper_zones:
        zone_vec = pcbnew.ZONES()
        for z in all_zones:
            zone_vec.append(z)
        pcbnew.ZONE_FILLER(board).Fill(zone_vec)

    rule_areas = []
    anonymous_area_counts = {}
    zones = []
    for zone in all_zones:
        zlayers = [pcbnew.LayerName(l) for l in cu_layers if zone.GetLayerSet().Contains(l)]
        if not zlayers:
            continue
        polys = _extract_zone_polygons(zone, label='rule area' if zone.GetIsRuleArea() else 'copper zone')
        if zone.GetIsRuleArea():
            ra = {
                'id': item_id(zone),
                'layers': zlayers,
                'outer': polys[0]['outer'],
                'no_tracks': bool(zone.GetDoNotAllowTracks()),
                'no_vias': bool(zone.GetDoNotAllowVias()),
            }
            zname = zone.GetZoneName()
            if zname:
                ra['name'] = zname
            if 'holes' in polys[0]:
                ra['holes'] = polys[0]['holes']
            if len(polys) > 1:
                ra['extra_polygons'] = polys[1:]
            if zone.GetDoNotAllowPads():
                ra['no_pads'] = True
            if zone.GetDoNotAllowFootprints():
                ra['no_footprints'] = True
            if zone.GetDoNotAllowZoneFills():
                ra['no_zone_fills'] = True
            if ra['id'] == '00000000-0000-0000-0000-000000000000':
                # Legacy boards allow multiple keepouts without a timestamp. They
                # are read-only constraints, so identify each exported shape without
                # assigning a new UUID to any item on the native board.
                shape = json.dumps(ra, sort_keys=True, separators=(',', ':'))
                occurrence = anonymous_area_counts.get(shape, 0)
                anonymous_area_counts[shape] = occurrence + 1
                ra['id'] = str(uuid.uuid5(uuid.NAMESPACE_URL, f'kicad-route/rule-area/{occurrence}/{shape}'))
            rule_areas.append(ra)
        else:
            layer_fills = _zone_layer_fills(zone, cu_layers)
            z_entry = {
                'id': item_id(zone),
                'net': int(zone.GetNetCode()),
                'layers': zlayers,
                'outer': polys[0]['outer'],
                'priority': int(zone.GetAssignedPriority()),
                'local_clearance_nm': max(0, int(zone.GetLocalClearance())),
                'min_thickness_nm': max(0, int(zone.GetMinThickness())),
                'connection': _zone_connection_str(zone.GetPadConnection(), allow_inherited=False),
                'thermal_gap_nm': max(0, int(zone.GetThermalReliefGap())),
                'thermal_spoke_width_nm': max(0, int(zone.GetThermalReliefSpokeWidth())),
                'island_removal': _island_removal_str(zone.GetIslandRemovalMode()),
                'island_area_min_nm2': max(0, int(zone.GetMinIslandArea())),
                'fill_mode': 'polygon',
                'filled': bool(zone.IsFilled()),
                'refillable': True,
                'locked': bool(zone.IsLocked()),
            }
            zname = zone.GetZoneName()
            if zname:
                z_entry['name'] = zname
            if 'holes' in polys[0]:
                z_entry['holes'] = polys[0]['holes']
            if len(polys) > 1:
                z_entry['extra_polygons'] = polys[1:]
            if layer_fills:
                z_entry['layer_fills'] = layer_fills
            zones.append(z_entry)
    rule_areas.sort(key=lambda item: item['id'])
    zones.sort(key=lambda item: (-item['priority'], item['net'], item['id']))

    mask_apertures = []
    for drawing in board.GetDrawings():
        layer = drawing.GetLayer()
        if layer in cu_set:
            layer_name = pcbnew.LayerName(layer)
            net = int(drawing.GetNetCode()) if hasattr(drawing, 'GetNetCode') else 0
            for item_uuid, shape_obj in _extract_graphic_shapes(drawing, base_id=item_id(drawing), layer=layer, context_label='board copper'):
                graphics.append({'id': item_uuid, 'net': max(0, net), 'layer': layer_name, 'shape': shape_obj})
        elif layer in (pcbnew.F_Mask, pcbnew.B_Mask):
            if isinstance(drawing, pcbnew.PCB_SHAPE) or type(drawing) is pcbnew.PCB_TEXT:
                layer_name = 'F.Mask' if layer == pcbnew.F_Mask else 'B.Mask'
                exp_nm = max(0, int(drawing.GetSolderMaskExpansion())) if isinstance(drawing, pcbnew.PCB_SHAPE) else 0
                base_id = item_id(drawing)
                extracted = _extract_graphic_shapes(drawing, base_id=base_id, layer=layer, context_label='board solder-mask')
                for item_uuid, shape_obj in extracted:
                    aperture = {'id': item_uuid, 'layer': layer_name, 'shape': shape_obj}
                    if len(extracted) > 1:
                        aperture['group_id'] = base_id
                    if exp_nm > 0:
                        aperture['expansion_nm'] = exp_nm
                    mask_apertures.append(aperture)
            else:
                _check_graphic_drawing(drawing, context_label='board solder-mask', layer=layer)

    for footprint in board.GetFootprints():
        fp_nets = {int(p.GetNetCode()) for p in footprint.Pads() if int(p.GetNetCode()) != 0}
        fp_mask_net = next(iter(fp_nets)) if len(fp_nets) == 1 else None
        if not footprint.AllowSolderMaskBridges():
            for pad in footprint.Pads():
                if pad.GetAttribute() == pcbnew.PAD_ATTRIB_NPTH:
                    mask_apertures.extend(_extract_npth_mask_apertures(pad, settings))
        for drawing in footprint.GraphicalItems():
            layer = drawing.GetLayer()
            if layer in cu_set:
                layer_name = pcbnew.LayerName(layer)
                net = int(drawing.GetNetCode()) if hasattr(drawing, 'GetNetCode') else 0
                for item_uuid, shape_obj in _extract_graphic_shapes(drawing, base_id=item_id(drawing), layer=layer, context_label='footprint copper'):
                    graphics.append({'id': item_uuid, 'net': max(0, net), 'layer': layer_name, 'shape': shape_obj})
            elif layer in (pcbnew.F_Mask, pcbnew.B_Mask):
                if not footprint.AllowSolderMaskBridges():
                    if isinstance(drawing, pcbnew.PCB_SHAPE) or type(drawing) is pcbnew.PCB_TEXT:
                        layer_name = 'F.Mask' if layer == pcbnew.F_Mask else 'B.Mask'
                        exp_nm = max(0, int(drawing.GetSolderMaskExpansion())) if isinstance(drawing, pcbnew.PCB_SHAPE) else 0
                        base_id = item_id(drawing)
                        extracted = _extract_graphic_shapes(drawing, base_id=base_id, layer=layer, context_label='footprint solder-mask')
                        for item_uuid, shape_obj in extracted:
                            aperture = {'id': item_uuid, 'layer': layer_name, 'shape': shape_obj}
                            if len(extracted) > 1:
                                aperture['group_id'] = base_id
                            if exp_nm > 0:
                                aperture['expansion_nm'] = exp_nm
                            if fp_mask_net is not None:
                                aperture['net'] = fp_mask_net
                            mask_apertures.append(aperture)
                    else:
                        _check_graphic_drawing(drawing, context_label='footprint solder-mask', layer=layer)

    graphics.sort(key=lambda item: (item['layer'], item['net'], item['id']))
    mask_apertures.sort(key=lambda item: (item['layer'], item['id']))

    nets = [{'id': int(code), 'name': net.GetNetname()}
            for code, net in board.GetNetsByNetcode().items()]
    nets.sort(key=lambda item: (item['id'], item['name']))
    stackup = _parse_pcb_stackup(source_bytes)
    result = {'version': INPUT_VERSION, 'source_id': hashlib.sha256(source_bytes).hexdigest(),
              'layer': 'F.Cu', 'layers': layer_names, 'bounds': bounds,
              'nets': nets, 'pads': pads, 'tracks': tracks, 'max_expansions': max_expansions}
    if rules is not None:
        out_rules = dict(rules)
        has_drills = bool(holes) or any('drill' in p for p in pads) or bool(vias)
        if has_drills:
            out_rules['hole_clearance_nm'] = max(out_rules.get('hole_clearance_nm', 0), int(settings.m_HoleClearance))
        if settings.m_SolderMaskExpansion > 0:
            out_rules['solder_mask_expansion_nm'] = max(out_rules.get('solder_mask_expansion_nm', 0), int(settings.m_SolderMaskExpansion))
        if settings.m_SolderMaskMinWidth > 0:
            out_rules['solder_mask_min_width_nm'] = max(out_rules.get('solder_mask_min_width_nm', 0), int(settings.m_SolderMaskMinWidth))
        if settings.m_SolderMaskToCopperClearance > 0:
            out_rules['solder_mask_to_copper_clearance_nm'] = max(out_rules.get('solder_mask_to_copper_clearance_nm', 0), int(settings.m_SolderMaskToCopperClearance))
        result['rules'] = out_rules

    bds = {
        'min_track_width_nm': int(settings.m_TrackMinWidth),
        'min_clearance_nm': int(settings.m_MinClearance),
        'min_edge_clearance_nm': int(settings.m_CopperEdgeClearance),
        'min_via_diameter_nm': int(settings.m_ViasMinSize),
        'min_via_annular_width_nm': int(settings.m_ViasMinAnnularWidth),
        'min_through_hole_diameter_nm': int(settings.m_MinThroughDrill),
        'min_hole_clearance_nm': int(settings.m_HoleClearance),
        'min_hole_to_hole_nm': int(settings.m_HoleToHoleMin),
        'min_microvia_diameter_nm': int(settings.m_MicroViasMinSize),
        'min_microvia_drill_nm': int(settings.m_MicroViasMinDrill),
        'solder_mask_expansion_nm': int(settings.m_SolderMaskExpansion),
        'solder_mask_min_width_nm': int(settings.m_SolderMaskMinWidth),
        'solder_mask_to_copper_clearance_nm': int(settings.m_SolderMaskToCopperClearance),
        'cap_vias': bool(getattr(settings, 'm_CapVias', False)),
        'fill_vias': bool(getattr(settings, 'm_FillVias', False)),
    }
    # Geometry uses KiCad's stable layer IDs. DRU selectors can also match
    # the display names stored in the board.
    aliases = {}
    for layer in [*cu_layers, pcbnew.F_Mask, pcbnew.B_Mask]:
        canonical = pcbnew.LayerName(layer)
        display = board.GetLayerName(layer)
        if display != canonical:
            aliases[canonical] = display
    if aliases:
        bds['layer_aliases'] = aliases
    pro_bytes, dru_bytes = resolve_sidecars(path)
    pro_text = pro_bytes.decode('utf-8') if pro_bytes is not None else None
    pro_doc = json.loads(pro_text) if pro_text is not None else {}
    net_settings = getattr(settings, 'm_NetSettings', None)
    default_nc = net_settings.GetDefaultNetclass() if net_settings is not None else None
    if default_nc is not None:
        bds['default_clearance_nm'] = max(0, int(default_nc.GetClearance()))
        bds['default_track_width_nm'] = max(0, int(default_nc.GetTrackWidth()))
        bds['default_via_diameter_nm'] = max(0, int(default_nc.GetViaDiameter()))
        bds['default_via_drill_nm'] = max(0, int(default_nc.GetViaDrill()))
        bds['default_microvia_diameter_nm'] = max(0, int(default_nc.GetuViaDiameter()))
        bds['default_microvia_drill_nm'] = max(0, int(default_nc.GetuViaDrill()))
    if net_settings is not None:
        nc_items = []
        seen_nc = set()
        candidates = ([default_nc] if default_nc is not None else []) + [
            nc for _, nc in sorted(net_settings.GetNetclasses().items(), key=lambda kv: str(kv[0]))
        ]
        for nc in candidates:
            nc_name = nc.GetName()
            if not nc_name or nc_name in seen_nc:
                continue
            seen_nc.add(nc_name)
            tp = nc.GetTuningProfile() if hasattr(nc, 'GetTuningProfile') else ''
            nc_obj = {
                'name': nc_name,
                'priority': int(nc.GetPriority()) if hasattr(nc, 'GetPriority') else (2147483647 if nc_name == 'Default' else 0),
                'has_wire_width': nc.HasWireWidth(),
                'has_bus_width': nc.HasBusWidth(),
            }
            for key, prop in (('clearance', 'Clearance'), ('track_width', 'TrackWidth'),
                              ('via_diameter', 'ViaDiameter'), ('via_drill', 'ViaDrill'),
                              ('microvia_diameter', 'uViaDiameter'), ('microvia_drill', 'uViaDrill'),
                              ('diff_pair_width', 'DiffPairWidth'), ('diff_pair_gap', 'DiffPairGap'),
                              ('diff_pair_via_gap', 'DiffPairViaGap')):
                if getattr(nc, 'Has' + prop)():
                    nc_obj[key + '_nm'] = int(getattr(nc, 'Get' + prop)())
            if tp:
                nc_obj['tuning_profile'] = tp
            nc_items.append(nc_obj)
        if nc_items:
            bds['netclasses'] = nc_items
        nc_assign = {}
        comma_names = {name for name in seen_nc if ',' in name}
        # Implicit class labels need not have a class definition. Include their literal
        # names as candidates without interpreting either patterns or net assignments here.
        project_nets = pro_doc.get('net_settings') or {}
        patterns = None
        if isinstance(project_nets, dict):
            labels = project_nets.get('netclass_assignments')
            if isinstance(labels, dict):
                for value in labels.values():
                    labels_for_net = value if isinstance(value, list) else [value]
                    comma_names.update(name for name in labels_for_net if isinstance(name, str) and ',' in name)
            patterns = project_nets.get('netclass_patterns')
            if isinstance(patterns, list):
                comma_names.update(p['netclass'] for p in patterns if isinstance(p, dict)
                                   and isinstance(p.get('netclass'), str) and ',' in p['netclass'])
        for code, net in board.GetNetsByNetcode().items():
            if code > 0:
                nc_name = net.GetNetClassName()
                if nc_name == 'Default' and patterns:
                    nc_assign[net.GetNetname()] = ['Default']
                if nc_name and nc_name != 'Default':
                    if ',' not in nc_name:
                        nc_assign[net.GetNetname()] = [nc_name]
                        continue
                    # Different nets can render the same comma-separated name even when
                    # their real constituent lists differ. Query this net's effective class.
                    effective = net_settings.GetEffectiveNetClass(net.GetNetname())
                    candidates = set(nc_name.split(',')) | {name for name in comma_names if name in nc_name}
                    members = [name for name in sorted(candidates) if effective.ContainsNetclassWithName(name)]
                    if sum(map(len, members)) + len(members) - 1 != len(nc_name):
                        raise UnsupportedBoard(f'cannot identify native netclass constituents on {net.GetNetname()!r}')
                    nc_assign[net.GetNetname()] = members
        if nc_assign:
            bds['netclass_assignments'] = nc_assign
    if hasattr(settings, 'm_UseHeightForLengthCalcs'):
        bds['use_height_for_length_calcs'] = bool(settings.m_UseHeightForLengthCalcs)
    if hasattr(settings, 'GetBoardThickness'):
        bds['board_thickness_nm'] = max(0, int(settings.GetBoardThickness()))
    if hasattr(board, 'GetEnabledLayers'):
        enabled_layers = board.GetEnabledLayers()
        bds['outer_solder_mask_thickness_nm'] = (
            (10_000 if enabled_layers.Contains(pcbnew.F_Mask) else 0)
            + (10_000 if enabled_layers.Contains(pcbnew.B_Mask) else 0)
        )
    pro_min_spokes = None
    pro_use_height = None
    if pro_text is not None:
        # resolve_sidecars validated JSON and project metadata on these same bytes.
        if 'version' not in pro_doc.get('meta', {}) and (
                default_nc is None or default_nc.GetTrackWidth() <= 0
                or default_nc.GetClearance() < 0 or default_nc.GetViaDrill() <= 0
                or default_nc.GetViaDiameter() <= default_nc.GetViaDrill()):
            raise UnsupportedBoard(
                'unversioned .kicad_pro requires resolved native Default netclass '
                'track width, clearance, and via dimensions')
        board_doc = pro_doc.get('board')
        ds_doc = board_doc.get('design_settings', {}) if isinstance(board_doc, dict) else None
        if isinstance(ds_doc, dict):
            rules_doc = ds_doc.get('rules', {})
            if isinstance(rules_doc, dict):
                if type(rules_doc.get('use_height_for_length_calcs')) is bool:
                    pro_use_height = rules_doc['use_height_for_length_calcs']
                val = rules_doc.get('min_resolved_spokes')
                if type(val) is int and val >= 0:
                    pro_min_spokes = val
    if pro_use_height is not None:
        bds['use_height_for_length_calcs'] = pro_use_height
    min_resolved_spokes = pro_min_spokes if pro_min_spokes is not None else int(getattr(settings, 'm_MinResolvedSpokes', 2))
    bds['min_resolved_spokes'] = min_resolved_spokes
    bds['max_error_nm'] = max(0, int(getattr(settings, 'm_MaxError', 5000)))
    if pad_mask_expansions:
        bds['pad_mask_expansion_nm'] = pad_mask_expansions
    if pad_to_die_length_nm:
        bds['pad_to_die_length_nm'] = pad_to_die_length_nm
    result['board_design_settings'] = bds
    if pro_text is not None:
        result['project_rules'] = pro_text
    if dru_bytes is not None:
        result['custom_rules'] = dru_bytes.decode('utf-8')
    if vias:
        result['vias'] = vias
    if rule_areas:
        result['rule_areas'] = rule_areas
    if zones:
        result['zones'] = zones
    if holes:
        result['holes'] = holes
    if board_outline is not None:
        result['board_outline'] = board_outline
    if graphics:
        result['graphics'] = graphics
    if mask_apertures:
        result['mask_apertures'] = mask_apertures
    if components:
        result['components'] = components
    if stackup:
        result['stackup'] = stackup
    _center_exported_coordinates_if_needed(result)
    # Resource policy and defaults belong to Rust. Preserve supplied limits
    # exactly; omitting them retains the existing input contract.
    if limits is not None:
        result['limits'] = limits
    return result


class _PourUnionFind:
    def __init__(self):
        self.parent = {}

    def find(self, a):
        self.parent.setdefault(a, a)
        while self.parent[a] != a:
            self.parent[a] = self.parent[self.parent[a]]
            a = self.parent[a]
        return a

    def union(self, a, b):
        ra, rb = self.find(a), self.find(b)
        if ra != rb:
            if ra < rb:
                self.parent[rb] = ra
            else:
                self.parent[ra] = rb


def _pour_seg_dist2(p, a, b):
    ax, ay = a
    bx, by = b
    px, py = p
    dx, dy = bx - ax, by - ay
    length2 = dx * dx + dy * dy
    t = 0.0 if length2 == 0 else max(0.0, min(1.0, ((px - ax) * dx + (py - ay) * dy) / length2))
    cx, cy = ax + t * dx, ay + t * dy
    return (px - cx) ** 2 + (py - cy) ** 2


def _read_pro_min_resolved_spokes(board_path: Path) -> int | None:
    pro_path = board_path.with_suffix('.kicad_pro')
    if not pro_path.is_file():
        return None
    try:
        doc = json.loads(read_bounded(pro_path).decode('utf-8'))
        val = doc.get('board', {}).get('design_settings', {}).get('rules', {}).get('min_resolved_spokes')
        if type(val) is int and val >= 0:
            return val
    except (OSError, ValueError, AttributeError):
        return None
    return None


def _twice_fill_area(poly_set):
    """Exact twice-area in nm² of KiCad's filled polygon vertices, including holes."""
    def ring_area(ring):
        points = ring.CPoints()
        if len(points) < 3:
            return 0
        px, py = points[-1].x, points[-1].y
        value = 0
        for point in points:
            x, y = point.x, point.y
            value += px * y - py * x
            px, py = x, y
        return abs(value)

    return sum(ring_area(poly_set.COutline(i))
               - sum(ring_area(poly_set.CHole(i, h)) for h in range(poly_set.HoleCount(i)))
               for i in range(poly_set.OutlineCount()))


def _pour_rect_poly(x0, y0, x1, y1):
    r = pcbnew.SHAPE_POLY_SET()
    r.NewOutline()
    for x, y in ((x0, y0), (x1, y0), (x1, y1), (x0, y1)):
        r.Append(int(x), int(y))
    return r


def _pour_bounds(bb):
    return bb.GetLeft(), bb.GetTop(), bb.GetRight(), bb.GetBottom()


def _pour_hits(a, b):
    return a[0] <= b[2] and b[0] <= a[2] and a[1] <= b[3] and b[1] <= a[3]


class _PourTiles:
    """Clip only the branches reached by contacts, in quadtree order.

    Keep the original subdivision rectangles, including both sides of a
    shared boundary. KiCad rounds intersection vertices, so clipping a
    query window directly could change the resulting contact geometry.
    """
    __slots__ = ('poly', 'box', 'quadrants', 'children')

    def __init__(self, poly, bb=None):
        self.poly = poly
        self.box = _pour_bounds(poly.BBox())
        x0, y0, x1, y1 = bb or self.box
        if poly.TotalVertices() <= 256 or max(x1 - x0, y1 - y0) <= 500_000:
            self.quadrants = ()
        else:
            mx, my = (x0 + x1) // 2, (y0 + y1) // 2
            self.quadrants = ((x0, y0, mx, my), (mx, y0, x1, my),
                              (x0, my, mx, y1), (mx, my, x1, y1))
            self.children = {}

    def query(self, box):
        if not _pour_hits(box, self.box):
            return
        if not self.quadrants:
            yield self.box, self.poly
            return
        for q in self.quadrants:
            if not _pour_hits(box, q):
                continue
            if q not in self.children:
                part = pcbnew.SHAPE_POLY_SET(self.poly)
                part.BooleanIntersection(_pour_rect_poly(*q))
                self.children[q] = _PourTiles(part, q) if part.OutlineCount() else None
                if len(self.children) == len(self.quadrants):
                    self.poly = None
            child = self.children[q]
            if child is not None:
                yield from child.query(box)

    def touches(self, shape):
        # Query already eliminated disjoint boxes. A positive intersection
        # with any one tile proves contact. Area and spoke tests still use
        # the full copper and the same clipping order.
        for _, piece in self.query(_pour_bounds(shape.BBox())):
            clipped = pcbnew.SHAPE_POLY_SET(shape)
            clipped.BooleanIntersection(piece)
            if clipped.Area() > 0:
                return True
        return False


class _PourTileCache:
    """Share clipped pieces of identical fills for one board comparison."""

    def __init__(self):
        self.remaining = 400_000
        self.fills = {}

    def tiles(self, poly):
        count = poly.TotalVertices()
        if count < 8192 or poly.OutlineCount() != 1 or poly.HoleCount(0):
            return _PourTiles(poly)
        outline = poly.COutline(0)
        if outline.ArcCount():
            return _PourTiles(poly)
        # The count and bounds only locate a possible match. Identical
        # copper on different layers can use the same subdivision.
        key = count, _pour_bounds(poly.BBox())
        if key in self.fills:
            previous, tiles = self.fills[key]
            # KiCad 10's Format includes the ordered vertices and closed
            # flag. CompareGeometry simplifies the chain, which can
            # change rounded intersections along clipping boundaries.
            if previous.COutline(0).Format() == outline.Format():
                return tiles
        tiles = _PourTiles(poly)
        if count <= self.remaining:
            self.fills[key] = poly, tiles
            self.remaining -= count
        return tiles


def _extract_pour_facts(board_path: Path, board=None, *, pad_checks_only=False,
                        comparison_only=False, reference_pads=None, tile_cache=None) -> dict:
    """Measure saved fills and pad contacts.

    comparison_only retains just the evidence used by _compare_pour_facts.
    Candidate measurements also take the reference pad records, since only
    the reference determines which contacts and thermal spokes must survive.
    Full reports still count every adjacency, including redundant connections.
    """
    if board is None:
        board = pcbnew.LoadBoard(str(board_path))
    if board is None:
        raise NativeValidationError(f'KiCad could not reload board for pour facts: {board_path}')
    bds = board.GetDesignSettings()
    max_err = int(bds.m_MaxError)
    pro_min = _read_pro_min_resolved_spokes(board_path)
    min_resolved_spokes = pro_min if pro_min is not None else int(getattr(bds, 'm_MinResolvedSpokes', 2))
    lname = pcbnew.LayerName
    nm = 1_000_000
    edge_band = 20_000
    cell = 2 * nm
    conn_names = {
        pcbnew.ZONE_CONNECTION_NONE: 'none',
        pcbnew.ZONE_CONNECTION_THERMAL: 'thermal',
        pcbnew.ZONE_CONNECTION_FULL: 'solid',
        pcbnew.ZONE_CONNECTION_THT_THERMAL: 'tht_thermal',
    }

    def shape(item, layer, clearance=0, err=pcbnew.ERROR_INSIDE):
        s = pcbnew.SHAPE_POLY_SET()
        item.TransformShapeToPolygon(s, layer, int(clearance), max_err, err)
        return s

    def overlap(a, b):
        if not a.BBox().Intersects(b.BBox()):
            return 0.0
        x = pcbnew.SHAPE_POLY_SET(a)
        x.BooleanIntersection(b)
        return x.Area()

    def mm(v):
        return round(v / nm, 4)

    def box(s):
        bb = s.BBox()
        return [mm(bb.GetLeft()), mm(bb.GetTop()), mm(bb.GetRight()), mm(bb.GetBottom())]

    zones = [
        z for z in _all_board_zones(board)
        if not z.GetIsRuleArea() and not z.IsTeardropArea() and z.GetNetCode() > 0
    ]
    zone_nets = {z.GetNetname() for z in zones}

    pads = {}
    for fp in board.GetFootprints():
        seen = set()
        for pad in fp.Pads():
            key = pad.GetNumber() or f'<unnumbered@{pad.GetPosition().x},{pad.GetPosition().y}>'
            while key in seen:
                key += "'"
            seen.add(key)
            if pad.GetNetname() in zone_nets:
                pads[f'{fp.GetReference()}.{key}'] = pad

    tracks, vias = [], []
    for t in board.GetTracks():
        if t.GetNetname() not in zone_nets:
            continue
        if isinstance(t, pcbnew.PCB_VIA):
            vias.append(t)
        else:
            tracks.append(t)

    def track_points(t):
        pts = [(t.GetStart().x, t.GetStart().y)]
        if isinstance(t, pcbnew.PCB_ARC):
            pts.append((t.GetMid().x, t.GetMid().y))
        pts.append((t.GetEnd().x, t.GetEnd().y))
        return pts

    uf = _PourUnionFind()
    polygons = {}
    filled_layers = set()
    by_layer = defaultdict(list)
    for zi, z in enumerate(sorted(zones, key=lambda z: (z.GetNetname(), z.GetZoneName(), -z.GetAssignedPriority(), item_id(z)))):
        net = z.GetNetname()
        for layer in z.GetLayerSet().CuStack():
            if not z.HasFilledPolysForLayer(layer):
                continue
            fill = z.GetFilledPolysList(layer)
            filled_layers.add((net, layer))
            pieces = []
            for i in range(fill.OutlineCount()):
                s = pcbnew.SHAPE_POLY_SET()
                s.AddPolygon(fill.Polygon(i))
                pieces.append(s)
            pieces.sort(key=lambda s: -s.Area())
            for i, s in enumerate(pieces):
                base_pid = f"{net}@{lname(layer)}/{z.GetZoneName() or 'zone' + str(zi)}#{i}"
                pid = base_pid if base_pid not in polygons else f"{net}@{lname(layer)}/{z.GetZoneName() or 'zone'}#{zi}:{i}"
                area = None if pad_checks_only else _twice_fill_area(s)
                tiles = _PourTiles(s) if tile_cache is None else tile_cache.tiles(s)
                polygons[pid] = {
                    'net': net, 'layer': lname(layer), 'zone': z.GetZoneName(),
                    'area_mm2': round(area / (2 * nm * nm), 4) if area is not None else None,
                    'bbox_mm': box(s),
                    '_shape': s, '_twice_area': area,
                    'pads': [], 'vias': 0, 'tracks': 0, '_tiles': tiles,
                    '_bounds': _pour_bounds(s.BBox()), '_layer': layer, '_zone_idx': zi,
                }
                uf.find(('poly', pid))
                by_layer[(net, layer)].append((pid, polygons[pid]))

    def local_fill(net, layer, bb):
        out = pcbnew.SHAPE_POLY_SET()
        for _, p in polys_on(net, layer):
            for _, piece in p['_tiles'].query(bb):
                out.BooleanAdd(piece)
        if out.OutlineCount():
            out.BooleanIntersection(_pour_rect_poly(*bb))
        return out

    def in_fill(net, layer, pt):
        b = (pt.x, pt.y, pt.x, pt.y)
        return any(
            piece.Contains(pt)
            for _, p in polys_on(net, layer)
            for _, piece in p['_tiles'].query(b)
        )

    overlapping = _PourUnionFind()
    # Same-net fills on the same layer can share copper. Preserve the
    # sorted order within each disjoint set for deterministic component IDs.
    for entries in by_layer.values():
        ordered = sorted(entries)
        for i, (a, pa) in enumerate(ordered):
            for b, pb in ordered[i + 1:]:
                if (pa['_zone_idx'] != pb['_zone_idx'] and _pour_hits(pa['_bounds'], pb['_bounds'])
                        and any(overlap(qa, qb) > 0
                                for ta, qa in pa['_tiles'].query(pb['_bounds'])
                                for _, qb in pb['_tiles'].query(ta))):
                    uf.union(('poly', a), ('poly', b))
                    overlapping.union(a, b)

    def polys_on(net, layer):
        return by_layer.get((net, layer), ())

    # A pad/via shape participates in zone tests or joins a track on
    # that net and layer. Include layers without fills for track relays.
    active = {(z.GetNetname(), layer) for z in zones for layer in z.GetLayerSet().CuStack()}
    active.update((t.GetNetname(), t.GetLayer()) for t in tracks)
    pad_shapes = {}
    pads_on = defaultdict(list)
    for key, pad in pads.items():
        uf.find(('pad', key))
        net = pad.GetNetname()
        for layer in pad.GetLayerSet().CuStack():
            if (net, layer) not in active:
                continue
            s = shape(pad, layer)
            pad_shapes[(key, layer)] = s
            pads_on[(net, layer)].append((key, pad))
            for pid, p in polys_on(net, layer):
                if p['_tiles'].touches(s):
                    p['pads'].append(key)
                    uf.union(('pad', key), ('poly', pid))

    # Once two items are joined we can skip redundant intersections for
    # connectivity alone. Track endpoints on pads still contribute spokes.
    via_shapes = []
    via_fill = set()
    for vi, v in enumerate(vias):
        uf.find(('via', vi))
        per_layer = {}
        net = v.GetNetname()
        for layer in v.GetLayerSet().CuStack():
            if (net, layer) not in active or not v.FlashLayer(layer):
                continue
            s = shape(v, layer)
            per_layer[layer] = s
            for pid, p in polys_on(net, layer):
                if comparison_only and uf.find(('via', vi)) == uf.find(('poly', pid)):
                    continue
                if p['_tiles'].touches(s):
                    p['vias'] += 1
                    via_fill.add(vi)
                    uf.union(('via', vi), ('poly', pid))
        via_shapes.append(per_layer)

    grid = {}

    def cells(x0, y0, x1, y1):
        for gx in range(int(x0 // cell), int(x1 // cell) + 1):
            for gy in range(int(y0 // cell), int(y1 // cell) + 1):
                yield gx, gy

    def insert(net, layer, bb, item):
        for c in cells(bb[0], bb[1], bb[2], bb[3]):
            grid.setdefault((net, layer, c), []).append(item)

    def near(net, layer, pt):
        return grid.get((net, layer, (int(pt[0] // cell), int(pt[1] // cell))), [])

    for (key, layer), s in pad_shapes.items():
        bb = s.BBox()
        insert(pads[key].GetNetname(), layer, (bb.GetLeft(), bb.GetTop(), bb.GetRight(), bb.GetBottom()),
               ('pad', key, s))
    for vi, per_layer in enumerate(via_shapes):
        for layer, s in per_layer.items():
            bb = s.BBox()
            insert(vias[vi].GetNetname(), layer, (bb.GetLeft(), bb.GetTop(), bb.GetRight(), bb.GetBottom()),
                   ('via', vi, s))
    track_data = []
    for ti, t in enumerate(tracks):
        pts, w = track_points(t), t.GetWidth()
        xs, ys = [p[0] for p in pts], [p[1] for p in pts]
        track_data.append((t.GetLayer(), t.GetNetname(), pts, w))
        insert(t.GetNetname(), t.GetLayer(), (min(xs) - w, min(ys) - w, max(xs) + w, max(ys) + w), ('track', ti, None))

    track_pads = {}
    for ti, (layer, net, pts, w) in enumerate(track_data):
        uf.find(('track', ti))
        pieces = polys_on(net, layer)
        if pieces:
            s = shape(tracks[ti], layer)
            for pid, p in pieces:
                if comparison_only and uf.find(('track', ti)) == uf.find(('poly', pid)):
                    continue
                if p['_tiles'].touches(s):
                    p['tracks'] += 1
                    uf.union(('track', ti), ('poly', pid))
        for end in (pts[0], pts[-1]):
            seen = set()
            for kind, ident, other in near(net, layer, end):
                if (kind, ident) in seen or (kind == 'track' and ident == ti):
                    continue
                seen.add((kind, ident))
                if comparison_only and kind != 'pad' and uf.find(('track', ti)) == uf.find((kind, ident)):
                    continue
                if kind == 'track':
                    _, _, opts, ow = track_data[ident]
                    tol2 = (max(w, ow) / 2) ** 2
                    hit = any(_pour_seg_dist2(end, q0, q1) <= tol2 for q0, q1 in zip(opts, opts[1:]))
                else:
                    hit = other.Contains(pcbnew.VECTOR2I(int(end[0]), int(end[1])))
                if hit:
                    uf.union(('track', ti), (kind, ident))
                    if kind == 'pad' and (ti, layer) not in track_pads.get(ident, []):
                        track_pads.setdefault(ident, []).append((ti, layer))

    # Overlapping same-net fills cover the same copper, even across separate zones.
    groups = {}
    for pid in polygons:
        groups.setdefault(overlapping.find(pid), []).append(pid)
    comp_area = {}
    layer_area = Counter()
    if pad_checks_only:
        # Once all track, via and pad relays have joined the fills, a net
        # with a single component has an unambiguous main island. Competing
        # islands still need the exact area of each union of copper.
        for pid, p in polygons.items():
            comp_area.setdefault(p['net'], Counter())[uf.find(('poly', pid))] = 0
    for first, *others in groups.values():
        p = polygons[first]
        if pad_checks_only and len(comp_area[p['net']]) == 1:
            continue
        area = p['_twice_area']
        if others:
            copper = pcbnew.SHAPE_POLY_SET(p['_shape'])
            for other in others:
                copper.BooleanAdd(polygons[other]['_shape'])
            area = _twice_fill_area(copper)
        elif area is None:
            area = _twice_fill_area(p['_shape'])
        layer_area[(p['net'], p['layer'])] += area
        root = uf.find(('poly', first))
        comp_area.setdefault(p['net'], Counter())[root] += area
    main_comp = {net: max(c.items(), key=lambda kv: (kv[1], str(kv[0])))[0] for net, c in comp_area.items()}
    for pid, p in polygons.items():
        p['in_main'] = uf.find(('poly', pid)) == main_comp.get(p['net'])

    pad_records = {}
    for z in sorted(zones, key=lambda z: -z.GetAssignedPriority()):
        net = z.GetNetname()
        zone_conn = z.GetPadConnection()
        for layer in z.GetLayerSet().CuStack():
            layer_name = lname(layer)
            for key, pad in pads_on.get((net, layer), ()):
                rec_key = f'{key}@{layer_name}'
                if rec_key in pad_records:
                    continue
                if comparison_only and reference_pads is not None:
                    ref = reference_pads.get(rec_key)
                    if ref is None or ref['connection'] == 'none':
                        continue
                fp = pad.GetParentFootprint()
                conn = pad.GetLocalZoneConnection()
                if conn == pcbnew.ZONE_CONNECTION_INHERITED and fp is not None:
                    conn = fp.GetLocalZoneConnection()
                if conn == pcbnew.ZONE_CONNECTION_INHERITED:
                    conn = zone_conn
                pth = pad.GetAttribute() == pcbnew.PAD_ATTRIB_PTH
                if conn == pcbnew.ZONE_CONNECTION_THT_THERMAL:
                    conn = pcbnew.ZONE_CONNECTION_THERMAL if pth else pcbnew.ZONE_CONNECTION_FULL
                gap = pad.GetLocalThermalGapOverride()
                gap = int(gap) if gap is not None else int(z.GetThermalReliefGap())
                reach = shape(pad, layer, gap)
                if overlap(reach, z.Outline()) <= 0:
                    continue
                ps = pad_shapes[(key, layer)]
                rb = _pour_bounds(reach.BBox())
                fill = local_fill(net, layer, rb) if (net, layer) in filled_layers else None
                touches = fill is not None and overlap(ps, fill) > 0
                if comparison_only:
                    # The reference decides whether a thermal-spoke comparison
                    # is required, even if the candidate's connection differs.
                    record = {'connection': conn_names.get(conn, str(conn)),
                              'touches_fill': touches,
                              'in_main': uf.find(('pad', key)) == main_comp.get(net)}
                    pad_records[rec_key] = record
                    guard = record if reference_pads is None else reference_pads[rec_key]
                    if guard['connection'] != 'thermal' or not guard['touches_fill'] or not touches:
                        continue
                spokes, solid, track_spokes = 0, False, 0
                if fill is not None:
                    ring = shape(pad, layer, edge_band)
                    ring.BooleanSubtract(shape(pad, layer, -edge_band, pcbnew.ERROR_OUTSIDE))
                    hit = pcbnew.SHAPE_POLY_SET(ring)
                    hit.BooleanIntersection(fill)
                    spokes = hit.OutlineCount()
                    solid = any(hit.HoleCount(i) > 0 for i in range(hit.OutlineCount()))
                for ti in {ti for ti, lyr in track_pads.get(key, []) if lyr == layer}:
                    ends = [pcbnew.VECTOR2I(int(x), int(y)) for x, y in (track_data[ti][2][0], track_data[ti][2][-1])]
                    inside = [ps.Contains(e) for e in ends]
                    if inside.count(True) == 1 and in_fill(net, layer, ends[inside.index(False)]):
                        track_spokes += 1
                if comparison_only:
                    record.update(spokes=spokes, solid=solid, track_spokes=track_spokes)
                    continue
                on_layer = [ti for ti, lyr in track_pads.get(key, []) if lyr == layer]
                via_spokes = sum(
                    1 for vi in via_fill
                    if vias[vi].GetNetname() == net and layer in via_shapes[vi]
                    and overlap(via_shapes[vi][layer], ps) > 0
                )
                pos = pad.GetPosition()
                pad_records[rec_key] = {
                    'pad': key, 'net': net, 'layer': lname(layer), 'zone': z.GetZoneName(),
                    'position_mm': [mm(pos.x), mm(pos.y)], 'pth': pth,
                    'connection': conn_names.get(conn, str(conn)), 'thermal_gap_mm': mm(gap),
                    'touches_fill': touches, 'spokes': spokes, 'solid': solid,
                    'polygons': sorted(pid for pid, p in polys_on(net, layer) if key in p['pads']),
                    'in_main': uf.find(('pad', key)) == main_comp.get(net),
                    'tracks_on_layer': len(on_layer), 'tracks_attached': len(track_pads.get(key, [])),
                    'track_spokes': track_spokes, 'via_spokes': via_spokes,
                }

    if pad_checks_only:
        return {'min_resolved_spokes': min_resolved_spokes, 'pads': dict(sorted(pad_records.items()))}

    layers = {}
    for p in polygons.values():
        lk = f"{p['net']}@{p['layer']}"
        area = layer_area[(p['net'], p['layer'])]
        rec = layers.setdefault(lk, {'net': p['net'], 'layer': p['layer'], 'area_twice_nm2': area,
                                     'area_mm2': round(area / (2 * nm * nm), 4),
                                     'polygons': 0, 'islands_off_main': 0})
        rec['polygons'] += 1
        rec['islands_off_main'] += 0 if p['in_main'] else 1
    if comparison_only:
        return {'min_resolved_spokes': min_resolved_spokes, 'pads': pad_records, 'layers': layers}
    return {
        'min_resolved_spokes': min_resolved_spokes,
        'zones': zones,
        'layers': dict(sorted(layers.items())),
        'polygons': {pid: {k: v for k, v in p.items() if not k.startswith('_')} | {'pads': sorted(p['pads'])}
                     for pid, p in sorted(polygons.items())},
        'pads': dict(sorted(pad_records.items())),
    }


def _pour_area_rows(ref, cand):
    for name in sorted(ref['layers'].keys() | cand['layers'].keys()):
        before = ref['layers'].get(name, {}).get('area_twice_nm2', 0)
        after = cand['layers'].get(name, {}).get('area_twice_nm2', 0)
        yield {'net_layer': name, 'area_twice_nm2': [before, after],
               'area_mm2': [round(v / 2_000_000_000_000, 4) for v in (before, after)],
               'area_delta_mm2': (after - before) / 2_000_000_000_000,
               'area_delta_pct': (after - before) * 100 / before if before else None}


def _compare_pour_facts(ref: dict, cand: dict, *, area_loss_pct: float | None = None,
                        min_spokes: int | None = None, preserve_spokes=False) -> tuple[bool, list[dict]]:
    board_min = int(ref.get('min_resolved_spokes') or 0)
    minimum = max(board_min, int(min_spokes or 0))
    failures = []
    if area_loss_pct is not None:
        numerator, denominator = Decimal(str(area_loss_pct)).as_integer_ratio()
        for row in _pour_area_rows(ref, cand):
            before, after = row['area_twice_nm2']
            if (before - after) * 100 * denominator > before * numerator:
                failures.append({'kind': 'area_loss', 'net_layer': row['net_layer'],
                                 'area_mm2': row['area_mm2'], 'area_delta_mm2': row['area_delta_mm2'],
                                 'delta_pct': row['area_delta_pct'], 'limit_pct': area_loss_pct})

    def eff_spokes(rec):
        return float('inf') if rec['solid'] else rec['spokes'] + rec['track_spokes']

    for key in sorted(set(ref['pads']) | set(cand['pads'])):
        r, c = ref['pads'].get(key), cand['pads'].get(key)
        if r is None or c is None:
            if r is not None and r['connection'] != 'none' and r['touches_fill']:
                failures.append({'kind': 'lost_pad_reach', 'pad': key, 'connection': r['connection']})
            continue
        if r['connection'] == 'none':
            continue
        if r['touches_fill'] and not c['touches_fill']:
            failures.append({'kind': 'lost_fill_contact', 'pad': key})
            continue
        if r['in_main'] and not c['in_main']:
            failures.append({'kind': 'isolated_island', 'pad': key})
            continue
        if r['connection'] == 'thermal' and r['touches_fill']:
            if eff_spokes(r) >= minimum > eff_spokes(c):
                failures.append({'kind': 'spokes_below_minimum', 'pad': key,
                                 'spokes': [r['spokes'], c['spokes']], 'minimum': minimum})
            elif preserve_spokes and (c['solid'] != r['solid'] or eff_spokes(c) < eff_spokes(r)):
                failures.append({'kind': 'changed_thermal_relief', 'pad': key})
    return not failures, failures


def apply_plan(source: Path, plan: dict, destination: Path, *, expected_request: bytes,
               original_source: Path | None = None, drc_timeout: float = 30.0,
               validation_report: Path | None = None, refill_state: Path | None = None,
               pour_area_loss: float | None = None,
               pour_min_spokes: int | None = None, footprint_publication=None):
    if source.resolve() == destination.resolve():
        raise ValueError('output must be a new path distinct from the input')
    if os.path.lexists(destination):
        raise FileExistsError(f'output already exists: {destination}')
    if validation_report is not None and os.path.lexists(validation_report):
        raise FileExistsError(f'validation report already exists: {validation_report}')
    if original_source is not None:
        resolve_sidecars(original_source)
    library_project = footprint_publication[0] if footprint_publication else None
    with source_snapshot(source, library_project=library_project) as snapshot:
        apply_snapshot(snapshot, plan, destination, expected_request=expected_request,
                       drc_timeout=drc_timeout, validation_report=validation_report, refill_state=refill_state,
                       pour_area_loss=pour_area_loss, pour_min_spokes=pour_min_spokes, footprint_publication=footprint_publication)


def _net_matches_filter_token(pattern: str, net_name: str) -> bool:
    if fnmatch.fnmatchcase(net_name, pattern):
        return True
    if '/' not in pattern:
        leaf = net_name.rsplit('/', 1)[-1]
        if fnmatch.fnmatchcase(leaf, pattern):
            return True
    return False


def _selected_net_codes(names: dict[int, str], options) -> set[int] | None:
    if options is None:
        return None
    if not isinstance(options, dict):
        raise ValueError('expected request routing_options must be an object')
    if options.get('protect_mode') not in (None, 'none', 'existing', 'human', 'locked'):
        raise ValueError('expected request has an invalid protect_mode')
    filters = options.get('net_filters', [])
    if not isinstance(filters, list):
        raise ValueError('expected request net_filters must be a list of patterns')
    if not filters:
        return None
    positive, negative = set(), set()
    has_inclusion = False
    for token in filters:
        if not isinstance(token, str) or token in ('', '!'):
            raise ValueError('expected request net_filters requires nonempty patterns')
        excludes = token.startswith('!')
        body = token[1:] if excludes else token
        pattern = body[1:] if body.startswith('\\!') else body
        matches = {code for code, name in names.items() if _net_matches_filter_token(pattern, name)}
        if excludes:
            if not matches and any(_net_matches_filter_token(token, name) for name in names.values()):
                raise ValueError(f'ambiguous --nets exclusion {token!r}; escape the literal leading !')
            negative.update(matches)
        else:
            has_inclusion = True
            positive.update(matches)
    active = (positive if has_inclusion else names.keys()) - negative
    if not active:
        raise ValueError('--nets selection matched zero native nets')
    return active


def _check_edit_net(code, names: dict[int, str], selected: set[int] | None, label: str):
    if type(code) is not int or code not in names:
        raise ValueError(f'Rust output {label} requires a known nonzero integer net')
    if selected is not None and code not in selected:
        raise NativeValidationError(f'Rust output {label} references net {names[code]!r} outside --nets selection')


def _check_result_groups(plan, names, selected):
    pairs = plan.get('diff_pairs', [])
    buses = plan.get('bus_groups', [])
    if not isinstance(pairs, list) or not isinstance(buses, list):
        raise ValueError('Rust output diff_pairs and bus_groups must be lists')
    for pair in pairs:
        if not isinstance(pair, dict):
            raise ValueError('Rust output diff_pairs entries must be objects')
        for role in ('pos', 'neg'):
            code = pair.get(f'{role}_net')
            _check_edit_net(code, names, selected, 'differential pair')
            if pair.get(f'{role}_name') != names[code]:
                raise ValueError('Rust output differential pair name and native net disagree')
        if pair['pos_net'] == pair['neg_net']:
            raise ValueError('Rust output differential pair requires two distinct nets')
    for group in buses:
        if not isinstance(group, list) or len(group) < 2:
            raise ValueError('Rust output bus group requires at least two nets')
        for code in group:
            _check_edit_net(code, names, selected, 'bus group')
        if len(set(group)) != len(group):
            raise ValueError('Rust output bus group contains duplicate lanes')


def _verify_saved_copper_nets(saved, expected):
    """KiCad can reassign connected copper on save, even within one netclass."""
    remaining = expected.copy()
    for item in saved.GetTracks():
        ident = item_id(item)
        if ident not in remaining:
            raise NativeValidationError(f'saved board has unexpected or duplicate copper {ident}')
        intended = remaining.pop(ident)
        actual = item.GetNetname()
        if actual != intended:
            raise NativeValidationError(
                f'saved copper {ident} changed net from {intended!r} to {actual!r}')
    if remaining:
        raise NativeValidationError(f'saved board is missing copper {min(remaining)}')


def _verify_added_copper_sizes(saved, added_ids, pairs, options):
    """Measure only newly published copper against KiCad's resolved project classes."""
    options = options or {}
    if not added_ids:
        return
    pair_nets = set()
    for pair in pairs:
        # KiCad files persist net names. Numeric codes belong to the individual board load.
        pos, neg = pair['pos_name'], pair['neg_name']
        if [pos, neg] in options.get('explicit_pairs', []):
            pair_nets.update((pos, neg))
        elif options.get('diff_pairs_mode') == 'auto':
            # The result alone cannot authorize a smaller differential width.
            partner = saved.DpCoupledNet(saved.FindNet(pos))
            if partner and partner.GetNetname() == neg:
                pair_nets.update((pos, neg))

    seen = set()
    classes = {}
    settings = saved.GetDesignSettings().m_NetSettings
    cu_layers, _ = _cu_stack(saved)
    for item in saved.GetTracks():
        ident = item_id(item)
        if ident not in added_ids:
            continue
        seen.add(ident)
        net = item.GetNetCode()
        if net not in classes:
            classes[net] = settings.GetEffectiveNetClass(item.GetNetname())
        nc = classes[net]
        if isinstance(item, pcbnew.PCB_VIA):
            micro = item.GetViaType() == pcbnew.VIATYPE_MICROVIA
            diameter = nc.GetuViaDiameter() if micro else nc.GetViaDiameter()
            drill = nc.GetuViaDrill() if micro else nc.GetViaDrill()
            top, bottom = sorted((cu_layers.index(item.TopLayer()), cu_layers.index(item.BottomLayer())))
            span = cu_layers[top:bottom + 1]
            measurements = [('via diameter', min(item.GetWidth(layer) for layer in span), diameter),
                            ('via drill', item.GetDrillValue(), drill)]
        else:
            width = nc.GetDiffPairWidth() if item.GetNetname() in pair_nets else nc.GetTrackWidth()
            measurements = [('track width', item.GetWidth(), width)]
        for label, actual, floor in measurements:
            if floor <= 0:
                raise UnsupportedBoard(f'KiCad supplied no positive {label} for netclass {nc.GetName()!r}')
            if actual < floor:
                raise NativeValidationError(
                    f'{item.GetNetname()!r} {ident} {label} {actual} nm below '
                    f'native netclass {nc.GetName()!r} floor {floor} nm')
    if seen != added_ids:
        raise NativeValidationError('saved board is missing added copper')


def _write_refill_feedback(board, shift, introduced, opens, destination, req_doc):
    violations = [(json.loads(key), count) for key, count in introduced.items()]
    thermals = [v for v, _ in violations if v['type'] == 'starved_thermal']
    nonthermal_count = sum(n for v, n in violations if v['type'] != 'starved_thermal')
    if not opens and (not thermals or nonthermal_count):
        return

    codes = {name: code for code, name in _request_net_names(req_doc).items()}
    measured = _refilled_copper(board, shift, codes)
    measured['introduced_violations'] = nonthermal_count
    if thermals:
        zone_ids = set(measured['zones'])
        pad_ids = {item_id(p) for p in board.GetPads()}
        contacts = set()
        for finding in [*thermals, *opens]:
            ids = {item['uuid'] for item in finding.get('items', []) if 'uuid' in item}
            contacts.update((zone, pad) for zone in ids & zone_ids for pad in ids & pad_ids)
        measured['thermal_contacts'] = sorted(contacts)
    write_request(measured, destination)


def _refilled_copper(board, shift, request_codes):
    """Measure the saved copper using the request's coordinate frame."""
    cu_layers, _ = _cu_stack(board)
    zones = {}
    teardrops = []
    for zone in _all_board_zones(board):
        if zone.GetIsRuleArea():
            continue
        layers = _zone_layer_fills(zone, cu_layers)
        for layer in layers:
            for poly in layer['polygons']:
                for ring in [poly['outer'], *poly.get('holes', [])]:
                    for pt in ring:
                        pt[0] += shift[0]
                        pt[1] += shift[1]
        if not zone.IsTeardropArea():
            zones[item_id(zone)] = layers
            continue
        name = zone.GetNetname()
        if name not in request_codes:
            raise NativeValidationError(f'unexpected refill teardrop net {name!r}')
        for layer in layers:
            for poly in layer['polygons']:
                teardrops.append({'layer': layer['layer'], 'net': request_codes[name],
                                  'shape': {'kind': 'polygon', 'width_nm': 0,
                                            'filled': True, **poly}})
    # KiCad gives regenerated teardrops fresh UUIDs on each refill. The
    # repair input needs repeatable ordering and IDs for identical copper.
    teardrops.sort(key=lambda item: (item['net'], item['layer'], item['shape']['outer'],
                                     item['shape'].get('holes', [])))
    for index, item in enumerate(teardrops):
        item['id'] = str(uuid.uuid5(uuid.NAMESPACE_OID, f'kicad-route/refill-teardrop/{index}'))
    return {'zones': zones, 'teardrops': teardrops}


def _native_copper_components(board):
    """Map each stable pad, track and via UUID to its KiCad net and connected component."""
    items = {item_id(item): item for item in chain(board.GetPads(), board.GetTracks())
             if item.GetNetCode() > 0}
    net_names = {uid: item.GetNetname() for uid, item in items.items()}
    # A zone or graphic may contain separate islands. Look up its net for
    # DRC endpoints without using its UUID to join the islands together.
    footprint_graphics = (item for fp in board.GetFootprints() for item in fp.GraphicalItems())
    for item in chain(_all_board_zones(board), board.GetDrawings(), footprint_graphics):
        if isinstance(item, pcbnew.BOARD_CONNECTED_ITEM) and item.GetNetCode() > 0:
            net_names[item_id(item)] = item.GetNetname()
    connectivity = board.GetConnectivity()
    components = {}
    for uid, item in items.items():
        if uid in components:
            continue
        group = (net_names[uid], uid)
        components[uid] = group
        for peer in connectivity.GetConnectedItems(item, 0):
            other = item_id(peer)
            if other in items and net_names[other] == group[0]:
                components[other] = group
    return net_names, components


def _native_opens_by_net(drc, net_names):
    counts = Counter()
    for finding in drc['unconnected_items']:
        endpoints = finding.get('items') if isinstance(finding, dict) else None
        if not isinstance(endpoints, list) or len(endpoints) != 2:
            raise NativeValidationError('native open connection needs two endpoints')
        if not all(isinstance(item, dict) and isinstance(item.get('uuid'), str) for item in endpoints):
            raise NativeValidationError('native open connection is missing an endpoint UUID')
        first, second = (net_names.get(item['uuid']) for item in endpoints)
        if not first or first != second:
            raise NativeValidationError('cannot identify the native net of an open connection')
        counts[first] += 1
    return counts


def _verify_saved_connectivity(saved, before_board: Path, before_drc: dict, after_drc: dict,
                               selected_names: set[str] | None) -> None:
    if selected_names is None:
        count = saved.GetConnectivity().GetUnconnectedCount(False)
        opens = after_drc['unconnected_items']
        if count or opens:
            reason = f'native connectivity still has open connections (connectivity: {count}, DRC: {len(opens)})'
            pairs = []
            for entry in opens[:3]:
                items = entry.get('items', []) if isinstance(entry, dict) else []
                if isinstance(items, list):
                    labels = [str(item['description'])[:160] for item in items[:2]
                              if isinstance(item, dict) and item.get('description')]
                    if labels:
                        pairs.append(' to '.join(labels))
            if pairs:
                reason += '. ' + ' / '.join(pairs)
            raise NativeOpenConnections(reason)
        return
    original = pcbnew.LoadBoard(str(before_board))
    if original is None:
        raise NativeValidationError('KiCad could not reload the original for scoped connectivity')
    original.BuildConnectivity()
    old_nets, old_groups = _native_copper_components(original)
    new_nets, new_groups = _native_copper_components(saved)
    before_opens = _native_opens_by_net(before_drc, old_nets)
    after_opens = _native_opens_by_net(after_drc, new_nets)
    saved_names = {net.GetNetname() for code, net in saved.GetNetsByNetcode().items() if code}
    if not selected_names.issubset(saved_names):
        raise NativeValidationError('saved board is missing selected nets')
    for name in sorted(after_opens - before_opens):
        if name not in selected_names:
            raise NativeValidationError(f'native DRC reports new open connections on excluded net {name}')

    # KiCad can choose different items to represent the same ratsnest edge.
    # Preserve every original unselected connection even when two changes on
    # one net cancel out in its aggregate count.
    for uid, (net, representative) in old_groups.items():
        if net in selected_names:
            continue
        group = new_groups.get(uid)
        if group is None or group[0] != net or group != new_groups.get(representative):
            raise NativeValidationError(f'native connectivity lost an original connection on {net}')
    if any(after_opens[name] for name in selected_names):
        raise NativeOpenConnections('native DRC still reports open connections on selected nets')
    selected_groups = {}
    for pad in saved.GetPads():
        net = pad.GetNetname()
        if net in selected_names:
            group = new_groups[item_id(pad)]
            if selected_groups.setdefault(net, group) != group:
                raise NativeOpenConnections('native connectivity still has open connections on selected nets')


def _request_net_names(req_doc):
    """Map the retained request's positive net IDs to unambiguous names."""
    names = {}
    table = req_doc.get('nets')
    if not isinstance(table, list):
        raise ValueError('Rust request requires a list of nets')
    for net in table:
        if (not isinstance(net, dict) or type(net.get('id')) is not int
                or not isinstance(net.get('name'), str) or net['id'] in names
                or net['id'] < 0 or bool(net['id']) != bool(net['name'])):
            raise ValueError('Rust request has an invalid net table')
        names[net['id']] = net['name']
    names.pop(0, None)
    if len(set(names.values())) != len(names):
        raise ValueError('Rust request has duplicate net names')
    return names


def _load_copper_edits(source, req_doc, plan, additions, added_vias):
    """Apply checked Rust copper to a KiCad board in memory."""
    req_bounds = req_doc['bounds']
    board = load_supported(source)
    orig_bounds, _ = _board_bounds_and_outline(board)
    shift = []
    for k in (0, 1):
        s_k = req_bounds['min'][k] - orig_bounds['min'][k]
        if req_bounds['max'][k] - orig_bounds['max'][k] != s_k:
            raise ValueError('Rust plan request bounds do not match source board bounds')
        shift.append(s_k)
    cu_layers, layer_names = _cu_stack(board)
    layer_id_by_name = dict(zip(layer_names, cu_layers))
    layer_idx_by_name = {name: idx for idx, name in enumerate(layer_names)}
    # SaveBoard mutates the live board. Keep the original assignments and
    # the requested additions outside KiCad, using names across board loads.
    expected_nets = {item_id(x): x.GetNetname() for x in board.GetTracks()}
    used_ids = set(expected_nets) | {item_id(x) for x in board.GetPads()}
    used_ids |= {item_id(x) for x in board.GetFootprints()} | {item_id(x) for x in board.GetDrawings()}
    used_ids |= {item_id(x) for fp in board.GetFootprints() for x in fp.GraphicalItems()}
    used_ids |= {item_id(x) for x in board.Zones()}
    used_ids |= {item_id(x) for fp in board.GetFootprints() for x in fp.Zones()}
    all_zones = _all_board_zones(board)
    has_copper_zones = any(not z.GetIsRuleArea() and not z.IsTeardropArea() for z in all_zones)
    has_teardrops = _board_has_teardrops(board, all_zones)
    needs_refill = has_copper_zones or has_teardrops
    # Keep selection, groups and edits in the request's numbering. Resolve
    # each name to a local KiCad code only when writing the board.
    names = _request_net_names(req_doc)
    native_codes = {net.GetNetname(): int(code) for code, net in board.GetNetsByNetcode().items() if code}
    if set(names.values()) != native_codes.keys():
        raise NativeValidationError('Rust net name differs between request and source board')
    _verify_fixed_net_ties(board, req_doc, shift)
    selected = _selected_net_codes(names, req_doc.get('routing_options'))
    selected_names = None if selected is None else {names[code] for code in selected}
    _check_result_groups(plan, names, selected)
    allowed_track_keys = {'id', 'net', 'layer', 'start', 'end', 'width_nm', 'locked'}
    required_track_keys = {'id', 'net', 'start', 'end', 'width_nm', 'locked'}
    for item in additions:
        if not isinstance(item, dict) or not required_track_keys.issubset(item) or not set(item).issubset(allowed_track_keys):
            raise ValueError('Rust output track contains invalid keys')
        layer_name = item.get('layer', 'F.Cu')
        if not isinstance(layer_name, str) or layer_name not in layer_id_by_name:
            raise ValueError(f'Rust output track references unknown copper layer: {layer_name}')
        ident = item['id']
        if not isinstance(ident, str) or str(uuid.UUID(ident)) != ident or uuid.UUID(ident).int == 0 or ident in used_ids:
            raise ValueError('Rust output item identity must be canonical, nonzero and unique')
        _check_edit_net(item['net'], names, selected, 'track')
        if type(item['width_nm']) is not int or not 0 < item['width_nm'] <= 1_000_000_000:
            raise ValueError('Rust output track width must be an integer within the supported native range')
        if type(item['locked']) is not bool:
            raise ValueError('Rust output lock flag must be boolean')
        if item['width_nm'] < board.GetDesignSettings().m_TrackMinWidth:
            raise NativeValidationError('Rust output track width is below the native minimum')
        if any(not isinstance(item[key], list) or len(item[key]) != 2 or any(type(n) is not int or abs(n) > 1_000_000_000 for n in item[key]) for key in ('start', 'end')):
            raise ValueError('Rust output coordinates exceed the supported native range')
        orig_start = [item['start'][0] - shift[0], item['start'][1] - shift[1]]
        orig_end = [item['end'][0] - shift[0], item['end'][1] - shift[1]]
        if any(abs(n) > 1_000_000_000 for n in (*orig_start, *orig_end)):
            raise ValueError('Rust output coordinates exceed the supported native range')
        if orig_start == orig_end:
            raise ValueError('Rust output track must have distinct endpoints')
        track = pcbnew.PCB_TRACK(board)
        track.SetUuid(pcbnew.KIID(ident))
        track.SetNetCode(native_codes[names[item['net']]])
        track.SetLayer(layer_id_by_name[layer_name])
        track.SetStart(pcbnew.VECTOR2I(*orig_start))
        track.SetEnd(pcbnew.VECTOR2I(*orig_end))
        track.SetWidth(item['width_nm'])
        track.SetLocked(item['locked'])
        board.Add(track)
        used_ids.add(ident)
        expected_nets[ident] = names[item['net']]
    via_keys = {'id', 'net', 'at', 'diameter_nm', 'drill_nm', 'start_layer', 'end_layer', 'kind', 'locked'}
    for v in added_vias:
        if not isinstance(v, dict) or set(v) != via_keys:
            raise ValueError('Rust output via contains invalid keys')
        ident = v['id']
        if not isinstance(ident, str) or str(uuid.UUID(ident)) != ident or uuid.UUID(ident).int == 0 or ident in used_ids:
            raise ValueError('Rust output via identity must be canonical, nonzero and unique')
        _check_edit_net(v['net'], names, selected, 'via')
        if type(v['diameter_nm']) is not int or type(v['drill_nm']) is not int or v['drill_nm'] <= 0 or v['diameter_nm'] < v['drill_nm'] or v['diameter_nm'] > 1_000_000_000:
            raise ValueError('Rust output via diameter and drill must be positive with diameter >= drill')
        if v['start_layer'] not in layer_idx_by_name or v['end_layer'] not in layer_idx_by_name:
            raise ValueError('Rust output via references unknown copper layer')
        s_idx, e_idx = layer_idx_by_name[v['start_layer']], layer_idx_by_name[v['end_layer']]
        if s_idx >= e_idx:
            raise ValueError('Rust output via start_layer must be strictly above end_layer')
        if v['kind'] == 'through':
            kicad_via_type = pcbnew.VIATYPE_THROUGH
        elif v['kind'] == 'blind_buried':
            kicad_via_type = pcbnew.VIATYPE_BLIND if (s_idx == 0 or e_idx == len(cu_layers) - 1) else pcbnew.VIATYPE_BURIED
        elif v['kind'] == 'micro':
            kicad_via_type = pcbnew.VIATYPE_MICROVIA
        else:
            raise ValueError('Rust output via kind is invalid')
        if type(v['locked']) is not bool:
            raise ValueError('Rust output via lock flag is invalid')
        if not isinstance(v['at'], list) or len(v['at']) != 2 or any(type(n) is not int or abs(n) > 1_000_000_000 for n in v['at']):
            raise ValueError('Rust output via coordinates exceed supported native range')
        orig_at = [v['at'][0] - shift[0], v['at'][1] - shift[1]]
        if any(abs(n) > 1_000_000_000 for n in orig_at):
            raise ValueError('Rust output via coordinates exceed supported native range')
        via = pcbnew.PCB_VIA(board)
        via.SetUuid(pcbnew.KIID(ident))
        via.SetNetCode(native_codes[names[v['net']]])
        via.SetViaType(kicad_via_type)
        via.SetLayerPair(cu_layers[s_idx], cu_layers[e_idx])
        via.SetPosition(pcbnew.VECTOR2I(*orig_at))
        for lid in cu_layers[s_idx:e_idx + 1]:
            via.SetWidth(lid, v['diameter_nm'])
        via.SetDrill(v['drill_nm'])
        via.SetLocked(v['locked'])
        board.Add(via)
        used_ids.add(ident)
        expected_nets[ident] = names[v['net']]
    return board, shift, selected_names, has_copper_zones, needs_refill, expected_nets


def apply_snapshot(source: Path, plan: dict, destination: Path, *, expected_request: bytes,
                   drc_timeout: float = 30.0, validation_report: Path | None = None,
                   refill_state: Path | None = None, pour_area_loss: float | None = None, pour_min_spokes: int | None = None,
                   footprint_publication=None):
    if not math.isfinite(drc_timeout) or drc_timeout <= 0:
        raise ValueError('drc timeout must be positive and finite')
    if pour_area_loss is not None and (not math.isfinite(pour_area_loss) or not 0.0 <= pour_area_loss <= 100.0):
        raise ValueError('pour area loss percentage must be finite and in 0..=100')
    if pour_min_spokes is not None and (type(pour_min_spokes) is not int or not 0 <= pour_min_spokes <= 16):
        raise ValueError('pour min spokes must be an integer in 0..=16')
    if os.path.lexists(destination):
        raise FileExistsError(f'output already exists: {destination}')
    if validation_report is not None and os.path.lexists(validation_report):
        raise FileExistsError(f'validation report already exists: {validation_report}')
    if not isinstance(plan, dict) or type(plan.get('version')) is not int or plan.get('version') != RESULT_VERSION or plan.get('status') != 'complete':
        raise ValueError('only a complete version3 Rust result can be written')
    allowed_fields = {'version', 'source_id', 'request_sha256', 'status', 'added_tracks', 'added_vias',
                      'removed_track_ids', 'expanded_states', 'work_used', 'diff_pairs', 'bus_groups', 'reason'}
    unexpected = set(plan) - allowed_fields
    if unexpected:
        raise ValueError(f'Rust result has unsupported fields: {sorted(unexpected)!r}')
    if not isinstance(expected_request, bytes):
        raise ValueError('expected request must be the exact request bytes')
    if len(expected_request) > MAX_DOCUMENT_BYTES:
        raise ValueError(f'expected request exceeds {MAX_DOCUMENT_BYTES} bytes')
    # Bind to the complete retained request, including rules and limits, before
    # loading or applying native edits. This checks consistency, not provenance.
    # Do not parse/re-serialize: whitespace and explicit defaults affect identity.
    request_digest = hashlib.sha256(expected_request).hexdigest()
    if plan.get('request_sha256') != request_digest:
        raise ValueError('Rust plan request_sha256 does not match the expected request')
    try:
        req_doc = _parse_object(expected_request.decode('utf-8'))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise ValueError('expected request must be valid JSON') from error
    req_bounds = req_doc.get('bounds') if isinstance(req_doc, dict) else None
    if (
        not isinstance(req_bounds, dict)
        or not isinstance(req_bounds.get('min'), list)
        or not isinstance(req_bounds.get('max'), list)
        or len(req_bounds['min']) != 2
        or len(req_bounds['max']) != 2
        or any(type(v) is not int for v in (*req_bounds['min'], *req_bounds['max']))
        or any(
            not (-ENGINE_MAX_NM <= req_bounds['min'][k] < req_bounds['max'][k] <= ENGINE_MAX_NM)
            for k in (0, 1)
        )
    ):
        raise ValueError('Rust plan expected_request bounds are invalid')
    for counter in ('expanded_states', 'work_used'):
        if type(plan.get(counter)) is not int or not 0 <= plan[counter] < 2**64:
            raise ValueError(f'Rust plan requires {counter} as an unsigned 64-bit integer')
    source_digest = hashlib.sha256(read_bounded(source)).hexdigest()
    if plan.get('source_id') != source_digest:
        raise ValueError('Rust plan does not match the input board')
    removals = plan.get('removed_track_ids')
    if not isinstance(removals, list) or any(not isinstance(ident, str) for ident in removals):
        raise ValueError('Rust result requires an explicit removed_track_ids list of strings')
    seen_removals = set()
    for ident in removals:
        try:
            parsed = uuid.UUID(ident)
        except ValueError as error:
            raise ValueError('Rust result removed_track_ids entries must be canonical nonzero lowercase unique UUIDs') from error
        if str(parsed) != ident or parsed.int == 0 or ident in seen_removals:
            raise ValueError('Rust result removed_track_ids entries must be canonical nonzero lowercase unique UUIDs')
        seen_removals.add(ident)
    if removals:
        raise UnsupportedBoard('this slice cannot remove input copper')
    additions = plan.get('added_tracks')
    if not isinstance(additions, list):
        raise ValueError('Rust plan must contain an explicit added_tracks list')
    added_vias = plan.get('added_vias', [])
    if not isinstance(added_vias, list):
        raise ValueError('Rust plan added_vias must be a list when present')
    board, shift, selected_names, has_copper_zones, needs_refill, expected_nets = _load_copper_edits(
        source, req_doc, plan, additions, added_vias)
    # Keep the candidate unpublished until the saved native representation
    # independently confirms completion and DRC non-regression.
    with tempfile.TemporaryDirectory(prefix='.kicad-route-apply-', dir=destination.parent) as directory:
        directory = Path(directory)
        temporary = directory / destination.name
        if not pcbnew.SaveBoard(str(temporary), board):
            raise OSError('KiCad did not save the candidate board')
        pro_bytes, dru_bytes = resolve_sidecars(source)
        if footprint_publication:
            _, public_directory, prepared = footprint_publication
            temporary.with_name('fp-lib-table').write_bytes(
                _relocated_footprint_table(read_bounded(prepared), public_directory.resolve()))
        else:
            _copy_private_footprint_table(source, temporary)
        drc_pro_bytes = pro_bytes
        if pro_bytes is not None:
            pro_doc = json.loads(pro_bytes.decode('utf-8'))
            if isinstance(pro_doc, dict):
                board_doc = pro_doc.get('board')
                if 'board' in pro_doc and not isinstance(board_doc, dict):
                    raise ValueError('.kicad_pro board must be an object')
                if isinstance(board_doc, dict):
                    ds_doc = board_doc.get('design_settings')
                    if isinstance(ds_doc, dict) and ds_doc.get('drc_exclusions'):
                        ds_doc['drc_exclusions'] = []
                        drc_pro_bytes = json.dumps(pro_doc).encode('utf-8')
        if drc_pro_bytes is not None:
            temporary.with_suffix('.kicad_pro').write_bytes(drc_pro_bytes)
        if dru_bytes is not None:
            temporary.with_suffix('.kicad_dru').write_bytes(dru_bytes)
            verify_native_rule_loading(temporary, drc_pro_bytes, dru_bytes, drc_timeout)
        before_dir = directory / 'before_drc'
        before_dir.mkdir()
        before_board = before_dir / Path(os.path.realpath(source)).name
        before_board.write_bytes(source.read_bytes())
        _copy_private_footprint_table(source, before_board)
        if drc_pro_bytes is not None:
            before_board.with_suffix('.kicad_pro').write_bytes(drc_pro_bytes)
        if dru_bytes is not None:
            before_board.with_suffix('.kicad_dru').write_bytes(dru_bytes)
        if needs_refill:
            before = native_violations(before_board, directory / 'before-drc.json',
                                       timeout=drc_timeout, refill_zones=True, save_board=True)
            after = native_violations(temporary, directory / 'after-drc.json',
                                      timeout=drc_timeout, refill_zones=True, save_board=True)
            saved = pcbnew.LoadBoard(str(temporary))
            if saved is None:
                raise NativeValidationError('KiCad could not reload the refilled candidate')
            saved.BuildConnectivity()
            if selected_names is not None:
                # load_supported rejects pre-existing teardrop zones, so every
                # saved teardrop here is copper created by the native refill.
                outside = {z.GetNetname() for z in _all_board_zones(saved)
                           if z.IsTeardropArea() and z.GetNetname() not in selected_names}
                if outside:
                    raise NativeValidationError(
                        'native refill added teardrop copper outside the --nets selection: '
                        + ', '.join(sorted(outside)))
        else:
            saved = pcbnew.LoadBoard(str(temporary))
            if saved is None:
                raise NativeValidationError('KiCad could not reload the saved candidate')
            saved.BuildConnectivity()
            before = native_violations(before_board, directory / 'before-drc.json', timeout=drc_timeout)
            after = native_violations(temporary, directory / 'after-drc.json', timeout=drc_timeout)
        introduced = (Counter(map(native_finding_key, after['violations']))
                      - Counter(map(native_finding_key, before['violations'])))
        if introduced:
            by_type = Counter()
            for finding, count in introduced.items():
                by_type[json.loads(finding)['type']] += count
            kinds = ', '.join(f'{name} ({by_type[name]})' for name in sorted(by_type))
            drc_failure = f'candidate introduces native DRC violations: {kinds}'
        try:
            _verify_saved_copper_nets(saved, expected_nets)
            _verify_fixed_net_ties(saved, req_doc, shift, saved_path=temporary)
        except NativeValidationError as exc:
            if introduced:
                raise NativeValidationError(f'{exc}. {drc_failure}') from exc
            raise
        _verify_added_copper_sizes(saved, {item['id'] for item in additions + added_vias},
                                   plan.get('diff_pairs', []), req_doc.get('routing_options'))
        try:
            _verify_saved_connectivity(saved, before_board, before, after, selected_names)
        except NativeOpenConnections:
            if refill_state is not None and has_copper_zones and after['unconnected_items']:
                _write_refill_feedback(saved, shift, introduced, after['unconnected_items'], refill_state, req_doc)
            raise
        if introduced:
            if refill_state is not None and has_copper_zones:
                _write_refill_feedback(saved, shift, introduced, [], refill_state, req_doc)
            raise NativeValidationError(drc_failure)
        pour_integrity_checked = False
        pour_integrity_passed = False
        if has_copper_zones:
            try:
                ref_pour = _extract_pour_facts(before_board)
                cand_pour = _extract_pour_facts(temporary)
                pour_ok, pour_failures = _compare_pour_facts(
                    ref_pour, cand_pour, area_loss_pct=pour_area_loss, min_spokes=pour_min_spokes
                )
            except NativeValidationError:
                raise
            except Exception as error:
                raise NativeValidationError(f'pour_integrity check failed: {error}') from error
            pour_integrity_checked = True
            pour_integrity_passed = pour_ok
            if not pour_ok:
                summary = '; '.join(
                    f"{f['kind']}:{f.get('pad') or f.get('net_layer')}" for f in pour_failures[:5]
                )
                raise NativeValidationError(f'pour_integrity failed: {summary}')
        if validation_report is not None:
            digest = hashlib.sha256()
            candidate_bytes = 0
            with temporary.open('rb') as stream:
                while chunk := stream.read(65536):
                    digest.update(chunk)
                    candidate_bytes += len(chunk)
            report_payload = {
                'schema': 'kicad-route/native-apply-report/1',
                'version': 1,
                'source_id': source_digest,
                'request_sha256': request_digest,
                'candidate_sha256': digest.hexdigest(),
                'candidate_bytes': candidate_bytes,
                'before_unconnected_count': len(before['unconnected_items']),
                'after_unconnected_count': len(after['unconnected_items']),
                'before_violation_count': len(before['violations']),
                'after_violation_count': len(after['violations']),
                'introduced_violation_count': sum(introduced.values()),
                'added_track_count': len(additions),
                'added_via_count': len(added_vias),
                'has_copper_zones': has_copper_zones,
                'pour_integrity_checked': pour_integrity_checked,
                'pour_integrity_passed': pour_integrity_passed,
                'kicad_version': str(pcbnew.Version()) if hasattr(pcbnew, 'Version') else 'unknown',
            }
        # Atomic create-if-absent: a concurrent writer's destination is preserved.
        os.link(temporary, destination)
        if validation_report is not None:
            write_request(report_payload, validation_report)


def _parse_object(data):
    def unique_keys(pairs):
        result = {}
        for key, value in pairs:
            if key in result:
                raise ValueError(f'duplicate JSON field: {key}')
            result[key] = value
        return result

    try:
        result = json.loads(data, object_pairs_hook=unique_keys)
    except RecursionError as error:
        raise ValueError('JSON input exceeds parser nesting capacity') from error
    if not isinstance(result, dict):
        raise ValueError('JSON input must be an object')
    return result


def read_object(path: Path):
    return _parse_object(read_bounded(path))


def write_request(result: dict, destination: Path):
    try:
        # Indentation grows quadratically with nesting before admission can run.
        body = json.dumps(result, separators=(',', ':')) + '\n'
    except RecursionError as error:
        raise ValueError('exported JSON exceeds encoder nesting capacity') from error
    # ensure_ascii's default makes every serialized character exactly one byte.
    if len(body) > MAX_DOCUMENT_BYTES:
        raise ValueError(f'exported JSON exceeds {MAX_DOCUMENT_BYTES} bytes')
    with tempfile.TemporaryDirectory(prefix=f'.{destination.stem}-', dir=destination.parent) as directory:
        temporary = Path(directory) / destination.name
        temporary.write_text(body, encoding='utf-8')
        os.link(temporary, destination)


def _reference_plane_measurement(board_path, b, sha, spec):
    # The fixed clearance expressions are unsupported by the native 2-D measurement.
    k = pcbnew
    clearance_rule = '\\(\\s*constraint\\s+(clearance|hole_clearance|physical_clearance|physical_hole_clearance)\\b'
    if (not isinstance(spec, dict) or spec.get('clearance_rule') != clearance_rule or
            any(type(spec.get(field)) not in (int, float) or not math.isfinite(spec[field]) or spec[field] < 0
                for field in ('extra_clearance_mm', 'tolerance_mm2')) or
            not all(isinstance(spec.get(field), list) and spec[field] and
                    all(isinstance(name, str) and name for name in spec[field]) for field in ('layers', 'rf_nets')) or
            not isinstance(spec.get('net'), str) or not isinstance(spec.get('scope'), str)):
        raise ValueError('invalid reference-plane measurement specification')
    ds = b.GetDesignSettings()
    layers = {k.LayerName(l): l for l in b.GetEnabledLayers().CuStack()}
    err, filler_err = k.FromMM(0.001), ds.m_MaxError
    extra = k.FromMM(spec['extra_clearance_mm'])
    problems, tracks, vias = [], [], []
    for rules in sorted(board_path.parent.glob('*.kicad_dru')):
        if re.search(clearance_rule, rules.read_text(errors='replace')):
            problems.append('custom clearance rules in ' + rules.name + ': the plane clearance is not evaluable')
    names = {str(n) for n in b.GetNetsByName().keys()}
    for net in [spec['net'], *spec['rf_nets']]:
        if net not in names:
            problems.append('net absent from the board: ' + net)
    fills, gaps = {}, {}
    for name in spec['layers']:
        if name not in layers:
            problems.append('reference layer not on the board: ' + name)
            continue
        layer, fill, gap = layers[name], k.SHAPE_POLY_SET(), None
        for z in b.Zones():
            if z.GetIsRuleArea() or z.GetNetname() != spec['net'] or not z.IsOnLayer(layer):
                continue
            if not z.IsFilled():
                problems.append('reference zone is not filled on ' + name)
            fill.BooleanAdd(z.GetFilledPolysList(layer))
            # The smallest zone clearance: a larger one would excuse more than one zone cut.
            own = z.GetOwnClearance(layer)
            gap = own if gap is None else min(gap, own)
        if gap is None:
            problems.append('no reference zone on ' + name)
        fills[name], gaps[name] = fill, gap or 0
    pads = [p for fp in b.GetFootprints() for p in fp.Pads() if p.GetNetname() in spec['rf_nets']]
    keeps = {}
    for name, layer in ((n, layers[n]) for n in fills):
        keep = k.SHAPE_POLY_SET()
        for p in pads:
            clear = max(gaps[name], p.GetOwnClearance(layer), ds.m_MinClearance)
            if p.FlashLayer(layer):
                p.TransformShapeToPolygon(keep, layer, clear + extra, filler_err, k.ERROR_OUTSIDE)
            if p.HasHole():
                # The lesser of the two clearances a hole may carry: never more than KiCad cut.
                hole = min(clear, ds.m_HoleClearance)
                p.TransformHoleToPolygon(keep, hole + extra, filler_err, k.ERROR_OUTSIDE)
        keeps[name] = keep
    for t in b.GetTracks():
        if t.GetNetname() not in spec['rf_nets']:
            continue
        if t.GetClass() == 'PCB_VIA':
            for name in spec['layers']:
                if name in layers and t.IsOnLayer(layers[name]):
                    vias.append({'uuid': t.m_Uuid.AsString(), 'net': t.GetNetname(), 'kind': 'PCB_VIA',
                                 'layers': [k.LayerName(t.TopLayer()), k.LayerName(t.BottomLayer())],
                                 'reference_layer': name, 'status': 'interrupted',
                                 'reason': 'RF via antipad through the reference plane'})
            continue
        if t.GetClass() not in ('PCB_TRACK', 'PCB_ARC'):
            continue
        for name in spec['layers']:
            rec = {'uuid': t.m_Uuid.AsString(), 'net': t.GetNetname(), 'kind': t.GetClass(),
                   'layer': k.LayerName(t.GetLayer()), 'reference_layer': name}
            if name not in fills:
                rec.update(status='unmeasured', reason='reference layer not on the board')
            elif rec['layer'] == name:
                rec.update(status='unmeasured', reason='RF track on its own reference layer')
            else:
                shape = k.SHAPE_POLY_SET()
                t.TransformShapeToPolygon(shape, t.GetLayer(), 0, err, k.ERROR_INSIDE)
                shape.BooleanSubtract(fills[name])
                shape.BooleanSubtract(keeps[name])
                area = shape.Area() / 1e12
                rec.update(uncovered_mm2=round(area, 6),
                           status='interrupted' if area > spec['tolerance_mm2'] else 'continuous')
            tracks.append(rec)
    return {'schema': 'agent-ee.reference-continuity/2', 'board_sha256': sha, 'kicad': k.Version(),
            'scope': spec['scope'], 'spec': spec, 'problems': problems, 'tracks': tracks, 'vias': vias}


def _layer_copper_inventory(board, sha):
    stack = list(board.GetEnabledLayers().CuStack())
    layers = [{'name': pcbnew.LayerName(layer)} for layer in stack]
    tracks, vias = [], []
    via_names = {pcbnew.VIATYPE_THROUGH: 'through', pcbnew.VIATYPE_BLIND: 'blind',
                 pcbnew.VIATYPE_BURIED: 'buried', pcbnew.VIATYPE_MICROVIA: 'micro'}
    for item in board.GetTracks():
        kind = item.GetClass()
        record = {'uuid': item_id(item), 'net': item.GetNetname()}
        if kind == 'PCB_VIA':
            diameters = {pcbnew.LayerName(layer): int(item.GetWidth(layer))
                         for layer in stack if item.IsOnLayer(layer)}
            top, bottom = pcbnew.LayerName(item.TopLayer()), pcbnew.LayerName(item.BottomLayer())
            record.update(layers=[top, bottom], position=point(item.GetPosition()),
                          via_type=via_names.get(item.GetViaType(), 'unknown'),
                          diameter=diameters[top], drill=int(item.GetDrillValue()))
            if len(set(diameters.values())) > 1:
                record['diameters_by_layer'] = diameters
            vias.append(record)
        elif kind in ('PCB_TRACK', 'PCB_ARC'):
            record.update(kind='arc' if kind == 'PCB_ARC' else 'segment', layer=pcbnew.LayerName(item.GetLayer()),
                          width=int(item.GetWidth()), start=point(item.GetStart()), end=point(item.GetEnd()))
            if kind == 'PCB_ARC':
                record['mid'] = point(item.GetMid())
            tracks.append(record)
        else:
            raise NativeValidationError(f'cannot measure native copper item {kind}')
    return {'sha256': sha, 'copper_layers': layers,
            'tracks': sorted(tracks, key=lambda t: t['uuid']), 'vias': sorted(vias, key=lambda v: v['uuid'])}


def measure_layer_policy(source, candidate, area_loss, reference):
    """Read the two saved boards under the original project rules without refilling or writing either."""
    if not math.isfinite(area_loss) or area_loss < 0:
        raise ValueError('pour area-loss limit must be nonnegative and finite')
    candidate_data = read_bounded(candidate)
    with source_snapshot(source) as original, tempfile.TemporaryDirectory(prefix='kicad-route-policy-') as tmp:
        other = (Path(tmp) / candidate.name).with_suffix('.kicad_pcb')
        other.write_bytes(candidate_data)
        for suffix in ('.kicad_pro', '.kicad_dru'):
            snapshot_sidecar = original.with_suffix(suffix)
            if snapshot_sidecar.is_file():
                other.with_suffix(suffix).write_bytes(snapshot_sidecar.read_bytes())
        before, after = pcbnew.LoadBoard(str(original)), pcbnew.LoadBoard(str(other))
        if before is None or after is None:
            raise NativeValidationError('KiCad could not reload the boards for layer-policy measurements')
        ref_sha = hashlib.sha256(read_bounded(original)).hexdigest()
        cand_sha = hashlib.sha256(candidate_data).hexdigest()
        ref, cand = _extract_pour_facts(original, before), _extract_pour_facts(other, after)
        ok, violations = _compare_pour_facts(ref, cand, area_loss_pct=area_loss)
        result = {'source': _layer_copper_inventory(before, ref_sha),
                  'candidate': _layer_copper_inventory(after, cand_sha),
                  'sidecars': {s: hashlib.sha256(original.with_suffix(s).read_bytes()).hexdigest()
                               for s in ('.kicad_pro', '.kicad_dru') if original.with_suffix(s).is_file()},
                  'preservation': [{'check': 'pour_integrity', 'status': 'PASS' if ok else 'FAIL', 'detail': violations}],
                  'pour': {'area_loss_limit_pct': area_loss, 'layers': list(_pour_area_rows(ref, cand))}}
        if reference is not None:
            result['reference'] = _reference_plane_measurement(other, after, cand_sha, reference)
        return result


def _load_saved_pour_board(path: Path, data: bytes):
    """Load KiCad 10's just-saved fills in the private pour worker.

    The general scripting loader builds a connectivity graph and initializes
    the editor's rule engine. Here the CLI has already run DRC, the fill
    polygons are serialized, and the worker builds its own contact graph.
    A removed annulus can depend on KiCad connectivity. Leave those boards,
    custom rules and unknown formats to the general loader.
    """
    project = path.with_suffix('.kicad_pro').absolute()
    if (not data.startswith(b'(kicad_pcb\n')
            or b'(generator_version "10.0")' not in data[:256]
            or not project.is_file() or path.with_suffix('.kicad_dru').exists()):
        return None
    try:
        if pcbnew.GetMajorMinorVersion() != '10.0':
            return None
        manager = pcbnew.GetSettingsManager()
        if manager.GetProject(str(project)) is not None:
            return None
        reader = pcbnew.PCB_IO_KICAD_SEXPR()
        board = reader.LoadBoard(str(path), None)
        keep = pcbnew.UNCONNECTED_LAYER_MODE_KEEP_ALL
        if (board is None or any(p.GetUnconnectedLayerMode() != keep for p in board.GetPads())
                or any(isinstance(v, pcbnew.PCB_VIA) and v.Padstack().UnconnectedLayerMode() != keep
                       for v in board.GetTracks())):
            return None
        if not manager.LoadProject(str(project), False):
            return None
        context = manager.GetProject(str(project))
        if context is None:
            return None
        # SetProject reads BOARD_DESIGN_SETTINGS, including m_MaxError.
        board.SetProject(context)
        board.BuildListOfNets()
        board.SynchronizeNetsAndNetClasses(True)
        return board
    except (AttributeError, TypeError, RuntimeError):
        return None


def pour_facts(before_board: Path, candidate_board: Path | None, *,
               pour_area_loss: float | None = None,
               pour_min_spokes: int | None = None, prior_board: Path | None = None) -> dict:
    """Check the original rules and optionally preserve an already validated layout."""
    if pour_area_loss is not None and (not math.isfinite(pour_area_loss) or not 0.0 <= pour_area_loss <= 100.0):
        raise ValueError('pour area loss percentage must be finite and in 0..=100')
    if pour_min_spokes is not None and (type(pour_min_spokes) is not int or not 0 <= pour_min_spokes <= 16):
        raise ValueError('pour min spokes must be an integer in 0..=16')
    if candidate_board is None and sys.stdin.buffer.read(1) != b'R':
        raise NativeValidationError('missing refilled reference signal')
    worker = candidate_board is None
    tile_cache = (_PourTileCache() if getattr(pcbnew, 'GetMajorMinorVersion', lambda: '')() == '10.0'
                  else None)

    def extract(board_path, reference_pads=None):
        data = read_bounded(board_path)
        loaded = _load_saved_pour_board(board_path, data) if worker else None
        # A first route may have connected thermals that were originally
        # isolated. Measure the replacement against both sets of contacts.
        return _extract_pour_facts(board_path, loaded,
                                   pad_checks_only=pour_area_loss is None and prior_board is None,
                                   comparison_only=prior_board is None, reference_pads=reference_pads,
                                   tile_cache=tile_cache)

    ref_pour = extract(before_board)
    prior = extract(prior_board) if prior_board is not None else None
    if candidate_board is None:
        # The Rust parent releases the selected saved candidate after DRC.
        # It sends a path only, never precomputed validation or facts.
        raw_path = sys.stdin.buffer.read(65537)
        if not raw_path or len(raw_path) > 65536 or b'\0' in raw_path:
            raise NativeValidationError('missing or invalid refilled candidate path')
        candidate_board = Path(os.fsdecode(raw_path))
    cand_pour = extract(candidate_board, ref_pour['pads'])
    pour_ok, pour_failures = _compare_pour_facts(
        ref_pour, cand_pour, area_loss_pct=pour_area_loss, min_spokes=pour_min_spokes
    )
    if prior is not None:
        kept, changes = _compare_pour_facts(prior, cand_pour, area_loss_pct=0,
                                            min_spokes=pour_min_spokes, preserve_spokes=True)
        return {'passed': bool(pour_ok and kept), 'failures': pour_failures + changes,
                'preserved_prior': kept}
    return {'passed': bool(pour_ok), 'failures': pour_failures}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    export = sub.add_parser('export')
    export.add_argument('board', type=Path)
    export.add_argument('output', type=Path)
    export.add_argument('--rules', type=Path, default=None)
    export.add_argument('--project', type=Path, default=None)
    export.add_argument('--max-expansions', type=int, default=100000)
    export.add_argument('--limits', type=Path,
                        help='optional Rust resource limits JSON; Rust validates policy and defaults')
    export.add_argument('--original-source', type=Path, default=None,
                        help='optional original source board path for sidecar checks before snapshotting')
    apply = sub.add_parser('apply')
    apply.add_argument('board', type=Path)
    apply.add_argument('plan', type=Path)
    apply.add_argument('output', type=Path)
    apply.add_argument('--request', type=Path, required=True,
                       help='exact retained request JSON passed to the Rust engine')
    for command in (export, apply):
        command.add_argument('--footprint-publication', type=Path, nargs=3,
                             metavar=('SOURCE_DIR', 'DEST_DIR', 'STAGED_TABLE'),
                             help='prepare or grade the footprint table for the final project directory')
    apply.add_argument('--original-source', type=Path, default=None,
                       help='optional original source board path for sidecar checks before snapshotting')
    apply.add_argument('--drc-timeout', type=float, default=30.0,
                       help='timeout in seconds for each native KiCad DRC invocation')
    apply.add_argument('--refill-state', type=Path, default=None,
                       help='save measured copper polygons if a refill leaves open connections')
    apply.add_argument('--validation-report', type=Path, default=None,
                       help='optional atomic output path for native apply validation metadata')
    apply.add_argument('--pour-area-loss', type=float, default=None,
                       help='fail pour_integrity if any net/layer loses more than PCT percent fill area')
    apply.add_argument('--pour-min-spokes', type=int, default=None,
                       help='tighten minimum thermal spoke requirement to max(board_min, N)')
    measure = sub.add_parser('measure-layer-policy', help='inspect saved copper and filled zones under the source project rules')
    measure.add_argument('source', type=Path)
    measure.add_argument('candidate', type=Path)
    measure.add_argument('output', type=Path)
    measure.add_argument('--pour-area-loss', type=float, required=True)
    measure.add_argument('--reference-spec', type=json.loads)
    pour = sub.add_parser('pour-facts', help='compare pour integrity across two already-refilled boards')
    pour.add_argument('before', type=Path)
    pour.add_argument('candidate', type=Path)
    pour.add_argument('output', type=Path)
    pour.add_argument('--wait-for-boards', action='store_true', help=argparse.SUPPRESS)
    pour.add_argument('--prior-board', type=Path, help=argparse.SUPPRESS)
    pour.add_argument('--pour-area-loss', type=float, default=None,
                      help='fail pour_integrity if any net/layer loses more than PCT percent fill area')
    pour.add_argument('--pour-min-spokes', type=int, default=None,
                      help='tighten minimum thermal spoke requirement to max(board_min, N)')
    args = parser.parse_args()
    try:
        if args.command == 'export':
            limits = read_object(args.limits) if args.limits is not None else None
            rules_obj = read_object(args.rules) if args.rules is not None else None
            result = export_board(args.board, rules_obj, args.max_expansions, limits,
                                  original_source=args.original_source,
                                  project_path=args.project, footprint_publication=args.footprint_publication)
            write_request(result, args.output)
        elif args.command == 'measure-layer-policy':
            facts = measure_layer_policy(args.source, args.candidate, args.pour_area_loss, args.reference_spec)
            write_request(facts, args.output)
        elif args.command == 'pour-facts':
            if os.path.lexists(args.output):
                raise FileExistsError(f'pour-facts output already exists: {args.output}')
            facts = pour_facts(args.before, None if args.wait_for_boards else args.candidate,
                               pour_area_loss=args.pour_area_loss,
                               pour_min_spokes=args.pour_min_spokes, prior_board=args.prior_board)
            write_request(facts, args.output)
        else:
            apply_plan(args.board, read_object(args.plan), args.output,
                       expected_request=read_bounded(args.request),
                       original_source=args.original_source,
                       drc_timeout=args.drc_timeout,
                       validation_report=args.validation_report, refill_state=args.refill_state,
                       pour_area_loss=args.pour_area_loss,
                       pour_min_spokes=args.pour_min_spokes, footprint_publication=args.footprint_publication)
    except (UnsupportedBoard, NativeValidationError, FileExistsError, OSError, ValueError) as error:
        if isinstance(error, UnsupportedBoard):
            status = 'unsupported'
        elif isinstance(error, NativeValidationError):
            status = 'native_validation_failed'
        elif isinstance(error, FileExistsError):
            status = 'output_exists'
        elif isinstance(error, OSError):
            status = 'io_error'
        else:
            status = 'invalid'
        print(json.dumps({'status': status, 'reason': str(error)}), file=sys.stderr)
        return 2
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
