"""Native speed comparisons have to be like-for-like even on failures."""
import json
import sys

import pytest

from lab import native_speed as speed


def test_public_panels_generate_both_sizes_and_preserve_inputs(tmp_path):
    pcbnew = pytest.importorskip("pcbnew")
    from lab import native_fixtures

    root = tmp_path / "boards"
    native_fixtures.generate(root)
    for panel, count in (("standard", 4), ("power", 2), ("array", 2)):
        cases = json.loads((root / f"{panel}.json").read_bytes())["cases"]
        assert len(cases) == len({c["name"] for c in cases}) == count
        for i, case in enumerate(cases):
            assert case["role"] == "development"
            speed.rsi_eval._case_inputs(case, 900_000)
            if panel == "standard":
                continue
            board = pcbnew.LoadBoard(case["board"])
            assert board.GetCopperLayerCount() == 10
            assert len(list(board.GetPads())) == (32 << i) ** 2 + 10
            assert bool(list(board.Zones())) == (panel == "power")
            assert case["args"] == ["--limits", str(root / "limits.json"),
                                    "--max-expansions", "1000000"]
    with pytest.raises(FileExistsError):
        native_fixtures.generate(root)


def sample(wall, states=120):
    return dict(identity=dict(status="unroutable", threads=4, winner=None,
                              routing=dict(expanded_states=states, work_used=180,
                                           request_sha256="same"),
                              replay_states=states, replay_work=160, replay_status="unroutable",
                              replay_sha256="plan", board_sha256=None),
                native=dict(wall_s=wall, cpu_s=wall * 2, peak_rss_kib=1000),
                replay=dict(wall_s=wall / 4, cpu_s=wall / 4, peak_rss_kib=300))


def test_median_per_case_then_sum_preserves_failed_cases_and_zero_state_runs():
    samples = {"one": dict(baseline=[sample(t) for t in (2, 80, 3)],
                           candidate=[sample(t) for t in (1, 20, 1)]),
               "two": dict(baseline=[sample(t, 0) for t in (5, 1, 90)],
                           candidate=[sample(t, 0) for t in (3, 1, 5)])}
    summary = speed.summarize(samples)
    assert summary["native_wall_speedup"] == 2
    assert summary["replay_throughput_speedup"] == 2
    assert summary["totals"]["candidate"]["replay_states_per_second"] == 120
    assert summary["totals"]["baseline"]["native_cpu_s"] == 16
    assert summary["completed_count"] == 0
    assert summary["completed"] is None
    assert speed.summarize({"two": samples["two"]})["replay_throughput_speedup"] is None


def test_fast_failure_does_not_inflate_the_completed_route_speedup():
    def builds(old, new, status, replay):
        pair = dict(baseline=[sample(old)], candidate=[sample(new)])
        for rows in pair.values():
            rows[0]["identity"].update(status=status, replay_status=replay)
        return pair

    samples = {"small": builds(2, 1, "complete", "complete"),
               "large": builds(40, 1, "work_exhausted", "work_exhausted"),
               "mixed": builds(21, 1, "complete", "budget_exhausted")}
    summary = speed.summarize(samples)
    assert summary["case_count"] == 3
    assert summary["completed_count"] == 1
    assert summary["native_wall_speedup"] == 21
    assert summary["completed"]["native_wall_speedup"] == 2
    assert summary["completed"]["replay_throughput_speedup"] == 2
    assert summary["cases"]["large"]["native_status"] == "work_exhausted"
    assert summary["cases"]["large"]["native_wall_speedup"] == 40
    assert summary["cases"]["mixed"]["replay_status"] == "budget_exhausted"
    samples["large"]["candidate"][0]["identity"]["replay_work"] += 1
    with pytest.raises(ValueError, match="replay_work"):
        speed.summarize(samples)


@pytest.mark.parametrize("field", ["status", "replay_status", "threads", "winner", "board_sha256", "replay_sha256",
                                  "replay_work", "work_used", "request_sha256", "expanded_states"])
@pytest.mark.parametrize("side", ["baseline", "candidate"])
def test_different_results_and_unstable_reference_are_ineligible(field, side):
    pairs = {k: [sample(2), sample(1)] for k in ("baseline", "candidate")}
    record = pairs[side][1]["identity"]
    if field not in record:
        record = record["routing"]
    record[field] = "changed"
    with pytest.raises(ValueError) as exc:
        speed.summarize({"board": pairs})
    name = field if field in pairs[side][0]["identity"] else f"routing.{field}"
    assert str(exc.value) == f"board: {side} repeat 1 changed ['{name}']"


