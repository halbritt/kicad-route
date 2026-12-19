"""Profile builds must validate the input identity and both thread counts."""
import json
from pathlib import Path
import subprocess

import pytest

from lab import native_pgo as pgo


def test_replay_checks_status_exit_and_retained_bytes(tmp_path, monkeypatch):
    request = tmp_path / "training.json"
    request.write_bytes(b"{}")
    binary = tmp_path / "instrumented"
    raw = tmp_path / "counters"
    out = tmp_path / "result.json"
    result = dict(request_sha256=pgo._sha(request), status="work_exhausted",
                  work_used=18, expanded_states=2)
    code = 5

    def invoke(cmd, *, env, cwd):
        assert cmd == [binary, "--threads", "8", request, out]
        assert cwd == tmp_path
        assert Path(env["LLVM_PROFILE_FILE"]).parent == raw
        out.write_text(json.dumps(result))
        return subprocess.CompletedProcess(cmd, code)

    monkeypatch.setattr(subprocess, "run", invoke)
    assert pgo.replay(binary, request, out, 8, raw)["states"] == 2
    code = 0
    with pytest.raises(ValueError, match="ineligible"):
        pgo.replay(binary, request, out, 8, raw)
    code = 5
    request.write_bytes(b"{}\n")
    with pytest.raises(ValueError, match="ineligible"):
        pgo.replay(binary, request, out, 8, raw)
    result.update(request_sha256=pgo._sha(request), status="operation_timeout")
    code = 6
    with pytest.raises(ValueError, match="ineligible"):
        pgo.replay(binary, request, out, 8, raw)


@pytest.mark.parametrize("changed", [None, "result", "source"])
def test_profile_build_checks_both_modes_before_recording_success(tmp_path, monkeypatch, changed):
    request = tmp_path / "training input.json"
    request.write_bytes(b"training data")
    out = tmp_path / "out"
    bridge = tmp_path / "bridge.py"
    bridge.write_bytes(b"the compiled bridge")
    monkeypatch.setattr(pgo, "BRIDGE", bridge)
    monkeypatch.setattr(pgo, "toolchain", lambda p: ("host", "compiler", "tool", "version", {}))
    monkeypatch.setattr(pgo, "source_digest", lambda: pgo._sha(bridge))
    monkeypatch.setattr(pgo, "build", lambda d, h, phase, profile, cuda: (d / phase, {}))

    def merge(cmd, env, check):
        assert cmd[:3] == ["tool", "merge", "-o"] and check
        cmd[3].write_bytes(b"profile")

    monkeypatch.setattr(subprocess, "run", merge)
    runs = []

    def replay(binary, snapshot, destination, threads, raw):
        assert snapshot.read_bytes() == request.read_bytes()
        assert bool(raw) == (binary.name == "generate")
        runs.append((binary.name, threads))
        last = runs[-1] == ("use", 8)
        if last and changed == "source":
            bridge.write_bytes(b"changed")
        return dict(threads=threads, sha256="different" if last and changed == "result" else "same")

    monkeypatch.setattr(pgo, "replay", replay)
    args = ["--output", str(out), str(request)]
    if changed:
        with pytest.raises(ValueError, match="PGO replay differs|source changed"):
            pgo.main(args)
        assert not (out / "build.json").exists()
    else:
        pgo.main(args)
        report = json.loads((out / "build.json").read_text())
        assert report["training"][0]["sha256"] == pgo._sha(request)
        assert (out / bridge.name).read_bytes() == bridge.read_bytes()
        with pytest.raises(FileExistsError):
            pgo.main(args)
    assert runs == [("generate", 1), ("generate", 8), ("use", 1), ("use", 8)]
