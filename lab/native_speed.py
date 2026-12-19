"""Paired route-native and fixed-request timings for ordinary Linux release builds.

Run from the repository root with python3 -m lab.native_speed --help.
Each sample starts a new process and gets fresh destinations. No service,
campaign database, holdout, route cache or instrumented binary is required.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
from statistics import median
import subprocess
import sys
import time

from . import rsi_eval


def sha(data):
    return hashlib.sha256(data).hexdigest()


def write(path, obj):
    with path.open("x") as f:
        json.dump(obj, f, indent=2)
        f.write("\n")


def libraries(case, destination=None):
    project = Path(case["board"]).parent
    if not (project / "fp-lib-table").exists():
        return {}
    from . import project_libraries
    return project_libraries.inventory(project, destination)


# KiCad inserts missing legacy footprint fields with fresh identifiers
# on save. Retain every source identifier and all track/via/pad UUIDs.
HIDDEN_FIELD = re.compile(
    rb'(?m)^([ \t]*\(property "[^"\n]+" [^\n]*\n'
    rb'[ \t]*\(at [^\n]*\n(?:[ \t]*\(unlocked yes\)\n)?'
    rb'[ \t]*\(layer [^\n]*\n[ \t]*\(hide yes\)\n'
    rb'[ \t]*\(uuid ")([0-9a-f-]{36})("\))$'
)


def board_digest(board, source):
    def normalize(m):
        if m[2] in source:
            return m[0]
        return m[1] + b"<generated>" + m[3]

    return sha(HIDDEN_FIELD.sub(normalize, board))


def device_calls(log):
    """Count the router's optional CUDA status lines outside the timer."""
    counts = {}
    with log.open("rb") as stream:
        for line in stream:
            match = re.match(rb"^(route_(?:warm|contacts|nearest|forest)) .*?device_status=(-?\d+)(?:\s|$)", line)
            if match:
                codes = counts.setdefault(match[1].decode(), {})
                code = match[2].decode()
                codes[code] = codes.get(code, 0) + 1
    return counts


def measure(directory, name, cmd, cuda=None):
    """Use the child's wait4 record. RSS is a high-water mark, not a sum."""
    argv = list(map(str, cmd))
    env = None if cuda is None else dict(os.environ, KICAD_ROUTE_CUDA=cuda)
    path = directory / f"{name}.log"
    with path.open("xb") as log:
        load = os.getloadavg()[0]
        start = time.perf_counter_ns()
        with subprocess.Popen(argv, cwd=directory, stdin=subprocess.DEVNULL,
                              stdout=log, stderr=subprocess.STDOUT, env=env) as proc:
            _, status, usage = os.wait4(proc.pid, 0)
            elapsed = time.perf_counter_ns() - start
            proc.returncode = os.waitstatus_to_exitcode(status)
    record = dict(command=argv, exit=proc.returncode, wall_s=elapsed / 1e9, load=load,
                  cpu_s=usage.ru_utime + usage.ru_stime, peak_rss_kib=usage.ru_maxrss)
    if "KICAD_ROUTE_CUDA_TRACE" in os.environ:
        record["cuda_calls"] = device_calls(path)
    return record


