# One-use family confirmation

Run this workflow only as the trusted evaluator. Use a dedicated account and a private vault on a filesystem unavailable to proposal writers, other accounts, indexers and synchronization tools. Exclude it from search, backups that leave the host, and application logs. Keep the directory name opaque. The CLI verifies mode 0700, ownership and location outside a checkout or candidate tool mount. Those checks cannot isolate a hostile process with the same user ID. A separate account or comparably isolated host is required for that boundary. Never put these manifests, board identifiers, fingerprints, sidecars, requests, logs, paired results or paths in prompts, source, issue trackers or campaign histories.

## Register before splitting

Prepare `add.json` under the vault. A record has these fields.

* Give `project` the stable upstream identifier. List all common source, fork, derivation and shared design identifiers under `ancestors`. List specific design generator lineages under `generators`. Use empty lists only when the corresponding histories are known to be empty. A shared CAD tool alone is insufficient evidence of common design ancestry.
* Supply the absolute local `board` path and independently pinned `files` as in [visible qualification](challenge.md). Keep protected and sealed boards under opaque directories inside the vault with a neutral stem `board.kicad_pcb`, original same-stem project and all sidecars. Use only when the neutral stem preserves semantics. Record `local_use_reviewed` as true only after checking version, board-specific rights and rule coverage.
* Use `split` equal to `visible` for prior investigations and their relatives. Register repeatedly queried regression cases as `protected`. Only fresh `sealed` records with `inspected` false can enter an unused `block`. Declare inspection status explicitly for every record. Supply a primary `stratum` for sealed and protected cases. Use the same stratum for all sealed siblings.
* Register the complete prior exclusion and protection inventory first. Any uncertainty about ancestry or prior access rules out a blind claim. Audit coverage against the external study and query history. The registry cannot infer missing projects.

```sh
/usr/bin/python3 -B -m lab.confirmation register "$vault"
```

The file contains an object with a `records` list. Registration extends `inventory.json` under a lock. Related projects, common generators, exact duplicates, named connectivity, or physical terminal placement **with wiring** join families transitively. This catches unrelated renames of pads and nets at fixed relative placement. Placement alone cannot join two differently wired lookalikes. Conservative connectivity matches may overgroup small boards. A simultaneous redesign of wiring, identifiers and placement needs explicit ancestry evidence. Review proposed families locally. A split conflict rejects the whole addition.

## Open once

Before a milestone, provision exactly one comparator and one finalist as independently verified archived builds. Prepare `job.json` inside the vault. Include `milestone`, `block`, `endpoint` (`completion` or `quality`), and two objects `comparator` and `finalist`. Each needs `revision`, `engine`, `engine_sha256`, `bridge`, `bench_dir`, and a matching `observer` for checkpoint comparisons. See [discovery](discovery.md) for the path conventions. This tool trusts the local build provenance. It rejects binary drift and different grading tools.

```sh
mise run host:exec -- --timeout 2h --weight 1 -- /usr/bin/python3 -B -m lab.confirmation query "$vault"
```

The CLI suppresses native console output. Read each private `query-*` directory in place. A start receipt precedes job parsing. Refusals remain recorded. A frozen request binds both binaries, endpoint, every registered protected case and the entire unopened block. The registry retires the block durably **before** routing. Never reset a vault or restore an old registry to replay a query. An interrupted query is unusable. Inspect the frozen roster and progress to count unfinished cases as attrition. Replenish with unrelated families for the next milestone.

A completed report retains every paired outcome and finalist-minus-comparator deltas. Claim no threshold result from missing reports or incomplete inventories. The completion endpoint credits newly passing layouts. Quality credits fewer vias, then shorter length on ties, on passing pairs only. Existing physical and cost vetoes apply. Matched incomplete checkpoints have no completion credit. A regressed status or more checkpoint opens counts against the pair. Unsupported cases, mismatched requests, failed evidence and missing grades block the claim. All protected cases must remain safe. Require gains in at least two unrelated sealed families and no losses. Keep independent production safety checks in force.

The family statistic averages +1, 0 and −1 for gain, tie and loss within each family, then weights each family equally. The report gives stratum means and leave-one-family-out sensitivity. A family missing a comparable pair stays in the table with no mean and blocks the claim. Two gains meet an operational threshold only. They cannot establish population-level reliability. The CLI never promotes, requests a proposal, or exports its own reports.
