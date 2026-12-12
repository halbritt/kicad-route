"""Offline warm continuation experiment. Never write to the campaign ledger."""
import argparse
from pathlib import Path
import time

if __package__:
    from . import rsi, rsi_repair as repair
else:
    import rsi
    import rsi_repair as repair


def sweep(run, initial, directory, *, attempts=8, clock=time.monotonic):
    directory.mkdir()
    best = initial
    work = run.budgets["work_limits"]["max_work"]
    expansions = run.budgets["max_expansions"]
    start = clock()
    deadline = start + run.identity["route_timeout_ms"] / 1000
    tried, calls = set(), []
    stop = "trial limit"
    for i in range(attempts):
        if clock() >= deadline or min(work, expansions) <= 0:
            stop = "exhausted"
            break
        report = rsi.read(Path(best["metrics"]["output_drc_report"]))
        gaps = [pair for pair in repair.targets(report, run.request) if pair[0] not in tried]
        if not gaps:
            stop = "no distinct routable gaps"
            break
        action = repair.selection(gaps, 0)
        tried.add(action[0])
        try:
            new, note = run.trial(best, directory / str(i), action, remaining=(work, expansions, deadline))
        except (TimeoutError, RuntimeError) as exc:
            calls.append({"net": action[0], "error": str(exc)})
            stop = "unverified attempt"
            break
        calls.append(dict(repair.cost(note), net=action[0], changed=note["changed"]))
        if (any(type(note.get(k)) is not int or not 0 <= note[k] <= cap
                for k, cap in [("work", work), ("expansions", expansions)])
                or note["status"] == "timeout" or clock() > deadline):
            stop = "unverified or late charge"
            break
        work -= note["work"]
        expansions -= note["expansions"]
        if new is not best and repair.improves(best["metrics"], new["metrics"]):
            best = new
    return {"stop": stop, "calls": calls, "wall_s": clock() - start,
            "remaining": {"work": work, "expansions": expansions} if not stop.startswith("unverified") else None,
            "continued": repair.metric_summary(best["metrics"])}


def experiment(config, measurement, names, output):
    if not set(names) <= {c["name"] for c in config["cases"] if c["role"] == "development"}:
        raise ValueError("only development cases may be studied")
    output.mkdir(parents=True)
    config = dict(config, state_dir=str(output))
    data = rsi.read(measurement)
    for name, run, _, control in repair.measured_cases(config, measurement, names):
        if run is None:
            rsi.write(output / (name + ".json"), control)
            continue
        folder = output / name
        folder.mkdir()
        original = run.saved(run.source, run.grade(run.source, folder / "original"))
        initial = run.initial(original, data["metrics"][name], folder)
        pair = control["paired"]
        if repair.metric_summary(initial["metrics"]) != pair["first_slice"]:
            raise ValueError("initial grade changed before continuation")
        result = sweep(run, initial, folder / "sweep")
        treatment = dict(pair, continued=result["continued"])
        def arm(grade):
            return {name: {"inputs": data["inputs"], "paired": grade}}
        gain, veto = repair.compare_pairs(arm(pair), arm(treatment), [run.case])
        rsi.write(output / (name + ".json"), dict(result, control=pair, revision=data["revision"],
                  inputs=data["inputs"], gain=gain if result["remaining"] else "", veto=veto))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("config", "measurement", "output"):
        parser.add_argument(key, type=Path)
    parser.add_argument("cases", nargs="+")
    args = parser.parse_args()
    experiment(rsi.read(args.config), args.measurement, args.cases, args.output)
