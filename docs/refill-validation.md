# Diagnosing a failed native refill

A complete routing plan can still fail native validation. Look at the top-level
operation status and publication flag first. For the Rust apply path, the
failure reason includes the introduced finding classes, their native severity
and multiplicity, the remaining open count, and a sample of implicated UUIDs.
A rejected alternate that reached the DRC comparison also records its arm,
attempt, elapsed time and findings under `native_alternate_drc`. Each summary
shows at most eight classes and eight item identifiers. Validation still
compares the full multiset.

## Four-layer regression

In `tests/test_rust_engine_refill.py`, an anchored pour retains isolated
islands. A foreign track crosses the pour. The serialized track has no
`isolated_copper` finding until KiCad regenerates the fill. After refill,
KiCad marks the disconnected island with the zone UUID. The regression checks
the original and serialized controls, then requires the engine to refuse
publication while retaining that warning and the zone identity.

The initial four-layer reproduction at `6052facf` had 57 input opens, zero
input errors and zero isolated islands. The reference had zero opens and
errors. Under the unchanged 100,000 expansion and 100,000,000 work limits,
the engine generated 224 tracks and 19 vias in 45,932 expansions and
25,152,978 work. A DRC run on the serialized draft without refill showed
three dangling tracks and two dangling vias. Native refill replaced those
warnings with five isolated islands on one multi-layer zone and reported
seven opens. The saved KiCad fill marked two islands on the back and three
on the first inner layer. All six alternate drafts also failed with one to
four isolated islands and three to eight opens.

The first evidence for the isolated islands occurs when KiCad cuts the
original fill around generated copper. The engine's initial connectivity
estimate cannot certify that a refillable plane stays connected. The native
check remains authoritative. This diagnostic change leaves route selection,
project rules, retained islands, and the refusal intact.

KiCad preserved all 243 generated track and via identities, positions, widths,
drills, net names and layers across the save. The five passing control boards
retained zero opens, zero new errors and unchanged footprint/pad geometry.
The six-layer unroutable control remained unroutable. All seven cases retained
their original request hashes, expansion counts and work charges. The runs used
KiCad 10.0.8, Cargo 1.99.1 and the repository's locked dependencies.

## Reconnecting an isolated pour

The paired regression in `tests/test_rust_engine_refill.py` keeps the
original refusal case and adds a back-layer zone with a locked anchor via
on the same net. The foreign track still cuts the front pour. Now the
engine can join the isolated region to the supported back plane with one
through via. The test verifies the retained anchor, the new via's net,
the source bytes and an independent KiCad refill with no errors, isolated
copper or opens.

A DRC marker can identify a zone without uniquely identifying the cut.
Rust uses the saved polygon flags and checks the count per zone, including
repeated findings. It rejects mixed violations and ambiguous matches.
Only the draft changes during the repair. KiCad checks the whole combined
output under the original rules before publication.
