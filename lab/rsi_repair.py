"""Continue a native router's saved copper and measure cold and warm routing budgets."""
from collections import Counter
import fcntl
import json
import re
from pathlib import Path
import subprocess
import tempfile
import time

if __package__:
    from . import rsi, rsi_eval as ev, rsi_frontier
else:
    import rsi
    import rsi_eval as ev
    import rsi_frontier


def improves(old, new):
    if not new["geometry_ok"] or new["opens"] > old["opens"]:
        return False
    def findings(m):
        return Counter((kind, tuple(items)) for kind, items in m["introduced_findings"])
    previous, current = findings(old), findings(new)
    if current - previous:
        return False
    return (new["opens"] < old["opens"] or previous != current or
            (new["vias"] <= old["vias"] and new["track_length_mm"] <= old["track_length_mm"]
             and (new["vias"], new["track_length_mm"]) != (old["vias"], old["track_length_mm"])))


def literal_names(request):
    names = {n["name"] for n in request["nets"] if n["id"]}
    leaves = {n.rsplit("/", 1)[-1] for n in names if "/" in n}
    return {n for n in names - leaves if n and not n.startswith(("-", "!", "\\"))
            and not any(c in n for c in "*?[")}


def targets(report, request):
    names = {n["id"]: n["name"] for n in request["nets"] if n["id"]}
    items = {item["id"]: names[item["net"]] for field in ("pads", "tracks", "vias", "zones")
             for item in request.get(field, []) if item.get("net") in names}
    allowed = literal_names(request)
    nets = {}
    for gap in report["unconnected_items"]:
        for item in gap["items"]:
            name = items.get(item["uuid"])
            if name is None:
                # Copper generated since the original request has a new UUID.
                match = re.search(r"\[(.+)\]", item["description"])
                name = match[1] if match else None
            if name in allowed:
                nets.setdefault(name, []).append(item["pos"])
                break
    return sorted(nets.items(), key=lambda pair: (-len(pair[1]), pair[0]))


