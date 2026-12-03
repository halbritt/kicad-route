from copy import deepcopy
import json
from types import SimpleNamespace

import pcbnew
import pytest

from lab import rsi_eval as evaluator


CASES = [
    {"name": "development", "role": "development"},
    {"name": "holdout", "role": "holdout"},
]


def scores():
    return {
        case["name"]: {
            "input_identity": dict(case), "request_sha256": "same request",
            "status": "complete", "complete": True, "passes": True, "geometry_ok": True,
            "opens": 0, "introduced_errors": 0, "introduced_by_type": {}, "introduced_findings": [],
            "vias": 1, "track_length_mm": 10.0, "work": 100, "expansions": 100, "wall_s": 10.0,
        }
        for case in CASES
    }


@pytest.mark.parametrize(("change", "reason"), [
    ({"status": "unroutable", "complete": False, "passes": False}, "completion/status"),
    ({"geometry_ok": False, "passes": False}, "geometry"),
    ({"opens": 1, "passes": False}, "opens"),
    ({"introduced_errors": 1, "introduced_by_type": {"clearance": 1},
      "introduced_findings": [["clearance", ["item"]]], "passes": False}, "introduced_errors"),
    ({"vias": 2}, "vias"),
    ({"track_length_mm": 10.31}, "track_length_mm"),
    ({"work": 111}, "work"),
    ({"request_sha256": "changed routing rules"}, "request"),
    ({"input_identity": {"changed": True}}, "sidecars"),
])
def test_dev_gain_does_not_hide_holdout_regression(change, reason):
    base = scores()
    candidate = deepcopy(base)
    candidate["development"]["vias"] = 0
    candidate["holdout"].update(change)
    accepted, why = evaluator.compare(base, candidate, CASES)
    assert not accepted
    assert why.startswith("holdout:") and reason in why


def test_promotion_requires_measurement_on_development_board():
    base = scores()
    candidate = deepcopy(base)
    candidate["development"].update(wall_s=1.0, work=50, expansions=50)
    candidate["holdout"]["vias"] = 0
    assert evaluator.compare(base, candidate, CASES) == (False, "no measured development gain")
    candidate["development"].update(vias=0, track_length_mm=10.2)
    accepted, why = evaluator.compare(base, candidate, CASES)
    assert accepted
    assert "development: vias" in why
    assert "track_length_mm increased from 10.0 to 10.2" in why


def test_anchor_check_protects_against_cumulative_regression():
    anchor = scores()
    anchor["development"]["vias"] = 2
    incumbent = deepcopy(anchor)
    incumbent["development"].update(vias=1, track_length_mm=10.2)
    candidate = deepcopy(incumbent)
    candidate["development"].update(vias=0, track_length_mm=10.4)
    assert evaluator.compare(incumbent, candidate, CASES)[0]
    accepted, why = evaluator.compare(anchor, candidate, CASES, require_gain=False)
    assert not accepted
    assert "track_length_mm increased materially" in why
    assert evaluator.compare(anchor, anchor, CASES, require_gain=False) == (True, "protected measurements hold")


def test_failed_cases_cannot_earn_efficiency_gains_but_clean_completion_counts():
    candidate = scores()
    base = deepcopy(candidate)
    base["development"].update(status="work_exhausted", complete=False, passes=False)
    candidate["development"].update(status="work_exhausted", complete=False, passes=False, work=10)
    assert not evaluator.compare(base, candidate, CASES)[0]
    candidate["development"].update(status="complete", complete=True, passes=False, opens=1)
    assert not evaluator.compare(base, candidate, CASES)[0]
    candidate["development"].update(passes=True, opens=0)
    assert evaluator.compare(base, candidate, CASES) == (True, "development: completed routing")


def test_less_work_cannot_promote_a_saved_board_that_fails_grade():
    base = scores()
    base["development"].update(passes=False, opens=2)
    candidate = deepcopy(base)
    candidate["development"]["work"] = 50
    assert not evaluator.compare(base, candidate, CASES)[0]
    candidate["development"]["opens"] = 1
    assert evaluator.compare(base, candidate, CASES) == (True, "development: opens")


def test_paired_external_cpu_improvement_can_promote_only_opted_in_passing_development_case():
    base = scores()
    base["development"]["input_identity"]["performance_repeats"] = 3
    base["development"]["performance_cpu_s"] = [1.2, 1.3, 1.25]
    candidate = deepcopy(base)
    candidate["development"]["performance_cpu_s"] = [1.1, 1.1, 1.15]
    accepted, why = evaluator.compare(base, candidate, CASES)
    assert accepted
    assert "external CPU time fell from 1.250 s to 1.100 s" in why
    for rejected in ([1.1, 1.31, 1.15], [1.1, 1.1], [1.1, 1.24, 1.15], [1.1, float("nan"), 1.15]):
        candidate["development"]["performance_cpu_s"] = rejected
        assert not evaluator.compare(base, candidate, CASES)[0]
    candidate["development"].update(performance_cpu_s=[1.1, 1.1, 1.15],
                                    performance_error="repeat changed physical grade", vias=0)
    assert evaluator.compare(base, candidate, CASES) == (False, "development: repeat changed physical grade")


