"""Distill independent failure evidence from native KiCad routing case artifacts."""

from __future__ import annotations

from collections import Counter, defaultdict
import errno
import hashlib
import json
import math
import os
from pathlib import Path
import re
import stat

OP_SCHEMA = "kicad-route/native-operation/1"
INPUT_VERSION = 1
RESULT_VERSION = 3
MAX_DOCUMENT_BYTES = 16 * 1024 * 1024
MAX_OPERATION_BYTES = 36 * 1024 * 1024

_UUID_RE = re.compile(
    r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b"
)
_HOST_PATH_RE = re.compile(
    r"(?<!\w)/(?:(?:home|tmp|var|srv|opt|usr|etc|mnt|proc|sys|dev|run|root|boards|work|cache|build)\b[^\s,;)\"']*"
    r"|[^\s,;)\"']*(?:\.kicad_(?:pcb|pro|dru|prl|mod)|\.pretty\b|\.json\b|\.log\b|\bfp-lib-table\b)[^\s,;)\"']*)"
)
_DRC_NET_RE = re.compile(r"\[(.*)\]\s+(?:of|on)\s+")
_ENCLOSED_PAD_RE = re.compile(
    r"^isolated surface pad ([0-9a-f-]{36}) \(([^)]*), net (\d+)\) "
    r"is enclosed by foreign copper polygon ([0-9a-f-]{36}) on (\S+)\Z"
)


def _read_bounded_bytes(path: Path, max_bytes: int = MAX_DOCUMENT_BYTES) -> bytes:
    if path.is_symlink() or path.parent.is_symlink():
        raise ValueError(f"symlink artifact path is not allowed: {path}")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    try:
        fd = os.open(path, flags)
    except OSError as exc:
        if exc.errno == errno.ELOOP:
            raise ValueError(f"symlink artifact path is not allowed: {path}") from exc
        raise
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise ValueError(f"artifact must be a regular file: {path}")
        chunks = []
        total = 0
        while total <= max_bytes:
            chunk = os.read(fd, min(65536, max_bytes + 1 - total))
            if not chunk:
                break
            chunks.append(chunk)
            total += len(chunk)
    finally:
        os.close(fd)
    if total > max_bytes:
        raise ValueError(f"artifact exceeds {max_bytes} bytes: {path}")
    return b"".join(chunks)


def _no_nonfinite(constant: str):
    raise ValueError(f"non-finite JSON constant {constant!r} is not allowed")


def _parse_json_object(raw: bytes, label: str) -> dict:
    data = json.loads(raw.decode("utf-8"), parse_constant=_no_nonfinite)
    if not isinstance(data, dict):
        raise ValueError(f"expected a JSON object in {label}")
    return data


def _sanitize_reason(reason: str | None) -> str | None:
    if not isinstance(reason, str):
        return None
    cleaned = " ".join(reason.split())
    if not cleaned:
        return None
    cleaned = _HOST_PATH_RE.sub("<path>", cleaned)
    cleaned = _UUID_RE.sub("<uuid>", cleaned)
    return cleaned if len(cleaned) <= 240 else cleaned[:237] + "..."


def _pad_primitives(pad: dict) -> int:
    shape = pad.get("shape")
    if isinstance(shape, dict) and shape.get("kind") == "union":
        parts = shape.get("shapes")
        if isinstance(parts, list) and parts:
            return len(parts)
    return 1


def _item_count(req: dict) -> int:
    pad_parts = sum(_pad_primitives(p) for p in req.get("pads", []))
    return (
        len(req.get("nets", []))
        + pad_parts
        + len(req.get("tracks", []))
        + len(req.get("vias", []))
        + len(req.get("rule_areas", []))
        + len(req.get("zones", []))
        + len(req.get("holes", []))
        + len(req.get("graphics", []))
        + len(req.get("mask_apertures", []))
    )