def selection(gaps, attempt):
    if not gaps:
        return None, None, 0
    sweep, index = divmod(attempt, len(gaps))
    name, points = gaps[index]
    # One fresh attempt per three sweeps. A deterministic restart with the
    # same revision and the same original board has no additional value.
    if attempt == 3 * len(gaps):
        return None, None, 0
    if attempt > 3 * len(gaps):
        sweep, index = divmod(attempt - 1, len(gaps))
        name, points = gaps[index]
    return name, points[(sweep // 3) % len(points)], (0, 1, 3)[sweep % 3]


def prepare(source, board, out, action=(None, None, 0)):
    helper = Path(__file__).with_name("rsi_repair_board.py")
    proc = subprocess.run(["/usr/bin/python3", helper, source, board, out, json.dumps(action)],
                          capture_output=True, text=True, timeout=120)
    if proc.returncode:
        raise ValueError(f"KiCad repair helper exited {proc.returncode}: {proc.stderr[-400:].strip()}")
    return json.loads(proc.stdout)


def offending_items(metrics):
    # Match the grader's multiset and take the UUIDs off the actual saved board.
    added = Counter((kind, tuple(items)) for kind, items in metrics["introduced_findings"])
    implicated = set()
    for row in rsi.read(Path(metrics["output_drc_report"]))["violations"]:
        items = row.get("items", [])
        key = row["type"], tuple(sorted(i["description"] for i in items))
        if row["severity"] == "error" and added[key]:
            implicated.update(i["uuid"] for i in items if i.get("uuid"))
            added[key] -= 1
    return sorted(implicated)


def metric_summary(m):
    return {key: m[key] for key in ("opens", "introduced_errors", "vias", "track_length_mm", "geometry_ok", "introduced_findings")}


class BoardRun:
    def __init__(self, config, case, artifacts, metric, bench, build):
        self.config, self.case, self.artifacts = config, case, artifacts
        self.identity = metric["input_identity"]
        self.source = Path(case["board"])
        self.bench, self.build = bench, build
        self.engine = artifacts / "kicad-route-engine"
        self.bridge = artifacts / "rust_engine_kicad.py"
        if not self.bridge.exists():
            self.bridge = Path(config["repo"]) / "tools/rust_engine_kicad.py"
        if ev._sha(self.bridge) != build["bridge_sha256"]:
            raise ValueError("measured native bridge is unavailable or changed")
        self.before = artifacts / case["name"] / "input-grade/drc.json"
        request_file = artifacts / case["name"] / "native/request.json"
        if ev._sha(request_file) != metric["request_sha256"]:
            raise ValueError("measured source request changed")
        self.request = rsi.read(request_file)
        self.budgets = rsi.read(request_file.with_name("operation.json"))["budgets"]
        self.geometry = ev._geometry(self.source)
        self.timeout = config.get("grade_timeout_s", 120)

    def grade(self, board, out):
        return ev._grade_output(board, self.source, self.bench, out, self.timeout, self.before, self.geometry)

    def saved(self, board, m):
        return {"board": str(board), "sha256": ev._sha(board), "metrics": m}

    def initial(self, original, metric, directory):
        base = self.artifacts / self.case["name"]
        if metric.get("complete"):
            board = base / "native/routed" / self.source.name
        elif metric.get("frontier"):
            board = base / "frontier" / self.source.name
        else:
            return original
        return self.consider(original, board, directory / "initial")

    def consider(self, best, board, directory, *, clean=True):
        directory.mkdir()
        checked = directory / self.source.name
        prepare(self.source, board, checked)
        m = self.grade(checked, directory / "grade")
        # A single failing trace can invalidate a large, useful partial route.
        # Recover its other copper if one bounded removal and independent regrade work.
        if clean and m["introduced_errors"] and m["geometry_ok"]:
            cleaned = directory / "cleaned" / self.source.name
            cleaned.parent.mkdir()
            removed = prepare(self.source, checked, cleaned, (None, None, 0, offending_items(m)))
            if removed:
                clean_metrics = self.grade(cleaned, directory / "cleaned-grade")
                rsi.write(directory / "removed.json", removed)
                if improves(best["metrics"], clean_metrics):
                    return self.saved(cleaned, clean_metrics)
        return self.saved(checked, m) if improves(best["metrics"], m) else best

    def trial(self, best, directory, action, multiplier=1, *, remaining=None):
        directory.mkdir()
        native = directory / "native"
        native.mkdir()
        src, args, options, frozen = ev._stage_case(self.case, self.identity, native)
        if ev._sha(Path(best["board"])) != best["sha256"]:
            raise ValueError("saved repair board changed")
        removed = []
        if best["sha256"] != frozen[src] or action[2]:
            removed = prepare(self.source, Path(best["board"]), src, action)
        requested = action[0]
        if requested:
            displaced = {item["net"] for item in removed}
            if displaced - literal_names(self.request):
                # An ambiguous filter cannot safely express the displaced net.
                # Revert the speculative removals and try the requested net alone.
                prepare(self.source, Path(best["board"]), src)
                removed, displaced = [], set()
            args += ["--nets", requested, *sorted(displaced - {requested})]
        timeout_ms = self.identity["route_timeout_ms"] * multiplier
        arg = args.index("--max-expansions") + 1
        args[arg] = str(int(args[arg]) * multiplier)
        limits = options["--limits"]
        settings = rsi.read(limits)
        settings["max_work"] = self.budgets["work_limits"]["max_work"] * multiplier
        if remaining is not None:
            work, expansions, deadline = remaining
            timeout_ms = min(timeout_ms, int((deadline - time.monotonic()) * 1000))
            if timeout_ms < 1 or work < 1 or expansions < 1:
                raise TimeoutError("continuation allowance exhausted during staging")
            settings["max_work"] = min(settings["max_work"], work)
            args[arg] = str(min(int(args[arg]), expansions))
        rsi.write(limits, settings)
        frozen[src], frozen[limits] = ev._sha(src), ev._sha(limits)
        routed = native / "routed" / src.name
        routed.parent.mkdir()
        op, req = native / "operation.json", native / "request.json"
        cmd = [self.engine, "route-native", src, routed, "--operation-result", op,
               "--save-request", req, "--native-bridge", self.bridge, "--python", "/usr/bin/python3",
               "--timeout-ms", str(timeout_ms), *args]
        tree = Path(self.config["repo"])
        argv = rsi_frontier.candidate_env(cmd, tree=tree, workdir=native, executable=self.engine, bridge=self.bridge)
        process = self.bench.run(argv, directory / "route.log", cwd=native, timeout=timeout_ms / 1000 + 30)
        if any(not ev._regular(p) or ev._sha(p) != sha for p, sha in frozen.items()):
            raise RuntimeError("native trial changed staged board or rules")
        m = ev._native_result(op, process, src, req, routed, self.build["engine_sha256"], options)
        board = routed if m["complete"] else None
        replay_start = time.monotonic()
        observer = self.artifacts / "frontier-build/observer"
        if board is None and m["status"] in ("work_exhausted", "budget_exhausted") and observer.is_file():
            board, why = rsi_frontier.replay(tree, observer, directory, m, timeout_ms / 1000 + 30, self.bench)
            if why:
                raise RuntimeError(why)
        m["replay_work"] = m["work"] if board is not None and not m["complete"] else 0
        m["replay_expansions"] = m["expansions"] if m["replay_work"] else 0
        grade_start = time.monotonic()
        result = self.consider(best, board, directory / "decision") if board else best
        note = {**m, "replay_s": grade_start - replay_start, "grade_s": time.monotonic() - grade_start,
                "net": requested, "removed": removed, "budget_work": settings["max_work"],
                "budget_expansions": int(args[arg]), "timeout_ms": timeout_ms,
                "changed": result is not best, "best": metric_summary(result["metrics"])}
        rsi.write(directory / "trial.json", note)
        return result, note


def cost(native):
    return {key: native.get(key) for key in ("status", "work", "expansions", "elapsed_ms", "replay_work", "replay_expansions", "replay_s", "grade_s")}


def paired(run, metric, original, initial, directory):
    """Two slices from the input versus one fresh route with both slices pooled."""
    directory.mkdir()
    gaps = targets(rsi.read(Path(initial["metrics"]["output_drc_report"])), run.request)
    warm = initial
    calls = [cost({**metric, "replay_work": metric["work"] if metric.get("frontier") else 0,
                   "replay_expansions": metric["expansions"] if metric.get("frontier") else 0})]
    if gaps:
        warm, trial = run.trial(initial, directory / "continued", selection(gaps, 0))
        calls.append(cost(trial))
    cold, trial = run.trial(original, directory / "fresh", (None, None, 0), multiplier=2)
    result = {"original_opens": original["metrics"]["opens"], "first_slice": metric_summary(initial["metrics"]),
              "continued": metric_summary(warm["metrics"]), "fresh": metric_summary(cold["metrics"]),
              "continued_calls": calls, "fresh_calls": [cost(trial)],
              "total_allowance": {k: trial[k] for k in ("budget_work", "budget_expansions", "timeout_ms")}}
    return result, warm, cold


def measured_pair(run, metric, path):
    # Only this experiment contributes to cross-revision comparisons. Its first
    # board is always the ordinary run from the original, including its cost.
    path.mkdir(parents=True, exist_ok=True)
    cache = path / "comparison.json"
    if cache.is_file():
        return rsi.read(cache)
    directory = Path(tempfile.mkdtemp(prefix="pair-", dir=path))
    original = run.saved(run.source, run.grade(run.source, directory / "original-grade"))
    initial = run.initial(original, metric, directory)
    pair, warm, cold = paired(run, metric, original, initial, directory / "comparison")
    best = cold if improves(warm["metrics"], cold["metrics"]) else warm
    result = {"paired": pair, "best": best}
    rsi.write(cache, result)
    return result


def step_case(run, path, experiment, seed, do_step):
    path.mkdir(parents=True, exist_ok=True)
    state_file = path / "state.json"
    state = rsi.read(state_file) if state_file.exists() else {"attempts": 0, "cursor": 0}
    revision = run.build["revision"]
    if "best" not in state or improves(state["best"]["metrics"], experiment["best"]["metrics"]):
        state.update(best=experiment["best"], cursor=0)
        rsi.write(state_file, state)
    if seed is not None:
        directory = Path(tempfile.mkdtemp(prefix="import-", dir=path))
        best = run.consider(state["best"], seed, directory / "seed", clean=False)
        if best is not state["best"]:
            state.update(best=best, cursor=0)
            rsi.write(state_file, state)
    best = state["best"]
    if ev._sha(Path(best["board"])) != best["sha256"]:
        raise ValueError("saved repair board changed")
    if state.get("revision") != revision:
        state.update(revision=revision, cursor=0)
        rsi.write(state_file, state)
    gaps = targets(rsi.read(Path(best["metrics"]["output_drc_report"])), run.request) if do_step else []
    # Exhaust the endpoints and exchange widths once per best board and router
    # revision. Idle cycles then cost no native calls until either changes.
    search_length = 1 + 3 * len(gaps) * max((len(points) for _, points in gaps), default=0)
    if gaps and state["cursor"] < search_length:
        action = selection(gaps, state["cursor"])
        directory = Path(tempfile.mkdtemp(prefix="attempt-", dir=path))
        state["attempts"] += 1
        state["cursor"] += 1
        state["last"] = {"status": "started", "directory": str(directory), "revision": revision}
        rsi.write(state_file, state)
        start = best
        if action[0] is None:
            start = run.saved(run.source, run.grade(run.source, directory / "original-grade"))
        try:
            candidate, trial = run.trial(start, directory / "route", action)
        except (ValueError, OSError, RuntimeError, subprocess.SubprocessError) as error:
            state["last"].update(status="failed", reason=str(error))
            rsi.write(state_file, state)
            raise
        if improves(best["metrics"], candidate["metrics"]):
            state.update(best=candidate, cursor=0)
        state["last"].update(trial)
        state["last"].update(before_opens=best["metrics"]["opens"], after_opens=state["best"]["metrics"]["opens"])
        rsi.write(state_file, state)
    last = state.get("last", {})
    diagnostic = ({key: last[key] for key in ("status", "work", "expansions", "before_opens", "after_opens")
                   if key in last} if last.get("revision") == revision else {})
    return {"last_attempt": diagnostic, "best": metric_summary(state["best"]["metrics"]), "attempts": state["attempts"],
            "paired": experiment["paired"], "revision": revision, "state": str(state_file)}


def measured_cases(config, measurement, names=None):
    data = rsi.read(measurement)
    artifacts = measurement.with_suffix("")
    build = rsi.read(artifacts / "build.json")
    if (build["revision"] != data["revision"]
            or build["engine_sha256"] != ev._sha(artifacts / "kicad-route-engine")):
        raise ValueError("measured router revision or binary changed")
    identities = ev.evaluation_inputs(config)
    if data["inputs"] != rsi.digest(identities):
        raise ValueError("router measurement is stale for this case set or toolchain")
    policy = rsi.digest([ev._sha(Path(__file__)), ev._sha(Path(__file__).with_name("rsi_repair_board.py"))])
    root = Path(config["state_dir"]) / "continuation"
    bench = ev._bench(Path(config["bench_dir"]))
    for case in config["cases"]:
        name = case["name"]
        if names is not None and name not in names:
            continue
        metric = data["metrics"][name]
        args = case.get("args", [])
        flags = {a for a in args if a.startswith("--")}
        allowed = {"--protect", "--max-expansions", "--limits", "--rules", "--grid-step"}
        protect = args[args.index("--protect") + 1] if "--protect" in args else None
        if flags - allowed or protect != "existing" or not metric.get("request_sha256"):
            yield name, None, None, {"skipped": "requires a native whole-board request protecting original copper"}
            continue
        run = BoardRun(config, case, artifacts, metric, bench, build)
        if run.budgets["max_expansions"] * 2 > 1_000_000 or run.budgets["work_limits"]["max_work"] * 2 > 1_000_000_000:
            yield name, None, None, {"skipped": "pooled budget would exceed the native engine limit"}
            continue
        path = root / name / rsi.digest({"identity": run.identity, "tools": identities["tool_versions"],
                                         "grader": identities["bench_sha256"], "evaluator": identities["evaluator_sha256"]})
        pair_path = path / "measurements" / rsi.digest([policy, data["inputs"], build["revision"],
                                                        build["engine_sha256"], build["bridge_sha256"]])
        experiment = measured_pair(run, metric, pair_path)
        yield name, run, path, {**experiment, "inputs": data["inputs"]}


def compare_measurements(config, previous, candidate, *, audit=None):
    def pairs(measurement):
        return {name: result for name, _, _, result in measured_cases(config, measurement)}
    return compare_pairs(pairs(previous), pairs(candidate), config["cases"], audit=audit)


def compare_pairs(previous, candidate, cases, *, audit=None):
    gains = []
    for case in cases:
        name = case["name"]
        old, new = previous.get(name, {}), candidate.get(name, {})
        left, right = old.get("paired", {}), new.get("paired", {})
        if (not old.get("inputs") or old["inputs"] != new.get("inputs")
                or not left.get("total_allowance") or left["total_allowance"] != right.get("total_allowance")):
            return "", f"{name}: missing comparable repair measurement"
        for arm in ("fresh", "continued"):
            before, after = left.get(arm, {}), right.get(arm, {})
            if any(type(m.get("opens")) is not int or m["opens"] < 0
                   or m.get("geometry_ok") is not True or not isinstance(m.get("introduced_findings"), list)
                   or m.get("introduced_errors") != len(m["introduced_findings"])
                   for m in (before, after)):
                return "", f"{name}: missing comparable {arm} grade"
            if audit is not None:
                def findings(m):
                    return Counter((kind, tuple(items)) for kind, items in m["introduced_findings"])
                prior, now = findings(before), findings(after)
                audit.setdefault(name, {})[arm] = {
                    "opens": [before["opens"], after["opens"]],
                    "added": sorted((now - prior).elements()), "removed": sorted((prior - now).elements())}
            if after["opens"] > before["opens"] or after["introduced_findings"]:
                return "", f"{name}: {arm} routing regressed"
            if before["opens"] == 0 and (after["vias"] > before["vias"] or after["track_length_mm"]
                    > before["track_length_mm"] + max(0.1, before["track_length_mm"] * 0.03)):
                return "", f"{name}: {arm} completed copper regressed"
            if arm == "continued" and case["role"] == "development" and after["opens"] < before["opens"]:
                gains.append(f'{name}: {before["opens"]} to {after["opens"]} opens with continued routing')
    return ". ".join(gains), ""


def run_campaign(config, *, seeds=None, cases=None, step=True):
    root, _ = rsi.campaign(config)
    with (root / "controller.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        state = rsi.read(root / "state.json")
        if state["active"] is not None:
            raise ValueError("cannot continue during an unfinished router iteration")
        selected = state.get("research", {}).get("measurement") or state["baseline"]
        if not selected:
            raise ValueError("measure the router baseline before continuing layouts")
        seeds = seeds or {}
        names = {c["name"] for c in config["cases"]}
        if set(seeds) - names or (cases is not None and set(cases) - names):
            raise ValueError("unknown repair case")
        development = {c["name"] for c in config["cases"] if c["role"] == "development"}
        if set(seeds) - development:
            raise ValueError("imports are supported only for development cases")
        summary_file = root / "continuation/summary.json"
        summary_file.parent.mkdir(exist_ok=True)
        summary = rsi.read(summary_file) if summary_file.exists() else {}
        for name, run, path, experiment in measured_cases(config, root / selected, cases):
            if run is None:
                if name in seeds:
                    raise ValueError(f"{name}: {experiment['skipped']}")
                summary[name] = experiment
            else:
                summary[name] = {**step_case(run, path, experiment, seeds.get(name), step and name in development),
                                 "inputs": experiment["inputs"]}
            rsi.write(summary_file, summary)
        return summary
