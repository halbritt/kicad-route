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


def measure(binary, tree, directory, native, metrics, bench, timeout):
    directory.mkdir()
    request = directory / "request.json"
    shutil.copyfile(native / "request.json", request)
    if hashlib.sha256(request.read_bytes()).hexdigest() != metrics["request_sha256"]:
        raise ValueError("search profile request differs from measured board")
    result = directory / "result.json"
    cmd = candidate_env([binary, request, result], tree=tree, workdir=directory, executable=binary)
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
                                       config.get("route_timeout_ms", 120000) / 1000 + 30)
            except (ValueError, OSError) as error:
                output[name] = {"unavailable": str(error)[:240]}
    if all("unavailable" not in record for record in output.values()):
        rsi.write(cache_file, output)
    return output
