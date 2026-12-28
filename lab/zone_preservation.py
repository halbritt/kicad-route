"""Compare copper zone definitions and rule areas independently of campaign scores."""

import argparse
from collections import Counter
import json
from pathlib import Path
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from kicad_route import common
from kicad_route.cli import zone_definitions
from kicad_route.kicad.facts import main as extract


def _snapshot(path, output):
    extract(path, output)
    facts = json.loads(output.read_text())
    if (facts["rule_areas_status"] != common.PASS
            or facts["rule_areas_coverage"] != "board-and-footprint"):
        raise ValueError("incomplete board or footprint rule area extraction")
    return facts


def _difference(before, after):
    # A board can contain multiple identical zone definitions. A set would
    # hide the deletion of one copy. Keep the complete definitions in evidence.
    def counts(records):
        return Counter(json.dumps(r, sort_keys=True) for r in records)

    left, right = counts(before), counts(after)
    return {
        "original": len(before), "routed": len(after),
        "removed": [json.loads(s) for s in sorted((left - right).elements())],
        "added": [json.loads(s) for s in sorted((right - left).elements())],
    }


def audit(original, routed):
    """Apply the production zone and keepout comparisons to two saved boards."""
    paths = original, routed
    hashes = [common.sha256(p) for p in paths]
    with tempfile.TemporaryDirectory() as tmp:
        source = _snapshot(original, Path(tmp) / "source.json")
        target = _snapshot(routed, Path(tmp) / "target.json")
    if (hashes != [source["sha256"], target["sha256"]]
            or hashes != [common.sha256(p) for p in paths]):
        raise RuntimeError("audit input changed while reading")
    if source["kicad_version"] != target["kicad_version"]:
        raise ValueError("incompatible KiCad versions")

    # Ignore regenerated fill state exactly as the production validator does.
    # Teardrops are derived copper and already separate in the native facts.
    zones = _difference(zone_definitions(source), zone_definitions(target))
    areas = _difference(source["rule_areas"], target["rule_areas"])
    return {
        "kicad": source["kicad_version"],
        "original_sha256": hashes[0], "routed_sha256": hashes[1],
        "preserved": not any(d["removed"] or d["added"] for d in (zones, areas)),
        "zones": zones, "rule_areas": areas,
        "teardrops": {"original": source["teardrop_zones"], "routed": target["teardrop_zones"]},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("original", type=Path)
    parser.add_argument("routed", type=Path)
    args = parser.parse_args()
    try:
        report = audit(args.original, args.routed)
    except (OSError, RuntimeError, ValueError, KeyError, AttributeError, TypeError) as error:
        parser.error(str(error))
    print(json.dumps(report, indent=2, sort_keys=True))
    return 0 if report["preserved"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