def _min_component_pad_pitch_nm(pads: list[dict]) -> int | None:
    by_fp: dict[str, list[list[int]]] = defaultdict(list)
    for pad in pads:
        ref = pad.get("footprint_ref")
        at = pad.get("at")
        if isinstance(ref, str) and ref and isinstance(at, list) and len(at) == 2:
            by_fp[ref].append(at)
    best_sq: int | None = None
    for pts in by_fp.values():
        if len(pts) < 2:
            continue
        ordered = sorted(pts, key=lambda p: (p[0], p[1]))
        for i, (ax, ay) in enumerate(ordered):
            for j in range(i + 1, len(ordered)):
                bx, by = ordered[j]
                dx = bx - ax
                if best_sq is not None and dx * dx >= best_sq:
                    break
                dy = by - ay
                d2 = dx * dx + dy * dy
                if d2 > 0 and (best_sq is None or d2 < best_sq):
                    best_sq = d2
    return round(math.sqrt(best_sq)) if best_sq is not None else None


def _physical_context(req: dict) -> dict:
    layers = req.get("layers") or [req["layer"]]
    bounds = req["bounds"]
    span_mm = [
        round((bounds["max"][0] - bounds["min"][0]) / 1_000_000, 2),
        round((bounds["max"][1] - bounds["min"][1]) / 1_000_000, 2),
    ]
    rules = req.get("rules") or {}
    bds = req.get("board_design_settings") or {}
    opts = req.get("routing_options") or {}
    explicit = type(rules.get("width_nm")) is int and rules["width_nm"] > 0 and rules.get("grid_nm", 0) > 0
    default_width = rules["width_nm"] if explicit else (bds.get("default_track_width_nm") or bds.get("min_track_width_nm") or 200_000)
    min_width = max(bds.get("min_track_width_nm", 0), rules["width_nm"] if explicit else 0) or default_width
    default_clr = rules["clearance_nm"] if explicit else bds.get("default_clearance_nm", 0)
    min_clr = max(bds.get("min_clearance_nm", 0), rules["clearance_nm"] if explicit else 0)
    grid_nm = opts.get("grid_step_nm") or (rules["grid_nm"] if explicit else min(500_000, max(100_000, default_width)))
    pads = req.get("pads", [])
    rule_areas = req.get("rule_areas", [])
    return {
        "copper_layers": len(layers),
        "span_mm": span_mm,
        "grid_nm": grid_nm,
        "default_track_width_nm": default_width,
        "min_track_width_nm": min_width,
        "default_clearance_nm": default_clr,
        "min_clearance_nm": min_clr,
        "default_via_diameter_nm": bds.get("default_via_diameter_nm"),
        "default_via_drill_nm": bds.get("default_via_drill_nm"),
        "edge_clearance_nm": max(rules.get("edge_clearance_nm", 0), bds.get("min_edge_clearance_nm", 0)),
        "hole_clearance_nm": max(rules.get("hole_clearance_nm", 0), bds.get("min_hole_clearance_nm", 0)),
        "hole_to_hole_nm": bds.get("min_hole_to_hole_nm", 0),
        "solder_mask_min_width_nm": max(rules.get("solder_mask_min_width_nm", 0), bds.get("solder_mask_min_width_nm", 0)),
        "pad_mask_overrides": len(bds.get("pad_mask_expansion_nm") or {}),
        "netclasses": len(bds.get("netclasses") or []),
        "has_custom_rules": bool(req.get("custom_rules")),
        "components": len(req.get("components", [])),
        "non_orthogonal_pads": sum(1 for p in pads if p.get("orientation_mdeg", 0) % 90_000 != 0),
        "compound_pads": sum(1 for p in pads if (p.get("shape") or {}).get("kind") in {"union", "convex_polygon"}),
        "min_pad_pitch_nm": _min_component_pad_pitch_nm(pads),
        "holes": len(req.get("holes", [])),
        "graphics": len(req.get("graphics", [])),
        "mask_apertures": len(req.get("mask_apertures", [])),
        "rule_areas": len(rule_areas),
        "track_keepouts": sum(1 for r in rule_areas if r.get("no_tracks")),
        "via_keepouts": sum(1 for r in rule_areas if r.get("no_vias")),
    }


