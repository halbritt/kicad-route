# Continuous improvement of the Rust router

The controller keeps a measured incumbent router and can also explore from a development candidate. The proposer reads selected Rust source, development-board measurements and recent
attempts. It returns a hypothesis and a small change to existing Rust code, or
records that it has no change to propose. The controller builds proposed code
offline, runs the Rust tests and compares real saved KiCad boards. An accepted
revision becomes the starting point for the next cycle.

## Set up a campaign

Use a Linux host with Git, Rust and the locked Cargo dependencies available
offline, Bubblewrap, native KiCad CLI and pcbnew for system Python 3. The
native grader uses the existing agent-ee matched benchmark helper. By default,
proposals use GPT-6.2 Sol through the installed Codex CLI with a ChatGPT subscription and the
matching profile on the usage.harm.org quota service. A failed login or
unavailable quota stops that attempt. The framework sends development metrics
and selected router source to the subscription. It keeps the KiCad files and
holdout measurements on the host.

Choose development cases that exercise failures as well as successful routes.
Reserve separate boards for holdout evaluation. Use the actual placed
`.kicad_pcb` with its matching project, custom rules and footprint table,
where applicable. Keep licensed designs in the local corpus. Each case can
specify additional router `args`, including absolute `--rules` or `--limits`
files. Use stable absolute paths. Put the state and compiler cache on a volume
with room for builds and saved boards.

Save a JSON file such as `~/.config/kicad-route/rsi/router.json` and replace
the example paths with host paths:

```json
{
  "campaign": "router",
  "repo": "/home/operator/git/kicad-route",
  "state_dir": "/home/operator/.cache/kicad-route-rsi/campaign",
  "build_cache": "/home/operator/.cache/kicad-route-rsi/build",
  "bench_dir": "/home/operator/git/agent-ee/benchmarks/krt-matched",
  "codex_profile": "codex",
  "min_free_gib": 10,
  "cases": [
    {"name": "board_a", "role": "development", "board": "/boards/a/board.kicad_pcb"},
    {"name": "board_b", "role": "holdout", "board": "/boards/b/board.kicad_pcb"}
  ]
}
```

From the kicad-route repository:

```sh
cfg="$HOME/.config/kicad-route/rsi/router.json"
/usr/bin/python3 lab/rsi.py --config "$cfg" once --baseline-only
/usr/bin/python3 lab/rsi_report.py --config "$cfg"
/usr/bin/python3 lab/rsi_service.py --config "$cfg" start --interval-minutes 60
```

The first command measures the starting revision. The first timer deadline is two
seconds after the user manager starts. A newly installed timer can run
immediately if that deadline has passed. After each completion the timer
waits the selected interval. Using `OnStartupSec` keeps a manager reload
from rearming the initial trigger while the timer waits.
It uses host capacity admission and one exclusive campaign lock. The service
deadline accounts for the number of cases and their build, route and grade budgets. The timer returns when the user systemd manager starts again.
To run a single proposal manually, use `once` without `--baseline-only`.

```sh
/usr/bin/python3 lab/rsi.py --config "$cfg" status
/usr/bin/python3 lab/rsi_report.py --config "$cfg"
/usr/bin/python3 lab/rsi_service.py --config "$cfg" status
journalctl --user -u kicad-route-rsi-router.service -n 30
/usr/bin/python3 lab/rsi_service.py --config "$cfg" stop
```

Stopping disables the timer and stops its active service. Starting it again
uses the existing state, reconciles any interrupted promotion and continues.
An interrupted proposal can be discarded without advancing the incumbent.
The campaign keeps its patch, outcome and board evidence under
`state_dir/runs/`. A capacity check pauses new work when free space falls
below the configured reserve. Retain the campaign directory to retain the
branch, measurements and decision history.

## Cairn committee for panel6

Panel6 sets `cairn_committee` in the host campaign JSON. This selects
`lab/rsi_committee.py` for automatic proposals. The normal controller still
chooses the development target, prepares measurements and source excerpts,
checks the elected diff, runs tests and grades candidates. Manual `--patch`
and `--baseline-only` still bypass automatic proposals.

The committee uses three dedicated, already signed-in subscription sessions
on the same host. The timer needs the installed Cairn CLI and its local
profile. Bind the sessions after verifying their observed models, subscription
profiles, and causal readiness replies. Set the top-level `codex_profile` to
the verified Astra session's dashboard profile. It defaults to `codex`.
Before each proposal and vote the controller checks that profile's current
login and quota, then records the profile and observation digest in
`capacity.json`. The setting does not switch or sign in a session. Change it
with the Astra binding under the controller lock between cycles. A failed
check stops dispatch without falling back to a different subscription.
Use the collection path from Cairn.

