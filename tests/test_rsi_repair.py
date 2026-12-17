from copy import deepcopy

import pcbnew
import pytest

from helpers import FIXTURE
from lab import rsi_repair as repair


def grade(opens, findings=()):
    return {"geometry_ok": True, "opens": opens, "introduced_findings": list(findings),
            "introduced_errors": len(findings), "vias": 2, "track_length_mm": 20}


def test_only_better_boards_displace_the_best():
    old = grade(4, [("clearance", ["A1"])])
    assert not repair.improves(old, grade(3, [("clearance", ["B1"])]))
    assert repair.improves(old, grade(4))
    assert not repair.improves(old, grade(5))
    assert not repair.improves(old, dict(grade(2), geometry_ok=False))
    assert not repair.improves(old, old)
    assert repair.improves(old, dict(old, vias=1))
    assert not repair.improves(old, dict(old, vias=1, track_length_mm=25))


def test_open_endpoints_resolve_by_uuid_and_rotate():
    request = {"nets": [{"id": i, "name": n} for i, n in enumerate(("", "/a/X", "X", "/b/Y", "[x]"))],
               "pads": [{"id": key, "net": i} for i, key in enumerate("abcd", 1)]}
    report = {"unconnected_items": [{"items": [{"uuid": key, "description": "pad", "pos": key}]}
                                    for key in "abcda"]}
    gaps = repair.targets(report, request)
    assert gaps == [("/a/X", ["a", "a"]), ("/b/Y", ["c"])]
    assert [repair.selection(gaps, i) for i in (0, 1, 2, 4, 6)] == [
        ("/a/X", "a", 0), ("/b/Y", "c", 0), ("/a/X", "a", 1), ("/a/X", "a", 3), (None, None, 0)]


def test_native_removal_preserves_original_and_locked_copper(tmp_path):
    source = FIXTURE / "route_demo.kicad_pcb"
    board = pcbnew.LoadBoard(str(source))
    original = next(t for t in board.GetTracks() if isinstance(t, pcbnew.PCB_TRACK))
    original_ids = {obj.m_Uuid.AsString() for obj in board.GetTracks()}
    locked, movable = [], []
    for lock in (True, False):
        obj = pcbnew.PCB_TRACK(board)
        obj.SetStart(original.GetStart())
        obj.SetEnd(original.GetEnd())
        obj.SetNetCode(original.GetNetCode())
        obj.SetWidth(300000)
        obj.SetLayer(original.GetLayer())
        obj.SetLocked(lock)
        board.Add(obj)
        (locked if lock else movable).append(obj.m_Uuid.AsString())
    candidate, output = (tmp_path / n for n in ("candidate.kicad_pcb", "output.kicad_pcb"))
    assert pcbnew.SaveBoard(str(candidate), board, aSkipSettings=True)
    point = {"x": pcbnew.ToMM(original.GetStart().x), "y": pcbnew.ToMM(original.GetStart().y)}
    for action in (("other", point, 3), (None, None, 0, [*original_ids, *locked, *movable])):
        removed = repair.prepare(source, candidate, output, action)
        assert [item["uuid"] for item in removed] == movable
        saved = pcbnew.LoadBoard(str(output))
        assert {o.m_Uuid.AsString() for o in saved.GetTracks()} == original_ids.union(locked)
    original.SetWidth(original.GetWidth() + 20000)
    assert pcbnew.SaveBoard(str(candidate), board, aSkipSettings=True)
    with pytest.raises(ValueError, match="original copper"):
        repair.prepare(source, candidate, output)
    fp = next(iter(board.GetFootprints()))
    fp.SetPosition(fp.GetPosition() + pcbnew.VECTOR2I(100000, 0))
    assert pcbnew.SaveBoard(str(candidate), board, aSkipSettings=True)
    with pytest.raises(ValueError, match="original board design"):
        repair.prepare(source, candidate, output)


def test_matched_gain_requires_development_and_both_arms_protect_holdout():
    cases = [{"name": "a", "role": "development"}, {"name": "b", "role": "holdout"}]
    pair = {"inputs": "originals", "paired": {"fresh": grade(6), "continued": grade(4), "total_allowance": 20}}
    before = {c["name"]: deepcopy(pair) for c in cases}
    after = deepcopy(before)
    after["b"]["paired"]["continued"] = grade(3)
    assert repair.compare_pairs(before, after, cases) == ("", "")
    after["a"]["paired"]["continued"] = grade(2)
    assert repair.compare_pairs(before, after, cases) == ("a: 4 to 2 opens with continued routing", "")
    after["b"]["paired"]["fresh"] = grade(7)
    assert repair.compare_pairs(before, after, cases)[1].startswith("b: fresh")
    after["b"]["paired"]["total_allowance"] += 1
    assert "comparable" in repair.compare_pairs(before, after, cases)[1]


