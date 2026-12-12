"""Profile expensive component joins on exact failed development requests."""
import hashlib
import json
from pathlib import Path
import shutil
import tempfile

if __package__:
    from . import rsi, rsi_eval, rsi_frontier
    from .rsi_isolate import candidate_env
else:
    import rsi
    import rsi_eval
    import rsi_frontier
    from rsi_isolate import candidate_env


JOIN = """    let result = join_from_first(
        engine, net, groups, budget, expanded, history, frontier, batch,
    );
"""
MEASURE_JOIN = '''    let start_exp = *expanded;
    let mut observed_frontier = frontier;
    let result = join_from_first(
        engine, net, groups, budget, expanded, history, observed_frontier.as_deref_mut(), batch,
    );
    {
        let spent = expanded.saturating_sub(start_exp);
        let exhausted = result.as_ref().err().is_some_and(|e| matches!(e.status,
            crate::model::Status::BudgetExhausted | crate::model::Status::WorkExhausted));
        thread_local! {
            static COSTLY: std::cell::RefCell<Vec<(u64, serde_json::Value)>> = Default::default();
        }
        COSTLY.with(|slot| {
            let mut top = slot.borrow_mut();
            let qualifies = spent > 0 && (top.len() < 3 || spent > top.last().unwrap().0);
            if !qualifies && !exhausted { return; }
            let f = observed_frontier.as_deref();
            let sample = |items: &[crate::components::Copper<'_>]| {
                items.first().map(|c| c.copper_bounds())
            };
            let join = serde_json::json!({
                "net_id": net, "expansions": spent, "group_count": groups.len(),
                "source_items": groups[0].len(), "other_items": groups[1..].iter().map(Vec::len).sum::<usize>(),
                "source_first_item_bounds_nm": sample(&groups[0]),
                "next_group_first_item_bounds_nm": groups.get(1).and_then(|g| sample(g)),
                "status": result.as_ref().err().map(|e| &e.status),
                "observed_fixed_probe": f.and_then(|x| x.static_probes().first()).map(|x| format!("{x:?}")),
                "observed_generated_probe": f.and_then(|x| x.probes().first()).map(|x| format!("{x:?}")),
            });
            if qualifies {
                top.push((spent, join.clone()));
                top.sort_by_key(|x| std::cmp::Reverse(x.0));
                top.truncate(3);
            }
            let profile = serde_json::json!({"phase": "join_from_first",
                "most_expensive_joins": top.iter().map(|x| &x.1).collect::<Vec<_>>()});
            std::fs::write("joins.json", profile.to_string()).expect("write join profile");
            if exhausted {
                std::fs::write("exhausted-join.json", join.to_string()).expect("write exhausted join");
            }
        });
    }
'''
UNIT = '''        std::fs::write("active-unit.json", serde_json::json!({
            "nets": u.nets, "starting_expansions": *expanded, "starting_work": tx.engine.work.used()
        }).to_string()).expect("write active unit");
'''


def read_small(path):
    if path.is_symlink() or not path.is_file() or path.stat().st_size > 16_384:
        raise ValueError(f"missing or oversized {path.name}")
    return json.loads(path.read_bytes())


COSTS = ("work", "expansions", "via_legality", "blocker_analysis", "blocker_enumeration", "sampled_tree")
STAGES = ("solve", "initial", "recovery", "attempt", "surface_attempt", "sampled_attempt",
          "join", "sampled_join", "ripup", "exchange", "rescue", "plan")


