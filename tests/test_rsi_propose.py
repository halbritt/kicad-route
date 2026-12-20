"""The proposal worker's auth, quota and structured-edit boundaries."""

from datetime import datetime, timezone
import json
from pathlib import Path
import subprocess

import pytest

from lab import rsi_propose as worker


_PATH = "rust-engine/src/example.rs"
_NOW = 1_800_000_000


def _time(seconds):
    return datetime.fromtimestamp(seconds, timezone.utc).isoformat()


def _window(remaining=25):
    return {
        "window_id": "quota-window/1/example",
        "identity_state": "known",
        "applicability": {"state": "known", "kind": "provider_pool", "ids": ["codex:rate-limit"]},
        "freshness": "fresh",
        "value_state": "observed",
        "remaining_percent": remaining,
        "reset_state": "scheduled",
        "resets_at": _time(_NOW + 1200),
    }


def _quota(*windows):
    return {
        "schema": "agent-usage-quota-observations/1",
        "purpose": "observational_only",
        "generated_at": _time(_NOW - 1),
        "stale_after_seconds": 600,
        "accounts": [{
            "account_id": "codex",
            "source_id": "chatgpt-wham-usage",
            "observed_at": _time(_NOW - 20),
            "freshness": "fresh",
            "collection_failed": False,
            "windows": list(windows),
        }],
    }


def test_quota_accepts_observed_headroom_in_all_general_windows():
    code_review = _window(0)
    code_review["applicability"].update(kind="feature", ids=["codex:code-review"])
    no_reset = _window(12.5)
    no_reset.update(window_id="quota-window/1/secondary", resets_at=None, reset_state="unknown")
    worker._require_quota(_quota(_window(100), no_reset, code_review), "codex", _NOW, _NOW - 60)


@pytest.mark.parametrize(
    ("window", "error"),
    [
        (_window(0), "exhausted"),
        (_window(None), "unknown headroom"),
        (_window(True), "unknown headroom"),
        (_window(float("nan")), "unknown headroom"),
        (dict(_window(), freshness="stale"), "stale"),
        (dict(_window(), applicability={"state": "unknown"}), "unclassified"),
        (dict(_window(), resets_at=_time(_NOW - 1)), "after reset"),
    ],
)
def test_quota_fails_closed_for_any_general_window(window, error):
    with pytest.raises(worker.ProposalError, match=error):
        worker._require_quota(_quota(_window(), dict(window, window_id="secondary")), "codex", _NOW, _NOW - 60)


def test_quota_rejects_wrong_profile_and_observation_older_than_login():
    quota = _quota(_window())
    with pytest.raises(worker.ProposalError, match="codex-harm"):
        worker._require_quota(quota, "codex-harm", _NOW, _NOW - 60)
    with pytest.raises(worker.ProposalError, match="predates"):
        worker._require_quota(quota, "codex", _NOW, _NOW - 10)
    quota["accounts"][0]["freshness"] = "stale"
    with pytest.raises(worker.ProposalError, match="stale"):
        worker._require_quota(quota, "codex", _NOW, _NOW - 60)


def _edit(before, after, path=_PATH):
    return {"path": path, "before": before, "after": after}


def _response(*edits):
    return json.dumps({"edits": list(edits), "hypothesis": "Avoid redundant candidate analysis."})


@pytest.mark.parametrize(
    ("raw", "error"),
    [
        ("[]", "edits array"),
        ("not JSON", "invalid structured"),
        (_response(_edit("abc", "different", "../../etc/passwd")), "existing Rust source"),
        (_response(_edit("abc", "")), "ambiguous"),
        (_response(_edit("missing", "")), "missing"),
        (_response(_edit("abc\nx", "z"), _edit("xabc", "z")), "overlap"),
    ],
)
def test_malformed_or_unapplicable_edit_is_an_error(raw, error):
    with pytest.raises(worker.ProposalError, match=error):
        worker._parse_response(raw, {_PATH: "abc\nxabc\n"})


def test_idle_is_explicit():
    assert worker._parse_response('{"edits":[],"hypothesis":""}', {_PATH: "fn old() {}\n"}) == (None, "")