def _load_request(case_path: Path, op: dict) -> dict | None:
    req_meta = op.get("request")
    if not isinstance(req_meta, dict):
        raise ValueError("operation.json request section must be an object")
    req_sha = req_meta.get("request_sha256")
    if req_sha is not None and not isinstance(req_sha, str):
        raise ValueError("operation.json request_sha256 must be a string or null")

    req_file = case_path / "native" / "request.json"
    saved_raw = req_meta.get("saved_request_path")
    saved_file = Path(saved_raw) if isinstance(saved_raw, str) and Path(saved_raw).is_absolute() else None
    embedded = req_meta.get("request_json")
    raw: bytes | None = None
    if os.path.lexists(req_file):
        if req_file.is_symlink():
            raise ValueError(f"symlink artifact path is not allowed: {req_file}")
        if req_sha is None:
            return None
        raw = _read_bounded_bytes(req_file, MAX_DOCUMENT_BYTES)
        if hashlib.sha256(raw).hexdigest() != req_sha:
            raise ValueError("native/request.json digest does not match operation request_sha256")
        if isinstance(embedded, str) and hashlib.sha256(embedded.encode("utf-8")).hexdigest() != req_sha:
            raise ValueError("embedded request_json digest does not match operation request_sha256")
    elif saved_file is not None and os.path.lexists(saved_file):
        if saved_file.is_symlink():
            raise ValueError(f"symlink artifact path is not allowed: {saved_file}")
        if req_sha is None:
            return None
        raw = _read_bounded_bytes(saved_file, MAX_DOCUMENT_BYTES)
        if hashlib.sha256(raw).hexdigest() != req_sha:
            raise ValueError("saved_request_path digest does not match operation request_sha256")
    elif isinstance(embedded, str):
        if req_sha is None:
            return None
        raw = embedded.encode("utf-8")
        if len(raw) > MAX_DOCUMENT_BYTES:
            raise ValueError(f"embedded request_json exceeds {MAX_DOCUMENT_BYTES} bytes")
        if hashlib.sha256(raw).hexdigest() != req_sha:
            raise ValueError("embedded request_json digest does not match operation request_sha256")
    elif req_sha is not None:
        raise ValueError("operation declared request_sha256 without native/request.json or request_json")
    else:
        return None

    req = _parse_json_object(raw, "request.json")
    if req.get("version") != INPUT_VERSION:
        raise ValueError(f"unsupported request version: {req.get('version')!r}")
    src_sha = (op.get("source") or {}).get("source_sha256")
    if isinstance(src_sha, str) and req.get("source_id") != src_sha:
        raise ValueError("request source_id does not match operation source_sha256")
    return req


def _validate_drc(drc: dict, label: str) -> dict:
    if (
        not isinstance(drc.get("kicad_version"), str)
        or not drc["kicad_version"]
        or not isinstance(drc.get("unconnected_items"), list)
        or not isinstance(drc.get("violations"), list)
    ):
        raise ValueError(f"incomplete KiCad DRC report in {label}")
    if any(isinstance(row, dict) and row.get("type") == "rule_compile_error" for row in drc["violations"]):
        raise ValueError(f"KiCad DRC report contains rule_compile_error in {label}")
    return drc


