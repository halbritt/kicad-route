# Congestion recovery experiment

**Decision.** Keep the default and test victim suspension on a wider panel.
Discounting a victim's own recent footprint or withholding raw probe
penalties improved some intermediate checkpoints.
Combining the changes also increased opens on other boards.
None of the six failing single-arm controls became a clean board. The native
portfolio shortened two independently passing layouts using suspension.

## Protocol

Build a diagnostic release with `--features congestion-experiment`, which
includes [solve traces](rust-solve-trace.md). Use a fresh replay directory
and the identical visible saved request for every run. Set
`KICAD_ROUTE_TRACE=1` and select an arm with `KICAD_ROUTE_CONGESTION`.

| Value | Pricing during local negotiation |
| --- | --- |
| Unset | Original history and rollback rules |
| `movable` | Charge each raw frontier cell but apply no weight from raw probes. Preserve exact contested cells and confirmed victim footprints. |
| `suspend` | During each displaced victim's search and retry, discount just that victim's effective footprint increments from this round. Preserve earlier history, contested cells and other victims' increments. |
| `movable-suspend` | Apply both changes. |
| `retain` | Use original pricing. After a failed capped trial restores history, reapply up to 64 confirmed top-blocker cell updates per history, paying for each update. |

The first four arms keep the same history rollback rules. The last arm tests
retention separately. None changes occupancy, the copper transaction,
protected input, the physical grader, or the work and expansion caps.
Suspension is a read-time price adjustment shared by step, diagonal,
via and unpenalized-track checks. The experiment tracks only actual
increments after the cell cap and discards them on eviction or round exit.

Inspect the `history` object on each `ripup` event. It records the number
of cells before and after the round, evictions, raw probes withheld, victim
searches with a discount, paid retention updates and actual increments.
Counts other than the before/after pair accumulate within the current
history. A new negotiation pass can allocate a fresh history.

## Visible single-arm requests

Each entry gives opens after independent KiCad 10.0.8 refill with the
original project and rules. E and W identify expansion and work exhaustion
respectively. Their grades describe the last routing-unit checkpoint. C
identifies the complete raw output. It can still fail native refill, as
case F demonstrates. All 35 grades had unchanged footprint geometry and
zero introduced errors. These are single-arm observations. The native
portfolio can publish a different result.

| Case | Control | Movable | Suspend | Both | Retain |
| --- | ---: | ---: | ---: | ---: | ---: |
| A | 6 E | 6 E | 6 E | 6 E | 6 E |
| B | 30 E | 30 E | 30 E | 33 E | 30 E |
| C | 0 C | 0 C | 0 C | 0 C | 0 C |
| D | 5 E | 4 E | 2 E | 6 E | 5 E |
| E | 14 E | 13 E | 14 E | 13 E | 14 E |
| F | 7 E | 7 E | 7 E | 6 C | 7 E |
| G | 18 W | 18 W | 16 E | 18 E | 18 W |

Work and expansion counts are shown as work / expansions. Retention reproduced the control charges.

| Case | Control | Movable | Suspend | Both |
| --- | ---: | ---: | ---: | ---: |
| A | 38,735,669 / 100,000 | 38,873,758 / 100,000 | 38,735,669 / 100,000 | 38,873,758 / 100,000 |
| B | 66,090,039 / 100,000 | 67,130,687 / 100,000 | 66,560,141 / 100,000 | 63,042,177 / 100,000 |
| C | 13,021,131 / 14,105 | 13,021,131 / 14,105 | 13,021,131 / 14,105 | 13,021,131 / 14,105 |
| D | 68,281,239 / 100,000 | 67,736,734 / 100,000 | 71,925,706 / 100,000 | 67,993,619 / 100,000 |
| E | 54,734,203 / 100,000 | 53,436,631 / 100,000 | 54,682,263 / 100,000 | 54,436,853 / 100,000 |
| F | 45,827,876 / 100,000 | 46,071,008 / 100,000 | 46,232,000 / 100,000 | 43,711,900 / 89,254 |
| G | 100,000,000 / 95,761 | 100,000,000 / 99,632 | 99,090,074 / 100,000 | 99,675,396 / 100,000 |

Fifteen repeated runs covered every changed checkpoint plus all five arms
on case E. Each repeated run reproduced the JSON result, ordered unit
readings, generated checkpoint, counters, history snapshots and native grade.
On D, the lower open counts for movable-only and suspension came with 74
and 68 vias respectively, up from 49. On G, suspension increased the via
count from 133 to 137 and track length from 1,686.35 mm to 1,745.19 mm.

