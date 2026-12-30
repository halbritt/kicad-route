import fcntl
import importlib.util
import json
from pathlib import Path
from unittest.mock import Mock

import pytest


spec = importlib.util.spec_from_file_location("rsi", Path(__file__).resolve().parents[1] / "lab/rsi.py")
rsi = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rsi)

SOURCE = "rust-engine/src/lib.rs"


def patch(before=1, after=2, path=SOURCE):
    return (f"diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n"
            f"-fn effort() -> usize {{ {before} }}\n+fn effort() -> usize {{ {after} }}\n")


class Evaluator:
    def __init__(self):
        self.measurements = []
        self.compare = Mock(return_value=(True, "dev work fell"))

    def evaluation_inputs(self, config):
        identities = {}
        for case in config["cases"]:
            board = Path(case["board"])
            identities[case["name"]] = [board.read_text(), board.with_suffix(".kicad_dru").read_text()]
        return {"cases": config["cases"], "files": identities}

    def evaluate(self, tree, config, out):
        out.mkdir()
        self.measurements.append((rsi.git(tree, "rev-parse", "HEAD"), out))
        return {c["name"]: {"work": (tree / SOURCE).read_text(), "case": c["name"], "request_sha256": "request"} for c in config["cases"]}


@pytest.fixture
def lab(tmp_path):
    repo = tmp_path / "repo"
    rsi.git(tmp_path, "init", "-q", "-b", "main", repo)
    (repo / SOURCE).parent.mkdir(parents=True)
    (repo / SOURCE).write_text("fn effort() -> usize { 1 }\n")
    (repo / "other.rs").write_bytes((repo / SOURCE).read_bytes())
    rsi.git(repo, "add", ".")
    rsi.git(repo, "-c", "user.name=Test", "-c", "user.email=test@localhost",
            "-c", "commit.gpgsign=false", "commit", "-qm", "seed")
    cases = []
    for name, role in (("example", "development"), ("private", "holdout")):
        board = tmp_path / (name + ".kicad_pcb")
        board.write_text(name)
        board.with_suffix(".kicad_dru").write_text("original rules")
        cases.append({"name": name, "role": role, "board": str(board)})
    config = {"repo": str(repo), "state_dir": str(tmp_path / "campaign"),
              "build_cache": str(tmp_path / "build"), "bench_dir": str(tmp_path),
              "cases": cases, "min_free_gib": 0}
    return config, Evaluator(), Mock()


def test_accept_and_iterate_on_incumbent(lab, monkeypatch):
    cfg, evaluator, proposer = lab
    tests = Mock(return_value=True)
    monkeypatch.setattr(rsi, "test_candidate", tests)
    proposer.propose.side_effect = [patch(), patch(2, 3)]
    one = rsi.once(*lab)
    assert one["status"] == "accepted"
    seed = rsi.git(cfg["repo"], "rev-parse", "HEAD")
    assert seed == one["base"]
    # The product can move on independently; the next proposal still sees version 2.
    rsi.git(cfg["repo"], "-c", "user.name=Test", "-c", "user.email=test@localhost",
            "-c", "commit.gpgsign=false", "commit", "--allow-empty", "-qm", "new trunk")
    product_tip = rsi.git(cfg["repo"], "rev-parse", "HEAD")
    two = rsi.once(*lab)
    assert seed != product_tip
    assert rsi.git(cfg["repo"], "rev-parse", "HEAD") == product_tip
    assert two["base"] == one["candidate"] and two["status"] == "accepted"
    root = Path(cfg["state_dir"])
    assert rsi.git(root / "revisions.git", "rev-parse", "rsi/campaign") == two["candidate"]
    assert [revision for revision, _ in evaluator.measurements] == [seed, one["candidate"], two["candidate"]]
    assert tests.call_count == 2 and evaluator.compare.call_count == 5
    _, config, dev, history, _ = proposer.propose.call_args.args
    assert set(dev) == {"example"} and dev["example"]["work"].endswith("{ 2 }\n")
    assert "private" not in json.dumps([config, dev, history])
    assert config["iteration"] == 2
    assert history[0]["feedback"] == "dev work fell" and history[0]["paths"] == [SOURCE]
    assert "Cycle 2 accepted" in rsi.status(cfg)
    assert list((Path(cfg["build_cache"]) / "rsi-scratch").iterdir()) == []