def _load_input_drc(case_path: Path, op: dict, metrics: dict | None) -> dict | None:
    local = case_path / "input-grade" / "drc.json"
    if os.path.lexists(local):
        return _validate_drc(_parse_json_object(_read_bounded_bytes(local, MAX_DOCUMENT_BYTES), str(local)), "input-grade/drc.json")
    if metrics is not None:
        src_sha = (op.get("source") or {}).get("source_sha256")
        board_sha = (((metrics.get("input_identity") or {}).get("files") or {}).get("board") or {}).get("sha256")
        req_sha = (op.get("request") or {}).get("request_sha256")
        m_req = metrics.get("request_sha256")
        report_raw = metrics.get("input_drc_report")
        if (
            isinstance(report_raw, str)
            and Path(report_raw).is_absolute()
            and src_sha is not None
            and board_sha == src_sha
            and (req_sha is None or m_req is None or m_req == req_sha)
        ):
            report_path = Path(report_raw)
            if os.path.lexists(report_path):
                return _validate_drc(
                    _parse_json_object(_read_bounded_bytes(report_path, MAX_DOCUMENT_BYTES), str(report_path)),
                    "input_drc_report",
                )
    return None


def _drc_error_findings(drc: dict) -> list[tuple[str, tuple[str, ...]]]:
    return sorted(
        (row["type"], tuple(sorted(item.get("description", "") for item in row.get("items", []))))
        for row in drc["violations"]
        if isinstance(row, dict) and row.get("severity") == "error" and isinstance(row.get("type"), str)
    )


def _baseline_connectivity(req: dict | None, in_drc: dict | None, *, published: bool, routing: dict | None) -> dict:
    id_to_net: dict[str, int] = {}
    zone_ids: set[str] = set()
    if req is not None:
        active_layers = set(req.get("layers") or [req["layer"]])
        default_layer = req["layer"]
        for key in ("pads", "tracks", "vias", "zones", "graphics"):
            for item in req.get(key, []):
                if isinstance(item.get("id"), str) and type(item.get("net")) is int:
                    id_to_net[item["id"]] = item["net"]
                    if key == "zones":
                        zone_ids.add(item["id"])
        nonzero_net_ids = {n["id"] for n in req.get("nets", []) if n.get("id", 0) != 0}
        pads = req.get("pads", [])
        pads_by_net = Counter(p["net"] for p in pads if p.get("net", 0) != 0)
        signal_pads = sum(pads_by_net.values())
        surface_pads = 0
        for p in pads:
            if p.get("net", 0) == 0:
                continue
            p_layers = [l for l in (p.get("layers") or [default_layer]) if l in active_layers]
            if p.get("drill") is None and len(set(p_layers)) == 1:
                surface_pads += 1
        plated_pads = signal_pads - surface_pads
        unnetted_pads = len(pads) - signal_pads
        multi_pad_nets = sum(1 for c in pads_by_net.values() if c >= 2)
        single_pad_nets = sum(1 for c in pads_by_net.values() if c == 1)
        max_net_pads = max(pads_by_net.values(), default=0)
        pad_joins_total = sum(c - 1 for c in pads_by_net.values() if c >= 2)
        input_tracks = len(req.get("tracks", []))
        input_vias = len(req.get("vias", []))
        input_zones = len(req.get("zones", []))
        input_zone_nets = len({z["net"] for z in req.get("zones", []) if z.get("net", 0) != 0})
        jumper_groups = sum(len(c.get("jumper_pad_groups") or []) for c in req.get("components", []))
        signal_nets = len(nonzero_net_ids)
    else:
        signal_nets = multi_pad_nets = single_pad_nets = max_net_pads = None
        signal_pads = surface_pads = plated_pads = unnetted_pads = pad_joins_total = None
        input_tracks = input_vias = input_zones = input_zone_nets = jumper_groups = None

    if in_drc is not None:
        unc = in_drc["unconnected_items"]
        open_nets: set[str | int] = set()
        zone_opens = 0
        for row in unc:
            items = row.get("items", []) if isinstance(row, dict) else []
            if any(
                (it.get("uuid") in zone_ids) or str(it.get("description", "")).startswith("Zone [")
                for it in items if isinstance(it, dict)
            ):
                zone_opens += 1
            for it in items:
                if not isinstance(it, dict):
                    continue
                uid = it.get("uuid")
                if uid in id_to_net and id_to_net[uid] != 0:
                    open_nets.add(id_to_net[uid])
                else:
                    match = _DRC_NET_RE.search(str(it.get("description", "")))
                    if match and match.group(1) and match.group(1) != "<no net>":
                        open_nets.add(match.group(1))
        err_by_type = Counter(
            row["type"]
            for row in in_drc["violations"]
            if isinstance(row, dict) and row.get("severity") == "error" and isinstance(row.get("type"), str)
        )
        input_drc_opens = len(unc)
        input_drc_open_nets = len(open_nets)
        input_drc_zone_opens = zone_opens
        input_drc_errors = sum(err_by_type.values())
        input_drc_errors_by_type = dict(sorted(err_by_type.items()))
    else:
        input_drc_opens = input_drc_open_nets = input_drc_zone_opens = input_drc_errors = None
        input_drc_errors_by_type = None

    routed_tracks = (_nonneg_int(routing.get("added_track_count")) or 0) if (published and routing is not None) else 0
    routed_vias = (_nonneg_int(routing.get("added_via_count")) or 0) if (published and routing is not None) else 0
    result = {
        "signal_nets": signal_nets,
        "multi_pad_nets": multi_pad_nets,
        "single_pad_nets": single_pad_nets,
        "max_net_pads": max_net_pads,
        "signal_pads": signal_pads,
        "surface_pads": surface_pads,
        "plated_pads": plated_pads,
        "unnetted_pads": unnetted_pads,
        "pad_joins_total": pad_joins_total,
        "input_tracks": input_tracks,
        "input_vias": input_vias,
        "input_zones": input_zones,
        "input_zone_nets": input_zone_nets,
        "jumper_groups": jumper_groups,
        "input_drc_opens": input_drc_opens,
        "input_drc_open_nets": input_drc_open_nets,
        "input_drc_zone_opens": input_drc_zone_opens,
        "input_drc_errors": input_drc_errors,
        "input_drc_errors_by_type": input_drc_errors_by_type,
        "routed_published": published,
        "routed_tracks": routed_tracks,
        "routed_vias": routed_vias,
    }
    if req is not None:
        filters = (req.get("routing_options") or {}).get("net_filters") or []
        if filters:
            result["net_filter_count"] = len(filters)
    return result


