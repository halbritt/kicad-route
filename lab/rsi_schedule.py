"""Pure scheduling and bounded read-only observations of visible campaign data."""
from collections import Counter
import hashlib
import json
import re

if __package__:
    from . import rsi_contact
else:
    import rsi_contact

SLOTS = ("frontier", "family", "frontier", "quality", "frontier", "family", "frontier", "retry")
REQUESTS = ("contact", "joins", "blockers", "work")


def target_plan(development, served, parent, families=()):
    """Balance within each parent. A quota error never enters the served ledger."""
    if not development or set(families) - development.keys():
        raise ValueError("need a visible development pool and visible challenge cases")
    prior = [r["slot"] for r in served if r["parent"] == parent and r.get("slot")]
    slot = SLOTS[len(prior) % len(SLOTS)]
    failing = {n for n, d in development.items() if d.get("passes") is False}
    pools = {"frontier": failing - set(families), "family": set(families),
             "quality": {n for n, d in development.items() if d.get("passes") is True},
             "retry": {n for n in failing if development[n].get("observation")
                       or development[n].get("repair_attempt") or development[n].get("search_profile", {}).get("exhausted_join")}}
    pool = pools[slot] or failing or set(development)
    def mechanism(name):
        return development[name].get("status", "unknown")
    counts = Counter((s["mechanism"], s["target"]) for s in prior)
    modes = Counter(s["mechanism"] for s in prior)
    name = min(pool, key=lambda n: (modes[mechanism(n)], counts[mechanism(n), n], n))
    return {"ordinal": len(prior), "kind": slot, "fallback": not pools[slot],
            "target": name, "mechanism": mechanism(name)}


def request(text):
    match = re.fullmatch(r"\[observe:(contact|joins|blockers|work)\]", text)
    return match[1] if match else None


def contact(path, metric):
    """Use only the controller-selected file, verified against the measured request."""
    try:
        if path.is_symlink() or path.stat().st_size > 16 * 1024**2:
            return {"unavailable": "unsupported request file"}
        raw = path.read_bytes()
        if hashlib.sha256(raw).hexdigest() != metric["request_sha256"]:
            return {"unavailable": "request digest mismatch"}
        match = rsi_contact.refusal(metric)
        if not match:
            return {"unavailable": "no enclosed-pad refusal"}
        request = json.loads(raw)
        pad, = [p for p in request["pads"] if p["id"] == match[1]]
        polygon, = [g for g in request["graphics"] if g["id"] == match[2]]
        if len(polygon["shape"]["outer"]) > 256:
            return {"unavailable": "polygon exceeds observation budget"}
        result = rsi_contact.certificate(pad, polygon, max_cells=4096)
        return {"enclosure_proved": result["proved"], "cells": result.get("cells", 0)}
    except (OSError, ValueError, KeyError, IndexError, TypeError, RecursionError):
        return {"unavailable": "missing or unsupported contact geometry"}


def observe(kind, visible, *, request_path=None, metric=None):
    """No command, board path or expression from a proposal is interpreted."""
    if kind not in REQUESTS:
        raise ValueError("unsupported observation")
    if kind == "contact":
        if request_path is not None and metric is not None:
            return contact(request_path, metric)
        block = visible.get("failure_diagnostics", {}).get("preflight_block") or {}
        if block.get("kind") == "enclosed_surface_pad":
            return {k: block[k] for k in ("kind", "net_pad_count", "pad_is_surface_only",
                                         "foreign_polygon_unnetted", "input_drc_conflicts_with_blocker") if k in block}
        return {"unavailable": "no enclosed-pad input witness"}
    if not visible.get("frontier"):
        return {"unavailable": "no verified frontier"}
    profile = visible.get("search_profile", {})
    trace = profile.get("solve_trace", {})
    if "unavailable" in profile or not trace:
        return {"unavailable": "no matched trace or replay timed out"}
    if any(trace.get("totals", {}).get(k) != visible.get(k) or type(visible.get(k)) is not int
           for k in ("work", "expansions")):
        return {"unavailable": "stale trace"}
    if kind == "work":
        return {"exclusive_by_stage": trace["exclusive_by_stage"], "native_phases_ms": profile.get("native_phases_ms", {})}
    leaders = trace["top_recorded_joins_by_work"][:3]
    if kind == "joins":
        return {"repeated_nets_in_top_three": sorted(n for n, count in Counter(
            j["net_id"] for j in leaders).items() if count > 1), "omitted_events": trace["omitted"]}
    return {"observed_probes_only": [{k: j[k] for k in ("net_id", "fixed_probes", "generated_probes")}
                                     for j in leaders], "omitted_events": trace["omitted"]}


def failure_category(path):
    """Never forward compiler, test, path or process output."""
    if not path.is_file():
        return None
    with path.open("rb") as log:
        data = log.read(512 * 1024)
    codes = sorted(set(re.findall(rb"(?m)^error\[(E[0-9]{4})\]", data)))[:4]
    if codes:
        return "Rust compiler " + ", ".join(c.decode("ascii") for c in codes)
    if b"test result: FAILED." in data:
        return "Rust test assertion failed"
    return None
