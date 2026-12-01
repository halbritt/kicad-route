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
    enabled = worker._prompt(source, {}, [], 1, ["timed_case"])
    assert "CPU improvement also qualifies" in enabled
    assert "timed_case" in enabled
