# Congestion recovery experiment

**Decision.** Keep the current policy. Discounting a victim's own recent
footprint or withholding raw probe penalties improved some intermediate
checkpoints. Combining the changes also increased opens on other boards.
None of the six baseline-arm controls that failed native refill became a
clean board.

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
