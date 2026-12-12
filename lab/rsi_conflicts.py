"""Compare frozen conflict scopes to the legacy samples. Diagnostic only."""
import argparse
from pathlib import Path
import time

from . import discovery, rsi, rsi_eval as ev, rsi_repair


def neighborhood(request, drc, size):
    """Center on the most frequent remaining net, then nearby distinct nets."""
    gaps = rsi_repair.targets(drc, request)
    if not gaps or size <= 0:
        return []
    center, points = gaps[0]
    locations = [(round(p["x"] * 1e6), round(p["y"] * 1e6)) for p in points]
    allowed = rsi_repair.literal_names(request)
    names = {n["id"]: n["name"] for n in request["nets"] if n["name"] in allowed}
    distance = {}
    for pad in request["pads"]:
        if pad["net"] not in names:
            continue
        name = names[pad["net"]]
        x, y = pad["at"]
        d = min((x-a)**2 + (y-b)**2 for a, b in locations)
        distance[name] = min(d, distance.get(name, d))
    distance.pop(center, None)
    return [center] + sorted(distance, key=lambda n: (distance[n], n))[:size-1]


def change(before, after):
    if (not before.get("request_sha256") or before["request_sha256"] != after.get("request_sha256")
            or before.get("nets") != after.get("nets")):
        return "mismatch"
    def physical(m):
        grade = m.get("frontier") or m
        if grade.get("geometry_ok") is True and all(type(grade.get(k)) is int for k in ("opens", "introduced_errors")):
            return grade["opens"], grade["introduced_errors"]
    a, b = physical(before), physical(after)
    if a is None or b is None:
        return "ungraded"
    if any(y > x for x, y in zip(a, b)):
        return "loss"
    return "gain" if a != b else "tie"


def probe(path, name, scope, bench_dir, out):
    started = time.monotonic()
    folder = path.with_suffix("")
    metric = rsi.read(path)["metrics"][name]
    identity = metric["input_identity"]
    build = rsi.read(folder / "build.json")
    config = dict(engine=folder / "kicad-route-engine", bridge=folder / "rust_engine_kicad.py",
                  revision=build["revision"], bench_dir=bench_dir)
    tools = discovery.identify(config)
    if (tools["revision"] != rsi.read(path)["revision"]
            or any(tools["sha256"][k] != build[k + "_sha256"] for k in ("engine", "bridge"))):
        raise ValueError("archived binary or bridge changed")
    if identity["route_timeout_ms"] != discovery.TIMEOUT_MS or identity["args"] != ["--protect", "existing"]:
        raise ValueError("incompatible original limits or options")
    board = folder / name / "native/input" / identity["files"]["board"]["name"]
    case = dict(name=name, board=str(board), role="development", args=identity["args"])
    if ev._case_inputs(case, discovery.TIMEOUT_MS)[1]["files"] != identity["files"]:
        raise ValueError("changed board or sidecars")
    bench = ev._bench(bench_dir)
    native = out / "native"
    native.mkdir(parents=True)
    src, args, options, frozen = ev._stage_case(case, identity, native)
    row = dict(nets=scope, tools=tools, parent_request=metric["request_sha256"])
    routed = discovery.route(config, tools, bench, out, src, [*args, "--nets", *scope], options, frozen, row)
    if routed and row["complete"]:
        _, report, _ = ev._drc(src, src, bench, out / "input-grade", 120)
        row.update(ev._grade_output(routed, src, bench, out / "output-grade", 120, report, ev._geometry(src)))
    row["total_s"] = time.monotonic() - started
    rsi.write(out / "metrics.json", row)
    return row


def compare(parent, candidate, name, size, bench_dir, out):
    before, after = (rsi.read(f) for f in (parent, candidate))
    a, b = (r["metrics"][name] for r in (before, after))
    if (before["inputs"] != after["inputs"] or a["input_identity"] != b["input_identity"]
            or a["input_identity"]["role"] != "development" or change(a, b) == "mismatch"):
        return {"outcome": "mismatch"}
    root = parent.with_suffix("") / name
    req = root / "native/request.json"
    if ev._sha(req) != a["request_sha256"]:
        raise ValueError("parent request changed")
    if not a.get("frontier"):
        return {"outcome": "no parent checkpoint"}
    scope = neighborhood(rsi.read(req), rsi.read(root / "frontier/grade/drc.json"), size)
    if not scope:
        return {"outcome": "empty scope"}
    def legacy(m):
        return next((p for p in m.get("net_probe", []) if len(p["nets"]) == size), {})
    left = probe(parent, name, scope, bench_dir, out / "before")
    right = probe(candidate, name, scope, bench_dir, out / "after")
    return dict(outcome="compared", whole=change(a, b), legacy=change(legacy(a), legacy(b)),
                neighborhood=change(left, right), seconds=left["total_s"] + right["total_s"],
                nets=scope, full_request_sha256=a["request_sha256"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("parent", "candidate", "bench_dir", "output"):
        parser.add_argument(key, type=Path)
    parser.add_argument("name")
    parser.add_argument("--size", type=int, choices=(4, 16), default=4)
    opts = parser.parse_args()
    opts.output.mkdir(parents=True)
    result = compare(opts.parent, opts.candidate, opts.name, opts.size, opts.bench_dir, opts.output)
    rsi.write(opts.output / "comparison.json", result)
