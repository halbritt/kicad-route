"""Visible board screening. Every attempt is recorded, including scorer refusals."""
from __future__ import annotations

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import shutil
import sys
import time

from . import project_libraries, rsi_eval as grade
from .rsi_isolate import candidate_env

TREE = Path(__file__).resolve().parents[1]
TIMEOUT_MS = 900_000
SEARCH = {"budget_exhausted", "work_exhausted", "unroutable"}
REASONS = {
    "rule": (".kicad_dru", "constraint", "custom rule"),
    "mask": ("solder-mask", "solder mask"),
    "text": ("text",),
    "pad": ("pad ",),
    "polygon": ("polygon",),
    "resource": ("library", "missing source"),
}


def identify(config):
    """Freeze the trusted local tools before starting any cases."""
    import pcbnew
    files = {
        "engine": Path(config["engine"]),
        "bridge": Path(config["bridge"]),
        "bench": Path(config["bench_dir"]) / "bench.py",
        "kicad": Path(shutil.which("kicad-cli")),
        "evaluator": Path(grade.__file__),
        "isolation": TREE / "lab/rsi_isolate.py",
        "discovery": Path(__file__),
        "libraries": Path(project_libraries.__file__),
        "table_parser": TREE / "tools/rust_engine_kicad.py",
    }
    if "observer" in config:
        files.update(observer=Path(config["observer"]), replay=TREE / "lab/rsi_frontier.py",
                     materializer=TREE / "tools/rust_engine_kicad.py")
    return {
        "revision": config["revision"],
        "sha256": {key: grade._sha(grade._absolute(path)) for key, path in files.items()},
        "kicad": grade._command(["kicad-cli", "version"]),
        "pcbnew": pcbnew.GetBuildVersion(),
        "python": sys.version,
        "bridge_python": grade._command(["/usr/bin/python3", "--version"]),
    }


def classify(status, reason):
    if status in ("unsupported", "invalid"):
        reason = (reason or "").lower()
        tag = next((key for key, words in REASONS.items() if any(word in reason for word in words)), "other")
        return tag
    if status in SEARCH:
        return "search"
    if status == "operation_timeout":
        return "timeout"
    return status


def route(config, tools, bench, out, source, args, options, frozen, row):
    native = source.parent.parent
    operation, request = native / "operation.json", native / "request.json"
    target = native / "routed" / source.name
    target.parent.mkdir()
    engine, bridge = Path(config["engine"]), Path(config["bridge"])
    command = [engine, "route-native", source, target, "--operation-result", operation,
               "--save-request", request, "--native-bridge", bridge, "--python", "/usr/bin/python3",
               "--timeout-ms", str(TIMEOUT_MS), *args]
    argv = candidate_env(command, tree=TREE, workdir=native, executable=engine, bridge=bridge)
    proc = bench.run(argv, out / "route.log", cwd=native, timeout=TIMEOUT_MS / 1000 + 30)
    grade._write(out / "process.json", proc)
    row.update(wall_s=proc["wall_s"], exit_code=proc["exit_code"])
    if proc["timed_out"]:
        row.update(outcome="timeout", reason_class="timeout")
        return
    if not grade._regular(operation):
        raise ValueError("missing native operation")
    op = grade._json(operation)
    status = op["status"]
    row.update(native_status=status, reason=op.get("reason"),
               native_stages=[p["phase"] for p in op["phases"]])
    if any(p.parent.is_symlink() or not grade._regular(p) or grade._sha(p) != sha
           for p, sha in frozen.items()):
        raise ValueError("staged inputs changed")
    if (op["schema"] != grade.OP_SCHEMA or op["binary"]["binary_sha256"] != tools["sha256"]["engine"]
            or op["source"]["source_sha256"] != grade._sha(source)
            or op["exit_code"] != proc["exit_code"]):
        raise ValueError("native operation identity mismatch")
    # Invalid requests never enter the scorer. Keep the raw operation in evidence.
    if status == "invalid":
        if proc["exit_code"] != 2 or op["publication"]["published"] or target.exists():
            raise ValueError("inconsistent invalid result")
    elif status in grade.NATIVE_EXIT:
        metrics = grade._native_result(operation, proc, source, request, target, tools["sha256"]["engine"], options)
        row.update(metrics)
    row.update(outcome=status, reason_class=classify(status, op.get("reason")))
    if status in SEARCH | {"complete"}:
        if not row["request_sha256"]:
            raise ValueError("missing native request")
        data = grade._json(request)
        if (data["max_expansions"] != 100_000 or data["limits"] != grade.DEFAULT_LIMITS
                or data["routing_options"]["protect_mode"] != "existing"):
            raise ValueError("native budget or protection mismatch")
        return target


