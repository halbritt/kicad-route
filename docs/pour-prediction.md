# Pour split experiment

Keep the default trigger. On seven two-layer layouts with pours on both
faces of the same net and no single-face net, both configurations passed
three layouts. The experiment gained one completion and lost another.
A cost change is unwarranted. Downstream plane repair still needs an actual
KiCad measurement, independently of the estimated split.

## Trigger

Build with `cargo build --release --locked --offline --manifest-path rust-engine/Cargo.toml --features refill-experiment`.
Without this feature the trigger still requires both a single-face net and a
dual-face net. The feature adds dual-only inputs to the same bounded
measurement loop. Both paths exclude filtered requests, other layer counts,
empty fills and single-only inputs. The test
`optional_trigger_adds_only_unfiltered_dual_face_planes` covers these choices.

Use the same `route-native` arguments, sidecars, `--protect existing`, 100,000
expansions and 100,000,000 work in each configuration. No second portfolio
allowance is granted after a failed measurement. The operation's
`budget_exhausted` result can also mean that the existing repair loop stopped
without finding another proposal. The counters distinguish these cases.

## Shadow comparison

For each measured draft, save private copies of the original after native
refill, the serialized draft before refill, and the result of KiCad refill of
that same draft. Keep matching sidecars beside each copy. Compare them with the following command.

```sh
/usr/bin/python3 lab/pour_prediction.py original.kicad_pcb draft.kicad_pcb refilled.kicad_pcb
```

The estimator subtracts generated foreign copper and its estimated clearance
from each original zone layer, then removes necks below the minimum pour
width by shrinking and expanding the remaining copper. The native label
comes from KiCad's actual filled contours. A split requires two separate
resulting contours with measurable overlap with the same original contour.
A net's open count is a separate observation. The estimator cannot model
thermal regeneration, island removal or conditional clearances exactly.
It runs outside routing and has no effect on costs or publication.

The native synthetic control uses the same crossing on the pour layer and
on the opposite face. It yielded a true positive and a true negative.
The seven layouts gave 216 source contour observations across 14 native
refills. The estimator detected 17 splits, missed 7, flagged 4 false splits
and correctly rejected 188. Repeated observations of the same geometry are
correlated. The shadow pass took 7.2 s, separate from routing.

## Results

The comparator was `6052facf`. All request hashes matched. An independent
native refill confirmed each published result had zero opens, zero introduced
errors and preserved footprint and pad geometry. All other entries were
withheld. The table records the experimental run under KiCad 10.0.8 and
Cargo 1.99.1 with locked dependencies. Times include local observation
overhead and host contention. Calls count KiCad CLI and bridge launches by
the native command, excluding independent grading and shadow analysis.

| Layout | Baseline → trial | Expansions | Work | CLI + bridge | Elapsed ms | Opens by refill | New errors by refill | New warnings by refill |
| --- | --- | ---: | ---: | --- | ---: | --- | --- | --- |
| DMH-Slew | failed → passed | 60,903 | 49,588,313 | 7 + 3 | 23,889 | 0, 0, 0, 0 | 0, 0, 0, 0 | 8, 4, 1, 0 |
| DMH-VCEG | failed → failed | 64,048 | 80,709,374 | 2 + 1 | 34,603 | 29 | 2 | 12 |
| RetroWiFiModem | passed → failed | 46,506 | 47,485,883 | 3 + 1 | 6,100 | 0, 2 | 0, 0 | 9, 7 |
| sdtv2csi | failed → failed | 80,188 | 49,984,013 | 3 + 1 | 5,049 | 14, 12 | 0, 0 | 3, 3 |
| pmw3610 | failed → failed | 81,503 | 46,881,782 | 3 + 1 | 3,984 | 5, 4 | 0, 0 | 3, 3 |
| m5-pantilt | passed → passed | 14,573 | 11,129,375 | 5 + 3 | 9,462 | 1, 0 | 0, 0 | 1, 0 |
| mikoto-flashbed | passed → passed | 907 | 2,262,218 | 4 + 3 | 7,556 | 0 | 0 | 0 |

The two errors were starved thermals. Warnings included dangling track or
via ends, copper slivers and starved thermals. The lost completion first
had zero opens but new slivers and dangling copper. Removing stubs left two
opens. The unchanged default path retained that completion.