@pytest.mark.parametrize("edits", [[], [_edit("old", "new")]])
def test_hypothesis_limit_includes_abstentions(edits):
    source = {_PATH: "fn old() {}\n"}
    result = {"edits": edits, "hypothesis": "µ" * 500}
    patch, hypothesis = worker._parse_response(json.dumps(result), source)
    assert bool(patch) == bool(edits)
    assert hypothesis == result["hypothesis"]
    result["hypothesis"] += "x"
    with pytest.raises(worker.ProposalError, match="501 characters, maximum 500"):
        worker._parse_response(json.dumps(result), source)
    result["hypothesis"] = "first line\nsecond line"
    with pytest.raises(worker.ProposalError, match="one-line hypothesis"):
        worker._parse_response(json.dumps(result), source)


def _git(tree, *args, **kwargs):
    return subprocess.run(["git", *args], cwd=tree, check=True, capture_output=True, text=True, **kwargs)


def test_worker_returns_git_patch_from_head_and_keeps_worktree_unchanged(tmp_path, monkeypatch):
    tree = tmp_path / "tree"
    target = tree / _PATH
    target.parent.mkdir(parents=True)
    target.write_text("fn old() {}")
    hidden = tree / "holdout.kicad_pcb"
    hidden.write_text("only available to the holdout evaluator")
    _git(tree, "init", "-q")
    _git(tree, "add", "--", _PATH, hidden.name)
    _git(tree, "-c", "user.name=Test", "-c", "user.email=test@example.org", "commit", "-qm", "fixture")

    home = tmp_path / "home"
    account_home = home / ".codex"
    account_home.mkdir(parents=True)
    (account_home / "auth.json").write_text("fake credential")
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("OPENAI_API_KEY", "should not reach worker")
    monkeypatch.setenv("OPENROUTER_API_KEY", "should not reach worker")
    monkeypatch.setattr(worker, "_read_quota", lambda: _quota(_window()))
    monkeypatch.setattr(worker, "datetime", type("Clock", (), {
        "now": staticmethod(lambda tz: datetime.fromtimestamp(_NOW, tz)),
        "fromisoformat": datetime.fromisoformat,
    }))
    monkeypatch.setattr(worker.shutil, "which", lambda name: "/bin/codex")
    invocations = []

    def run(command, env, work, timeout, prompt=None):
        invocations.append(command)
        assert env["CODEX_HOME"] == str(account_home)
        assert "OPENAI_API_KEY" not in env and "OPENROUTER_API_KEY" not in env
        assert work != tree
        if command[-2:] == ["login", "status"]:
            return 0, "Logged in using ChatGPT\n", ""
        assert "--ignore-user-config" in command
        assert "--ephemeral" in command
        assert 'permissions.rsi-proposal.filesystem={":minimal"="read"}' in command
        assert "permissions.rsi-proposal.network.enabled=false" in command
        assert command[command.index("--disable") + 1] == "shell_tool"
        assert timeout == 30
        assert "visible development" in prompt and "previous approach" in prompt
        assert "Proposal iteration: 36" in prompt
        assert "fn old() {}" in prompt and "holdout.kicad_pcb" not in prompt
        assert "fake credential" not in prompt and "uncommitted" not in prompt
        Path(command[command.index("--output-last-message") + 1]).write_text(
            _response(_edit("old", "new"))
        )
        return 0, "", ""

    monkeypatch.setattr(worker, "_run_codex", run)
    scratch = tmp_path / "out"
    target.write_text("uncommitted")
    patch = worker.propose(tree, {"proposal_timeout_seconds": 30, "iteration": 36}, {"board": "visible development"},
                           [{"status": "rejected", "hypothesis": "previous approach"}], scratch)
    assert len(invocations) == 2
    assert target.read_text() == "uncommitted"
    assert [path.name for path in scratch.iterdir()] == ["hypothesis.json"]
    assert json.loads((scratch / "hypothesis.json").read_text()) == {
        "hypothesis": "Avoid redundant candidate analysis.",
    }
    target.write_text("fn old() {}")
    _git(tree, "apply", "--check", "-", input=patch)
    _git(tree, "apply", "-", input=patch)
    assert target.read_text() == "fn new() {}"


