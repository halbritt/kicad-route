from __future__ import annotations

import hashlib
import json
from pathlib import Path

import pytest

from lab.rsi_diagnostics import failure_diagnostics


def _sha_bytes(raw: bytes) -> str:
    return hashlib.sha256(raw).hexdigest()


def _make_case(
    base: Path,
    *,
    request_obj: dict | None = None,
    drc_obj: dict | None = None,
    op_overrides: dict | None = None,
    keep_request_file: bool = True,
    embed_request_json: bool = True,
) -> Path:
    base.mkdir(parents=True, exist_ok=True)
    native = base / "native"
    native.mkdir(exist_ok=True)
    source_sha = "a" * 64
    if request_obj is None:
        request_obj = {
            "version": 1,
            "source_id": source_sha,
            "layer": "F.Cu",
            "layers": ["F.Cu", "B.Cu"],
            "bounds": {"min": [0, 0], "max": [20_000_000, 10_000_000]},
            "rules": {
                "width_nm": 150_000,
                "clearance_nm": 150_000,
                "grid_nm": 150_000,
                "edge_clearance_nm": 250_000,
            },
            "nets": [{"id": 0, "name": ""}, {"id": 1, "name": "GND"}, {"id": 2, "name": "SIG"}],
            "pads": [
                {"id": "10000000-0000-4000-8000-000000000001", "net": 1, "at": [1_000_000, 1_000_000],
                 "shape": {"kind": "rect", "half_size_nm": [250_000, 250_000]}, "footprint_ref": "U1", "pad_number": "1"},
                {"id": "10000000-0000-4000-8000-000000000002", "net": 1, "at": [1_500_000, 1_000_000],
                 "shape": {"kind": "rect", "half_size_nm": [250_000, 250_000]}, "footprint_ref": "U1", "pad_number": "2"},
                {"id": "10000000-0000-4000-8000-000000000003", "net": 2, "at": [5_000_000, 2_000_000],
                 "shape": {"kind": "circle", "radius_nm": 400_000},
                 "drill": {"kind": "circle", "diameter_nm": 300_000},
                 "layers": ["F.Cu", "B.Cu"], "footprint_ref": "J1", "pad_number": "1"},
                {"id": "10000000-0000-4000-8000-000000000004", "net": 2, "at": [9_000_000, 2_000_000],
                 "shape": {"kind": "rect", "half_size_nm": [250_000, 250_000]}, "orientation_mdeg": 45_000,
                 "footprint_ref": "U2", "pad_number": "1"},
            ],
            "tracks": [
                {"id": "20000000-0000-4000-8000-000000000001", "net": 1,
                 "start": [1_000_000, 1_000_000], "end": [1_500_000, 1_000_000],
                 "width_nm": 150_000, "locked": True, "layer": "F.Cu"},
            ],
            "vias": [],
            "zones": [{"id": "30000000-0000-4000-8000-000000000001", "net": 1, "layers": ["B.Cu"],
                       "outer": [[0, 0], [5_000_000, 0], [5_000_000, 5_000_000]], "filled": True}],
            "max_expansions": 100_000,
            "limits": {"max_work": 100_000_000, "max_items": 100_000,
                       "max_search_entries": 1_000_000, "max_journal_entries": 1_000_000, "max_depth": 64},
            "components": [{"ref_des": "U1"}, {"ref_des": "U2"}, {"ref_des": "J1"}],
        }
    req_raw = json.dumps(request_obj).encode("utf-8")
    req_sha = _sha_bytes(req_raw)
    if keep_request_file:
        (native / "request.json").write_bytes(req_raw)

    in_grade = base / "input-grade"
    in_grade.mkdir(exist_ok=True)
    if drc_obj is None:
        drc_obj = {
            "kicad_version": "10.0.8",
            "coordinate_units": "mm",
            "unconnected_items": [
                {
                    "type": "unconnected_items",
                    "severity": "error",
                    "items": [
                        {"description": "PTH pad 1 [SIG] of J1", "uuid": "10000000-0000-4000-8000-000000000003"},
                        {"description": "Pad 1 [SIG] of U2 on F.Cu", "uuid": "10000000-0000-4000-8000-000000000004"},
                    ],
                },
            ],
            "violations": [
                {"type": "copper_edge_clearance", "severity": "error", "items": []},
                {"type": "silk_overlap", "severity": "warning", "items": []},
            ],
        }
    (in_grade / "drc.json").write_text(json.dumps(drc_obj), encoding="utf-8")

    op = {
        "schema": "kicad-route/native-operation/1",
        "version": 1,
        "operation_id": "op-1",
        "binary": {"name": "kicad-route-engine", "crate_version": "0.1.0", "binary_sha256": "b" * 64},
        "status": "budget_exhausted",
        "exit_code": 4,
        "reason": "total expansion budget exhausted",
        "source": {
            "original_path": "/home/operator/boards/demo.kicad_pcb",
            "canonical_path": "/home/operator/boards/demo.kicad_pcb",
            "source_sha256": source_sha,
            "source_bytes": 1024,
            "sidecar_check": {"passed": True},
            "snapshot_sha256": source_sha,
        },
        "request": {
            "max_expansions": 100_000,
            "request_sha256": req_sha,
            "request_bytes": len(req_raw),
            "saved_request_path": None,
            "request_json": req_raw.decode("utf-8") if embed_request_json else None,
        },
        "budgets": {
            "work_limits": dict(request_obj["limits"]),
            "max_expansions": 100_000,
            "operation_timeout_ms": 120_000,
            "child_output_limit_bytes": 1_048_576,
            "wall_elapsed_ms": 1500,
        },
        "phases": [
            {"phase": "pre_snapshot_admission", "status": "ok", "elapsed_ms": 1, "detail": None, "child": None},
            {"phase": "snapshot_stage", "status": "ok", "elapsed_ms": 1, "detail": None, "child": None},
            {"phase": "native_export", "status": "ok", "elapsed_ms": 300, "detail": None, "child": None},
            {"phase": "rust_route", "status": "failed", "elapsed_ms": 1190, "detail": "total expansion budget exhausted", "child": None},
            {"phase": "cleanup", "status": "ok", "elapsed_ms": 1, "detail": None, "child": None},
        ],
        "routing": {
            "result_version": 3,
            "status": "budget_exhausted",
            "expanded_states": 100_000,
            "work_used": 40_000_000,
            "added_track_count": 0,
            "added_via_count": 0,
            "removed_track_count": 0,
            "request_sha256": req_sha,
        },
        "staging": {"dir": "/tmp/kicad-route-op-1", "cleaned_up": True, "cleanup_error": None},
        "publication": {"destination_path": "/tmp/out.kicad_pcb", "commit_point_reached": False, "published": False},
    }
    if op_overrides:
        op.update(op_overrides)
    (native / "operation.json").write_text(json.dumps(op), encoding="utf-8")
    return base