def test_repeated_board_can_use_fresh_uuids_but_must_match_copper_grade():
    primary = scores()["development"]
    primary.update(track_segments=10, routed_sha256="original")
    repeated = dict(primary, routed_sha256="fresh UUIDs")
    assert evaluator._repeated_grade(primary, repeated)
    assert not evaluator._repeated_grade(primary, dict(repeated, track_segments=11))
    assert not evaluator._repeated_grade(primary, dict(repeated, request_sha256="different"))


def test_equal_error_counts_do_not_hide_a_new_drc_finding():
    base = scores()
    base["holdout"].update(passes=False, introduced_errors=1, introduced_by_type={"clearance": 1},
                           introduced_findings=[["clearance", ["old item"]]])
    candidate = deepcopy(base)
    candidate["development"]["vias"] = 0
    candidate["holdout"]["introduced_findings"] = [["clearance", ["new item"]]]
    accepted, why = evaluator.compare(base, candidate, CASES)
    assert not accepted
    assert "absent from the incumbent output" in why


def test_snapshots_board_rules_and_bounded_route_options(tmp_path):
    original = tmp_path / "demo.kicad_pcb"
    original.write_text("board bytes")
    original.with_suffix(".kicad_pro").write_text("project bytes")
    original.with_suffix(".kicad_dru").write_text("rules bytes")
    limits = tmp_path / "custom-budget.json"
    limits.write_text('{"max_work": 123}')
    case = {"name": "buck", "role": "development", "board": str(original),
            "args": ["--limits", str(limits), "--max-expansions", "456"]}
    _, identity = evaluator._case_inputs(case, 321)
    out = tmp_path / "result"
    out.mkdir()
    source, args, options, frozen = evaluator._stage_case(case, identity, out)
    assert source.read_text() == "board bytes"
    assert source.with_suffix(".kicad_pro").read_text() == "project bytes"
    assert source.with_suffix(".kicad_dru").read_text() == "rules bytes"
    assert options["--limits"].read_bytes() == limits.read_bytes()
    assert args == ["--limits", str(options["--limits"]), "--max-expansions", "456"]
    assert frozen[source] == identity["files"]["board"]["sha256"]
    original.with_suffix(".kicad_dru").write_text("changed rule")
    with pytest.raises(ValueError, match="input changed"):
        evaluator._stage_case(case, identity, out)


def test_geometry_detects_moved_footprint_and_changed_pad_net(tmp_path):
    board = pcbnew.BOARD()
    footprint = pcbnew.FOOTPRINT(board)
    footprint.SetReference("U1")
    board.Add(footprint)
    net = pcbnew.NETINFO_ITEM(board, "SIGNAL", 1)
    board.Add(net)
    pad = pcbnew.PAD(footprint)
    pad.SetNumber("1")
    pad.SetSize(pcbnew.VECTOR2I(1_000_000, 1_000_000))
    footprint.Add(pad)
    path = tmp_path / "board.kicad_pcb"
    assert pcbnew.SaveBoard(str(path), board)
    before = evaluator._geometry(path)
    pad.SetNetCode(net.GetNetCode())
    assert pcbnew.SaveBoard(str(path), board)
    connected = evaluator._geometry(path)
    assert before != connected
    footprint.SetPosition(pcbnew.VECTOR2I(1_000_000, 2_000_000))
    assert pcbnew.SaveBoard(str(path), board)
    assert connected != evaluator._geometry(path)


def test_drc_report_is_required_even_when_cli_returns_success(tmp_path):
    original = tmp_path / "demo.kicad_pcb"
    original.write_text("board bytes")

    def run(argv, log, **kwargs):
        log.write_text("exit zero without a report")
        return {"exit_code": 0, "timed_out": False, "log": str(log)}

    bench = SimpleNamespace(run=run, copy_rules=lambda source, dest: None)
    with pytest.raises(FileNotFoundError, match="drc.json"):
        evaluator._drc(original, original, bench, tmp_path / "grade", 1)