def stage(case, native):
    """Extend the offline case identity without changing live RSI inputs."""
    # Never pass user-supplied arguments into the evaluator.
    source_case = dict(name=case["name"], board=case["board"], role="development",
                       args=["--protect", "existing"])
    project = grade._absolute(source_case["board"]).parent
    libraries = project_libraries.inventory(project)
    _, identity = grade._case_inputs(source_case, TIMEOUT_MS)
    files = {**identity["files"], **libraries}
    if "files" in case and case["files"] != {k: v["sha256"] for k, v in files.items()}:
        raise ValueError("case pins changed before staging")
    source, args, options, frozen = grade._stage_case(source_case, identity, native)
    if (project_libraries.inventory(project, source.parent) != libraries
            or project_libraries.inventory(source.parent) != libraries):
        raise ValueError("project footprint library changed during staging")
    frozen.update({source.parent / entry["name"]: entry["sha256"] for entry in libraries.values()})
    return source, args, options, frozen, {**identity, "files": files}


def measure(case, config, tools, bench, out, row):
    native = out / "native"
    native.mkdir()
    source, args, options, frozen, identity = stage(case, native)
    row.update(identity=identity, project_sha256=identity["files"].get(".kicad_pro", {}).get("sha256"))
    row["stage"] = "parse"
    geometry = grade._geometry(source)
    row["stage"] = "input_refill"
    _, report, data = grade._drc(source, source, bench, out / "input-grade", 120)
    grade._write(report.parent / "geometry.json", geometry)
    row.update(input_opens=len(data["unconnected_items"]),
               input_findings=dict(Counter(r["severity"] for r in data["violations"])))
    row["stage"] = "route"
    target = route(config, tools, bench, out, source, args, options, frozen, row)
    libraries = {k: v for k, v in identity["files"].items() if k.startswith("library:")}
    if project_libraries.inventory(source.parent) != libraries:
        raise ValueError("staged footprint library changed")
    if not target:
        return
    if row["complete"]:
        row["stage"] = "output_refill"
        row.update(grade._grade_output(target, source, bench, out / "output-grade", 120, report, geometry))
        if not row["passes"]:
            row.update(outcome="failed_grade", reason_class="physical")
            return
    if not row["input_opens"] or row["input_findings"].get("error"):
        row.update(outcome="input_defect", reason_class="demand_or_drc")
        return
    row["admitted"] = True  # eligible for further investigation only


def screen(case, config, tools, bench, out):
    started = time.monotonic()
    row = dict(input=case, stage="stage", admitted=False, project_sha256=None)
    out.mkdir()
    try:
        measure(case, config, tools, bench, out, row)
    except Exception as exc:
        # This boundary is deliberately per input. A missing output, parser
        # failure or malformed operation must not truncate the manifest.
        category = "parser_refusal" if row["stage"] == "parse" else "missing_evidence"
        row.update(outcome=category, reason_class=category, error=f"{type(exc).__name__}: {exc}")
    row["total_s"] = round(time.monotonic() - started, 3)
    grade._write(out / "result.json", row)
    return row


def summarize(rows):
    return {
        "total": len(rows),
        "admitted": [i for i, row in enumerate(rows) if row["admitted"]],
        "excluded": [i for i, row in enumerate(rows) if not row["admitted"]],
        "outcomes": dict(Counter(row["outcome"] for row in rows)),
        "refusals": dict(Counter(f"{row['native_status']}/{row['reason_class']}" for row in rows
                                 if row.get("native_status") in ("invalid", "unsupported"))),
    }


def start(out, config):
    if out.is_relative_to(TREE) or TREE.is_relative_to(out):
        raise ValueError("use a new private directory outside the checkout")
    out.mkdir(mode=0o700, parents=True)
    grade._write(out / "manifest.json", config)
    tools = identify(config)
    grade._write(out / "tools.json", tools)
    return tools, grade._bench(config["bench_dir"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    config, out = grade._json(args.manifest), args.output.resolve()
    tools, bench = start(out, config)
    rows = [screen(case, config, tools, bench, out / f"{i:04d}") for i, case in enumerate(config["cases"])]
    if tools != identify(config):
        raise RuntimeError("tool drift, discard this batch")
    counts = summarize(rows)
    grade._write(out / "discovery.json", dict(tools=tools, rows=rows, **counts))
    print(json.dumps(counts, sort_keys=True))


if __name__ == "__main__":
    os.umask(0o077)
    main()