def test_bounded_termination_distills_context_limits_and_input_connectivity(tmp_path):
    case_dir = _make_case(tmp_path / "case")
    diag = failure_diagnostics(case_dir)
    serialized = json.dumps(diag, allow_nan=False)
    assert "/home/" not in serialized and "/tmp/" not in serialized
    assert "10000000-0000-4000-8000" not in serialized

    assert diag["termination"] == {
        "status": "budget_exhausted",
        "exit_code": 4,
        "kind": "expansion_budget_exhausted",
        "failed_phase": "rust_route",
        "phase_elapsed_ms": 1190,
        "wall_elapsed_ms": 1500,
        "published": False,
        "reason": "total expansion budget exhausted",
    }
    assert diag["preflight_block"] is None
    assert diag["observed_limits"]["exhausted_bound"] == "max_expansions"
    assert diag["observed_limits"]["expanded_states"] == 100_000
    assert diag["observed_limits"]["work_used"] == 40_000_000
    assert diag["observed_limits"]["work_per_expansion"] == 400.0
    assert diag["physical_context"]["copper_layers"] == 2
    assert diag["physical_context"]["span_mm"] == [20.0, 10.0]
    assert diag["physical_context"]["non_orthogonal_pads"] == 1
    assert diag["physical_context"]["min_pad_pitch_nm"] == 500_000

    conn = diag["baseline_connectivity"]
    assert conn["signal_nets"] == 2 and conn["multi_pad_nets"] == 2
    assert conn["signal_pads"] == 4 and conn["surface_pads"] == 3 and conn["plated_pads"] == 1
    assert conn["input_tracks"] == 1 and conn["input_vias"] == 0 and conn["input_zones"] == 1
    assert conn["input_drc_opens"] == 1 and conn["input_drc_open_nets"] == 1
    assert conn["input_drc_errors"] == 1 and conn["input_drc_errors_by_type"] == {"copper_edge_clearance": 1}
    assert conn["routed_published"] is False
    assert conn["routed_tracks"] == 0 and conn["routed_vias"] == 0


