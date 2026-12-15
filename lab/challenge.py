"""Repeat and audit visible challenge candidates without changing campaign state."""
from __future__ import annotations

import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import time

import pcbnew

from . import discovery, project_libraries, rsi_eval as grade, rsi_frontier

STRATA = ("mixed", "dense", "zone", "protected")
CAPABILITIES = ("coupled_pair", "custom_rules")


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def copper(board):
    """Compare by UUID including arc midpoint and every via copper layer."""
    result = {}
    for item in board.GetTracks():
        uid = item.m_Uuid.AsString()
        require(uid not in result, "duplicate routing UUID")
        shape = (item.GetClass(), item.GetNetname(), item.IsLocked(), int(item.GetLayer()),
                 tuple(item.GetStart()), tuple(item.GetEnd()))
        if isinstance(item, pcbnew.PCB_VIA):
            shape += (item.TopLayer(), item.BottomLayer(), item.GetDrillValue(), item.GetViaType(),
                      tuple((i, item.GetWidth(i)) for i in item.GetLayerSet().Seq()))
        else:
            shape += (item.GetWidth(),)
            if isinstance(item, pcbnew.PCB_ARC):
                shape += (tuple(item.GetMid()),)
        result[uid] = shape
    return result


def verify_removal(original, task, transform):
    source = copper(original)
    retained = copper(task)
    if transform == "strip_routes":
        require(source and not retained, "expected all routes removed")
    elif transform == "eight_nets":
        count = Counter(p.GetNetname() for p in original.GetPads() if p.GetNetname())
        omit = {z.GetNetname() for z in original.Zones()}
        omit.update(t.GetNetname() for t in original.GetTracks() if t.IsLocked())
        eligible = {t.GetNetname() for t in original.GetTracks() if count[t.GetNetname()] == 2} - omit
        selected = sorted(eligible, key=lambda name: hashlib.sha256(name.encode()).digest())[:8]
        require(len(selected) == 8 and retained == {k: v for k, v in source.items() if v[1] not in selected},
                "deterministic eight-net removal mismatch")
    else:
        require(transform == "none" and retained == source, "unknown transform or changed copper")
    return sorted(source.keys() - retained.keys())


def files(board):
    libraries = project_libraries.inventory(Path(board).parent)
    _, identity = grade._case_inputs(dict(name="pin", role="development", board=str(board)),
                                     discovery.TIMEOUT_MS)
    identity["files"].update(libraries)
    return {k: v["sha256"] for k, v in identity["files"].items()}


def stencil(pad):
    if pad.GetAttribute() not in (pcbnew.PAD_ATTRIB_SMD, pcbnew.PAD_ATTRIB_CONN):
        return False
    layers = set(pad.GetLayerSet().Seq())
    return bool(layers and layers <= {pcbnew.F_Paste, pcbnew.B_Paste}
                and not pad.GetNumber() and not pad.GetNetname())


def provenance(case, bench, out):
    for field in ("origin", "family", "license", "review", "name"):
        require(isinstance(case[field], str) and case[field].strip(), f"missing {field}")
    require(case["permitted_use"] == "local_evaluation", "local permission unconfirmed")
    require(grade._sha(grade._absolute(case["license_file"])) == case["license_sha256"], "license changed")
    board, original = map(grade._absolute, (case["board"], case["original"]))
    pins = files(board)
    require(pins == case["files"] and ".kicad_pro" in pins, "task pin or project missing")
    require(files(original) == {**pins, "board": case["original_sha256"]}, "original or sidecars changed")
    if case["transform"] == "none":
        require(case["original_sha256"] == pins["board"], "untransformed input differs")
    else:
        require(grade._sha(grade._absolute(case["recipe"])) == case["recipe_sha256"], "recipe changed")
        _, _, data = grade._drc(original, original, bench, out / "reference", 120)
        require(not data["unconnected_items"] and not any(v["severity"] == "error" for v in data["violations"]),
                "reference has opens or errors")
        require(grade._geometry(original) == grade._geometry(board), "task changed footprint/pad geometry")
    task = pcbnew.LoadBoard(str(board))
    removed = verify_removal(pcbnew.LoadBoard(str(original)), task, case["transform"])
    mount = Counter(p.GetAttribute() for p in task.GetPads() if not stencil(p))
    stats = dict(removed=removed, layers=task.GetCopperLayerCount(), zones=len(task.Zones()),
                 smd=mount[pcbnew.PAD_ATTRIB_SMD], through=mount[pcbnew.PAD_ATTRIB_PTH],
                 existing=len(task.GetTracks()))
    return stats


def check_stratum(case, stats):
    kind = case["stratum"]
    require(kind in STRATA, "unknown primary stratum")
    if kind == "mixed":
        require(stats["layers"] == 2 and stats["smd"] and stats["through"], "not mixed two-layer")
    if kind == "protected":
        require(stats["existing"] and case["transform"] == "none", "expected authentic partial")
    if kind == "dense":
        require(stats["layers"] >= 4, "expected multilayer")
    if kind == "zone":
        require(stats["zones"] >= 2, "expected multiple zones")