def sample(directory, engine, bridge, case, identity, python, engine_sha, cuda=None):
    directory.mkdir()
    source, args, options, frozen = rsi_eval._stage_case(case, identity["input"], directory)
    if libraries(case, source.parent) != identity["libraries"]:
        raise ValueError(f"project-local library changed for {case['name']}")
    for entry in identity["libraries"].values():
        frozen[source.parent / entry["name"]] = entry["sha256"]
    output = directory / "output" / source.name
    output.parent.mkdir()
    op = directory / "operation.json"
    request = directory / "request.json"
    native = measure(directory, "native", [
        engine, "route-native", source, output, "--native-bridge", bridge,
        "--python", python, "--operation-result", op, "--save-request", request,
        "--timeout-ms", identity["input"]["route_timeout_ms"], *args,
    ], cuda)
    for path, expected in frozen.items():
        if rsi_eval._sha(path) != expected:
            raise ValueError(f"staged input changed: {path}")
    # Use the evaluator's provenance and publication checks. It also restores
    # the exact embedded request on an unsuccessful, unpublished solve.
    record = dict(timed_out=False, log=directory / "native.log", exit_code=native["exit"],
                  wall_s=native["wall_s"])
    result = rsi_eval._native_result(op, record, source, request, output, engine_sha, options)
    operation = json.loads(op.read_bytes())
    status = operation["status"]
    routing = operation.get("routing")
    if not routing or status not in {"complete", "unroutable", "budget_exhausted", "work_exhausted"}:
        raise ValueError(f"ineligible native result in {op}: {status}")
    publication = operation["publication"]
    if publication["ambiguous_termination"]:
        raise ValueError(f"unexpected publication in {op}")
    copper = board_digest(output.read_bytes(), source.read_bytes()) if output.exists() else None
    digest = result["request_sha256"]
    if not digest or digest != routing["request_sha256"]:
        raise ValueError(f"request digest mismatch in {op}")
    native.update(export=operation.get("export_backend"), apply=operation.get("apply_backend"),
                  phases=[(p["phase"], p["elapsed_ms"]) for p in operation["phases"]],
                  output_sha256=publication.get("output_sha256"))
    raw = directory / "replay.json"
    replay = measure(directory, "replay", [engine, "--threads", "1", request, raw], cuda)
    result = json.loads(raw.read_bytes())
    if (result.get("request_sha256") != digest or rsi_eval._sha(request) != digest
            or result["status"] not in {"complete", "unroutable", "budget_exhausted", "work_exhausted"}
            or replay["exit"] != rsi_eval.NATIVE_EXIT[result["status"]]):
        raise ValueError(f"ineligible replay in {raw}")
    key = dict(status=status, threads=operation["threads_used"], winner=operation.get("winning_arm"),
               routing=routing, board_sha256=copper, replay_sha256=rsi_eval._sha(raw),
               replay_status=result["status"],
               replay_states=result["expanded_states"], replay_work=result["work_used"])
    record = dict(native=native, replay=replay, identity=key)
    write(directory / "sample.json", record)
    return record


def _changed_fields(reference, current, prefix=""):
    for key in sorted(reference.keys() | current.keys()):
        path = prefix + key
        if key not in reference or key not in current:
            yield path
        elif isinstance(reference[key], dict) and isinstance(current[key], dict):
            yield from _changed_fields(reference[key], current[key], path + ".")
        elif reference[key] != current[key]:
            yield path


def check_pairs(samples):
    differences = []
    for case, builds in samples.items():
        if not builds["baseline"] or len(builds["baseline"]) != len(builds["candidate"]):
            raise ValueError(f"{case}: missing paired samples")
        reference = builds["baseline"][0]["identity"]
        for label, rows in builds.items():
            for i, row in enumerate(rows):
                current = row["identity"]
                if current != reference:
                    changes = list(_changed_fields(reference, current))
                    differences.append(f"{case}: {label} repeat {i} changed {changes}")
    if differences:
        raise ValueError("\n".join(differences))


def summarize(samples):
    """Grade the full panel before breaking it down by completion status."""
    check_pairs(samples)
    cases = {}
    completed = {}
    for case, builds in samples.items():
        reference = builds["baseline"][0]["identity"]
        native = reference["status"]
        replay = reference["replay_status"]
        cases[case] = dict(native_status=native, replay_status=replay,
                           repeats=len(builds["baseline"]), **_timings({case: builds}))
        if native == replay == "complete":
            completed[case] = builds
    return dict(case_count=len(samples), completed_count=len(completed),
                completed=_timings(completed) if completed else None,
                **_timings(samples), cases=cases)