def test_fails_before_inference_if_profile_is_signed_in_with_api_key(tmp_path, monkeypatch):
    monkeypatch.setattr(worker, "_codex_command", lambda *_: (["codex"], {}))
    monkeypatch.setattr(worker, "_run_codex", lambda *_: (0, "Logged in using an API key\n", ""))
    with pytest.raises(worker.ProposalError, match="Sign in with ChatGPT"):
        worker.propose(tmp_path, {}, {}, [], tmp_path / "out")



def test_source_context_rotates_complete_modules_by_iteration_even_with_same_history():
    search = "fn search() {\n" + "    finding();\n" * 160 + "}\n"
    orchestration = "fn coordinate() {\n" + "    pass();\n" * 220 + "}\n"
    source = {"rust-engine/src/search.rs": search, "rust-engine/src/orchestration.rs": orchestration}
    first = worker._prompt(source, {}, [], iteration=15)
    second = worker._prompt(source, {}, [], iteration=16)
    assert search in first and orchestration not in first
    assert orchestration in second and search not in second


def test_prompt_matches_enabled_promotion_objectives():
    source = {_PATH: "fn sample() {}"}
    default = worker._prompt(source, {}, [], 1)
    assert "physical board result" in default
    assert "CPU improvement also qualifies" not in default
    assert "Target for this proposal" not in default and "do not pass" not in default
    enabled = worker._prompt(source, {}, [], 1, ["timed_case"])
    assert "CPU improvement also qualifies" in enabled
    assert "timed_case" in enabled


def _engine():
    filler = "fn pad() {}\n" * 300
    return {
        "rust-engine/src/negotiate.rs": (
            "fn trial(expanded: u64) -> Result<(), Failure> {\n    expand_frontier();\n"
            '    Err(Failure::new(Status::BudgetExhausted, "total expansion budget exhausted"))\n}\n' + filler),
        "rust-engine/src/search.rs": "pub fn expand_frontier() {}\n" + filler,
        "rust-engine/src/bus.rs": "// total expansion budget exhausted is reported elsewhere\n" + filler,
        "rust-engine/src/state.rs": "struct Counters { ripup_rounds: u64 }\n" + filler,
        "rust-engine/src/zones.rs": (
            'fn keepout() -> Failure { fail(format!("pad {} is enclosed by foreign copper polygon {}", a, b)) }\n'
            + filler),
    }


def _complete(prompt):
    return [line[len("--- rust-engine/src/"):-len(" (complete) ---")]
            for line in prompt.splitlines() if line.endswith(" (complete) ---")]


def test_prompt_aims_at_a_failing_board_and_places_the_code_that_reports_its_failure():
    development = {
        "alpha": {"status": "budget_exhausted", "passes": False, "reason": "total expansion budget exhausted",
                  "expansions": 100, "work": 4500},
        "beta": {"status": "unroutable", "passes": False,
                 "reason": "isolated surface pad 6e34de5f (U2-2, net 1) is enclosed by foreign copper polygon 9775 on F.Cu"},
        "gamma": {"status": "complete", "passes": True, "vias": 0, "track_length_mm": 12.5},
    }
    first = worker._prompt(_engine(), development, [], 1)
    assert first == worker._prompt(_engine(), development, [], 1)
    assert "2 of 3 development boards do not pass" in first
    assert "out of scope until every development board passes" in first
    assert "Target for this proposal: alpha (budget_exhausted: total expansion budget exhausted)." in first
    assert "alpha: DOES NOT PASS; budget_exhausted: total expansion budget exhausted; expansions 100; work 4500; 45 work per expansion" in first
    assert "The engine reports this failure in rust-engine/src/negotiate.rs near line 3:\nfn trial(" in first
    # The reporting file and the search it calls are whole. A comment that
    # quotes the message and unrelated modules are not.
    assert _complete(first) == ["negotiate.rs", "search.rs"]
    assert "Focus for this iteration" not in first

    second = worker._prompt(_engine(), development, [], 2)
    assert "Target for this proposal: beta (unroutable: isolated surface pad; is enclosed by foreign copper polygon)." in second
    assert "The engine reports this failure in rust-engine/src/zones.rs near line 1:" in second
    assert _complete(second) == ["zones.rs"]

    # A failure that the source does not name keeps its target and the rotating focus.
    unknown = {"alpha": {"status": "operation_timeout", "passes": False, "reason": "deadline passed elsewhere"}}
    third = worker._prompt(_engine(), unknown, [], 1)
    assert "Target for this proposal: alpha (operation_timeout: deadline passed elsewhere)." in third
    assert "Focus for this iteration: search, spatial, barrier_bound" in third and _complete(third) == ["search.rs"]