def test_nested_identity_drift_lists_missing_and_new_fields_in_order():
    pairs = {k: [sample(2)] for k in ("baseline", "candidate")}
    candidate = pairs["candidate"][0]["identity"]
    del candidate["routing"]["work_used"]
    candidate["routing"]["extra"] = None
    candidate["winner"] = "different"
    with pytest.raises(ValueError) as exc:
        speed.summarize({"board": pairs})
    assert str(exc.value) == (
        "board: candidate repeat 0 changed ['routing.extra', 'routing.work_used', 'winner']"
    )


def test_only_new_hidden_property_uuids_may_differ():
    template = (b'(property "Description" ""\n  (at 0 0 0)\n  (layer "F.Fab")\n'
                b'  (hide yes)\n  (uuid "%s")\n)\n')
    a = b"0803394b-ebd1-4007-9302-f90c6ee81500"
    b = b"12b07dfc-ca7e-4e5c-903b-4db803b55455"
    assert speed.board_digest(template % a, b"") == speed.board_digest(template % b, b"")
    assert speed.board_digest(template % a, a) != speed.board_digest(template % b, a)
    for data in (b'(segment (uuid "%s"))', template.replace(b"hide yes", b"hide no")):
        assert speed.board_digest(data % a, b"") != speed.board_digest(data % b, b"")
    assert speed.board_digest(template % a, b"") != speed.board_digest(
        template.replace(b"0 0 0", b"1 0 0") % b, b"")


def test_panel_skips_holdouts_and_alternates_orders(tmp_path, monkeypatch):
    board = tmp_path / "board.kicad_pcb"
    board.write_text("(kicad_pcb)")
    cases = [dict(name=name, board=str(board), role="development") for name in ("a", "b")]
    panel = tmp_path / "cases.json"
    speed.write(panel, dict(cases=cases + [dict(role="holdout")]))
    order = []

    def run(directory, engine, bridge, case, *args):
        order.append(directory.name)
        assert args[-1] == ("prewarm" if directory.name.endswith("candidate") else "off")
        return sample(1)

    monkeypatch.setattr(speed, "sample", run)
    monkeypatch.setattr(speed.subprocess, "check_output", lambda *args, **kwargs: "test")
    output = tmp_path / "results"
    builds = ["--baseline", sys.executable, __file__, "--candidate", sys.executable, __file__]
    speed.main([*builds, "--panel", str(panel), "--output", str(output), "--repeats", "2",
                "--baseline-cuda", "off", "--candidate-cuda", "prewarm"])
    assert json.loads((output / "inputs.json").read_bytes())["cuda_modes"] == {
        "baseline": "off", "candidate": "prewarm"}
    assert order == ["0-0-baseline", "0-0-candidate", "0-1-candidate", "0-1-baseline",
                     "1-0-candidate", "1-0-baseline", "1-1-baseline", "1-1-candidate"]
    assert json.loads((output / "summary.json").read_bytes())["native_wall_speedup"] == 1


def test_cuda_mode_is_local_to_measured_child_and_reports_fallback(tmp_path, monkeypatch):
    monkeypatch.setenv("KICAD_ROUTE_CUDA", "auto")
    monkeypatch.setenv("KICAD_ROUTE_CUDA_TRACE", "1")
    cmd = [sys.executable, "-c", """
import os
print(os.environ["KICAD_ROUTE_CUDA"])
print("route_warm device_status=0")
print("route_forest pins=2048 groups=256 steps=64 device_status=0 us=79")
print("route_contacts points=25 comparisons=625 device_status=-1")
print("route_contacts points=25 comparisons=625 device_status=-1")
print("other device_status=-1")
"""]
    result = speed.measure(tmp_path, "forced", cmd, "force")
    assert result["exit"] == 0
    assert result["cuda_calls"] == {"route_warm": {"0": 1}, "route_forest": {"0": 1},
                                    "route_contacts": {"-1": 2}}
    assert (tmp_path / "forced.log").read_bytes().startswith(b"force\n")
    monkeypatch.delenv("KICAD_ROUTE_CUDA_TRACE")
    assert "cuda_calls" not in speed.measure(tmp_path, "inherited", cmd)
    assert (tmp_path / "inherited.log").read_bytes().startswith(b"auto\n")


def test_project_footprint_dependencies_are_frozen_and_staged(tmp_path):
    source = tmp_path / "library.pretty" / "Device.kicad_mod"
    source.parent.mkdir()
    source.write_text('(footprint "Device")')
    (tmp_path / "fp-lib-table").write_text(
        '(fp_lib_table (lib (name "L")(type "KiCad")(uri "${KIPRJMOD}/library.pretty")))')
    case = dict(board=str(tmp_path / "board.kicad_pcb"))
    inventory = speed.libraries(case)
    assert inventory and speed.libraries(case, tmp_path / "staged") == inventory
    assert (tmp_path / "staged" / source.relative_to(tmp_path)).read_bytes() == source.read_bytes()
    source.write_text('(footprint "Other")')
    assert speed.libraries(case) != inventory
