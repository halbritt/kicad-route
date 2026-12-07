#!/usr/bin/env python3
"""Print the measured incumbent and recent decisions, optionally beside matched stock cells."""
import argparse
import json
from pathlib import Path


def load(path):
    return json.loads(path.read_text())


def stock_score(name, metric, path):
    record = load(path)
    identity = metric["input_identity"]
    hashes = {(".kicad_pcb" if key == "board" else key): value["sha256"]
              for key, value in identity["files"].items()}
    if (record["case"] != name or record["input_hashes"] != hashes
            or identity["args"] not in ([], ["--protect", "existing"])):
        return "different inputs or options"
    pin = record["stock_commit"][:10]
    if record["status"] != "scored":
        return f"{pin} {record['status']}"
    score = record["grade"]
    if metric.get("kicad_version") and metric["kicad_version"] != score["kicad_version"]:
        return "different KiCad versions"
    passed = "pass" if score["passes"] else "fail"
    return f"{pin} {passed}, {score['opens']} opens, {score['introduced_errors']} new errors, {score['vias']} vias, {score['track_length_mm']:.2f} mm"


def report(config):
    root = Path(config["state_dir"])
    state = load(root / "state.json")
    print(f"Campaign {state['ref']} · incumbent {state['incumbent']} · seed {state['seed']}")
    if state["active"]:
        print(f"Cycle {state['active']} in progress or awaiting recovery")
    if state["baseline"]:
        current = load(root / state["baseline"])
        print("\nMeasured boards at " + current["revision"])
        print("Board\tRole\tOutcome\tOpens\tNew DRC\tVias\tTrack mm\tWork\tStock reference")
        for name, metric in current["metrics"].items():
            role = metric["input_identity"]["role"]
            result = ("pass" if metric["passes"] else "failed grade") if metric["complete"] else metric["status"]
            reference = config.get("stock_references", {}).get(name)
            stock = stock_score(name, metric, Path(reference)) if reference else "—"
            print("\t".join(str(x) if x is not None else "—" for x in (
                name, role, result, metric["opens"], metric["introduced_errors"], metric["vias"],
                metric["track_length_mm"], metric["work"], stock)))
        frontiers = {name: m["frontier"] for name, m in current["metrics"].items() if "frontier" in m}
        if frontiers:
            print("\nUnfinished whole-board requests, last route-unit checkpoint")
            print("Board\tOpens\tNew DRC\tVias\tTrack mm")
            for name, m in frontiers.items():
                print(f'{name}\t{m["opens"]}\t{m["introduced_errors"]}\t{m["vias"]}\t{m["track_length_mm"]:.2f}')
        probes = {name: m["net_probe"] for name, m in current["metrics"].items() if "net_probe" in m}
        if probes:
            print("\nDevelopment net probes on the incumbent")
            print("Board\tSelected nets\tOutcome\tInput opens\tSaved-board opens\tNew DRC")
            for name, measurements in probes.items():
                for probe in measurements:
                    print("\t".join(str(x) if x is not None else "—" for x in (
                        name, ", ".join(probe["nets"]), probe["status"], probe["input_opens"],
                        probe["opens"], probe["introduced_errors"])))
    else:
        print("No finished baseline yet.")
    if research := state.get("research"):
        metrics = load(root / research["measurement"])["metrics"]
        print(f'\nResearch parent {research["candidate"]}, incumbent {state["incumbent"]}')
        print("Board\tIncumbent opens → research opens\tIncumbent new DRC → research new DRC")
        for name, measurement in metrics.items():
            old = current["metrics"][name].get("frontier")
            new = measurement.get("frontier")
            if old and new:
                print(f'{name}\t{old["opens"]} → {new["opens"]}\t'
                      f'{old["introduced_errors"]} → {new["introduced_errors"]}')
    continuation = root / "continuation/summary.json"
    if continuation.exists():
        print("\nMatched routing allowance from the original board, and separately accumulated copper")
        print("Board\tRole\tEngine\tFresh opens\tContinued opens\tAccumulated opens\tAccumulated new DRC")
        roles = {c["name"]: c["role"] for c in config["cases"]}
        for name, item in sorted(load(continuation).items()):
            if "skipped" in item:
                print(f'{name}\tskipped: {item["skipped"]}')
                continue
            pair, best = item["paired"], item["best"]
            print(f'{name}\t{roles.get(name, "removed")}\t{item["revision"][:10]}\t{pair["fresh"]["opens"]}'
                  f'\t{pair["continued"]["opens"]}\t{best["opens"]}\t{best["introduced_errors"]}')
    print("\nRecent cycles")
    for i in range(max(1, state["last"] - 9), state["last"] + 1):
        row = load(root / "runs" / f"{i:08d}" / "result.json")
        print(f"{i}\t{row['status']}\t{row['reason']}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", required=True, type=Path)
    try:
        report(load(parser.parse_args().config))
    except (OSError, ValueError, KeyError) as exc:
        parser.exit(1, f"rsi report: {exc}\n")