def test_preflight_enclosed_pad_and_export_block_and_arbitrary_board_path_scrubbing(tmp_path):
    pad_id = "6e34de5f-e239-44f9-9f76-e35b6d5e57f0"
    gfx_id = "977551d5-4fec-461a-bbe5-47b5f15f9e0c"
    source_sha = "c" * 64
    req = {
        "version": 1,
        "source_id": source_sha,
        "layer": "F.Cu",
        "layers": ["F.Cu", "B.Cu"],
        "bounds": {"min": [-15_000_000, -7_000_000], "max": [15_000_000, 7_000_000]},
        "rules": {"width_nm": 200_000, "clearance_nm": 200_000, "grid_nm": 200_000, "edge_clearance_nm": 500_000},
        "nets": [{"id": 0, "name": ""}, {"id": 1, "name": "NET1"}],
        "pads": [
            {"id": pad_id, "net": 1, "at": [2_915_000, -1_560_000],
             "shape": {"kind": "rect", "half_size_nm": [750_000, 450_000]}, "fromto_id": "U2-2"},
            {"id": "ded6b8dd-333c-4616-992b-be785699496c", "net": 1, "at": [-9_000_000, 0],
             "shape": {"kind": "rect", "half_size_nm": [500_000, 500_000]}, "fromto_id": "USB1-1"},
        ],
        "tracks": [],
        "graphics": [
            {"id": gfx_id, "net": 0, "layer": "F.Cu",
             "shape": {"kind": "polygon", "outer": [[2_000_000, -2_100_000], [7_000_000, -2_100_000], [7_000_000, -600_000]],
                       "width_nm": 100_000, "filled": True}},
        ],
        "max_expansions": 100_000,
        "limits": {"max_work": 100_000_000, "max_items": 100_000,
                   "max_search_entries": 1_000_000, "max_journal_entries": 1_000_000, "max_depth": 64},
    }
    drc = {
        "kicad_version": "10.0.8",
        "unconnected_items": [
            {"type": "unconnected_items", "severity": "error", "items": [
                {"description": "Pad 2 [NET1] of U2 on F.Cu", "uuid": pad_id},
                {"description": "Pad 1 [NET1] of USB1 on F.Cu", "uuid": "ded6b8dd-333c-4616-992b-be785699496c"},
            ]},
        ],
        "violations": [
            {"type": "clearance", "severity": "error", "items": [
                {"description": "Pad 2 [NET1] of U2 on F.Cu", "uuid": pad_id},
                {"description": "Polygon [<no net>] of U2 on F.Cu", "uuid": gfx_id},
            ]},
        ],
    }
    reason = f"isolated surface pad {pad_id} (U2-2, net 1) is enclosed by foreign copper polygon {gfx_id} on F.Cu"
    req_sha = _sha_bytes(json.dumps(req).encode("utf-8"))
    enclosed_dir = _make_case(
        tmp_path / "enclosed",
        request_obj=req,
        drc_obj=drc,
        op_overrides={
            "status": "unroutable",
            "exit_code": 3,
            "reason": reason,
            "source": {"original_path": "/boards/secret/demo.kicad_pcb", "source_sha256": source_sha, "sidecar_check": {"passed": True}},
            "routing": {
                "result_version": 3, "status": "unroutable", "expanded_states": 0, "work_used": 6891,
                "added_track_count": 0, "added_via_count": 0, "removed_track_count": 0, "request_sha256": req_sha,
            },
        },
    )
    diag = failure_diagnostics(enclosed_dir)
    assert diag["termination"]["kind"] == "preflight_unroutable"
    assert diag["observed_limits"]["exhausted_bound"] is None
    assert diag["observed_limits"]["work_per_expansion"] is None
    assert diag["preflight_block"] == {
        "stage": "engine_preflight",
        "kind": "enclosed_surface_pad",
        "reason": "isolated surface pad <uuid> (U2-2, net 1) is enclosed by foreign copper polygon <uuid> on F.Cu",
        "net_pad_count": 2,
        "pad_is_surface_only": True,
        "foreign_polygon_unnetted": True,
        "input_drc_conflicts_with_blocker": 1,
    }

    # Export refusal before request exists, with /boards/... path in reason, and unroutable without routing summary
    export_dir = _make_case(
        tmp_path / "export_fail",
        keep_request_file=False,
        embed_request_json=False,
        op_overrides={
            "status": "unsupported",
            "exit_code": 2,
            "reason": "unsupported .kicad_dru in /boards/private_corpus/board_x.kicad_dru",
            "request": {"max_expansions": 100_000, "request_sha256": None, "request_bytes": None,
                        "saved_request_path": None, "request_json": None},
            "phases": [
                {"phase": "pre_snapshot_admission", "status": "ok", "elapsed_ms": 1, "detail": None, "child": None},
                {"phase": "snapshot_stage", "status": "ok", "elapsed_ms": 1, "detail": None, "child": None},
                {"phase": "native_export", "status": "failed", "elapsed_ms": 50, "detail": "unsupported", "child": None},
                {"phase": "cleanup", "status": "ok", "elapsed_ms": 1, "detail": None, "child": None},
            ],
            "routing": None,
        },
    )
    exp_diag = failure_diagnostics(export_dir)
    assert "/boards/" not in json.dumps(exp_diag)
    assert "board_x.kicad_dru" not in json.dumps(exp_diag)
    assert exp_diag["physical_context"] is None
    assert exp_diag["preflight_block"]["stage"] == "export"
    assert exp_diag["preflight_block"]["kind"] == "unsupported_feature"
    assert exp_diag["baseline_connectivity"]["input_drc_opens"] == 1
    assert exp_diag["baseline_connectivity"]["input_drc_open_nets"] == 1


