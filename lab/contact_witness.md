# Independent contact check on a visible terminal refusal

Use the private [discovery manifest](discovery.md) with one visible input. Add its expected native `request_sha256` to the case. This experiment requires a front surface pad with a local clearance, a same-layer filled simple polygon without holes, and the original project without a custom rule file. It creates only disposable copies.

```sh
mise run host:exec -- --timeout 10m --weight 1 -- /usr/bin/python3 -B -m lab.contact_witness "$manifest" "$fresh"
```

Read `witness.json` in this order.

1. Compare the full native refusal, unchanged request, affected pad, graphic, project and inherited clearance finding. Discovery classifies an input error separately from the engine's `native_status`. The original remains unresolved.
2. Check the independent containment proof. A rectangular cell fits in a disk centered on it. Prove each disk is wholly inside the polygon by ray crossing and boundary distance, or wholly inside the circular stroke around a nearest point on one edge. Subdivide inconclusive cells. The calculation uses doubled integer coordinates, exact squared distances and outward rounding. Covering the entire surface pad box rules out a landing that avoids foreign copper. A failed proof is inconclusive.
3. Compare the guard and a separately materialized track under native refill. Keep project bytes and local clearance fixed. The six controls include fully covered, rotated covered, tangent, partially covered, rotated clear and same-net contacts. A valid landing must preserve geometry, close the connection and introduce no errors. An inherited clearance error can remain. Report candidate routing and validation failures independently. A failing test track alone cannot establish impossibility.
4. Check `other_units` on another copy. The first three eligible two-pad nets in name order exclude the obstructed net. Native status refers to this restricted request only. Compare remaining whole-board opens after refill. No partial outcome earns completion credit.

The command exits unsuccessfully for an inconclusive proof or disagreeing controls. Review any legal witness contradicting the guard before considering a predicate change. Keep native validation and publication vetoes active in every experiment.
