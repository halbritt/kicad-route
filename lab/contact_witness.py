"""Diagnose an enclosed terminal on a visible discovery case and synthetic controls."""
from __future__ import annotations

import argparse
from collections import Counter
from math import isqrt
import os
from pathlib import Path
import re
import shutil

import pcbnew

from tests.e2e_rust_router.kicad_verify import BoardBuilder
from . import discovery, rsi_eval as grade
from .challenge import copper, require


def distance_squared(p, a, b):
    """Squared distance to a closed segment, as an exact numerator and denominator."""
    x, y = p[0] - a[0], p[1] - a[1]
    dx, dy = b[0] - a[0], b[1] - a[1]
    length = dx * dx + dy * dy
    dot = x * dx + y * dy
    if dot <= 0:
        return x * x + y * y, 1
    if dot >= length:
        return (x - dx) ** 2 + (y - dy) ** 2, 1
    return (x * dy - y * dx) ** 2, length


def covered(box, outer, width, depth=10):
    """Prove containment by covering the pad box with disks, independent of Rust.

    Double coordinates for integral cell centers. Each cell fits in its
    circumscribed disk. That disk must fit inside the polygon or in the
    stroke around one point of one segment. Inconclusive cells subdivide.
    """
    ring = [(2*x, 2*y) for x, y in outer]
    edges = list(zip(ring, ring[1:] + ring[:1]))
    pending = [(*box, depth)]
    visited = 0
    while pending:
        x0, y0, x1, y1, level = pending.pop()
        visited += 1
        point = (x0 + x1, y0 + y1)
        r2 = (x1 - x0)**2 + (y1 - y0)**2
        radius = isqrt(r2)
        radius += radius**2 < r2
        inside, boundary_clear, in_stroke = False, True, False
        for a, b in edges:
            dx, dy = b[0] - a[0], b[1] - a[1]
            if (a[1] > point[1]) != (b[1] > point[1]):
                cross = dx * (point[1] - a[1]) - dy * (point[0] - a[0])
                if cross * dy > 0:
                    inside = not inside
            numerator, denominator = distance_squared(point, a, b)
            boundary_clear &= numerator >= r2 * denominator
            in_stroke |= radius <= width and numerator <= (width - radius)**2 * denominator
        if in_stroke or (inside and boundary_clear):
            continue
        if not level or visited >= 100_000:
            return False, visited
        xm, ym = point[0] // 2, point[1] // 2
        for left, right in ((x0, xm), (xm, x1)):
            for top, bottom in ((y0, ym), (ym, y1)):
                pending.append((left, top, right, bottom, level - 1))
    return True, visited


def certificate(pad, graphic):
    """Positive result rules out contact with the pad without crossing foreign copper."""
    shape, polygon = pad["shape"], graphic["shape"]
    require(polygon["kind"] == "polygon" and polygon["filled"] and not polygon.get("holes"),
            "requires a filled simple polygon")
    require(not pad.get("drill") and pad.get("layers", ["F.Cu"]) == [graphic["layer"]],
            "requires a surface pad on the same layer")
    require(pad["net"] and len(polygon["outer"]) >= 3, "missing pad net or polygon")
    if pad["net"] == graphic["net"]:
        return {"proved": False, "reason": "same net"}
    if shape["kind"] == "rect":
        x, y = pad["at"]
        hx, hy = shape["half_size_nm"]
        box = (x-hx, y-hy, x+hx, y+hy)
    else:
        require(shape["kind"] == "convex_polygon" and not shape.get("radius_nm"),
                "unsupported witness shape")
        xs, ys = zip(*shape["vertices"])
        box = (min(xs), min(ys), max(xs), max(ys))
    proved, count = covered(box, polygon["outer"], polygon["width_nm"])
    return dict(proved=proved, cells=count, bounds=box)


def refusal(row):
    return re.search(r"isolated surface pad (\S+) .*enclosed by foreign copper polygon (\S+)",
                     row.get("reason") or "")


