"""Pair both revisions on both frozen visible panel versions."""
import argparse
import json
import os
from pathlib import Path

from . import discovery, rsi_eval as grade
from .challenge import require


def pair(left, right):
    require([r["case"] for r in left["rows"]] == [r["case"] for r in right["rows"]],
            "manifest differs within panel")
    rows = []
    for a, b in zip(left["rows"], right["rows"], strict=True):
        errors = {"before": a["exclusions"], "after": b["exclusions"]}
        row = dict(name=a["case"]["name"], exclusions=errors, deltas=None)
        if not any(errors.values()):
            before, after = a["attempts"][0], b["attempts"][0]
            require(before["identity"] == after["identity"] and before["request_sha256"]
                    and before["request_sha256"] == after["request_sha256"], "different native request")
            row.update(status=[before["status"], after["status"]],
                       deltas={key: after[key] - before[key] for key in ("work", "expansions", "wall_s")})
            if before["audit"]["checkpoint"] == after["audit"]["checkpoint"]:
                row["deltas"].update({key: after["audit"][key] - before["audit"][key]
                                      for key in ("opens", "introduced_errors", "track_length_mm", "vias")})
        rows.append(row)
    return rows


def bridge(old_before, old_after, new_before, new_after):
    before, after = old_before["tools"], old_after["tools"]
    require(before == new_before["tools"] and after == new_after["tools"], "tool drift across panels")
    require(before["revision"] != after["revision"], "need distinct comparator and finalist")
    require(old_before["rows"] and new_before["rows"], "panels cannot be empty")
    for key in before["sha256"].keys() | after["sha256"].keys():
        if key not in ("engine", "observer"):
            require(before["sha256"].get(key) == after["sha256"].get(key), "changed grading tools")
    return dict(before=before, after=after, old=pair(old_before, old_after), new=pair(new_before, new_after))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reports", nargs=4, type=Path, metavar="PANEL_JSON",
                        help="Old comparator, old finalist, new comparator, new finalist")
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    out = args.output.resolve()
    require(not out.is_relative_to(discovery.TREE), "output must stay outside the checkout")
    report = bridge(*(grade._json(p) for p in args.reports))
    with out.open("x") as stream:
        json.dump(report, stream, indent=2, allow_nan=False)


if __name__ == "__main__":
    os.umask(0o077)
    main()
