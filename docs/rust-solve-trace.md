# Diagnosing routing work on a frozen request

Run a diagnostic replay only on a visible development input. Use an empty,
writable directory for each invocation. Keep the engine's ordinary request and
result files with the generated sidecars. Run under the existing lab isolation
and host admission rules.

```sh
cargo build --manifest-path rust-engine/Cargo.toml --locked --offline --release --features route-trace
# From the empty replay directory, with absolute paths to the binary and input
KICAD_ROUTE_TRACE=1 "$engine" "$request" result.json
```

The feature is off by default. The instrumented binary also requires the
environment switch. Each portfolio arm writes one `route-trace-<index>.json`
with schema `kicad-route/solve-trace/1`. Writes use exclusive creation, so
a second solve with the same arm in the same directory cannot overwrite the
first. A missing, oversized or malformed sidecar makes the profile unavailable.
A trace has a 4 MiB limit and holds at most the first 4,096 events per arm.
The stage totals continue after the detail limit. Each replay owns its ledger.
The diagnostic applies to a solve of the saved JSON request. Multi-round
native refill, validation and publication are separate operations.

Read `arm`, then follow `ledger.events` in increasing `id` order. The stable
key within one request is (arm, id). Each event links to a `parent`. A
`SingleNet` or `DiffPair` unit identifies its owner. The same unit can have
multiple attempts, each containing multiple joins. Path discovery does not
guarantee insertion. A nested commit can still roll back at an enclosing
transaction. `solve` records the arm's final disposition. `fixed_probes` and
`generated_probes` count observed witnesses, subject to the frontier sampling
limits. Generated copper can still be protected from rip-up.

`inclusive` includes nested work. Sum `exclusive` once per event or use
`ledger.stages`, which also includes truncated events. `solve` owns setup
and work outside negotiation. The work subcounts overlap the stage charges.
Blocker enumeration covers gathering generated candidates and is part of
blocker analysis. Sampled-tree charges count nearest and neighbor scans.
Via legality counts calls on the owning budget. Worker budgets are independent
and their settled costs are included in the parent's work total.

The disposable `lab/rsi_profile.py` build keeps the older, directional
`join_from_first` expansion profile and adds whole-join work leaders for
supported revisions. The latter include early exits and sampled joins.
It checks the measured revision, development role, request hash, exit, status
and both counters before returning a profile. Stage sums must match both
native counters. Native phase times are copied separately in milliseconds.
Measured refill, repair, alternate DRC and native validation can overlap
other phase intervals. Missing phases are unobserved. Do not sum these
intervals or assign their wall time to Rust work. Independently time KiCad
grading with original sidecars and refill enabled. A graded unit checkpoint
describes intermediate geometry only.

## Initial verification

Compared the baseline arm with source `6052facfc2d3` on six visible
requests. Each trace-on replay reproduced the original JSON result byte
for byte. Both diagnostic runs used the same independent unit-boundary
observer. Unit order, starting work and expansion readings, generated copper
checkpoints, and KiCad 10.0.8 refill grades matched with tracing off and on.
The isolated runs retained the 100,000 expansion and 100,000,000 work caps.

| Exhaustion | Work | Expansions | Checkpoint opens | New errors | Trace bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| Work | 100,000,000 | 95,761 | 18 | 0 | 520,227 |
| Expansions | 66,090,039 | 100,000 | 30 | 0 | 232,280 |
| Expansions | 54,734,203 | 100,000 | 14 | 0 | 251,380 |
| Expansions | 38,735,669 | 100,000 | 6 | 0 | 21,587 |

The other two raw solves completed. Their independent refill grades were
0 opens with 0 new errors, and 3 opens with 1 new error. Neither result
changed with tracing enabled. A raw solve can differ from the published
portfolio winner. Aggregate child CPU time for this single paired observation
was 7.91 seconds off and 8.43 seconds on. Peak resident memory across cases
was 53,628 and 52,620 KiB respectively. The shared host was busy, so the
timing indicates the scale of overhead with the boundary observer present.
The six trace-on independent grades took 6.84 seconds total. On the second
completed case, the original native operation recorded 225 ms of refill
repair and two native validation intervals (887 ms and 1,299 ms). No
separate alternate DRC interval was present in that revision's ledger.