def _nonneg_int(value) -> int | None:
    return value if type(value) is int and value >= 0 else None


def _verified_routing(op: dict) -> tuple[dict | None, bool]:
    raw = op.get("routing")
    if not isinstance(raw, dict):
        return None, False
    req_sha = (op.get("request") or {}).get("request_sha256")
    if raw.get("result_version") != RESULT_VERSION or req_sha is None or raw.get("request_sha256") != req_sha:
        return None, False
    added_tracks = _nonneg_int(raw.get("added_track_count")) or 0
    added_vias = _nonneg_int(raw.get("added_via_count")) or 0
    tentative = (added_tracks > 0 or added_vias > 0)
    if op.get("status") == "internal_error" or raw.get("status") == "internal_error":
        return None, tentative
    return raw, tentative


def _failed_phase_info(phases: list[dict], status: str) -> tuple[str, int | None, bool]:
    if status == "complete":
        return "independent_output_grade", None, any(p.get("phase") == "rust_refill_repair" for p in phases)
    refill_attempted = any(p.get("phase") == "rust_refill_repair" for p in phases)
    non_cleanup_failed = [p for p in phases if p.get("status") == "failed" and p.get("phase") != "cleanup"]
    if non_cleanup_failed:
        chosen = non_cleanup_failed[-1]
        return str(chosen["phase"]), chosen.get("elapsed_ms"), refill_attempted
    cleanup_failed = [p for p in phases if p.get("status") == "failed"]
    if cleanup_failed:
        chosen = cleanup_failed[-1]
        return str(chosen["phase"]), chosen.get("elapsed_ms"), refill_attempted
    return "cli_admission", None, refill_attempted