@pytest.mark.parametrize(("before", "after", "blocked"), [
    ("unroutable", "budget_exhausted", True),
    ("unroutable", "unroutable", False),
    ("work_exhausted", "budget_exhausted", False),
])
def test_protected_history_rechecks_only_public_parent_boards(tmp_path, before, after, blocked):
    from lab import rsi_eval

    def score(status):
        return {"input_identity": {"revision": 1}, "status": status, "complete": False, "passes": False,
                "frontier": {"opens": 2, "introduced_errors": 0, "geometry_ok": True,
                             "vias": 0, "track_length_mm": 1.5}}

    run = rsi.run_dir(tmp_path, 1)
    run.mkdir(parents=True)
    row = {"iteration": 1, "parent": "base", "inputs": "inputs", "policy": "policy", "served": True,
           "development": ["public"], "status": "rejected", "feedback": rsi.PROTECTED_GAIN,
           "veto": "private details", "reason": "private board", "full_decision": "private grade"}
    rsi.write(run / "result.json", row)
    candidate = {"public": score(after), "private": {"status": "private outcome"}}
    rsi.write(run / "candidate.json", {"metrics": candidate})
    compare = Mock(wraps=rsi_eval.compare)
    parent = {"public": score(before)}
    item, = rsi.for_proposer(tmp_path, 2, parent, inputs="inputs", parent="base", policy="policy",
                             compare=compare)
    compare.assert_called_once_with(parent, {"public": score(after)}, [{"name": "public", "role": "development"}],
                                    require_gain=False, research=True)
    assert "private" not in json.dumps(item)
    if blocked:
        assert "public: completion/status regressed (unroutable to budget_exhausted)" in item["feedback"]
    else:
        assert item["feedback"] == rsi.PROTECTED_GAIN
    assert rsi.read(run / "result.json") == row
    assert rsi.read(run / "candidate.json") == {"metrics": candidate}


def test_protected_history_cannot_mix_different_development_sets(tmp_path):
    run = rsi.run_dir(tmp_path, 1)
    run.mkdir(parents=True)
    row = {"iteration": 1, "parent": "base", "inputs": "i", "policy": "p", "served": True,
           "development": ["public"], "status": "rejected", "feedback": rsi.PROTECTED_GAIN}
    rsi.write(run / "result.json", row)
    rsi.write(run / "candidate.json", {"metrics": {"public": {}, "private": {"status": "private"}}})
    compare = Mock()
    item, = rsi.for_proposer(tmp_path, 2, {"public": {}, "new": {}}, inputs="i", parent="base",
                             policy="p", compare=compare)
    assert item["feedback"] == rsi.PROTECTED_GAIN
    assert rsi.for_proposer(tmp_path, 2, {"new": {}}, inputs="i", parent="base", policy="p",
                            compare=compare) == []
    compare.assert_not_called()


def test_no_proposal_and_rule_change(lab):
    cfg, evaluator, proposer = lab
    assert rsi.once(*lab, baseline_only=True)["status"] == "baseline"
    proposer.propose.assert_not_called()
    proposer.propose.return_value = None
    assert rsi.once(*lab)["status"] == "no-change"
    assert len(evaluator.measurements) == 1
    Path(cfg["cases"][1]["board"]).with_suffix(".kicad_dru").write_text("new rules")
    assert rsi.once(*lab)["status"] == "no-change"
    assert len(evaluator.measurements) == 2