def test_tentative_copper_internal_error_sentinels_and_output_grade_boundaries(tmp_path):
    # 1. Tentative copper on native_validation_failed is never counted as routed; stale output-grade is ignored.
    val_dir = _make_case(
        tmp_path / "val_fail",
        op_overrides={
            "status": "native_validation_failed",
            "exit_code": 2,
            "reason": "introduced native DRC clearance violation",
            "phases": [
                {"phase": "pre_snapshot_admission", "status": "ok", "elapsed_ms": 1, "detail": None, "child": None},
                {"phase": "snapshot_stage", "status": "ok", "elapsed_ms": 1, "detail": None, "child": None},
                {"phase": "native_export", "status": "ok", "elapsed_ms": 100, "detail": None, "child": None},
                {"phase": "rust_route", "status": "ok", "elapsed_ms": 500, "detail": None, "child": None},
                {"phase": "native_apply_validate", "status": "failed", "elapsed_ms": 200, "detail": "refill open", "child": None},
                {"phase": "rust_refill_repair", "status": "ok", "elapsed_ms": 90, "detail": None, "child": None},
                {"phase": "native_apply_validate", "status": "failed", "elapsed_ms": 210, "detail": "clearance", "child": None},
                {"phase": "cleanup", "status": "ok", "elapsed_ms": 1, "detail": None, "child": None},
            ],
        },
    )
    op = json.loads((val_dir / "native/operation.json").read_text())
    op["routing"].update(status="complete", expanded_states=12_345, work_used=5_000_000, added_track_count=321, added_via_count=10)
    (val_dir / "native/operation.json").write_text(json.dumps(op))
    (val_dir / "output-grade").mkdir()
    (val_dir / "output-grade/drc.json").write_text('{"kicad_version":"10.0.8","unconnected_items":[],"violations":[]}')

    v_diag = failure_diagnostics(val_dir)
    assert v_diag["termination"]["kind"] == "native_validation_failed"
    assert v_diag["termination"]["failed_phase"] == "native_apply_validate"
    assert v_diag["termination"]["phase_elapsed_ms"] == 210
    assert v_diag["termination"]["refill_repair_attempted"] is True
    assert v_diag["termination"]["tentative_edits_discarded"] is True
    assert v_diag["baseline_connectivity"]["routed_published"] is False
    assert v_diag["baseline_connectivity"]["routed_tracks"] == 0
    assert v_diag["baseline_connectivity"]["routed_vias"] == 0
    assert "output_grade" not in v_diag

    # 2. internal_error 0/0 counters are unavailable sentinels, not observed zero work/expansions.
    panic_dir = _make_case(
        tmp_path / "panic_case",
        op_overrides={"status": "internal_error", "exit_code": 7, "reason": "routing executor panicked; edits discarded"},
    )
    p_op = json.loads((panic_dir / "native/operation.json").read_text())
    p_op["routing"].update(status="internal_error", expanded_states=0, work_used=0)
    (panic_dir / "native/operation.json").write_text(json.dumps(p_op))
    p_diag = failure_diagnostics(panic_dir)
    assert p_diag["observed_limits"]["expanded_states"] is None
    assert p_diag["observed_limits"]["work_used"] is None
    assert p_diag["preflight_block"] is None

    # 3. Complete operation must carry a verified complete routing summary; passing grade is rejected; failing grade is reported.
    comp_dir = _make_case(
        tmp_path / "comp_case",
        op_overrides={
            "status": "complete",
            "exit_code": 0,
            "reason": None,
            "publication": {"destination_path": "/tmp/out.kicad_pcb", "commit_point_reached": True,
                            "published": True, "output_sha256": "d" * 64, "output_bytes": 2048},
        },
    )
    (comp_dir / "output-grade").mkdir()
    (comp_dir / "output-grade/drc.json").write_text(json.dumps({
        "kicad_version": "10.0.8",
        "unconnected_items": [{"type": "unconnected_items", "severity": "error", "items": []}],
        "violations": [
            {"type": "copper_edge_clearance", "severity": "error", "items": []},  # inherited from input
            {"type": "shorting_items", "severity": "error", "items": [{"description": "Track [SIG] on F.Cu"}]},
        ],
    }))
    with pytest.raises(ValueError, match="complete routing summary"):
        failure_diagnostics(comp_dir)

    c_op = json.loads((comp_dir / "native/operation.json").read_text())
    c_op["routing"].update(status="complete", expanded_states=900, work_used=90_000, added_track_count=12, added_via_count=2)
    (comp_dir / "native/operation.json").write_text(json.dumps(c_op))
    c_diag = failure_diagnostics(comp_dir)
    assert c_diag["termination"]["kind"] == "independent_grade_failed"
    assert c_diag["baseline_connectivity"]["routed_published"] is True
    assert c_diag["baseline_connectivity"]["routed_tracks"] == 12
    assert c_diag["baseline_connectivity"]["routed_vias"] == 2
    assert c_diag["output_grade"] == {
        "geometry_ok": None,
        "opens": 1,
        "introduced_errors": 1,
        "introduced_by_type": {"shorting_items": 1},
    }

    (comp_dir / "output-grade/drc.json").write_text(json.dumps({
        "kicad_version": "10.0.8",
        "unconnected_items": [],
        "violations": [{"type": "copper_edge_clearance", "severity": "error", "items": []}],
    }))
    with pytest.raises(ValueError, match="passed independent grading"):
        failure_diagnostics(comp_dir)