def _termination_kind(status: str, expanded_states: int | None) -> str:
    if status == "complete":
        return "independent_grade_failed"
    if status == "unroutable":
        if expanded_states == 0:
            return "preflight_unroutable"
        if expanded_states is not None and expanded_states > 0:
            return "search_unroutable"
        return "unroutable"
    if status == "budget_exhausted":
        return "expansion_budget_exhausted"
    if status == "work_exhausted":
        return "work_limit_exhausted"
    if status in {"admission_exceeded", "journal_exhausted", "nesting_exhausted"}:
        return "storage_or_depth_limit_exceeded"
    if status in {"operation_timeout", "cancelled"}:
        return "timeout_or_cancelled"
    if status in {"invalid", "unsupported", "usage_refused"}:
        return "input_or_feature_rejected"
    if status == "native_validation_failed":
        return "native_validation_failed"
    return "infrastructure_error"


def _exhausted_bound(status: str, raw_reason: str | None, expanded_states: int | None, max_expansions: int | None) -> str | None:
    if status == "budget_exhausted":
        if expanded_states is not None and max_expansions is not None and expanded_states < max_expansions:
            return "local_search_budget"
        return "max_expansions"
    if status == "work_exhausted":
        return "max_work"
    if status == "admission_exceeded":
        return "max_items" if "item limit" in (raw_reason or "").lower() else "max_search_entries"
    if status == "journal_exhausted":
        return "max_journal_entries"
    if status == "nesting_exhausted":
        return "max_depth"
    if status == "operation_timeout":
        return "operation_timeout_ms"
    return None


def _preflight_block(
    status: str,
    failed_phase: str,
    raw_reason: str | None,
    sanitized_reason: str | None,
    expanded_states: int | None,
    req: dict | None,
    in_drc: dict | None,
) -> dict | None:
    pre_route_stages = {
        "cli_admission": "cli_admission",
        "pre_snapshot_admission": "admission",
        "snapshot_stage": "staging",
        "native_export": "export",
    }
    if failed_phase in pre_route_stages:
        if status == "unsupported":
            kind = "unsupported_feature"
        elif status in {"invalid", "usage_refused"}:
            kind = "invalid_input"
        elif status in {"operation_timeout", "cancelled"}:
            kind = "timeout_or_cancelled"
        elif failed_phase == "native_export":
            kind = "export_failed"
        else:
            kind = "admission_failed"
        return {"stage": pre_route_stages[failed_phase], "kind": kind, "reason": sanitized_reason}

    if failed_phase != "rust_route":
        return None
    if status == "unsupported":
        return {"stage": "engine_preflight", "kind": "unsupported_feature", "reason": sanitized_reason}
    if status == "invalid":
        return {"stage": "engine_preflight", "kind": "invalid_input", "reason": sanitized_reason}
    if status == "admission_exceeded" and expanded_states == 0 and "item limit" in (raw_reason or "").lower():
        return {"stage": "engine_preflight", "kind": "input_item_limit", "reason": sanitized_reason}
    if status == "unroutable" and expanded_states == 0:
        match = _ENCLOSED_PAD_RE.match(raw_reason or "")
        if match:
            pad_id, _, net_raw, gfx_id, _ = match.groups()
            net_id = int(net_raw)
            block: dict = {"stage": "engine_preflight", "kind": "enclosed_surface_pad", "reason": sanitized_reason}
            if req is not None:
                active_layers = set(req.get("layers") or [req["layer"]])
                default_layer = req["layer"]
                pad = next((p for p in req.get("pads", []) if p.get("id") == pad_id), None)
                gfx = next((g for g in req.get("graphics", []) if g.get("id") == gfx_id), None)
                block["net_pad_count"] = sum(1 for p in req.get("pads", []) if p.get("net") == net_id)
                if pad is not None:
                    p_layers = [l for l in (pad.get("layers") or [default_layer]) if l in active_layers]
                    block["pad_is_surface_only"] = pad.get("drill") is None and len(set(p_layers)) == 1
                if gfx is not None:
                    block["foreign_polygon_unnetted"] = gfx.get("net") == 0
            if in_drc is not None:
                conflicts = 0
                for row in in_drc["violations"]:
                    if not isinstance(row, dict) or row.get("severity") != "error":
                        continue
                    uuids = {it.get("uuid") for it in row.get("items", []) if isinstance(it, dict)}
                    if pad_id in uuids and gfx_id in uuids:
                        conflicts += 1
                block["input_drc_conflicts_with_blocker"] = conflicts
            return block
        return {"stage": "engine_preflight", "kind": "preflight_unroutable", "reason": sanitized_reason}
    return None


