"""Evaluate committed router candidates against fixed KiCad boards."""
from __future__ import annotations

from collections import Counter
import hashlib
import importlib.util
import json
import math
import os
import re
import shutil
import statistics
import subprocess
import sys
from pathlib import Path

OP_SCHEMA = "kicad-route/native-operation/1"
NATIVE_EXIT = {
    "complete": 0,
    "unsupported": 2,
    "native_validation_failed": 2,
    "unroutable": 3,
    "budget_exhausted": 4,
    "work_exhausted": 5,
    "admission_exceeded": 6,
    "journal_exhausted": 6,
    "nesting_exhausted": 6,
    "operation_timeout": 6,
}
DEFAULT_LIMITS = {
    "max_work": 100_000_000,
    "max_items": 100_000,
    "max_search_entries": 1_000_000,
    "max_journal_entries": 1_000_000,
    "max_depth": 64,
}
CONTROLLED_FLAGS = {
    "--native-bridge", "--operation-result", "--project",
    "--python", "--save-request", "--timeout-ms",
}
FILE_FLAGS = {"--rules", "--limits"}
SIDECARS = (".kicad_pro", ".kicad_dru")
DRC_CONSOLE_ERROR = re.compile(r"(?im)^(?:\d{2}:\d{2}:\d{2}:\s*)?(?:fatal\s+)?error\b")
# Measure from a parent inside the PID namespace because the outer Bubblewrap
# supervisor's child usage does not include its namespaced descendants.
CHILD_CPU_TIMER = """
import resource
import subprocess
import sys

with open(sys.argv[1], 'xb') as log:
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    child = subprocess.run(sys.argv[2:], stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
cpu_s = (after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime)
print(f'{cpu_s:.9f}', flush=True)
raise SystemExit(child.returncode if child.returncode >= 0 else 128 - child.returncode)
"""


def _sha(path):
    with path.open("rb") as data:
        return hashlib.file_digest(data, "sha256").hexdigest()


def _json(path):
    data = json.loads(path.read_text())
    if not isinstance(data, dict):
        raise ValueError(f"expected a JSON object in {path}")
    return data


def _write(path, data):
    path.write_text(json.dumps(data, indent=2, sort_keys=True, allow_nan=False) + "\n")


def _absolute(raw):
    path = Path(raw)
    if not path.is_absolute():
        raise ValueError(f"expected an absolute path, received {path}")
    return path


def _command(argv, *, cwd=None):
    return subprocess.run(
        argv, cwd=cwd, check=True, capture_output=True, text=True, timeout=30,
    ).stdout.strip()


def _bench(path):
    spec = importlib.util.spec_from_file_location("rsi_krt_bench", _absolute(path) / "bench.py")
    bench = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(bench)
    return bench


def _case_inputs(case, timeout_ms, performance_repeats=0):
    name, role = case["name"], case["role"]
    if re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", name) is None:
        raise ValueError(f"invalid case name: {name!r}")
    if role not in {"development", "holdout"}:
        raise ValueError(f"invalid role for {name}: {role!r}")
    board = _absolute(case["board"])
    if board.suffix != ".kicad_pcb":
        raise ValueError(f"expected a KiCad board: {board}")
    args = case.get("args", [])
    if not isinstance(args, list) or any(not isinstance(arg, str) for arg in args):
        raise ValueError(f"router args for {name} must be a list of strings")
    fields = {"board": board}
    for suffix in SIDECARS:
        path = board.with_suffix(suffix)
        if path.exists() or path.is_symlink():
            fields[suffix] = path
    table = board.with_name("fp-lib-table")
    if table.exists() or table.is_symlink():
        fields[table.name] = table
    for position, arg in enumerate(args):
        flag = arg.split("=", 1)[0]
        if flag in CONTROLLED_FLAGS:
            raise ValueError(f"{name}: {flag} is set by the evaluator")
        if flag in FILE_FLAGS:
            if arg != flag or position + 1 == len(args) or flag in fields:
                raise ValueError(f"{name}: provide {flag} once, followed by an absolute path")
            fields[flag] = _absolute(args[position + 1])
    identity = {
        "name": name, "role": role, "args": args, "route_timeout_ms": timeout_ms,
        "performance_repeats": performance_repeats,
        "files": {key: {"name": path.name, "sha256": _sha(path)} for key, path in fields.items()},
        "default_limits": DEFAULT_LIMITS,
        "default_max_expansions": 100_000,
    }
    return fields, identity