def check_rules(request, source, generated):
    """Audit project receipt and actual generated tracks against simple resolved classes."""
    project = source.with_suffix(".kicad_pro")
    require(request["project_rules"].encode() == project.read_bytes(), "project rules differ")
    settings = grade._json(project)["board"]["design_settings"]
    require(not settings.get("drc_exclusions"), "review DRC exclusions separately")
    for key in ("track_width", "clearance", "unconnected_items", "shorting_items"):
        require(settings["rule_severities"].get(key) == "error", f"severity requires review: {key}")
    rules = request["board_design_settings"]
    minimum = round(settings["rules"]["min_track_width"] * 1e6)
    require(minimum > 1 and minimum == rules["min_track_width_nm"], "width floor mismatch")
    classes = {entry["name"]: entry for entry in rules["netclasses"]}
    assignments = rules.get("netclass_assignments", {})
    widths = Counter()
    for item in generated:
        names = assignments.get(item.GetNetname(), ["Default"])
        require(len(names) == 1, "compound class needs separate review")
        rule = classes[names[0]]
        if isinstance(item, pcbnew.PCB_VIA):
            require(item.GetDrillValue() == rule["via_drill_nm"]
                    and item.GetFrontWidth() == rule["via_diameter_nm"], "via class mismatch")
        else:
            width = item.GetWidth()
            require(width == rule["track_width_nm"] and width >= minimum, "track class mismatch")
            widths[str(width)] += 1
    require(widths, "no generated tracks")
    return minimum, dict(widths)