def test_recorded_diagnostics_are_shown_and_their_engine_names_place_source():
    development = {"alpha": {
        "status": "work_exhausted", "passes": False, "reason": None,
        "failure_diagnostics": {"ripup_rounds": 40}, "net_probe": {"nets": ["keepout"]},
    }}
    prompt = worker._prompt(_engine(), development, [], 1)
    assert 'Diagnostics recorded for the target: {"failure_diagnostics": {"ripup_rounds": 40}, "net_probe": {"nets": ["keepout"]}}' in prompt
    # A probed net shares its name with a function. Board data does not select source.
    assert _complete(prompt) == ["state.rs"]


def test_ledger_keeps_old_attempts_visible_within_the_evidence_budget():
    current = {"alpha": {"passes": True, "vias": 0, "work": 10, "wall_s": 1.0}}

    def attempt(cycle):
        if cycle in (2, 59):
            return {"iteration": cycle, "feedback": "No patch proposed", "hypothesis": f"nothing to try in {cycle}"}
        measured = {"alpha": {"passes": True, "vias": 2 if cycle == 58 else 0, "work": 10, "wall_s": 9.0}}
        return {"iteration": cycle, "patch_sha256": "ab" * 32, "paths": [_PATH],
                "feedback": "no measured development gain", "development": measured,
                "hypothesis": f"mechanism {cycle} " + "and its detail " * 28}

    ledger = worker._ledger([attempt(cycle) for cycle in range(1, 61)], current)
    assert len(ledger.encode()) <= worker._MAX_EVIDENCE + 512
    lines = ledger.splitlines()
    assert lines[0].startswith("Files changed by the listed attempts, with their cycle numbers: example.rs 1, 3, 4,")
    assert [json.loads(line)["iteration"] for line in lines[1:]] == list(range(1, 61))
    assert all(f"mechanism {cycle} and its detail" in ledger for cycle in range(1, 61) if cycle not in (2, 59))
    assert "abab" not in ledger
    # Recent attempts keep what they measured, except repeats of the current results and timing noise.
    assert json.loads(lines[60])["differs_from_current_results"] == "nothing"
    assert json.loads(lines[58])["differs_from_current_results"] == {"alpha": {"vias": 2}}
    assert json.loads(lines[59])["hypothesis"] == "nothing to try in 59"
    # Old attempts shrink to the mechanism and its outcome. An old idle cycle names no mechanism.
    assert json.loads(lines[1]).keys() == {"iteration", "paths", "feedback", "hypothesis"}
    assert json.loads(lines[1])["hypothesis"].endswith("[...]")
    assert json.loads(lines[2]) == {"iteration": 2, "feedback": "No patch proposed"}

    long = worker._ledger([attempt(cycle) for cycle in range(1, 2001)], current)
    assert len(long.encode()) <= worker._MAX_EVIDENCE + 2048
    assert "older attempts omitted]" in long and '"iteration": 2000,' in long and '"iteration": 1,' not in long
    assert worker._ledger([], current) == "No earlier attempt is on record.\n"