def test_native_resource_rejection_is_distinct_from_a_crash(tmp_path):
    source = tmp_path / "demo.kicad_pcb"
    source.write_text("board bytes")
    operation = tmp_path / "operation.json"
    request, routed = tmp_path / "request.json", tmp_path / "routed.kicad_pcb"
    run = {"exit_code": 5, "timed_out": False, "log": "route.log", "wall_s": 2}
    request.write_bytes(b'{"source_id":"example"}')
    request_sha = evaluator._sha(request)
    request.unlink()
    response = {
        "schema": evaluator.OP_SCHEMA, "status": "work_exhausted", "exit_code": 5,
        "source": {"source_sha256": evaluator._sha(source)}, "binary": {"binary_sha256": "engine"},
        "request": {"request_sha256": request_sha, "request_json": '{"source_id":"example"}'},
        "publication": {"published": False}, "budgets": {"wall_elapsed_ms": 2000},
        "routing": {"work_used": 123, "expanded_states": 45},
    }
    operation.write_text(json.dumps(response))
    metric = evaluator._native_result(operation, run, source, request, routed, "engine", {})
    assert metric["status"] == "work_exhausted"
    assert metric["complete"] is False and metric["work"] == 123
    assert evaluator._sha(request) == request_sha
    response.update(status="internal_error", exit_code=7)
    run["exit_code"] = 7
    operation.write_text(json.dumps(response))
    with pytest.raises(RuntimeError, match="internal_error"):
        evaluator._native_result(operation, run, source, request, routed, "engine", {})
    operation.unlink()
    run["exit_code"] = -11
    with pytest.raises(RuntimeError, match="no structured native result"):
        evaluator._native_result(operation, run, source, request, routed, "engine", {})


def test_net_probe_uses_only_unambiguous_input_connections():
    names = ["A", "/nested/A", "/B", "C*", "!fault", "/D", "/E", "/F"]
    req = {"nets": [{"id": i, "name": n} for i, n in enumerate(names, 1)],
           "pads": [{"id": n, "net": i} for i, n in enumerate(names, 1)]}
    links = [{"items": [{"uuid": n}]} for i, n in enumerate(names, 1) for _ in range(i)]
    assert evaluator.probe_scope(req, {"unconnected_items": links}, 32) == ["/nested/A", "/B", "/D", "/E", "/F"]
    assert evaluator.probe_scope(req, {"unconnected_items": list(reversed(links))}, 2) == ["/B", "/E"]
    assert evaluator.probe_scope(req, {"unconnected_items": []}, 4) == []
    assert evaluator.probe_sizes({"development_probe_nets": [4, 16]}) == [4, 16]
    for size in (-1, True, 33, [8, 4], [1, 2, 3, 4]):
        with pytest.raises(ValueError):
            evaluator.probe_sizes({"development_probe_nets": size})


def test_changed_exhaustion_class_is_research_only_on_graded_development():
    baseline = scores()
    for case in CASES:
        m = baseline[case["name"]]
        m.update(status="budget_exhausted", passes=False, complete=False, frontier={"opens": 3})
    candidate = deepcopy(baseline)
    candidate["development"]["status"] = "work_exhausted"
    assert not evaluator.compare(baseline, candidate, CASES, require_gain=False)[0]
    assert evaluator.compare(baseline, candidate, CASES, require_gain=False, research=True)[0]
    candidate["holdout"]["status"] = "work_exhausted"
    assert not evaluator.compare(baseline, candidate, CASES, require_gain=False, research=True)[0]
    candidate["holdout"]["status"] = "budget_exhausted"
    del candidate["development"]["frontier"]
    assert not evaluator.compare(baseline, candidate, CASES, require_gain=False, research=True)[0]


def test_search_profile_needs_matching_counters_and_uses_only_development(tmp_path, monkeypatch):
    from lab import rsi_profile
    from hashlib import sha256
    native = tmp_path / "native"
    native.mkdir()
    request = b'{"nets":[{"id":7,"name":"SUPPLY"}]}'
    (native / "request.json").write_bytes(request)
    score = {"status": "budget_exhausted", "work": 300, "expansions": 20,
             "request_sha256": sha256(request).hexdigest()}
    actual = {"status": score["status"], "request_sha256": score["request_sha256"],
              "work_used": 300, "expanded_states": 20}
    def run(cmd, log, cwd, timeout):
        (cwd / "result.json").write_text(json.dumps(actual))
        (cwd / "active-unit.json").write_text('{"nets":[7]}')
        (cwd / "joins.json").write_text('{"most_expensive_joins":[{"net_id":7,"expansions":17}]}')
        return {"exit_code": 4, "timed_out": False}
    monkeypatch.setattr(rsi_profile, "candidate_env", lambda cmd, **kwargs: cmd)
    def measure(label):
        return rsi_profile.measure(None, tmp_path, tmp_path / label, native, score, SimpleNamespace(run=run), 10)
    assert measure("matched")["most_expensive_joins"][0]["net_name"] == "SUPPLY"
    actual["expanded_states"] += 1
    assert "unavailable" in measure("changed")
    cfg = {"cases": CASES, "development_frontiers": True}
    assert rsi_profile.collect(None, cfg, None, {"holdout": {"frontier": {"opens": 5}}}, {"holdout"}) == {}