def control(path, project, edge, angle, same, clearance):
    """Keep the project, local pad clearance, trace width and stack constant."""
    f = BoardBuilder(copper_layers=2, seed=453)
    f.set_rect_outline(0, 0, 20_000_000, 14_000_000)
    contact = None
    for index, x in enumerate((5_000_000, 15_000_000)):
        at = (x, 7_000_000)
        fp = f.add_footprint(f"J{index + 1}", at)
        if index == 0:
            contact = fp
        f.add_pad(fp, "1", "N", at, size_nm=(1_500_000, 900_000), shape=pcbnew.PAD_SHAPE_RECT,
                  local_clearance_nm=clearance, angle_deg=angle if index == 0 else 0)
    # Board graphics can inherit the pad net on save. Footprint graphics
    # preserve the independent netless conductor present in the refusal.
    g = f.add_drawing(pcbnew.F_Cu, pcbnew.SHAPE_T_RECT, (3_000_000, 6_000_000),
                      (edge, 8_000_000), width_nm=100_000, footprint=None if same else contact)
    g.SetFilled(True)
    if same:
        g.SetNetCode(f.ensure_net("N"))
    board = f.save(path).pcb_path
    shutil.copyfile(project, board.with_suffix(".kicad_pro"))
    return board


def landing(path, source, bench, start, width):
    """A concrete independent connectivity witness, never a router result."""
    board = pcbnew.LoadBoard(str(source))
    track = pcbnew.PCB_TRACK(board)
    track.SetNetCode(next(p.GetNetCode() for p in board.GetPads()))
    track.SetLayer(pcbnew.F_Cu)
    track.SetWidth(width)
    track.SetStart(pcbnew.VECTOR2I(start, 7_000_000))
    track.SetEnd(pcbnew.VECTOR2I(15_000_000, 7_000_000))
    board.Add(track)
    target = path / "witness.kicad_pcb"
    require(pcbnew.SaveBoard(str(target), board), "failed to materialize witness")
    return grade._grade_output(target, source, bench, path / "witness-grade", 120,
                               path / "input-grade/drc.json", grade._geometry(source))


def scoped(path, board, names, config, tools, bench):
    """Route only separate two-pad units on a copy. Never return a campaign score."""
    case = dict(name="other", role="development", board=str(board),
                args=["--protect", "existing", "--nets", *names])
    _, identity = grade._case_inputs(case, discovery.TIMEOUT_MS)
    native = path / "native"
    native.mkdir(parents=True)
    source, args, options, frozen = grade._stage_case(case, identity, native)
    _, report, data = grade._drc(source, source, bench, path / "input-grade", 120)
    row = {}
    target = discovery.route(config, tools, bench, path, source, args, options, frozen, row)
    result = dict(scope=names, native_status=row["outcome"], whole_board_credit=False,
                  input_opens=len(data["unconnected_items"]), request_sha256=row.get("request_sha256"),
                  work=row.get("work"), expansions=row.get("expansions"))
    if target:
        request = grade._json(native / "request.json")
        require(request["routing_options"]["net_filters"] == names, "net selection changed")
    if target and row["complete"]:
        before = copper(pcbnew.LoadBoard(str(source)))
        after = copper(pcbnew.LoadBoard(str(target)))
        require(before.items() <= after.items(), "protected routing changed")
        require(all(fields[1] in names for key, fields in after.items() if key not in before),
                "copper outside selected units")
        physical = grade._grade_output(target, source, bench, path / "output-grade", 120,
                                       report, grade._geometry(source))
        result["grade"] = physical
    return result


# Right edge of a rectangle with 50 um outward stroke. Pad starts at x=4.25 mm.
CONTROLS = {
    "covered": (6_000_000, 0, False, 5_000_000),
    "rotated_covered": (6_000_000, 45, False, 5_000_000),
    "tangent": (4_200_000, 0, False, 5_000_000),
    "partial": (5_100_000, 0, False, 5_600_000),
    "rotated_clear": (3_600_000, 45, False, 5_000_000),
    "same_net": (6_000_000, 0, True, 5_000_000),
}