def ledger_summary(path, metrics):
    """Validate a bounded replay against the independently observed native charges.

    The trace is candidate output. Only known keys, bounded integers and selected
    enum values go to the proposal. Keep the legacy directional profile alongside
    these whole-join readings for baseline comparability.
    """
    if path.is_symlink() or not path.is_file() or path.stat().st_size > 4 * 1024 * 1024:
        raise ValueError("missing or oversized solve trace")

    def count(n):
        if type(n) is not int or not 0 <= n < 2**64:
            raise ValueError("invalid solve trace counter")
        return n

    def charges(value):
        return {k: count(value[k]) for k in COSTS}

    try:
        report = json.loads(path.read_bytes())
        if (report["schema"] != "kicad-route/solve-trace/1" or report["arm"] != "baseline"
                or report["status"] != metrics["status"]):
            raise ValueError("solve trace arm or status differs from replay")
        ledger = report["ledger"]
        total = charges(ledger["totals"])
        stages = {k: charges(v) for k, v in ledger["stages"].items() if k in STAGES}
        if (any(total[k] != metrics[k] for k in ("work", "expansions"))
                or any(sum(stage[k] for stage in stages.values()) != total[k] for k in COSTS)):
            raise ValueError("solve trace charges do not reconcile")
        events, seen = ledger["events"], count(ledger["events_seen"])
        if not isinstance(events, list) or not seen or len(events) != min(4096, seen):
            raise ValueError("incomplete solve trace")
        joins = []
        for i, event in enumerate(events, 1):
            parent = event["parent"]
            valid_parent = (parent is None) if i == 1 else (0 < count(parent) < i)
            if count(event["id"]) != i or event["stage"] not in STAGES or not valid_parent:
                raise ValueError("invalid solve trace linkage")
            if event["stage"] in ("join", "sampled_join"):
                joins.append({"id": i, "parent": parent, "stage": event["stage"],
                              "net_id": count(event["unit"]["SingleNet"]),
                              "fixed_probes": count(event["fixed_probes"]),
                              "generated_probes": count(event["generated_probes"]),
                              **charges(event["inclusive"])})
        return {"arm": "baseline", "exclusive_by_stage": stages, "totals": total,
                "events_seen": seen, "omitted": seen - len(events),
                "top_recorded_joins_by_work": sorted(joins, key=lambda j: -j["work"])[:3]}
    except (KeyError, AttributeError, TypeError, RecursionError) as error:
        raise ValueError("invalid solve trace") from error


def native_phase_times(operation, request_sha256):
    """Milliseconds from the native operation only. Phase intervals can overlap."""
    if operation["request"]["request_sha256"] != request_sha256:
        raise ValueError("native phase times belong to a different request")
    phases = {}
    for record in operation["phases"]:
        phase = record["phase"]
        if phase not in ("measure_refilled_copper", "rust_refill_repair", "native_alternate_drc",
                         "native_apply_validate", "native_export", "rust_route"):
            continue
        duration = record["elapsed_ms"]
        if type(duration) is not int or not 0 <= duration < 2**64:
            raise ValueError("invalid native phase duration")
        phases[phase] = phases.get(phase, 0) + duration
    return phases


def measure(binary, tree, directory, native, metrics, bench, timeout, *, trace=False):
    directory.mkdir()
    request = directory / "request.json"
    shutil.copyfile(native / "request.json", request)
    if hashlib.sha256(request.read_bytes()).hexdigest() != metrics["request_sha256"]:
        raise ValueError("search profile request differs from measured board")
    result = directory / "result.json"
    prefix = ["/usr/bin/env", "KICAD_ROUTE_TRACE=1"] if trace else []
    cmd = candidate_env([*prefix, binary, request, result], tree=tree, workdir=directory, executable=binary)
    proc = bench.run(cmd, directory / "replay.log", cwd=directory, timeout=timeout)
    if proc["timed_out"] or proc["exit_code"] != rsi_eval.NATIVE_EXIT[metrics["status"]]:
        return {"unavailable": "profile replay returned a different exit or exceeded its deadline"}
    raw = read_small(result)
    if any(raw.get(k) != metrics[m] for k, m in (
            ("request_sha256", "request_sha256"), ("status", "status"), ("expanded_states", "expansions"),
            ("work_used", "work"))):
        return {"unavailable": "profile replay diverged from measured request, status or counters"}
    data = {"last_started_unit": read_small(directory / "active-unit.json")}
    if (directory / "joins.json").exists():
        data.update(read_small(directory / "joins.json"))
    if (directory / "exhausted-join.json").exists():
        data["exhausted_join"] = read_small(directory / "exhausted-join.json")
    if trace:
        data["solve_trace"] = ledger_summary(directory / "route-trace-0.json", metrics)
        operation = rsi_eval._json(native / "operation.json")
        data["native_phases_ms"] = native_phase_times(operation, metrics["request_sha256"])
    nets = {n["id"]: n["name"] for n in json.loads((native / "request.json").read_bytes())["nets"]}
    for join in [*data.get("most_expensive_joins", []), data.get("exhausted_join")]:
        if join:
            join["net_name"] = nets.get(join["net_id"], "")[:120]
    return data


