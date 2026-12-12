"""Private, single-use paired confirmation. No results are written to stdout."""
from __future__ import annotations

import argparse
from collections import Counter, defaultdict
from datetime import datetime, timezone
import fcntl
import json
import os
from pathlib import Path
import re
import statistics
import uuid

from . import challenge, discovery, lineage, rsi_eval as grade
from .challenge import require

ARMS = ("comparator", "finalist")


def write(path, value):
    """A crash before rename leaves only an uncommitted temporary record."""
    tmp = path.with_name("." + uuid.uuid4().hex)
    with tmp.open("x") as stream:
        json.dump(value, stream, sort_keys=True, allow_nan=False, indent=2)
        stream.flush()
        os.fsync(stream.fileno())
    tmp.replace(path)
    fd = os.open(path.parent, os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def check_vault(root):
    require(root.is_absolute() and root.resolve(strict=True) == root and root.is_dir(), "unsafe vault")
    require(root.stat().st_uid == os.getuid() and root.stat().st_mode & 0o077 == 0, "private vault required")
    require(not any((p / ".git").exists() for p in (root, *root.parents)), "vault under source control")
    require(not any(root.is_relative_to(p) for p in (discovery.TREE, Path("/usr"), Path("/etc"))),
            "vault visible to candidate")


def register(root, inventory, additions):
    records = list(inventory["records"])
    for record in additions:
        path = grade._absolute(record["board"])
        if record["split"] != "visible":
            require(path.is_relative_to(root) and path.resolve(strict=True) == path
                    and path.name == "board.kicad_pcb", "use opaque local board paths")
            require(record["stratum"] in challenge.STRATA, "unrecognized stratum")
            require(record["local_use_reviewed"] is True, "permission review required")
            for suffix in grade.SIDECARS:
                require(not path.with_suffix(suffix).is_symlink(), "sidecar outside vault")
            require(not (path.parent / "fp-lib-table").is_symlink(), "library table outside vault")
        if record["split"] == "sealed":
            require(record["block"] not in inventory["opened"], "block already retired")
        pins = challenge.files(path)
        require(pins == record["files"], "input bytes changed")
        records.append({**record, "signatures": lineage.fingerprint(path)})
    return {**inventory, "records": records, "membership": lineage.families(records)}


def compare(a, b, endpoint):
    """Keep partial grades out of completion counts and compare like with like."""
    deltas = {}
    if any(not row.get("admitted") or "audit" not in row for row in (a, b)):
        return "attrition", deltas
    if (a["identity"] != b["identity"] or not a["request_sha256"]
            or a["request_sha256"] != b["request_sha256"] or a["input_opens"] != b["input_opens"]):
        return "incomparable", deltas
    deltas.update({k: b[k] - a[k] for k in ("work", "expansions", "wall_s")})
    deltas["clean_completions"] = int(b["complete"]) - int(a["complete"])
    if a["complete"] != b["complete"]:
        verdict = "loss" if a["complete"] else ("gain" if endpoint == "completion" else "tie")
        return verdict, deltas
    for key in ("opens", "introduced_errors", "vias", "track_length_mm"):
        deltas[key] = b["audit"][key] - a["audit"][key]
    if not a["complete"]:
        if a["status"] != b["status"] or deltas["opens"] > 0:
            return "loss", deltas
        return "tie", deltas
    # Apply the existing physical safety and work vetoes, including the
    # protection against new findings. Never turn performance into the endpoint.
    case = {"name": "case", "role": "holdout"}
    safe, _ = grade.compare({"case": {**a, "input_identity": a["identity"]}},
                            {"case": {**b, "input_identity": b["identity"]}}, [case], require_gain=False)
    if not safe:
        return "loss", deltas
    if endpoint == "quality":
        if (deltas["vias"], deltas["track_length_mm"]) < (0, 0):
            return "gain", deltas
        if (deltas["vias"], deltas["track_length_mm"]) > (0, 0):
            return "loss", deltas
    return "tie", deltas


def aggregate(rows):
    groups = defaultdict(list)
    for row in rows:
        if row["split"] == "sealed":
            groups[row["family"]].append(row)
    means, by_stratum = {}, defaultdict(list)
    for key, group in groups.items():
        weights = {"gain": 1, "tie": 0, "loss": -1}
        if any(r["verdict"] not in weights for r in group):
            means[key] = None
            continue
        mean = statistics.fmean(weights[r["verdict"]] for r in group)
        means[key] = mean
        by_stratum[group[0]["stratum"]].append(mean)
    observed = [v for v in means.values() if v is not None]
    sensitivity = {k: statistics.fmean(v for i, v in means.items() if i != k and v is not None)
                   for k in means if means[k] is not None and len(observed) > 1}
    protected = [r for r in rows if r["split"] == "protected"]
    counts = Counter(row["verdict"] for row in rows)
    gain_count = sum(value > 0 for value in observed)
    return dict(boards=rows, counts=dict(counts), families=means, gained_families=gain_count,
                family_mean=statistics.fmean(observed) if observed else None,
                stratum_means={k: statistics.fmean(v) for k, v in by_stratum.items()},
                leave_one_family_out=sensitivity,
                uncertainty="Descriptive family sensitivity only. Small samples do not establish population effects.",
                transfer_threshold_met=bool(protected and gain_count >= 2 and set(counts) <= {"gain", "tie"}))


def evaluate(record, arm, tools, out):
    case = dict(name="case", board=record["board"])
    require(challenge.files(Path(case["board"])) == record["files"], "case drift")
    row = discovery.screen(case, arm, tools, grade._bench(arm["bench_dir"]), out)
    if row["admitted"]:
        try:
            require({k: v["sha256"] for k, v in row["identity"]["files"].items()} == record["files"],
                    "input drift during staging")
            row["audit"] = challenge.audit_output(arm, row, grade._bench(arm["bench_dir"]), out)
        except Exception as exc:
            row.update(admitted=False, audit_error=str(exc))
    return row


def freeze(job):
    require(job["endpoint"] in ("completion", "quality"), "declare endpoint")
    require(isinstance(job["milestone"], str) and job["milestone"].strip(), "milestone required")
    pins = {}
    for arm in ARMS:
        config = job[arm]
        require(re.fullmatch(r"[0-9a-f]{40}", config["revision"]), "full build revision required")
        tools = discovery.identify(config)
        require(tools["sha256"]["engine"] == config["engine_sha256"], "engine pin mismatch")
        pins[arm] = tools
    a, b = (pins[k] for k in ARMS)
    require(a["revision"] != b["revision"] and a["sha256"]["engine"] != b["sha256"]["engine"],
            "identical revision or executable")
    for key in a["sha256"].keys() | b["sha256"].keys():
        if key not in ("engine", "observer"):
            require(a["sha256"].get(key) == b["sha256"].get(key), "unmatched grading tools")
    return pins


def query(root, inventory, folder, job):
    block = job["block"]
    require(block not in inventory["opened"], "retired block")
    selected = [(i, r, family) for i, (r, family) in enumerate(
        zip(inventory["records"], inventory["membership"], strict=True))
        if r["split"] == "protected" or (r["split"] == "sealed" and r["block"] == block)]
    require({r["split"] for _, r, _ in selected} == {"protected", "sealed"}, "incomplete block")
    pins = freeze(job)
    require(inventory["membership"] == lineage.families(inventory["records"]), "invalid family map")
    # Persist the exact comparison and retire the whole block BEFORE access to
    # any board. Abort or process death after this point still consumes it.
    write(folder / "frozen.json", dict(job=job, tools=pins, selected=selected))
    inventory["opened"][block] = folder.name
    write(root / "inventory.json", inventory)
    rows = []
    for index, record, family in selected:
        attempts = {}
        for arm in ARMS:
            try:
                attempts[arm] = evaluate(record, job[arm], pins[arm], folder / f"{index}-{arm}")
            except Exception as exc:
                attempts[arm] = {"outcome": "failed", "error": type(exc).__name__}
        try:
            verdict, deltas = compare(*(attempts[arm] for arm in ARMS), job["endpoint"])
        except (ValueError, KeyError, TypeError):
            verdict, deltas = "incomparable", {}
        rows.append(dict(board=index, family=family, split=record["split"], stratum=record["stratum"],
                         attempts=attempts, verdict=verdict, deltas=deltas))
        write(folder / "progress.json", rows)
    require(freeze(job) == pins, "tool drift during query")
    write(folder / "report.json", aggregate(rows))


def transact(root, action):
    check_vault(root)
    with (root / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        path = root / "inventory.json"
        if action == "register":
            require(path.exists() or not any(root.glob("query-*")), "missing prior inventory")
            prior = grade._json(path) if path.exists() else {"records": [], "opened": {}}
            write(path, register(root, prior, grade._json(root / "add.json")["records"]))
            return
        folder = root / ("query-" + uuid.uuid4().hex)
        folder.mkdir(mode=0o700)
        stamp = datetime.now(timezone.utc).isoformat()
        write(folder / "started.json", {"time": stamp})
        try:
            job = grade._json(root / "job.json")
            write(folder / "request.json", job)
            query(root, grade._json(path), folder, job)
        except Exception as exc:
            write(folder / "refused.json", {"error": str(exc)})
            raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["register", "query"])
    parser.add_argument("vault", type=Path)
    args = parser.parse_args()
    # Native libraries can write diagnostics directly to the process fds.
    with open(os.devnull, "w") as sink:
        os.dup2(sink.fileno(), 1)
        os.dup2(sink.fileno(), 2)
    try:
        transact(args.vault, args.action)
    except Exception:
        return 1
    return 0


if __name__ == "__main__":
    os.umask(0o077)
    raise SystemExit(main())
