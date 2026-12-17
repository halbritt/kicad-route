"""Validate and edit a disposable repair board using the original design as authority."""
import json
from pathlib import Path
import sys
import tempfile

import pcbnew

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src/kicad_route/kicad"))
from remove_owned import copper_trees, nontrack_tree
from facts import find


def normalize(board, path):
    if not pcbnew.SaveBoard(str(path), board, aSkipSettings=True):
        raise OSError(f"cannot serialize {path}")


def property_ids(nodes):
    for node in nodes:
        if node[0] == "footprint":
            footprint = find(node, "uuid")[1]
            for index, field in enumerate(node):
                if isinstance(field, list) and field[0] == "property":
                    if uid := find(field, "uuid"):
                        yield (footprint, index, field[1]), uid


def design(path):
    # KiCad regenerates teardrops and pour fill polygons after copper edits.
    # The user-defined zone outline, settings and pad teardrop settings remain exact.
    result = []
    for serialized in nontrack_tree(path):
        node = json.loads(serialized)
        if node[0] == "zone":
            if find(find(node, "attr") or [], "teardrop"):
                continue
            node = [v for v in node if not isinstance(v, list) or v[0] != "filled_polygon"]
        result.append(node)
    return result


def same_design(original, left, right, control):
    expected, actual = design(left), design(right)
    if expected == actual:
        return True
    # Loading an older file can synthesize footprint fields with a new UUID
    # on each load. Only reconcile IDs proven unstable by a second source
    # load. Keep the field itself, its position and all stable IDs exact.
    normalize(pcbnew.LoadBoard(str(original)), control)
    repeat = dict(property_ids(design(control)))
    source = dict(property_ids(expected))
    for key, uid in property_ids(actual):
        if key in source and key in repeat and source[key] != repeat[key]:
            uid[1] = source[key][1]
    return sorted(map(json.dumps, expected)) == sorted(map(json.dumps, actual))


def prepare(original, candidate, output, net, endpoint, lift, offending=()):
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        left, right = (Path(tmp) / name for name in ("original.kicad_pcb", "candidate.kicad_pcb"))
        normalize(pcbnew.LoadBoard(str(original)), left)
        board = pcbnew.LoadBoard(str(candidate))
        normalize(board, right)
        source, tracks = copper_trees(left), copper_trees(right)
        if not same_design(original, left, right, Path(tmp) / "control.kicad_pcb"):
            raise ValueError("candidate changed the original board design")
        if any(tracks.get(uid) != value for uid, value in source.items()):
            raise ValueError("candidate removed or altered original copper")
        removed = []
        if offending:
            ids = set(offending) - source.keys()
            for obj in list(board.GetTracks()):
                uid = obj.m_Uuid.AsString()
                if uid in ids and not obj.IsLocked():
                    removed.append({"uuid": uid, "net": obj.GetNetname()})
                    board.Delete(obj)
        if lift and endpoint:
            point = pcbnew.VECTOR2I(*(pcbnew.FromMM(float(endpoint[k])) for k in ("x", "y")))
            ranked = []
            for obj in board.GetTracks():
                uid = obj.m_Uuid.AsString()
                if uid in source or obj.IsLocked() or obj.GetNetname() == net:
                    continue
                # HitTest is native for arcs, vias and straight tracks and includes
                # the copper width. GetEffectiveShape exposes a transient SWIG owner.
                low, high = -1, int((obj.GetPosition() - point).EuclideanNorm()) + 1
                while high - low > 1:
                    mid = (low + high) // 2
                    if obj.HitTest(point, mid):
                        high = mid
                    else:
                        low = mid
                ranked.append((high, uid, obj))
            for _, uid, obj in sorted(ranked)[:lift]:
                removed.append({"uuid": uid, "net": obj.GetNetname()})
                board.Delete(obj)
        normalize(board, output)
        return removed


if __name__ == "__main__":
    orig, board, out = map(Path, sys.argv[1:4])
    print(json.dumps(prepare(orig, board, out, *json.loads(sys.argv[4]))))
