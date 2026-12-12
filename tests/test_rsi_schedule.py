import json

import pytest

from lab import rsi_schedule as policy


def test_schedule_balances_mechanisms_and_targets_despite_reordering_or_restart():
    visible = {"power": {"passes": False, "status": "work_exhausted"},
               "signal": {"passes": False, "status": "work_exhausted"},
               "other": {"passes": False, "status": "budget_exhausted", "repair_attempt": {"opens": 2}},
               "mixed": {"passes": False, "status": "unroutable"},
               "clean": {"passes": True, "status": "complete"}}
    served = []
    for i in range(8):
        target = policy.target_plan(visible, served, "research", ["mixed"])
        assert target["ordinal"] == i and not target["fallback"]
        assert target == policy.target_plan(dict(reversed(visible.items())), json.loads(json.dumps(served)),
                                            "research", ["mixed"])
        served.append({"parent": "research", "slot": target})
    assert [s["slot"]["kind"] for s in served] == list(policy.SLOTS)
    assert {s["slot"]["target"] for s in served} == set(visible)
    assert policy.target_plan(visible, served, "incumbent")["ordinal"] == 0
    with pytest.raises(ValueError):
        policy.target_plan(visible, [], "parent", ["hidden"])


def test_observer_never_interprets_free_text_or_stale_counters():
    for text in ("[observe:work] echo", "[observe:work]\n", "[observe:/etc]", "[observe:joins][observe:work]"):
        assert policy.request(text) is None
    assert policy.request("[observe:work]") == "work"
    assert "unavailable" in policy.observe("joins", {})
    assert "unavailable" in policy.observe("work", {"frontier": True, "search_profile": {"unavailable": "timeout"}})
    trace = {"totals": {"work": 8, "expansions": 1}, "exclusive_by_stage": {"join": {"work": 8}},
             "top_recorded_joins_by_work": [{"net_id": 3, "generated_probes": 2, "fixed_probes": 1}]*2,
             "omitted": 0}
    board = {"frontier": True, "work": 9, "expansions": 1, "search_profile": {"solve_trace": trace}}
    assert "unavailable" in policy.observe("work", board)
    board["work"] = 8
    assert policy.observe("joins", board)["repeated_nets_in_top_three"] == [3]
    assert len(policy.observe("blockers", board)["observed_probes_only"]) == 2
    assert policy.observe("work", board)["exclusive_by_stage"]["join"]["work"] == 8


def test_error_codes_only(tmp_path):
    log = tmp_path / "cargo.log"
    log.write_text("error[E0123]: /private/secret\n private board and results\nerror[E0123]: b")
    assert policy.failure_category(log) == "Rust compiler E0123"
    log.write_text("test result: FAILED. /private/secret")
    assert policy.failure_category(log) == "Rust test assertion failed"
    log.write_text("private")
    assert policy.failure_category(log) is None


def test_contact_uses_only_verified_geometry(tmp_path):
    import hashlib
    path = tmp_path / "request.json"
    request = {"pads": [{"id": "a", "net": 1, "at": [10, 10], "layers": ["F.Cu"],
                         "shape": {"kind": "rect", "half_size_nm": [1, 1]}}],
               "graphics": [{"id": "g", "net": 0, "layer": "F.Cu", "shape": {"kind": "polygon",
                   "filled": True, "outer": [[0, 0], [20, 0], [20, 20], [0, 20]], "width_nm": 1}}]}
    path.write_text(json.dumps(request))
    metric = {"reason": "isolated surface pad a (U1) is enclosed by foreign copper polygon g on F.Cu",
              "request_sha256": hashlib.sha256(path.read_bytes()).hexdigest()}
    assert policy.contact(path, metric) == {"enclosure_proved": True, "cells": 1}
    path.write_text("{}")
    assert "unavailable" in policy.contact(path, metric)