def probe_sizes(config):
    value = config.get("development_probe_nets", [])
    sizes = value if isinstance(value, list) else [value]
    if (len(sizes) > 3 or any(type(size) is not int or not 1 <= size <= 32 for size in sizes)
            or sizes != sorted(set(sizes))):
        raise ValueError("development_probe_nets requires up to three increasing net counts from 1 to 32")
    return sizes


def probe_scope(request, drc, count):
    """Sample open nets across fanouts using only the untouched input board."""
    names = {n["id"]: n["name"] for n in request["nets"] if n["id"]}
    items = {item["id"]: names[item["net"]] for field in ("pads", "tracks", "vias", "zones")
             for item in request.get(field, []) if item.get("net") in names}
    opens = Counter()
    for link in drc["unconnected_items"]:
        endpoints = {items[e["uuid"]] for e in link["items"] if e["uuid"] in items}
        if len(endpoints) == 1:
            opens[endpoints.pop()] += 1
    # Native filters also match a leaf name. Skip ambiguous names and glob
    # metacharacters so the declared scope is exactly the scope being routed.
    leaves = {n.rsplit("/", 1)[-1] for n in names.values() if "/" in n}
    ranked = sorted((n for n in opens if n and n not in leaves and not n.startswith(("-", "!", "\\"))
                     and not any(c in n for c in "*?[")), key=lambda n: (opens[n], n))
    size = min(count, len(ranked))
    return [ranked[(2 * i + 1) * len(ranked) // (2 * size)] for i in range(size)]


def evaluation_inputs(config: dict) -> dict:
    """Return current case and grading identities for baseline reuse."""
    import pcbnew

    cases = config["cases"]
    if not cases or len({case["name"] for case in cases}) != len(cases):
        raise ValueError("evaluation requires nonempty, uniquely named cases")
    timeout_ms = config.get("route_timeout_ms", 120_000)
    if type(timeout_ms) is not int or timeout_ms <= 0:
        raise ValueError("route_timeout_ms must be a positive integer")
    repeats = config.get("performance_repeats", 0)
    if type(repeats) is not int or (repeats != 0 and repeats < 3):
        raise ValueError("performance_repeats must be 0 or an integer of at least 3")
    development = {case["name"] for case in cases if case["role"] == "development"}
    selected = config.get("performance_cases", sorted(development))
    if (not isinstance(selected, list) or any(not isinstance(name, str) for name in selected)
            or not set(selected) <= development or len(set(selected)) != len(selected)):
        raise ValueError("performance_cases must name distinct development cases")
    frontier = config.get("development_frontiers", False)
    if type(frontier) is not bool:
        raise ValueError("development_frontiers requires a boolean")
    return {
        "frontier_observer_sha256": _sha(Path(__file__).with_name("rsi_frontier.py")) if frontier else None,
        "frontier_bridge_sha256": _sha(Path(__file__).resolve().parents[1] / "tools/rust_engine_kicad.py") if frontier else None,
        "development_probe_nets": probe_sizes(config),
        "cases": [_case_inputs(case, timeout_ms, repeats if case["name"] in selected else 0)[1]
                  for case in cases],
        "native_bridge_sha256": _sha(_absolute(config["native_bridge"])) if config.get("native_bridge") else None,
        "evaluator_sha256": _sha(Path(__file__)),
        "isolate_sha256": _sha(Path(__file__).with_name("rsi_isolate.py")),
        "bench_sha256": _sha(_absolute(config["bench_dir"]) / "bench.py"),
        "tool_versions": {
            "cargo": _command(["cargo", "--version"]),
            "rustc": _command(["rustc", "--version"]),
            "kicad_cli": _command(["kicad-cli", "version"]),
            "pcbnew": pcbnew.GetBuildVersion(),
            "python": sys.version,
            "bridge_python": _command(["/usr/bin/python3", "--version"]),
        },
    }


def _stage_case(case, expected, out):
    fields, identity = _case_inputs(case, expected["route_timeout_ms"], expected["performance_repeats"])
    if identity != expected:
        raise ValueError(f"{case['name']}: input changed before staging")
    directory = out / "input"
    directory.mkdir()
    source = directory / fields["board"].name
    options = {}
    frozen = {}
    for key, path in fields.items():
        if key == "board":
            dest = source
        elif key in SIDECARS:
            dest = source.with_suffix(key)
        elif key == "fp-lib-table":
            dest = directory / key
        else:
            dest = directory / f"{key[2:]}.json"
            options[key] = dest
        shutil.copyfile(path, dest)
        frozen[dest] = identity["files"][key]["sha256"]
        if _sha(dest) != frozen[dest]:
            raise ValueError(f"{case['name']}: {path} changed during staging")
    args = list(case.get("args", []))
    for flag, staged in options.items():
        args[args.index(flag) + 1] = str(staged)
    # Pass the default limits explicitly so every build gets the same budget.
    if "--limits" not in options:
        options["--limits"] = directory / "limits.json"
        _write(options["--limits"], DEFAULT_LIMITS)
        frozen[options["--limits"]] = _sha(options["--limits"])
        args += ["--limits", str(options["--limits"])]
    if "--max-expansions" not in args:
        args += ["--max-expansions", str(identity["default_max_expansions"])]
    return source, args, options, frozen


def _geometry(path):
    """Record pad identities, nets and poses independently of native routing."""
    import pcbnew

    board = pcbnew.LoadBoard(str(path))
    footprints = []
    for fp in board.GetFootprints():
        pos = fp.GetPosition()
        pads = []
        for pad in fp.Pads():
            at = pad.GetPosition()
            pads.append((pad.m_Uuid.AsString(), pad.GetNumber(), pad.GetNetname(),
                         at.x, at.y, pad.GetOrientationDegrees() % 360,
                         pad.GetLayerSet().FmtHex()))
        footprints.append((fp.m_Uuid.AsString(), fp.GetReference(), pos.x, pos.y,
                           fp.GetOrientationDegrees() % 360, fp.GetLayer(),
                           sorted(pads)))
    return {"copper_layers": board.GetCopperLayerCount(), "footprints": sorted(footprints)}


def _checked(record, label):
    if record["timed_out"] or record["exit_code"] != 0:
        raise RuntimeError(f"{label} failed (see {record['log']})")


def _drc(board, source, bench, out, timeout_s):
    out.mkdir()
    staged = out / source.name
    shutil.copyfile(board, staged)
    bench.copy_rules(source, staged)
    report = out / "drc.json"
    record = bench.run(
        ["kicad-cli", "pcb", "drc", "--format", "json", "--severity-all",
         "--all-track-errors", "--refill-zones", "--output", report, staged],
        out / "drc.log", cwd=out, timeout=timeout_s,
    )
    _checked(record, "independent KiCad DRC")
    if DRC_CONSOLE_ERROR.search((out / "drc.log").read_text()):
        raise RuntimeError(f"KiCad DRC reported a tool error (see {record['log']})")
    data = _json(report)
    if (not data.get("kicad_version")
            or not isinstance(data.get("violations"), list)
            or not isinstance(data.get("unconnected_items"), list)):
        raise ValueError(f"incomplete KiCad DRC report: {report}")
    if any(row["type"] == "rule_compile_error" for row in data["violations"]):
        raise ValueError(f"KiCad could not load the grading rules: {report}")
    return staged, report, data


def _grade_output(board, source, bench, out, timeout_s, before_report, before_geometry):
    staged, report, data = _drc(board, source, bench, out, timeout_s)
    after_geometry = _geometry(board)
    _write(out / "geometry.json", after_geometry)
    geometry_ok = before_geometry == after_geometry
    new_findings = Counter(bench.findings(report)) - Counter(bench.findings(before_report))
    introduced = Counter()
    for (kind, _), count in new_findings.items():
        introduced[kind] += count
    opens = len(data["unconnected_items"])
    return {
        "geometry_ok": geometry_ok,
        "passes": geometry_ok and not opens and not introduced,
        "opens": opens,
        "introduced_errors": sum(introduced.values()),
        "introduced_by_type": dict(sorted(introduced.items())),
        "introduced_findings": [[kind, list(items)]
                                for kind, items in sorted(new_findings.elements())],
        "kicad_version": data["kicad_version"],
        "input_drc_report": str(before_report),
        "output_drc_report": str(report),
        **bench.copper(staged),
    }


def grade(board: Path, source: Path, bench_dir: Path, out: Path, *, timeout_s: int = 120) -> dict:
    """Independently grade a saved board using the source board's rules."""
    board, source, out = Path(board).resolve(), Path(source).resolve(), Path(out).resolve()
    out.mkdir(parents=True)
    bench = _bench(bench_dir)
    _, before_report, _ = _drc(source, source, bench, out / "input-grade", timeout_s)
    before_geometry = _geometry(source)
    _write(before_report.parent / "geometry.json", before_geometry)
    return _grade_output(board, source, bench, out / "output-grade", timeout_s,
                         before_report, before_geometry)


def _revision(tree):
    if _command(["git", "status", "--porcelain", "--untracked-files=all"], cwd=tree):
        raise ValueError(f"candidate working tree is not clean: {tree}")
    return _command(["git", "rev-parse", "--verify", "HEAD"], cwd=tree)


def _regular(path):
    return not path.is_symlink() and path.is_file()


def _native_result(operation, record, board, request_path, routed, engine_sha, options):
    label = str(operation.parent)
    if record["timed_out"] or not _regular(operation):
        raise RuntimeError(f"{label}: no structured native result (see {record['log']})")
    op = _json(operation)
    status = op.get("status")
    if (op.get("schema") != OP_SCHEMA or status not in NATIVE_EXIT
            or op.get("exit_code") != NATIVE_EXIT[status]
            or record["exit_code"] != NATIVE_EXIT[status]):
        raise RuntimeError(f"{label}: unexpected native operation status {status!r} "
                           f"(exit {record['exit_code']}, see {operation})")
    if op["binary"]["binary_sha256"] != engine_sha:
        raise RuntimeError(f"{label}: native operation used an unexpected engine binary")
    if op["source"]["source_sha256"] != _sha(board):
        raise RuntimeError(f"{label}: native operation used an unexpected input board")

    summary = op.get("routing")
    complete = status == "complete"
    published = op["publication"]["published"]
    if (published is not complete or routed.parent.is_symlink() or routed.is_symlink()
            or routed.exists() != complete or (complete and not routed.is_file())):
        raise RuntimeError(f"{label}: inconsistent native board publication")
    if complete and op["publication"]["output_sha256"] != _sha(routed):
        raise RuntimeError(f"{label}: native output board differs from its operation result")
    req = op["request"]
    request_sha = req.get("request_sha256")
    if complete or request_sha is not None:
        if not complete and not request_path.exists():
            # The native command publishes --save-request only on completion.
            embedded = req.get("request_json")
            if not isinstance(embedded, str):
                raise RuntimeError(f"{label}: native failure is missing its routing request")
            request_bytes = embedded.encode()
            if hashlib.sha256(request_bytes).hexdigest() != request_sha:
                raise RuntimeError(f"{label}: embedded request differs from its operation result")
            with request_path.open("xb") as retained:
                retained.write(request_bytes)
        if not _regular(request_path) or request_sha != _sha(request_path):
            raise RuntimeError(f"{label}: native request differs from its operation result")
        expected = {
            "project": board.with_suffix(".kicad_pro"), "dru": board.with_suffix(".kicad_dru"),
            **{flag[2:]: path for flag, path in options.items()},
        }
        for key, path in expected.items():
            sha = _sha(path) if path.is_file() else None
            if req.get(f"{key}_sha256") != sha:
                raise RuntimeError(f"{label}: native operation used unexpected {key} bytes")
    if complete and (not summary or summary["status"] != "complete"):
        raise RuntimeError(f"{label}: complete operation has no complete routing summary")
    return {
        "status": status, "complete": complete, "reason": op.get("reason"),
        "work": summary["work_used"] if summary else None,
        "expansions": summary["expanded_states"] if summary else None,
        "elapsed_ms": op["budgets"]["wall_elapsed_ms"],
        "wall_s": record["wall_s"],
        "request_sha256": request_sha,
        "routed_sha256": op["publication"]["output_sha256"] if complete else None,
    }


def _read_cpu_s(log):
    elapsed = float(log.read_text().strip())
    if not math.isfinite(elapsed) or elapsed <= 0:
        raise ValueError(f"invalid native child CPU measurement: {log}")
    return elapsed


def _repeated_grade(primary, repeated):
    fields = ("request_sha256", "geometry_ok", "opens", "introduced_errors",
              "introduced_findings", "vias", "track_length_mm", "track_segments")
    return repeated["passes"] and all(primary[key] == repeated[key] for key in fields)


def evaluate(tree: Path, config: dict, out: Path) -> dict:
    """Build a clean candidate and return independent metrics keyed by case name."""
    if __package__:
        from .rsi_isolate import candidate_env
    else:
        from rsi_isolate import candidate_env

    tree, out = Path(tree).resolve(), Path(out).resolve()
    revision = _revision(tree)
    build_cache = _absolute(config["build_cache"])
    bench = _bench(config["bench_dir"])
    inputs = evaluation_inputs(config)
    out.mkdir(parents=True)
    _write(out / "inputs.json", inputs)
    target = (build_cache / hashlib.sha256(os.fsencode(tree)).hexdigest()[:20]).resolve()
    target.mkdir(parents=True, exist_ok=True)
    build_work = out / "build-work"
    build_work.mkdir()
    build = bench.run(
        candidate_env(
            ["cargo", "build", "--release", "--locked", "--offline",
             "--manifest-path", tree / "rust-engine/Cargo.toml", "--target-dir", target],
            tree=tree, workdir=build_work, cache=target,
        ),
        out / "cargo.log", cwd=build_work, timeout=config.get("build_timeout_s", 600),
    )
    _checked(build, "offline Cargo build")
    if _revision(tree) != revision:
        raise RuntimeError(f"candidate revision changed during build: {tree}")
    engine = out / "kicad-route-engine"
    built_engine = target / "release/kicad-route-engine"
    if built_engine.parent.is_symlink() or not _regular(built_engine):
        raise RuntimeError(f"Cargo build did not produce a regular executable: {built_engine}")
    shutil.copy2(built_engine, engine)
    engine_sha = _sha(engine)
    bridge = tree / "tools/rust_engine_kicad.py"
    shared_bridge = None
    if inputs["native_bridge_sha256"]:
        shared_bridge = out / "rust_engine_kicad.py"
        shutil.copyfile(_absolute(config["native_bridge"]), shared_bridge)
        if _sha(shared_bridge) != inputs["native_bridge_sha256"]:
            raise RuntimeError("native bridge changed during staging")
        bridge = shared_bridge
    _write(out / "build.json", {"revision": revision, "engine_sha256": engine_sha,
                               "bridge_sha256": _sha(bridge), **build})
    timeout_s = config.get("grade_timeout_s", 120)

    def run_case(case, identity, case_out, *, input_grade=None, measure_cpu=False):
        case_out.mkdir()
        native = case_out / "native"
        native.mkdir()
        source, args, options, frozen = _stage_case(case, identity, native)
        if input_grade is None:
            _, report, _ = _drc(source, source, bench, case_out / "input-grade", timeout_s)
            geometry = _geometry(source)
            _write(report.parent / "geometry.json", geometry)
            input_grade = report, geometry
        before_report, before_geometry = input_grade
        routed_dir = native / "routed"
        routed_dir.mkdir()
        routed = routed_dir / source.name
        operation, request_path = (native / "operation.json", native / "request.json")
        route_timeout = identity["route_timeout_ms"]
        command = [engine, "route-native", source, routed, "--operation-result", operation,
                   "--save-request", request_path, "--native-bridge", bridge, "--python", "/usr/bin/python3",
                   "--timeout-ms", str(route_timeout), *args]
        log = case_out / "route.log"
        if measure_cpu:
            command = ["/usr/bin/python3", "-I", "-c", CHILD_CPU_TIMER, native / "engine.log", *command]
            log = case_out / "cpu.log"
        argv = candidate_env(command, tree=tree, workdir=native, executable=engine, bridge=shared_bridge)
        route = bench.run(argv, log, cwd=native, timeout=route_timeout / 1000 + 30)
        try:
            for path, sha in frozen.items():
                if path.parent.is_symlink() or not _regular(path) or _sha(path) != sha:
                    raise RuntimeError(f"{case['name']}: staged input changed during evaluation: {path.name}")
            metrics = _native_result(operation, route, source, request_path, routed, engine_sha, options)
            if measure_cpu:
                route["cpu_s"] = _read_cpu_s(log)
        finally:
            _write(case_out / "process.json", route)
        if metrics["complete"]:
            metrics.update(_grade_output(routed, source, bench, case_out / "output-grade",
                                         timeout_s, before_report, before_geometry))
        else:
            metrics.update(dict.fromkeys(("opens", "introduced_errors", "introduced_by_type",
                                          "introduced_findings", "geometry_ok", "vias",
                                          "track_length_mm", "track_segments")))
            metrics["passes"] = False
            metrics["input_drc_report"] = str(before_report)
        metrics["input_identity"] = identity
        return metrics, input_grade, route.get("cpu_s")

    observer_attempted = False
    observer = None
    result = {}
    for case, identity in zip(config["cases"], inputs["cases"], strict=True):
        case_out = out / case["name"]
        metrics, input_grade, _ = run_case(case, identity, case_out)
        if (inputs["frontier_observer_sha256"] and case["role"] == "development"
                and metrics["status"] in ("work_exhausted", "budget_exhausted") and metrics["expansions"]):
            if __package__:
                from . import rsi_frontier
            else:
                import rsi_frontier
            if not observer_attempted:
                observer = rsi_frontier.build(tree, out, build_cache, bench, config.get("build_timeout_s", 600))
                observer_attempted = True
            if observer is None:
                metrics["frontier_unavailable"] = "route-unit observer could not be built for this revision"
            else:
                saved, error = rsi_frontier.replay(tree, observer, case_out, metrics,
                                                   identity["route_timeout_ms"] / 1000 + 30, bench)
                if saved is None:
                    metrics["frontier_unavailable"] = error
                else:
                    source = next((case_out / "native/input").glob("*.kicad_pcb"))
                    partial = _grade_output(saved, source, bench, saved.parent / "grade",
                                            timeout_s, *input_grade)
                    _write(saved.parent / "metrics.json", partial)
                    metrics["frontier"] = {key: partial[key] for key in (
                        "geometry_ok", "opens", "introduced_errors", "introduced_findings", "vias", "track_length_mm")}
        sizes = inputs["development_probe_nets"]
        if (sizes and case["role"] == "development" and not metrics["passes"]
                and metrics.get("request_sha256") and "--nets" not in case.get("args", [])):
            request = _json(case_out / "native/request.json")
            input_drc = _json(input_grade[0])
            probes = []
            for count in sizes:
                scope = probe_scope(request, input_drc, count)
                if not scope or any(p["nets"] == scope for p in probes):
                    continue
                probe = {**case, "args": [*case.get("args", []), "--nets", *scope]}
                probe_identity = _case_inputs(probe, identity["route_timeout_ms"])[1]
                probe_out = case_out / f"net-probe-{count}"
                partial, _, _ = run_case(probe, probe_identity, probe_out, input_grade=input_grade)
                _write(probe_out / "metrics.json", partial)
                summary = {key: partial[key] for key in (
                    "status", "reason", "geometry_ok", "opens", "introduced_errors", "request_sha256")}
                probes.append(dict(summary, nets=scope, input_opens=len(input_drc["unconnected_items"])))
            metrics["net_probe"] = probes
        samples = []
        if metrics["passes"]:
            for index in range(identity["performance_repeats"]):
                repeat_out = case_out / f"performance-{index + 1:02d}"
                repeated, _, cpu_s = run_case(case, identity, repeat_out, input_grade=input_grade,
                                              measure_cpu=True)
                repeated["cpu_s"] = cpu_s
                _write(repeat_out / "metrics.json", repeated)
                if not _repeated_grade(metrics, repeated):
                    metrics["performance_error"] = f"repeat {index + 1} changed the request or physical grade"
                    samples.clear()
                    break
                samples.append(cpu_s)
        metrics["performance_cpu_s"] = samples
        _write(case_out / "metrics.json", metrics)
        result[case["name"]] = metrics
    if _revision(tree) != revision:
        raise RuntimeError(f"candidate revision changed during evaluation: {tree}")
    _write(out / "metrics.json", result)
    return result


def _valid_score(score):
    if score["status"] not in NATIVE_EXIT or score["complete"] is not (score["status"] == "complete"):
        return False
    if not score["complete"]:
        return score["passes"] is False
    counters = ("opens", "introduced_errors", "vias", "work", "expansions")
    count_by_type = score["introduced_by_type"]
    length = score["track_length_mm"]
    return (
        score["geometry_ok"] is True
        and all(type(score[key]) is int and score[key] >= 0 for key in counters)
        and isinstance(count_by_type, dict)
        and all(type(value) is int and value > 0 for value in count_by_type.values())
        and sum(count_by_type.values()) == score["introduced_errors"]
        and score["passes"] is (score["opens"] == 0 and score["introduced_errors"] == 0)
        and type(length) in (int, float) and math.isfinite(length) and length >= 0
    )


def _performance_gain(before, after):
    repeats = after["input_identity"].get("performance_repeats", 0)
    old = before.get("performance_cpu_s", [])
    new = after.get("performance_cpu_s", [])
    if repeats < 3 or len(old) != repeats or len(new) != repeats:
        return ""
    if not all(type(sample) in (int, float) and math.isfinite(sample) and sample > 0
               for sample in [*old, *new]):
        return ""
    if any(a - b < max(0.05, a * 0.05) for a, b in zip(old, new, strict=True)):
        return ""
    return (f"external CPU time fell from {statistics.median(old):.3f} s to "
            f"{statistics.median(new):.3f} s (median of {repeats} matched repeats)")


def compare(base: dict, candidate: dict, cases: list[dict], *, require_gain: bool = True, research: bool = False) -> tuple[bool, str]:
    """Protect every case and, by default, require a measured development gain."""
    names = {case["name"] for case in cases}
    if len(names) != len(cases) or names != base.keys() or names != candidate.keys():
        return False, "evaluations must cover exactly the same cases"
    gains = []
    costs = []
    for case in cases:
        name = case["name"]
        before, after = base[name], candidate[name]
        if before["input_identity"] != after["input_identity"]:
            return False, f"{name}: different board, sidecars or routing options"
        if (before.get("request_sha256") and after.get("request_sha256")
                and before["request_sha256"] != after["request_sha256"]):
            return False, f"{name}: different native routing request"
        if not _valid_score(before) or not _valid_score(after):
            return False, f"{name}: invalid physical measurements or changed footprint/pad geometry"
        if after.get("performance_error"):
            return False, f"{name}: {after['performance_error']}"
        if not after["complete"]:
            comparable_frontiers = (research and case["role"] == "development"
                                    and before.get("frontier") and after.get("frontier")
                                    and {before["status"], after["status"]} <= {"budget_exhausted", "work_exhausted"})
            if before["status"] != after["status"] and not comparable_frontiers:
                return False, f"{name}: completion/status regressed ({before['status']} to {after['status']})"
            continue
        if not before["complete"]:
            if after["opens"] or after["introduced_errors"]:
                return False, f"{name}: newly saved board has opens or introduced errors"
            improvement = "completed routing"
        else:
            for key in ("opens", "introduced_errors", "vias"):
                if after[key] > before[key]:
                    return False, f"{name}: {key} increased ({before[key]} to {after[key]})"
            for kind, count in sorted(after["introduced_by_type"].items()):
                if count > before["introduced_by_type"].get(kind, 0):
                    return False, f"{name}: introduced {kind} errors increased"
            old_findings = Counter((kind, tuple(items)) for kind, items in before["introduced_findings"])
            new_findings = Counter((kind, tuple(items)) for kind, items in after["introduced_findings"])
            if new_findings - old_findings:
                return False, f"{name}: introduced a DRC finding absent from the incumbent output"
            for key, slack in (
                ("track_length_mm", max(0.1, before["track_length_mm"] * 0.03)),
                ("work", max(1, before["work"] * 0.10)),
                ("expansions", max(1, before["expansions"] * 0.10)),
            ):
                if after[key] - before[key] > slack + 1e-9:
                    return False, f"{name}: {key} increased materially ({before[key]} to {after[key]})"
                if after[key] > before[key]:
                    costs.append(f"{name}: {key} increased from {before[key]} to {after[key]}")
            measures = ("opens", "introduced_errors")
            if after["passes"]:
                measures += ("vias", "track_length_mm")
            improvement = ", ".join(
                key for key in measures if after[key] < before[key]
            )
            if not improvement and case["role"] == "development" and before["passes"] and after["passes"]:
                improvement = _performance_gain(before, after)
        if improvement and case["role"] == "development":
            gains.append(f"{name}: {improvement}")
    if require_gain and not gains:
        return False, "no measured development gain"
    return True, ". ".join([*gains, *costs]) or "protected measurements hold"
