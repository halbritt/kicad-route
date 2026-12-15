# Visible board discovery

Use an offline, trusted engine build, its bridge and a trusted local benchmark helper. Keep the JSON manifest and output outside any checkout and away from proposal inputs. This runner has no access to the campaign configuration through its API. Every case is visible research data. Never send sealed cases through this command.

```json
{
  "revision": "<full build commit>",
  "engine": "/absolute/path/to/kicad-route-engine",
  "bridge": "/absolute/path/to/rust_engine_kicad.py",
  "bench_dir": "/absolute/path/to/krt-matched",
  "cases": [{"name": "example", "board": "/absolute/path/to/board.kicad_pcb"}]
}
```

```sh
mise run host:exec -- --timeout 20m --weight 1 -- /usr/bin/python3 -B -m lab.discovery "$manifest" "$new_directory"
```

Each task must already have its original same-stem project and any rules alongside it. Stage derived inputs on copies and preserve the original bytes. Check the supplied revision against the recorded executable and bridge hashes. The runner records these hashes independently. No arbitrary options are forwarded. The run uses existing-copper protection, 100,000 expansions, 100,000,000 work, a 900-second native timeout and the evaluator's independent KiCad refill checks.

Read `discovery.json` by zero-based manifest index. The admitted and excluded indices partition all attempts, including duplicate input names. Admitted here means suitable for follow-up screening, including genuine search failures. It grants no benchmark enrollment or score. A clean completion needs an independent passing grade. Check input opens and findings separately from status. The refusal summary groups reported symptoms, and invalid requests still require diagnosis before assigning fault. Unsupported constraints, parser failures, timeouts, missing evidence and validation failures cannot count as passes. Inspect `NNNN/result.json`, the process record, operation and DRC reports privately. A missing final report indicates an interrupted or inconsistent batch. Preserve it and explicitly declare any reruns in fresh directories.

### Project footprint libraries

Keep each project-local `.pretty` directory at its original location relative to the board, including on a derived input. The offline screen follows `${KIPRJMOD}/` and `$(KIPRJMOD)/` references in `fp-lib-table`. It copies only the referenced libraries' `.kicad_mod` files. Missing or empty libraries, symlinks in those paths and parent traversal fail staging. System library variables remain in the table.

Review each `library:<relative-path>` entry in `identity.files` against the pinned upstream module before including its SHA-256 in a challenge manifest. Screening checks the staged module inventory before and after native routing. Keep previously inspected derivatives in the same visible family.