def _output_grade(case_path: Path, in_drc: dict | None, metrics: dict | None) -> dict:
    out_drc_path = case_path / "output-grade" / "drc.json"
    in_geom_path = case_path / "input-grade" / "geometry.json"
    out_geom_path = case_path / "output-grade" / "geometry.json"
    geometry_ok: bool | None = None
    if os.path.lexists(in_geom_path) and os.path.lexists(out_geom_path):
        in_geom = _parse_json_object(_read_bounded_bytes(in_geom_path, MAX_DOCUMENT_BYTES), "input-grade/geometry.json")
        out_geom = _parse_json_object(_read_bounded_bytes(out_geom_path, MAX_DOCUMENT_BYTES), "output-grade/geometry.json")
        geometry_ok = in_geom == out_geom
    elif metrics is not None and isinstance(metrics.get("geometry_ok"), bool):
        geometry_ok = metrics["geometry_ok"]

    if os.path.lexists(out_drc_path) and in_drc is not None:
        out_drc = _validate_drc(
            _parse_json_object(_read_bounded_bytes(out_drc_path, MAX_DOCUMENT_BYTES), str(out_drc_path)),
            "output-grade/drc.json",
        )
        new_findings = Counter(_drc_error_findings(out_drc)) - Counter(_drc_error_findings(in_drc))
        introduced = Counter()
        for (kind, _), count in new_findings.items():
            introduced[kind] += count
        opens = len(out_drc["unconnected_items"])
        introduced_by_type = dict(sorted(introduced.items()))
        introduced_errors = sum(introduced.values())
    elif metrics is not None and type(metrics.get("opens")) is int and isinstance(metrics.get("introduced_by_type"), dict):
        opens = metrics["opens"]
        introduced_by_type = dict(sorted(metrics["introduced_by_type"].items()))
        introduced_errors = sum(introduced_by_type.values())
    else:
        raise ValueError(f"{case_path}: complete operation requires output-grade/drc.json or graded metrics.json")

    if geometry_ok is not False and opens == 0 and introduced_errors == 0 and (metrics is None or metrics.get("passes") is not False):
        raise ValueError(f"{case_path}: operation completed and passed independent grading")
    return {
        "geometry_ok": geometry_ok,
        "opens": opens,
        "introduced_errors": introduced_errors,
        "introduced_by_type": introduced_by_type,
    }