def width_control(board, track, minimum, source, bench, out):
    # Mutate only a disposable negative control after the actual grade.
    track.SetWidth(minimum // 2)
    copy = out / "control.kicad_pcb"
    require(pcbnew.SaveBoard(str(copy), board), "could not write negative control")
    _, _, report = grade._drc(copy, source, bench, out / "control-grade", 120)
    require(any(v["type"] == "track_width" and v["severity"] == "error"
                and any(i["uuid"] == track.m_Uuid.AsString() for i in v["items"])
                for v in report["violations"]), "missing expected native width error")


def check_mapping(request, before):
    # NPTH pads are physical obstacles in the separate holes collection.
    nets = {n["id"]: n["name"] for n in request["nets"]}
    for field, npth in (("pads", False), ("holes", True)):
        items = request.get(field, [])
        received = {p["id"]: nets[p["net"]] for p in items}
        expected = {p.m_Uuid.AsString(): p.GetNetname() for p in before.GetPads()
                    if not stencil(p) and (p.GetAttribute() == pcbnew.PAD_ATTRIB_NPTH) == npth}
        require(received == expected and len(received) == len(items), f"native {field} mapping differs")


def preserve_checkpoint(source, raw):
    """Keep explicit outer-only NPTH masks when KiCad writes a wildcard on two layers.

    Only the trusted observer's scratch serialization is eligible. Never edit a
    router output or compare geometry using a reduced set of layers.
    """
    expected = grade._geometry(source)
    actual = grade._geometry(raw)
    if actual == expected:
        return raw
    require(expected["copper_layers"] == actual["copper_layers"] == 2,
            "checkpoint changed stackup or multilayer geometry")

    # A save without any routing must independently reproduce the entire delta.
    before = pcbnew.LoadBoard(str(source))
    scratch = raw.parent / "preservation"
    scratch.mkdir()
    control = scratch / "control" / source.name
    control.parent.mkdir()
    require(pcbnew.SaveBoard(str(control), before, True), "checkpoint control save failed")
    require(grade._geometry(control) == actual, "checkpoint differs from no-routing control")
    saved = pcbnew.LoadBoard(str(raw))
    enabled = set(before.GetEnabledLayers().Seq())
    require(enabled == set(saved.GetEnabledLayers().Seq()), "checkpoint changed enabled layers")
    outer = {pcbnew.F_Cu, pcbnew.B_Cu, pcbnew.F_Mask, pcbnew.B_Mask}
    full = set(pcbnew.LSET.AllCuMask().Seq()) | outer
    require(not (full - outer) & enabled, "checkpoint would alter active layers")
    pads = {p.m_Uuid.AsString(): p for p in saved.GetPads()}
    data = raw.read_bytes()
    original = pcbnew.LoadBoard(str(source))
    for pad in original.GetPads():
        if pad.GetAttribute() != pcbnew.PAD_ATTRIB_NPTH or set(pad.GetLayerSet().Seq()) != outer:
            continue
        uid = pad.m_Uuid.AsString()
        other = pads[uid]
        if set(other.GetLayerSet().Seq()) == outer:
            continue
        require(other.GetAttribute() == pcbnew.PAD_ATTRIB_NPTH
                and set(other.GetLayerSet().Seq()) == full,
                "checkpoint has unexpected hole layers")
        # Match only the writer's exact adjacent fields. A new format must fail
        # closed until reviewed. Preserve every other byte, including all copper.
        fields = b'(layers "*.Cu" "*.Mask")\n\t\t\t(uuid "' + uid.encode("ascii") + b'")'
        require(data.count(fields) == 1, "checkpoint hole layer fields missing or ambiguous")
        data = data.replace(fields, fields.replace(b'"*.Cu"', b'"F&B.Cu"'))
    result = scratch / source.name
    result.write_bytes(data)
    require(grade._geometry(result) == expected, "checkpoint failed exact geometry reload")
    return result


def audit_output(config, row, bench, path):
    source = path / "native/input" / row["identity"]["files"]["board"]["name"]
    request = grade._json(path / "native/request.json")
    before = pcbnew.LoadBoard(str(source))
    existing = copper(before)
    check_mapping(request, before)
    if row["complete"]:
        target = path / "native/routed" / source.name
        physical = row
    else:
        require(row["status"] in ("work_exhausted", "budget_exhausted"), "no gradable checkpoint")
        target, error = rsi_frontier.replay(discovery.TREE, Path(config["observer"]), path, row, 930, bench)
        require(target, error)
        frontier = target.parent
        target = preserve_checkpoint(source, target)
        physical = grade._grade_output(target, source, bench, frontier / "grade", 120,
                                       path / "input-grade/drc.json", grade._geometry(source))
        grade._write(frontier / "metrics.json", physical)
    require(physical["geometry_ok"] and not physical["introduced_errors"], "unsafe physical grade")
    for kind in ("input_drc_report", "output_drc_report"):
        staged = Path(physical[kind]).parent / source.name
        for suffix in grade.SIDECARS:
            if source.with_suffix(suffix).exists():
                require(grade._sha(staged.with_suffix(suffix)) == grade._sha(source.with_suffix(suffix)),
                        "refill used different sidecar bytes")
    output = pcbnew.LoadBoard(str(target))
    after = copper(output)
    require(existing.items() <= after.items(), "protected routing changed")
    generated = [t for t in output.GetTracks() if t.m_Uuid.AsString() not in existing]
    minimum, widths = check_rules(request, source, generated)
    track = next(t for t in generated if not isinstance(t, pcbnew.PCB_VIA))
    width_control(output, track, minimum, source, bench, path)
    return dict(protected=len(existing), widths_nm=widths, width_control=True,
                checkpoint=not row["complete"], **{k: physical[k] for k in (
                    "opens", "introduced_errors", "geometry_ok", "vias", "track_length_mm", "track_segments")})


def qualify(case, config, tools, bench, out):
    started = time.monotonic()
    out.mkdir()
    result = dict(case=case, attempts=[], exclusions=[])
    try:
        stats = result["features"] = provenance(case, bench, out)
        check_stratum(case, stats)
        if ".kicad_dru" in case["files"]:
            raise ValueError("custom rules require separate capability evidence")
        for index in range(2):
            path = out / str(index)
            row = discovery.screen(case, config, tools, bench, path)
            result["attempts"].append(row)
            try:
                require(row["admitted"], row["outcome"])
                require({k: v["sha256"] for k, v in row["identity"]["files"].items()} == case["files"],
                        "staged pin changed")
                row["audit"] = audit_output(config, row, bench, path)
            except Exception as exc:
                result["exclusions"].append(f"attempt {index}: {exc}")
        a, b = result["attempts"]
        require(all(a.get(k) == b.get(k) for k in (
            "identity", "input_opens", "input_findings", "request_sha256", "status", "work", "expansions",
            "routed_sha256", "audit")), "unstable repeats")
    except Exception as exc:
        result["exclusions"].append(str(exc))
    result["total_s"] = round(time.monotonic() - started, 3)
    grade._write(out / "qualification.json", result)
    return result


def coverage(rows):
    families = {s: set() for s in STRATA}
    for row in rows:
        if not row["exclusions"]:
            case = row["case"]
            families[case["stratum"]].add(case["family"])
    return {s: {"families": len(group), "remaining": max(0, 3 - len(group))} for s, group in families.items()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    out, config = args.output.resolve(), grade._json(args.manifest)
    groups = {}
    for case in config["cases"]:
        require(groups.setdefault(case["family"], case["stratum"]) == case["stratum"],
                "one primary stratum per family")
    tools, bench = discovery.start(out, config)
    tools["challenge_sha256"] = grade._sha(Path(__file__))
    rows = [qualify(case, config, tools, bench, out / f"{i:04d}") for i, case in enumerate(config["cases"])]
    require(tools == {**discovery.identify(config), "challenge_sha256": grade._sha(Path(__file__))},
            "tool drift, discard batch")
    report = dict(tools=tools, rows=rows, coverage=coverage(rows),
                  capabilities={k: config.get("capabilities", {}).get(k, "unmeasured") for k in CAPABILITIES})
    grade._write(out / "panel.json", report)
    print(json.dumps(report["coverage"]))


if __name__ == "__main__":
    os.umask(0o077)
    main()
