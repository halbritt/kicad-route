"""Independent KiCad audit of copper drawings on an original and a routed board."""

import argparse
import hashlib
from itertools import chain
import json
from pathlib import Path
import tempfile

import pcbnew

from .rsi_repair_board import design, find, normalize


def _items(board):
    for item in board.GetDrawings():
        yield item, None
    for footprint in board.GetFootprints():
        # KiCad serializes footprint artwork in local coordinates.
        pose = (footprint.m_Uuid.AsString(), tuple(footprint.GetPosition()),
                footprint.GetOrientationDegrees(), int(footprint.GetLayer()))
        for item in chain(footprint.GraphicalItems(), footprint.GetFields()):
            yield item, pose


def _index(board):
    drawings = {}
    for item, owner in _items(board):
        uid = item.m_Uuid.AsString()
        if uid in drawings:
            raise ValueError(f"duplicate drawing UUID {uid}")
        drawings[uid] = {
            "copper": bool(item.IsOnCopperLayer()),
            "layer": pcbnew.LayerName(item.GetLayer()),
            "kind": item.GetClass(),
            "owner": owner,
        }
        if drawings[uid]["copper"]:
            # Literal text can be unchanged while a footprint reference or
            # value expands to a different inscription.
            if isinstance(item, pcbnew.EDA_TEXT):
                drawings[uid]["shown_text"] = item.GetShownText(False)
            elif hasattr(item, "GetCells"):
                drawings[uid]["shown_text"] = [cell.GetShownText(False) for cell in item.GetCells()]
    return drawings


def _objects(nodes):
    for node in nodes:
        yield node
        if node[0] == "footprint":
            yield from (part for part in node if isinstance(part, list))


def _snapshot(path, saved):
    board = pcbnew.LoadBoard(str(path))
    if not board:
        raise ValueError("KiCad could not load board")
    index = _index(board)
    copper = {uid for uid, item in index.items() if item["copper"]}
    if not copper:
        return index

    # Older inputs can generate a fresh UUID on every load. Such a file
    # cannot support an identity claim, even when both paths are identical.
    control = _index(pcbnew.LoadBoard(str(path)))
    if copper != {uid for uid, item in control.items() if item["copper"]}:
        raise ValueError("unstable copper artwork identities on repeated load")
    # Normalize both sides with the same KiCad writer, including the untouched
    # input. Compare complete objects so equal bounds cannot hide a changed
    # glyph, stroke, arc midpoint, polygon vertex, net or text box.
    normalize(board, saved)
    pending = copper.copy()
    for node in _objects(design(saved)):
        identity = find(node, "uuid")
        if not identity or identity[1] not in copper:
            continue
        uid = identity[1]
        if uid not in pending:
            raise ValueError(f"duplicate saved copper artwork UUID {uid}")
        pending.remove(uid)
        index[uid]["object"] = node
    if pending:
        raise ValueError("KiCad save lost copper artwork identities")
    return index


def _digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def audit(original, routed):
    """Return a separate preservation report. Never write to either input."""
    hashes = [_digest(path) for path in (original, routed)]
    with tempfile.TemporaryDirectory() as tmp:
        before = _snapshot(original, Path(tmp) / "original.kicad_pcb")
        after = _snapshot(routed, Path(tmp) / "routed.kicad_pcb")
    if hashes != [_digest(path) for path in (original, routed)]:
        raise RuntimeError("audit input changed while reading")

    changes = []
    for uid in sorted(before.keys() | after.keys()):
        old, new = before.get(uid, {}), after.get(uid, {})
        if not (old.get("copper") or new.get("copper")):
            continue
        if old == new:
            continue
        if not old or not new:
            fields = ["removed" if old else "added"]
        else:
            fields = [k for k in ("kind", "layer", "owner", "object")
                      if k in old and k in new and old[k] != new[k]]
            if not fields and old.get("shown_text") != new.get("shown_text"):
                fields = ["shown_text"]
        changes.append({"uuid": uid, "changes": fields,
                        "from": old.get("layer"), "to": new.get("layer")})
    return {
        "kicad": pcbnew.GetBuildVersion(),
        "original_sha256": hashes[0], "routed_sha256": hashes[1],
        "original_count": sum(item["copper"] for item in before.values()),
        "routed_count": sum(item["copper"] for item in after.values()),
        "preserved": not changes, "differences": changes,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("original", type=Path)
    parser.add_argument("routed", type=Path)
    args = parser.parse_args()
    try:
        report = audit(args.original, args.routed)
    except (OSError, RuntimeError, ValueError) as error:
        parser.error(str(error))
    print(json.dumps(report, indent=2))
    return 0 if report["preserved"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
