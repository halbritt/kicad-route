import json
import subprocess

import pytest

from lab import rsi_isolate, rsi_report, rsi_service


def test_candidate_writes_only_scratch_and_target(tmp_path, monkeypatch):
    tree = tmp_path / "tree"
    work = tmp_path / "work"
    tree.mkdir()
    work.mkdir()
    (tree / "source").write_text("kept")
    hidden = tmp_path / "private"
    hidden.write_text("outside")
    monkeypatch.setenv("RSI_TEST_PRIVATE", "outside")
    script = """
import os, sys
from pathlib import Path
src, hidden = map(Path, sys.argv[1:])
assert not hidden.exists() and 'RSI_TEST_PRIVATE' not in os.environ
assert src.read_text() == 'kept'
try:
    src.write_text('changed')
except OSError:
    pass
else:
    raise AssertionError('source was writable')
Path('ok').write_text('done')
"""
    argv = rsi_isolate.candidate_env(["/usr/bin/python3", "-c", script, tree / "source", hidden],
                                    tree=tree, workdir=work)
    subprocess.run(argv, check=True, timeout=15)
    assert (work / "ok").read_text() == "done"
    assert (tree / "source").read_text() == "kept"
    with pytest.raises(ValueError):
        rsi_isolate.candidate_env(["true"], tree=tree, workdir=tmp_path)


def test_reference_requires_same_case_sidecars_and_flags(tmp_path):
    path = tmp_path / "reference.json"
    record = {"case": "a", "status": "scored", "stock_commit": "1" * 40,
              "grade": {"opens": 0, "introduced_errors": 0, "vias": 1, "track_length_mm": 9.1,
                        "kicad_version": "10", "passes": True},
              "input_hashes": {".kicad_pcb": "board", ".kicad_pro": "rules"}}
    path.write_text(json.dumps(record))
    metric = {"kicad_version": "10", "input_identity": {"args": [], "files": {
        "board": {"sha256": "board"}, ".kicad_pro": {"sha256": "rules"}}}}
    assert "9.10 mm" in rsi_report.stock_score("a", metric, path)
    assert "different" in rsi_report.stock_score("b", metric, path)
    metric["input_identity"]["args"] = ["--max-expansions", "1"]
    assert "different" in rsi_report.stock_score("a", metric, path)
    metric["input_identity"]["args"] = []
    metric["input_identity"]["files"][".kicad_pro"]["sha256"] = "other"
    assert "different" in rsi_report.stock_score("a", metric, path)


@pytest.mark.parametrize("interval", [60, 90])
def test_timer_rate_and_scoping(tmp_path, monkeypatch, interval):
    monkeypatch.setattr(rsi_service.shutil, "which", lambda exe: "/usr/bin/" + exe)
    config = tmp_path / "my config.json"
    config.write_text(json.dumps(dict(repo=str(tmp_path), state_dir=str(tmp_path / "state"),
                                      campaign="router-test", cases=[{}, {}])))
    units = rsi_service.make_units(config, interval)
    timer = units["kicad-route-rsi-router-test.timer"]
    # OnActiveSec can rearm during a manager reload and cause an extra proposal.
    triggers = [line for line in timer.splitlines() if line.startswith("On")]
    assert triggers == ["OnStartupSec=2s", f"OnUnitInactiveSec={interval}min"]
    assert "AccuracySec=5s" in timer.splitlines()
    assert "Unit=kicad-route-rsi-router-test.service" in timer.splitlines()
    service = units["kicad-route-rsi-router-test.service"]
    assert '"once"' in service and f'"{config}"' in service and "KillMode=control-group" in service
    with pytest.raises(ValueError):
        rsi_service.make_units(config, 0)


def test_committee_timer_uses_cairn(tmp_path, monkeypatch):
    config = tmp_path / "config.json"
    config.write_text(json.dumps({"state_dir": "/campaign", "cases": [], "cairn_committee": {}}))
    monkeypatch.setattr(rsi_service.shutil, "which",
                        lambda exe: None if exe == "codex" else "/opt/" + exe + "/bin/" + exe)
    service = rsi_service.make_units(config, 60)["kicad-route-rsi-campaign.service"]
    assert "/opt/cairn/bin" in service