def test_comparison_rejection_and_duplicate(lab, monkeypatch):
    cfg, evaluator, proposer = lab
    proposer.propose.return_value = patch()
    monkeypatch.setattr(rsi, "test_candidate", lambda *a: True)
    evaluator.compare.side_effect = lambda base, candidate, cases: (
        (False, "private: more vias") if "private" in candidate else (True, "example: fewer vias"))
    one = rsi.once(*lab)
    two = rsi.once(*lab)
    assert one["status"] == "rejected" and two["status"] == "no-change"
    assert "already measured in cycle 1" in two["reason"]
    assert len(evaluator.measurements) == 2
    assert rsi.read(Path(cfg["state_dir"]) / "state.json")["incumbent"] == one["base"]
    assert "private" not in json.dumps(proposer.propose.call_args.args[1:4])


def test_tests_and_patch_scope_gate_evaluation(lab, monkeypatch):
    _, evaluator, proposer = lab
    tests = Mock(return_value=False)
    monkeypatch.setattr(rsi, "test_candidate", tests)
    proposer.propose.side_effect = [patch(path="other.rs"), patch()]
    assert "outside Rust production" in rsi.once(*lab)["reason"]
    assert tests.call_count == 0
    result = rsi.once(*lab)
    assert result["status"] == "rejected" and "Rust engine tests failed" in result["reason"]
    assert len(evaluator.measurements) == 1 and tests.call_count == 1
    evaluator.compare.assert_not_called()


@pytest.mark.parametrize("after_ref", [False, True])
def test_resume_interrupted_promotion(lab, monkeypatch, after_ref):
    cfg, evaluator, proposer = lab
    proposer.propose.return_value = patch()
    monkeypatch.setattr(rsi, "test_candidate", lambda *a: True)
    promote = rsi.promote

    def interrupt(root, state, row):
        if after_ref:
            rsi.git(root / "revisions.git", "update-ref", state["ref"], row["candidate"], row["base"])
        raise KeyboardInterrupt()

    monkeypatch.setattr(rsi, "promote", interrupt)
    with pytest.raises(KeyboardInterrupt):
        rsi.once(*lab)
    assert "Active or interrupted cycle 1" in rsi.status(cfg)
    monkeypatch.setattr(rsi, "promote", promote)
    result = rsi.once(*lab)
    assert result["status"] == "accepted" and result["iteration"] == 1
    assert proposer.propose.call_count == 1 and len(evaluator.measurements) == 2
    assert rsi.git(Path(cfg["state_dir"]) / "revisions.git", "rev-parse", "rsi/campaign") == result["candidate"]
    assert rsi.once(*lab, baseline_only=True)["status"] == "baseline"
    assert len(evaluator.measurements) == 2


def test_interrupted_before_decision_retains_evidence(lab, monkeypatch):
    cfg, evaluator, proposer = lab
    proposer.propose.return_value = patch()
    monkeypatch.setattr(rsi, "test_candidate", Mock(side_effect=KeyboardInterrupt()))
    with pytest.raises(KeyboardInterrupt):
        rsi.once(*lab)
    result = rsi.once(*lab)
    assert result["status"] == "errored" and result["iteration"] == 1
    assert len(evaluator.measurements) == 1 and proposer.propose.call_count == 1
    assert (Path(cfg["state_dir"]) / "runs/00000001/proposal.patch").read_text() == patch()
    assert rsi.read(Path(cfg["state_dir"]) / "state.json")["incumbent"] == result["base"]


def test_input_change_while_evaluating_is_error(lab):
    cfg, evaluator, proposer = lab
    evaluate = evaluator.evaluate

    def change(*args):
        metrics = evaluate(*args)
        Path(cfg["cases"][0]["board"]).write_text("edited")
        return metrics

    evaluator.evaluate = change
    result = rsi.once(*lab)
    assert result["status"] == "errored" and "changed during measurement" in result["reason"]
    assert rsi.read(Path(cfg["state_dir"]) / "state.json")["baseline"] is None
    proposer.propose.assert_not_called()