def test_seed_and_later_retries_cannot_change_matched_result(tmp_path):
    from unittest.mock import Mock
    from lab import rsi

    board = tmp_path / "seed.kicad_pcb"
    board.write_bytes(b"board")
    report = tmp_path / "drc.json"
    rsi.write(report, {"unconnected_items": [{"items": [{"uuid": "p", "pos": {"x": 0, "y": 0}}]}]})
    def saved(opens):
        return {"board": str(board), "sha256": repair.ev._sha(board),
                "metrics": dict(grade(opens), output_drc_report=str(report))}
    experiment = {"paired": {"continued": grade(12), "fresh": grade(16)}, "best": saved(12)}
    run = Mock(build={"revision": "r1"}, request={"nets": [{"id": 1, "name": "/N"}],
                                                  "pads": [{"id": "p", "net": 1}]})
    run.consider.return_value = saved(4)
    run.trial.side_effect = [(saved(6), {"status": "complete"}), (saved(3), {"status": "complete"})]
    path = tmp_path / "state"
    first = repair.step_case(run, path, experiment, board, True)
    second = repair.step_case(run, path, experiment, None, True)
    assert first["best"]["opens"] == 4 and second["best"]["opens"] == 3
    assert [c.args[2][2] for c in run.trial.call_args_list] == [0, 1]
    assert first["paired"] == second["paired"] == experiment["paired"]
    assert second["attempts"] == 2 and rsi.read(path / "state.json")["cursor"] == 0


def test_implicit_native_protection_cannot_change_between_comparison_arms(tmp_path, monkeypatch):
    from lab import rsi

    directory = tmp_path / "measurement"
    directory.mkdir()
    engine = directory / "kicad-route-engine"
    engine.write_bytes(b"router")
    rsi.write(directory / "build.json", {"revision": "r", "engine_sha256": repair.ev._sha(engine)})
    measurement = directory.with_suffix(".json")
    rsi.write(measurement, {"revision": "r", "inputs": rsi.digest({}),
                            "metrics": {"board": {"request_sha256": "measured"}}})
    monkeypatch.setattr(repair.ev, "evaluation_inputs", lambda config: {})
    monkeypatch.setattr(repair.ev, "_bench", lambda path: None)
    config = {"state_dir": str(tmp_path), "bench_dir": str(tmp_path), "cases": [{"name": "board"}]}
    [(name, runner, path, result)] = repair.measured_cases(config, measurement)
    assert name == "board" and runner is None and path is None and "skipped" in result


def test_identical_skips_are_missing_evidence_and_findings_are_multisets():
    cases = [{"name": "a", "role": "development"}]
    skipped = {"a": {"skipped": "unsupported flags"}}
    assert "comparable" in repair.compare_pairs(skipped, skipped, cases)[1]
    finding = ["clearance", ["pad"]]
    before = {"a": {"inputs": "i", "paired": {"total_allowance": 1, "fresh": grade(4, [finding]),
                                                "continued": grade(4)}}}
    after = deepcopy(before)
    after["a"]["paired"]["fresh"] = grade(4, [finding, finding])
    audit = {}
    assert repair.compare_pairs(before, after, cases, audit=audit)[1]
    assert len(audit["a"]["fresh"]["added"]) == 1
    assert repair.compare_pairs(before, before, cases)[1]


def test_repair_allows_only_regenerated_footprint_field_ids(tmp_path):
    # Older boards omit standard fields which KiCad creates on load.
    text = (FIXTURE / "route_demo.kicad_pcb").read_text()
    start = text.index('(property "Datasheet"')
    end = text.index('(property "Description"', start)
    source = tmp_path / "original.kicad_pcb"
    source.write_text(text[:start] + text[end:])
    candidate, output = tmp_path / "new.kicad_pcb", tmp_path / "checked.kicad_pcb"
    assert pcbnew.SaveBoard(str(candidate), pcbnew.LoadBoard(str(source)), aSkipSettings=True)
    assert repair.prepare(source, candidate, output) == []
    saved = candidate.read_text()
    candidate.write_text(saved.replace('(property "Datasheet" ""', '(property "Datasheet" "altered"', 1))
    with pytest.raises(ValueError, match="original board design"):
        repair.prepare(source, candidate, output)
    # An otherwise identical field whose ID exists in the original stays bound.
    uid = text.index('(uuid "', start) + len('(uuid "')
    candidate.write_text(text[:uid] + ('1' if text[uid] == '0' else '0') + text[uid + 1:])
    with pytest.raises(ValueError, match="original board design"):
        repair.prepare(FIXTURE / "route_demo.kicad_pcb", candidate, output)
