#!/usr/bin/env python3
"""Extract the engineering content of a KiCad board as JSON, for preservation checks.

    facts.py BOARD.kicad_pcb OUT.json

Runs with a Python that can import KiCad's `pcbnew` (normally
/usr/bin/python3). Everything is read through KiCad's own loader, so two boards
that serialise differently but mean the same thing produce the same facts. All
lengths are integer nanometres (KiCad internal units); angles are degrees.

The project rules (.kicad_pro, .kicad_dru) are compared as files by kicad_route.cli;
this script covers what lives in the board: outline, layers, stackup, setup,
footprints and pads, nets and their resolved net classes (track, via and microvia
sizes), zones and rule areas, tracks/arcs/vias (with lock state; arc endpoints in
canonical order) and other copper graphics (shapes, and text/other items with their
content, position and bounding box).
"""
import hashlib
import json
import re
import sys
from pathlib import Path


def sexpr(text, quoted=None):
    """Minimal s-expression reader: nested lists of atoms (strings keep quotes off)."""
    tokens = re.findall(r'"(?:\\.|[^"\\])*"|\(|\)|[^\s()"]+', text)
    stack, cur = [], []
    for t in tokens:
        if t == "(":
            stack.append(cur)
            cur = []
        elif t == ")":
            done, cur = cur, stack.pop()
            cur.append(done)
        else:
            cur.append((quoted(t) if quoted else t[1:-1]) if t.startswith('"') else t)
    return cur


def find(node, key):
    for child in node:
        if isinstance(child, list) and child and child[0] == key:
            return child
    return None


# A string, an opening parenthesis with the keyword after it, or a closing parenthesis.
_TOKEN = re.compile(r'"(?:\\.|[^"\\])*"|\(\s*([^\s()"]*)|\)')


def setup_block(text):
    """The board's (setup ...) section as a tree, minus volatile/non-engineering keys.

    Found by a quote-aware parenthesis scan for the first `(setup` directly inside
    the top-level `(kicad_pcb ...)`, so indentation (tabs, spaces, none) and parentheses
    inside strings do not matter. None when there is no such block or the file does
    not balance: kicad_route.cli then fails the setup and stackup checks (fail closed).
    """
    depth, start = 0, None
    for m in _TOKEN.finditer(text):
        tok = m.group(0)
        if tok[0] == '"':
            continue
        if tok[0] == "(":
            depth += 1
            if depth == 2 and start is None and m.group(1) == "setup":
                start = m.start()
            continue
        depth -= 1
        if depth < 0:
            return None
        if depth == 1 and start is not None:
            tree = sexpr(text[start:m.end()])[0]
            # plot parameters are output settings, not engineering constraints
            return [c for c in tree if not (isinstance(c, list) and c and c[0] == "pcbplotparams")]
    return None


def _keyed(items, label):
    """Keep repeated labels stable when KiCad changes the order on save."""
    groups = {}
    for item in items:
        groups.setdefault(label(item), []).append(item)
    # A literal apostrophe can be part of a number or reference. Reserve
    # all original labels before allocating suffixes or filtering by net.
    reserved = set(groups)
    for key, group in sorted(groups.items()):
        if len(group) > 1:
            group.sort(key=lambda item: item.m_Uuid.AsString())
        for index, item in enumerate(group):
            if index:
                while key in reserved:
                    key += "'"
                reserved.add(key)
            yield key, item


def keyed_footprints(board):
    return _keyed(board.GetFootprints(), lambda fp: fp.GetReference())


def keyed_pads(footprint):
    def label(pad):
        return pad.GetNumber() or f"<unnumbered@{pad.GetPosition().x},{pad.GetPosition().y}>"

    return _keyed(footprint.Pads(), label)