def test_execution_ranking_follows_observed_join_not_schema(monkeypatch):
    search = "rust-engine/src/search.rs"
    negotiate = "rust-engine/src/negotiate.rs"
    filler = "rust-engine/src/rules.rs"
    source = {search: "fn join_from_first() {}\n", negotiate: "fn solve_with_adapter_units() {}\n",
              filler: "fn default_track_width_nm() {}\n" * 2}
    monkeypatch.setattr(worker, "_MAX_SOURCE", len(source[search]) + len(source[negotiate]))
    failed = dict(passes=False, status="budget_exhausted", expansions=1,
                  failure_diagnostics={"default_track_width_nm": 10})
    assert "default_track_width_nm" not in worker._evidence_terms(failed, schema_keys=False)[1]
    audit = {}
    prompt = worker._prompt(source, {"a": failed}, [], 1, plan={"source_policy": "execution"}, audit=audit)
    assert audit["whole"] == [search, negotiate] and audit["omitted"] == [filler]
    assert audit["used"] == audit["allowance"]
    assert source[search] in prompt and source[negotiate] in prompt and source[filler] not in prompt


def test_explicit_quality_target_is_independent_of_retrieval_policy():
    dev = {"broken": {"status": "unroutable", "passes": False}, "ok": {"passes": True, "expansions": 11}}
    for policy in ("classic", "execution"):
        prompt = worker._prompt(_engine(), dev, [], 7, plan={"target": "ok", "source_policy": policy})
        assert "Quality target: ok" in prompt and "scope until every" not in prompt
    with pytest.raises(worker.ProposalError):
        worker._prompt(_engine(), dev, [], 7, plan={"target": "not_visible"})


def test_quota_rejection_leaves_readable_unserved_selection(tmp_path, monkeypatch):
    (tmp_path / "auth.json").write_text("{}")
    monkeypatch.setattr(worker, "_codex_command", lambda *a: (["codex"], {}))
    monkeypatch.setattr(worker, "_run_codex", lambda *a: (0, "Logged in using ChatGPT", ""))
    monkeypatch.setattr(worker, "_rust_source", lambda *a: {})
    monkeypatch.setattr(worker, "_prompt", lambda *a, **kw: "visible only")
    monkeypatch.setattr(worker, "_read_quota", lambda: {})
    with pytest.raises(worker.ProposalError):
        worker._propose(tmp_path, {}, [], tmp_path, "codex", tmp_path, 10, 1, (), {"record_selection": True})
    audit = json.loads((tmp_path / "selection.json").read_text())
    assert "response_received" not in audit and len(audit["prompt_sha256"]) == 64


@pytest.mark.parametrize("target", [None, "beta", "done"])
def test_large_panel_keeps_target_detail_and_every_grade(target):
    dev = {name: {"status": "work_exhausted", "passes": False, "frontier": {"opens": i},
                  "search_profile": {"trace": name * 2800}, "repair_comparison": {"work": 500}}
           for i, name in enumerate(("alpha", "beta", "gamma"))}
    dev["done"] = {"status": "complete", "passes": True, "vias": 9, "repair_comparison": {"work": 200}}
    original = json.dumps(dev)
    audit = {}
    prompt = worker._prompt(_engine(), dev, [], 1, plan={"target": target}, audit=audit)
    encoded = prompt.split("Development results: ", 1)[1].splitlines()[0]
    rows = json.loads(encoded)
    assert len(encoded.encode()) <= worker._MAX_EVIDENCE
    assert audit["target"] == (target or "alpha")
    assert rows[audit["target"]] == dev[audit["target"]]
    assert set(rows) == set(dev)
    for name in dev:
        for field in ("passes", "status", "frontier", "vias"):
            assert rows[name].get(field) == dev[name].get(field)
    assert json.dumps(dev) == original


def test_large_target_still_refuses_when_utf8_exceeds_budget():
    dev = {"one": {"passes": False, "status": "work_exhausted", "search_profile": "Ω" * 16500}}
    with pytest.raises(worker.ProposalError, match="context budget"):
        worker._prompt(_engine(), dev, [], 1)


def test_whitespace_is_removed_before_peer_diagnostics(monkeypatch):
    dev = {"a": {"passes": True}, "b": {"passes": False, "search_profile": {"joins": 2}}}
    compact = json.dumps(dev, separators=(",", ":"))
    monkeypatch.setattr(worker, "_MAX_EVIDENCE", len(compact.encode()))
    assert worker._development_json(dev, "a") == compact