def test_minimized_and_historical_layouts_and_symlink_and_digest_guards(tmp_path):
    # 1. Historical baseline / raw layout: embedded request_json only, omitted optional fields, no metrics.json.
    hist_dir = _make_case(tmp_path / "historical", keep_request_file=False, embed_request_json=True)
    h_op = json.loads((hist_dir / "native/operation.json").read_text())
    h_op["routing"].pop("added_via_count")
    (hist_dir / "native/operation.json").write_text(json.dumps(h_op))
    h_diag = failure_diagnostics(hist_dir)
    assert h_diag["observed_limits"]["expanded_states"] == 100_000
    assert h_diag["baseline_connectivity"]["input_drc_opens"] == 1

    # 2. Minimized candidate layout: request_json=None, no input-grade dir, shared baseline input_drc_report via metrics.json.
    min_dir = _make_case(tmp_path / "minimized", keep_request_file=True, embed_request_json=False)
    shared_drc = tmp_path / "shared_baseline_drc.json"
    shared_drc.write_bytes((min_dir / "input-grade/drc.json").read_bytes())
    (min_dir / "input-grade/drc.json").unlink()
    (min_dir / "input-grade").rmdir()
    m_op = json.loads((min_dir / "native/operation.json").read_text())
    (min_dir / "metrics.json").write_text(json.dumps({
        "status": "budget_exhausted",
        "complete": False,
        "passes": False,
        "request_sha256": m_op["request"]["request_sha256"],
        "input_drc_report": str(shared_drc),
        "input_identity": {"files": {"board": {"name": "demo.kicad_pcb", "sha256": m_op["source"]["source_sha256"]}}},
    }))
    m_diag = failure_diagnostics(min_dir)
    assert m_diag == h_diag

    # Shared saved_request_path in minimized operation.json also resolves when digest matches.
    shared_req = tmp_path / "shared_baseline_request.json"
    (min_dir / "native/request.json").rename(shared_req)
    m_op["request"]["saved_request_path"] = str(shared_req)
    (min_dir / "native/operation.json").write_text(json.dumps(m_op))
    assert failure_diagnostics(min_dir) == h_diag

    # Mismatched board sha in metrics.json must not borrow another board's DRC report.
    bad_metrics = json.loads((min_dir / "metrics.json").read_text())
    bad_metrics["input_identity"]["files"]["board"]["sha256"] = "f" * 64
    (min_dir / "metrics.json").write_text(json.dumps(bad_metrics))
    assert failure_diagnostics(min_dir)["baseline_connectivity"]["input_drc_opens"] is None

    # 3. Mismatched routing summary request_sha256 or version is ignored rather than trusted.
    m_op["routing"]["request_sha256"] = "0" * 64
    (min_dir / "native/operation.json").write_text(json.dumps(m_op))
    untrusted = failure_diagnostics(min_dir)
    assert untrusted["observed_limits"]["expanded_states"] is None
    assert untrusted["observed_limits"]["work_used"] is None

    # 4. Tampered request bytes and non-finite JSON fail closed.
    tampered = _make_case(tmp_path / "tampered", embed_request_json=False)
    (tampered / "native/request.json").write_text('{"version": 1}')
    with pytest.raises(ValueError, match="digest"):
        failure_diagnostics(tampered)

    nan_dir = _make_case(tmp_path / "nan_case")
    (nan_dir / "metrics.json").write_text('{"passes": false, "wall_s": NaN}')
    with pytest.raises(ValueError, match="non-finite"):
        failure_diagnostics(nan_dir)

    # 5. Directory and file symlinks are refused.
    real_dir = _make_case(tmp_path / "real_case")
    case_link = tmp_path / "case_symlink"
    case_link.symlink_to(real_dir)
    with pytest.raises(ValueError, match="symlink"):
        failure_diagnostics(case_link)

    sub_case = _make_case(tmp_path / "sub_symlink_case")
    real_in = sub_case / "input-grade"
    moved_in = tmp_path / "moved_input_grade"
    real_in.rename(moved_in)
    real_in.symlink_to(moved_in)
    with pytest.raises(ValueError, match="symlink"):
        failure_diagnostics(sub_case)

    file_sym_case = _make_case(tmp_path / "file_sym_case", embed_request_json=False)
    req_target = tmp_path / "ext_req.json"
    (file_sym_case / "native/request.json").rename(req_target)
    (file_sym_case / "native/request.json").symlink_to(req_target)
    with pytest.raises(ValueError, match="symlink"):
        failure_diagnostics(file_sym_case)

    oversized_case = _make_case(tmp_path / "oversized_case", embed_request_json=False)
    with (oversized_case / "native/request.json").open("ab") as handle:
        handle.truncate(16 * 1024 * 1024 + 1)
    with pytest.raises(ValueError, match="exceeds"):
        failure_diagnostics(oversized_case)


