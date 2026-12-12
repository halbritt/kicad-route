"""Observer replay validation, independent of the candidate's routing policy."""
import json

import pytest

from lab import rsi_profile


@pytest.fixture
def report():
    charges = dict.fromkeys(rsi_profile.COSTS, 0)
    charges.update(work=12, expansions=3)
    rows = [
        {"id": 1, "parent": None, "stage": "solve"},
        {"id": 2, "parent": 1, "stage": "attempt"},
        {"id": 3, "parent": 2, "stage": "join", "inclusive": charges.copy(),
         "unit": {"SingleNet": 18}, "generated_probes": 1, "fixed_probes": 0},
    ]
    return {"schema": "kicad-route/solve-trace/1", "status": "work_exhausted", "arm": "baseline",
            "ledger": {"totals": charges.copy(), "stages": {"join": charges},
                       "events": rows, "events_seen": len(rows)}}


def observe(tmp_path, report):
    path = tmp_path / "route-trace-0.json"
    path.write_text(json.dumps(report))
    metrics = {"status": "work_exhausted", "work": 12, "expansions": 3}
    return rsi_profile.ledger_summary(path, metrics)


def test_trace_retains_only_known_numeric_fields(tmp_path, report):
    report["ledger"]["events"][-1]["inclusive"]["arbitrary"] = "not for proposals"
    profile = observe(tmp_path, report)
    hit, = profile["top_recorded_joins_by_work"]
    assert (hit["id"], hit["parent"], hit["work"], hit["expansions"]) == (3, 2, 12, 3)
    assert hit["net_id"] == 18 and "arbitrary" not in hit


@pytest.mark.parametrize("bad", ["totals", "charges", "status", "link", "stage", "counter", "missing"])
def test_rejects_malformed_and_unreconciled_data(tmp_path, report, bad):
    ledger = report["ledger"]
    if bad == "totals":
        ledger["totals"]["work"] += 1
    elif bad == "charges":
        ledger["stages"]["join"]["expansions"] += 1
    elif bad == "status":
        report["status"] = "complete"
    elif bad == "link":
        ledger["events"][1]["parent"] = 2
    elif bad == "stage":
        ledger["events"][2]["stage"] = "private"
    elif bad == "counter":
        ledger["events"][2]["generated_probes"] = True
    else:
        ledger["events"].pop()
    with pytest.raises(ValueError):
        observe(tmp_path, report)


def test_native_times_cannot_mix_requests_or_double_count_other_phases():
    operation = {"request": {"request_sha256": "frozen"}, "phases": [
        {"phase": "measure_refilled_copper", "elapsed_ms": 123},
        {"phase": "native_alternate_drc", "elapsed_ms": 51},
        {"phase": "measure_refilled_copper", "elapsed_ms": 13},
        {"phase": "cleanup", "elapsed_ms": 1000},
        {"phase": "native_apply_validate", "elapsed_ms": 750},
    ]}
    assert rsi_profile.native_phase_times(operation, "frozen") == {
        "measure_refilled_copper": 136, "native_alternate_drc": 51, "native_apply_validate": 750}
    with pytest.raises(ValueError):
        rsi_profile.native_phase_times(operation, "other")