def test_busy_lock_and_low_disk(lab):
    cfg, evaluator, proposer = lab
    root = Path(cfg["state_dir"])
    root.mkdir()
    with (root / "controller.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        assert rsi.once(*lab)["status"] == "busy"
    cfg["min_free_gib"] = 1_000_000
    with pytest.raises(RuntimeError, match="below min_free_gib"):
        rsi.once(*lab)
    assert not (root / "state.json").exists() and not evaluator.measurements


def test_recovery_refuses_promotion_after_rule_change(lab, monkeypatch):
    cfg, evaluator, proposer = lab
    proposer.propose.return_value = patch()
    monkeypatch.setattr(rsi, "test_candidate", lambda *a: True)
    monkeypatch.setattr(rsi, "promote", Mock(side_effect=KeyboardInterrupt()))
    with pytest.raises(KeyboardInterrupt):
        rsi.once(*lab)
    Path(cfg["cases"][0]["board"]).with_suffix(".kicad_dru").write_text("changed rules")
    result = rsi.once(*lab)
    assert result["status"] == "errored" and "changed before promotion" in result["reason"]
    assert rsi.git(Path(cfg["state_dir"]) / "revisions.git", "rev-parse", "rsi/campaign") == result["base"]


def test_idle_hypothesis_returned_as_feedback(lab):
    def abstain(tree, options, dev, history, out):
        rsi.write(out / "hypothesis.json", {"hypothesis": "The small cases provide no scaling evidence."})
        return None

    cfg, _, proposer = lab
    proposer.propose.side_effect = abstain
    assert rsi.once(*lab)["status"] == "no-change"
    assert rsi.once(*lab)["status"] == "no-change"
    _, options, dev, history, _ = proposer.propose.call_args.args
    assert options["iteration"] == 2 and history[0]["hypothesis"].endswith("scaling evidence.")
    assert history[0]["feedback"] == "No patch proposed" and "private" not in json.dumps([dev, history])


def test_small_tradeoffs_cannot_compound_across_accepted_changes(lab, monkeypatch):
    cfg, evaluator, proposer = lab
    # Each revision improves development opens but costs 6% more holdout work.
    measurements = iter([(3, 100), (2, 106), (1, 112), (2, 106)])
    evaluator.evaluate = lambda *args: dict(zip(("example", "private"),
                                                ({"work": n, "request_sha256": "request"} for n in next(measurements)), strict=True))
    def compare(base, candidate, cases, *, require_gain=True):
        if "private" in candidate and candidate["private"]["work"] > 1.10 * base["private"]["work"]:
            return False, "private work regressed"
        return candidate["example"]["work"] < base["example"]["work"] or not require_gain, "fewer opens"

    evaluator.compare = compare
    monkeypatch.setattr(rsi, "test_candidate", lambda *a: True)
    proposer.propose.side_effect = [patch(), patch(2, 3)]
    one = rsi.once(*lab)
    two = rsi.once(*lab)
    assert one["status"] == "accepted" and two["status"] == "rejected"
    assert "against initial measurements" in two["reason"] and two["anchor"] == one["baseline"]
    assert "private" not in two["feedback"]
    Path(cfg["cases"][0]["board"]).with_suffix(".kicad_dru").write_text("new test conditions")
    three = rsi.once(*lab, baseline_only=True)
    assert three["anchor"] == three["baseline"] and three["anchor"] != two["anchor"]


def test_proposal_preserves_embedded_tests(lab):
    cfg, _, _ = lab
    repo = Path(cfg["repo"])
    code = ("fn value() -> u8 { 1 }\n\n#[cfg(test)]\nmod tests {\n"
            "    #[test]\n    fn check_value() { assert_eq!(super::value(), 1); }\n}\n"
            "fn other() -> u8 { 3 }\n")
    path = repo / SOURCE
    path.write_text(code)
    rsi.git(repo, "add", SOURCE)
    rsi.git(repo, "-c", "user.name=Test", "-c", "user.email=test@localhost",
            "-c", "commit.gpgsign=false", "commit", "-qm", "embedded tests")
    for edited in (code.replace("(), 1", "(), 2"), code.replace("#[cfg(test)]", "#[cfg(any())]\n#[cfg(test)]")):
        path.write_text(edited)
        delta = rsi.git(repo, "diff") + "\n"
        rsi.git(repo, "restore", SOURCE)
        with pytest.raises(rsi.Rejected, match="changes embedded Rust tests"):
            rsi.apply_proposal(repo, delta)
        rsi.git(repo, "restore", "--staged", "--worktree", SOURCE)
    path.write_text(code.replace("u8 { 3 }", "u8 { 4 }"))
    delta = rsi.git(repo, "diff") + "\n"
    rsi.git(repo, "restore", SOURCE)
    assert rsi.apply_proposal(repo, delta) == [SOURCE]


def test_explore_from_clean_net_probe_without_promoting_it(lab, monkeypatch):
    cfg, evaluator, proposer = lab
    monkeypatch.setattr(rsi, "test_candidate", lambda *args: True)
    original = evaluator.evaluate
    def evaluate(tree, config, out):
        result = original(tree, config, out)
        level = int((tree / SOURCE).read_text().split("{ ")[1].split(" }")[0])
        result["example"]["net_probe"] = [{
            "status": "complete", "request_sha256": "probe", "nets": ["N"],
            "geometry_ok": True, "opens": 10 - level, "input_opens": 10, "introduced_errors": 0}]
        return result
    evaluator.evaluate = evaluate
    evaluator.compare.side_effect = lambda *args, require_gain=True, **kwargs: (not require_gain, "same whole boards")
    proposer.propose.side_effect = [patch(1, 2), patch(2, 3)]
    first = rsi.once(*lab)
    second = rsi.once(*lab)
    assert first["status"] == second["status"] == "research"
    state = rsi.read(Path(cfg["state_dir"]) / "state.json")
    assert state["incumbent"] == first["base"] == second["base"]
    assert second["parent"] == first["candidate"]
    assert state["research"]["candidate"] == second["candidate"]
    assert "9 to 8" in first["reason"] and "8 to 7" in second["reason"]

    # A change that leaves the measured checkpoints unchanged must teach the
    # worker about its own starting parent. Full-panel reasons can name holdouts.
    def unchanged(tree, config, out):
        result = evaluate(tree, config, out)
        result["example"]["net_probe"][0]["opens"] = 7
        return result
    evaluator.evaluate = unchanged
    evaluator.compare.side_effect = lambda base, candidate, cases, **kw: (
        False, "private: via increase" if "private" in candidate else "no measured development gain")
    proposer.propose.side_effect = [patch(3, 4)]
    third = rsi.once(*lab)
    assert third["status"] == "rejected" and third["parent"] == second["candidate"]
    assert third["feedback"] == "No additional checkpoint gain over the research parent. no measured development gain"
    assert "private" in third["reason"] and "private" not in third["feedback"]


def test_net_probe_gain_requires_matched_clean_physical_result():
    p = dict(status="complete", nets=["N"], request_sha256="p", opens=4,
             input_opens=12, introduced_errors=0, geometry_ok=True)
    def scores(**changes):
        return {"dev": {"net_probe": [{**p, **changes}]}}
    for mismatch in ({"request_sha256": "different"}, {"nets": ["OTHER"]},
                     {"geometry_ok": False}, {"introduced_errors": 1}, {"opens": -1}):
        assert not rsi.compare_checkpoints(scores(), scores(**{"opens": 2, **mismatch}), ["dev"])[0]
    assert not rsi.compare_checkpoints(scores(), scores(opens=5), ["dev"])[0]
    assert rsi.compare_checkpoints(scores(status="budget_exhausted", opens=None), scores(), ["dev"])[0]


def test_supplied_patch_compared_against_expected_incumbent(lab, monkeypatch, tmp_path):
    cfg, evaluator, _ = lab
    path = tmp_path / "engine.patch"
    path.write_text(patch())
    monkeypatch.setattr(rsi, "test_candidate", lambda *args: True)
    bad = rsi.once(cfg, evaluator, rsi.SuppliedPatch(path, "wrong"))
    assert bad["status"] == "rejected"
    good = rsi.once(cfg, evaluator, rsi.SuppliedPatch(path, bad["base"]))
    assert good["status"] == "accepted" and len(evaluator.measurements) == 2


def test_frontier_keeps_copper_improvement_only_on_the_same_request_and_findings():
    original = {"geometry_ok": True, "opens": 18, "introduced_errors": 1,
                "introduced_findings": [["clearance", ["pad1"]]]}
    def case(request="board", **changes):
        return {"dev": {"request_sha256": request, "frontier": {**original, **changes}}}
    assert "18 to 12" in rsi.compare_checkpoints(case(), case(opens=12), ["dev"])[0]
    for changed in (case(request="other", opens=12), case(opens=12, geometry_ok=False),
                    case(opens=12, introduced_findings=[["clearance", ["pad2"]]]),
                    case(opens=19), {"dev": {}}):
        assert not rsi.compare_checkpoints(case(), changed, ["dev"])[0]


def test_repair_only_gain_retains_research_and_holdout_regression_vetoes(lab, monkeypatch):
    cfg, evaluator, proposer = lab
    cfg["continue_layouts"] = True
    monkeypatch.setattr(rsi, "test_candidate", lambda *args: True)
    monkeypatch.syspath_prepend(str(Path(rsi.__file__).parent))
    import rsi_repair
    paired = Mock(side_effect=[("example: 6 to 4 opens with continued routing", ""),
                               ("", "private: continued routing regressed")])
    monkeypatch.setattr(rsi_repair, "compare_measurements", paired)
    evaluator.compare.side_effect = lambda *args, require_gain=True, **kw: (not require_gain, "same whole boards")
    proposer.propose.side_effect = [patch(1, 2), patch(2, 3)]
    first, second = rsi.once(*lab), rsi.once(*lab)
    assert first["status"] == "research" and "6 to 4" in first["reason"]
    assert second["status"] == "rejected" and second["parent"] == first["candidate"]
    assert "private" in second["reason"] and "private" not in second["feedback"]
    assert rsi.read(Path(cfg["state_dir"]) / "state.json")["incumbent"] == first["base"]


def test_evidence_requires_hashes_and_tracks_replaced_errors(tmp_path):
    cfg = {"cases": [{"name": "dev", "role": "development"}]}
    case = {"request_sha256": "same", "complete": True}
    def report(label, uuid, x):
        path = tmp_path / label
        item = {"description": "Pad 1", "uuid": uuid, "pos": {"x": x, "y": 3}}
        rsi.write(path, {"violations": [{"severity": "error", "type": "clearance", "items": [item]}]})
        return str(path)
    original = report("start", "u", 1)
    case.update(input_drc_report=original, output_drc_report=original)
    old = {"dev": case}
    assert not rsi.evidence_guard(old, old, cfg)
    for value in (None, "", "other"):
        assert rsi.evidence_guard(old, {"dev": dict(case, request_sha256=value)}, cfg)
    for replacement in (report("id", "other", 1), report("moved", "u", 2)):
        assert "identity" in rsi.evidence_guard(old, {"dev": dict(case, output_drc_report=replacement)}, cfg)


def test_partial_is_protected_even_on_a_full_gain(lab, monkeypatch):
    cfg, evaluator, proposer = lab
    monkeypatch.setattr(rsi, "test_candidate", lambda *args: True)
    original = evaluator.evaluate
    def evaluate(tree, config, out):
        result = original(tree, config, out)
        if out.name == "baseline":
            result["example"]["frontier"] = dict(opens=5, geometry_ok=True, vias=2, track_length_mm=1,
                                                 introduced_errors=0, introduced_findings=[])
        return result
    evaluator.evaluate = evaluate
    proposer.propose.return_value = patch()
    result = rsi.once(*lab)
    assert result["status"] == "rejected" and result["decisions"]["full_gain"]
    assert "checkpoint" in result["veto"]
    before = {"dev": {"request_sha256": "r", "frontier": {"opens": 4}}}
    clean = {"dev": dict(request_sha256="r", passes=True, complete=True,
                         geometry_ok=True, opens=0, introduced_errors=0)}
    assert rsi.compare_checkpoints(before, clean, ["dev"]) == ("", "")
    clean["dev"]["request_sha256"] = None
    assert rsi.compare_checkpoints(before, clean, ["dev"])[1]


def test_promotion_checks_repair_against_anchor(lab, monkeypatch):
    cfg, evaluator, proposer = lab
    cfg["continue_layouts"] = True
    monkeypatch.setattr(rsi, "test_candidate", lambda *args: True)
    monkeypatch.syspath_prepend(str(Path(rsi.__file__).parent))
    import rsi_repair
    paired = Mock(side_effect=[("", ""), ("", ""), ("", "private: fresh routing regressed")])
    monkeypatch.setattr(rsi_repair, "compare_measurements", paired)
    proposer.propose.side_effect = [patch(), patch(2, 3)]
    assert rsi.once(*lab)["status"] == "accepted"
    second = rsi.once(*lab)
    assert second["status"] == "rejected" and second["decisions"]["veto"] == "anchor"
    assert "private" not in second["feedback"] and paired.call_count == 3


def test_quota_preserves_target_and_duplicate_observation_rotates(lab):
    cfg, _, proposer = lab
    cfg.update(balanced_targets=True, observations=True)
    def ask(tree, options, development, history, out):
        rsi.write(out / "hypothesis.json", {"hypothesis": "[observe:work]"})
    proposer.propose.side_effect = RuntimeError("quota unavailable")
    failed = rsi.once(*lab)
    assert failed["status"] == "errored" and not failed.get("served")
    proposer.propose.side_effect = ask
    first = rsi.once(*lab)
    assert first["slot"] == failed["slot"] and "unavailable" in first["observation"]["result"]
    second = rsi.once(*lab)
    assert "observation" not in second and second["slot"]["ordinal"] == 1
    assert "observation" in proposer.propose.call_args.args[2]["example"]
    rsi.once(*lab)
    assert "observation" not in proposer.propose.call_args.args[2]["example"]


@pytest.mark.parametrize("enabled", [True, False])
def test_single_sanitized_correction_and_policy_reset(lab, monkeypatch, enabled):
    cfg, _, proposer = lab
    cfg["correct_once"] = enabled
    def fail(tree, config, out):
        (out / "cargo-test.log").write_text("error[E0101]: private /private/file")
        return False
    monkeypatch.setattr(rsi, "test_candidate", fail)
    proposer.propose.side_effect = [patch(), patch(1, 3), None, None]
    first, second = rsi.once(*lab), rsi.once(*lab)
    assert ("retry_of" in second) == enabled
    history = json.dumps(proposer.propose.call_args.args[3])
    assert ("E0101" in history) == enabled and "private" not in history
    assert not rsi.once(*lab).get("retry_of")
    cfg["source_policy"] = "execution"
    rsi.once(*lab)
    assert proposer.propose.call_args.args[3] == []
    assert first["seconds"].keys() >= {"test", "proposal"}


def test_retained_veto_does_not_hide_actual_incumbent_gain(tmp_path):
    root = tmp_path
    def sample(revision, opens):
        grade = dict(opens=opens, geometry_ok=True, introduced_errors=0, introduced_findings=[])
        data = {"example": {"request_sha256": "same", "frontier": grade}}
        rsi.write(root / revision, dict(revision=revision, metrics=data, inputs="i"))
        return data
    sample("retained", 2)
    sample("base", 6)
    candidate = sample("candidate", 3)
    research = {"candidate": "retained", "measurement": "retained"}
    state = {"baseline": "base", "anchor": "base"}
    row = dict(base="base", parent="base", development=["example"], inputs="i", iteration=4)
    cfg = {"cases": [{"name": "example", "role": "development"}]}
    with pytest.raises(rsi.Rejected, match="checkpoint"):
        rsi.compare_references(root, row, state, research, root / "base", cfg, candidate, False)
    assert row["decisions"] == {"full_gain": False, "parent_credit": True,
                                "retained_credit": False, "veto": "retained"}
    assert row["comparisons"]["parent"]["checkpoint_gain"].startswith("example: 6 to 3")
    assert set(row["comparisons"]) == {"incumbent", "retained", "parent", "anchor"}


def test_actual_invalid_response_counts_as_served(lab):
    cfg, _, proposer = lab
    cfg["balanced_targets"] = True
    def invalid(tree, options, dev, history, out):
        rsi.write(out / "selection.json", {"response_received": True})
        raise ValueError("overlapping edits")
    proposer.propose.side_effect = invalid
    a, b = rsi.once(*lab), rsi.once(*lab)
    assert a["served"] and a["status"] == "errored" and b["slot"]["ordinal"] == 1


def test_invalid_abstention_serves_the_target_without_a_ballot(lab, monkeypatch):
    from lab import rsi_committee

    config, evaluator, _ = lab
    roster = {s: {"agent_id": s, "execution_id": "demo"} for s in rsi_committee.MODELS}
    config.update(balanced_targets=True, cairn_committee={"repo": "/collection", "members": roster})
    replies = {seat: {"hypothesis": "Need a trace", "edits": []} for seat in roster}
    replies["fable"]["hypothesis"] = "x" * 501
    exchange = Mock(return_value=replies)
    monkeypatch.setattr(rsi_committee, "exchange", exchange)
    first = rsi.once(config, evaluator, rsi_committee)
    assert first["status"] == "errored" and first["served"]
    assert "501 characters, maximum 500" in first["reason"]
    assert "candidates" not in first["selection"]
    assert "patch_sha256" not in first
    exchange.assert_called_once()
    assert exchange.call_args.args[1] == "propose"
    replies["fable"]["hypothesis"] = "Need a trace"
    second = rsi.once(config, evaluator, rsi_committee)
    assert second["status"] == "no-change" and second["slot"]["ordinal"] == 1


def test_committee_scored_once_without_private_inputs(lab, monkeypatch):
    from lab import rsi_committee

    config, evaluator, _ = lab
    roster = {s: {"agent_id": s, "execution_id": "demo"} for s in rsi_committee.MODELS}
    config["cairn_committee"] = {"repo": "/collection", "members": roster}
    stages = []

    def exchange(committee, stage, packet, directory, until, *, codex_profile):
        stages.append(stage)
        assert codex_profile == "codex-3"
        assert "example" in packet and "private" not in packet and config["state_dir"] not in packet
        if stage == "propose":
            return {s: {"hypothesis": f"Use {i}", "edits": [
                {"path": SOURCE, "before": "{ 1 }", "after": "{ %d }" % i}]}
                for i, s in enumerate(roster, 2)}
        return {s: {"ranking": ["B", "A", "C"]} for s in roster}

    config["codex_profile"] = "codex-3"
    monkeypatch.setattr(rsi_committee, "exchange", exchange)
    tests = Mock(return_value=True)
    monkeypatch.setattr(rsi, "test_candidate", tests)
    result = rsi.once(config, evaluator, rsi_committee)
    assert result["status"] == "accepted"
    assert stages == ["propose", "vote"] and tests.call_count == 1
    assert result["selection"]["winner"] == "B"
    assert result["patch_sha256"] == result["selection"]["candidates"]["B"]
    assert len(evaluator.measurements) == 2  # baseline and only the winner
