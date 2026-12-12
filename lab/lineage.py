"""Evaluator-only lineage keys. Never serialize these into a proposal or public report."""
from collections import defaultdict
import hashlib
import json

import pcbnew

from .challenge import require


def digest(data):
    return hashlib.sha256(json.dumps(data, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def signatures(pads):
    """Ignore copper, ordering, UUIDs, net names and absolute board translation.

    One view keeps terminal names and tolerates placement changes. The other
    uses physical terminals, retaining *which* pads are connected even when
    every reference, pad number and net name has been changed.
    """
    require(pads, "board has no pads")
    x0, y0 = (min(p[i] for p in pads) for i in (3, 4))
    named, layout = defaultdict(list), defaultdict(list)
    positions = []
    for net, ref, number, x, y, layers in pads:
        terminal = (x - x0, y - y0, layers)
        positions.append(terminal)
        if net:
            named[net].append((ref, number))
            layout[net].append(terminal)
    circuits = sorted(sorted(group) for group in named.values() if len(group) > 1)
    wiring = sorted(sorted(group) for group in layout.values() if len(group) > 1)
    require(circuits, "no multi-terminal connections")
    return {"connectivity": digest(circuits), "placement_wiring": digest([sorted(positions), wiring])}


def fingerprint(path):
    board = pcbnew.LoadBoard(str(path))
    return signatures([(pad.GetNetname(), fp.GetReference(), pad.GetNumber(), pad.GetPosition().x,
                        pad.GetPosition().y, pad.GetLayerSet().FmtHex())
                       for fp in board.GetFootprints() for pad in fp.Pads()])


def keys(record):
    yield "bytes", record["files"]["board"]
    yield from record["signatures"].items()
    for namespace, entries in (("project", [record["project"], *record["ancestors"]]),
                               ("generator", record["generators"])):
        for value in entries:
            require(isinstance(value, str) and value.strip(), "missing lineage identifier")
            yield namespace, value.strip().casefold()


def families(records):
    """Connected components of all evidence, including transitive ancestry."""
    parents, seen = {}, {}

    def root(key):
        while key != parents[key]:
            parents[key] = parents[parents[key]]
            key = parents[key]
        return key

    for index, record in enumerate(records):
        split = record["split"]
        require(split in ("visible", "protected", "sealed"), "unknown split")
        require(isinstance(record["inspected"], bool), "inspection history required")
        require(all(isinstance(record[k], list) for k in ("generators", "ancestors")), "expected lists")
        if split == "sealed":
            require(not record["inspected"] and isinstance(record["block"], str) and record["block"].strip(),
                    "inspected or unassigned sealed case")
        parents[index] = index
        for key in keys(record):
            a, b = root(index), root(seen.setdefault(key, index))
            parents[max(a, b)] = min(a, b)
    membership, partitions = [], {}
    for index, record in enumerate(records):
        family = root(index)
        membership.append(family)
        split = record["split"]
        partition = (split, record["block"] if split == "sealed" else None)
        if split == "sealed":
            partition += (record["stratum"],)
        require(partitions.setdefault(family, partition) == partition, "family split conflict")
    return membership
