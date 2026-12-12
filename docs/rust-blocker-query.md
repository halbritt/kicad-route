# Local blocker query experiment

**Decision.** Keep the broad query. Indexing reduced the candidates seen by
each probe but failed to save end-to-end CPU time on five visible dense
failures. None of the tested cases spent even 0.01% of its charged work on
gathering generated candidates. That subcount excludes per-probe comparisons.
On the work-limited case, via legality cost 9,965,280 units and sampled tree
scans 5,680,174 units. Blocker enumeration cost 142 units.

The experiment builds a temporary grid from the existing per-layer and via
vectors. It leaves the metered broad query in place, including the net,
ownership and rip-up filters. The second index deduplicates by original
ordinal within each layer, preserves distinct coincident objects and returns
overlapping candidates in their original order. Query bounds already include
the applicable width, drill and clearance margins. The same exact predicates
still check masks, layer spans and hole clearances. Static copper and pad
restrictions stay in the existing legality checks.

Enable `--features blocker-experiment,route-trace` in a diagnostic release
build. Use the same saved request and budget for all arms. Leave
`KICAD_ROUTE_LOCAL_BLOCKERS` unset for the broad control. Set it to
`verify` to compare every indexed query with the ordered broad overlaps,
then to `1` to time the local query without verification. The index falls
back to the original stream above 32,768 cell references or 2,048 cells per
query. Use a fresh directory per invocation and set `KICAD_ROUTE_TRACE=1`
to compare the resulting ledgers as described in [solve traces](rust-solve-trace.md).
Any mismatch disqualifies the experiment.

## Results

The verification build counted 24,385 queries across the five cases.
It inspected 483,041 broad candidates and retained 18,674 overlaps with
identical ordinals. The raw results, solve ledgers, unit order and generated
checkpoint geometry matched byte for byte. The independent KiCad 10.0.8
refill grades matched with zero new errors. Each row reports the median
engine CPU seconds over three alternating pairs and the highest engine
resident memory in KiB. Timings include the same checkpoint observer on both
arms and exclude external grading. The shared host was busy.

| Checkpoint opens | Enumeration work | Broad CPU | Local CPU | Broad KiB | Local KiB |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 6 | 261 | 1.12 | 1.00 | 52,640 | 52,540 |
| 7 | 775 | 1.07 | 1.26 | 14,904 | 14,880 |
| 14 | 2,092 | 2.12 | 2.19 | 17,728 | 17,728 |
| 18 | 142 | 3.13 | 3.35 | 12,968 | 12,844 |
| 30 | 528 | 1.65 | 1.86 | 19,384 | 19,496 |

The sum of the medians increased from 9.09 to 9.66 seconds. Four cases
were slower. The experimental feature remains off by default.