```json
{
  "proposal_timeout_seconds": 900,
  "codex_profile": "codex-3",
  "cairn_committee": {
    "repo": "/home/operator/git/cairn",
    "members": {
      "astra": {"agent_id": "<Astra agent UUID>", "execution_id": "<Astra execution UUID>"},
      "fable": {"agent_id": "<Fable agent UUID>", "execution_id": "<Fable execution UUID>"},
      "carbon": {"agent_id": "<Carbon agent UUID>", "execution_id": "<Carbon execution UUID>"}
    }
  }
}
```

| Seat | Harness | Required observed model |
|---|---|---|
| astra | Codex | gpt-6.3-astra |
| fable | Claude Code | claude-fable-5-2 |
| carbon | Agy | gemini-4-carbon-high |

1. All three receive separate Cairn requests for one independent patch each.
   Each reply has a one-line hypothesis of at most 500 characters. This
   limit also applies to abstentions. To abstain, return an empty edits
   array and name the missing measurement in the hypothesis.
   They read the same temporary development brief. It contains no board files,
   private grades or campaign paths. The sessions have ordinary host access.
   Use dedicated trusted sessions and restrict their assignment to the supplied
   brief and native Cairn handling. This isolation relies on their cooperation.
2. The controller validates edits against the same committed Rust source,
   combines byte-identical diffs and omits abstentions. Three abstentions
   end the cycle without a candidate. Each member ranks every distinct
   candidate, including their own, without author labels. A majority of
   first choices wins. In a three-way split, second preferences decide.
   A remaining tie goes to the lowest SHA-256 of the diff.
3. Only the elected patch can reach the existing evaluation. Each request
   uses a fresh session resolution and a separate response group. The
   controller checks causal replies against the exact result version and
   author. See `runs/<iteration>/proposal/{propose,vote}/` for receipts and
   `selection.json` for candidate hashes, rankings and the winning ID.
   Compare its hash with `patch_sha256` in the cycle result.

The proposal timeout covers both rounds together and is separate from routing
limits. Preparation and proposals can use up to two thirds of the time. With
the 900-second setting, at least 300 seconds remain for members to return to
idle and vote. An early proposal finish gives the ballot more time. Each
round asks for replies halfway through its remaining time and reserves up to
ten seconds at the end to collect and verify receipts. The round's `idle.json`
records the last observed non-idle members and remaining time at that change.
A timeout before ballot dispatch means no member was asked to vote.

Missing or malformed replies, unavailable subscription capacity or
session drift stop the attempt. The timer remains armed and the models
stay fixed. The controller records the development target as served after
receiving all three proposal objects, even if an edit or hypothesis later
fails validation. A missing reply or provider failure during collection
leaves the target unserved. For a changed session verify a fresh readiness
exchange and replace its binding between cycles under `controller.lock`. The roster and
implementation are part of the proposal policy digest. Changing them starts
new proposer history and preserves previous measurements and evidence.

## What earns promotion

The framework checks the source revision, board and sidecar hashes, router
options, grader and tool versions before reusing a measurement. It builds with
locked dependencies. Candidate native execution gets a private home, read-only
source, explicit scratch and no network. The host independently refills and
grades the resulting board under the input rules and compares footprint and pad
geometry. Failed searches, timeouts and tool failures are recorded separately.

A candidate needs a measured development gain and must pass the regression
checks on every case, including holdouts. Each candidate is compared with
both the last accepted revision and the first baseline for the current inputs.
This prevents repeated small regressions from accumulating across cycles. Each existing passing board must
remain connected, retain its geometry and avoid new native DRC findings.
Extra vias are a regression. The default material cost bounds are the greater
of 0.10 mm or 3% for track length, and the greater of one unit or 10% for work
and expansions. By default a promotion requires a physical improvement.
For CPU-only gains, set `performance_repeats` to at least 3 and
`performance_cases` to the development boards to repeat. Each paired sample
must save at least 5% and 0.05 CPU seconds on a passing board with a
reproducible physical grade. The stored incumbent samples and candidate
samples come from separate measurement batches. Internal work counters or
shared-host wall time alone cannot earn promotion. Inspect inherited DRC errors before using any benchmark
board for hardware work.

## Explore unfinished boards

