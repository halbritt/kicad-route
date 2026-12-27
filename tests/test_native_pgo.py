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


@pytest.mark.parametrize(("changed", "options", "inherited"), [
    (None, [], False),
    (None, [], True),
    (None, ["--fat-lto"], False),
    (None, ["--fat-lto", "--cuda"], True),
    ("result", ["--fat-lto"], False),
    ("source", [], False),
])
def test_profile_build_checks_both_modes_before_recording_success(
        tmp_path, monkeypatch, changed, options, inherited):
    request = tmp_path / "training input.json"
    request.write_bytes(b"training data")
    out = tmp_path / "out"
    bridge = tmp_path / "bridge.py"
    bridge.write_bytes(b"the compiled bridge")
    crate = tmp_path / "rust-engine"
    crate.mkdir()
    for name in ["Cargo.toml", "Cargo.lock", "build.rs"]:
        (crate / name).touch()
    monkeypatch.setattr(pgo, "ROOT", tmp_path)
    monkeypatch.setattr(pgo, "CRATE", crate)
    monkeypatch.setattr(pgo, "BRIDGE", bridge)
    tool = tmp_path / "llvm-profdata"
    tool.touch()
    commands = {("rustc", "-vV"): "host: host\nLLVM version: 21.0\n",
                ("rustc", "--print", "sysroot"): str(tmp_path),
                (tool, "--version"): "LLVM version 21.0\n"}
    monkeypatch.setattr(subprocess, "check_output", lambda cmd, **kwargs: commands[tuple(cmd)])
    lto, units = "CARGO_PROFILE_RELEASE_LTO", "CARGO_PROFILE_RELEASE_CODEGEN_UNITS"
    initial = {lto: "thin", units: "8"} if inherited else {}
    for name in (lto, units):
        monkeypatch.delenv(name, raising=False)
    for name, value in initial.items():
        monkeypatch.setenv(name, value)
    expected = {lto: "fat", units: "1"} if "--fat-lto" in options else initial
    monkeypatch.delenv("LLVM_PROFILE_FILE", raising=False)
    runs = []

    def invoke(cmd, *, env, cwd=None, check=False):
        if cmd[0] == "cargo":
            assert check and ("cuda" in cmd) == ("--cuda" in options)
            assert {k: env[k] for k in (lto, units) if k in env} == expected
            built = Path(env["CARGO_TARGET_DIR"]) / "host/release" / pgo.ENGINE
            built.parent.mkdir(parents=True, exist_ok=True)
            built.write_text(env["CARGO_ENCODED_RUSTFLAGS"])
        elif cmd[0] == tool:
            assert cmd[1:3] == ["merge", "-o"] and check
            cmd[3].write_bytes(b"profile")
        else:
            binary, _, threads, snapshot, destination = cmd
            assert snapshot.read_bytes() == request.read_bytes()
            phase = "generate" if binary.name == "instrumented" else "use"
            assert f"-Cprofile-{phase}=" in binary.read_text()
            if phase == "generate":
                assert Path(env["LLVM_PROFILE_FILE"]).parent == out / "raw"
            else:
                assert "LLVM_PROFILE_FILE" not in env
            runs.append((phase, int(threads)))
            last = runs[-1] == ("use", 8)
            if last and changed == "source":
                bridge.write_bytes(b"changed")
            result = dict(request_sha256=pgo._sha(snapshot), status="complete", expanded_states=2,
                          work_used=19 if last and changed == "result" else 18)
            destination.write_text(json.dumps(result))
        return subprocess.CompletedProcess(cmd, 0)

    monkeypatch.setattr(subprocess, "run", invoke)
    args = ["--output", str(out), "--llvm-profdata", str(tool), *options, str(request)]
    if changed:
        failure = "PGO replay differs" if changed == "result" else "source changed"
        with pytest.raises(ValueError, match=failure):
            pgo.main(args)
        assert not (out / "build.json").exists()
    else:
        pgo.main(args)
        report = json.loads((out / "build.json").read_text())
        for phase in ("generate", "use"):
            assert report[phase]["release_env"] == expected
        assert report["training"][0]["sha256"] == pgo._sha(request)
        assert (out / bridge.name).read_bytes() == bridge.read_bytes()
        with pytest.raises(FileExistsError):
            pgo.main(args)
    assert runs == [("generate", 1), ("generate", 8), ("use", 1), ("use", 8)]