def _timings(samples):
    """Sum per-case medians for paired samples with identical work."""
    totals = {}
    for case, builds in samples.items():
        reference = builds["baseline"][0]["identity"]
        for label, rows in builds.items():
            total = totals.setdefault(label, dict(replay_states=0, native_states=0))
            total["replay_states"] += reference["replay_states"]
            total["native_states"] += reference["routing"]["expanded_states"]
            for mode in ("native", "replay"):
                for field in ("wall_s", "cpu_s"):
                    key = f"{mode}_{field}"
                    total[key] = total.get(key, 0) + median(row[mode][field] for row in rows)
                peak = f"{mode}_max_rss_kib"
                total[peak] = max([total.get(peak, 0)] + [row[mode]["peak_rss_kib"] for row in rows])
    for total in totals.values():
        total["replay_states_per_second"] = total["replay_states"] / total["replay_wall_s"]
    base, candidate = totals["baseline"], totals["candidate"]
    return dict(totals=totals, native_wall_speedup=base["native_wall_s"] / candidate["native_wall_s"],
                replay_throughput_speedup=(candidate["replay_states_per_second"] /
                                           base["replay_states_per_second"]
                                           if base["replay_states"] else None))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("baseline", "candidate"):
        parser.add_argument(f"--{name}", required=True, nargs=2, type=Path, metavar=("ENGINE", "BRIDGE"))
        parser.add_argument(f"--{name}-cuda", choices=("auto", "off", "prewarm", "force"),
                            help=f"set KICAD_ROUTE_CUDA for {name} native and replay processes")
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--panel", type=Path, help="JSON cases in the RSI format, development only")
    source.add_argument("--board", type=Path, action="append", help="board and adjacent sidecars")
    parser.add_argument("--output", type=Path, required=True, help="new results directory")
    parser.add_argument("--python", default=sys.executable)
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--timeout-ms", type=int, default=900_000)
    args = parser.parse_args(argv)
    if args.repeats < 1 or args.timeout_ms < 1:
        parser.error("repeats and timeout-ms must be positive")
    if args.panel:
        cases = [c for c in json.loads(args.panel.read_bytes())["cases"] if c["role"] == "development"]
    else:
        cases = [dict(name=f"board-{i}", role="development", board=str(p.resolve()))
                 for i, p in enumerate(args.board)]
    if not cases or len({c["name"] for c in cases}) != len(cases):
        parser.error("need development cases with unique names")
    builds = {k: tuple(p.resolve(strict=True) for p in getattr(args, k)) for k in ("baseline", "candidate")}
    inputs = {c["name"]: dict(input=rsi_eval._case_inputs(c, args.timeout_ms)[1],
                             libraries=libraries(c)) for c in cases}
    root = args.output.resolve()
    root.mkdir(parents=True)
    tools = {str(p): rsi_eval._sha(p) for pair in builds.values() for p in pair}
    cuda = os.environ.get("KICAD_ROUTE_CUDA")
    modes = {label: getattr(args, f"{label}_cuda") or cuda for label in builds}
    write(root / "inputs.json", dict(cases=inputs, tools=tools, platform=platform.platform(),
          python=args.python, kicad=subprocess.check_output(["kicad-cli", "version"], text=True).strip(),
          cuda=cuda, cuda_modes=modes, cuda_trace="KICAD_ROUTE_CUDA_TRACE" in os.environ,
          repeats=args.repeats))
    samples = {c["name"]: {k: [] for k in builds} for c in cases}
    for n in range(args.repeats):
        for i, case in enumerate(cases):
            name = case["name"]
            for label in list(builds)[::(-1 if (n + i) % 2 else 1)]:
                path = root / f"{n}-{i}-{label}"
                row = sample(path, *builds[label], case, inputs[name], args.python,
                             tools[str(builds[label][0])], modes[label])
                samples[name][label].append(row)
                print(f"{n} {name} {label}  native {row['native']['wall_s']:.4f}s"
                      f" {row['identity']['status']}  replay {row['replay']['wall_s']:.4f}s"
                      f" {row['identity']['replay_status']}", flush=True)
    if any(rsi_eval._sha(Path(p)) != digest for p, digest in tools.items()):
        raise ValueError("executable or bridge changed during the run")
    # Preserve diagnostics for the entire panel when native DRC produces
    # different feedback on separate invocations. Never grade a subset.
    try:
        summary = summarize(samples)
    except ValueError as exc:
        write(root / "differences.json", str(exc).splitlines())
        raise
    write(root / "summary.json", summary)
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
