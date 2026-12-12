from types import SimpleNamespace

import pytest

from lab import rsi, rsi_gaps


def fixture(tmp_path, names):
    path = tmp_path / "report.json"
    rsi.write(path, {"unconnected_items": [{"items": [{"uuid": n, "pos": {"x": 0, "y": 0}}]} for n in names]})
    initial = {"metrics": {"output_drc_report": str(path), "opens": len(names), "introduced_errors": 0,
                           "introduced_findings": [], "geometry_ok": True, "vias": 0, "track_length_mm": 2}}
    run = SimpleNamespace(request={"nets": [{"name": n, "id": i} for i, n in enumerate("ABCD", 1)],
                                   "pads": [{"id": n, "net": i} for i, n in enumerate("ABCD", 1)]},
                          budgets={"work_limits": {"max_work": 10}, "max_expansions": 5},
                          identity={"route_timeout_ms": 5000})
    return run, initial


@pytest.mark.parametrize("names,attempts", [("", []), ("AABCC", ["A", "C", "B"]), ("ABCD", ["A", "B", "C"])])
def test_distinct_gaps_charge_failed_attempts(tmp_path, names, attempts):
    run, initial = fixture(tmp_path, names)
    def trial(best, directory, action, *, remaining):
        i = int(directory.name)
        assert remaining[:2] == (10 - 3*i, 5 - 2*i)
        assert action[2] == 0
        return best, {"work": 3, "expansions": min(remaining[1], 2), "changed": False, "status": "unroutable"}
    run.trial = trial
    result = rsi_gaps.sweep(run, initial, tmp_path / "test")
    assert [c["net"] for c in result["calls"]] == attempts
    assert result["continued"]["opens"] == len(names)


@pytest.mark.parametrize("failure", ["late", "timeout", "unknown", "overspend"])
def test_expiry_or_unknown_counters_do_not_create_free_retries(tmp_path, failure):
    run, initial = fixture(tmp_path, "ABC")
    now = [0]
    def trial(best, directory, action, *, remaining):
        if failure == "timeout":
            raise TimeoutError()
        if failure == "late":
            now[0] += 6
        return best, {"work": {"unknown": None, "overspend": 11}.get(failure, 1), "expansions": 2,
                      "changed": False, "status": "unroutable"}
    run.trial = trial
    result = rsi_gaps.sweep(run, initial, tmp_path / "test", clock=lambda: now[0])
    assert len(result["calls"]) == 1 and result["remaining"] is None