Set `"development_frontiers": true` to grade the last routed copper observed
before the next unit starts on an exhausted development request. The evaluator
builds a separate offline observer from the candidate Rust source and replays
the exact request. It records generated tracks and vias at the outer negotiation
loop boundary. A changed loop without that observation point, a timed-out
replay or a different status, work count, expansion count or request hash leaves
the checkpoint unavailable. On a matching replay the trusted KiCad adapter
applies the snapshot to a copy of the input. KiCad refills the zones, and the
independent grader checks the full board for open connections, new DRC errors
and original pad/footprint geometry. The complete-board result still comes from
the ordinary, uninstrumented engine. See `frontier/grade/drc.json` for the
partial board's findings. The last observed boundary can precede the failing
search and is not necessarily the best intermediate layout.

Before proposing from such a revision, a second diagnostic build profiles the
component joins on those failed development requests. It reports the three joins
with the largest expansion counts, the last started routing unit, and a join
that hit exhaustion when observed. Sample bounds describe the first copper item
on each side, and recorded probe edges are observations from the blocked
frontier. They do not establish which obstacle caused the failure. The worker
receives this profile only after a matching replay. Profiles are cached by
source revision, evaluation inputs and observer code in the campaign's
`profiles/` directory.

The proposer caps development results at 32 KiB of UTF-8 JSON. If compact
JSON still exceeds that limit, it keeps full diagnostics and repair comparisons
for the selected target only. Every board retains its grade, checkpoint and
probe results. If those still exceed the limit, the cycle stops before contacting
the model.

For older boards, KiCad may create missing footprint fields on load. When
checking repair candidates, the controller loads the original again to identify
field UUIDs that vary across loads. Only those UUIDs can differ. Field contents,
stable identifiers and original copper remain protected.

Set `"development_probe_nets": [4, 16]` to measure repeatable groups of open nets on
each failed, unrestricted development board. The controller matches the input
KiCad ratsnest endpoints to native net IDs, ranks the nets by open connections
and samples across that ranking. It skips names that could select additional
nets. Each probe starts from the original board with its project, protected
copper, clearances and normal limits. The independent grader counts opens and
new DRC findings across the entire saved board. Inspect `net-probe-<count>/metrics.json`
under the case. A failed probe has no saved-board measurements.

A candidate can become a research parent by reducing checkpoint opens or new
DRC errors, or by connecting more of a clean net probe. All comparable
checkpoints must preserve placement, keep or reduce opens, and introduce no DRC
finding absent from the previous checkpoint. Previously clean net probes must
stay at least as connected. Ordinary full-board protections still apply. On a
development board with comparable physical checkpoints, research can continue
when the cause of exhaustion changes between the work and expansion limits. Three cycles out of four can work from this
parent. Every fourth cycle starts fresh from the incumbent. Only the existing
full-board comparison can advance the campaign's incumbent. The report lists
probe measurements separately from complete-board outcomes.

When full-board protection blocks a research gain, the next proposal on
the same parent can include an independent explanation. The controller
repeats the protection check using only the saved development results.
If those boards pass, the history keeps the generic rejection. It never
copies a full-panel reason into the proposal or changes an earlier result.

To use a reviewed native KiCad bridge with a campaign seeded from an older
engine, set `native_bridge` to the absolute path of `tools/rust_engine_kicad.py`.
The evaluator pins its bytes for the run, mounts that file read-only, and
remeasures the incumbent when the bridge changes.

Use an engineer's source patch as the proposal for one cycle with:

```sh
/usr/bin/python3 lab/rsi.py --config "$cfg" once --patch change.patch --patch-base "$incumbent"
```

Use the full incumbent commit printed by `status`. The patch follows the usual
source restrictions, Rust tests and development and holdout measurements.

## Continue a saved layout

Set `"continue_layouts": true` in the campaign config to evaluate the Rust
router with a second routing slice and to continue the best partial layout on
each development case. The original single-run benchmark still determines
production promotion. To run one repair round directly after measuring a baseline:

```sh
/usr/bin/python3 lab/rsi.py --config "$cfg" repair
/usr/bin/python3 lab/rsi.py --config "$cfg" repair --case board_a --seed board_a /path/to/router-output.kicad_pcb
/usr/bin/python3 lab/rsi_report.py --config "$cfg"
```

Both comparison arms start from the original board. One gets a single full-board
search at twice the normal work, expansion and native time limits. The other
starts with the measured ordinary search, keeps useful copper, and can spend a
second slice on an open net. Both arms can remove unlocked generated copper named
in a new KiCad error and regrade once. If a search produces no acceptable copper,
its score is the last independently graded board, which can be the original.
The comparison records actual search work and elapsed time per call. On budget
exhaustion the checkpoint observer can replay a search to materialize partial
copper. Replay counters are reported separately. Grading and replay consume
additional time outside the native search allowance.