def collect(tree, config, measurement, metrics, names):
    allowed = {case["name"] for case in config["cases"] if case["role"] == "development"}
    targets = [n for n in sorted(allowed.intersection(names)) if metrics[n].get("frontier")]
    if not targets or not config.get("development_frontiers"):
        return {}
    baseline = rsi.read(measurement)
    rev = rsi.git(tree, "rev-parse", "HEAD")
    if rev != baseline["revision"]:
        raise ValueError("search profile source differs from measured revision")
    identity = rsi.digest([rev, baseline["inputs"], hashlib.sha256(Path(__file__).read_bytes()).hexdigest(), targets])
    path = Path(config["state_dir"]) / "profiles" / identity
    path.mkdir(parents=True, exist_ok=True)
    cache_file = path / "profile.json"
    if cache_file.is_file():
        return rsi.read(cache_file)
    cache = Path(config["build_cache"])
    bench = rsi_eval._bench(config["bench_dir"])
    # Only this disposable clone gets log points. The physical grader and its
    # instrumented replay keep their original source and measurement identity.
    with tempfile.TemporaryDirectory(prefix="rsi-join-profile-", dir=cache) as tmp:
        work = Path(tmp)
        source = work / "source"
        rsi.git(work, "clone", "--quiet", "--no-checkout", "--local", tree, source)
        rsi.git(source, "checkout", "--quiet", "--detach", rev)
        search = source / "rust-engine/src/search.rs"
        loop = source / "rust-engine/src/negotiate.rs"
        a, b = search.read_text(), loop.read_text()
        if a.count(JOIN) != 1 or b.count(rsi_frontier.BOUNDARY) != 1:
            return {n: {"unavailable": "component-join observation point differs in this revision"} for n in targets}
        # Preserve the frozen frontier builder and support revisions predating
        # the feature. Only the disposable profiler enables this observer.
        manifest = source / "rust-engine/Cargo.toml"
        cargo = manifest.read_text()
        trace = "\nroute-trace = []\n" in cargo and (source / "rust-engine/src/trace.rs").is_file()
        if trace:
            manifest.write_text(cargo.replace("\nroute-trace = []\n",
                                              '\nroute-trace = []\ndefault = ["route-trace"]\n'))
        search.write_text(a.replace(JOIN, MEASURE_JOIN))
        loop.write_text(b.replace(rsi_frontier.BOUNDARY, rsi_frontier.BOUNDARY + UNIT))
        binary = rsi_frontier.build(source, work, cache, bench, config.get("build_timeout_s", 600))
        if binary is None:
            log = work / "frontier-build/cargo.log"
            if log.is_file():
                shutil.copyfile(log, path / "cargo.log")
            return {n: {"unavailable": "could not compile the search profiler"} for n in targets}
        output = {}
        for name in targets:
            native = measurement.with_suffix("") / name / "native"
            try:
                output[name] = measure(binary, source, work / name, native, metrics[name], bench,
                                       config.get("route_timeout_ms", 120000) / 1000 + 30, trace=trace)
            except (ValueError, OSError) as error:
                output[name] = {"unavailable": str(error)[:240]}
    if all("unavailable" not in record for record in output.values()):
        rsi.write(cache_file, output)
    return output