No baseline-arm run restored a capped trial's history. The retention arm
therefore applied zero extra increments there. Several failed local rounds
rolled back copper while retaining ordinary history. For example, E's first
three such rounds ended with 1,394, 1,870 and 2,365 priced cells after
starting with 1,075, 1,394 and 1,870. Those rounds were ineligible for
restamping. An unchanged retention score on this sample cannot establish
that retention works on dense layouts.

The controlled crossing test exercises actual capped rollbacks. Every arm
restores the same victim copper and legal occupancy, and consumes work and
expansions. Only retention leaves a priced conflict cell after rollback.
A separate fixed-pad and movable-track fixture checks that a legal escape
remains available. Saturation and overlapping owners are covered by an exact
price test.

## Eight-arm native portfolio

**Victim suspension merits a wider controlled comparison.** Case D and a
second independent passing layout H both used less track with suspension.
D also used one fewer via. This is a physical change in published boards,
separate from the intermediate grades above. The other pricing changes saved
more vias on D but added two vias on H. The default remains unchanged.

The first 39 native operations covered A–G and H. Each used the same
diagnostic release, eight portfolio threads, the original rules,
`--protect existing`, 100,000 expansions and 100,000,000 work. The eight
trace-off and trace-on controls matched in request hash, status, winning arm,
counters, published PCB hash when available and independent grade. All 248
arm traces reconciled their exclusive stage charges to their own totals and
stayed within the trace limits. On both exhaustion modes the selected arm's
totals matched the native ledger. A repaired winner can have additional
charges after the arm returns.

Each published cell below shows vias / track length in mm. KiCad 10.0.8
independently refilled each output with zero opens, zero introduced errors
and matching footprint geometry.

| Case | Control | Movable | Suspend | Both | Retain |
| --- | ---: | ---: | ---: | ---: | ---: |
| C | 14 / 547.84 | 14 / 547.84 | 14 / 547.84 | 14 / 547.84 | 14 / 547.84 |
| D | 70 / 1,723.02 | 63 / 1,699.09 | 69 / 1,704.01 | 62 / 1,699.51 | 70 / 1,723.02 |
| H | 39 / 512.59 | 41 / 506.89 | 39 / 509.70 | 41 / 505.46 | 39 / 512.59 |

Retention applied at least one increment in a portfolio arm on seven of the
eight cases. The maximum observed in any one history was 64 updates on six
cases, 22 on C and zero on H. Retention did not change the final native
status, counters or available board hashes on this panel.

For the H control, the selected alternate consumed 19,369,805 work and
27,171 expansions. Publication after repair recorded 22,032,252 work and
27,179 expansions. Native validation intervals totaled 2,344 ms and recorded
refill repair took 261 ms. Independent refill grading took another 1,004 ms.
The corresponding D control recorded 3,589 ms for native validation, 3,641
ms for repair and 1,255 ms for independent grading. Native intervals may
overlap.

## Suspension repeats

A second suspension run on each of D and H reproduced the published PCB
hash, request hash, all eight arm traces, winner, counters and independent
refill grade. Both the control and suspension selected `via_bias_half` on
each layout. D saved 19.01 mm and one via. H saved 2.89 mm with no via
change. The native charges fell in both cases.

| Request SHA-256 prefix | Control work / expansions | Suspension work / expansions |
| --- | ---: | ---: |
| D · `53effee53e11` | 61,581,689 / 74,025 | 59,331,994 / 70,555 |
| H · `81bce51ef330` | 22,032,252 / 27,179 | 21,123,659 / 25,924 |

Fourteen additional operations completed a paired comparison of eleven
visible layouts, including three additional controls. All 112 additional
traces reconciled to the per-arm budgets. The repeats on C and G also
matched their first suspension runs exactly. Each policy passed the same
three layouts with zero new errors or opens. C published an identical
board. Of the remaining eight, two stayed unroutable, five exhausted the
expansion budget in both runs and G moved from work to expansion exhaustion.
No failed control became a pass. These are development results only.

## Reproduction

Build one release with `--features congestion-experiment`, which includes
tracing. Use a fresh output directory and the same staged board, project
and rule files per run. From that directory, pass the following command
to the lab isolation wrapper. Use absolute paths and remove the
`KICAD_ROUTE_CONGESTION` assignment for the control. The wrapper clears
inherited variables.

```sh
/usr/bin/env KICAD_ROUTE_TRACE=1 KICAD_ROUTE_CONGESTION=suspend \
  "$engine" route-native "$source" "$routed" \
  --operation-result "$operation" --save-request "$request" \
  --native-bridge "$tree/tools/rust_engine_kicad.py" --python /usr/bin/python3 \
  --timeout-ms 900000 --threads 8 --protect existing
```

Verify request identity before comparing outputs. Grade the published
board independently with original sidecars and `kicad-cli pcb drc --refill-zones`.
