# A separate, visible challenge panel

Do not put a challenge manifest in the live campaign. Use a new private directory for every batch. Start with the [discovery manifest](discovery.md), add an absolute `observer` executable for this revision, then add these fields to each case. The evaluator still needs its trusted stock bridge for diagnostic replay.

| Field | Required evidence |
|---|---|
| `family`, `stratum` | Reviewed lineage, assigned to exactly one of `mixed`, `dense`, `zone`, `protected` before results. Count family members together. |
| `origin`, `original`, `original_sha256` | Immutable upstream and corpus revisions with paths, absolute local original PCB and pinned bytes. |
| `files` | SHA-256 by key, including `board`, `.kicad_pro`, any `.kicad_dru` or `fp-lib-table`, and each [local library module](discovery.md#project-footprint-libraries). Copy these from the discovery identity after independently verifying against upstream. Preserve all corresponding files alongside each PCB. |
| `transform` | `none` for authentic layouts. For `strip_routes` or `eight_nets`, include an absolute `recipe` and `recipe_sha256` referring to the upstream transformation record or script. Supply an already transformed copy. |
| `license`, `license_file`, `license_sha256`, `permitted_use` | Reviewed license, absolute local evidence and digest. Only `local_evaluation` proceeds. Keep redistribution and fabrication outside this workflow. |
| `review` | Record hardware-specific permission scope, ancestry review, routing density, warnings, severity overrides, schematic availability and any remaining uncertainty. |

The local reviewer supplies these attestations. The command checks bytes and measurements. It cannot infer license coverage, provenance or family independence from an identifier. Reserve all inspected families and derivatives for visible evaluation. Optional manifest `capabilities` notes under `coupled_pair` and `custom_rules` track separate experiments. This primary panel excludes rule sidecars pending independent active constraint evidence. A routed board alone cannot establish differential pair or custom rule support.

```sh
mise run host:exec -- --timeout 30m --weight 1 -- /usr/bin/python3 -B -m lab.challenge "$manifest" "$fresh"
```

The reference of a derived task must pass refill and agree on pad identities, nets, layers and placement. Eight-net tasks remove exactly the routed two-pad nets selected by ascending SHA-256 of UTF-8 net name, skipping zone and locked nets. Preserve original track, arc and via properties by UUID. Inspect input warnings and exclusions, require real opens and a positive width floor, compare the project to the native request, and check the generated dimensions against resolved net classes. A disposable narrower segment must trigger a native width error on the same UUID under the original project. This verifies a specific active rule and its severity. Other capabilities need their own controls.

### Checkpoint serialization

KiCad can serialize an outer-only non-plated hole on a two-layer board
as `*.Cu` instead of `F&B.Cu`. The two masks differ on disabled layers.
For a diagnostic checkpoint only, the evaluator retains the raw observer file
and saves the untouched input separately. That save must reproduce the full
geometry difference. When the only discrepancy is this exact expansion, the
evaluator preserves the original mask by pad UUID in a separate copy under
`frontier/preservation/`. It reloads the copy and requires exact agreement
with the original before normal refill, copper, rule and negative-control checks.
An unexpected serialization or residual difference blocks qualification.
Completed router outputs always go directly through the original checks.

Read `panel.json` for coverage toward three families per stratum, measured costs, exclusions and both attempts. Failure to produce a comparable physical board or parity-checked checkpoint excludes that case from measured coverage. The stock grade remains authoritative. A protected incomplete checkpoint can qualify as a challenge and still earn zero completion credit. Physical results and elapsed cost are separate. A repeated wall time is not performance qualification.

Before changing panel versions, run **both** archived revisions with the same tools on **each** manifest. Compare the four private reports in order.

```sh
/usr/bin/python3 -B -m lab.panel_bridge "$old_before" "$old_after" "$new_before" "$new_after" "$comparison"
```

The report retains exclusions and separates the two series. Deltas subtract the comparator from the finalist and omit physical differences between checkpoints and completions. Continue to apply the unchanged frozen regression and protected gates independently. No command enrolls cases, changes an evaluation anchor or triggers a proposal.
