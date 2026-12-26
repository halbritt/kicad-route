#!/usr/bin/env python3
"""Run one measured router improvement cycle, or show the durable campaign state."""
import argparse
from collections import Counter
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from datetime import datetime, timezone

try:
    import rsi_schedule as schedule
except ModuleNotFoundError:
    from lab import rsi_schedule as schedule


def read(path):
    return json.loads(path.read_text())


def write(path, data):
    """Publish a complete file before changing any pointer that refers to it."""
    with tempfile.NamedTemporaryFile("w", dir=path.parent, delete=False) as f:
        try:
            json.dump(data, f, indent=2, sort_keys=True, allow_nan=False)
            f.write("\n")
            f.flush()
            os.fsync(f.fileno())
            os.replace(f.name, path)
        finally:
            Path(f.name).unlink(missing_ok=True)
    directory = os.open(path.parent, os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def git(tree, *args, stdin=None):
    result = subprocess.run(["git", "-C", str(tree), *map(str, args)], input=stdin,
                            capture_output=True, text=True, timeout=180)
    if result.returncode:
        raise RuntimeError(f"git {args[0]}: {result.stderr.strip()}")
    return result.stdout.rstrip("\n")


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, allow_nan=False).encode()).hexdigest()


def campaign(config):
    for key in ("repo", "state_dir", "build_cache", "bench_dir"):
        if not Path(config[key]).is_absolute():
            raise ValueError(f"{key} requires an absolute path")
    cases = config["cases"]
    if {c["role"] for c in cases} != {"development", "holdout"}:
        raise ValueError("cases require both development and holdout roles")
    if len({c["name"] for c in cases}) != len(cases):
        raise ValueError("case names must be unique")
    if any(not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", c["name"]) for c in cases):
        raise ValueError("case names must be simple file names")
    state = Path(config["state_dir"]).resolve()
    name = config.get("campaign", state.name)
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", name):
        raise ValueError("campaign requires a simple Git branch name")
    return state, "refs/heads/rsi/" + name


def initialize(root, repo, ref):
    path = root / "state.json"
    if not path.exists():
        write(path, {"repo": str(repo), "ref": ref, "seed": git(repo, "rev-parse", "--verify",
                                                                "refs/heads/main^{commit}"),
                     "incumbent": None, "baseline": None, "anchor": None, "active": None, "last": 0})
    state = read(path)
    if (state["repo"], state["ref"]) != (str(repo), ref):
        raise ValueError("this state directory belongs to another repository or campaign")
    if state["incumbent"] is None:
        store = root / "revisions.git"
        git(root, "init", "--bare", store)
        git(store, "config", "core.fsync", "committed")
        git(store, "fetch", "--no-tags", repo, state["seed"])
        if not git(store, "for-each-ref", "--format=%(objectname)", ref):
            git(store, "update-ref", ref, state["seed"], "0" * len(state["seed"]))
        if git(store, "rev-parse", ref) != state["seed"]:
            raise RuntimeError("campaign branch changed during initialization")
        state["incumbent"] = state["seed"]
        write(path, state)
    return state


def test_candidate(tree, config, out):
    from rsi_isolate import candidate_env

    target = Path(config["build_cache"]) / "rsi-cargo-test"
    target.mkdir(parents=True, exist_ok=True)
    work = out / "test-work"
    work.mkdir()
    command = candidate_env(["cargo", "test", "--locked", "--offline", "--target-dir", str(target),
                             "--manifest-path", str(tree / "rust-engine/Cargo.toml")],
                            tree=tree, workdir=work, cache=target)
    with (out / "cargo-test.log").open("w") as log:
        result = subprocess.run(["timeout", "--kill-after=10s", "20m", *command],
                                cwd=work, stdout=log, stderr=subprocess.STDOUT)
    if result.returncode not in (0, 101):
        raise RuntimeError(f"cargo test could not finish (exit {result.returncode}), see cargo-test.log")
    return result.returncode == 0


class Rejected(ValueError):
    pass


TEST_ATTRIBUTE = re.compile(r"(?m)^([ \t]*)#\s*\[\s*(?:cfg\s*\(\s*test\s*\)|test|bench)\s*\]")


def test_items(source):
    """Keep test-only Rust items byte-identical in the engine's rustfmt layout."""
    items = []
    pos = 0
    while attribute := TEST_ATTRIBUTE.search(source, pos):
        indent = attribute[1]
        # An item ends with its own closing brace or a same-indent declaration
        # such as 'mod tests;'. Unrecognized layout protects the remaining file.
        end = re.search(r"(?m)^" + indent + r"(?:\}[^\n]*|[^#\s][^\n]*[;}])[ \t]*$",
                        source[attribute.end():])
        pos = attribute.end() + end.end() if end else len(source)
        start = attribute.start()
        # Adjacent outer attributes can disable an otherwise unchanged test.
        while start and re.search(r"#\s*\[.*\]$", line := source[:start - 1].rsplit("\n", 1)[-1]):
            start -= len(line) + 1
        items.append(source[start:pos])
    return items


def apply_proposal(tree, patch):
    try:
        git(tree, "apply", "--index", "--whitespace=nowarn", "-", stdin=patch)
    except RuntimeError as error:
        raise Rejected(str(error)) from error
    # Check both sides of a rename, object type, and mode from the actual Git index.
    raw = git(tree, "diff", "--cached", "--raw", "--no-renames", "-z")
    entries = raw.rstrip("\0").split("\0") if raw else []
    paths = []
    for header, filename in zip(entries[::2], entries[1::2]):
        old_mode, new_mode = header[1:].split()[:2]
        path = Path(filename)
        if (not path.is_relative_to("rust-engine/src") or path.suffix != ".rs"
                or set(path.parts) & {"tests", "benches"} or path.stem in ("test", "tests", "bench", "benches")
                or path.stem.startswith(("test_", "bench_")) or path.stem.endswith(("_test", "_tests", "_bench", "_benches"))
                or {old_mode, new_mode} - {"000000", "100644"}):
            raise Rejected(f"proposal changes a file outside Rust production engine sources: {filename}")
        before = git(tree, "show", "HEAD:" + filename) if old_mode != "000000" else ""
        after = git(tree, "show", ":" + filename) if new_mode != "000000" else ""
        if test_items(before) != test_items(after):
            raise Rejected(f"proposal changes embedded Rust tests in {filename}")
        paths.append(filename)
    return paths


def finish(root, state, row, status, reason):
    row.update(status=status, reason=reason, finished=datetime.now(timezone.utc).isoformat())
    write(run_dir(root, row["iteration"]) / "result.json", row)
    state.update(active=None, last=row["iteration"])
    write(root / "state.json", state)
    return row


def run_dir(root, iteration):
    return root / "runs" / f"{iteration:08d}"


def promote(root, state, row):
    """Replayable commit crossing the boundary between the Git ref and JSON state."""
    store = root / "revisions.git"
    current = git(store, "rev-parse", state["ref"])
    if current == row["base"]:
        git(store, "update-ref", state["ref"], row["candidate"], row["base"])
    elif current != row["candidate"]:
        raise RuntimeError("campaign ref diverged during promotion; inspect state and revisions.git")
    state.pop("research", None)
    state.update(incumbent=row["candidate"], baseline=row["candidate_baseline"])
    return finish(root, state, row, "accepted", row["reason"])


def recover(root, state, config, evaluator):
    out = run_dir(root, state["active"])
    out.mkdir(parents=True, exist_ok=True)
    result = out / "result.json"
    row = read(result) if result.exists() else {"iteration": state["active"]}
    if row.get("status") in ("promoting", "accepted"):
        current = git(root / "revisions.git", "rev-parse", state["ref"])
        if current == row["base"] and digest(evaluator.evaluation_inputs(config)) != row["inputs"]:
            return finish(root, state, row, "errored", "evaluation inputs changed before promotion recovery")
        return promote(root, state, row)
    if row.get("finished"):
        if row.get("status") == "research":
            state["research"] = row["research"]
        state.update(active=None, last=row["iteration"])
        write(root / "state.json", state)
        return row
    return finish(root, state, row, "errored", "previous invocation stopped before completing this cycle")


def past(root, iteration):
    for i in range(iteration - 1, 0, -1):
        yield read(run_dir(root, i) / "result.json")


def development_summary(metrics, names):
    # Reports may contain absolute local paths, individual board item IDs, and
    # large lists of repeated findings. Supply measured quantities and causes.
    fields = ("status", "complete", "passes", "reason", "opens", "introduced_errors",
              "introduced_by_type", "geometry_ok", "vias", "track_length_mm", "track_segments",
              "work", "expansions", "elapsed_ms", "wall_s", "phase", "counters", "performance_cpu_s", "net_probe")
    rows = {name: {k: metrics[name][k] for k in fields if k in metrics[name]} for name in sorted(names)}
    for name, row in rows.items():
        if frontier := metrics[name].get("frontier"):
            row["frontier"] = {k: frontier[k] for k in ("opens", "introduced_errors", "geometry_ok", "vias", "track_length_mm")}
        elif "frontier_unavailable" in metrics[name]:
            row["frontier_unavailable"] = metrics[name]["frontier_unavailable"]
    return rows


def proposal_evidence(metrics, names, measurement):
    development = development_summary(metrics, names)
    for name, row in development.items():
        directory = measurement.with_suffix("") / name
        if row.get("passes") is False and (directory / "native/operation.json").is_file():
            if __package__:
                from .rsi_diagnostics import failure_diagnostics
            else:
                from rsi_diagnostics import failure_diagnostics
            try:
                row["failure_diagnostics"] = failure_diagnostics(directory)
            except (OSError, ValueError) as error:
                row["failure_diagnostics"] = {"unavailable": str(error)[:240]}
    return development


def clean_probe(probe):
    return (probe["status"] == "complete" and probe["geometry_ok"] is True
            and probe["introduced_errors"] == 0 and type(probe["opens"]) is int
            and 0 <= probe["opens"] <= probe["input_opens"])


def compare_checkpoints(previous, candidate, names):
    """Retain clean additional connections on comparable scoped development runs."""
    gains = []
    for name in sorted(names):
        before, after = previous[name], candidate[name]
        if "request_sha256" in before or "request_sha256" in after:
            if not before.get("request_sha256") or before["request_sha256"] != after.get("request_sha256"):
                return "", f"{name}: full request changed"
        if (after.get("passes") is True and after.get("complete") is True
                and after.get("geometry_ok") is True and after.get("opens") == after.get("introduced_errors") == 0):
            continue
        old_frontier = before.get("frontier")
        if old_frontier:
            new_frontier = candidate[name].get("frontier")
            if (not new_frontier or any(
                    f.get("geometry_ok") is not True or type(f.get("opens")) is not int or f["opens"] < 0
                    or not isinstance(f.get("introduced_findings"), list)
                    or f.get("introduced_errors") != len(f["introduced_findings"])
                    for f in (old_frontier, new_frontier))
                    or new_frontier["opens"] > old_frontier["opens"]
                    or not previous[name].get("request_sha256")
                    or previous[name]["request_sha256"] != candidate[name].get("request_sha256")):
                return "", f"{name}: full-request checkpoint geometry, request or open count regressed"
            def findings(frontier):
                return Counter((kind, tuple(items)) for kind, items in frontier["introduced_findings"])
            extra = findings(new_frontier) - findings(old_frontier)
            if extra:
                kind, items = next(iter(extra))
                return "", f"{name}: different checkpoint DRC finding: {kind} on {', '.join(items)}"
            if (new_frontier["opens"] < old_frontier["opens"]
                    or new_frontier["introduced_errors"] < old_frontier["introduced_errors"]):
                gains.append(f'{name}: {old_frontier["opens"]} to {new_frontier["opens"]} opens, '
                             f'{old_frontier["introduced_errors"]} to {new_frontier["introduced_errors"]} '
                             'new DRC errors at the full-request checkpoint')
        earlier = previous[name].get("net_probe", [])
        later = candidate[name].get("net_probe", [])
        if len(earlier) != len(later):
            return "", f"{name}: missing comparable net probe"
        for old, new in zip(earlier, later):
            if not old.get("request_sha256") or not new.get("request_sha256") or (
                old["nets"], old["request_sha256"], old["input_opens"]
            ) != (new["nets"], new["request_sha256"], new["input_opens"]):
                return "", f"{name}: net probe input changed"
            if not clean_probe(new):
                if clean_probe(old):
                    return "", f"{name}: previously clean net probe no longer passed its checks"
                continue
            before = old["opens"] if clean_probe(old) else old["input_opens"]
            if new["opens"] > before:
                return "", f"{name}: net probe opens increased"
            if new["opens"] < before:
                gains.append(f'{name}: {before} to {new["opens"]} whole-board opens on the {len(new["nets"])}-net probe')
    return ". ".join(gains), ""


def error_locations(path):
    """Distinguish equally described pads and zones, retaining multiplicity."""
    errors = Counter()
    for violation in read(Path(path))["violations"]:
        if violation["severity"] != "error":
            continue
        items = tuple(sorted((item["uuid"], item["pos"]["x"], item["pos"]["y"])
                             for item in violation["items"]))
        if not items or any(not uuid for uuid, _, _ in items):
            raise ValueError("missing error item identity")
        errors[violation["type"], items] += 1
    return errors


def evidence_guard(previous, candidate, config):
    for case in config["cases"]:
        name = case["name"]
        before, after = previous.get(name, {}), candidate.get(name, {})
        if not before.get("request_sha256") or before["request_sha256"] != after.get("request_sha256"):
            return f"{name}: missing or changed native request"
        errors = []
        for score in (before, after):
            if score.get("complete"):
                try:
                    errors.append(error_locations(score["output_drc_report"])
                                  - error_locations(score["input_drc_report"]))
                except (OSError, KeyError, TypeError, ValueError):
                    return f"{name}: missing native error locations"
            else:
                errors.append(Counter())
            if case["role"] != "development" or score.get("passes"):
                continue
            if (config.get("development_frontiers") and score.get("expansions")
                    and score.get("status") in ("work_exhausted", "budget_exhausted")
                    and not score.get("frontier")):
                return f"{name}: missing expected partial grade"
            if (config.get("development_probe_nets") and "--nets" not in case.get("args", [])
                    and not score.get("net_probe")):
                return f"{name}: missing expected scoped measurements"
        if errors[1] - errors[0]:
            return f"{name}: new native error identity or position"
    return ""


def compare_references(root, row, state, research, measurement, config, candidate, better):
    """Keep protected evidence private. Only the actual parent's development gain is feedback."""
    incumbent = root / state["baseline"]
    retained = root / research["measurement"] if research else incumbent
    references = {"retained": retained, "parent": measurement, "incumbent": incumbent,
                  "anchor": root / state["anchor"]}
    row["comparisons"] = {}
    decisions = row["decisions"] = {"full_gain": better}
    seen = {}
    first_veto = ""
    if config.get("continue_layouts"):
        if __package__:
            from .rsi_repair import compare_measurements
        else:
            from rsi_repair import compare_measurements
    for label, path in references.items():
        if path in seen:
            row["comparisons"][label] = seen[path]
            continue
        data = read(path)
        if (data["inputs"] != row["inputs"] or (path == measurement and data["revision"] != row["parent"])
                or (path == incumbent and data["revision"] != row["base"])
                or (path == retained and research and data["revision"] != research["candidate"])):
            raise Rejected(f"{label}: stale measurement")
        old = data["metrics"]
        record = seen[path] = row["comparisons"][label] = {
            "revision": data["revision"], "repairs": {},
            "deltas": {name: {k: [old[name].get(k), candidate[name].get(k)]
                             for k in ("status", "opens", "introduced_errors", "vias", "track_length_mm", "work", "expansions")
                             if old[name].get(k) != candidate[name].get(k)}
                       for name in row["development"]}}
        guard = evidence_guard(old, candidate, config)
        gain, partial = compare_checkpoints(old, candidate, row["development"]) if not guard else ("", "")
        repair = veto = ""
        needed = not first_veto or path == measurement
        record["repair_checked"] = bool(needed and not guard and config.get("continue_layouts"))
        if record["repair_checked"]:
            repair, veto = compare_measurements(config, path, run_dir(root, row["iteration"]) / "candidate.json",
                                                audit=record["repairs"])
        record.update(checkpoint_gain=gain, checkpoint_veto=partial, repair_gain=repair,
                      repair_veto=veto, evidence_veto=guard)
        if not first_veto and (guard or partial or veto):
            decisions["veto"] = label
            first_veto = guard or partial or veto

    def credit(path):
        report = seen[path]
        if better or any(report[k] for k in ("checkpoint_veto", "repair_veto", "evidence_veto")):
            return ""
        return ". ".join(filter(None, (report["checkpoint_gain"], report["repair_gain"])))

    gain = credit(measurement)
    decisions.update(retained_credit=bool(credit(retained)), parent_credit=bool(gain))
    if first_veto:
        row["feedback"] = "Candidate blocked by comparison checks."
        raise Rejected(first_veto)
    if better:
        return ""
    # Shadow disagreements must never displace a better retained checkpoint.
    if bool(gain) != bool(credit(retained)):
        row["feedback"] = "Checkpoint improvement did not agree across development references."
        raise Rejected(row["feedback"])
    return gain


class SuppliedPatch:
    def __init__(self, path, base):
        self.patch = path.read_text()
        self.base = base

    def propose(self, tree, options, development, history, out):
        if git(tree, "rev-parse", "HEAD") != self.base:
            raise Rejected("supplied patch base differs from current incumbent")
        return self.patch


@contextmanager
def phase(row, name):
    start = time.monotonic()
    try:
        yield
    finally:
        row.setdefault("seconds", {})[name] = time.monotonic() - start


PROTECTED_GAIN = "Development gain blocked by full-board protection."


def for_proposer(root, iteration, development_parent, *, inputs, parent, policy, compare):
    history = []
    for row in past(root, iteration):
        if (row.get("inputs") != inputs or row.get("policy") != policy or not row.get("served")
                or row.get("supplied") or (row.get("parent") != parent and not (
                    row.get("status") in ("accepted", "research") and row.get("candidate") == parent))):
            continue
        if not set(row.get("development", [])).issubset(development_parent):
            continue
        if "feedback" not in row:
            continue
        item = {k: row[k] for k in ("iteration", "patch_sha256", "paths", "hypothesis") if k in row}
        item["feedback"] = row["feedback"]
        measured = run_dir(root, row["iteration"]) / "candidate.json"
        if measured.exists():
            metrics = read(measured)["metrics"]
            item["development"] = development_summary(metrics, row["development"])
            # A full-panel decision may name a holdout. Recheck only the
            # development boards against the same proposal parent. Never
            # parse the protected reason or infer which reference vetoed it.
            if (item["feedback"] == PROTECTED_GAIN and row.get("parent") == parent
                    and item["development"].keys() == development_parent.keys()):
                visible = {name: metrics[name] for name in development_parent}
                cases = [{"name": name, "role": "development"} for name in development_parent]
                safe, reason = compare(development_parent, visible, cases, require_gain=False, research=True)
                if not safe:
                    item["feedback"] += f" Development-only check against the proposal parent found {reason}."
        history.append(item)
        if len(history) == 100:
            break
    return list(reversed(history))


def measured(evaluator, tree, config, out, label, revision, inputs):
    destination = out / label
    metrics = evaluator.evaluate(tree, config, destination)
    if set(metrics) != {c["name"] for c in config["cases"]}:
        raise RuntimeError("evaluation did not return every configured case exactly once")
    if digest(evaluator.evaluation_inputs(config)) != inputs:
        raise RuntimeError("evaluation inputs changed during measurement")
    if git(tree, "rev-parse", "HEAD") != revision or git(tree, "diff", "--name-only", "HEAD"):
        raise RuntimeError("measurement changed the router revision or source")
    result = {"revision": revision, "inputs": inputs, "metrics": metrics}
    write(out / (label + ".json"), result)
    return metrics


def cycle(root, state, config, evaluator, proposer, tree, baseline_only):
    number = state["last"] + 1
    state["active"] = number
    write(root / "state.json", state)
    out = run_dir(root, number)
    out.mkdir(parents=True)
    base = state["incumbent"]
    row = {"iteration": number, "status": "running", "base": base,
           "started": datetime.now(timezone.utc).isoformat()}
    write(out / "result.json", row)
    store = root / "revisions.git"
    try:
        identities = evaluator.evaluation_inputs(config)
        inputs = digest(identities)
        write(out / "inputs.json", identities)
        row.update(inputs=inputs, development=[c["name"] for c in config["cases"]
                                               if c["role"] == "development"])
        git(root, "clone", "--quiet", "--no-checkout", "--local", store, tree)
        git(tree, "checkout", "--quiet", "--detach", base)
        cached = read(root / state["baseline"]) if state["baseline"] else {}
        if (cached.get("revision"), cached.get("inputs")) != (base, inputs):
            baseline = measured(evaluator, tree, config, out, "baseline", base, inputs)
            state["baseline"] = str((out / "baseline.json").relative_to(root))
            state["anchor"] = state["baseline"]
            state.pop("research", None)
            write(root / "state.json", state)
        else:
            baseline = cached["metrics"]
        row["baseline"] = state["baseline"]
        row["anchor"] = state["anchor"]
        if baseline_only:
            return finish(root, state, row, "baseline", "incumbent measured")
        research = state.get("research", {})
        if research.get("inputs") != inputs or research.get("base") != base:
            research = {}
        supplied = isinstance(proposer, SuppliedPatch)
        source_policy = config.get("source_policy", "classic")
        if source_policy not in ("classic", "execution"):
            raise ValueError("invalid source policy")
        balanced = config.get("balanced_targets", False)
        observe = config.get("observations", False)
        correct = config.get("correct_once", False)
        families = config.get("challenge_cases", [])
        policy = digest([source_policy, balanced, families, observe, correct, config.get("codex_profile"),
                         config.get("proposal_timeout_seconds"),
                         *[hashlib.sha256(Path(__file__).with_name(f).read_bytes()).hexdigest()
                           for f in ("rsi_propose.py", "rsi_schedule.py", "rsi_contact.py", "rsi_profile.py")]])
        if "cairn_committee" in config:
            committee = Path(__file__).with_name("rsi_committee.py")
            policy = digest([policy, config["cairn_committee"], hashlib.sha256(committee.read_bytes()).hexdigest()])
        row.update(supplied=supplied, policy=policy)
        served = [r for r in past(root, number) if r.get("inputs") == inputs and r.get("policy") == policy
                  and r.get("served") and not r.get("supplied") and r.get("base") == base]
        turn = len(served) + 1 if balanced else number
        parent = base
        proposal_metrics = baseline
        measurement = root / state["baseline"]
        if research and turn % 4 and not supplied:
            parent = research["candidate"]
            git(tree, "checkout", "--quiet", "--detach", parent)
            measurement = root / research["measurement"]
            proposal_metrics = read(measurement)["metrics"]
        row["parent"] = parent
        if research and parent != base:
            origin = read(measurement)
            if origin["inputs"] != inputs or origin["revision"] != parent:
                raise Rejected("stale research parent")
        development = development_summary(proposal_metrics, row["development"])
        history = []
        if not supplied:
            development = proposal_evidence(proposal_metrics, row["development"], measurement)
            if config.get("development_frontiers"):
                if __package__:
                    from .rsi_profile import collect
                else:
                    from rsi_profile import collect
                for name, profile in collect(tree, config, measurement, proposal_metrics, development).items():
                    development[name]["search_profile"] = profile
            summary_file = root / "continuation/summary.json"
            if config.get("continue_layouts") and summary_file.is_file():
                for name, item in read(summary_file).items():
                    if name in development and item.get("revision") == parent and item.get("inputs") == inputs:
                        development[name]["repair_comparison"] = item["paired"]
                        if item.get("last_attempt"):
                            development[name]["repair_attempt"] = item["last_attempt"]
            development_parent = {name: proposal_metrics[name] for name in row["development"]}
            history = for_proposer(root, number, development_parent, inputs=inputs, parent=parent,
                                   policy=policy, compare=evaluator.compare)
            last = next((r for r in served if r["parent"] == parent), {})
            if observe and last.get("observation"):
                answer = last["observation"]
                if answer["target"] in development:
                    development[answer["target"]]["observation"] = answer["result"]
            if correct and last.get("correction") and not last.get("retry_of"):
                row["retry_of"] = last["iteration"]
                row["correction_target"] = last.get("selection", {}).get("target")
                history.append({"iteration": last["iteration"], "feedback":
                                "One correction attempt. " + last["correction"]})
        options = {k: config[k] for k in ("codex_profile", "proposal_timeout_seconds", "cairn_committee") if k in config}
        options.update(iteration=turn, source_policy=source_policy, record_selection=True)
        if not supplied and (balanced or observe):
            slot = schedule.target_plan(development, served, parent, families)
            if row.get("correction_target") in development:
                slot.update(kind="correction", target=row["correction_target"],
                            mechanism=development[row["correction_target"]].get("status", "unknown"))
            row["slot"] = slot
            options.update(target=slot["target"], observations=observe)
        options["timed_development"] = [name for name in sorted(development)
                                        if baseline[name].get("performance_cpu_s")]
        proposal_dir = out / "proposal"
        proposal_dir.mkdir()
        with phase(row, "proposal"):
            try:
                patch = proposer.propose(tree, options, development, history, proposal_dir)
                row["served"] = not supplied
            finally:
                if (proposal_dir / "selection.json").is_file():
                    row["selection"] = read(proposal_dir / "selection.json")
                    if not supplied and row["selection"].get("response_received"):
                        row["served"] = True
        hypothesis = proposal_dir / "hypothesis.json"
        if hypothesis.is_file():
            row["hypothesis"] = read(hypothesis)["hypothesis"]
        if git(tree, "status", "--porcelain") or git(tree, "rev-parse", "HEAD") != parent:
            raise RuntimeError("proposal generator changed the proposed base checkout")
        if patch is None or not patch.strip():
            row["feedback"] = "No patch proposed"
            if not supplied and observe and (kind := schedule.request(row.get("hypothesis", ""))):
                target = options["target"]
                visible = development[target].copy()
                visible.pop("observation", None)
                key = digest([policy, inputs, parent, target, kind, proposal_metrics[target]["request_sha256"],
                              visible.get("search_profile"), visible.get("failure_diagnostics")])
                prior = next((r for r in served if r.get("observation", {}).get("key") == key), None)
                if prior is None:
                    request_path = measurement.with_suffix("") / target / "native/request.json"
                    answer = schedule.observe(kind, visible, request_path=request_path,
                                              metric=proposal_metrics[target])
                    row["observation"] = {"key": key, "target": target, "kind": kind, "result": answer}
                else:
                    row["feedback"] = "Measurement already requested. Try another mechanism."
            return finish(root, state, row, "no-change", "proposer supplied no patch")
        (out / "proposal.patch").write_text(patch)
        row["patch_sha256"] = hashlib.sha256(patch.encode()).hexdigest()
        row["feedback"] = "Patch did not apply within the Rust engine implementation"
        row["paths"] = apply_proposal(tree, patch)
        if not row["paths"]:
            row["feedback"] = "Patch left the source unchanged"
            return finish(root, state, row, "no-change", "proposal leaves the source unchanged")
        row["tree"] = git(tree, "write-tree")
        for previous in past(root, number):
            if (previous.get("tree") == row["tree"] and previous.get("base") == base
                    and previous.get("inputs") == inputs and previous["status"] in ("accepted", "rejected", "research")):
                row["feedback"] = f'already measured in cycle {previous["iteration"]}'
                return finish(root, state, row, "no-change", row["feedback"])
        git(tree, "-c", "user.name=Router lab", "-c", "user.email=router-lab@localhost",
            "-c", "commit.gpgsign=false", "commit", "-q", "-m", f"Router improvement cycle {number}")
        del row["feedback"]
        row["candidate"] = git(tree, "rev-parse", "HEAD")
        write(out / "result.json", row)
        with phase(row, "test"):
            passed = test_candidate(tree, config, out)
        if not passed:
            if correct and not supplied and not row.get("retry_of"):
                row["correction"] = schedule.failure_category(out / "cargo-test.log")
            row["feedback"] = "Rust engine tests failed"
            raise Rejected("Rust engine tests failed; see cargo-test.log")
        with phase(row, "measurement"):
            candidate = measured(evaluator, tree, config, out, "candidate", row["candidate"], inputs)
        development_cases = [c for c in config["cases"] if c["role"] == "development"]
        _, row["feedback"] = evaluator.compare(
            {k: proposal_metrics[k] for k in development}, {k: candidate[k] for k in development}, development_cases)
        better, reason = evaluator.compare(baseline, candidate, config["cases"])
        row["full_decision"] = reason
        with phase(row, "protection"):
            gain = compare_references(root, row, state, research, measurement, config, candidate, better)
        if not better:
            if not gain:
                if parent != base:
                    # The worker started from research copper. Explain its
                    # marginal result against the same development boards.
                    delta = row["feedback"]
                    row["feedback"] = f"No additional checkpoint gain over the research parent. {delta}"
                    raise Rejected(f"No additional checkpoint gain over the research parent. Full-board decision: {reason}")
                if row["feedback"] != reason:
                    row["feedback"] += " No promotable full-board gain."
                raise Rejected(reason)
            for protected in (baseline, read(root / state["anchor"])["metrics"]):
                safe, protection = evaluator.compare(protected, candidate, config["cases"], require_gain=False, research=True)
                if not safe:
                    row["feedback"] = PROTECTED_GAIN
                    raise Rejected(f"research gain blocked by full-board protection: {protection}")
            # Keep the measured source reachable independently of the incumbent.
            git(store, "fetch", "--no-tags", tree, f'+{row["candidate"]}:refs/rsi/research')
            row["research"] = {"base": base, "inputs": inputs, "candidate": row["candidate"],
                               "measurement": str((out / "candidate.json").relative_to(root))}
            state["research"] = row["research"]
            row["feedback"] = gain
            return finish(root, state, row, "research", gain)
        if state["baseline"] != state["anchor"]:
            anchor = read(root / state["anchor"])
            if anchor["inputs"] != inputs:
                raise RuntimeError("anchor and incumbent used different evaluation inputs")
            protected, anchor_reason = evaluator.compare(anchor["metrics"], candidate, config["cases"],
                                                         require_gain=False)
            if not protected:
                row["feedback"] = "Development gain blocked by anchor protection."
                raise Rejected(f"against initial measurements: {anchor_reason}")
        git(store, "fetch", "--no-tags", tree, f'+{row["candidate"]}:refs/rsi/last-measured-gain')
        row.update(status="promoting", reason=reason,
                   candidate_baseline=str((out / "candidate.json").relative_to(root)))
        write(out / "result.json", row)
    except Rejected as error:
        row["veto"] = str(error)
        return finish(root, state, row, "rejected", str(error))
    except Exception as error:
        return finish(root, state, row, "errored", f"{type(error).__name__}: {error}")
    # Once the intent is durable, an interrupted ref update must go through recovery.
    return promote(root, state, row)


def once(config, evaluator, proposer, baseline_only=False):
    root, ref = campaign(config)
    root.mkdir(parents=True, exist_ok=True)
    with (root / "controller.lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return {"status": "busy", "reason": "another cycle is running"}
        # Private ordinary clone, no registrations in 'git worktree list'. A killed
        # process leaves at most one clone which its own next invocation reclaims.
        cache = Path(config["build_cache"]) / "rsi-scratch"
        cache.mkdir(parents=True, exist_ok=True)
        tree = cache / digest(str(root))
        if tree.exists():
            shutil.rmtree(tree)
        if (root / "state.json").exists():
            state = initialize(root, Path(config["repo"]).resolve(), ref)
            if state["active"] is not None:
                return recover(root, state, config, evaluator)
        reserve = config.get("min_free_gib", 10)
        if type(reserve) not in (int, float) or not 0 <= reserve <= 1_000_000:
            raise ValueError("min_free_gib must be a finite nonnegative number")
        for location in (root, cache):
            free = shutil.disk_usage(location).free / 2**30
            if free < reserve:
                raise RuntimeError(f"{location} has {free:.2f} GiB free, below min_free_gib {reserve}")
        state = initialize(root, Path(config["repo"]).resolve(), ref)
        if git(root / "revisions.git", "rev-parse", ref) != state["incumbent"]:
            raise RuntimeError("campaign ref differs from its recorded incumbent; inspect revisions.git")
        try:
            return cycle(root, state, config, evaluator, proposer, tree, baseline_only)
        finally:
            if tree.exists():
                shutil.rmtree(tree)


def status(config):
    root, ref = campaign(config)
    if not (root / "state.json").is_file():
        return f"Campaign {ref} has not started."
    state = read(root / "state.json")
    lines = [f'Campaign {state["ref"]} in {root / "revisions.git"}',
             f'Incumbent {state["incumbent"]} (seed {state["seed"]})']
    if state["active"]:
        lines.append(f'Active or interrupted cycle {state["active"]}')
    elif state["incumbent"] and git(root / "revisions.git", "rev-parse", state["ref"]) != state["incumbent"]:
        lines.append("Campaign ref has changed outside the controller")
    if state["baseline"]:
        lines.append(f'Baseline {root / state["baseline"]}')
        lines.append(f'Initial measurements for these inputs {root / state["anchor"]}')
    if research := state.get("research"):
        lines.append(f'Research parent {research["candidate"]} (independent development measurements)')
    if state["last"]:
        out = run_dir(root, state["last"])
        last = read(out / "result.json")
        lines.extend([f'Cycle {last["iteration"]} {last["status"]}: {last["reason"]}', f'Evidence {out}'])
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", required=True, type=Path)
    commands = parser.add_subparsers(dest="command", required=True)
    once_cmd = commands.add_parser("once")
    mode = once_cmd.add_mutually_exclusive_group()
    mode.add_argument("--baseline-only", action="store_true")
    mode.add_argument("--patch", type=Path, help="measure an existing engine patch through the same gates")
    once_cmd.add_argument("--patch-base", help="full incumbent commit the supplied patch was built against")
    repair = commands.add_parser("repair", help="continue graded layouts and compare equal routing budgets")
    repair.add_argument("--case", action="append", dest="cases")
    repair.add_argument("--seed", nargs=2, action="append", metavar=("CASE", "ROUTER_BOARD"))
    commands.add_parser("status")
    args = parser.parse_args()
    try:
        config = read(args.config)
        if args.command == "status":
            print(status(config))
            return 0
        import rsi_repair
        if args.command == "repair":
            seeds = {name: Path(path).resolve(strict=True) for name, path in args.seed or ()}
            if args.cases and set(seeds) - set(args.cases):
                parser.error("each seed must name a selected case")
            summary = rsi_repair.run_campaign(config, seeds=seeds, cases=args.cases)
            for name, item in summary.items():
                if not args.cases or name in args.cases:
                    print(name, item.get("best", item.get("skipped")))
            return 0
        import rsi_eval
        if "cairn_committee" in config:
            import rsi_committee as proposer
        else:
            import rsi_propose as proposer
        if bool(args.patch) != bool(args.patch_base):
            parser.error("--patch and --patch-base must be supplied together")
        if args.patch:
            proposer = SuppliedPatch(args.patch, args.patch_base)
        result = once(config, rsi_eval, proposer, args.baseline_only)
        print(f'{result.get("iteration", "-")} {result["status"]}: {result["reason"]}')
        if config.get("continue_layouts") and result["status"] in {"no-change", "research", "accepted", "rejected"}:
            rsi_repair.run_campaign(config)
        return 1 if result["status"] == "errored" else 0
    except (ValueError, KeyError, OSError, RuntimeError, subprocess.SubprocessError) as error:
        print(f"rsi: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