The long-running search retains the best layout across iterations. It tries open
nets, then removes nearby generated copper on a disposable copy and asks the
router to reconnect the displaced nets too. It can also try a fresh full-board
search. The independent grader checks original copper, geometry, connectivity
and new findings against the original project. At equal connectivity and DRC a
candidate can win by reducing vias or track length without increasing the other.
A seed is an operator-supplied router output from the same original design. It
can accelerate continued development work. Seeds and accumulated layouts are
excluded from comparisons between engines. Holdouts participate only in the
from-original comparison.

A candidate that reduces development opens in the continued arm can become a
research parent when both arms preserve the other measured boards and the usual
full-board and checkpoint protections pass. Only development case measurements
reach the proposer. Results, saved boards and attempt history are under
`state_dir/continuation`. The summary links to each case's state file, whose
`best.board` points to its retained PCB. This mode supports whole-board
single-ended native requests measured with `"args": ["--protect", "existing"]`.
Other modes are reported as skipped so both arms use the same copper policy.

## Compare with stock KRT

Build the desired upstream revision and its grid-router binding in a clean
checkout using its own instructions. Supply the matching Python environment.
Run a reference cell with the same placed input and board rules:

```sh
/usr/bin/python3 lab/rsi_stock.py --config "$cfg" --case board_a \
  --checkout /path/to/stock --python /path/to/stock-venv/bin/python \
  --out /path/to/reference/board_a
```

The output records the stock revision, compiled binding digest, input hashes,
runtime and independent grade. Add an optional `stock_references` map to the
config, for example `{"board_a": "/path/to/reference/board_a/reference.json"}`.
The report shows stock beside the incumbent when the inputs and supported
options match. Reference runs use the board rules and stock defaults. Refresh
references explicitly for a new upstream revision. They remain separate from
the incumbent comparison used for promotions.

### Check zone definitions and rule areas

A stock result can close every connection by adding copper planes. The stock
grade alone cannot establish that the original zone definitions survived.
Run this independent check on the original and routed copies with the same
project files and KiCad installation.

```sh
/usr/bin/python3 -B -m lab.zone_preservation "$original" "$routed" > zones.json
```

The report uses the production validator's copper zone definitions and
board and footprint rule areas. It records both board hashes, KiCad version,
counts and complete added and removed definitions. A modified definition
appears once on each side. Duplicate definitions keep their multiplicity.
Regenerated fill state and derived teardrops do not change the comparison.

Exit 0 means the definitions match. Exit 1 records differences. Exit 2
means the comparison could not be established, including incomplete rule
area extraction. Keep detailed holdout reports private. Report this check
alongside the frozen scores without changing campaign state. Continue to
verify existing copper, artwork, placement, net identity and connectivity,
including native refill and DRC against the original rules.

### Audit copper artwork separately

A route can pass DRC after a writer moves copper text to silkscreen. Run this
additional check on saved copies of each engine's output and its exact input
with the same KiCad installation. Keep each board with its original rules.

```sh
/usr/bin/python3 -B -m lab.copper_artwork "$original" "$routed" > artwork.json
```

The JSON includes input hashes, the KiCad build, object counts and differences
by UUID. The audit checks drawings on copper in either board, including text,
text boxes, shapes, footprint graphics and fields. It compares each full object
after a native save of both boards and includes footprint placement and the
text KiCad displays. Changing an existing UUID counts as removal and addition.
Unrelated changes confined to non-copper artwork are outside this check.

Exit 0 means the artwork matched. Exit 1 with a report identifies a difference.
Exit 2 indicates an invalid comparison, including unstable drawing identities.
Keep per-board evidence private on holdouts. Report any exclusions alongside
the frozen scores. This independent audit leaves campaign grading untouched.
Continue to check original tracks, arcs, vias, zones, connectivity and native
refill and DRC separately.

## Inspect an accepted change

The campaign owns a local bare Git repository at `state_dir/revisions.git`,
seeded from the product's local `main` when the campaign starts. Every accepted
patch advances `refs/heads/rsi/<campaign>` there. The normal product checkout
and remote remain under ordinary trunk integration. For example:

```sh
git --git-dir=/path/to/state/revisions.git log --oneline rsi/router
git fetch /path/to/state/revisions.git refs/heads/rsi/router
git diff main...FETCH_HEAD -- rust-engine/src
```

Integrate a chosen revision through the repository's normal build, native
tests and trunk process. If product trunk advances and you want it to be the
new starting point, use a new state directory and campaign name.