def failure_diagnostics(case_dir: str | os.PathLike) -> dict:
    """Distill compact independent failure evidence from native case artifacts."""
    case_path = Path(case_dir)
    if case_path.is_symlink():
        raise ValueError(f"case directory must not be a symlink: {case_path}")
    if not case_path.is_dir():
        raise ValueError(f"case directory does not exist: {case_path}")
    for sub in ("native", "input-grade", "output-grade"):
        sub_path = case_path / sub
        if sub_path.is_symlink():
            raise ValueError(f"case subdirectory must not be a symlink: {sub_path}")
    op_path = case_path / "native" / "operation.json"
    op = _parse_json_object(_read_bounded_bytes(op_path, MAX_OPERATION_BYTES), str(op_path))
    if op.get("schema") != OP_SCHEMA or op.get("version") != 1 or not isinstance(op.get("status"), str):
        raise ValueError(f"unexpected native operation schema or status in {op_path}")

    status = op["status"]
    published = (op.get("publication") or {}).get("published")
    if not isinstance(published, bool) or (status != "complete" and published) or (status == "complete" and not published):
        raise ValueError(f"inconsistent publication state in {op_path}")

    metrics_path = case_path / "metrics.json"
    metrics = _parse_json_object(_read_bounded_bytes(metrics_path, MAX_DOCUMENT_BYTES), str(metrics_path)) if os.path.lexists(metrics_path) else None
    req = _load_request(case_path, op)
    in_drc = _load_input_drc(case_path, op, metrics)
    routing, tentative = _verified_routing(op)
    if status == "complete" and (routing is None or routing.get("status") != "complete"):
        raise ValueError(f"{op_path}: complete operation has no complete routing summary")
    out_grade = _output_grade(case_path, in_drc, metrics) if status == "complete" else None

    phases = op.get("phases") if isinstance(op.get("phases"), list) else []
    failed_phase, phase_elapsed_ms, refill_attempted = _failed_phase_info(phases, status)
    raw_reason = op.get("reason")
    if raw_reason is None and failed_phase != "independent_output_grade":
        matched_phase = next((p for p in reversed(phases) if p.get("phase") == failed_phase and p.get("status") == "failed"), None)
        if matched_phase is not None:
            raw_reason = matched_phase.get("detail")
    if out_grade is not None and raw_reason is None:
        raw_reason = (
            f"independent output grade failed: opens={out_grade['opens']}, "
            f"introduced_errors={out_grade['introduced_errors']}, geometry_ok={out_grade['geometry_ok']}"
        )
    sanitized_reason = _sanitize_reason(raw_reason)

    expanded_states = _nonneg_int(routing.get("expanded_states")) if routing is not None else None
    work_used = _nonneg_int(routing.get("work_used")) if routing is not None else None
    budgets = op.get("budgets") if isinstance(op.get("budgets"), dict) else {}
    work_limits = budgets.get("work_limits") if isinstance(budgets.get("work_limits"), dict) else ((req or {}).get("limits") or {})
    max_expansions = budgets.get("max_expansions") if type(budgets.get("max_expansions")) is int else (req or {}).get("max_expansions")
    max_work = work_limits.get("max_work")

    termination = {
        "status": status,
        "exit_code": op.get("exit_code"),
        "kind": _termination_kind(status, expanded_states),
        "failed_phase": failed_phase,
        "phase_elapsed_ms": phase_elapsed_ms,
        "wall_elapsed_ms": budgets.get("wall_elapsed_ms"),
        "published": published,
        "reason": sanitized_reason,
    }
    if refill_attempted:
        termination["refill_repair_attempted"] = True
    if not published and tentative:
        termination["tentative_edits_discarded"] = True

    result = {
        "termination": termination,
        "observed_limits": {
            "exhausted_bound": _exhausted_bound(status, raw_reason, expanded_states, max_expansions),
            "expanded_states": expanded_states,
            "max_expansions": max_expansions,
            "work_used": work_used,
            "max_work": max_work,
            "work_per_expansion": round(work_used / expanded_states, 1) if (work_used is not None and expanded_states and expanded_states > 0) else None,
            "input_items": _item_count(req) if req is not None else None,
            "max_items": work_limits.get("max_items"),
            "max_search_entries": work_limits.get("max_search_entries"),
            "max_journal_entries": work_limits.get("max_journal_entries"),
            "max_depth": work_limits.get("max_depth"),
            "operation_timeout_ms": budgets.get("operation_timeout_ms"),
        },
        "preflight_block": _preflight_block(status, failed_phase, raw_reason, sanitized_reason, expanded_states, req, in_drc),
        "physical_context": _physical_context(req) if req is not None else None,
        "baseline_connectivity": _baseline_connectivity(req, in_drc, published=published, routing=routing),
    }
    if out_grade is not None:
        result["output_grade"] = out_grade
    return result