def run(config, out):
    tools, bench = discovery.start(out, config)
    tools["witness_sha256"] = grade._sha(Path(__file__))
    tools["fixture_sha256"] = grade._sha(discovery.TREE / "tests/e2e_rust_router/kicad_verify.py")
    case, = config["cases"]
    original = discovery.screen(case, config, tools, bench, out / "original")
    match = refusal(original)
    require(original["status"] == "unroutable" and match, "expected the full enclosed-pad refusal")
    require(original["request_sha256"] == case["request_sha256"], "original request drift")
    request = grade._json(out / "original/native/request.json")
    pad = next(p for p in request["pads"] if p["id"] == match[1])
    graphic = next(g for g in request["graphics"] if g["id"] == match[2])
    source = Path(case["board"])
    require(not source.with_suffix(".kicad_dru").exists(), "custom rules require separate control design")
    project = source.with_suffix(".kicad_pro")
    report = grade._json(out / "original/input-grade/drc.json")
    conflicts = [v for v in report["violations"] if v["type"] == "clearance"
                 and {i["uuid"] for i in v["items"]} == {pad["id"], graphic["id"]}]
    result = dict(tools=tools, original=original, inherited=conflicts, proof=certificate(pad, graphic),
                  controls={}, whole_board_credit=False)
    grade._write(out / "witness.json", result)
    width = request["board_design_settings"]["default_track_width_nm"]
    for name, (edge, angle, same, start) in CONTROLS.items():
        board = control(out / "fixtures" / name, project, edge, angle, same, pad["local_clearance_nm"])
        path = out / name
        row = discovery.screen(dict(name=name, board=str(board)), config, tools, bench, path)
        item = result["controls"][name] = dict(route=row)
        try:
            data = grade._json(path / "native/request.json")
            test_pad = next(p for p in data["pads"] if p["footprint_ref"] == "J1")
            obstacle, = data["graphics"]
            require((test_pad["net"] == obstacle.get("net", 0)) == same, "graphic net mismatch")
            require(row["project_sha256"] == original["project_sha256"]
                    and test_pad["local_clearance_nm"] == pad["local_clearance_nm"],
                    "control uses different rules")
            item["proof"] = certificate(test_pad, obstacle)
            require("rust_route" in row["native_stages"] and row["outcome"] != "missing_evidence",
                    "no observed routing decision")
            guard = refusal(row)
            require(not guard or guard.groups() == (test_pad["id"], obstacle["id"]),
                    "different terminal implicated")
            item["guard"] = bool(guard)
            item["landing"] = landing(path, board, bench, start, width)
            item["contradiction"] = item["guard"] and item["landing"]["passes"]
            item["agreement"] = (item["guard"] == item["proof"]["proved"]
                                 and item["guard"] != item["landing"]["passes"])
        except Exception as exc:
            item["error"] = str(exc)
        grade._write(out / "witness.json", result)
    counts = Counter(p["net"] for p in request["pads"])
    names = sorted(n["name"] for n in request["nets"] if n["id"] and n["id"] != pad["net"]
                   and counts[n["id"]] == 2 and re.fullmatch(r"[a-zA-Z0-9_/().+~-]+", n["name"])
                   and not n["name"].startswith("-"))
    require(names, "no separate two-pad units")
    result["other_units"] = scoped(out / "other", source, names[:3], config, tools, bench)
    result["controls_agree"] = all(r.get("agreement") for r in result["controls"].values())
    require(original["identity"] == grade._case_inputs(dict(name=case["name"], board=str(source),
            role="development", args=["--protect", "existing"]), discovery.TIMEOUT_MS)[1], "input drift")
    require(discovery.identify(config)["sha256"] == tools["sha256"], "tool drift")
    grade._write(out / "witness.json", result)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    result = run(grade._json(args.manifest), args.output.resolve())
    for name, item in result["controls"].items():
        print(name, item["route"].get("native_status"), "guard", item.get("guard"),
              "witness", item.get("landing", {}).get("passes"), item.get("error", ""))
    if not result["controls_agree"] or not result["proof"]["proved"]:
        raise SystemExit("inconclusive control or possible counterexample, inspect private witness report")


if __name__ == "__main__":
    os.umask(0o077)
    main()