@pytest.mark.parametrize(
    ("status", "exit_code", "reason", "expansions", "work", "expected_kind", "expected_bound", "has_preflight"),
    [
        ("work_exhausted", 5, "total engine work limit exhausted", 52_453, 100_000_000, "work_limit_exhausted", "max_work", False),
        ("budget_exhausted", 4, "pair local snap budget exhausted", 35_000, 12_000_000, "expansion_budget_exhausted", "local_search_budget", False),
        ("admission_exceeded", 6, "input item limit exceeded", 0, 0, "storage_or_depth_limit_exceeded", "max_items", True),
        ("admission_exceeded", 6, "search entry limit exceeded", 8_000, 3_000_000, "storage_or_depth_limit_exceeded", "max_search_entries", False),
        ("journal_exhausted", 6, "undo journal limit exceeded", 9_000, 4_000_000, "storage_or_depth_limit_exceeded", "max_journal_entries", False),
        ("nesting_exhausted", 6, "transaction depth limit exceeded", 500, 200_000, "storage_or_depth_limit_exceeded", "max_depth", False),
        ("operation_timeout", 6, "routing deadline exceeded", 20_000, 50_000_000, "timeout_or_cancelled", "operation_timeout_ms", False),
        ("unroutable", 3, "unresolved displaced net", 14_200, 9_500_000, "search_unroutable", None, False),
    ],
)
def test_limit_and_search_termination_classifications(
    tmp_path, status, exit_code, reason, expansions, work, expected_kind, expected_bound, has_preflight
):
    case_dir = _make_case(
        tmp_path / f"{status}_{expansions}",
        op_overrides={"status": status, "exit_code": exit_code, "reason": reason},
    )
    op = json.loads((case_dir / "native/operation.json").read_text())
    op["routing"].update(status=status, expanded_states=expansions, work_used=work)
    (case_dir / "native/operation.json").write_text(json.dumps(op))
    diag = failure_diagnostics(case_dir)
    assert diag["termination"]["kind"] == expected_kind
    assert diag["observed_limits"]["exhausted_bound"] == expected_bound
    assert (diag["preflight_block"] is not None) is has_preflight
