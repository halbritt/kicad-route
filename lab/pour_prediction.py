"""Offline comparison of a geometric pour-cut forecast with a native refill.

The inputs are three private snapshots of the same job. The original and result
must be saved by KiCad after refill. The draft is the serialized candidate,
before refill. No geometry or decision flows back into the router.
"""
import argparse
from collections import Counter
import json
from pathlib import Path
import time

import pcbnew as k


def _zones(board):
    return {z.m_Uuid.AsString(): z for z in board.Zones()
            if not z.GetIsRuleArea() and not z.IsTeardropArea() and z.GetNetCode() > 0}


def _copper(board):
    return {t.m_Uuid.AsString(): (t.GetClass(), t.GetNetname(), t.GetLayerSet().FmtHex(),
                                  t.GetStart().x, t.GetStart().y, t.GetEnd().x, t.GetEnd().y,
                                  tuple(t.GetWidth(layer) for layer in t.GetLayerSet().CuStack())
                                  if isinstance(t, k.PCB_VIA) else t.GetWidth(),
                                  t.GetDrillValue() if isinstance(t, k.PCB_VIA) else None)
            for t in board.GetTracks()}


def _components(fill):
    """KiCad stores holes linked to their outline by coincident edges."""
    contour = k.SHAPE_POLY_SET(fill)
    contour.Unfracture()
    return [contour.Subset(i, i + 1) for i in range(contour.OutlineCount())]


def _split(source, pieces, min_area):
    hits = 0
    for piece in pieces:
        overlap = k.SHAPE_POLY_SET()
        overlap.BooleanIntersection(source, piece)
        if overlap.Area() >= min_area:
            hits += 1
            if hits == 2:
                return True
    return False


def _predict(zone, layer, copper, settings):
    """Cut original filled copper by foreign tracks and via antipads.

    Use the project's baseline clearances and round openings narrower than
    the pour minimum width. This estimate does not resolve custom conditions,
    thermal regeneration, or KiCad's island removal policy.
    """
    obstacles = k.SHAPE_POLY_SET()
    for item in copper:
        if not item.IsOnLayer(layer) or item.GetNetname() == zone.GetNetname():
            continue
        clearance = max(zone.GetOwnClearance(layer), item.GetOwnClearance(layer),
                        settings.m_MinClearance)
        item.TransformShapeToPolygon(obstacles, layer, clearance,
                                     settings.m_MaxError, k.ERROR_OUTSIDE)
    fill = k.SHAPE_POLY_SET(zone.GetFilledPolysList(layer))
    fill.Unfracture()
    if obstacles.IsEmpty():
        return _components(fill)
    obstacles.Simplify()
    fill.BooleanSubtract(obstacles)
    radius = zone.GetMinThickness() // 2
    if radius:
        corner = k.CORNER_STRATEGY_ROUND_ALL_CORNERS
        fill.Deflate(radius, corner, settings.m_MaxError)
        fill.Inflate(radius, corner, settings.m_MaxError)
    return _components(fill)


def compare(original, draft, result):
    started = time.monotonic()
    boards = [k.LoadBoard(str(path)) for path in (original, draft, result)]
    if not all(boards):
        raise ValueError('cannot load a board snapshot')
    before, candidate, after = boards
    zones, proposed, refilled = map(_zones, boards)
    if zones.keys() != proposed.keys() or zones.keys() != refilled.keys():
        raise ValueError('snapshot zones differ')
    existing = _copper(before)
    serialized = _copper(candidate)
    if not existing.items() <= serialized.items() or serialized != _copper(after):
        raise ValueError('incomparable copper snapshots')
    tracks = {t.m_Uuid.AsString(): t for t in candidate.GetTracks()}
    generated = [t for uid, t in tracks.items() if uid not in existing]
    rows = []
    for uid, zone in sorted(zones.items()):
        if not zone.IsFilled() or not refilled[uid].IsFilled():
            raise ValueError('original and result must contain saved native fills')
        for other in (proposed[uid], refilled[uid]):
            if (zone.GetNetname(), zone.GetLayerSet().FmtHex()) != (
                    other.GetNetname(), other.GetLayerSet().FmtHex()):
                raise ValueError('snapshot zone changed layers or net')
        for layer in zone.GetLayerSet().CuStack():
            if not zone.HasFilledPolysForLayer(layer):
                continue
            source = _components(zone.GetFilledPolysList(layer))
            predicted = _predict(zone, layer, generated, candidate.GetDesignSettings())
            measured = (_components(refilled[uid].GetFilledPolysList(layer))
                        if refilled[uid].HasFilledPolysForLayer(layer) else [])
            # Ignore numeric edge slivers shorter than the polygon approximation error.
            min_area = max(1, candidate.GetDesignSettings().m_MaxError ** 2)
            for i, polygon in enumerate(source):
                forecast = _split(polygon, predicted, min_area)
                actual = _split(polygon, measured, min_area)
                rows.append(dict(zone=uid, layer=k.LayerName(layer), contour=i,
                                 predicted=forecast, measured=actual,
                                 outcome=('true' if forecast == actual else 'false') +
                                         ('_positive' if forecast else '_negative')))
    if not rows:
        raise ValueError('original has no measurable saved fill')
    return dict(kicad=k.GetBuildVersion(), elapsed_ms=round((time.monotonic() - started) * 1000),
                counts=dict(Counter(row['outcome'] for row in rows)), contours=rows)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ('original', 'draft', 'result'):
        parser.add_argument(arg, type=Path)
    args = parser.parse_args()
    print(json.dumps(compare(args.original, args.draft, args.result), indent=2))


if __name__ == '__main__':
    main()