def main(board_path, out_path):
    import pcbnew

    board_path = Path(board_path)
    board = pcbnew.LoadBoard(str(board_path))
    text = board_path.read_text()

    def xy(v):
        return [int(v.x), int(v.y)]

    def layer_name(layer):
        return board.GetLayerName(layer)

    def layer_names(lset):
        return sorted(board.GetLayerName(l) for l in lset.Seq())

    facts = {"kicad_version": pcbnew.GetBuildVersion(), "board": board_path.name}
    VIA_TYPES = {pcbnew.VIATYPE_THROUGH: "through", pcbnew.VIATYPE_BLIND: "blind",
                 pcbnew.VIATYPE_BURIED: "buried", pcbnew.VIATYPE_MICROVIA: "micro"}

    enabled = board.GetEnabledLayers()
    facts["copper_layer_count"] = board.GetCopperLayerCount()
    facts["enabled_layers"] = layer_names(enabled)
    facts["copper_layers"] = [{"name": board.GetLayerName(l), "type": int(board.GetLayerType(l))}
                              for l in enabled.CuStack()]
    setup = setup_block(text)
    facts["stackup"] = find(setup, "stackup") if setup else None
    facts["setup"] = [c for c in setup if not (isinstance(c, list) and c and c[0] == "stackup")] if setup else None

    # Board outline: every Edge.Cuts shape, board-level and footprint-owned.
    outline = []

    def shape_record(s):
        rec = {"shape": s.ShowShape(), "layer": layer_name(s.GetLayer()), "width": int(s.GetWidth())}
        st = s.GetShape()
        if st == pcbnew.SHAPE_T_POLY:
            poly = s.GetPolyShape()
            rec["points"] = [[int(poly.CVertex(i).x), int(poly.CVertex(i).y)] for i in range(poly.TotalVertices())]
        elif st == pcbnew.SHAPE_T_CIRCLE:
            rec.update(center=xy(s.GetCenter()), radius=int(s.GetRadius()))
        elif st == pcbnew.SHAPE_T_ARC:
            rec.update(start=xy(s.GetStart()), mid=xy(s.GetArcMid()), end=xy(s.GetEnd()))
        else:
            ends = sorted([xy(s.GetStart()), xy(s.GetEnd())])
            rec.update(start=ends[0], end=ends[1])
        return rec

    def text_record(t):
        """What an EDA_TEXT says and where: content, anchor, angle, size, stroke, style."""
        size = t.GetTextSize()
        return {"text": t.GetText(), "text_position": xy(t.GetTextPos()),
                "text_angle": round(t.GetTextAngleDegrees(), 6), "text_size": [int(size.x), int(size.y)],
                "text_thickness": int(t.GetTextThickness()), "mirrored": bool(t.IsMirrored()),
                "knockout": bool(t.IsKnockout()) if hasattr(t, "IsKnockout") else None,
                "bold": bool(t.IsBold()), "italic": bool(t.IsItalic()), "font": t.GetFontName(),
                "justify": [int(t.GetHorizJustify()), int(t.GetVertJustify())]}

    def item_record(d):
        """A copper item that is not a plain shape (text, table, dimension, barcode, ...):
        its class, layer, position and bounding box, plus the text it carries."""
        box = d.GetBoundingBox()
        rec = {"class": d.GetClass(), "layer": layer_name(d.GetLayer()), "position": xy(d.GetPosition()),
               "bbox": [int(box.GetX()), int(box.GetY()), int(box.GetWidth()), int(box.GetHeight())]}
        if isinstance(d, pcbnew.EDA_TEXT):
            rec.update(text_record(d))
        if hasattr(d, "GetCells"):  # PCB_TABLE: every cell's text
            rec["cells"] = [text_record(c) for c in d.GetCells()]
        return rec

    copper_graphics = []
    for d in board.GetDrawings():
        if not isinstance(d, pcbnew.PCB_SHAPE):
            if d.IsOnCopperLayer():
                copper_graphics.append(item_record(d))
            continue
        if d.GetLayer() == pcbnew.Edge_Cuts:
            outline.append(shape_record(d))
        elif d.IsOnCopperLayer():
            rec = shape_record(d)
            rec["net"] = d.GetNetname()
            if isinstance(d, pcbnew.EDA_TEXT):  # PCB_TEXTBOX is a shape that carries text
                rec.update(text_record(d), **{"class": d.GetClass()})
            copper_graphics.append(rec)
    footprints = {}
    for ref, fp in keyed_footprints(board):
        for item in fp.GraphicalItems():
            if isinstance(item, pcbnew.PCB_SHAPE) and item.GetLayer() == pcbnew.Edge_Cuts:
                rec = shape_record(item)
                rec["footprint"] = ref
                outline.append(rec)
        pads = {}
        for key, pad in keyed_pads(fp):
            pads[key] = {
                "number": pad.GetNumber(), "position": xy(pad.GetPosition()), "net": pad.GetNetname(),
                "size": xy(pad.GetSize(pcbnew.F_Cu)) if hasattr(pad, "GetSize") else None,
                "drill": xy(pad.GetDrillSize()), "attribute": int(pad.GetAttribute()),
                "layers": layer_names(pad.GetLayerSet()),
            }
        footprints[ref] = {
            "reference": fp.GetReference(),
            "fpid": fp.GetFPIDAsString(), "value": fp.GetValue(),
            "position": xy(fp.GetPosition()), "orientation": round(fp.GetOrientationDegrees(), 6),
            "layer": layer_name(fp.GetLayer()), "locked": bool(fp.IsLocked()),
            "path": fp.GetPath().AsString(), "pads": dict(sorted(pads.items())),
        }
    facts["outline"] = sorted(outline, key=lambda r: json.dumps(r, sort_keys=True))
    facts["copper_graphics"] = sorted(copper_graphics, key=lambda r: json.dumps(r, sort_keys=True))
    facts["footprints"] = dict(sorted(footprints.items()))

    # Conservative routing obstacles for copper artwork the s-expression parser does
    # not draw itself: text, text boxes, footprint fields, dimensions, tables and
    # barcodes. The bounds come from KiCad's own renderer, including rotation,
    # alignment, mirroring and knockout. `copper_layer` is KiCad's canonical layer
    # name (F.Cu, In1.Cu, ...): `layer` follows the board's own layer names, which a
    # design may rename (a board whose F.Cu is called "top_copper" is ordinary).
    text_items = list(board.GetDrawings())
    for fp in board.GetFootprints():
        text_items.extend(fp.GraphicalItems())
        text_items.extend(fp.GetFields())
    routing_text = {}
    for item in text_items:
        if not item.IsOnCopperLayer():
            continue
        is_text = isinstance(item, pcbnew.EDA_TEXT)
        if isinstance(item, pcbnew.PCB_SHAPE) and not is_text:
            continue  # plain shapes are read from the board file by the router
        if is_text and not item.IsVisible():
            continue  # a hidden field is not copper
        rec = item_record(item)
        rec['uuid'] = item.m_Uuid.AsString()
        rec['copper_layer'] = pcbnew.LayerName(item.GetLayer())
        routing_text[rec['uuid']] = rec
    facts['routing_copper_text'] = sorted(routing_text.values(), key=lambda r: r['uuid'])

    nets = {}
    net_settings = board.GetDesignSettings().m_NetSettings
    for name, net in board.GetNetsByName().items():
        name = str(name)
        if not name:
            continue
        nc = net_settings.GetEffectiveNetClass(name)
        nets[name] = {"netclass": nc.GetName(),
                      "track_width": int(nc.GetTrackWidth()) if nc.HasTrackWidth() else None,
                      "clearance": int(nc.GetClearance()) if nc.HasClearance() else None,
                      "via_diameter": int(nc.GetViaDiameter()) if nc.HasViaDiameter() else None,
                      "via_drill": int(nc.GetViaDrill()) if nc.HasViaDrill() else None,
                      # microvias are sized by the class's uVia values, not its through-via values
                      "uvia_diameter": int(nc.GetuViaDiameter()) if nc.HasuViaDiameter() else None,
                      "uvia_drill": int(nc.GetuViaDrill()) if nc.HasuViaDrill() else None}
    facts["nets"] = dict(sorted(nets.items()))

    zones, rule_areas, area_errors = [], [], []

    def rule_area(z, owner):
        """Native zone outlines already include the owning footprint transform."""
        rec = {"uuid": z.m_Uuid.AsString(), "owner": owner,
               "name": z.GetZoneName(), "layers": layer_names(z.GetLayerSet()),
               "no_tracks": bool(z.GetDoNotAllowTracks()), "no_vias": bool(z.GetDoNotAllowVias()),
               "no_pads": bool(z.GetDoNotAllowPads()),
               "no_footprints": bool(z.GetDoNotAllowFootprints()),
               "no_zone_fills": bool(z.GetDoNotAllowZoneFills())}
        try:
            poly = z.Outline()
            rec["outline"] = [xy(poly.CVertex(i)) for i in range(poly.TotalVertices())]
            polygons = []
            for n in range(poly.OutlineCount()):
                rings = [poly.COutline(n), *(poly.CHole(n, h) for h in range(poly.HoleCount(n)))]
                points = []
                for ring in rings:
                    if ring.ArcCount() or not ring.IsClosed() or ring.PointCount() < 3:
                        raise ValueError("unsupported curved, open or degenerate rule-area ring")
                    points.append([xy(ring.CPoint(i)) for i in range(ring.PointCount())])
                polygons.append({"outline": points[0], "holes": points[1:]})
            if not polygons:
                raise ValueError("empty rule-area polygon")
            rec["polygons"] = polygons
        except (AttributeError, RuntimeError, ValueError, TypeError, IndexError) as exc:
            rec["polygons"] = None
            area_errors.append(f"rule area {rec['uuid']}: {exc}")
        rule_areas.append(rec)

    teardrops = 0
    for z in board.Zones():
        if z.GetIsRuleArea():
            rule_area(z, {"kind": "board", "uuid": None, "reference": None})
            continue
        if z.IsTeardropArea():
            # KiCad derives a teardrop zone from a pad's or via's own teardrop setting and
            # the track that reaches it, and rebuilds them whenever it saves or refills
            # the board. It is copper that belongs to a track, not a zone a designer
            # defined: routing a board whose pads enable teardrops adds one per joined
            # pad. Counted, and left out of the zone definitions that must be preserved.
            teardrops += 1
            continue
        poly = z.Outline()
        outline_pts = [[int(poly.CVertex(i).x), int(poly.CVertex(i).y)] for i in range(poly.TotalVertices())]
        rec = {"name": z.GetZoneName(), "layers": layer_names(z.GetLayerSet()), "outline": outline_pts}
        if not z.GetIsRuleArea():
            rec.update(net=z.GetNetname(), priority=int(z.GetAssignedPriority()),
                       clearance=int(z.GetLocalClearance()) if z.GetLocalClearance() is not None else None,
                       min_thickness=int(z.GetMinThickness()), pad_connection=int(z.GetPadConnection()),
                       thermal_gap=int(z.GetThermalReliefGap()),
                       thermal_spoke=int(z.GetThermalReliefSpokeWidth()),
                       fill_mode=int(z.GetFillMode()), island_removal=int(z.GetIslandRemovalMode()),
                       locked=bool(z.IsLocked()), filled=bool(z.IsFilled()))
            zones.append(rec)
    try:
        for fp in board.GetFootprints():
            for z in fp.Zones():
                if z.GetIsRuleArea():
                    rule_area(z, {"kind": "footprint", "uuid": fp.m_Uuid.AsString(),
                                  "reference": fp.GetReference()})
    except (AttributeError, RuntimeError, TypeError) as exc:
        area_errors.append(f"footprint rule-area enumeration unavailable: {exc}")
    facts["zones"] = sorted(zones, key=lambda r: json.dumps(r, sort_keys=True))
    facts["teardrop_zones"] = teardrops
    facts["rule_areas"] = sorted(rule_areas, key=lambda r: json.dumps(r, sort_keys=True))
    facts["rule_areas_coverage"] = "board-and-footprint"
    facts["rule_areas_status"] = "NOT_RUN" if area_errors else "PASS"
    facts["rule_areas_reasons"] = area_errors

    tracks, vias = [], []
    copper_stack = list(enabled.CuStack())
    for t in board.GetTracks():
        locked = bool(t.IsLocked())
        if isinstance(t, pcbnew.PCB_VIA):
            top, bottom = t.TopLayer(), t.BottomLayer()
            # Custom via padstacks can have a different annulus on each layer.
            span = (copper_stack[copper_stack.index(top):copper_stack.index(bottom)+1]
                    if top in copper_stack and bottom in copper_stack else [])
            stack = t.Padstack()
            circular = bool(span) and all(
                stack.Shape(l) == pcbnew.PAD_SHAPE_CIRCLE
                and stack.Size(l).x == stack.Size(l).y == t.GetWidth(l) for l in span)
            vias.append({"position": xy(t.GetPosition()), "diameter": int(t.GetWidth(pcbnew.F_Cu)),
                         "annulus_geometry": "circular-layer-discs" if circular else "unsupported",
                         "layer_diameters": [{"layer": layer_name(l), "diameter": int(t.GetWidth(l))}
                                             for l in span],
                         "drill": int(t.GetDrillValue()), "via_type": VIA_TYPES.get(int(t.GetViaType()), "unknown"),
                         "layers": [layer_name(t.TopLayer()), layer_name(t.BottomLayer())],
                         "net": t.GetNetname(), "locked": locked, "uuid": t.m_Uuid.AsString()})
        else:
            a, b = xy(t.GetStart()), xy(t.GetEnd())
            rec = {"kind": "arc" if isinstance(t, pcbnew.PCB_ARC) else "segment",
                   "layer": layer_name(t.GetLayer()), "width": int(t.GetWidth()), "net": t.GetNetname(),
                   "locked": locked, "uuid": t.m_Uuid.AsString()}
            # endpoints in canonical order (an arc reversed end for end is the same copper;
            # the mid point does not change), as locks.py keys them
            a, b = sorted([a, b])
            if rec["kind"] == "arc":
                rec.update(start=a, mid=xy(t.GetMid()), end=b)
            else:
                rec.update(start=a, end=b)
            tracks.append(rec)
    facts["tracks"] = tracks
    facts["vias"] = vias
    facts["netclass_count"] = len({n["netclass"] for n in nets.values()})
    facts["sha256"] = hashlib.sha256(board_path.read_bytes()).hexdigest()
    Path(out_path).write_text(json.dumps(facts, indent=1, sort_keys=True) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(sys.argv[1], sys.argv[2])
