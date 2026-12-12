"""Diagnose an enclosed terminal on a visible discovery case and synthetic controls."""
from __future__ import annotations

import argparse
from collections import Counter
import os
from pathlib import Path
import re
import shutil

import pcbnew

from tests.e2e_rust_router.kicad_verify import BoardBuilder
from . import discovery, rsi_eval as grade
from .challenge import copper, require
from .rsi_contact import certificate, covered, distance_squared, refusal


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
